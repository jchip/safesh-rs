//! End to end tests for the hook asking the user through a fake tmux popup.
//! Channel binaries come only from `SAFESH_TEST_BIN_DIRS`, so no real tmux or dialog opens.
//!
//! Unix only: the fake tmux is a `#!/bin/sh` script, and tmux is a Unix channel.
#![cfg(unix)]

mod common;
use common::*;

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

const FAKE_TMUX: &str = r#"#!/bin/sh
if [ "$1" = "display-message" ]; then
  case "$*" in *session_name*) echo '1 %1 work:2 (claude)' ;; *) echo 1 3.8 ;; esac
  exit 0
fi
for a in "$@"; do
  if [ "$a" = "-C" ]; then echo close >> "$FAKE_LOG"; exit 0; fi
done
for last; do :; done
for a in "$@"; do echo "$a" >> "$FAKE_LOG.args"; done
echo "start" >> "$FAKE_LOG"
[ -n "$FAKE_DELAY" ] && sleep "$FAKE_DELAY"
sh -c "$last" < "$FAKE_INPUT" >> "$FAKE_LOG.screen"
echo "end" >> "$FAKE_LOG"
"#;

const TOOL: &str = "./hello.sh";

struct T {
    e: Env,
    bin: std::path::PathBuf,
    log: std::path::PathBuf,
    input: std::path::PathBuf,
}

impl T {
    /// `input` is what the fake popup user types.
    fn new(input: &str) -> Self {
        Self::with_env(input, Env::new())
    }

