# safesh in Rust: Design

Status: approved 2026-11-05.
Repo: `~/dev/safesh-rs`. The TS safesh is at `~/dev/safesh`. TS file paths below refer to that repo.
Related: `architecture.md` (how it is built), `plan.md` (phases and status), `rust-runner-spike-results.md` (P0 evidence), `rust-shell-spike.html` (visual summary), and `bash-architecture-review-2026-06.md` in the TS repo (why the transpiler keeps breaking).

## 1. Goal

Rebuild safesh as one Rust binary. It is a non-interactive bash runner for AI agents. It parses bash, runs commands directly, and checks every command at the point it executes.

The environment stays fairly open. safesh is a guardrail at the exec point, not a jail.

### Why change

Today safesh has two paths. Simple commands pass through to native bash. Everything else is transpiled to TypeScript and run under Deno, which means emulating bash semantics in TS. Most recurring bugs come from that emulation. A real bash engine with a policy hook removes the whole class.

### Non-goals

- No interactive shell. No line editor, completion or prompt.
- No zsh dialect. Agents write bash: only 2 of 15,831 transcript commands used zsh-only syntax.
- No OS sandbox (Seatbelt, Landlock, AppContainer).
- No TypeScript mode, stdlib, JSR library, task runner or MCP server.
- No `external` config or `src/external` port. Argv rules (4.2) replace them.

## 2. Decisions

| Topic | Decision |
|---|---|
| Language | Rust, single binary |
| Dialect | bash, non-interactive |
| Engine | embed `brush-core` (MIT); no fork of brush |
| Control point | exec hook (`ProcessLauncher`) plus a redirect gate (`check_open`) |
| Policy base | `deno_permissions` behind a facade, in Deno's enforcement shape |
| OS sandbox | none |
| Posture | allowlist plus prompt, same as today, with argv rules on top |
| Prompt timing | static pre-check prompts before the run; runtime hook is the backstop |
| Config | JSON only; one-time converter for `config.ts` |
| Dropped | TS mode, stdlib, transpiler, coreutils emulation, vfs, JSR library, task runner, MCP server, `external` |
| Platforms | macOS and Linux together; Windows via WSL2 first, native later |

Numbered decisions D1 to D6 are in section 9.

## 3. Boundary: what safesh covers

safesh sees every command that **our bash engine** runs. That includes commands inside loops, `$( )`, pipelines, subshells, functions, `eval`, `source`, and nested `bash -c` (4.4).

safesh does **not** see what other programs do on their own. Examples are a Python script calling `os.remove`, `make` running its recipe lines with its own `/bin/sh`, `npm run` scripts, and git hooks. This is accepted for a "fairly open" environment. User docs must say it plainly.

One consequence needs attention. Today, file safety for `rm`, `mv`, `cp`, `chmod` and similar tools comes from Deno's `--allow-write`. Those commands skip the command gate because the TS runtime enforced writes. With Deno gone, the exec hook must check their path arguments itself (4.3).

## 4. Policy model

### 4.1 Command allowlist (carried over)

- `permissions.run` defaults to the current 211-entry `SAFE_COMMANDS`.
- Approvals at once, session, project and global scope work as today.
- `allowProjectCommands` keeps running any file under the workspace roots.
- `node`, `bun`, `deno` and `tsx` with a script file are judged by the script, like running that file directly. It runs without asking when it is under the roots, in the session scratchpad, or granted. Otherwise the prompt and its grant name the script.
  - The interpreter must be the program its name finds on PATH (D2). An allowed interpreter name stays allowed.
  - A missing operand that looks like a script path (a `/` or a JS/TS extension) is judged by that path, since the same command may write it first. The gate checks it again right before it runs.
  - Inline code (`node -e`), no script operand, an operand that is not a script, and other subcommands (`deno fmt`, `bun x`) are judged by the interpreter, as before.
  - The Interpret stage finds the script (`Item::RunScript`), so the pre-check and the runtime agree.
- `rm`, `rmdir`, `cp`, `mv`, `mkdir`, `touch`, `ln` and `chmod` stay allowed by name, as in TS, where they were sandboxed builtins. Their path arguments are checked through the command-spec table (4.3).
- New: the check uses the **resolved program path**, not only the basename (D2). This closes today's gap where `/tmp/x/git` passes because `git` is allowed.

### 4.2 Argv rules (new)

Prefix rules on the expanded argv, with three results: allow, ask, deny. Deny beats ask, and ask beats allow.

```json
"rules": [
  { "match": ["git", "push", "--force*"], "action": "ask" },
  { "match": ["git", "push", "-f"],       "action": "ask" },
  { "match": ["sudo", "**"],              "action": "ask" },
  { "match": ["curl", "**", "|", "sh"],   "action": "ask" }
]
```

