# safesh (Rust)

A non-interactive bash runner for AI coding agents. It parses bash with [brush](https://github.com/reubeno/brush), runs commands directly, and checks every command and redirect against a permission policy before it happens.

This is the Rust rewrite of [safesh](https://github.com/jchip/safesh) (Deno/TypeScript). Status: **alpha**. See `notes/README.md` for the design and status.

## Build

```sh
cargo install --locked --path crates/safesh-cli
cargo test --workspace
```

The install puts the `safesh` binary in `~/.cargo/bin`, which must be on your `PATH`. The retry hints it prints call `safesh` by name. Run the same install again to update it.

## How it works

1. The agent's PreToolUse hook calls `safesh hook <agent>`. It parses the command and checks every command, redirect and `source` target it can see.
2. Allowed: the hook rewrites the command to `safesh run --id <hash>`, plus `&& cd '<dir>'` when the script changes directory.
3. Not allowed: the hook denies with a retry menu. The agent asks you, then runs `safesh retry --id=<id> --choice=<n>`.
4. `safesh run` executes the script in an embedded bash engine. Every exec and file open is checked again at runtime. A denial stops the whole run with status 126 and prints the same retry menu.

safesh only sees what its own shell runs. A Python script deleting files, or `make` running its own `/bin/sh`, is outside its reach.

## Platforms

- **macOS and Linux:** the main targets. CI builds and tests Linux x86_64 and Linux arm64. macOS arm64 is tested locally.
- **Windows: experimental.** Native Windows under Git Bash, the shell Claude Code's Bash tool uses there. CI builds and tests it on `windows-latest` only when started by hand. Git Bash paths (`/c/x`, `/tmp`, `~`) are mapped the way `cygpath` maps them, nested shells are gated, the state dirs are owner-only, scratchpad scripts are trusted, and approvals use a desktop dialog. Known gaps:
  - Arguments to native Windows programs are not converted. Git Bash turns `/c/x` into `C:\x` for programs like `git.exe`; safesh does not, so policy checks `C:\x` while the program reads `C:\c\x`. Use Windows paths (`C:/x`) in arguments to native programs.
  - `#!` scripts do not start, because Windows has no shebang support. Run them as `bash script.sh`.
  - A command run by its Git Bash path (`/usr/bin/ls`, `/tmp/x/tool.exe`) is not mapped at runtime and is blocked.
  - `$PATH` inside a script is the native `;`-separated list, not Git Bash's `:` form, so `PATH=/x/bin:$PATH` does not put `/x/bin` first. Use `PATH="C:/x/bin;$PATH"`.
  - Not yet tried in a real Claude Code session on Windows.

  Details: `notes/windows-spike-results.md`.

## Install

```sh
safesh install claude          # Claude Code: ~/.claude/settings.json
safesh install codex           # Codex: $CODEX_HOME/config.toml (then /hooks to trust)
safesh install agy             # Antigravity: ~/.gemini/config/hooks.json
```

Add `--dry-run` to print the change without writing it. The installer replaces an existing TS safesh hook.

## Commands

| Command | Purpose |
|---|---|
| `safesh hook claude\|gemini\|codex\|agy` | PreToolUse entry point |
| `safesh run --id <hash>` | run an approved, cached script |
| `safesh retry --id <id> --choice <1-5>` | approve a pending command, then run it |
| `safesh retry-path --id <id> --choice <r\|w\|rw><1-3>[d]` | approve a pending path, then run it |
| `safesh check '<script>'` | show what the pre-check decides |
| `safesh install <agent>` | install the hook |
| `safesh status` | list hooks and runs in progress, with what each is doing now |
| `safesh log [--id P] [--session P] [--date D] [-n N] [-f]` | show recent events, or follow them |

## Debugging

When a command seems stuck, run `safesh status`. A hook may be waiting on an approval prompt nobody sees, or a run may be on a child exec. Then run `safesh log --id <id>` for one script, or `safesh log -f` to follow. Set `SAFESH_DEBUG=1` to also print each event to stderr as it happens.

```
PID    KIND  AGE    ID                SESSION   NOW
48213  hook  1m35s  3f9a1c0b7d2e4a68  a1b2c3d4  waiting for the user via tmux (1m35s)
48377  run   12s    3f9a1c0b7d2e4a68  a1b2c3d4  exec cargo test (12s) child=48390
        output: /private/tmp/claude-502/.../tasks/bi45h7nee.output
```

`child` is the pid of the process the current step started. It shows `(exited)` once that process is gone, which means the shell has moved on. `output` is the file the run's stdout writes to, when it is a regular file, so `tail -f` shows what the run printed so far. Claude Code writes Bash output to such a file. A separate `stderr` line appears when stderr goes elsewhere.

Events go to `~/.local/state/safesh/log/<date>.jsonl` (JSONL, readable with jq). Live status is in `~/.local/state/safesh/active/<pid>.json`. Logs older than 7 days are removed. See [State dir](#state-dir) to move it.

## Config

JSON, same files and merge rules as TS safesh:
- `~/.config/safesh/config.json` (or `$XDG_CONFIG_HOME/safesh/config.json`)
- `<project>/.config/safesh/config.json`
- `<project>/.config/safesh/config.local.json`

`config.ts` files are not read. Convert them with `desh migrate-config` from the last TS release.

New in the Rust version: argv `rules`, prefix patterns with `allow`, `ask` or `deny`:

```json
{ "rules": [ { "match": ["git", "push", "--force*"], "action": "ask" } ] }
```

Ask and deny rules also apply to commands inside recognized wrappers, including nested
`env`/`nice` chains, `find -exec`, `xargs`, and `parallel`. An allow rule on a wrapper cannot
override an inner restriction. If input supplies arguments that could match an ask or deny
rule, safesh applies that restriction conservatively because it cannot inspect those arguments
before the wrapper runs.

### Workspace roots

A workspace root is a dir the agent can treat as its own. The git checkout that holds the cwd is always a root. Add more with `workspaceRoots`:

```json
{ "workspaceRoots": ["~/dev", "~/workspace"] }
```

- Under a root, any executable file runs without asking, such as `./mvnw` or `../other-repo/scripts/build.sh`. This is `allowProjectCommands`. It defaults to on when the agent passes a session id, which the hooks always do. Set it to `false` to turn it off.
- Reads and writes anywhere under a root are also allowed. Set `blockProjectDirWrite` to `true` to deny writes there.
- Deletes (`rm`, `find -delete`, and the source of `mv`) are stricter. They are allowed only strictly inside a root, a temp dir such as `/tmp`, or a `permissions.write` path. Deleting git data there asks. A delete anywhere else is denied with no prompt. To allow one, add the path to `permissions.write`; an "Allow once" for a write doesn't count. Deleting `/`, home, a system dir, a root itself or the temp dir itself is always denied.
- `~` is expanded. Lists from all config files are merged.
- A project script with a `sh` or `bash` `#!` line runs inside safesh, so each command it calls is still checked.

### Approval channels

When a command needs your approval, safesh shows the prompt on every available channel at once. The tmux popup is the one exception, see below. Answer on any one of them, and the prompt closes on all the others.

| Channel | Shows when |
|---|---|
| `dashboard` | the `safesh-dash` desktop app runs |
| `tui` | the `safesh-tui` terminal app runs |
| `toa` | the agent runs in a TOA terminal |
| `tmux` | the agent's pane is in an attached tmux session, and neither `dashboard` nor `gui` shows the prompt |
| `gui` | a desktop is on screen and `safesh-dash` is not running |

- The tmux popup is a fallback. When `safesh-dash` or a desktop dialog shows the prompt, the popup stays away, so it doesn't cover the agent's pane. Over SSH with no dashboard, tmux is the channel.
- If the dashboard or dialog gives up early with no answer, the tmux popup shows then. That happens when the dashboard window closes or the dialog can't start. A prompt that simply times out there doesn't move to tmux.
- `approval.channels` lists the channels that may show a prompt. The default is all of them. An empty list means the text menu only.
- The tmux popup and the desktop dialog show one prompt at a time per machine, in arrival order. The dashboards and TOA show every waiting prompt at once.
- With no answer, the agent gets the text menu, as before.

```json
{ "approval": { "channels": ["tui", "tmux"] } }
```

### Approvals while a script runs

Some blocks are only found while the script runs, such as a command name built at runtime or a write inside a nested script. safesh asks you then, through the same channels as before the run. If you allow, the script goes on from that point. It does not start over. Nested shells ask too.

- A runtime prompt waits up to `runtimeTimeoutSec`, 45 seconds by default. Keep it well under the agent's Bash tool timeout.
- Set `runtimeTimeoutSec` to `0` to turn runtime prompts off. Then a runtime block stops the script with the retry menu, as before.

```json
{ "approval": { "runtimeTimeoutSec": 45 } }
```

### Approval sound

safesh plays a chime when it shows an approval prompt. It plays again every 5 seconds while the prompt waits, for up to 30 seconds. It stops when you answer. When `safesh-dash` shows the prompt, the dash plays its own sound instead.

```json
{ "approval": { "sound": "/System/Library/Sounds/Ping.aiff" } }
```

- `true` (the default) plays `Glass.aiff` on macOS, through `afplay`. On Linux it plays the freedesktop `message-new-instant` sound, through `paplay`.
- `false` turns it off. A string is an absolute path to a sound file.
- No sound over SSH or on Windows. A prompt that Claude Code shows itself (the `ask` channel) is drawn by Claude Code, so safesh can't chime for it. Use a Claude Code `Notification` hook there.

### Approval dashboard

`safesh-dash` is a desktop app that collects approval prompts in one window. Install and start it:

```sh
cargo install --locked --path crates/safesh-dash
safesh-dash
```

The install puts it in `~/.cargo/bin`. Run the same install again to update it.

On macOS, `scripts/install-dash-app.sh` also builds `~/Applications/SafeshDash.app`, so Spotlight and Launchpad can start it. The bundle runs the installed binary, so a later `cargo install` updates it too. The app sets its own Dock icon however it is started.

- While it runs, every prompt shows there (channel `dashboard`), along with the other available channels except the desktop dialog and the tmux popup.
- On macOS and Linux the hook hands the prompt over the dash's Unix socket and waits there for the answer, so it shows at once. If the hook can't connect, it uses files that the dash checks every 200ms. Windows always uses the files.
- The first tab, **All sessions**, lists every waiting prompt, grouped by tab. Double-click a prompt, or select it with the arrow keys and press Enter, to open its review screen. Answering goes back to the list. So does **Back** or Esc, without an answer.
- Each tmux pane also has its own tab, labeled like `0:5 (window name)`, or `0:5.1 (window name)` in a split window. Sessions that run in the same pane share the tab, so restarting an agent or `/clear` doesn't add one. When tmux names the window by itself, the label shows the pane's directory name instead. An agent gets a tab per session, labeled with its directory and the start of its session id, when safesh can't tell its pane: outside tmux, in a window that another agent opened, or under a daemon left from an old tmux server.
- **Close idle**, at the top right, closes every tab with nothing waiting and clears its history. The `×` on an idle tab closes just that one. A closed tab comes back when a new prompt arrives for it.
- In a tab, prompts queue oldest first and the top one is open. Click another in the list, or use the arrow keys, to look at it. When a tab has nothing left waiting, it moves to a tab that does.
- `safesh install claude` also adds a `PermissionRequest` hook for every tool, so Claude Code's own permission prompts (Edit, Write, WebFetch, MCP tools and so on) show on the approval channels too, except TOA. Claude still shows its terminal prompt at the same time, and the first answer wins. When you answer in the terminal, Claude stops the hook, and the prompt closes on the channels. "Allow for session" saves the rules Claude suggests for that session only. Questions (`AskUserQuestion`) and plan approval (`ExitPlanMode`) stay in the terminal, and so does the folder-trust dialog, which no hook sees.
- Answered prompts, and prompts that expired unanswered, move to the History list below. Click one to see it and what happened. History is kept in memory only, so it is gone when you quit the app.
- Drag the divider to resize the list. The command shows in a box where you can select and copy it.
- Answer with a button or keys `1`-`5`. Keys work only after you click in the window, and stop again when it loses focus. So keys meant for another app can't answer a prompt when the window pops up. Choices are also ignored for 1 second after a prompt opens.
- **Auto drive**, the button at the top right, answers "Allow once" to every prompt while it is on, 10 seconds after it arrives: commands, paths and Claude Code's own permission prompts, from every session. A countdown shows in the window and in the macOS toast. Until it ends you can answer the prompt yourself, and turning auto drive off stops it. Prompts already waiting when you turn it on get the same 10 seconds. There is no chime and the window stays where it is. History marks these "Allow once (auto)". What the policy denies without asking stays denied. Commands that delete or wipe data (`rm`, `rmdir`, `unlink`, `shred`, `truncate`, `dd`, `mv`, `find -delete`, `git clean`, `mkfs`, `diskutil` and the like, also through `sudo` or `xargs`) get no countdown: they alert you and wait for your answer. So does `safesh retry`. It is always off when the app starts.
- The window comes to the front when a prompt arrives, and the chime plays. The app plays the global `approval.sound`; project configs don't change it.
- With a custom `approval.channels` list, add `"dashboard"` to use it.
- It detaches from the shell, so the command returns at once. Pass `--foreground` to keep it attached and see its errors.
- Only one copy runs at a time. Closing the window drops its waiting prompts. They stay on the other channels, and the tmux popup shows them.
- macOS is the tested platform.

### Terminal dashboard

`safesh-tui` is the terminal version of the dashboard. Run it in any terminal or tmux pane:

```sh
cargo install --locked --path crates/safesh-tui
safesh-tui
```

- While it runs, every prompt shows there too (channel `tui`). It can run at the same time as `safesh-dash`.
- Waiting prompts are listed oldest first, with History below. The right side shows the selected prompt in full.
- Up and Down, or `j` and `k`, select a prompt. PgUp and PgDn scroll its detail. Keys `1`-`5` answer it. Keys are ignored for 1 second after the selected prompt changes. `q` or Ctrl-C quits.
- It plays no sound. The hook plays the chime unless `safesh-dash` also shows the prompt.
- With a custom `approval.channels` list, add `"tui"` to use it.

### State dir

State lives in `$XDG_STATE_HOME/safesh`, which is `~/.local/state/safesh` when `XDG_STATE_HOME` isn't set. `SAFESH_STATE_DIR` overrides both. Windows uses `%TEMP%\safesh`. It holds the event log, the script cache, pending retries and the approval channels' files. Once a day safesh removes logs and cached scripts older than 7 days, and leftover pending and status files older than a day.

Before 2026-12-06 the default was `/tmp/safesh`. macOS deletes files in `/tmp` that haven't changed in 3 days, which took the dashboard's lock file and sent prompts to other channels. Nothing is carried over from `/tmp/safesh`, and macOS cleans it up. When upgrading, reinstall `safesh` and `safesh-dash` together and restart the dashboard. An old dashboard with a new hook, or the reverse, looks in the wrong dir and gets no prompts.
