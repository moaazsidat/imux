//! `imux save`: snapshot the running iTerm2.

use anyhow::Result;

use crate::iterm::Client;
use crate::snapshot::Snapshot;
use crate::store::Store;

pub struct Options {
    /// Run by the timer: say nothing when there is nothing to do, succeed when
    /// iTerm2 is not running, and skip a snapshot identical to the last.
    pub timer: bool,
    /// How many snapshots to keep.
    pub keep: usize,
}

pub fn run(opts: Options) -> Result<()> {
    let client = Client::new();
    if !client.is_running()? {
        if opts.timer {
            return Ok(());
        }
        anyhow::bail!("iTerm2 is not running");
    }
    let reason = if opts.timer { "timer" } else { "manual" };
    let snap = match Snapshot::capture(&client, reason) {
        Ok(s) => s,
        Err(_) if opts.timer => return Ok(()),
        Err(e) => return Err(e),
    };
    let store = Store::open_default()?;

    if opts.timer
        && let Some(last) = store.list()?.first()
        && last.snapshot.fingerprint() == snap.fingerprint()
    {
        return Ok(());
    }

    let path = store.save(&snap)?;
    store.prune(opts.keep.max(1))?;
    if !opts.timer {
        let tabs = snap.tabs().count();
        let agents = snap.agents().count();
        println!("saved {tabs} tabs and {agents} agent sessions to {}", path.display());
    }
    Ok(())
}