Pipeline-shaped rules such as `curl | sh` are matched by the static pre-check. The runtime hook sees one process at a time.

A rule's first element matches `argv[0]` by basename. An allow rule still covers only the program its name resolves to through the session's PATH (D2), or a path the rule spells out itself. `/tmp/x/git status` does not pass a `git status` allow rule, and neither does `git status` after the script puts `/tmp/x` first on PATH.

### 4.3 Path arguments for file-changing commands (new, required)

A command-spec table says which argv slots are write or read paths for each known command. The runtime hook checks those paths against `permissions.write` and `denyWrite`.

| Command | Write paths |
|---|---|
| `rm`, `shred` | all operands, as deletes (see below) |
| `rmdir`, `touch`, `mkdir`, `truncate` | all operands |
| `mv`, `cp`, `install`, `ln`, `rsync` | destination, plus sources for `mv`, as deletes |
| `chmod`, `chown`, `chgrp` | operands after the mode or owner |
| `tee` | all operands |
| `sed -i`, `perl -i` | file operands |
| `dd` | `of=` |
| `tar -x`, `unzip` | `-C` / `-d` target, or cwd |
| `curl -o`, `wget -O` | output file |
| `find -delete` | search root, or cwd, as a delete |
| `git clean` | cwd, or the `-C` dir |

Rules:

- Paths are made absolute against the runtime cwd. Symlinks are resolved, as today.
- An `ask` result goes through the normal retry flow.
- A known writer with an argv shape we can't parse results in `ask`, not allow.
- The table is mechanical to build. Its tests come from GNU and BSD man pages.

**Deletes** (`rm`, `shred`, `mv` sources, `find -delete`, `find -exec rm`) get a stricter check than writes, in `policy/delete.rs`:

| Result | Path |
|---|---|
| Deny, no approval possible | `/` and its direct children, a drive or user dir (`/Volumes/x`, `/Users/x`), home, a workspace root, the temp dir itself, any dir above one of these, and any dir holding an existing `denyWrite` or safesh state path |
| Allow | strictly inside a workspace root, a temp dir or a saved `permissions.write` path |
| Ask | in one of those places: git data (`.git`, except `*.lock`) and a dir that holds a `.git` dir. Also anything inside a workspace root or write path as wide as home |
| Deny, needs a saved write grant | everything else, including `~/.*` dirs (writable by default) |

- A workspace root or write path as wide as home does not allow deletes in it. Approving a path at a prompt allows that exact path. A once-grant for a write does not allow a delete outside the workspace, so auto drive can't open one.
- A symlink is checked both where it sits and where it points.
- `find` with a test that narrows the match (`-name '*.o'`) may start at a workspace root or temp dir. Without one, `find . -delete` counts as `rm -rf .`.
- `rmdir` removes only empty dirs, so it stays a plain write.
- A prompt from a destructive command (`spec::is_destructive`) is marked, and auto drive leaves it to the user.

### 4.4 Wrappers

| Wrapper | Handling |
|---|---|
| Starters: `env`, `nice`, `nohup`, `time`, `timeout`, `stdbuf`, `lockf`, `flock`, `caffeinate`, `taskpolicy`, `arch`, `setsid`, `ionice`, `chrt`, `watch`, `parallel`, `script` | check only the inner argv, plus the starter's own files (lock file, `time -o`). The starter gets no prompt and no grant. With no inner command it is checked by its own name. An unknown flag asks. `./nice` is not the `nice` on PATH, so it asks about itself |
| `watch 'cmd'`, `flock -c` | the string is a shell line: the engine takes it over, and the pre-check reads it like a script. `script -c` is checked as `sh` |
| `parallel` | check the words before `:::`. Writers `ask`, since more paths come from input. It asks when the input holds the commands |
| `xargs` | check `xargs <cmd>` as `<cmd>`; path args are unknown, so writers `ask`. It asks when the input would name the command (`xargs env`, `xargs tmux new-window`) |
| `find -exec/-execdir/-ok` | check the `-exec` argv; `{}` counts as a path under the search root |
| `sudo`, `doas` | always `ask` |
| `bash -c`, `sh -c`, `bash script.sh` | re-exec safesh as the child shell, so the payload hits the hook |
| `./script.sh` with a `sh`/`bash`/`dash`/`zsh` `#!` | same re-exec, when the script is under the project roots or in the session scratchpad. Shell-script tools on PATH (a git wrapper, `brew`) run natively |
| `ssh`, `docker exec`, `kubectl exec` | the command runs elsewhere; check the outer command only |

