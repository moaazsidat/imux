//! Rebuilding a snapshot in iTerm2.
//!
//! Restoring is split in two: [`plan`] turns a snapshot into the panes to
//! create and where each goes, without touching iTerm2, and [`execute`] carries
//! a plan out via iTerm2 scripting. The plan is what `imux resume --dry-run`
//! prints and what the tests check.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::agent::{self, ResumeOptions};
use crate::iterm::Client;
use crate::iterm::layout::SplitNode;
use crate::snapshot::{Snapshot, Tab};

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Resume the agent sessions; otherwise every pane gets a plain shell.
    pub agents: bool,
    pub resume: ResumeOptions,
    /// Restore tabs whose agent sessions are already running somewhere,
    /// giving those panes a plain shell instead of a second copy.
    pub force: bool,
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub os_windows: Vec<OsWindowPlan>,
    /// Tabs left out, with why.
    pub skipped: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub struct OsWindowPlan {
    pub tabs: Vec<TabPlan>,
    /// Index into `tabs` of the tab to leave active.
    pub active_tab: usize,
    pub is_active: bool,
}

#[derive(Debug, PartialEq)]
pub struct TabPlan {
    pub layout: String,
    /// Set only for a tab that had an explicit name.
    pub title: Option<String>,
    /// In creation order; `Place` refers to earlier entries by index.
    pub panes: Vec<PanePlan>,
    /// Index into `panes` of the pane to focus.
    pub focus: usize,
}

#[derive(Debug, PartialEq)]
pub struct PanePlan {
    pub cwd: String,
    pub profile: String,
    /// The shell that hosts this pane.
    pub shell: String,
    /// What agent command to run inside the shell; None is a plain shell.
    pub args: Option<Vec<String>>,
    pub env: Vec<String>,
    pub place: Place,
    /// Relative share of the tab's total width and height (0.0..=1.0).
    pub width_frac: f64,
    pub height_frac: f64,
    /// The agent session this pane resumes, as `kind id`.
    pub resumes: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    /// The tab's first pane.
    First,
    /// Splitting an earlier pane, side by side (`vertical`) or stacked.
    /// `bias` is the new pane's share of the space, in percent.
    Split { of: usize, vertical: bool, bias: u8 },
}

/// What restoring `snap` would create. `running` is the agent sessions running
/// now, as `(kind, id)`; tabs holding one are left out unless forced.
pub fn plan(snap: &Snapshot, running: &HashSet<(String, String)>, opts: Options) -> Plan {
    let mut out = Plan {
        os_windows: Vec::new(),
        skipped: Vec::new(),
    };
    for o in &snap.os_windows {
        let mut tabs = Vec::new();
        let mut active_tab = 0;
        for t in &o.tabs {
            let live: Vec<String> = t
                .panes
                .iter()
                .filter_map(|p| p.agent.as_ref())
                .filter(|a| running.contains(&(a.kind.clone(), a.session_id.clone())))
                .map(|a| format!("{} {}", a.kind, a.session_id))
                .collect();
            if !live.is_empty() && !opts.force {
                out.skipped.push(format!(
                    "tab {:?}: {} already running (--force restores it with a shell in its place)",
                    t.name.as_deref().unwrap_or(&t.title),
                    live.join(", ")
                ));
                continue;
            }
            if t.is_active {
                active_tab = tabs.len();
            }
            tabs.push(plan_tab(t, running, opts));
        }
        if !tabs.is_empty() {
            out.os_windows.push(OsWindowPlan {
                tabs,
                active_tab,
                is_active: o.is_active,
            });
        }
    }
    out
}

