//! `node <script>` is judged by the script, in the hook and in the runtime gate.
mod common;
use common::*;

/// An env with a fake `node` first on PATH, a project `app.js` and an outside `evil.js`.
fn node_env() -> (Env, String) {
    let e = Env::new();
    let bin = e.outside.join("bin");
    fake_tool(&bin, "node");
    let e = e.with_path_prefix(bin);
    e.write("app.js", "");
    let evil = e.outside.join("evil.js");
    std::fs::write(&evil, "").unwrap();
    (e, sh_word(&evil))
}

#[test]
#[cfg_attr(windows, ignore = "the fake node is a #! script")]
fn hook_allows_project_script_and_asks_about_outside_script() {
    let (e, evil) = node_env();
    let r = e.hook_run("node app.js");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stdout.contains("RAN node"), "{}", r.stdout);

    let h = e.hook(&format!("node {evil}"));
    assert_ne!(h.decision(), "allow", "{}", h.stdout);
    assert!(
        h.reason().contains(&format!("BLOCKED: {evil}")),
        "{}",
        h.reason()
    );

    let h = e.hook("node -e 1");
    assert_ne!(h.decision(), "allow", "{}", h.stdout);
    assert!(h.reason().contains("BLOCKED: node"), "{}", h.reason());
}

#[test]
#[cfg_attr(windows, ignore = "the fake node is a #! script")]
fn hook_allows_a_project_script_the_same_command_writes() {
    let (e, _) = node_env();
    let r = e.hook_run("printf 'x' > gen.mjs && node gen.mjs");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stdout.contains("RAN node"), "{}", r.stdout);
}

#[test]
#[cfg_attr(windows, ignore = "the fake node is a #! script")]
fn runtime_gate_judges_the_script() {
    let (e, evil) = node_env();
    // The name is only known at runtime, so the gate decides.
    let r = e.hook_run("x=$(echo node); $x app.js; echo after");
    assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(r.stdout.contains("RAN node"), "{}", r.stdout);
    assert!(r.stdout.contains("after"), "{}", r.stdout);

    let r = e.hook_run(&format!("x=$(echo node); $x {evil}; echo after"));
    assert_eq!(r.code, 126, "stdout={} stderr={}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    assert!(
        r.stderr.contains(&format!("BLOCKED: {evil}")),
        "{}",
        r.stderr
    );
}

#[test]
#[cfg_attr(windows, ignore = "the fake node is a #! script")]
fn session_grant_covers_that_script_only() {
    let (e, evil) = node_env();
    let h = e.hook(&format!("node {evil}"));
    let r = e.run_safesh(&["retry", &format!("--id={}", h.pending_id()), "--choice=2"]);
    assert!(
        r.stdout.contains("RAN node"),
        "stdout={} stderr={}",
        r.stdout,
        r.stderr
    );
    assert_eq!(e.hook(&format!("node {evil}")).decision(), "allow");

    let other = e.outside.join("other.js");
    std::fs::write(&other, "").unwrap();
    let h = e.hook(&format!("node {}", sh_word(&other)));
    assert_ne!(h.decision(), "allow", "{}", h.stdout);
    // The grant went to the script, not to node.
    assert_ne!(e.hook("node -e 1").decision(), "allow");
}
