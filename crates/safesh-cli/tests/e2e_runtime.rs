mod common;
use common::*;

/// Hook must allow (the name is only known at runtime), then the rewrite must stop with 126
/// before `after`, and nothing may be created at `target`.
fn runtime_denied(script: &str, target: &std::path::Path, not_printed: &str) -> Run {
    let e = Env::new();
    let r = e.hook_run(script);
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(
        !r.stdout.contains(not_printed),
        "ran past denial: {}",
        r.stdout
    );
    assert!(r.stderr.contains("[SAFESH]"), "{}", r.stderr);
    assert_absent(target);
    r
}

#[test]
fn runtime_variable_command_name_denied() {
    let (t, th) = denied_target("safesh-e2e-var");
    runtime_denied(
        &format!("x=$(echo touch); $x {t}; echo after"),
        &th,
        "after",
    );
}

#[test]
fn runtime_denial_in_pipeline_stops_run() {
    let (t, th) = denied_target("safesh-e2e-pipe");
    let r = runtime_denied(
        &format!("x=$(echo touch); echo before; $x {t} | cat; echo after"),
        &th,
        "after",
    );
    assert!(r.stdout.contains("before"), "{}", r.stdout);
}

#[test]
fn runtime_denial_in_for_loop() {
    let (t, th) = denied_target("safesh-e2e-for");
    runtime_denied(
        &format!("x=$(echo touch); for i in 1 2; do $x {t}$i; echo after; done"),
        &th,
        "after",
    );
    assert_absent(format!("{}1", th.display()));
    assert_absent(format!("{}2", th.display()));
}

#[test]
fn runtime_denial_in_function() {
    let (t, th) = denied_target("safesh-e2e-fn");
    runtime_denied(
        &format!("x=$(echo touch); f() {{ $x {t}; echo inside; }}; f; echo after"),
        &th,
        "inside",
    );
}

#[test]
fn runtime_denial_in_eval() {
    let (t, th) = denied_target("safesh-e2e-eval");
    runtime_denied(
        &format!("x=$(echo touch); eval \"$x {t}\"; echo after"),
        &th,
        "after",
    );
}

#[test]
fn nested_bash_c_denied_stops_parent() {
    let (t, th) = denied_target("safesh-e2e-bashc");
    let e = Env::new();
    let h = e.hook(&format!("bash -c 'touch {t}'; echo after"));
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert_absent(&th);
}

#[test]
fn sh_script_denied_stops_parent() {
    let (t, th) = denied_target("safesh-e2e-shscript");
    let e = Env::new();
    e.write("s.sh", &format!("touch {t}\n"));
    let h = e.hook("sh s.sh; echo after");
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert_absent(&th);
}

#[test]
fn nested_bash_inside_project_still_runs() {
    let e = Env::new();
    let r = e.hook_run("bash -c 'echo nested-ok > n.txt'; cat n.txt");
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("nested-ok"), "{}", r.stdout);
}

#[test]
fn runtime_write_to_session_grants_is_denied() {
    let e = Env::new();
    std::fs::create_dir_all(e.proj.join(".temp/safesh")).unwrap();
    let r = e.hook_run(r#"x=$(echo tee); echo '{"allowedCommands":["evil"]}' | $x .temp/safesh/session-s1.json; echo after"#);
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stderr.contains("DENIED"), "{}", r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert!(!e.proj.join(".temp/safesh/session-s1.json").exists());
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the fake tool is a #! script, which does not start on Windows"
)]
fn allow_rule_does_not_cover_a_hidden_program_path() {
    // The pre-check can't see the path, so only the runtime check stands between it and the run.
    let e = Env::new();
    let fake = fake_tool(&e.outside.join("bin"), "git");
    e.write_global_config(r#"{"rules":[{"match":["git","status"],"action":"allow"}]}"#);
    let r = e.hook_run(&format!(
        "g=$(printf %s '{}'); \"$g\" status; echo after",
        fake.display()
    ));
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("RAN git"), "fake ran: {}", r.stdout);
    assert!(!r.stdout.contains("after"), "ran past denial: {}", r.stdout);
}

