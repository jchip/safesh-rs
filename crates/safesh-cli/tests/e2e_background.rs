//! Background jobs, `$!`, `kill $!`, `kill -0 $!`, and `wait $!`.

mod common;
use common::*;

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
    let r = e.hook_run(script);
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
    let r = e.hook_run(script);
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
    let r = e.hook_run(script);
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
    let r = e.hook_run(script);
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
    let r = e.hook_run(script);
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
    assert_eq!(field(&r.stdout, "second_wait"), "127");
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
        let r = e.hook_run(cmd);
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
    let r = e.hook_run(script);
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
    let r = e.hook_run(script);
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

    let r = e.hook_run("x=$(echo deploy); $x & echo after");
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("RAN deploy"), "{}", r.stdout);

    let (t, th) = denied_target("safesh-e2e-bg-redir");
    let r = e.hook_run(&format!("out=$(echo {t}); sleep 0.1 > \"$out\" & wait"));
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert_absent(&th);
}
