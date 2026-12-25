//! `.sh` scripts: they run, and the commands inside them are still checked. This holds for
//! `bash s.sh`, `source`, and `./s.sh` through its `#!` line when the script is in the project.
//! `zsh` is treated as `bash`: its script is expected to be bash and runs in the same engine.

mod common;
use common::*;

/// Writes an executable script in the project.
fn script(e: &Env, rel: &str, body: &str) {
    e.write(rel, body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(e.proj.join(rel), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// An env whose PATH finds `deploy`, a real program on no allow list.
fn env_with_deploy() -> Env {
    let e = Env::new();
    let bin = e.outside.join("bin");
    fake_tool(&bin, "deploy");
    e.with_path_prefix(bin)
}

/// The run stopped with 126 at the denial, before `in2` and `after`.
fn assert_stopped(r: &Run) {
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stderr.contains("[SAFESH]"), "{}", r.stderr);
    assert!(!r.stdout.contains("in2"), "ran past denial: {}", r.stdout);
    assert!(!r.stdout.contains("after"), "ran past denial: {}", r.stdout);
}

#[test]
fn bash_script_runs_with_args() {
    let e = Env::new();
    script(&e, "s.sh", "echo \"arg=$1\" > out.txt; cat out.txt\n");
    let r = e.hook_run("bash s.sh hello; echo after");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout, "arg=hello\nafter\n");
}

/// A fake `zsh` on PATH: if it ever runs, the output says `RAN zsh`.
fn env_with_fake_zsh() -> Env {
    let e = Env::new();
    let bin = e.outside.join("bin");
    fake_tool(&bin, "zsh");
    fake_tool(&bin, "deploy");
    e.with_path_prefix(bin)
}

#[test]
fn zsh_script_runs_as_bash() {
    let e = env_with_fake_zsh();
    script(&e, "s.sh", "a=(x y); echo \"arg=$1 first=${a[0]}\"\n");
    let r = e.hook_run("zsh s.sh hello; echo after");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout, "arg=hello first=x\nafter\n");
}

#[test]
fn zsh_script_hidden_command_blocked() {
    let e = env_with_fake_zsh();
    script(&e, "s.sh", "x=$(echo deploy); $x; echo in2\n");
    let r = e.hook_run("zsh s.sh; echo after");
    assert_stopped(&r);
    assert!(!r.stdout.contains("RAN"), "{}", r.stdout);
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn zsh_shebang_script_runs_as_bash() {
    let e = env_with_fake_zsh();
    script(&e, "s.sh", "#!/usr/bin/env zsh\necho \"$0 arg=$1\"\n");
    let r = e.hook_run("./s.sh hello");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout, "./s.sh arg=hello\n");
}

#[test]
fn source_denied_write_stops_run() {
    let (t, th) = denied_target("safesh-e2e-source");
    let e = Env::new();
    script(&e, "s.sh", &format!("touch {t}\necho in2\n"));
    assert_stopped(&e.hook_run("source ./s.sh; echo after"));
    assert_absent(&th);
}