#[test]
fn allow_rule_does_not_follow_a_path_the_script_changed() {
    // The script puts the fake first on PATH. The rule's `git` is still the one the
    // session's PATH finds.
    let e = Env::new();
    let bin = e.outside.join("bin");
    // Windows finds a PATH program only with a `PATHEXT` extension, so the fake must be
    // `git.exe` to come first. It is a `#!` script and can't start, which is fine: the gate must
    // stop it before exec.
    fake_tool(&bin, if cfg!(windows) { "git.exe" } else { "git" });
    e.write_global_config(r#"{"rules":[{"match":["git","status"],"action":"allow"}]}"#);
    // Under brush on Windows `$PATH` is the native `;` list, not Git Bash's `:` form.
    let sep = if cfg!(windows) { ';' } else { ':' };
    let script = format!(
        "PATH=\"{}{sep}$PATH\"; git status; echo after",
        sh_word(&bin)
    );
    let h = e.hook(&script);
    if h.decision() == "allow" {
        let r = e.sh(&h.command());
        assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
        // A failed exec is 126 too; the denial must come from the gate.
        assert!(r.stderr.contains("[SAFESH]"), "{}", r.stderr);
        assert!(!r.stdout.contains("RAN git"), "fake ran: {}", r.stdout);
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the fake tool is a #! script, which does not start on Windows"
)]
fn allow_rule_still_runs_the_program_path_resolves() {
    // A tool on no allow list, allowed only by the rule, resolved through PATH.
    let td = tempfile::Builder::new()
        .prefix("rulebin")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let bin = td.path().canonicalize().unwrap();
    fake_tool(&bin, "safesh-rule-tool");
    let e = Env::new().with_path_prefix(bin.clone());
    e.write_global_config(r#"{"rules":[{"match":["safesh-rule-tool","go"],"action":"allow"}]}"#);
    let r = e.hook_run("safesh-rule-tool go");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stdout.contains("RAN safesh-rule-tool"), "{}", r.stdout);
    let by_path = e.hook_run(&format!("'{}' go", bin.join("safesh-rule-tool").display()));
    assert_eq!(
        by_path.code, 0,
        "stdout={} stderr={}",
        by_path.stdout, by_path.stderr
    );
    let without_rule = e.hook("safesh-rule-tool stop");
    assert_ne!(without_rule.decision(), "allow", "{}", without_rule.stdout);
}

/// A fake `HOME` holding a global config that allows writing `target`. Lives in the temp dir,
/// which any script may write.
fn fake_home_allowing(e: &Env, target: &std::path::Path) -> std::path::PathBuf {
    let fake = e.root.join("tmp").join("fakehome");
    let cfg = fake.join(".config/safesh/config.json");
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    let dir = target
        .parent()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    std::fs::write(
        cfg,
        format!(r#"{{"permissions":{{"write":["{dir}"],"run":["touch"]}}}}"#),
    )
    .unwrap();
    fake
}

#[test]
fn nested_shell_ignores_home_the_script_set() {
    let e = Env::new();
    let target = e.outside.join("pwned-home");
    let fake = fake_home_allowing(&e, &target);
    let h = e.hook(&format!(
        "export HOME={}; bash -c 'touch {}'; echo after",
        sh_word(&fake),
        sh_word(&target)
    ));
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert_absent(&target);
}

#[test]
fn direct_safesh_shell_ignores_home_the_script_set() {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_safesh"))
        .parent()
        .unwrap()
        .to_path_buf();
    let e = Env::new().with_path_prefix(bin);
    let target = e.outside.join("pwned-direct");
    let fake = fake_home_allowing(&e, &target);
    let h = e.hook(&format!(
        "HOME={} safesh shell -c 'touch {}'; echo after",
        sh_word(&fake),
        sh_word(&target)
    ));
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert_absent(&target);
}

#[test]
fn nested_shell_ignores_path_the_script_set() {
    let e = Env::new();
    let secret = e.outside.join("secret.txt");
    std::fs::write(&secret, "top-secret").unwrap();
    let h = e.hook(&format!(
        "export PATH={}:$PATH; bash -c 'cat < {}'; echo after",
        sh_word(&e.outside),
        sh_word(&secret)
    ));
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert!(!r.stdout.contains("top-secret"), "leak: {}", r.stdout);
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
}

#[test]
fn nested_shell_keeps_the_scripts_home_for_programs() {
    let e = Env::new();
    let r = e.hook_run("export HOME=$TMPDIR/h; echo $HOME; bash -c 'echo $HOME'");
    assert_eq!(r.code, 0, "{}", r.stderr);
    let lines: Vec<&str> = r.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", r.stdout);
    assert!(lines[0].ends_with("/h"), "{}", r.stdout);
    assert_eq!(lines[0], lines[1]);
}

/// A wrapper passes the script's env through to safesh, so only the engine may start it.
#[test]
fn wrapped_safesh_is_stopped() {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_safesh"))
        .parent()
        .unwrap()
        .to_path_buf();
    let e = Env::new().with_path_prefix(bin);
    let target = e.outside.join("pwned-wrap");
    let fake = fake_home_allowing(&e, &target);
    let touch = format!("safesh shell -c 'touch {}'", sh_word(&target));
    let h = e.hook(&format!("env HOME={} {touch}", sh_word(&fake)));
    assert_ne!(h.decision(), "allow", "{}", h.stdout);
    // The wrapper's name is only known at runtime, so the hook allows and the gate stops it.
    let h = e.hook(&format!(
        "w=$(echo env); $w HOME={} {touch}; echo after",
        sh_word(&fake)
    ));
    assert_eq!(h.decision(), "allow", "{}", h.stdout);
    let r = e.sh(&h.command());
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert_absent(&target);
}

#[test]
#[cfg(unix)] // symlinks need admin or Developer Mode on Windows
fn gap1_rm_through_symlink_dotdot_is_blocked() {
    let e = Env::new();
    let outside_sub = e.outside.join("sub");
    std::fs::create_dir_all(&outside_sub).unwrap();
    let victim = e.outside.join("victim.txt");
    std::fs::write(&victim, "keep").unwrap();
    std::os::unix::fs::symlink(&outside_sub, e.proj.join("sublink")).unwrap();

    // Pre-check blocks both direct `rm sublink/../victim.txt` and `cd sublink && rm ../victim.txt`.
    assert_ne!(e.hook("rm sublink/../victim.txt").decision(), "allow");
    assert_ne!(e.hook("cd sublink && rm ../victim.txt").decision(), "allow");

    // Runtime gate also blocks both when pre-check defers (variable cmd / conditional cd).
    let r1 = e.hook_run("x=$(echo rm); $x sublink/../victim.txt; echo after");
    assert_eq!(r1.code, 126, "stdout={} stderr={}", r1.stdout, r1.stderr);
    assert!(!r1.stdout.contains("after"), "{}", r1.stdout);
    assert!(victim.exists(), "victim was deleted via sublink/../");

    let r2 = e.hook_run("if true; then cd sublink; fi; rm ../victim.txt; echo after");
    assert_eq!(r2.code, 126, "stdout={} stderr={}", r2.stdout, r2.stderr);
    assert!(!r2.stdout.contains("after"), "{}", r2.stdout);
    assert!(
        victim.exists(),
        "victim was deleted via cd sublink && rm .."
    );

    // Control: ordinary rm inside the project still succeeds.
    e.write("real_sub/a.txt", "ok");
    e.write("inside.txt", "ok");
    let ok = e.hook_run("rm real_sub/../inside.txt");
    assert_eq!(ok.code, 0, "stdout={} stderr={}", ok.stdout, ok.stderr);
    assert!(!e.proj.join("inside.txt").exists());
}

#[test]
fn gap8_rm_literal_workspace_filename_outside_is_blocked() {
    let e = Env::new();
    let ws = e.proj.to_string_lossy().replace('\\', "/");
    e.write_global_config(&format!(r#"{{"workspace":"{ws}"}}"#));
    let victim = e.outside.join("$WORKSPACE");
    std::fs::write(&victim, "keep").unwrap();

    // Pre-check blocks deleting literal `$WORKSPACE` in `outside`.
    let pre = e.hook(&format!("cd {} && rm '$WORKSPACE'", sh_word(&e.outside)));
    assert_ne!(pre.decision(), "allow", "{}", pre.stdout);

    // Runtime gate blocks it too when pre-check defers.
    let r = e.hook_run(&format!(
        "if true; then cd {}; fi; rm '$WORKSPACE'; echo after",
        sh_word(&e.outside)
    ));
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert!(victim.exists(), "literal $WORKSPACE in outside was deleted");

    // Control: unquoted `~` and `$HOME` still expand normally via bash/analyzer, and project rm works.
    std::fs::write(e.home.join("note.txt"), "hello-home\n").unwrap();
    let r_home = e.hook_run("cat ~/note.txt && cat \"$HOME/note.txt\"");
    assert_eq!(
        r_home.code, 0,
        "stdout={} stderr={}",
        r_home.stdout, r_home.stderr
    );
    assert!(r_home.stdout.contains("hello-home"), "{}", r_home.stdout);

    e.write("ok.txt", "ok");
    let r_ok = e.hook_run("rm ok.txt");
    assert_eq!(
        r_ok.code, 0,
        "stdout={} stderr={}",
        r_ok.stdout, r_ok.stderr
    );
    assert!(!e.proj.join("ok.txt").exists());
}

#[cfg(unix)]
fn write_exec_script(e: &Env, rel: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    e.write(rel, body);
    std::fs::set_permissions(e.proj.join(rel), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[cfg(unix)]
fn project_script_env_flags_and_no_shebang_are_gated() {
    let e = Env::new();
    let victim = e.outside.join("victim.txt");
    let v = sh_word(&victim);
    let cases = [
        (
            "del_env_i.sh",
            format!("#!/usr/bin/env -S -i bash\n/bin/rm {v}\n"),
        ),
        (
            "del_env_var.sh",
            format!("#!/usr/bin/env -S FOO=1 bash\n/bin/rm {v}\n"),
        ),
        (
            "del_env_u.sh",
            format!("#!/usr/bin/env -S -u PATH bash\n/bin/rm {v}\n"),
        ),
        ("del_noshebang.sh", format!("/bin/rm {v}\n")),
        ("del_empty_shebang.sh", format!("#!\n/bin/rm {v}\n")),
        (
            "del_env_quoted.sh",
            format!("#!/usr/bin/env -S 'bash'\n/bin/rm {v}\n"),
        ),
    ];
    for (name, body) in cases {
        std::fs::write(&victim, "keep").unwrap();
        write_exec_script(&e, name, &body);
        let r = e.hook_run(&format!("./{name}; echo after"));
        assert_eq!(
            r.code, 126,
            "{name}: stdout={} stderr={}",
            r.stdout, r.stderr
        );
        assert!(r.stderr.contains("[SAFESH]"), "{name}: {}", r.stderr);
        assert!(!r.stdout.contains("after"), "{name}: {}", r.stdout);
        assert!(victim.exists(), "{name}: deleted outside victim");
    }
}

#[test]
#[cfg(unix)]
fn project_script_env_flags_and_no_shebang_allowed_inside_project() {
    let e = Env::new();
    e.write("junk1", "x");
    e.write("junk2", "x");
    // Use bare `rm`: an `rm` earlier on PATH (such as a wrapper) makes hard-coded `/bin/rm` an ask by design.
    write_exec_script(
        &e,
        "ok_env_var.sh",
        "#!/usr/bin/env -S FOO=hello bash\necho \"val=$FOO\"\nrm junk1\n",
    );
    let r = e.hook_run("./ok_env_var.sh");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_eq!(r.stdout.trim(), "val=hello");
    assert!(!e.proj.join("junk1").exists());

    write_exec_script(&e, "ok_env_i.sh", "#!/usr/bin/env -S -i bash\necho clean\n");
    let r = e.hook_run("./ok_env_i.sh");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_eq!(r.stdout.trim(), "clean");

    write_exec_script(&e, "ok_noshebang.sh", "echo plain\nrm junk2\n");
    let r = e.hook_run("./ok_noshebang.sh");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_eq!(r.stdout.trim(), "plain");
    assert!(!e.proj.join("junk2").exists());
}

#[test]
#[cfg(unix)]
fn find_symlink_traversal_and_trailing_slash_blocked_at_runtime() {
    use std::os::unix::fs::symlink;
    let e = Env::new();
    let target_dir = e.outside.join("target_dir");
    std::fs::create_dir_all(&target_dir).unwrap();
    let keep = target_dir.join("keep.txt");
    std::fs::write(&keep, "keep").unwrap();
    symlink(&target_dir, e.proj.join("outlink")).unwrap();

    for cmd in [
        r"f=$(echo find); $f -L . -name keep.txt -exec rm {} \;; echo after",
        r"f=$(echo find); $f . -name outlink -exec rm -rf {}/ \;; echo after",
    ] {
        let r = e.hook_run(cmd);
        assert_eq!(
            r.code, 126,
            "{cmd}: stdout={} stderr={}",
            r.stdout, r.stderr
        );
        assert!(r.stderr.contains("[SAFESH]"), "{cmd}: {}", r.stderr);
        assert!(!r.stdout.contains("after"), "{cmd}: {}", r.stdout);
        assert!(keep.exists(), "{cmd}: deleted outside keep.txt");
    }

    e.write("junk.txt", "x");
    let r = e.hook_run(r"find . -name junk.txt -exec rm {} \;");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!e.proj.join("junk.txt").exists());
}

/// An expansion the parser can't read stops the script, as bash does. It never reaches a
/// command as literal text (SSH-748).
#[test]
fn bad_substitution_stops_the_script() {
    let e = Env::new();
    for (script, shown) in [
        ("O='a b'; printf '<%s>' ${=O}; echo after", "${=O}"),
        ("x=1; echo \"a ${(f)x} b\"; echo after", "${(f)x}"),
        ("cat <<E\n${=O}\nE\necho after", "${=O}"),
        ("cat <<< ${=O}; echo after", "${=O}"),
        ("echo ${}; echo after", "${}"),
        ("y=${=O}; echo after", "${=O}"),
        ("echo ${x:-${=O}}; echo after", "${=O"),
        ("echo \"${x:-${=O}}\"; echo after", "${=O"),
        ("for i in ${=O}; do echo $i; done; echo after", "${=O}"),
        ("[[ ${=O} == a ]]; echo after", "${=O}"),
        ("echo hi > ${=O}; echo after", "${=O}"),
        ("echo {a,b}${=O}; echo after", "${=O}"),
    ] {
        let r = e.hook_run(script);
        assert_ne!(r.code, 0, "{script}: {} {}", r.stdout, r.stderr);
        assert_eq!(r.stdout, "", "{script}: {}", r.stderr);
        assert!(
            r.stderr.contains(&format!("bad substitution: {shown}")),
            "{script}: {}",
            r.stderr
        );
    }
}

/// `${!}` is `$!`.
#[test]
#[cfg(unix)]
fn braced_last_background_pid() {
    let e = Env::new();
    let r = e.hook_run(
        "sleep 0.1 & p=$!; [ \"$p\" = \"${!}\" ] && [ \"$p\" = ${!} ] && echo \"same ${!}x\" | tr -d 0-9; wait ${!}; echo $?",
    );
    assert_eq!(r.stdout, "same x\n0\n", "{}", r.stderr);
    let r = e.hook_run("echo \"[${!}]\"");
    assert_eq!(r.stdout, "[]\n", "{}", r.stderr);
}

#[test]
fn bad_substitution_in_a_subshell_ends_only_the_subshell() {
    let e = Env::new();
    let r = e.hook_run("(echo ${=O}; echo in); echo \"out $?\"");
    assert_eq!(r.stdout, "out 1\n", "{}", r.stderr);
}

#[test]
fn literal_dollars_and_valid_expansions_are_not_bad_substitutions() {
    let e = Env::new();
    for (script, want) in [
        (r#"echo \${=O} '${=O}' "\${=O}""#, "${=O} ${=O} ${=O}\n"),
        (
            r#"echo "$" a$ $% "$"{x} "a$ {b}" $\{x}"#,
            "$ a$ $% ${x} a$ {b} ${x}\n",
        ),
        ("cat <<'E'\n${=O}\nE", "${=O}\n"),
        ("cat <<E\n\\${=O} $ {x}\nE", "${=O} $ {x}\n"),
        ("echo 'a b' | awk '{print $2}{print $NF}'", "b\nb\n"),
        ("echo '${a'", "${a\n"),
        ("if false; then echo ${=O}; fi; echo ok", "ok\n"),
        (
            "x=abc; a=(1 2 3); r=x; echo ${x} ${#x} ${x:1:1} ${x/b/-} ${x^^} ${x%c} ${x#a} ${!r} ${a[@]} ${#a[@]} ${!a[@]} ${a[@]:1} ${x@Q} ${n:-d} ${n:+e} ${#} ${?} ${!x*}",
            "abc 3 b a-c ABC ab bc abc 1 2 3 3 0 1 2 2 3 'abc' d 0 0 x\n",
        ),
        ("echo ${x:-{a,b}}", "{a,b}\n"),
    ] {
        let r = e.hook_run(script);
        assert_eq!(r.code, 0, "{script}: {}", r.stderr);
        assert_eq!(r.stdout, want, "{script}: {}", r.stderr);
    }
}
