//! Minimal pure-Rust client for iTerm2's native WebSocket + Protobuf API
//! (`~/Library/Application Support/iTerm2/private/socket`).
//!
//! Used for operations iTerm2's AppleScript dictionary does not support — in
//! particular `tab.set_title` (`iterm2.set_title`), which sets a tab's native
//! `titleOverride` just like *Session → Edit Tab Title*.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};

const TIMEOUT: Duration = Duration::from_secs(5);

/// Returns the path to iTerm2's private API Unix domain socket, if it exists.
pub fn socket_path() -> Option<PathBuf> {
    let suite = std::env::var("IT2_SUITE").unwrap_or_else(|_| "iTerm2".to_string());
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home)
        .join("Library/Application Support")
        .join(suite)
        .join("private/socket");
    path.exists().then_some(path)
}

/// A connected WebSocket session to iTerm2's API server.
pub struct ApiClient {
    stream: UnixStream,
    next_id: i64,
}

impl ApiClient {
    /// Connects and authenticates to iTerm2's API Unix socket.
    pub fn connect() -> Result<ApiClient> {
        let path = socket_path().ok_or_else(|| {
            anyhow!(
                "iTerm2 API server is not enabled (socket not found). \
                 Enable it in iTerm2 → Settings → General → Magic → Enable Python API"
            )
        })?;
        let (cookie, key) = cookie_and_key()?;
        let mut stream =
            UnixStream::connect(&path).with_context(|| format!("connecting to iTerm2 API at {}", path.display()))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;

        let ws_key = make_ws_key();
        let mut req = format!(
            "GET / HTTP/1.1\r\n\
             Host: localhost\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Protocol: api.iterm2.com\r\n\
             Origin: ws://localhost/\r\n\
             x-iterm2-library-version: rust 0.1\r\n\
             x-iterm2-advisory-name: imux\r\n\
             x-iterm2-disable-auth-ui: true\r\n"
        );
        if let Some(c) = &cookie {
            req.push_str(&format!("x-iterm2-cookie: {c}\r\n"));
        }
        if let Some(k) = &key {
            req.push_str(&format!("x-iterm2-key: {k}\r\n"));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).context("sending WebSocket upgrade")?;
        stream.flush()?;

        // Read HTTP 101 response headers.
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .context("reading iTerm2 WebSocket response")?;
        if !status_line.contains(" 101 ") {
            bail!("iTerm2 API rejected handshake: {}", status_line.trim());
        }
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        // Any buffered bytes after the HTTP headers aren't expected before our
        // first request; drop the BufReader and keep the underlying UnixStream.
        drop(reader);

        Ok(ApiClient { stream, next_id: 1 })
    }

    /// Sets a tab's native title override (`Session → Edit Tab Title`).
    /// Pass `""` to clear the override and revert to the session's dynamic title.
    pub fn set_tab_title(&mut self, tab_id: &str, title: &str) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        let invocation = format!("iterm2.set_title(title: {})", iterm2_encode_str(title));
        let payload = encode_invoke_method(id, tab_id, &invocation);
        write_ws_binary(&mut self.stream, &payload)?;

        // Wait for the matching response id (skip any spontaneous notifications).
        loop {
            let frame = read_ws_message(&mut self.stream)?;
            match decode_invoke_response(&frame, id)? {
                Some(()) => return Ok(()),
                None => continue,
            }
        }
    }
}

fn cookie_and_key() -> Result<(Option<String>, Option<String>)> {
    if let Ok(c) = std::env::var("ITERM2_COOKIE")
        && !c.is_empty()
    {
        let k = std::env::var("ITERM2_KEY").ok().filter(|s| !s.is_empty());
        return Ok((Some(c), k));
    }
    let out = Command::new("osascript")
        .args([
            "-e",
            "tell application \"iTerm2\" to request cookie and key for app named \"imux\"",
        ])
        .output()
        .context("requesting iTerm2 API cookie via osascript")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("requesting iTerm2 API cookie failed: {err}");
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut parts = s.split_whitespace();
    let cookie = parts.next().map(str::to_string);
    let key = parts.next().map(str::to_string);
    Ok((cookie, key))
}

fn iterm2_encode_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

// --- Minimal Protobuf wire encoding/decoding for api.proto ---

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            buf.push(byte);
            break;
        }
        buf.push(byte | 0x80);
    }
}

fn push_tag(buf: &mut Vec<u8>, field: u32, wire_type: u8) {
    push_varint(buf, ((field as u64) << 3) | (wire_type as u64));
}

