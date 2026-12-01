//! `imux timer`: save on a schedule with a macOS launchd user agent.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};

use crate::store;

const LABEL: &str = "com.imux.save";

pub fn install(every: &str, keep: usize) -> Result<()> {
    let seconds = parse_span(every)?;
    let exe = std::env::current_exe().context("finding imux's own path")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let dir = agents_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let log_dir = store::state_dir()?;
    fs::create_dir_all(&log_dir).with_context(|| format!("creating {}", log_dir.display()))?;
    let log_path = log_dir.join("timer.log");

    let plist = dir.join(format!("{LABEL}.plist"));
    fs::write(&plist, plist_xml(&exe, keep, seconds, &log_path))
        .with_context(|| format!("writing {}", plist.display()))?;

    let target = domain_target();
    let service = format!("{target}/{LABEL}");
    let _ = launchctl(&["bootout", &service]);
    launchctl(&["bootstrap", &target, &plist.to_string_lossy()])?;

    println!(
        "saving every {every} ({seconds}s) with {} (keeping {keep})",
        exe.display()
    );
    println!("agent is at {}; `imux timer status` shows its state", plist.display());
    Ok(())
}

pub fn remove() -> Result<()> {
    let service = format!("{}/{LABEL}", domain_target());
    let _ = launchctl(&["bootout", &service]);
    let plist = agents_dir()?.join(format!("{LABEL}.plist"));
    if plist.exists() {
        fs::remove_file(&plist).with_context(|| format!("removing {}", plist.display()))?;
    }
    println!("timer removed; saved snapshots are kept");
    Ok(())
}

pub fn status() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("imux timer uses launchd, which is macOS only");
    }
    let plist = agents_dir()?.join(format!("{LABEL}.plist"));
    if !plist.exists() {
        println!("timer is not installed — run `imux timer install`");
        return Ok(());
    }
    let service = format!("{}/{LABEL}", domain_target());
    let out = Command::new("launchctl")
        .args(["print", &service])
        .output()
        .context("running launchctl")?;
    if !out.status.success() {
        println!("plist exists at {} but agent is not loaded", plist.display());
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    println!("agent: {LABEL} ({})", plist.display());
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("state =")
            || trimmed.starts_with("runs =")
            || trimmed.starts_with("last exit code =")
            || trimmed.starts_with("run interval =")
        {
            println!("  {trimmed}");
        }
    }
    if let Ok(st) = store::Store::open_default()
        && let Ok(entries) = st.list()
        && let Some(last) = entries.first()
    {
        println!(
            "  last snapshot: {} ({})",
            last.snapshot
                .taken_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S"),
            last.snapshot.reason
        );
    }
    Ok(())
}

fn domain_target() -> String {
    // SAFETY: `getuid` has no preconditions and never fails.
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
}

fn launchctl(args: &[&str]) -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("imux timer uses launchd, which is macOS only");
    }
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .context("running launchctl")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("launchctl {} failed: {err}", args.join(" "));
    }
    Ok(())
}

fn agents_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(PathBuf::from(home).join("Library/LaunchAgents"))
}

/// Parses a human time span such as `1h`, `30min`, `2h 30min`, or `90s` into
/// seconds for launchd's `StartInterval`.
pub fn parse_span(span: &str) -> Result<u64> {
    let s = span.trim();
    if s.is_empty() {
        bail!("{span:?} is not a time span; try 1h, 30min, or 2h 30min");
    }
    let mut total: u64 = 0;
    let mut parts = 0usize;
    for token in s.split_whitespace() {
        let split = token
            .find(|c: char| !c.is_ascii_digit())
            .ok_or_else(|| anyhow!("{span:?} is missing a unit (s, min, h, d)"))?;
        if split == 0 {
            bail!("{span:?} is not a time span; try 1h, 30min, or 2h 30min");
        }
        let n: u64 = token[..split]
            .parse()
            .map_err(|_| anyhow!("invalid number in {span:?}"))?;
        let unit = &token[split..];
        let mult: u64 = match unit {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86400,
            _ => bail!("unknown time unit {unit:?} in {span:?}; use s, min, h, or d"),
        };
        total = total
            .checked_add(n.checked_mul(mult).ok_or_else(|| anyhow!("time span too large"))?)
            .ok_or_else(|| anyhow!("time span too large"))?;
        parts += 1;
    }
    if parts == 0 || total == 0 {
        bail!("{span:?} must be greater than 0");
    }
    Ok(total)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn plist_xml(exe: &Path, keep: usize, interval_secs: u64, log_path: &Path) -> String {
    let exe = xml_escape(&exe.display().to_string());
    let log = xml_escape(&log_path.display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{exe}</string>\n\
         \t\t<string>save</string>\n\
         \t\t<string>--timer</string>\n\
         \t\t<string>--keep</string>\n\
         \t\t<string>{keep}</string>\n\
         \t</array>\n\
         \t<key>StartInterval</key>\n\
         \t<integer>{interval_secs}</integer>\n\
         \t<key>StandardErrorPath</key>\n\
         \t<string>{log}</string>\n\
         </dict>\n\
         </plist>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_valid_plist() {
        let xml = plist_xml(
            Path::new("/opt/imux & tools/imux"),
            24,
            3600,
            Path::new("/Users/me/.local/state/imux/timer.log"),
        );
        assert!(xml.contains("<string>/opt/imux &amp; tools/imux</string>"), "{xml}");
        assert!(xml.contains("<string>24</string>"), "{xml}");
        assert!(xml.contains("<integer>3600</integer>"), "{xml}");
        assert!(xml.contains("<string>com.imux.save</string>"), "{xml}");
    }

    #[test]
    fn parses_spans() {
        assert_eq!(parse_span("1h").unwrap(), 3600);
        assert_eq!(parse_span("30min").unwrap(), 1800);
        assert_eq!(parse_span("30m").unwrap(), 1800);
        assert_eq!(parse_span("2h 30min").unwrap(), 9000);
        assert_eq!(parse_span("90s").unwrap(), 90);
        assert_eq!(parse_span("1d").unwrap(), 86400);

        for bad in ["", "0s", "h", "10", "1h; rm", "1h\nfoo"] {
            assert!(parse_span(bad).is_err(), "{bad:?}");
        }
    }
}
