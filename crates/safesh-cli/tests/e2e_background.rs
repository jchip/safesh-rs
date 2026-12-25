//! Background jobs, `$!`, `kill $!`, `kill -0 $!`, and `wait $!`.

mod common;
use common::*;
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `command` through `safesh hook` and executes the rewrite with a hard time limit
/// so any hang becomes a fast, named failure instead of stalling the test suite.
fn hook_run_timed(e: &Env, command: &str, limit: Duration) -> Run {
    let h = e.hook(command);
    assert_eq!(
        h.decision(),
        "allow",
        "not rewritten: {} {}",
        h.stdout,
        h.stderr
    );
    let rewritten = h.command();
    let mut c = Command::new(sh_path());
    c.env_clear()
        .env("PATH", {
            let base = std::env::var_os("PATH").unwrap_or_default();
            match &e.path_prefix {
                Some(dir) => std::env::join_paths(
                    std::iter::once(dir.clone()).chain(std::env::split_paths(&base)),
                )
                .expect("join PATH"),
                None => base,
            }
        })
        .env("HOME", &e.home)
        .env("TMPDIR", e.root.join("tmp"))
        .env("SAFESH_STATE_DIR", &e.state)
        .env("SAFESH_APPROVAL", "off")
        .current_dir(&e.proj)
        .arg("-c")
        .arg(&rewritten)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = c.spawn().expect("spawn sh");
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("test script timed out after {limit:?} (possible safesh hang): {command}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    // Wait briefly for stdout/stderr readers (a detached grandchild might still hold them).
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    Run {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr,
    }
}

fn hook_run(e: &Env, command: &str) -> Run {
    hook_run_timed(e, command, DEFAULT_TEST_TIMEOUT)
}

/// Parses a single `key=val` line from `stdout`.
fn field<'a>(stdout: &'a str, key: &str) -> &'a str {
    let prefix = format!("{key}=");
    stdout
        .lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("missing {key}= in stdout:\n{stdout}"))
}