fn push_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    push_tag(buf, field, 2);
    push_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

/// Encodes:
/// `ClientOriginatedMessage { id = req_id, invoke_function_request = { method = { receiver }, invocation, timeout = -1.0 } }`
fn encode_invoke_method(req_id: i64, receiver: &str, invocation: &str) -> Vec<u8> {
    // InvokeFunctionRequest.Method { receiver = 1 }
    let mut method = Vec::new();
    push_bytes(&mut method, 1, receiver.as_bytes());

    // InvokeFunctionRequest { invocation = 5, timeout = 6, method = 7 }
    let mut ifr = Vec::new();
    push_bytes(&mut ifr, 5, invocation.as_bytes());
    push_tag(&mut ifr, 6, 1); // fixed64 double
    ifr.extend_from_slice(&(-1.0f64).to_le_bytes());
    push_bytes(&mut ifr, 7, &method);

    // ClientOriginatedMessage { id = 1, invoke_function_request = 132 }
    let mut msg = Vec::new();
    push_tag(&mut msg, 1, 0);
    push_varint(&mut msg, req_id as u64);
    push_bytes(&mut msg, 132, &ifr);
    msg
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() {
            bail!("truncated protobuf varint");
        }
        let b = buf[*pos];
        *pos += 1;
        out |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(out);
        }
        shift += 7;
        if shift >= 64 {
            bail!("protobuf varint overflow");
        }
    }
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u8) -> Result<()> {
    match wire_type {
        0 => {
            read_varint(buf, pos)?;
        }
        1 => {
            if *pos + 8 > buf.len() {
                bail!("truncated protobuf fixed64");
            }
            *pos += 8;
        }
        2 => {
            let len = read_varint(buf, pos)? as usize;
            if *pos + len > buf.len() {
                bail!("truncated protobuf bytes");
            }
            *pos += len;
        }
        5 => {
            if *pos + 4 > buf.len() {
                bail!("truncated protobuf fixed32");
            }
            *pos += 4;
        }
        _ => bail!("unsupported protobuf wire type {wire_type}"),
    }
    Ok(())
}

/// Decodes a `ServerOriginatedMessage`. Returns `Ok(None)` if it is an
/// unrelated notification or different request id; `Ok(Some(()))` on success.
fn decode_invoke_response(buf: &[u8], expected_id: i64) -> Result<Option<()>> {
    let mut pos = 0;
    let mut id: Option<i64> = None;
    let mut outer_error: Option<String> = None;
    let mut ifr_bytes: Option<&[u8]> = None;

    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 0x7) as u8;
        match (field, wire) {
            (1, 0) => id = Some(read_varint(buf, &mut pos)? as i64),
            (2, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    bail!("truncated ServerOriginatedMessage.error");
                }
                outer_error = Some(String::from_utf8_lossy(&buf[pos..pos + len]).into_owned());
                pos += len;
            }
            (132, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    bail!("truncated InvokeFunctionResponse");
                }
                ifr_bytes = Some(&buf[pos..pos + len]);
                pos += len;
            }
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }

    if id != Some(expected_id) {
        return Ok(None);
    }
    if let Some(err) = outer_error {
        bail!("iTerm2 API error: {err}");
    }
    let Some(ifr) = ifr_bytes else {
        bail!("iTerm2 API returned no invoke_function_response");
    };

    // InvokeFunctionResponse { error = 1, success = 2 }
    let mut ipos = 0;
    while ipos < ifr.len() {
        let tag = read_varint(ifr, &mut ipos)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 0x7) as u8;
        match (field, wire) {
            (1, 2) => {
                let len = read_varint(ifr, &mut ipos)? as usize;
                if ipos + len > ifr.len() {
                    bail!("truncated InvokeFunctionResponse.Error");
                }
                let err_msg = decode_ifr_error(&ifr[ipos..ipos + len])?;
                bail!("iTerm2 set_title failed: {err_msg}");
            }
            (2, 2) => return Ok(Some(())),
            _ => skip_field(ifr, &mut ipos, wire)?,
        }
    }
    Ok(Some(()))
}

fn decode_ifr_error(buf: &[u8]) -> Result<String> {
    let mut pos = 0;
    let mut status: Option<u64> = None;
    let mut reason: Option<String> = None;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 0x7) as u8;
        match (field, wire) {
            (1, 0) => status = Some(read_varint(buf, &mut pos)?),
            (2, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    bail!("truncated error_reason");
                }
                reason = Some(String::from_utf8_lossy(&buf[pos..pos + len]).into_owned());
                pos += len;
            }
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Ok(reason.unwrap_or_else(|| format!("status {:?}", status)))
}