fn plan_tab(t: &Tab, running: &HashSet<(String, String)>, opts: Options) -> TabPlan {
    let order = pane_order(t);
    let focused_id = t.focused().map(|p| p.id.as_str());
    let mut panes = Vec::new();
    let mut focus = 0;

    for step in order {
        let p = &t.panes[step.pane_idx];
        if Some(p.id.as_str()) == focused_id {
            focus = panes.len();
        }
        let shell = shell_for(&p.cmdline);
        let agent = p
            .agent
            .as_ref()
            .filter(|_| opts.agents)
            .filter(|a| !running.contains(&(a.kind.clone(), a.session_id.clone())));
        let (args, env, resumes) = match agent {
            Some(a) => {
                let cmd = crate::cmd::shell_join(&a.resume_command(opts.resume));
                let script = format!("{cmd}; exec {}", crate::cmd::shell_join(std::slice::from_ref(&shell)));
                let flag = shell_command_flag(&shell).to_string();
                (
                    Some(vec![shell.clone(), flag, script]),
                    a.env.clone(),
                    Some(format!("{} {}", a.kind, a.session_id)),
                )
            }
            None => (None, Vec::new(), None),
        };
        panes.push(PanePlan {
            cwd: p.cwd.clone(),
            profile: p.profile.clone(),
            shell,
            args,
            env,
            place: step.place,
            width_frac: step.width_frac,
            height_frac: step.height_frac,
            resumes,
        });
    }

    TabPlan {
        layout: t.layout_summary(),
        title: t.name.clone(),
        panes,
        focus,
    }
}

struct OrderStep {
    pane_idx: usize,
    place: Place,
    width_frac: f64,
    height_frac: f64,
}

/// The order to create a tab's panes in, with where each splits from and its
/// fractional share of the tab's dimensions.
fn pane_order(t: &Tab) -> Vec<OrderStep> {
    let index: HashMap<&str, usize> = t.panes.iter().enumerate().map(|(i, p)| (p.id.as_str(), i)).collect();
    let mut out: Vec<OrderStep> = Vec::new();
    let mut pos_by_pane: HashMap<usize, usize> = HashMap::new();

    if let Some(tree) = &t.split_tree
        && let Some(resolved) = Node::from_split_tree(tree, &index)
    {
        let mut fracs: HashMap<usize, (f64, f64)> = HashMap::new();
        resolved.collect_fracs(1.0, 1.0, &mut fracs);

        let first = resolved.first();
        let (wf, hf) = fracs.get(&first).copied().unwrap_or((1.0, 1.0));
        pos_by_pane.insert(first, 0);
        out.push(OrderStep {
            pane_idx: first,
            place: Place::First,
            width_frac: wf,
            height_frac: hf,
        });
        resolved.emit(first, &fracs, &mut pos_by_pane, &mut out);
    }

    // Any pane not covered by the split tree splits vertically from the last one.
    for i in 0..t.panes.len() {
        if pos_by_pane.contains_key(&i) {
            continue;
        }
        let place = if out.is_empty() {
            Place::First
        } else {
            Place::Split {
                of: out.len() - 1,
                vertical: true,
                bias: 50,
            }
        };
        pos_by_pane.insert(i, out.len());
        out.push(OrderStep {
            pane_idx: i,
            place,
            width_frac: 1.0 / (t.panes.len().max(1) as f64),
            height_frac: 1.0,
        });
    }
    out
}

enum Node {
    Leaf(usize),
    Split {
        vertical: bool,
        bias: f64,
        first: Box<Node>,
        second: Box<Node>,
    },
}

impl Node {
    fn from_split_tree(tree: &SplitNode, index: &HashMap<&str, usize>) -> Option<Node> {
        match tree {
            SplitNode::Leaf { session_id } => index.get(session_id.as_str()).map(|&i| Node::Leaf(i)),
            SplitNode::Split {
                vertical,
                bias,
                first,
                second,
            } => {
                let one = Node::from_split_tree(first, index);
                let two = Node::from_split_tree(second, index);
                match (one, two) {
                    (Some(a), Some(b)) => Some(Node::Split {
                        vertical: *vertical,
                        bias: *bias,
                        first: Box::new(a),
                        second: Box::new(b),
                    }),
                    (Some(n), None) | (None, Some(n)) => Some(n),
                    (None, None) => None,
                }
            }
        }
    }

    fn first(&self) -> usize {
        match self {
            Node::Leaf(i) => *i,
            Node::Split { first, .. } => first.first(),
        }
    }

