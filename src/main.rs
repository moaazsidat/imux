//! imux: save and restore iTerm2 tabs, split panes, and the coding agent
//! sessions running in them.

mod agent;
mod cmd;
mod iterm;
mod proc;
mod restore;
mod snapshot;
mod store;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Save the current tabs, split panes, and agent sessions.
    Save {
        /// For the timer: skip a snapshot identical to the last one, print
        /// nothing, and succeed when iTerm2 is not running.
        #[arg(long)]
        timer: bool,
        /// How many snapshots to keep; older ones are deleted.
        #[arg(long, default_value_t = 168, env = "IMUX_KEEP")]
        keep: usize,
    },
    /// List saved snapshots, newest first.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Show what a snapshot holds and how each agent would be resumed.
    Show {
        /// A path, a number from `imux ls`, or `latest`.
        #[arg(default_value = "latest")]
        snapshot: String,
        /// Print the whole snapshot, including iTerm2's raw state.
        #[arg(long)]
        json: bool,
    },
    /// Restore a snapshot's tabs and split panes, resuming its agent sessions.
    ///
    /// Tabs are added to the running iTerm2, leaving the ones open now alone;
    /// if iTerm2 is not running, it is launched. Tabs whose agent sessions are
    /// already running are skipped.
    Resume {
        /// A path, a number from `imux ls`, or `latest`. By default, the newest
        /// snapshot of an iTerm2 that is no longer running.
        snapshot: Option<String>,
        /// Restore the layout only: every pane gets a plain shell.
        #[arg(long)]
        no_agents: bool,
        /// Also continue turns that were cut off, where the agent supports
        /// it (omp --restore).
        #[arg(long)]
        continue_turns: bool,
        /// Restore tabs even if their agent sessions are running elsewhere;
        /// those panes get a shell rather than a second copy.
        #[arg(long)]
        force: bool,
        /// Show what would be restored without doing it.
        #[arg(long, short = 'n')]
        dry_run: bool,
    },
    /// Change tabs in ways imux remembers.
    Tab {
        #[command(subcommand)]
        action: TabAction,
    },
    /// Save automatically on a schedule (a macOS launchd user agent).
    Timer {
        #[command(subcommand)]
        action: TimerAction,
    },
}

#[derive(Subcommand)]
enum TabAction {
    /// Name a tab. The name becomes its title and is restored by `imux resume`.
    #[command(visible_alias = "set")]
    Name {
        /// The name. Without one, imux asks for it.
        #[arg(conflicts_with = "clear")]
        name: Option<String>,
        #[arg(long = "name", hide = true, conflicts_with_all = ["name", "clear"])]
        name_flag: Option<String>,
        /// Remove the tab's name.
        #[arg(long)]
        clear: bool,
        /// The tab: its position in its window (1 is leftmost), or `id:N` for
        /// its iTerm2 tab id. By default, the tab imux runs in, else the active tab.
        #[arg(long, short)]
        tab: Option<String>,
    },
    /// List the open tabs and their names.
    Ls,
}

#[derive(Subcommand)]
enum TimerAction {
    /// Install and load the launchd agent.
    Install {
        /// How often to save, e.g. `1h`, `30min`, or `2h 30min`.
        #[arg(long, default_value = "1h")]
        every: String,
        /// How many snapshots to keep.
        #[arg(long, default_value_t = 168)]
        keep: usize,
    },
    /// Unload and remove the launchd agent. Snapshots are kept.
    Remove,
    /// Show the agent's status and last snapshot time.
    Status,
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Save { timer, keep } => cmd::save::run(cmd::save::Options { timer, keep }),
        Command::Ls { json } => cmd::ls::list(json),
        Command::Show { snapshot, json } => cmd::ls::show(&snapshot, json),
        Command::Resume {
            snapshot,
            no_agents,
            continue_turns,
            force,
            dry_run,
        } => cmd::resume::run(cmd::resume::Options {
            snapshot,
            restore: restore::Options {
                agents: !no_agents,
                resume: agent::ResumeOptions {
                    continue_turn: continue_turns,
                },
                force,
            },
            dry_run,
        }),
        Command::Tab { action } => match action {
            TabAction::Name {
                name,
                name_flag,
                clear,
                tab,
            } => {
                let name = if clear { Some(String::new()) } else { name.or(name_flag) };
                cmd::tab::name(tab.as_deref(), name)
            }
            TabAction::Ls => cmd::tab::ls(),
        },
        Command::Timer { action } => match action {
            TimerAction::Install { every, keep } => cmd::timer::install(&every, keep),
            TimerAction::Remove => cmd::timer::remove(),
            TimerAction::Status => cmd::timer::status(),
        },
    };
    if let Err(e) = result {
        eprintln!("imux: {e:#}");
        std::process::exit(1);
    }
}
