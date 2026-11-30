# Approval dashboard plan

Status: built, 2026-11-29. macOS first. Steps 1-4 done.

## Goal

`safesh-dash` is a desktop app that acts as an approval channel. It queues every pending
prompt and shows them oldest first. The top prompt is open by default, and the user can
select any other one to look at or answer. It plays a sound while prompts wait.
Answered and expired prompts move to a History list. History is in memory only and is gone
when the app quits.

## Decisions

- Framework: iced 0.14. It is pure Rust and idles near zero CPU. Elm-style state fits a queue.
- On arrival the window comes to the front with focus. Choice keys and clicks are ignored for
  1 s after a prompt is shown, so keystrokes meant for the terminal can't answer it.
- Channel `dashboard` is first in the default channel order. It is only available while the
  app runs, so nothing changes for users who don't run it. A custom `approval.channels` list
  uses it only if it names it.

## Protocol

Files live in `<state>/approvals-dash/`. The state dir is on the deny-write list.

- `app.lock`: the app holds an OS lock on it while running. The hook channel is available
  when the lock is held.
- `dash.sock` (Unix only): the app listens here. The hook connects and sends one
  `SockRequest` JSON line (prompt and deadline), then waits on the connection for one
  `SockAnswer` line. Either side closing the connection means no answer: the app drops the
  prompt, and the hook returns no answer without trying the files. The hook uses the files
  below only when it can't connect or send. A socket path over the OS limit (about 104 bytes
  on macOS) can't be bound, so a deep `SAFESH_STATE_DIR` means files only.
- `<id>.prompt.json`: written by the hook. It holds the prompt, a nonce, the arrival time
  and the hook's deadline.
- `<id>.answer.json`: written by the app with the nonce and the choice. The hook polls it,
  checks the nonce, then removes both files.

The channel is non-modal, like TOA, so several hooks can wait at once. The app owns the
sound, so the hook doesn't chime for this channel.

## Steps

1. New lib crate `safesh-approval` with the shared types (`Request`, `Prompt`, `Choice`,
   labels, body lines) and the dashboard file protocol. `safesh-cli` re-exports them.
   Check: all tests pass, unchanged.
2. Hook channel `dashboard` in `safesh-cli`, added first to the default channel order.
   Check: unit tests with a fake app that holds the lock and writes the answer.
3. App crate `safesh-dash` (iced). Queue model, selection, arm delay, keys 1-5, sound,
   raise and focus. Check: model unit tests, then a real run with `approve-ask`.
4. README section on running the dashboard.