    fn collect_fracs(&self, w: f64, h: f64, out: &mut HashMap<usize, (f64, f64)>) {
        match self {
            Node::Leaf(i) => {
                out.insert(*i, (w, h));
            }
            Node::Split {
                vertical,
                bias,
                first,
                second,
            } => {
                if *vertical {
                    first.collect_fracs(w * bias, h, out);
                    second.collect_fracs(w * (1.0 - bias), h, out);
                } else {
                    first.collect_fracs(w, h * bias, out);
                    second.collect_fracs(w, h * (1.0 - bias), out);
                }
            }
        }
    }

    /// Emits the panes of this subtree after its first, which already exists.
    /// `Place::Split { of, .. }` stores the creation-order index of the parent
    /// pane in `out`.
    fn emit(
        &self,
        first_pane: usize,
        fracs: &HashMap<usize, (f64, f64)>,
        pos_by_pane: &mut HashMap<usize, usize>,
        out: &mut Vec<OrderStep>,
    ) {
        if let Node::Split {
            vertical,
            bias,
            first,
            second,
        } = self
        {
            let second_pane = second.first();
            let of = pos_by_pane[&first_pane];
            let share = ((1.0 - bias) * 100.0).round().clamp(1.0, 99.0) as u8;
            let (wf, hf) = fracs.get(&second_pane).copied().unwrap_or((1.0, 1.0));
            pos_by_pane.insert(second_pane, out.len());
            out.push(OrderStep {
                pane_idx: second_pane,
                place: Place::Split {
                    of,
                    vertical: *vertical,
                    bias: share,
                },
                width_frac: wf,
                height_frac: hf,
            });
            first.emit(first_pane, fracs, pos_by_pane, out);
            second.emit(second_pane, fracs, pos_by_pane, out);
        }
    }
}

/// The shell to run a pane under: the pane's own if it was started with a
/// known shell, else `$SHELL`. A login shell's leading `-` is dropped.
fn shell_for(cmdline: &[String]) -> String {
    const SHELLS: &[&str] = &["bash", "zsh", "fish", "sh", "dash", "ksh"];
    let own = cmdline
        .first()
        .filter(|c| SHELLS.contains(&c.rsplit('/').next().unwrap_or(c).trim_start_matches('-')));
    match own {
        Some(s) => s.trim_start_matches('-').to_string(),
        None => std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string()),
    }
}

/// Interactive (and login, where supported) command flag for launching an agent
/// so macOS login profiles (`~/.zprofile`, Homebrew PATH, etc.) are loaded.
fn shell_command_flag(shell: &str) -> &'static str {
    let base = shell.rsplit('/').next().unwrap_or(shell);
    if matches!(base, "zsh" | "bash" | "fish") {
        "-ilc"
    } else {
        "-ic"
    }
}

/// Builds the single command string passed to iTerm2's AppleScript `command`
/// parameter for one pane.
///
/// iTerm2 parses `command` with its own whitespace/quote splitter (not via a
/// shell), so we keep the `/bin/sh -c` script body constant and pass dynamic
/// paths, shells, and agent commands as double-quoted positional arguments.
pub fn pane_launch_command(p: &PanePlan) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !p.env.is_empty() {
        parts.push("/usr/bin/env".to_string());
        for kv in &p.env {
            parts.push(crate::cmd::iterm_quote(kv));
        }
    }
    parts.push("/bin/sh".to_string());
    parts.push("-c".to_string());

    let cwd = if p.cwd.is_empty() {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    } else {
        p.cwd.clone()
    };

    match &p.args {
        Some(args) => {
            // args is [shell, flag, script]
            let flag = args.get(1).map(String::as_str).unwrap_or("-ilc");
            let script = args.get(2).map(String::as_str).unwrap_or("");
            parts.push(format!("'cd \"$1\" 2>/dev/null; exec \"$2\" {flag} \"$3\"'"));
            parts.push("_".to_string());
            parts.push(crate::cmd::iterm_quote(&cwd));
            parts.push(crate::cmd::iterm_quote(&p.shell));
            parts.push(crate::cmd::iterm_quote(script));
        }
        None => {
            parts.push("'cd \"$1\" 2>/dev/null; exec \"$2\" -l'".to_string());
            parts.push("_".to_string());
            parts.push(crate::cmd::iterm_quote(&cwd));
            parts.push(crate::cmd::iterm_quote(&p.shell));
        }
    }
    parts.join(" ")
}

