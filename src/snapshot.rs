//! A snapshot: everything needed to rebuild iTerm2's windows, tabs, and split
//! panes and resume the agents in them, plus iTerm2's raw query output
//! verbatim, so nothing reported is lost even if imux does not use it yet.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent;
use crate::iterm::layout::{self, PaneRect, SplitNode};
use crate::iterm::{self, Client};
use crate::proc::{self, ProcessTable};

/// Bumped when a change would stop an older imux from reading a snapshot.
pub const FORMAT: u32 = 1;

/// The tab name `imux tab name` records as an iTerm2 user variable on the tab's
/// sessions (`user.imux_tab_name`).
#[allow(dead_code)]
pub const TAB_NAME_VAR: &str = "user.imux_tab_name";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: u32,
    pub imux_version: String,
    pub taken_at: DateTime<Utc>,
    #[serde(default)]
    pub hostname: Option<String>,
    /// What took it: `manual` or `timer`.
    pub reason: String,
    /// The iTerm2 process, when it could be identified.
    #[serde(default)]
    pub process: Option<ProcessIdentity>,
    pub os_windows: Vec<OsWindow>,
    /// iTerm2's raw query output, unmodified.
    pub raw: Value,
}

/// A process, named so that a reused pid or a reboot never matches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time_us: u64,
    pub boot_id: String,
}

impl ProcessIdentity {
    pub fn of(pid: u32) -> Option<ProcessIdentity> {
        Some(ProcessIdentity {
            pid,
            start_time_us: proc::start_time_us(pid)?,
            boot_id: proc::boot_id()?,
        })
    }