#[test]
fn bash_script_hidden_command_blocked() {
    let e = env_with_deploy();
    script(&e, "s.sh", "x=$(echo deploy); $x; echo in2\n");
    let r = e.hook_run("bash s.sh; echo after");
    assert_stopped(&r);
    assert!(!r.stdout.contains("RAN deploy"), "{}", r.stdout);
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn direct_script_runs_with_args() {
    let e = Env::new();
    script(
        &e,
        "s.sh",
        "#!/bin/sh\necho \"$0 arg=$1\" > out.txt; cat out.txt\n",
    );
    let r = e.hook_run("./s.sh hello; echo after");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout, "./s.sh arg=hello\nafter\n");
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn env_bash_script_runs_bash_syntax() {
    let e = Env::new();
    script(
        &e,
        "s.sh",
        "#!/usr/bin/env bash\na=(x y); [[ ${#a[@]} == 2 ]] && echo ok\n",
    );
    let r = e.hook_run("./s.sh");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(r.stdout, "ok\n");
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn shebang_options_apply() {
    let e = Env::new();
    script(&e, "s.sh", "#!/bin/sh -e\nfalse\necho in2\n");
    let r = e.hook_run("./s.sh; echo after");
    assert_eq!(r.stdout, "after\n", "{}", r.stderr);
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn direct_script_denied_write_stops_run() {
    let (t, th) = denied_target("safesh-e2e-direct");
    let e = Env::new();
    script(
        &e,
        "s.sh",
        &format!("#!/bin/sh\necho in; touch {t}; echo in2\n"),
    );
    let r = e.hook_run("./s.sh; echo after");
    assert_stopped(&r);
    assert!(r.stdout.contains("in"), "{}", r.stdout);
    assert_absent(&th);
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn direct_script_hidden_command_blocked() {
    let e = env_with_deploy();
    script(&e, "s.sh", "#!/bin/sh\nx=$(echo deploy); $x; echo in2\n");
    let r = e.hook_run("./s.sh; echo after");
    assert_stopped(&r);
    assert!(!r.stdout.contains("RAN deploy"), "{}", r.stdout);
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn env_bash_script_denied_write_stops_run() {
    let (t, th) = denied_target("safesh-e2e-envbash");
    let e = Env::new();
    script(
        &e,
        "s.sh",
        &format!("#!/usr/bin/env bash\ntouch {t}\necho in2\n"),
    );
    assert_stopped(&e.hook_run("./s.sh; echo after"));
    assert_absent(&th);
}

#[test]
#[cfg_attr(windows, ignore = "#! scripts do not start on Windows")]
fn script_calling_script_is_checked() {
    let (t, th) = denied_target("safesh-e2e-chain");
    let e = Env::new();
    script(&e, "s.sh", "#!/bin/sh\n./bin/t.sh\necho in2\n");
    script(&e, "bin/t.sh", &format!("#!/bin/sh\ntouch {t}\n"));
    assert_stopped(&e.hook_run("./s.sh; echo after"));
    assert_absent(&th);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the fake tool is a #! script, which does not start on Windows"
)]
fn shell_script_tool_outside_project_runs_natively() {
    // Allowed tools on PATH that are shell scripts (a git wrapper, brew) keep running as
    // before. Only agent scripts run in the engine.
    let td = tempfile::Builder::new()
        .prefix("rulebin")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let bin = td.path().canonicalize().unwrap();
    fake_tool(&bin, "deploy");
    std::fs::write(bin.join("safesh-wrap"), "#!/bin/sh\nx=$(echo deploy); $x\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            bin.join("safesh-wrap"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let e = Env::new().with_path_prefix(bin);
    e.write_global_config(r#"{"rules":[{"match":["safesh-wrap"],"action":"allow"}]}"#);
    let r = e.hook_run("safesh-wrap");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stdout.contains("RAN deploy"), "{}", r.stdout);
}

#[test]
fn background_builtin_finishes_output() {
    let e = Env::new();
    let r = e.hook_run("echo hi & echo after");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("after"), "{}", r.stdout);
    assert!(r.stdout.contains("hi"), "{}", r.stdout);
}

#[test]
fn root_directory_not_allowed() {
    let e = Env::new();
    let mut cmd = e.safesh(&["check", "echo test"]);
    cmd.current_dir("/");
    let o = cmd.output().expect("spawn safesh");
    let r = Run::of(&o);
    assert_ne!(r.code, 0);
    assert!(
        r.stderr
            .contains("running in root directory '/' is not allowed"),
        "stderr: {}",
        r.stderr
    );
}

#[test]
fn timeout_builtin_completes_within_limit() {
    let e = Env::new();
    let r = e.hook_run("timeout 5 echo timeout_success");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("timeout_success"), "{}", r.stdout);
}

#[test]
fn timeout_builtin_expires_exit_124() {
    let e = Env::new();
    let r = e.hook_run("timeout 0.1 sleep 2");
    assert_eq!(r.code, 124, "stdout={} stderr={}", r.stdout, r.stderr);
}

#[test]
fn timeout_builtin_preserve_status() {
    let e = Env::new();
    let r = e.hook_run("timeout --preserve-status 0.1 sleep 2");
    // Default signal is SIGTERM (15). 128 + 15 = 143.
    assert_eq!(r.code, 143, "stdout={} stderr={}", r.stdout, r.stderr);
}

#[test]
fn timeout_builtin_missing_operand_exit_125() {
    let e = Env::new();
    let r = e.hook_run("timeout");
    assert_eq!(r.code, 125, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stderr.contains("missing operand"), "{}", r.stderr);
}

#[test]
fn timeout_builtin_chained_command() {
    let e = Env::new();
    let r = e.hook_run("echo step1; timeout 10 echo step2");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("step1"), "{}", r.stdout);
    assert!(r.stdout.contains("step2"), "{}", r.stdout);
}

/// `-n` only checks syntax: nothing may run, whatever options stand beside it.
#[test]
fn syntax_check_never_runs_with_a_bad_option() {
    let e = Env::new();
    script(&e, "s.sh", "echo RAN; echo ran > marker.txt\n");
    for cmd in [
        "bash -o nosuchopt -n s.sh",
        "bash -n -o nosuchopt s.sh",
        "bash -o pipefail -o nosuchopt -n s.sh",
        "bash -n s.sh",
        "bash -o pipefail -n s.sh",
        "bash -n -c 'echo RAN'",
        "bash -o nosuchopt -n -c 'echo RAN'",
    ] {
        let r = e.hook_run(cmd);
        assert!(!r.stdout.contains("RAN"), "{cmd}: ran: {}", r.stdout);
    }
    assert_absent(e.proj.join("marker.txt"));
}
