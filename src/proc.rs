//! What imux needs to know about processes on macOS, read via sysctl and libproc.
//!
//! Everything here answers "unknown" (None or empty) rather than failing: a
//! process can exit between two reads, and one unreadable process must never
//! stop a whole snapshot.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Summary of one running process from `libproc`.
#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub tdev: u32,
    pub tpgid: u32,
    /// Start time in microseconds since the Unix epoch.
    pub start_time_us: u64,
    pub is_zombie: bool,
}

/// A point-in-time snapshot of the system's process table.
#[derive(Debug, Default)]
pub struct ProcessTable {
    entries: Vec<ProcEntry>,
}

/// Processes associated with one terminal tty.
#[derive(Debug, Default)]
pub struct TtyProcesses {
    /// The shell (or root command) started in the pane, if found.
    pub shell_cmdline: Vec<String>,
    pub shell_cwd: Option<String>,
    /// Processes in the tty's foreground process group, outermost first.
    pub foreground: Vec<ForegroundProc>,
}

#[derive(Debug, Clone)]
pub struct ForegroundProc {
    pub pid: u32,
    pub cmdline: Vec<String>,
    pub cwd: String,
}

impl ProcessTable {
    pub fn capture() -> ProcessTable {
        ProcessTable { entries: all_entries() }
    }

    /// Finds the shell and foreground process group attached to `tty` (e.g. `/dev/ttys001`).
    pub fn for_tty(&self, tty: &str) -> TtyProcesses {
        let Some(rdev) = tty_rdev(tty) else {
            return TtyProcesses::default();
        };
        let on_tty: Vec<&ProcEntry> = self.entries.iter().filter(|e| !e.is_zombie && e.tdev == rdev).collect();
        if on_tty.is_empty() {
            return TtyProcesses::default();
        }

        let tty_pids: HashSet<u32> = on_tty.iter().map(|e| e.pid).collect();

        // Pick the foreground process group reported by the kernel for this tty.
        let tpgid = on_tty.iter().map(|e| e.tpgid).find(|&g| g > 0).unwrap_or(0);

        let fg_entries: Vec<&ProcEntry> = if tpgid > 0 {
            on_tty.iter().copied().filter(|e| e.pgid == tpgid).collect()
        } else {
            Vec::new()
        };
        let ordered_fg = order_outermost_first(&fg_entries);
        let foreground: Vec<ForegroundProc> = ordered_fg
            .into_iter()
            .filter_map(|e| {
                let cmdline = cmdline(e.pid)?;
                let cwd = cwd(e.pid).unwrap_or_default();
                Some(ForegroundProc {
                    pid: e.pid,
                    cmdline,
                    cwd,
                })
            })
            .collect();

        // Find the pane's shell: the root process on the tty whose parent is
        // outside the tty (not orphaned to launchd/pid 1). If that root is
        // `/usr/bin/login`, step down to its child shell.
        let mut roots: Vec<&ProcEntry> = on_tty
            .iter()
            .copied()
            .filter(|e| e.ppid != 1 && !tty_pids.contains(&e.ppid))
            .collect();
        roots.sort_by_key(|e| (e.start_time_us, e.pid));

        let shell_entry = roots.first().copied().map(|root| {
            let root_cmd = cmdline(root.pid).unwrap_or_default();
            let is_login = root_cmd
                .first()
                .map(|a| a.rsplit('/').next().unwrap_or(a) == "login")
                .unwrap_or(false);
            if is_login {
                let mut children: Vec<&ProcEntry> = on_tty.iter().copied().filter(|e| e.ppid == root.pid).collect();
                children.sort_by_key(|e| (e.start_time_us, e.pid));
                children.first().copied().unwrap_or(root)
            } else {
                root
            }
        });

        let (shell_cmdline, shell_cwd) = match shell_entry {
            Some(s) => {
                let mut cmd = cmdline(s.pid).unwrap_or_default();
                // On macOS, login shells have argv[0] = "-zsh" without a path;
                // resolve the executable path so resuming works even with a
                // minimal PATH.
                if let Some(first) = cmd.first_mut()
                    && !first.contains('/')
                    && let Some(exe) = exe_path(s.pid)
                {
                    *first = exe;
                }
                (cmd, cwd(s.pid))
            }
            None => (Vec::new(), None),
        };

        TtyProcesses {
            shell_cmdline,
            shell_cwd,
            foreground,
        }
    }
}