    /// Whether this exact process is still running.
    pub fn is_running(&self) -> bool {
        ProcessIdentity::of(self.pid).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsWindow {
    pub id: i64,
    pub is_active: bool,
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tab {
    pub id: String,
    /// The title iTerm2 showed. Informational: only `name` is restored.
    pub title: String,
    /// A custom name given with `imux tab name` or iTerm2's Edit Tab Title,
    /// restored as the tab's title.
    #[serde(default)]
    pub name: Option<String>,
    pub is_active: bool,
    /// Binary split tree reconstructed from iTerm2's pane geometry.
    #[serde(default)]
    pub split_tree: Option<SplitNode>,
    pub panes: Vec<Pane>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pane {
    pub id: String,
    pub title: String,
    pub cwd: String,
    /// What iTerm2 started in the pane, usually a shell.
    pub cmdline: Vec<String>,
    /// iTerm2 profile name.
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub cols: u32,
    #[serde(default)]
    pub rows: u32,
    pub is_focused: bool,
    /// What was running in it, outermost first.
    #[serde(default)]
    pub foreground: Vec<Process>,
    /// The agent session running in the pane, if any.
    #[serde(default)]
    pub agent: Option<agent::Session>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub cmdline: Vec<String>,
    pub cwd: String,
}

impl Snapshot {
    /// Takes a snapshot of the running iTerm2.
    pub fn capture(client: &Client, reason: &str) -> anyhow::Result<Snapshot> {
        let raw = client.ls()?;
        let parsed = iterm::ls::parse(&raw)?;
        let table = ProcessTable::capture();
        let process = parsed.pid.and_then(ProcessIdentity::of);

        let regular: Vec<_> = parsed.windows.iter().filter(|w| !w.is_hotkey_window).collect();
        let windows_to_save: Vec<&iterm::ls::Window> = if regular.is_empty() {
            parsed.windows.iter().collect()
        } else {
            regular
        };

        let os_windows: Vec<OsWindow> = windows_to_save
            .into_iter()
            .filter(|w| !w.tabs.is_empty())
            .map(|w| OsWindow::from_ls(w, &table))
            .collect();

        anyhow::ensure!(!os_windows.is_empty(), "iTerm2 has no open windows or tabs");

        Ok(Snapshot {
            format: FORMAT,
            imux_version: env!("CARGO_PKG_VERSION").to_string(),
            taken_at: Utc::now(),
            hostname: proc::hostname(),
            reason: reason.to_string(),
            process,
            os_windows,
            raw,
        })
    }

    pub fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.os_windows.iter().flat_map(|o| &o.tabs)
    }

    pub fn panes(&self) -> impl Iterator<Item = &Pane> {
        self.tabs().flat_map(|t| &t.panes)
    }

    pub fn agents(&self) -> impl Iterator<Item = &agent::Session> {
        self.panes().filter_map(|p| p.agent.as_ref())
    }

    /// Whether this snapshot was taken of an iTerm2 process that is still running.
    pub fn of_running_iterm(&self) -> bool {
        self.process.as_ref().is_some_and(ProcessIdentity::is_running)
    }

    /// What a restore would rebuild, without ids, timestamps, or dynamic
    /// titles, so two snapshots of an unchanged iTerm2 compare equal.
    pub fn fingerprint(&self) -> Value {
        let tabs: Vec<Value> = self
            .tabs()
            .map(|t| {
                let panes: Vec<Value> = t
                    .panes
                    .iter()
                    .map(|p| {
                        json!({
                            "cwd": p.cwd,
                            "profile": p.profile,
                            "agent": p.agent.as_ref().map(|a| (&a.kind, &a.session_id)),
                        })
                    })
                    .collect();
                json!({
                    "name": t.name,
                    "split_tree": t.split_tree.as_ref().map(SplitNode::fingerprint),
                    "panes": panes,
                })
            })
            .collect();
        Value::Array(tabs)
    }
}

impl OsWindow {
    fn from_ls(w: &iterm::ls::Window, table: &ProcessTable) -> OsWindow {
        let tabs = w
            .tabs
            .iter()
            .map(|t| {
                let is_active = w.active_tab_index == Some(t.index);
                Tab::from_ls(t, is_active, table)
            })
            .collect();
        OsWindow {
            id: w.id,
            is_active: w.frontmost,
            tabs,
        }
    }
}

impl Tab {
    fn from_ls(t: &iterm::ls::Tab, is_active: bool, table: &ProcessTable) -> Tab {
        let panes: Vec<Pane> = t
            .sessions
            .iter()
            .map(|s| Pane::from_ls(s, s.id == t.active_session_id, table))
            .collect();
        let rects: Vec<PaneRect<'_>> = panes
            .iter()
            .map(|p| PaneRect {
                id: &p.id,
                cols: p.cols,
                rows: p.rows,
            })
            .collect();
        let split_tree = layout::infer(&rects);
        let name = t
            .title_override
            .as_deref()
            .filter(|n| !n.is_empty())
            .or_else(|| t.imux_tab_name.as_deref().filter(|n| !n.is_empty()))
            .map(str::to_string);
        Tab {
            id: t.id.clone(),
            title: t.title.clone(),
            name,
            is_active,
            split_tree,
            panes,
        }
    }

    /// The pane that had focus in this tab.
    pub fn focused(&self) -> Option<&Pane> {
        self.panes.iter().find(|p| p.is_focused).or(self.panes.first())
    }

    /// Short description of this tab's layout (e.g. `single`, `2v`, `splits`).
    pub fn layout_summary(&self) -> String {
        match &self.split_tree {
            Some(tree) => tree.summary(),
            None if self.panes.len() <= 1 => "single".to_string(),
            None => format!("{} panes", self.panes.len()),
        }
    }
}

impl Pane {
    fn from_ls(s: &iterm::ls::Session, is_focused: bool, table: &ProcessTable) -> Pane {
        let tty_procs = table.for_tty(&s.tty);
        let foreground: Vec<Process> = tty_procs
            .foreground
            .into_iter()
            .map(|p| Process {
                pid: p.pid,
                cmdline: p.cmdline,
                cwd: p.cwd,
            })
            .collect();
        let agent = foreground.iter().find_map(|p| agent::detect(p.pid, &p.cmdline));
        // An agent's own directory is where it must be resumed; the shell's can
        // differ if the process changed directories or the shell is idle.
        let cwd = agent
            .as_ref()
            .and_then(|a| foreground.iter().find(|p| p.pid == a.pid))
            .map(|p| p.cwd.clone())
            .filter(|c| !c.is_empty())
            .or_else(|| foreground.first().map(|p| p.cwd.clone()).filter(|c| !c.is_empty()))
            .or_else(|| tty_procs.shell_cwd.filter(|c| !c.is_empty()))
            .or_else(|| std::env::var("HOME").ok())
            .unwrap_or_default();

        Pane {
            id: s.id.clone(),
            title: s.name.clone(),
            cwd,
            cmdline: tty_procs.shell_cmdline,
            profile: s.profile.clone(),
            cols: s.cols,
            rows: s.rows,
            is_focused,
            foreground,
            agent,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A snapshot built from a canned iTerm2 `ls` fixture. Paths and ids are
    /// synthetic and do not depend on any running processes.
    pub fn fixture() -> Snapshot {
        let raw: Value = serde_json::from_str(include_str!("../tests/fixtures/ls.json")).unwrap();
        let parsed = iterm::ls::parse(&raw).unwrap();
        let empty = ProcessTable::default();
        let mut os_windows: Vec<OsWindow> = parsed.windows.iter().map(|w| OsWindow::from_ls(w, &empty)).collect();

        // Populate deterministic cwds and shell cmdlines on the fixture panes.
        let cwds = [
            (0, 0, "/Users/user", vec!["/bin/zsh"]),
            (1, 0, "/Users/user/src/api", vec!["/bin/zsh"]),
            (1, 1, "/Users/user/src/api", vec!["/bin/zsh"]),
            (2, 0, "/Users/user/src/web", vec!["/bin/zsh"]),
            (2, 1, "/Users/user/src/web", vec!["/bin/zsh"]),
            (2, 2, "/Users/user/src/web/docs", vec!["/bin/zsh"]),
        ];
        for (ti, pi, cwd, cmd) in cwds {
            let pane = &mut os_windows[0].tabs[ti].panes[pi];
            pane.cwd = cwd.to_string();
            pane.cmdline = cmd.into_iter().map(str::to_string).collect();
        }

        Snapshot {
            format: FORMAT,
            imux_version: "0.0.0".into(),
            taken_at: "2026-01-02T03:04:05Z".parse().unwrap(),
            hostname: Some("host".into()),
            reason: "manual".into(),
            process: None,
            os_windows,
            raw,
        }
    }

    #[test]
    fn reads_iterm_ls_and_infers_layouts() {
        let s = fixture();
        let tabs: Vec<&Tab> = s.tabs().collect();
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0].layout_summary(), "single");
        assert_eq!(tabs[1].name.as_deref(), Some("api"));
        assert!(tabs[1].is_active);
        assert_eq!(tabs[1].layout_summary(), "2v");
        assert_eq!(tabs[2].layout_summary(), "splits");
        assert_eq!(s.panes().count(), 6);
        let p = &tabs[1].panes[0];
        assert_eq!(p.cwd, "/Users/user/src/api");
        assert!(p.is_focused);
    }

    #[test]
    fn fingerprint_ignores_titles_and_ids() {
        let a = fixture();
        let mut b = fixture();
        b.taken_at = Utc::now();
        b.os_windows[0].tabs[0].title = "something else".into();
        b.os_windows[0].tabs[0].panes[0].id = "DIFFERENT-ID".into();
        assert_eq!(a.fingerprint(), b.fingerprint());

        b.os_windows[0].tabs[0].panes[0].cwd = "/elsewhere".into();
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn round_trips_through_json() {
        let s = fixture();
        let back: Snapshot = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.fingerprint(), s.fingerprint());
        assert_eq!(back.raw, s.raw);
    }

    #[test]
    fn prefers_live_title_override_over_stale_user_var() {
        let raw = iterm::ls::Tab {
            id: "1".into(),
            title: "renamed".into(),
            title_override: Some("renamed".into()),
            imux_tab_name: Some("stale".into()),
            ..Default::default()
        };
        let tab = Tab::from_ls(&raw, false, &ProcessTable::default());
        assert_eq!(tab.name.as_deref(), Some("renamed"));
    }
}