/// Where restored tabs go.
pub struct Target {
    pub client: Client,
    /// The iTerm2 window ID that gets the snapshot's first OS window, if not
    /// whichever window is frontmost.
    pub window_id: Option<i64>,
}

/// Creates what `plan` describes. Returns the new sessions' unique IDs.
pub fn execute(plan: &Plan, target: &Target) -> Result<Vec<String>> {
    // Focus the snapshot's active OS window last, so it ends up on top.
    let mut order: Vec<usize> = (0..plan.os_windows.len()).collect();
    order.sort_by_key(|i| plan.os_windows[*i].is_active);

    let os_windows: Vec<Value> = order
        .into_iter()
        .map(|oi| {
            let o = &plan.os_windows[oi];
            let tabs: Vec<Value> = o
                .tabs
                .iter()
                .map(|t| {
                    let panes: Vec<Value> = t
                        .panes
                        .iter()
                        .map(|p| {
                            let place = match &p.place {
                                Place::First => json!({ "kind": "first" }),
                                Place::Split { of, vertical, bias } => json!({
                                    "kind": "split",
                                    "of": of,
                                    "vertical": vertical,
                                    "bias": bias,
                                }),
                            };
                            json!({
                                "profile": if p.profile.is_empty() { Value::Null } else { json!(p.profile) },
                                "command": pane_launch_command(p),
                                "place": place,
                                "width_frac": p.width_frac,
                                "height_frac": p.height_frac,
                            })
                        })
                        .collect();
                    json!({
                        "title": t.title,
                        "focus": t.focus,
                        "panes": panes,
                    })
                })
                .collect();
            json!({
                "into_target": oi == 0,
                "active_tab": o.active_tab,
                "tabs": tabs,
            })
        })
        .collect();

    let spec = json!({
        "target_window_id": target.window_id,
        "os_windows": os_windows,
    });
    target.client.restore(&spec)
}