/// Orders processes outermost-first (ancestors before descendants), breaking ties
/// by start time then pid.
fn order_outermost_first<'a>(procs: &[&'a ProcEntry]) -> Vec<&'a ProcEntry> {
    let by_pid: HashMap<u32, &'a ProcEntry> = procs.iter().map(|e| (e.pid, *e)).collect();
    let depth = |mut pid: u32| -> usize {
        let mut d = 0;
        let mut seen = HashSet::new();
        while let Some(e) = by_pid.get(&pid) {
            if !by_pid.contains_key(&e.ppid) || !seen.insert(e.ppid) {
                break;
            }
            d += 1;
            pid = e.ppid;
        }
        d
    };
    let mut out = procs.to_vec();
    out.sort_by_key(|e| (depth(e.pid), e.start_time_us, e.pid));
    out
}

#[cfg(unix)]
fn tty_rdev(tty: &str) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if tty.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(tty).ok()?;
    Some(meta.rdev() as u32)
}

#[cfg(not(unix))]
fn tty_rdev(_tty: &str) -> Option<u32> {
    None
}

struct ProcArgs {
    argv: Vec<String>,
    env: Vec<(String, String)>,
}

/// Parses a macOS `KERN_PROCARGS2` buffer into `(argv, env)`.
fn parse_procargs2(buf: &[u8]) -> Option<ProcArgs> {
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let argc = argc as usize;
    let mut i = 4;
    // Skip exec_path up to its terminating NUL.
    while i < buf.len() && buf[i] != 0 {
        i += 1;
    }
    // Skip trailing NUL alignment padding after exec_path.
    while i < buf.len() && buf[i] == 0 {
        i += 1;
    }

    let mut argv = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        if i >= buf.len() {
            break;
        }
        let start = i;
        while i < buf.len() && buf[i] != 0 {
            i += 1;
        }
        argv.push(String::from_utf8_lossy(&buf[start..i]).into_owned());
        if i < buf.len() {
            i += 1; // skip NUL
        }
    }

    let mut env = Vec::new();
    while i < buf.len() {
        if buf[i] == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < buf.len() && buf[i] != 0 {
            i += 1;
        }
        let entry = String::from_utf8_lossy(&buf[start..i]);
        if let Some((k, v)) = entry.split_once('=') {
            env.push((k.to_string(), v.to_string()));
        }
        if i < buf.len() {
            i += 1;
        }
    }

    (!argv.is_empty()).then_some(ProcArgs { argv, env })
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::CStr;
    use std::mem;
    use std::path::PathBuf;
    use std::ptr;

    use super::{ProcEntry, parse_procargs2};

    const SZOMB: u32 = 5;
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: libc::off_t,
        fi_type: i32,
        fi_guardflags: u32,
    }

    #[repr(C)]
    struct VnodeFdInfoWithPath {
        pfi: ProcFileInfo,
        pvip: libc::vnode_info_path,
    }

    fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
        let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
        let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is properly sized for PROC_PIDTBSDINFO.
        let ret = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if ret <= 0 || info.pbi_pid != pid {
            return None;
        }
        Some(info)
    }

    pub fn pids() -> Vec<u32> {
        // SAFETY: querying count with null buffer.
        let needed = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
        if needed <= 0 {
            return Vec::new();
        }
        let capacity = (needed as usize) + 64;
        let mut buf: Vec<libc::pid_t> = vec![0; capacity];
        // SAFETY: `buf` has space for `capacity` pid_t values.
        let count = unsafe {
            libc::proc_listallpids(
                buf.as_mut_ptr().cast(),
                (capacity * mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if count <= 0 {
            return Vec::new();
        }
        buf.truncate(count as usize);
        buf.into_iter()
            .filter_map(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0)
            .collect()
    }

    pub fn all_entries() -> Vec<ProcEntry> {
        pids()
            .into_iter()
            .filter_map(|pid| {
                let info = bsd_info(pid)?;
                Some(ProcEntry {
                    pid: info.pbi_pid,
                    ppid: info.pbi_ppid,
                    pgid: info.pbi_pgid,
                    tdev: info.e_tdev,
                    tpgid: info.e_tpgid,
                    start_time_us: info
                        .pbi_start_tvsec
                        .saturating_mul(1_000_000)
                        .saturating_add(info.pbi_start_tvusec),
                    is_zombie: info.pbi_status == SZOMB,
                })
            })
            .collect()
    }

    pub fn start_time_us(pid: u32) -> Option<u64> {
        let info = bsd_info(pid)?;
        if info.pbi_status == SZOMB {
            return None;
        }
        Some(
            info.pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        )
    }

    fn sysctl_string(name: &CStr) -> Option<String> {
        let mut size: libc::size_t = 0;
        // SAFETY: standard sysctlbyname size query.
        let rc = unsafe { libc::sysctlbyname(name.as_ptr(), ptr::null_mut(), &mut size, ptr::null_mut(), 0) };
        if rc != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` is sized to `size`.
        let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut size, ptr::null_mut(), 0) };
        if rc != 0 {
            return None;
        }
        buf.truncate(size);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf8(buf).ok().filter(|s| !s.is_empty())
    }

    pub fn boot_id() -> Option<String> {
        sysctl_string(c"kern.bootsessionuuid")
    }

    pub fn hostname() -> Option<String> {
        sysctl_string(c"kern.hostname")
    }

    fn procargs2_raw(pid: u32) -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
        let mut size: libc::size_t = 0;
        // SAFETY: standard sysctl size query.
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, ptr::null_mut(), &mut size, ptr::null_mut(), 0) };
        if rc != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` is sized to `size`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(size);
        Some(buf)
    }

    pub fn cmdline(pid: u32) -> Option<Vec<String>> {
        let raw = procargs2_raw(pid)?;
        parse_procargs2(&raw).map(|p| p.argv)
    }

    pub fn environ_var(pid: u32, name: &str) -> Option<String> {
        let raw = procargs2_raw(pid)?;
        parse_procargs2(&raw)?
            .env
            .into_iter()
            .find_map(|(k, v)| (k == name).then_some(v))
    }

    pub fn exe_path(pid: u32) -> Option<String> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: `buf` has PROC_PIDPATHINFO_MAXSIZE bytes.
        let len = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            return None;
        }
        buf.truncate(len as usize);
        String::from_utf8(buf).ok().filter(|s| !s.is_empty())
    }

    pub fn cwd(pid: u32) -> Option<String> {
        let mut info: libc::proc_vnodepathinfo = unsafe { mem::zeroed() };
        let size = mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        // SAFETY: `info` is properly sized for PROC_PIDVNODEPATHINFO.
        let ret = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size,
            )
        };
        if ret <= 0 {
            return None;
        }
        // SAFETY: `vip_path` is a NUL-terminated fixed-size char array.
        let path = unsafe { CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast::<libc::c_char>()) };
        let s = path.to_string_lossy().into_owned();
        (!s.is_empty()).then_some(s)
    }

    pub fn open_files(pid: u32) -> Vec<PathBuf> {
        // SAFETY: querying buffer size with null pointer.
        let needed = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
        if needed <= 0 {
            return Vec::new();
        }
        let fd_size = mem::size_of::<libc::proc_fdinfo>();
        let capacity = (needed as usize / fd_size) + 16;
        let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(capacity);
        // SAFETY: `fds` has capacity for `capacity * fd_size` bytes.
        let ret = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (capacity * fd_size) as i32,
            )
        };
        if ret <= 0 {
            return Vec::new();
        }
        let count = ret as usize / fd_size;
        // SAFETY: `proc_pidinfo` wrote `count` entries.
        unsafe { fds.set_len(count) };

        let mut out = Vec::new();
        let vnode_size = mem::size_of::<VnodeFdInfoWithPath>() as i32;
        for fd in fds {
            if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                continue;
            }
            let mut vinfo: VnodeFdInfoWithPath = unsafe { mem::zeroed() };
            // SAFETY: `vinfo` is properly sized for PROC_PIDFDVNODEPATHINFO.
            let n = unsafe {
                libc::proc_pidfdinfo(
                    pid as i32,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&mut vinfo as *mut VnodeFdInfoWithPath).cast(),
                    vnode_size,
                )
            };
            if n <= 0 {
                continue;
            }
            // SAFETY: `vip_path` is a NUL-terminated fixed-size char array.
            let cstr = unsafe { CStr::from_ptr(vinfo.pvip.vip_path.as_ptr().cast::<libc::c_char>()) };
            let s = cstr.to_string_lossy();
            if !s.is_empty() {
                out.push(PathBuf::from(s.into_owned()));
            }
        }
        out
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::path::PathBuf;

    use super::ProcEntry;

    pub fn all_entries() -> Vec<ProcEntry> {
        Vec::new()
    }
    pub fn pids() -> Vec<u32> {
        Vec::new()
    }
    pub fn start_time_us(_pid: u32) -> Option<u64> {
        None
    }
    pub fn boot_id() -> Option<String> {
        None
    }
    pub fn hostname() -> Option<String> {
        None
    }
    pub fn cmdline(_pid: u32) -> Option<Vec<String>> {
        None
    }
    pub fn environ_var(_pid: u32, _name: &str) -> Option<String> {
        None
    }
    pub fn exe_path(_pid: u32) -> Option<String> {
        None
    }
    pub fn cwd(_pid: u32) -> Option<String> {
        None
    }
    pub fn open_files(_pid: u32) -> Vec<PathBuf> {
        Vec::new()
    }
}

