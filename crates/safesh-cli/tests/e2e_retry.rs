mod common;
use common::*;

#[test]
fn unknown_command_blocked_then_retry_once_runs() {
    let e = Env::new();
    let h = e.hook("foobarbaz --version; echo after");
    assert_ne!(h.decision(), "allow", "{}", h.stdout);
    assert!(h.reason().contains("BLOCKED: foobarbaz"), "{}", h.reason());
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=1"]);
    // The command does not exist, so it fails to run, but the script itself is let through.
    assert!(
        r.stdout.contains("after"),
        "stdout={} stderr={}",
        r.stdout,
        r.stderr
    );
}

#[test]
fn retry_deny_runs_nothing() {
    let e = Env::new();
    let h = e.hook("foobarbaz; echo after > ran.txt");
    let id = h.pending_id();
    let r = e.run_safesh(&["retry", &format!("--id={id}"), "--choice=5"]);
    assert_eq!(r.code, 0);
    assert!(r.stderr.contains("denied"), "{}", r.stderr);
    assert!(!e.proj.join("ran.txt").exists());
    let again = e.run_safesh(&["retry", &format!("--id={id}"), "--choice=1"]);
    assert_ne!(again.code, 0, "pending id should be gone");
}

#[test]
fn retry_always_persists_and_next_hook_allows() {
    let e = Env::new();
    let h = e.hook("foobarbaz --version; echo after");
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=3"]);
    let cfg = e.proj.join(".config/safesh/config.local.json");
    let text = std::fs::read_to_string(&cfg).unwrap_or_else(|_| panic!("no config: {}", r.stderr));
    assert!(text.contains("foobarbaz"), "{text}");
    let h2 = e.hook("foobarbaz --version; echo after");
    assert_eq!(h2.decision(), "allow", "{}", h2.stdout);
}

#[test]
fn retry_session_scope_applies_to_same_session_only() {
    let e = Env::new();
    let h = e.hook("foobarbaz");
    e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=2"]);
    assert_eq!(e.hook("foobarbaz").decision(), "allow");
    assert_ne!(e.hook_as("claude", "foobarbaz", "s2").decision(), "allow");
}

#[test]
fn retry_always_global_persists_to_global_config() {
    let e = Env::new();
    let h = e.hook("foobarbaz");
    e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=4"]);
    let g = std::fs::read_to_string(e.home.join(".config/safesh/config.json")).unwrap();
    assert!(g.contains("foobarbaz"), "{g}");
    assert_eq!(e.hook("foobarbaz").decision(), "allow");
}

/// `xargs` is an allowed command, so only the "paths come from input" ask blocks this. A grant
/// of the name `xargs` alone can't clear that ask.
#[test]
fn retry_once_clears_an_ask_for_this_run_only() {
    let e = Env::new();
    e.write("f", "x");
    let h = e.hook("echo f | xargs rm");
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=1"]);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!e.proj.join("f").exists());
    assert_ne!(e.hook("echo f | xargs rm").decision(), "allow");
}

/// The grant is for the commands the prompt showed. One the pre-check could not read, because
/// its arguments are only known at runtime, still asks.
#[test]
fn retry_once_does_not_clear_another_commands_ask() {
    let e = Env::new();
    e.write("f", "x");
    e.write("g", "x");
    let h = e.hook("echo f | xargs rm; o=$(echo -f); echo g | xargs rm $o");
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=1"]);
    assert_ne!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stderr.contains("BLOCKED"), "{}", r.stderr);
    assert!(!e.proj.join("f").exists());
    assert!(e.proj.join("g").exists());
}