    fn with_env(input: &str, e: Env) -> Self {
        let bin = e.root.join("fakebin");
        fs::create_dir(&bin).unwrap();
        let p = bin.join("tmux");
        fs::write(&p, FAKE_TMUX).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        // Only tmux is listed, so a GUI channel can never run. Sessions otherwise trust project scripts.
        e.write_global_config(r#"{"approval":{"channels":["tmux"]},"allowProjectCommands":false}"#);
        e.write("hello.sh", "#!/bin/sh\necho ran-tool\n");
        fs::set_permissions(e.proj.join("hello.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let t = Self {
            log: e.root.join("log"),
            input: e.root.join("input"),
            bin,
            e,
        };
        t.type_input(input);
        t
    }

    fn type_input(&self, s: &str) {
        fs::write(&self.input, s).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The fake popup's args (one per line) and what it showed.
    fn popup(&self) -> (String, String) {
        let read = |ext: &str| fs::read_to_string(self.log.with_extension(ext)).unwrap_or_default();
        (read("args"), read("screen"))
    }

    fn hook_with(&self, args: &[&str], command: &str, session: &str, env: &[(&str, &str)]) -> Hook {
        wait_hook(self.spawn_hook(args, command, session, env))
    }

    fn spawn_hook(
        &self,
        args: &[&str],
        command: &str,
        session: &str,
        env: &[(&str, &str)],
    ) -> std::process::Child {
        let mut c = self.e.safesh(args);
        c.env_remove("SAFESH_APPROVAL")
            .env("SAFESH_TEST_BIN_DIRS", &self.bin)
            .env("TMUX", "/fake,1,0")
            .env("TMUX_PANE", "%1")
            .env("FAKE_LOG", &self.log)
            .env("FAKE_INPUT", &self.input)
            .envs(env.iter().copied());
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hook");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(self.e.input(command, session).as_bytes())
            .unwrap();
        child
    }

    fn hook(&self, command: &str) -> Hook {
        self.hook_with(&["hook", "claude"], command, "s1", &[])
    }

    /// Hook must allow; then runs the rewrite with the fake popup reachable.
    fn run(&self, command: &str) -> Run {
        let h = self.hook(command);
        assert_eq!(h.decision(), "allow", "{} {}", h.stdout, h.stderr);
        assert_eq!(self.log(), "", "the hook asked: {}", self.log());
        let mut c = std::process::Command::new(sh_path());
        c.arg("-c").arg(h.command());
        let o = self.e.safesh(&[]);
        c.env_clear()
            .envs(o.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
            .current_dir(&self.e.proj)
            .env_remove("SAFESH_APPROVAL")
            .env("SAFESH_TEST_BIN_DIRS", &self.bin)
            .env("TMUX", "/fake,1,0")
            .env("TMUX_PANE", "%1")
            .env("FAKE_LOG", &self.log)
            .env("FAKE_INPUT", &self.input);
        Run::of(&c.output().expect("spawn sh"))
    }
}

fn wait_hook(child: std::process::Child) -> Hook {
    let o = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    Hook {
        code: o.status.code().unwrap_or(-1),
        json: serde_json::from_str(&stdout).ok(),
        stdout,
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// Value after `flag` in a rewritten command.
fn arg_of(cmd: &str, flag: &str) -> String {
    let mut it = cmd.split_whitespace();
    it.find(|w| *w == flag)
        .and_then(|_| it.next())
        .unwrap_or_else(|| panic!("no {flag} in {cmd}"))
        .to_string()
}

fn pending_files(t: &T) -> usize {
    let n = |d: &str| fs::read_dir(t.e.state.join(d)).map_or(0, Iterator::count);
    n("pending") + n("pending-path")
}

fn assert_text_menu(h: &Hook) {
    assert_eq!(h.decision(), "deny", "{} {}", h.stdout, h.stderr);
    assert!(h.reason().contains("safesh retry --id="), "{}", h.reason());
}

#[test]
fn once_runs_then_is_used_up() {
    let t = T::new("1\n");
    let h = t.hook(TOOL);
    let cmd = h.command();
    assert!(cmd.contains("--pending "), "{} {}", h.stdout, h.stderr);
    let r = t.e.sh(&cmd);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout.trim(), "ran-tool");
    let again = t.e.sh(&cmd);
    assert_ne!(again.code, 0, "once-grant reused: {}", again.stdout);
    assert!(!again.stdout.contains("ran-tool"));
    assert!(t.log().contains("start"));
}

#[test]
fn project_answer_saves_to_project_config() {
    let t = T::new("3\n");
    let h = t.hook(TOOL);
    assert!(
        h.command().contains("--pending "),
        "{} {}",
        h.stdout,
        h.stderr
    );
    let cfg = fs::read_to_string(t.e.proj.join(".config/safesh/config.local.json")).unwrap();
    assert!(cfg.contains("hello.sh"), "{cfg}");
    assert_eq!(pending_files(&t), 0);
}

#[test]
fn session_answer_saves_session_grant() {
    let t = T::new("2\n");
    let h = t.hook(TOOL);
    assert!(
        h.command().contains("--pending "),
        "{} {}",
        h.stdout,
        h.stderr
    );
    let s = fs::read_to_string(t.e.proj.join(".temp/safesh/session-s1.json")).unwrap();
    assert!(s.contains("hello.sh"), "{s}");
}

#[test]
fn global_answer_saves_global_config() {
    let t = T::new("4\n");
    let h = t.hook(TOOL);
    assert!(
        h.command().contains("--pending "),
        "{} {}",
        h.stdout,
        h.stderr
    );
    let g = fs::read_to_string(t.e.home.join(".config/safesh/config.json")).unwrap();
    assert!(g.contains("hello.sh"), "{g}");
    assert!(g.contains("tmux"), "approval config lost: {g}");
}

#[test]
fn deny_answer_is_plain_denial() {
    let t = T::new("5\n");
    let h = t.hook(TOOL);
    assert_eq!(h.decision(), "deny", "{}", h.stdout);
    assert!(h.reason().contains("DENIED by the user"), "{}", h.reason());
    assert!(
        !h.reason().to_lowercase().contains("retry"),
        "{}",
        h.reason()
    );
    assert_eq!(pending_files(&t), 0);
}

#[test]
fn no_answer_gives_text_menu() {
    let t = T::new("");
    let h = t.hook(TOOL);
    assert_text_menu(&h);
    assert!(t.log().contains("start"));
}

#[test]
fn approval_off_gives_text_menu_without_tmux() {
    let t = T::new("1\n");
    let h = t.hook_with(
        &["hook", "claude"],
        TOOL,
        "s1",
        &[("SAFESH_APPROVAL", "off")],
    );
    assert_text_menu(&h);
    assert_eq!(t.log(), "");
}

#[test]
fn hard_denial_never_asks() {
    let t = T::new("1\n");
    t.e.write_global_config(
        r#"{"approval":{"channels":["tmux"]},"allowProjectCommands":false,"rules":[{"match":["git","push","--force","**"],"action":"deny"}]}"#,
    );
    let h = t.hook("git push --force origin main");
    assert_eq!(h.decision(), "deny", "{}", h.stdout);
    assert!(h.reason().contains("DENIED"), "{}", h.reason());
    assert_eq!(t.log(), "");
    assert_eq!(pending_files(&t), 0);
}

// Reads outside the workspace are allowed by default, so the path prompt is a write.
#[test]
fn path_write_once_runs() {
    let t = T::new("1\n");
    let f = t.e.outside.join("out.txt");
    let h = t.hook(&format!("echo outside-data > {}", f.display()));
    let cmd = h.command();
    assert!(cmd.contains("--pending "), "{} {}", h.stdout, h.stderr);
    assert!(t.log().contains("start"));
    let (args, screen) = t.popup();
    assert!(
        args.lines()
            .any(|a| a == " safesh: allow writing this path? "),
        "{args}"
    );
    assert!(
        screen.contains(&format!("path: {}", f.display())),
        "{screen}"
    );
    assert!(screen.contains("command: echo outside-data > "), "{screen}");
    assert!(screen.contains("tmux: work:2 (claude)"), "{screen}");
    assert!(!f.exists());
    let r = t.e.sh(&cmd);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(fs::read_to_string(&f).unwrap().trim(), "outside-data");
}

#[test]
fn once_grant_with_wrong_script_fails() {
    let t = T::new("1\n");
    let cmd = t.hook(TOOL).command();
    let pending = arg_of(&cmd, "--pending");
    let other = t.hook("echo other").command();
    let other_id = arg_of(&other, "--id");
    assert_ne!(other_id, arg_of(&cmd, "--id"));
    let exe = env!("CARGO_BIN_EXE_safesh");
    let r =
        t.e.run_safesh(&["run", "--id", &other_id, "--pending", &pending]);
    assert_ne!(r.code, 0, "{exe}: {}", r.stdout);
    // The failed claim burns the grant, so the right script can't use it either.
    let r = t.e.sh(&cmd);
    assert_ne!(r.code, 0, "{}", r.stdout);
}

#[test]
fn agent_typed_run_pending_is_checked() {
    let t = T::new("");
    let h = t.hook_with(
        &["hook", "claude"],
        "safesh run --id abc --pending def",
        "s1",
        &[("SAFESH_APPROVAL", "off")],
    );
    assert_ne!(h.stdout, "", "passed through unchanged");
    assert_ne!(h.command(), "safesh run --id abc --pending def");
}

#[test]
fn budget_cuts_a_slow_popup() {
    let t = T::new("1\n");
    let start = Instant::now();
    let h = t.hook_with(
        &["hook", "claude", "--budget-sec", "1"],
        TOOL,
        "s1",
        &[("FAKE_DELAY", "5")],
    );
    assert_text_menu(&h);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

// Claude Code ran parallel hooks one after another in a live test, so this checks the queue directly.
#[test]
fn parallel_hooks_show_one_popup_at_a_time() {
    let t = T::new("1\n");
    let slow = [("FAKE_DELAY", "0.5")];
    let a = t.spawn_hook(&["hook", "claude"], TOOL, "s1", &slow);
    let b = t.spawn_hook(&["hook", "claude"], TOOL, "s1", &slow);
    let (a, b) = (wait_hook(a), wait_hook(b));
    let (pa, pb) = (
        arg_of(&a.command(), "--pending"),
        arg_of(&b.command(), "--pending"),
    );
    assert_ne!(pa, pb);
    let log = t.log();
    let popups: Vec<&str> = log.lines().filter(|l| *l != "close").collect();
    assert_eq!(popups, ["start", "end", "start", "end"], "log: {log}");
}

#[test]
fn default_budget_still_asks() {
    let t = T::new("1\n");
    let h = t.hook_with(&["hook", "claude"], TOOL, "s1", &[]);
    assert!(
        h.command().contains("--pending "),
        "{} {}",
        h.stdout,
        h.stderr
    );
    assert!(t.log().contains("start"));
}

/// The command name is only known at runtime, so the hook allows and the gate asks.
const HIDDEN_TOOL: &str = "x=$(echo ./hello.sh); $x; echo after";

#[test]
fn runtime_once_goes_on_without_a_rerun() {
    let t = T::new("1\n");
    let r = t.run(HIDDEN_TOOL);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout, "ran-tool\nafter\n");
    assert!(t.log().contains("start"));
    assert_eq!(pending_files(&t), 0);
    // Once is for this run only: the next run asks again.
    t.type_input("");
    fs::remove_file(&t.log).unwrap();
    let again = t.run(HIDDEN_TOOL);
    assert_eq!(again.code, 126, "once-grant reused: {}", again.stdout);
    assert!(t.log().contains("start"));
}

#[test]
fn runtime_project_answer_saves_to_project_config() {
    let t = T::new("3\n");
    let r = t.run(HIDDEN_TOOL);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("after"), "{}", r.stdout);
    let cfg = t.e.read_proj(".config/safesh/config.local.json");
    assert!(cfg.contains("hello.sh"), "{cfg}");
}

#[test]
fn runtime_deny_stops_without_retry() {
    let t = T::new("5\n");
    let r = t.run(HIDDEN_TOOL);
    assert_eq!(r.code, 126, "{}", r.stdout);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert!(r.stderr.contains("DENIED by the user"), "{}", r.stderr);
    assert!(!r.stderr.contains("retry"), "{}", r.stderr);
    assert_eq!(pending_files(&t), 0);
}

#[test]
fn runtime_no_answer_gives_text_menu() {
    let t = T::new("");
    let r = t.run(HIDDEN_TOOL);
    assert_eq!(r.code, 126, "{}", r.stdout);
    assert!(r.stderr.contains("safesh retry --id="), "{}", r.stderr);
    assert!(t.log().contains("start"));
}

#[test]
fn runtime_timeout_zero_turns_prompts_off() {
    let t = T::new("1\n");
    t.e.write_global_config(
        r#"{"approval":{"channels":["tmux"],"runtimeTimeoutSec":0},"allowProjectCommands":false}"#,
    );
    let r = t.run(HIDDEN_TOOL);
    assert_eq!(r.code, 126, "{}", r.stdout);
    assert_eq!(t.log(), "");
}

/// A nested shell asks too, with the channel settings the run started with, even when the
/// script drops them.
#[test]
fn runtime_nested_shell_asks_and_goes_on() {
    let t = T::new("1\n");
    let f = t.e.outside.join("nested.txt");
    t.e.write("w.sh", &format!("echo data > {}\n", sh_word(&f)));
    let r = t.run("unset TMUX TMUX_PANE; bash w.sh; echo after");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("after"), "{}", r.stdout);
    assert_eq!(fs::read_to_string(&f).unwrap().trim(), "data");
    let (args, _) = t.popup();
    assert!(
        args.lines()
            .any(|a| a == " safesh: allow writing this path? "),
        "{args}"
    );
}

/// A program outside the workspace, run by its full path from a nested script, as a build
/// script runs `/bin/launchctl` (SSH-747). Returns the full path, which is what the gate asks
/// about and what the grant must hold.
fn nested_outside_tool(t: &T) -> String {
    let bin = t.e.outside.join("bin");
    fs::create_dir(&bin).unwrap();
    let tool = bin.join("tool747");
    fs::write(&tool, "#!/bin/sh\necho ran-tool747\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    t.e.write(
        "nested.sh",
        &format!(
            "set -eu\nE=\"$({} 2>/dev/null || true)\"\necho \"got $E\"\n",
            sh_word(&tool)
        ),
    );
    tool.to_string_lossy().into_owned()
}

const NESTED_RUN: &str = "bash nested.sh; echo after";

/// The answer saved the grant: the run went on, and the next identical run needs no prompt.
fn assert_saved_and_next_run_allowed(t: &T, r: &Run, saved: &str, tool: &str) {
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert_eq!(r.stdout, "got ran-tool747\nafter\n", "{}", r.stderr);
    assert!(!r.stderr.contains("DENIED"), "{}", r.stderr);
    assert!(t.log().contains("start"), "no popup: {}", t.log());
    assert!(saved.contains(&format!("\"{tool}\"")), "{saved}");
    t.type_input("");
    fs::remove_file(&t.log).unwrap();
    let again = t.run(NESTED_RUN);
    assert_eq!(again.code, 0, "{} {}", again.stdout, again.stderr);
    assert_eq!(again.stdout, "got ran-tool747\nafter\n");
    assert_eq!(t.log(), "", "the next run asked again");
}

#[test]
fn runtime_nested_global_answer_saves_and_next_run_is_allowed() {
    let t = T::new("4\n");
    let tool = nested_outside_tool(&t);
    let r = t.run(NESTED_RUN);
    let g = fs::read_to_string(t.e.home.join(".config/safesh/config.json")).unwrap();
    assert_saved_and_next_run_allowed(&t, &r, &g, &tool);
}

#[test]
fn runtime_nested_project_answer_saves_and_next_run_is_allowed() {
    let t = T::new("3\n");
    let tool = nested_outside_tool(&t);
    let r = t.run(NESTED_RUN);
    let cfg = t.e.read_proj(".config/safesh/config.local.json");
    assert_saved_and_next_run_allowed(&t, &r, &cfg, &tool);
}

/// The pre-check path of SSH-747: after answer 4 or 3, the hook allows the same command again
/// without asking.
#[test]
fn hook_global_and_project_answers_allow_the_next_identical_command() {
    for answer in ["4\n", "3\n"] {
        let t = T::new(answer);
        let tool = nested_outside_tool(&t);
        let h = t.hook(&tool);
        assert!(
            h.command().contains("--pending "),
            "{answer}: {} {}",
            h.stdout,
            h.stderr
        );
        let r = t.e.sh(&h.command());
        assert_eq!(r.stdout.trim(), "ran-tool747", "{answer}: {}", r.stderr);
        t.type_input("");
        fs::remove_file(&t.log).unwrap();
        let again = t.hook(&tool);
        assert_eq!(again.decision(), "allow", "{answer}: {}", again.stdout);
        assert!(
            !again.command().contains("--pending "),
            "{answer}: {}",
            again.command()
        );
        assert_eq!(t.log(), "", "{answer}: the hook asked again");
    }
}

/// A runtime "allow for session" for a program the script names bare, found on PATH, covers
/// the hook's pre-check of that name too: the next command that uses it is not asked again.
#[test]
fn runtime_session_answer_for_path_name_covers_the_hook() {
    let e = Env::new();
    let bin = e.outside.join("bin");
    let e = e.with_path_prefix(bin.clone());
    let t = T::with_env("2\n", e);
    fs::create_dir(&bin).unwrap();
    let tool = bin.join("tool748");
    fs::write(&tool, "#!/bin/sh\necho ran-tool748\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    t.e.write("nested.sh", "set -eu\ntool748\n");
    let r = t.run("bash nested.sh");
    assert_eq!(r.stdout, "ran-tool748\n", "{}", r.stderr);
    assert!(t.log().contains("start"), "no popup: {}", t.log());
    let saved = t.e.read_proj(".temp/safesh/session-s1.json");
    assert!(saved.contains("\"tool748\""), "{saved}");
    t.type_input("");
    fs::remove_file(&t.log).unwrap();
    let again = t.hook("tool748");
    assert_eq!(again.decision(), "allow", "{}", again.stdout);
    assert!(
        !again.command().contains("--pending "),
        "{}",
        again.command()
    );
    assert_eq!(t.log(), "", "the hook asked again");
}

/// `approval.end` names the prompt kind, the numbers offered and the number picked, so a trace
/// settles what the user picked.
#[test]
fn approval_end_logs_request_offered_and_number() {
    let t = T::new("4\n");
    let h = t.hook(TOOL);
    assert!(h.command().contains("--pending "), "{}", h.stdout);
    let log = t.e.state.join("log");
    let ends: Vec<serde_json::Value> = fs::read_dir(&log)
        .unwrap()
        .flatten()
        .flat_map(|f| {
            fs::read_to_string(f.path())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<serde_json::Value>>()
        })
        .filter(|v| v["ev"] == "approval.end")
        .collect();
    let [end] = ends.as_slice() else {
        panic!("{ends:?}")
    };
    assert_eq!(end["request"], "command", "{end}");
    assert_eq!(end["offered"], serde_json::json!([1, 2, 3, 4, 5]), "{end}");
    assert_eq!(end["number"], 4, "{end}");
    assert_eq!(end["choice"], "Always allow (all projects)", "{end}");
}

/// An always-ask reason, and an ask rule, that the user approves in the prompt lets the run go on.
#[test]
fn approved_ask_only_problem_runs() {
    for answer in ["1\n", "3\n", "4\n"] {
        let t = T::new(answer);
        t.e.write_global_config(
            r#"{"approval":{"channels":["tmux"]},"rules":[{"match":["touch","**"],"action":"ask"}]}"#,
        );
        for (cmd, gone) in [
            ("echo junk.txt | xargs rm", true),
            ("touch junk.txt", false),
        ] {
            t.type_input(answer);
            t.e.write("junk.txt", "x");
            let h = t.hook(&format!("{cmd}; echo after"));
            let r = t.e.sh(&h.command());
            assert_eq!(r.stdout, "after\n", "{answer} {cmd}: {}", r.stderr);
            assert_eq!(!t.e.proj.join("junk.txt").exists(), gone, "{cmd}");
        }
    }
}

/// A background group or function waiting on an approval prompt when the foreground ends
/// finishes the prompt and removes its pending file (same behavior as before async `$!`).
#[test]
fn background_group_and_function_prompt_completes_without_leftover_pending() {
    for (name, script) in [
        ("group", "{ x=$(echo ./hello.sh); $x; } & echo fg-done"),
        (
            "func",
            "f() { x=$(echo ./hello.sh); $x; }; f & echo fg-done",
        ),
    ] {
        let harness = T::new("1\n");
        let hook = harness.hook(script);
        assert_eq!(
            hook.decision(),
            "allow",
            "case={name} {} {}",
            hook.stdout,
            hook.stderr
        );
        let mut cmd = std::process::Command::new(sh_path());
        cmd.arg("-c").arg(hook.command());
        let base = harness.e.safesh(&[]);
        cmd.env_clear()
            .envs(base.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
            .current_dir(&harness.e.proj)
            .env_remove("SAFESH_APPROVAL")
            .env("SAFESH_TEST_BIN_DIRS", &harness.bin)
            .env("TMUX", "/fake,1,0")
            .env("TMUX_PANE", "%1")
            .env("FAKE_LOG", &harness.log)
            .env("FAKE_INPUT", &harness.input)
            .env("FAKE_DELAY", "0.3");
        let run = Run::of(&cmd.output().expect("spawn sh"));
        assert_eq!(
            run.code, 0,
            "case={name} stdout={} stderr={}",
            run.stdout, run.stderr
        );
        assert!(
            run.stdout.contains("fg-done"),
            "case={name} stdout={}",
            run.stdout
        );
        assert!(
            run.stdout.contains("ran-tool"),
            "case={name} stdout={}",
            run.stdout
        );
        assert_eq!(
            pending_files(&harness),
            0,
            "case={name} left pending file behind"
        );
    }
}

/// Answered in the hook: the run must not ask about the same command again.
#[test]
fn allow_once_in_the_hook_clears_an_ask() {
    let t = T::new("1\n");
    t.e.write("f", "x");
    let h = t.hook("echo f | xargs rm");
    assert_eq!(h.decision(), "allow", "{} {}", h.stdout, h.stderr);
    let mut sh = std::process::Command::new(sh_path());
    sh.arg("-c").arg(h.command());
    let env = t.e.safesh(&[]);
    sh.env_clear()
        .envs(env.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .current_dir(&t.e.proj);
    let r = Run::of(&sh.output().expect("spawn sh"));
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert!(!t.e.proj.join("f").exists());
}

/// Answered at runtime: the arguments are only known then.
#[test]
fn allow_once_at_runtime_clears_an_ask() {
    let t = T::new("1\n");
    t.e.write("f", "x");
    let r = t.run("o=$(echo -f); echo f | xargs rm $o");
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert!(!t.e.proj.join("f").exists());
    assert_eq!(t.log().matches("start").count(), 1, "{}", t.log());
}