pub fn all_entries() -> Vec<ProcEntry> {
    imp::all_entries()
}

pub fn pids() -> Vec<u32> {
    imp::pids()
}

pub fn start_time_us(pid: u32) -> Option<u64> {
    imp::start_time_us(pid)
}

pub fn boot_id() -> Option<String> {
    imp::boot_id()
}

pub fn hostname() -> Option<String> {
    imp::hostname()
}

pub fn cmdline(pid: u32) -> Option<Vec<String>> {
    imp::cmdline(pid)
}

pub fn environ_var(pid: u32, name: &str) -> Option<String> {
    imp::environ_var(pid, name)
}

pub fn exe_path(pid: u32) -> Option<String> {
    imp::exe_path(pid)
}

pub fn cwd(pid: u32) -> Option<String> {
    imp::cwd(pid)
}

pub fn open_files(pid: u32) -> Vec<PathBuf> {
    imp::open_files(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_procargs2_buffer() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2i32.to_ne_bytes());
        buf.extend_from_slice(b"/usr/local/bin/claude\0\0\0");
        buf.extend_from_slice(b"claude\0--model\0");
        buf.extend_from_slice(b"HOME=/Users/me\0CLAUDE_CONFIG_DIR=/Users/me/.claude-work\0");

        let parsed = parse_procargs2(&buf).unwrap();
        assert_eq!(parsed.argv, ["claude", "--model"]);
        assert_eq!(
            parsed.env,
            [
                ("HOME".to_string(), "/Users/me".to_string()),
                ("CLAUDE_CONFIG_DIR".to_string(), "/Users/me/.claude-work".to_string()),
            ]
        );
    }

    #[test]
    fn orders_foreground_outermost_first() {
        let child = ProcEntry {
            pid: 20,
            ppid: 10,
            pgid: 10,
            tdev: 1,
            tpgid: 10,
            start_time_us: 200,
            is_zombie: false,
        };
        let parent = ProcEntry {
            pid: 10,
            ppid: 5,
            pgid: 10,
            tdev: 1,
            tpgid: 10,
            start_time_us: 100,
            is_zombie: false,
        };
        let grandchild = ProcEntry {
            pid: 30,
            ppid: 20,
            pgid: 10,
            tdev: 1,
            tpgid: 10,
            start_time_us: 300,
            is_zombie: false,
        };
        let ordered = order_outermost_first(&[&grandchild, &child, &parent]);
        let pids: Vec<u32> = ordered.into_iter().map(|e| e.pid).collect();
        assert_eq!(pids, [10, 20, 30]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_own_process() {
        let me = std::process::id();
        assert!(cmdline(me).is_some());
        assert!(start_time_us(me).is_some());
        assert!(boot_id().is_some());
        assert!(cwd(me).is_some());
        assert!(pids().contains(&me));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sees_open_file() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let canonical = tmp.path().canonicalize().unwrap();
        let open = open_files(std::process::id());
        assert!(
            open.iter().any(|p| p == &canonical || p == tmp.path()),
            "expected {} in {open:?}",
            canonical.display()
        );
    }
}