#[test]
fn retry_once_clears_an_ask_rule() {
    let e = Env::new();
    e.write_global_config(r#"{"rules":[{"match":["touch","ruled"],"action":"ask"}]}"#);
    let h = e.hook("touch ruled");
    assert!(h.reason().contains("BLOCKED"), "{}", h.reason());
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=1"]);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(e.proj.join("ruled").exists());
}

/// An approval clears asks only. A rule that denies the command by the time it runs still wins.
#[test]
fn retry_once_does_not_clear_a_deny_rule() {
    let e = Env::new();
    e.write("f", "x");
    let h = e.hook("echo f | xargs rm");
    e.write_global_config(r#"{"rules":[{"match":["xargs","rm"],"action":"deny"}]}"#);
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=1"]);
    assert_ne!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stderr.contains("denied by a rule"), "{}", r.stderr);
    assert!(e.proj.join("f").exists());
}

#[test]
fn retry_rejects_bad_choice() {
    let e = Env::new();
    let h = e.hook("foobarbaz");
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=9"]);
    assert_eq!(r.code, 1);
}

/// A write to a dir on no allow list: blocked, then granted by retry-path.
fn outside_write(e: &Env, name: &str) -> (String, std::path::PathBuf) {
    let dir = e.outside.clone();
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join(name);
    (format!("echo data > {}", sh_word(&f)), f)
}

#[test]
fn retry_path_write_once() {
    let e = Env::new();
    let (cmd, f) = outside_write(&e, "w1.txt");
    let h = e.hook(&cmd);
    assert!(
        h.reason().contains("PATH BLOCKED"),
        "{} {}",
        h.stdout,
        h.stderr
    );
    assert!(!f.exists());
    let r = e.run_safesh(&[
        "retry-path",
        &format!("--id={}", h.pending_id()),
        "--choice=w1",
    ]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(f.exists());
    assert!(
        e.hook(&cmd).reason().contains("PATH BLOCKED"),
        "once must not persist"
    );
}

#[test]
fn retry_path_write_session() {
    let e = Env::new();
    let (cmd, f) = outside_write(&e, "w2.txt");
    let h = e.hook(&cmd);
    let r = e.run_safesh(&[
        "retry-path",
        &format!("--id={}", h.pending_id()),
        "--choice=w2",
    ]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(f.exists());
    assert_eq!(e.hook(&cmd).decision(), "allow");
    assert_ne!(e.hook_as("claude", &cmd, "s2").decision(), "allow");
}

#[test]
fn retry_path_deny_leaves_nothing() {
    let e = Env::new();
    let t = "/etc/safesh-e2e-pathdeny";
    let h = e.hook(&format!("echo x > {t}"));
    assert!(h.reason().contains("PATH BLOCKED"), "{}", h.reason());
    let r = e.run_safesh(&[
        "retry-path",
        &format!("--id={}", h.pending_id()),
        "--choice=5",
    ]);
    assert_eq!(r.code, 0);
    assert!(r.stderr.contains("denied"), "{}", r.stderr);
    assert_absent(t);
}

#[test]
fn retry_path_bad_choice_fails() {
    let e = Env::new();
    let (cmd, f) = outside_write(&e, "bad.txt");
    let h = e.hook(&cmd);
    let r = e.run_safesh(&[
        "retry-path",
        &format!("--id={}", h.pending_id()),
        "--choice=zz",
    ]);
    assert_eq!(r.code, 1);
    assert!(!f.exists());
}

#[test]
fn runtime_block_offers_retry_that_resumes() {
    let e = Env::new();
    let dir = e.outside.clone();
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("rt.txt");
    let script = format!("x=$(echo touch); $x {}; echo after", sh_word(&f));
    let h = e.hook(&script);
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert_eq!(r.code, 126, "{}", r.stderr);
    assert!(!f.exists());
    let id = pending_id(&r.stderr);
    let r = e.run_safesh(&["retry-path", &format!("--id={id}"), "--choice=w1"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(f.exists());
    assert!(r.stdout.contains("after"));
}

fn hook_in(e: &Env, cwd: &std::path::Path, cmd: &str, session: &str) -> Hook {
    let stdin = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": cmd},
        "cwd": cwd,
        "session_id": session,
    })
    .to_string();
    e.hook_raw(&["hook", "claude"], &stdin)
}

#[test]
fn retry_project_from_worktree_persists_to_project_and_applies_across_worktrees() {
    let e = Env::new();
    std::fs::create_dir_all(e.proj.join(".git/worktrees/wt1")).unwrap();
    std::fs::create_dir_all(e.proj.join(".git/worktrees/wt2")).unwrap();
    let wt1 = e.proj.join(".worktrees/wt1");
    let wt2 = e.proj.join(".worktrees/wt2");
    std::fs::create_dir_all(&wt1).unwrap();
    std::fs::create_dir_all(&wt2).unwrap();
    std::fs::write(
        wt1.join(".git"),
        format!("gitdir: {}\n", e.proj.join(".git/worktrees/wt1").display()),
    )
    .unwrap();
    std::fs::write(
        wt2.join(".git"),
        format!("gitdir: {}\n", e.proj.join(".git/worktrees/wt2").display()),
    )
    .unwrap();

    let h = hook_in(&e, &wt1, "foobarbaz --version", "s1");
    assert_ne!(h.decision(), "allow", "{}", h.stdout);
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=3"]);
    let cfg = std::fs::read_to_string(e.proj.join(".config/safesh/config.local.json"))
        .unwrap_or_else(|err| panic!("missing project config.local.json ({err}): {}", r.stderr));
    assert!(cfg.contains("foobarbaz"), "{cfg}");
    assert!(!wt1.join(".config/safesh/config.local.json").exists());
    assert_eq!(
        hook_in(&e, &wt2, "foobarbaz --version", "s1").decision(),
        "allow"
    );
}

#[test]
fn retry_path_project_and_session_from_subdir_persist_to_project_root() {
    let e = Env::new();
    let sub = e.proj.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&e.outside).unwrap();

    let f_sess = e.outside.join("sess.txt");
    let cmd_sess = format!("echo x > {}", sh_word(&f_sess));
    let h_sess = hook_in(&e, &sub, &cmd_sess, "s1");
    let r_sess = e.run_safesh(&[
        "retry-path",
        &format!("--id={}", h_sess.pending_id()),
        "--choice=w2",
    ]);
    assert_eq!(r_sess.code, 0, "{}", r_sess.stderr);
    assert_eq!(hook_in(&e, &e.proj, &cmd_sess, "s1").decision(), "allow");
    assert_ne!(hook_in(&e, &e.proj, &cmd_sess, "s2").decision(), "allow");

    let f_proj = e.outside.join("proj.txt");
    let cmd_proj = format!("echo y > {}", sh_word(&f_proj));
    let h_proj = hook_in(&e, &sub, &cmd_proj, "s1");
    let r_proj = e.run_safesh(&[
        "retry-path",
        &format!("--id={}", h_proj.pending_id()),
        "--choice=w3",
    ]);
    assert_eq!(r_proj.code, 0, "{}", r_proj.stderr);
    assert!(!sub.join(".config/safesh/config.local.json").exists());
    assert_eq!(hook_in(&e, &e.proj, &cmd_proj, "s2").decision(), "allow");
}