A shell that another program starts is taken over too (GitHub #1). `spec::takeovers` says where the shell sits in the argv: after a starter, `xargs` or `find -exec`. The launcher puts `/usr/bin/env <context> safesh shell --` there, so `nice bash x.sh` needs no grant for `bash`, and each command in `x.sh` is checked. The context goes on the command line because the script may change the env on the way (`env -i bash x.sh`). A shell script given by path (`nice ./x.sh`) is handled the same way. `sudo`, `parallel` and Windows have no takeover, so there a shell gets a run check. A `bash` started by `make` or `python` is outside the boundary (section 3).

### 4.5 Redirects and builtins

- `>`, `>>` and `<>` targets are checked against write rules. `<` targets are checked against read rules.
- `source` and `.` are checked against read rules. `exec` goes through the exec hook.
- `cd` is not gated. It sets the cwd that later checks use.
- brush's optional in-process coreutils builtins stay disabled, so `rm` and friends are always real execs.

### 4.6 Static pre-check

This replaces `passthrough-analyzer.ts` and the prehook's command extraction, built on the brush-parser AST. It is not a line-by-line port. The TS analyzer decided whether native bash or zsh could run a script, and much of it handled zsh word-splitting and glob differences. That part is dropped.

The pre-check lists every command it would run, every redirect and `source` target, the cwd at each point, and the final cwd. Anything not allowed causes a deny-with-retry before the run, as today.

When the analyzer can't resolve something, such as `$x` as a command name, it allows the run and the runtime hook decides. This removes the static-resolution bug class without weakening checks.

Walk rules:
- It walks into `$( )`, backticks, `<( )` and unquoted here-doc bodies. TS's permission check never looked inside `$( )`, so those commands now prompt before the run instead of failing at runtime.
- Variables follow bash scoping. Subshells, substitutions and pipeline stages get their own scope; `{ }` groups don't. `FOO=x cmd` applies only to `cmd`. `export A=1` counts as an assignment.
- Redirect and command cwds stop being known after a `cd` the walk can't be sure ran. The final cwd assumes every `&&` step succeeds.
- Wrappers like `env`, `xargs` and `bash -c` are plain commands here. Unwrapping happens in the shared Interpret stage, so the pre-check and the runtime can't disagree.
- `source` and `.` targets are read checks. `cd` is not checked; it only moves the tracked cwd.
- Control-plane commands pass through untouched: `safesh run|retry|retry-path`, plus `desh retry|retry-path` for one release. This applies only when the whole script is such calls, joined by `&&`/`;` or followed by a literal `cd`, with literal words and fd-duplication redirects only. Anything else takes the normal pre-check, where `safesh` is allowed by name. TS accepted any script that contained a retry call, which let other commands skip checks.

### 4.7 tmux

The tmux server starts the commands, and it is no child of the run (GitHub #2).

| tmux command | Handling |
|---|---|
| `new-window`, `new-session`, `new-pane`, `split-window`, `respawn-*`, `display-popup`, `run-shell`, `pipe-pane` | the engine takes over the command. The pre-check reads it like a script. With no command, or only a shell (`zsh -l`), nothing changes |
| `send-keys` | the text is checked as a command line. A name that is no program passes, so answers and messages do. Text that starts a script asks, since the engine can't follow it |
| `source-file`, `bind-key`, `set-hook`, `if-shell`, `command-prompt`, `confirm-before`, `display-menu`, options that hold a command, `#(cmd)` in a format | ask |
| an unknown command or flag | ask |

- The window has the policy and session of the run that opened it, and outlives that run. Session and saved grants apply in it. An allow-once grant does not.
- A denial ends the window only.
- `exec zsh` at the end of a window command gives a real, unchecked shell, like a window opened without a command.
- Text sent in pieces, or through `paste-buffer`, is not put together. This guards against accidents, not against an agent that wants around it.

### 4.8 Reasons to always ask

An `Ask` item or an ask rule has nothing a list can hold. Approving it, at any scope, covers that exact argv for one run (`Config::once_argvs`). Another command that asks for the same reason still asks. So does a rerun whose arguments changed, such as a new `mktemp` path.

## 5. Runtime denial

A command can pass the pre-check and still be denied at runtime. An example is `x=$(pick); $x foo`. When that happens:

1. The exec hook returns an error, and brush reports exit status 126.
2. safesh writes a pending file with the denied argv and cwd.
3. stderr gets the same `[SAFESH] BLOCKED` text and retry command the hook prints today.
4. The script stops. A policy denial forces a `set -e` style abort, so later commands don't run on a broken assumption.

Partial side effects are possible in this case. The pre-check keeps it rare.

## 6. Config, state and migration

### 6.1 Config

- Same file locations, merge order and merge rules as today. Lists merge by union, and deny lists only grow.
- JSON only. TS-only fields are dropped: `imports`, `denoFlags`, `vfs`, `nativeCommands`, `projectTemp`, `alwaysTranspile`, `tasks`, `external`. The loader warns when it sees one.
- New fields: `rules` (4.2), plus optional overrides for the command-spec table.
- Converter: the **last TS release** adds `desh migrate-config`. It imports each `config.ts` and `config.local.ts` with Deno and writes the JSON equivalent next to it. It runs under Deno because `.ts` configs can hold arbitrary code. The Rust binary warns when it finds a `.ts` config with no `.json` beside it.

### 6.2 State files

- Session files keep their format and location: `<project>/.temp/safesh/session-<id>.json`.
- Pending files keep their format: `<state>/pending/`, with a 5-minute TTL. `<state>` was `/tmp/safesh` and is now `~/.local/state/safesh` (see architecture.md).
- Scratchpad trust rules port unchanged.
- Worktree detection ports unchanged.
- Only cwd persists between agent calls, through the `&& cd '<final>'` trailer, as today.

### 6.3 Behavior changes

| Change | Status |
|---|---|
| Drop TS mode, library, task runner, MCP, `external` | approved 2026-11-05 |
| JSON-only config plus converter | approved 2026-11-05 |
| Path-arg checks for file-changing commands (4.3) | replaces Deno write enforcement; needed for parity |
| Check resolved program path, not basename (D2) | approved 2026-11-05 |
| Key session grants by hook stdin `session_id`, not env `CLAUDE_SESSION_ID` (D3) | approved 2026-11-05 |
| One choice numbering across all agents (D4) | approved 2026-11-05 |
| Load path grants from `config.local.json` (TS wrote them on `retry-path` "always" but never read them) | approved 2026-11-05 |
| Reject session and pending ids outside `[A-Za-z0-9_-]` | hardening; ids become file names |
| Allow and deny entries match in lexical and canonical form; symlinks resolve for missing files too | hardening; deny under macOS `/tmp` no longer slips past |
| Shell writes to policy files are denied: `<state>`, the global config dir, and `.config/safesh` and `.temp/safesh` under each workspace root and the cwd | approved 2026-11-06; closes an agent self-grant path |

Any further change that breaks current behavior needs sign-off before it ships.

## 7. Platforms

- **macOS and Linux:** the same code, with no sandbox code to differ. CI runs on both.
- **Windows via WSL2:** this is the Linux build, so it only needs docs and a CI smoke test.
- **Native Windows (later, experimental):**
  - Covers only the Claude Code Bash tool when it runs through Git Bash. The PowerShell tool is not covered.
  - brush on Windows is experimental, and UNC paths are a known gap.
  - Policy needs extra handling:
    - Resolve through PATHEXT and exec the resolved absolute path.
    - Treat `cmd /c`, `powershell -Command`, `wsl.exe` and `bash.exe` as `ask` wrappers.
    - Normalize case and `\\?\` paths before matching.

## 8. Testing strategy

| Suite | Source | Use |
|---|---|---|
| Policy spec | ~650 shell-independent TS tests (policy, config, session, pending, retry) | port as Rust tests; same inputs, same decisions |
| Hook golden files | recorded stdin/stdout JSON per agent | byte-compatible output check |
| Analyzer differential | 15,831 transcript commands | parse-only: diff TS analyzer vs Rust analyzer output (commands, redirects, final cwd) |
| Engine conformance | `tests/bugs` (57), `tests/conformance/differential.test.ts`, field-issue files | run in brush and in bash in a temp dir; diff stdout, stderr, status |
| Hook coverage | new | `rm` in loops, `$( )`, `$x`, `eval`, `bash -c`, `xargs`, `find -exec`, redirects |

The transcript corpus is never executed. It is parsed only.

## 9. Decisions (approved 2026-11-05)

- **D1:** P0 spike approved and done. It passed; see `rust-runner-spike-results.md`.
- **D2:** check the resolved program path, not just the basename.
- **D3:** key session grants by hook stdin `session_id`. Existing `session-default.json` grants stop applying.
- **D4:** one choice numbering, the hook's 1-5, for every agent.
- **D5:** the Rust code lives in its own repo, `~/dev/safesh-rs`, which has no remote yet.
- **D6:** enforcement follows Deno's shape, with `deno_permissions` as the policy base behind a facade. See `architecture.md` section 3.