fn parse_pid(s: &str, label: &str) -> u32 {
    let pid: u32 = s
        .parse()
        .unwrap_or_else(|_| panic!("{label} is not a pid: {s:?}"));
    assert!(pid > 0, "{label} must be > 0");
    pid
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep and /dev/null")]
fn last_pid_plain_assign_eval_and_after_wait() {
    let e = Env::new();
    let script = r#"
echo "self=$$"
sleep 0.2 & echo "direct=$!"
sleep 0.2 & p=$!; echo "assigned=$p"
sleep 0.2 & eval "q=$!"; echo "eval=$q"
v=p; echo "indirect=${!v}"
wait
echo "after=$!"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stderr={}", r.stderr);

    let self_pid = parse_pid(field(&r.stdout, "self"), "self");
    let direct = parse_pid(field(&r.stdout, "direct"), "direct");
    let assigned = parse_pid(field(&r.stdout, "assigned"), "assigned");
    let eval_pid = parse_pid(field(&r.stdout, "eval"), "eval");
    let indirect = parse_pid(field(&r.stdout, "indirect"), "indirect");
    let after = parse_pid(field(&r.stdout, "after"), "after");

    assert_ne!(direct, self_pid);
    assert_ne!(assigned, self_pid);
    assert_ne!(eval_pid, self_pid);
    assert_ne!(direct, assigned);
    assert_ne!(assigned, eval_pid);
    assert_eq!(indirect, assigned);
    assert_eq!(after, eval_pid, "$! must persist after wait");
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals and /bin/sh")]
fn last_pid_pipeline_is_last_command() {
    let e = Env::new();
    let script = r#"
echo "self=$$"
/bin/sh -c 'echo "stage1=$$" > s1; sleep 5' | /bin/sh -c 'echo "stage2=$$" > s2; sleep 5' &
p=$!
echo "bang=$p"
for i in 1 2 3 4 5 6 7 8 9 10; do
    [ -s s1 ] && [ -s s2 ] && break
    sleep 0.05
done
cat s1
cat s2
p1=$(sed 's/stage1=//' s1)
kill $p 2>/dev/null || true
kill $p1 2>/dev/null || true
wait 2>/dev/null || true
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);

    let self_pid = parse_pid(field(&r.stdout, "self"), "self");
    let stage1 = parse_pid(field(&r.stdout, "stage1"), "stage1");
    let stage2 = parse_pid(field(&r.stdout, "stage2"), "stage2");
    let bang = parse_pid(field(&r.stdout, "bang"), "bang");

    assert_ne!(bang, self_pid);
    assert_ne!(stage1, stage2);
    assert_eq!(
        bang, stage2,
        "$! for a pipeline must be the LAST stage's pid"
    );
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals and /bin/sh")]
fn last_pid_pipeline_builtin_to_external_and_exit_code() {
    let e = Env::new();
    let script = r#"
echo hi | /bin/sh -c 'cat >/dev/null; exit 42' &
p=$!
echo "bang=$p"
wait $p
echo "rc=$?"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    let _ = parse_pid(field(&r.stdout, "bang"), "bang");
    assert_eq!(field(&r.stdout, "rc"), "42");
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals and /dev/null")]
fn last_pid_loop_with_redirects() {
    let e = Env::new();
    let script = r#"
echo "self=$$"
for w in a b; do
    sleep 5 > /dev/null 2>&1 &
    eval "p_$w=$!"
done
echo "pa=$p_a"
echo "pb=$p_b"
kill -0 $p_a 2>/dev/null; echo "a_alive=$?"
kill -0 $p_b 2>/dev/null; echo "b_alive=$?"
kill $p_a
kill $p_b
wait $p_a; echo "a_wait=$?"
wait $p_b; echo "b_wait=$?"
kill -0 $p_a 2>/dev/null; echo "a_after=$?"
kill -0 $p_b 2>/dev/null; echo "b_after=$?"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);

    let self_pid = parse_pid(field(&r.stdout, "self"), "self");
    let pa = parse_pid(field(&r.stdout, "pa"), "pa");
    let pb = parse_pid(field(&r.stdout, "pb"), "pb");
    assert_ne!(pa, self_pid);
    assert_ne!(pb, self_pid);
    assert_ne!(pa, pb);
    assert_eq!(field(&r.stdout, "a_alive"), "0");
    assert_eq!(field(&r.stdout, "b_alive"), "0");
    assert!(field(&r.stdout, "a_wait").parse::<u8>().unwrap() > 128);
    assert!(field(&r.stdout, "b_wait").parse::<u8>().unwrap() > 128);
    assert_ne!(field(&r.stdout, "a_after"), "0");
    assert_ne!(field(&r.stdout, "b_after"), "0");
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals and /bin/sh")]
fn last_pid_kill_check_and_wait_exit_code() {
    let e = Env::new();
    let script = r#"
echo "self=$$"
sleep 10 &
p=$!
echo "p=$p"
kill -0 $p 2>/dev/null; echo "before=$?"
kill $p
wait $p; echo "killed_rc=$?"
kill -0 $p 2>/dev/null; echo "after=$?"
wait $p 2>/dev/null; echo "second_wait=$?"

/bin/sh -c 'exit 42' &
p2=$!
sleep 0.25
kill -0 $p2 2>/dev/null; echo "reaped_alive=$?"
wait $p2; echo "p2_rc=$?"

/bin/sh -c 'sleep 0.15; exit 37' &
p3=$!
wait $p3; echo "p3_rc=$?"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);

    let self_pid = parse_pid(field(&r.stdout, "self"), "self");
    let p = parse_pid(field(&r.stdout, "p"), "p");
    assert_ne!(p, self_pid, "$! must never be safesh's own pid");
    assert_eq!(field(&r.stdout, "before"), "0");
    let killed_rc: u8 = field(&r.stdout, "killed_rc").parse().unwrap();
    assert!(
        killed_rc > 128,
        "expected signal exit code >128, got {killed_rc}"
    );
    assert_ne!(field(&r.stdout, "after"), "0");
    assert_eq!(
        field(&r.stdout, "second_wait").parse::<u8>().unwrap(),
        killed_rc,
        "second wait $p should return remembered exit status like bash"
    );
    assert_ne!(
        field(&r.stdout, "reaped_alive"),
        "0",
        "exited child should be reaped promptly so kill -0 reports dead even before wait"
    );
    assert_eq!(field(&r.stdout, "p2_rc"), "42");
    assert_eq!(field(&r.stdout, "p3_rc"), "37");
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals")]
fn last_pid_in_nested_bash_script() {
    let e = Env::new();
    e.write(
        "bg.sh",
        r#"
echo "self=$$"
sleep 10 &
p=$!
echo "p=$p"
kill -0 $p 2>/dev/null; echo "alive=$?"
kill $p
wait $p; echo "rc=$?"
kill -0 $p 2>/dev/null; echo "after=$?"
"#,
    );
    for cmd in ["bash bg.sh", "/bin/bash bg.sh"] {
        let r = hook_run(&e, cmd);
        assert_eq!(
            r.code, 0,
            "cmd={cmd} stdout={} stderr={}",
            r.stdout, r.stderr
        );
        let self_pid = parse_pid(field(&r.stdout, "self"), "self");
        let p = parse_pid(field(&r.stdout, "p"), "p");
        assert_ne!(p, self_pid);
        assert_eq!(field(&r.stdout, "alive"), "0");
        assert!(field(&r.stdout, "rc").parse::<u8>().unwrap() > 128);
        assert_ne!(field(&r.stdout, "after"), "0");
    }
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals")]
fn last_pid_never_self_or_stale_for_in_process_function_group_subshell() {
    let e = Env::new();
    let script = r#"
echo "self=$$"
f() { sleep 0.1; }

sleep 5 & p1=$!
f & p_fn=$!
echo "p1=$p1"
echo "p_fn=$p_fn"
kill -0 $p1 2>/dev/null; echo "p1_alive=$?"

sleep 5 & p2=$!
{ sleep 0.1; } & p_grp=$!
echo "p2=$p2"
echo "p_grp=$p_grp"

sleep 5 & p3=$!
( sleep 0.1 ) & p_sub=$!
echo "p3=$p3"
echo "p_sub=$p_sub"

kill $p1
kill $p2
kill $p3
wait
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);

    let self_pid = field(&r.stdout, "self");
    let p1 = field(&r.stdout, "p1");
    let p2 = field(&r.stdout, "p2");
    let p3 = field(&r.stdout, "p3");
    let _ = parse_pid(p1, "p1");
    let _ = parse_pid(p2, "p2");
    let _ = parse_pid(p3, "p3");
    assert_eq!(field(&r.stdout, "p1_alive"), "0");

    for (name, val, prev) in [
        ("p_fn", field(&r.stdout, "p_fn"), p1),
        ("p_grp", field(&r.stdout, "p_grp"), p2),
        ("p_sub", field(&r.stdout, "p_sub"), p3),
    ] {
        assert_ne!(val, self_pid, "{name} must never be safesh's own pid");
        assert_ne!(val, prev, "{name} must never leak a previous job's pid");
        assert!(
            val.is_empty(),
            "{name} has no OS process in brush-core, expected empty, got {val:?}"
        );
    }
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep")]
fn last_pid_inherited_by_subshell() {
    let e = Env::new();
    let script = r#"
sleep 0.2 &
p=$!
sub=$(echo "$!")
wait $p
echo "p=$p"
echo "sub=$sub"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    let p = parse_pid(field(&r.stdout, "p"), "p");
    let sub = parse_pid(field(&r.stdout, "sub"), "sub");
    assert_eq!(p, sub);
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep")]
fn gate_still_blocks_denied_background_command_and_redirect() {
    let e = Env::new();
    let bin = e.outside.join("bin");
    fake_tool(&bin, "deploy");
    let e = e.with_path_prefix(bin);

    let r = hook_run(&e, "x=$(echo deploy); $x & echo after");
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("RAN deploy"), "{}", r.stdout);

    let (t, th) = denied_target("safesh-e2e-bg-redir");
    let r = hook_run(&e, &format!("out=$(echo {t}); sleep 0.1 > \"$out\" & wait"));
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_absent(&th);
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep and /bin/echo")]
fn async_slow_expansion_does_not_block_foreground() {
    let e = Env::new();
    let script = r#"
s=$SECONDS
/bin/echo $(sleep 2; echo late) >/dev/null &
echo "ext_fg=$((SECONDS - s))"
echo $(sleep 2; echo late) >/dev/null &
echo "builtin_fg=$((SECONDS - s))"
wait
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    let ext_fg: u64 = field(&r.stdout, "ext_fg").parse().unwrap();
    let builtin_fg: u64 = field(&r.stdout, "builtin_fg").parse().unwrap();
    assert!(
        ext_fg < 2,
        "external async command blocked foreground for {ext_fg}s"
    );
    assert!(
        builtin_fg < 2,
        "builtin async command blocked foreground for {builtin_fg}s"
    );
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep and /bin/echo")]
fn last_pid_waits_for_slow_expansion_and_returns_real_id() {
    let e = Env::new();
    let script = r#"
echo "self=$$"
/bin/echo $(sleep 0.5; echo x) >/dev/null &
p_echo=$!
echo "echo_pid=$p_echo"
wait $p_echo
echo "echo_rc=$?"

sleep $(sleep 0.5; echo 5) >/dev/null 2>&1 &
p=$!
echo "bang=$p"
kill -0 $p 2>/dev/null; echo "alive=$?"
kill $p
wait $p; echo "rc=$?"
kill -0 $p 2>/dev/null; echo "after=$?"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    let self_pid = parse_pid(field(&r.stdout, "self"), "self");
    let echo_pid = parse_pid(field(&r.stdout, "echo_pid"), "echo_pid");
    let bang = parse_pid(field(&r.stdout, "bang"), "bang");
    assert_ne!(echo_pid, self_pid);
    assert_eq!(field(&r.stdout, "echo_rc"), "0");
    assert_ne!(bang, self_pid);
    assert_ne!(bang, echo_pid);
    assert_eq!(field(&r.stdout, "alive"), "0");
    assert!(field(&r.stdout, "rc").parse::<u8>().unwrap() > 128);
    assert_ne!(field(&r.stdout, "after"), "0");
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep and /bin/echo")]
fn last_pid_no_process_cases_end_fast_and_never_leak_old_pid() {
    let e = Env::new();
    let cases = [
        ("function", "f() { sleep 2 >/dev/null 2>&1; }; f &"),
        ("builtin", "echo hi >/dev/null &"),
        ("not_found", "cmd=$(echo no_such_program_zz_98765); $cmd &"),
        ("bad_redirect", "/bin/echo x > ./no-such-dir-zz/x &"),
    ];

    for (name, bg_cmd) in cases {
        let script = format!(
            r#"
echo "self=$$"
sleep 5 >/dev/null 2>&1 & old=$!
echo "old=$old"
{bg_cmd}
p=$!
echo "p=$p"
kill $old 2>/dev/null || true
"#
        );
        let start = Instant::now();
        let r = hook_run_timed(&e, &script, Duration::from_secs(3));
        let elapsed = start.elapsed();
        assert_eq!(
            r.code, 0,
            "case={name} stdout={} stderr={}",
            r.stdout, r.stderr
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "case={name} took {elapsed:?}, expected < 1s"
        );
        let self_pid = field(&r.stdout, "self");
        let old_pid = field(&r.stdout, "old");
        let _ = parse_pid(old_pid, "old");
        let p = field(&r.stdout, "p");
        assert_ne!(p, self_pid, "case={name} leaked self pid");
        assert_ne!(p, old_pid, "case={name} leaked previous job pid");
        assert!(p.is_empty(), "case={name} expected empty $!, got {p:?}");
    }

    // Denied by the gate: must exit 126 quickly without hanging or running the tool.
    let bin = e.outside.join("bin");
    fake_tool(&bin, "deploy");
    let e_denied = e.with_path_prefix(bin);
    let start = Instant::now();
    let r = hook_run_timed(
        &e_denied,
        "x=$(echo deploy); $x & p=$!; echo \"p=$p\"",
        Duration::from_secs(3),
    );
    let elapsed = start.elapsed();
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(
        elapsed < Duration::from_secs(1),
        "denied case took {elapsed:?}, expected < 1s"
    );
    assert!(!r.stdout.contains("RAN deploy"), "{}", r.stdout);
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX sleep")]
fn background_spawn_blocking_jobs_do_not_hang_on_exit() {
    let e = Env::new();
    let cases = [
        ("fn_bg", "f() { sleep 0.3 >/dev/null 2>&1; }; f & echo done"),
        ("grp_bg", "{ sleep 0.3 >/dev/null 2>&1; } & echo done"),
        ("sub_bg", "( sleep 0.3 >/dev/null 2>&1 ) & echo done"),
        (
            "pipe_fn_bg",
            "f() { sleep 0.3 >/dev/null 2>&1; }; f | cat >/dev/null & echo done",
        ),
    ];
    for (name, script) in cases {
        let r = hook_run_timed(&e, script, Duration::from_secs(3));
        assert_eq!(
            r.code, 0,
            "case={name} stdout={} stderr={}",
            r.stdout, r.stderr
        );
        assert_eq!(r.stdout.trim(), "done", "case={name}");
    }
}

#[test]
#[cfg_attr(windows, ignore = "uses /bin/sh")]
fn wait_pid_remembers_exit_status_until_bare_wait() {
    let e = Env::new();
    let script = r#"
/bin/sh -c 'exit 3' & a=$!
/bin/sh -c 'exit 4' & b=$!
wait $a $b
echo "rc=$?"
wait $a
echo "again=$?"
wait
echo "bare=$?"
wait $a 2>/dev/null
echo "after_bare=$?"
wait 999999 2>/dev/null
echo "unknown=$?"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_eq!(field(&r.stdout, "rc"), "4");
    assert_eq!(field(&r.stdout, "again"), "3");
    assert_eq!(field(&r.stdout, "bare"), "0");
    assert_eq!(field(&r.stdout, "after_bare"), "127");
    assert_eq!(field(&r.stdout, "unknown"), "127");
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX mkfifo and sleep")]
fn last_pid_times_out_on_fifo_and_slow_cmdsub() {
    let e = Env::new();
    let cases = [
        (
            "fifo",
            "rm -f test.fifo; mkfifo test.fifo; echo hi > test.fifo & p=$!; echo \"p=$p\"; cat test.fifo; wait",
            true,
        ),
        (
            "fifo_pipe",
            "rm -f test2.fifo; mkfifo test2.fifo; echo hi > test2.fifo | cat & p=$!; echo \"p=$p\"; cat test2.fifo; wait",
            true,
        ),
        (
            "slow_cmdsub",
            "/bin/echo $(sleep 3; echo late) >/dev/null & p=$!; echo \"p=$p\"; wait",
            false,
        ),
    ];

    for (name, script, expect_hi) in cases {
        let r = hook_run_timed(&e, script, Duration::from_secs(7));
        assert_eq!(
            r.code, 0,
            "case={name} stdout={} stderr={}",
            r.stdout, r.stderr
        );
        assert_eq!(field(&r.stdout, "p"), "", "case={name} expected empty $!");
        if expect_hi {
            assert!(
                r.stdout.lines().any(|l| l == "hi"),
                "case={name} missing fifo output: {}",
                r.stdout
            );
        }
        let err_lines: Vec<&str> = r.stderr.lines().collect();
        assert_eq!(
            err_lines.len(),
            1,
            "case={name} expected one stderr line, got {err_lines:?}"
        );
        assert!(
            err_lines[0].contains("timed out") && err_lines[0].contains("$!"),
            "case={name} unexpected stderr: {:?}",
            err_lines[0]
        );
    }
}

#[test]
#[cfg_attr(windows, ignore = "uses POSIX signals and sleep")]
fn kill_job_spec_works_while_running_and_does_not_signal_after_exit() {
    let e = Env::new();
    let script = r#"
sleep 10 &
p0=$!
kill -0 %1 2>/dev/null; echo "live_check=$?"
kill %1 2>/dev/null; echo "live_kill=$?"
wait %1; echo "live_wait=$?"

sleep 0.1 &
p=$!
sleep 0.35
kill -0 %1 2>k0.err; echo "ended_k0_rc=$?"
kill %1 2>kt.err; echo "ended_kt_rc=$?"
echo "ended_k0_msg=$(cat k0.err)"
echo "ended_kt_msg=$(cat kt.err)"
wait $p; echo "wait_p=$?"
"#;
    let r = hook_run(&e, script);
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_eq!(field(&r.stdout, "live_check"), "0");
    assert_eq!(field(&r.stdout, "live_kill"), "0");
    assert!(field(&r.stdout, "live_wait").parse::<u8>().unwrap() > 128);
    assert_ne!(field(&r.stdout, "ended_k0_rc"), "0");
    assert_ne!(field(&r.stdout, "ended_kt_rc"), "0");
    assert!(
        field(&r.stdout, "ended_k0_msg").contains("failed to send signal"),
        "kill -0 %1 should skip signaling ended job instead of ESRCH: {}",
        r.stdout
    );
    assert!(
        field(&r.stdout, "ended_kt_msg").contains("failed to send signal"),
        "kill %1 should skip signaling ended job instead of ESRCH: {}",
        r.stdout
    );
    assert_eq!(field(&r.stdout, "wait_p"), "0");
}