/// The agent sessions running on this machine now.
pub fn running_sessions() -> HashSet<(String, String)> {
    agent::running().into_iter().map(|s| (s.kind, s.session_id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::tests::fixture;

    const OPTS: Options = Options {
        agents: true,
        resume: ResumeOptions { continue_turn: false },
        force: false,
    };

    fn with_agents() -> Snapshot {
        let mut s = fixture();
        let tabs = &mut s.os_windows[0].tabs;
        tabs[1].panes[0].agent = Some(agent::Session {
            kind: "claude".into(),
            session_id: "c-1".into(),
            pid: 1,
            cmdline: vec!["claude".into(), "--model".into(), "opus".into()],
            env: vec!["CLAUDE_CONFIG_DIR=/Users/user/.claude-work".into()],
            resume: vec![],
        });
        tabs[2].panes[0].agent = Some(agent::Session {
            kind: "omp".into(),
            session_id: "o-1".into(),
            pid: 2,
            cmdline: vec!["omp".into()],
            env: vec![],
            resume: vec![],
        });
        s
    }

    #[test]
    fn plans_every_tab_and_pane() {
        let p = plan(&with_agents(), &HashSet::new(), OPTS);
        assert!(p.skipped.is_empty());
        assert_eq!(p.os_windows.len(), 1);
        let o = &p.os_windows[0];
        assert_eq!(o.tabs.len(), 3);
        assert_eq!(o.active_tab, 1);
        assert_eq!(
            o.tabs.iter().map(|t| t.layout.as_str()).collect::<Vec<_>>(),
            ["single", "2v", "splits"]
        );

        // Only a tab with an explicit name gets a title.
        assert_eq!(o.tabs[0].title, None);
        assert_eq!(o.tabs[1].title.as_deref(), Some("api"));
        assert_eq!(o.tabs[2].title, None);
    }

    #[test]
    fn resumes_agents_under_a_shell() {
        let p = plan(&with_agents(), &HashSet::new(), OPTS);
        let pane = &p.os_windows[0].tabs[1].panes[0];
        assert_eq!(pane.resumes.as_deref(), Some("claude c-1"));
        assert_eq!(
            pane.args.as_deref().unwrap(),
            ["/bin/zsh", "-ilc", "claude --model opus --resume c-1; exec /bin/zsh"]
        );
        assert_eq!(pane.env, ["CLAUDE_CONFIG_DIR=/Users/user/.claude-work"]);
        // A pane with no agent gets a plain shell.
        assert_eq!(p.os_windows[0].tabs[1].panes[1].args, None);

        let restore = Options {
            resume: ResumeOptions { continue_turn: true },
            ..OPTS
        };
        let p = plan(&with_agents(), &HashSet::new(), restore);
        let pane = &p.os_windows[0].tabs[2].panes[0];
        assert_eq!(pane.args.as_deref().unwrap()[2], "omp --restore o-1; exec /bin/zsh");
    }

    #[test]
    fn without_agents_every_pane_is_a_shell() {
        let p = plan(&with_agents(), &HashSet::new(), Options { agents: false, ..OPTS });
        let all: Vec<_> = p.os_windows[0].tabs.iter().flat_map(|t| &t.panes).collect();
        assert_eq!(all.len(), 6);
        assert!(all.iter().all(|p| p.args.is_none() && p.resumes.is_none()));
    }

    #[test]
    fn skips_tabs_whose_agents_are_running() {
        let running: HashSet<_> = [("claude".to_string(), "c-1".to_string())].into();
        let p = plan(&with_agents(), &running, OPTS);
        assert_eq!(p.os_windows[0].tabs.len(), 2);
        assert_eq!(p.skipped.len(), 1);
        assert!(p.skipped[0].contains("claude c-1"), "{}", p.skipped[0]);

        let p = plan(&with_agents(), &running, Options { force: true, ..OPTS });
        let tab = &p.os_windows[0].tabs[1];
        assert_eq!(tab.panes[0].args, None, "a running session is never started twice");
    }

    #[test]
    fn rebuilds_the_split_tree() {
        let p = plan(&with_agents(), &HashSet::new(), OPTS);
        let tab = &p.os_windows[0].tabs[2];
        // Fixture tab 2: S-4 (90x44) left of (S-5 (89x30) above S-6 (89x12))
        let places: Vec<_> = tab.panes.iter().map(|w| (w.cwd.as_str(), w.place.clone())).collect();
        assert_eq!(places[0], ("/Users/user/src/web", Place::First));
        assert!(matches!(
            places[1],
            (
                "/Users/user/src/web",
                Place::Split {
                    of: 0,
                    vertical: true,
                    ..
                }
            )
        ));
        assert!(matches!(
            places[2],
            (
                "/Users/user/src/web/docs",
                Place::Split {
                    of: 1,
                    vertical: false,
                    ..
                }
            )
        ));
        assert_eq!(tab.focus, 2);
    }

    #[test]
    fn builds_safe_launch_commands() {
        let p = plan(&with_agents(), &HashSet::new(), OPTS);
        let agent_cmd = pane_launch_command(&p.os_windows[0].tabs[1].panes[0]);
        assert!(agent_cmd.starts_with("/usr/bin/env CLAUDE_CONFIG_DIR=/Users/user/.claude-work /bin/sh -c "));
        assert!(agent_cmd.contains("\"claude --model opus --resume c-1; exec /bin/zsh\""));

        let shell_cmd = pane_launch_command(&p.os_windows[0].tabs[0].panes[0]);
        assert_eq!(
            shell_cmd,
            "/bin/sh -c 'cd \"$1\" 2>/dev/null; exec \"$2\" -l' _ /Users/user /bin/zsh"
        );
    }
}
