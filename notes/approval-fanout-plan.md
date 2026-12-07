# Approval fan-out plan

Status: built, 2026-12-07. Steps 1-6 done. The step 4 manual run used `safesh approve-ask` with SIGTERM, not a live Claude Code session.

## Goal

A prompt shows on every available channel at once. The first answer from any channel wins,
and every other channel is dismissed. This covers safesh's own prompts and Claude Code's
permission prompts (the `PermissionRequest` hook).

Which channels show:

| Channel | Shows when |
|---|---|
| `dashboard` | the `safesh-dash` GUI app runs |
| `tui` | the new `safesh-tui` terminal app runs |
| `toa` | the agent runs in a TOA terminal |
| `tmux` | the agent's pane is in an attached tmux session |
| `gui` | a desktop is on screen and the GUI dash is **not** running |

A running TUI dash does not hide `gui`. Only channels named in `approval.channels` are used,
so a custom list uses `tui` only if it names it. `tui` joins the default list after `dashboard`.

## Decisions

- Behaviour change: `approval.channels` is now a set, not a fallback order. The config format
  is unchanged, so there is no migration.
- Claude Code's permission prompts go to all channels, using the `approval` config.
  TOA doesn't take tool prompts, so it gives no answer for them.
- The TUI dash is its own crate and binary, `safesh-tui` (ratatui). It uses the GUI dash's
  protocol in its own dir, `<state>/approvals-tui/`: `app.lock`, `dash.sock` and the
  prompt and answer files.
- Modal channels (`tmux`, `gui`) still take the machine-wide prompt queue, once per prompt.
  Both show at the same time while that prompt holds the turn.
- The hook plays its chime only when no shown channel plays its own sound (the GUI dash).

## Dismissing the other channels

Each channel's `ask` gets a cancel flag and returns soon after it is set:

- `dashboard`, `tui`: close the socket, or remove the prompt files. The app drops the prompt.
- `tmux`: kill the client, then `display-popup -C`.
- `gui`: kill the dialog process.
- `toa`: stop waiting on the HTTP call.

When Claude's terminal answers first, Claude kills the hook. The hook catches SIGTERM, SIGINT
and SIGHUP while it asks, sets the cancel flag, cleans up, then dies by the signal.
`approve-ui` also exits when the hook's pid is gone, which covers SIGKILL for the popup.
A SIGKILLed hook can still leave a desktop dialog open.

## Steps

1. `safesh-approval::dash` takes an `App` (`Dash` or `Tui`) to pick its dir.
   Check: existing tests pass.
2. Fan-out `ask_with` with a cancel flag in every channel, the `gui` rule and the chime rule.
   Check: unit tests with fake channels: all asked, first answer cancels the rest, `gui`
   skipped with the dash, queue still serializes.
3. `tui` channel and config name. Check: config tests, channel test with a fake app.
4. `PermissionRequest` uses all channels, plus the signal guard and `approve-ui --parent-pid`.
   Check: unit tests, and a manual run with Claude Code.
5. `safesh-tui` crate. Check: model unit tests, then a real run with `approve-ask`.
6. README and notes.