// --- Minimal RFC 6455 WebSocket binary framing ---

fn write_ws_binary(stream: &mut impl Write, payload: &[u8]) -> Result<()> {
    let mask = random_mask();
    let mut header = Vec::with_capacity(14);
    header.push(0x82); // FIN=1, opcode=2 (binary)
    let len = payload.len();
    if len < 126 {
        header.push(0x80 | (len as u8));
    } else if len <= 0xffff {
        header.push(0x80 | 126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(0x80 | 127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    header.extend_from_slice(&mask);
    stream.write_all(&header)?;

    let mut masked = payload.to_vec();
    for (i, b) in masked.iter_mut().enumerate() {
        *b ^= mask[i & 3];
    }
    stream.write_all(&masked)?;
    stream.flush()?;
    Ok(())
}

fn read_ws_message(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut full = Vec::new();
    loop {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).context("reading WebSocket frame header")?;
        let fin = (head[0] & 0x80) != 0;
        let opcode = head[0] & 0x0f;
        let masked = (head[1] & 0x80) != 0;
        let len_code = head[1] & 0x7f;
        let len: usize = match len_code {
            0..=125 => len_code as usize,
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext)?;
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext)?;
                u64::from_be_bytes(ext) as usize
            }
            _ => unreachable!(),
        };
        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m)?;
            Some(m)
        } else {
            None
        };
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body)?;
        if let Some(m) = mask {
            for (i, b) in body.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        match opcode {
            0x8 => bail!("iTerm2 closed the API WebSocket connection"),
            0x9 | 0xa => continue, // ignore ping/pong frames
            _ => {
                full.extend_from_slice(&body);
                if fin {
                    return Ok(full);
                }
            }
        }
    }
}

fn random_mask() -> [u8; 4] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = (nanos as u32) ^ (std::process::id().wrapping_mul(2654435761));
    seed.to_le_bytes()
}

fn make_ws_key() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut raw = [0u8; 16];
    raw[..16].copy_from_slice(&nanos.to_le_bytes());
    let pid = std::process::id().to_le_bytes();
    for i in 0..4 {
        raw[i] ^= pid[i];
    }
    base64_encode(&raw)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_iterm2_strings() {
        assert_eq!(iterm2_encode_str("api"), "\"api\"");
        assert_eq!(iterm2_encode_str(r#"a "b" \c"#), r#""a \"b\" \\c""#);
        assert_eq!(iterm2_encode_str(""), "\"\"");
    }

    #[test]
    fn encodes_and_decodes_protobuf_messages() {
        let req = encode_invoke_method(7, "2", "iterm2.set_title(title: \"api\")");
        // Verify tag 1 (id=7) at start and field 132 present.
        assert_eq!(&req[..2], &[0x08, 7]);
        assert!(req.windows(2).any(|w| w == [0xa2, 0x08]));

        // Build ServerOriginatedMessage { id = 7, invoke_function_response = { success = { json_result = "null" } } }
        let mut success = Vec::new();
        push_bytes(&mut success, 1, b"null");
        let mut ifr = Vec::new();
        push_bytes(&mut ifr, 2, &success);
        let mut resp = Vec::new();
        push_tag(&mut resp, 1, 0);
        push_varint(&mut resp, 7);
        push_bytes(&mut resp, 132, &ifr);

        assert_eq!(decode_invoke_response(&resp, 7).unwrap(), Some(()));
        assert_eq!(decode_invoke_response(&resp, 8).unwrap(), None);

        // Error disposition.
        let mut err = Vec::new();
        push_tag(&mut err, 1, 0);
        push_varint(&mut err, 2);
        push_bytes(&mut err, 2, b"No such tab");
        let mut ifr_err = Vec::new();
        push_bytes(&mut ifr_err, 1, &err);
        let mut resp_err = Vec::new();
        push_tag(&mut resp_err, 1, 0);
        push_varint(&mut resp_err, 7);
        push_bytes(&mut resp_err, 132, &ifr_err);

        let e = decode_invoke_response(&resp_err, 7).unwrap_err().to_string();
        assert!(e.contains("No such tab"), "{e}");
    }

    #[test]
    fn round_trips_websocket_binary_frames() {
        let payload = b"hello iterm2 api";
        let mut wire = Vec::new();
        write_ws_binary(&mut wire, payload).unwrap();
        let decoded = read_ws_message(&mut wire.as_slice()).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn encodes_base64() {
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }
}
