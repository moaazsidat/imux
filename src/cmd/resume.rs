//! `imux resume`: rebuild a snapshot's tabs and split panes and resume its
//! agent sessions.

use anyhow::{Result, bail};

use super::{shell_join, tilde};
use crate::iterm::{Client, ls};
use crate::restore::{self, Place, Plan, Target};
use crate::store::{Entry, Store};

pub struct Options {
    pub snapshot: Option<String>,
    pub restore: restore::Options,
    pub dry_run: bool,
}

pub fn run(opts: Options) -> Result<()> {
    let entry = pick(opts.snapshot.as_deref())?;
    let running = restore::running_sessions();
    let plan = restore::plan(&entry.snapshot, &running, opts.restore);

    println!("from {}", entry.path.display());
    for s in &plan.skipped {
        println!("  skipping {s}");
    }
    if plan.os_windows.is_empty() {
        println!("nothing to restore");
        return Ok(());
    }
    if opts.dry_run {
        print_plan(&plan);
        return Ok(());
    }

    let (target, bootstrap) = target()?;
    restore::execute(&plan, &target)?;
    // An iTerm2 instance imux launched itself opens with a blank window nobody asked for.
    let _ = target.client.close_sessions(&bootstrap);

    let tabs: usize = plan.os_windows.iter().map(|o| o.tabs.len()).sum();
    let agents = plan
        .os_windows
        .iter()
        .flat_map(|o| &o.tabs)
        .flat_map(|t| &t.panes)
        .filter(|p| p.resumes.is_some())
        .count();
    println!("restored {tabs} tabs and resumed {agents} agent sessions");
    Ok(())
}

/// The snapshot to restore. By default, the newest one taken of an iTerm2 that
/// is no longer running: after a crash or restart, snapshots of the new iTerm2
/// (often a single empty tab) are not what anyone wants back.
fn pick(reference: Option<&str>) -> Result<Entry> {
    let store = Store::open_default()?;
    if let Some(r) = reference {
        return store.resolve(r);
    }
    let mut all = store.list()?.into_iter();
    let Some(newest) = all.next() else {
        bail!("no snapshots yet in {} — run `imux save` first", store.dir().display());
    };
    if !newest.snapshot.of_running_iterm() {
        return Ok(newest);
    }
    match all.find(|e| !e.snapshot.of_running_iterm()) {
        Some(e) => {
            println!(
                "(newest snapshot is of the iTerm2 running now; using the last one before it — `imux resume latest` for the newest)"
            );
            Ok(e)
        }
        None => Ok(newest),
    }
}

/// The iTerm2 window to restore into, and any bootstrap sessions to close once
/// done. If iTerm2 isn't running, it is launched.
fn target() -> Result<(Target, Vec<String>)> {
    let client = Client::new();
    if !client.is_running()? {
        println!("starting iTerm2");
        let bootstrap = client.launch_iterm2()?;
        return Ok((
            Target {
                client,
                window_id: None,
            },
            bootstrap,
        ));
    }

    // If run from inside iTerm2, add tabs to the window containing our session.
    let window_id = ls::current_session_id().and_then(|sid| {
        let raw = client.ls().ok()?;
        let state = ls::parse(&raw).ok()?;
        state
            .windows
            .iter()
            .find(|w| w.tabs.iter().any(|t| t.sessions.iter().any(|s| s.id == sid)))
            .map(|w| w.id)
    });

    Ok((Target { client, window_id }, Vec::new()))
}

fn print_plan(plan: &Plan) {
    for (oi, o) in plan.os_windows.iter().enumerate() {
        println!("window {}", oi + 1);
        for (ti, t) in o.tabs.iter().enumerate() {
            let active = if ti == o.active_tab { " *" } else { "" };
            let title = t.title.as_deref().map(|n| format!(" {n:?}")).unwrap_or_default();
            println!("  tab {}{active} [{}]{title}", ti + 1, t.layout);
            for (pi, p) in t.panes.iter().enumerate() {
                let place = match &p.place {
                    Place::First => String::new(),
                    Place::Split { of, vertical, bias } => {
                        format!("{} {} ({bias}%)", if *vertical { "beside" } else { "below" }, of + 1)
                    }
                };
                let what = p
                    .args
                    .as_ref()
                    .map(|a| shell_join(a))
                    .unwrap_or_else(|| "shell".to_string());
                let focus = if pi == t.focus { "*" } else { " " };
                println!("    {focus}{} {:<14} {:<28} {what}", pi + 1, place, tilde(&p.cwd));
            }
        }
    }
}
