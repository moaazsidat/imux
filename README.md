# imux

> **imux is now [tabmux](https://github.com/moaazsidat/tabmux)**, which does the same for iTerm2
> and kitty. Install it with `cargo install tabmux`; it reads imux's snapshots and replaces its
> launchd agent. This repository is archived.

Save and restore [iTerm2](https://iterm2.com/) tabs, split panes, and the coding agent
sessions running in them.

Restart your Mac, or have it crash, and get every tab and split pane back where it was, with
each Claude Code or omp conversation resumed in the pane it was in.

```console
$ imux save
saved 5 tabs and 4 agent sessions to ~/.local/state/imux/snapshots/2026-01-02T03-04-05Z.json

$ imux ls
  #  TAKEN               AGE  TABS  PANES  AGENTS                    BY
  1  2026-01-02 03:04     2m     5      8  3 claude, 1 omp           timer
  2  2026-01-02 02:04    62m     5      8  3 claude, 1 omp           timer

$ imux resume          # after a restart: the last snapshot of the iTerm2 that is gone
restored 5 tabs and resumed 4 agent sessions
```

Inspired by [kitmux](https://github.com/moaazsidat/kitmux) (the same tool for kitty on Linux).

## Why not iTerm2's own window arrangements?

iTerm2's saved window arrangements capture static window geometry and profiles, not live
working directories or active coding-agent conversations. Even with session restoration,
`claude` starts a new conversation and `claude --resume` opens a picker — and window
arrangements only save when you ask.

imux inspects the live processes attached to each iTerm2 pane via macOS `sysctl` and `libproc`,
finds the session ID each agent is actually writing, saves on a `launchd` schedule, and resumes
each session in its own pane with the same flags it was started with.

## Install

```bash
cargo install --path .
imux timer install          # save every hour (macOS launchd user agent)
```

imux talks to iTerm2 via macOS Automation (JXA / `osascript`) and iTerm2's local API socket.
macOS may prompt once to allow your terminal (or `imux`) to control iTerm2 under **System
Settings → Privacy & Security → Automation**.

To let `imux resume` and `imux tab name` set and lock native tab titles (equivalent to
*Session → Edit Tab Title*, since iTerm2's AppleScript `tab.title` is read-only), enable
iTerm2's API server once:

- **iTerm2 → Settings → General → Magic → Enable Python API** (no Python runtime is needed —
  imux speaks iTerm2's local Unix socket directly).

## Commands

| | |
|---|---|
| `imux save` | Snapshot the running iTerm2 now. |
| `imux ls` | List snapshots, newest first. `--json` for scripts. |
| `imux show [snapshot]` | What a snapshot holds, and the command each agent resumes with. `--json` prints all of it. |
| `imux resume [snapshot]` | Restore tabs and split panes and resume agent sessions. `-n` shows the plan without running it. |
| `imux tab name [name]` | Name the current tab; the name is restored with it. Asks for a name if you don't give one. `--tab 2` names the second tab, `--clear` removes the name. |
| `imux tab ls` | List open tabs by position, with their names. |
| `imux timer install \| remove \| status` | Save on a schedule via `launchd`. `--every 30min`, `--keep 168`. |

A `snapshot` is a number from `imux ls`, `latest`, or a path to a snapshot file.

### What `resume` does

- **Adds tabs to the running iTerm2** and leaves the open ones alone. If iTerm2 isn't running,
  imux launches it and closes the blank startup window once restore completes.
- **Restores each tab's split pane tree**, including vertical and horizontal split directions,
  relative pane proportions, and profiles. Focus goes back to the pane, tab, and window that
  had it.
- **Restores tab names**, both those set with `imux tab name` and those renamed natively in
  iTerm2 (`tab.titleOverride`).
- **Resumes agents by default.** Each agent runs under an interactive login shell, and you're
  back at that shell when it exits. `--no-agents` restores the layout with plain shells.
- **Never runs a session twice.** A tab whose agent session is already running is skipped.
  `--force` restores it anyway and opens a shell where the running agent would have gone.
- **Picks the right snapshot.** With no snapshot given, imux uses the newest one taken of an
  iTerm2 process that is no longer running. After a restart the timer may already have saved
  the new, nearly empty iTerm2, and that isn't the one you want back.
- **Doesn't rerun other programs.** Panes that weren't running an agent get a shell in the
  same directory. imux never reruns arbitrary commands.

### Agents

| Agent | How imux finds the session | Resumed with |
|---|---|---|
| [Claude Code](https://claude.com/claude-code) | `sessionId` in `<config dir>/sessions/<pid>.json` | `claude <flags> --resume <id>` |
| omp | the session `.jsonl` the process holds open | `omp <flags> --resume <id>` (`--continue-turns`: `--restore`) |

The session ID comes from the running process, not from its command line. A session picked
with `claude --resume` is restored correctly, and `CLAUDE_CONFIG_DIR` is carried over.

Flags the agent was started with are kept, such as `--model` and the permission mode. The
original prompt and resume flags are dropped, so the prompt isn't sent again and the right
session is picked.

Adding an agent means implementing `agent::Adapter` (see `src/agent/`).

## Snapshots

Snapshots are JSON files in `$IMUX_STATE_DIR`, or else `$XDG_STATE_HOME/imux`, or else
`~/.local/state/imux`. The newest 168 are kept, a week of hourly saves (`--keep`, `IMUX_KEEP`).

Each one holds what imux restores from (windows, tabs, split trees, panes, directories,
foreground processes, agent sessions) plus iTerm2's raw query output, unchanged. Command lines
and agent environment variables can contain secrets, so the files are readable only by you
(`0600`).

The timer skips a save when nothing has changed since the last snapshot.

## Limitations

- macOS + iTerm2 only. Process details come from macOS `sysctl` and `libproc`, and the timer
  uses `launchd`.
- Split trees are reconstructed from iTerm2's pre-order session list and pane grid dimensions;
  symmetric 2×2 grids with identical pane dimensions may factor vertical-first or
  horizontal-first (producing the same grid).
- Scrollback isn't saved.

## License

MIT
