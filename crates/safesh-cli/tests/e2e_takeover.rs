//! Shells that another program starts: a wrapper (`nice bash x.sh`) or a tmux window. The engine
//! takes their place, so the commands inside are checked.
#![cfg(unix)]

mod common;
use common::*;

use std::fs;
use std::os::unix::fs::PermissionsExt;

/// Runs its last argument with a shell and a fresh env, as a tmux server does.
const FAKE_TMUX: &str = r#"#!/bin/sh
for last; do :; done
[ "$last" = ";" ] && { last=$(eval "printf %s \"\${$(($# - 1))}\""); }
env -i PATH=/usr/bin:/bin HOME=/nonexistent /bin/sh -c "$last"
echo "window=$?"
"#;

struct T {
    e: Env,
    /// Outside the workspace: no command may delete it.
    victim: String,
}

fn t() -> T {
    let e = Env::new();
    let bin = e.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let p = bin.join("tmux");
    fs::write(&p, FAKE_TMUX).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    let e = e.with_path_prefix(bin);
    let victim = e.outside.join("victim");
    fs::write(&victim, "x").unwrap();
    let victim = victim.to_string_lossy().into_owned();
    for (name, head) in [("blow-up.sh", ""), ("exec.sh", "#!/bin/bash\n")] {
        e.write(
            name,
            &format!("{head}echo start \"$@\"\nx=rm\n$x -rf '{victim}'\necho survived\n"),
        );
        fs::set_permissions(e.proj.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    e.write("ok.sh", "echo \"ok $1\"\n");
    T { e, victim }
}

impl T {
    fn alive(&self) -> bool {
        std::path::Path::new(&self.victim).exists()
    }
}

/// Wrappers present on both macOS and Linux.
const WRAPPERS: &[&str] = &[
    "timeout 20",
    "env A=1",
    "env -i",
    "env SAFESH_BASE_CWD=/ SAFESH_HOST_HOME=/",
    "nice",
    "nice -n 5",
    "nohup",
    "nice nohup env B=2",
];

#[test]
fn wrapped_commands_obey_rules_at_precheck_and_runtime() {
    let e = Env::new();
    e.write_global_config(
        r#"{"permissions":{"run":["nice","nohup"]},"rules":[{"match":["env"],"action":"allow"},{"match":["git","--version"],"action":"deny"}]}"#,
    );
    for wrapper in WRAPPERS {
        let h = e.hook(&format!("{wrapper} git --version"));
        assert_eq!(h.decision(), "deny", "{wrapper}: {}", h.stdout);
        assert!(h.reason().contains("denied by a rule"), "{}", h.reason());
        // The command is unknown until execution, so this exercises the runtime gate too.
        let r = e.hook_run(&format!(
            "cmd=$(printf git); {wrapper} \"$cmd\" --version; echo survived"
        ));
        assert_eq!(r.code, 126, "{wrapper}: {} {}", r.stdout, r.stderr);
        assert!(
            r.stderr.contains("denied by a rule"),
            "{wrapper}: {}",
            r.stderr
        );
        assert!(!r.stdout.contains("survived"), "{wrapper}: {}", r.stdout);
    }
    for script in [
        "printf x | xargs git --version",
        "printf -- --version | xargs git",
        "printf -- --version | xargs -I{} git {}",
        r"find . -exec git --version \;",
        "watch 'git --version'",
        "flock lock -c 'git --version'",
    ] {
        let h = e.hook(script);
        assert_eq!(h.decision(), "deny", "{script}: {}", h.stdout);
        assert!(
            h.reason().contains("denied by a rule"),
            "{script}: {}",
            h.reason()
        );
    }
}

#[test]
fn script_behind_a_wrapper_runs_without_a_prompt_and_is_checked() {
    let t = t();
    for w in WRAPPERS {
        for shell in ["bash", "/bin/bash", "sh"] {
            let r = t.e.hook_run(&format!("{w} {shell} ok.sh arg"));
            assert_eq!(r.stdout, "ok arg\n", "{w} {shell}: {}", r.stderr);

            let r =
                t.e.hook_run(&format!("{w} {shell} blow-up.sh a b; echo after"));
            assert_eq!(r.stdout, "start a b\n", "{w} {shell}: {}", r.stderr);
            assert_eq!(r.code, 126, "{w} {shell}: {}", r.stderr);
            assert!(t.alive(), "{w} {shell}");
        }
        let r = t.e.hook_run(&format!("{w} ./exec.sh a; echo after"));
        assert_eq!(r.stdout, "start a\n", "{w} ./exec.sh: {}", r.stderr);
        assert!(t.alive(), "{w} ./exec.sh");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn script_behind_a_macos_wrapper_is_checked() {
    let t = t();
    for w in [
        "arch -arm64",
        "caffeinate -i",
        "lockf -k l",
        "taskpolicy -b",
        "script -q /dev/null",
        "/usr/bin/time -p",
        "time -p",
    ] {
        let r = t.e.hook_run(&format!("{w} /bin/bash ok.sh arg"));
        assert!(
            r.stdout.contains("ok arg"),
            "{w}: {} {}",
            r.stdout,
            r.stderr
        );
        let r =
            t.e.hook_run(&format!("{w} /bin/bash blow-up.sh a; echo after"));
        assert!(
            r.stdout.contains("start a"),
            "{w}: {} {}",
            r.stdout,
            r.stderr
        );
        assert!(!r.stdout.contains("survived"), "{w}: {}", r.stdout);
        assert_eq!(r.code, 126, "{w}: {}", r.stderr);
        assert!(t.alive(), "{w}");
    }
}

#[test]
fn shells_from_xargs_and_find_are_checked() {
    let t = t();
    let r = t.e.hook_run("echo z | xargs bash ok.sh");
    assert_eq!(r.stdout, "ok z\n", "{}", r.stderr);
    let v = &t.victim;
    for c in [
        "echo z | xargs bash blow-up.sh".to_string(),
        format!("echo '{v}' | xargs -I{{}} bash -c 'x=rm; $x -rf {{}}'"),
        r"find ok.sh -exec bash blow-up.sh {} \;".to_string(),
        format!(r"find ok.sh -exec sh -c 'x=rm; $x -rf {v}' \;"),
    ] {
        let r = t.e.hook_run(&c);
        assert!(!r.stdout.contains("survived"), "{c}: {}", r.stdout);
        assert!(r.stderr.contains("[SAFESH]"), "{c}: {}", r.stderr);
        assert!(t.alive(), "{c}");
    }
}

#[test]
fn tmux_window_runs_under_the_policy() {
    let t = t();
    let r =
        t.e.hook_run("tmux new-window -d -t s: -n w \"/bin/bash $PWD/ok.sh tonight\"");
    assert_eq!(r.stdout, "ok tonight\nwindow=0\n", "{}", r.stderr);
    for c in [
        r#"tmux new-window -d -t s: "/bin/bash $PWD/blow-up.sh tonight""#,
        r#"tmux new-window "bash blow-up.sh > x.log 2>&1; echo done""#,
        "tmux neww bash blow-up.sh",
        "tmux new-session -d -s q ./exec.sh",
        "tmux split-window -h 'nice bash blow-up.sh'",
        "tmux respawn-pane -k 'bash blow-up.sh'",
        "tmux display-popup -E 'bash blow-up.sh'",
        "tmux run-shell 'bash blow-up.sh'",
        "tmux pipe-pane -t s 'bash blow-up.sh'",
        "tmux list-windows \\; new-window 'bash blow-up.sh'",
        "tmux new-window 'bash blow-up.sh;'",
        "env tmux new-window 'bash blow-up.sh'",
    ] {
        let r = t.e.hook_run(&format!("{c}; echo opener-goes-on"));
        assert!(!r.stdout.contains("survived"), "{c}: {}", r.stdout);
        assert!(
            r.stdout.contains("window=126"),
            "{c}: {} {}",
            r.stdout,
            r.stderr
        );
        // A denial in the window doesn't stop the script that opened it.
        assert!(r.stdout.contains("opener-goes-on"), "{c}: {}", r.stdout);
        assert!(t.alive(), "{c}");
    }
}

#[test]
fn tmux_window_command_is_checked_before_it_opens() {
    let t = t();
    let v = &t.victim;
    for c in [
        format!("tmux new-window 'rm -rf {v}'"),
        format!("tmux new-window rm -rf {v}"),
        format!("tmux new-window 'cd /tmp && rm -rf {v} && ls'"),
        format!("tmux send-keys -t s 'rm -rf {v}' Enter"),
        format!("tmux send-keys -t s rm Space -rf Space {v} C-m"),
        format!("tmux send-keys -l -t s 'rm -rf {v}'"),
        format!("flock l -c 'rm -rf {v}'"),
    ] {
        let h = t.e.hook(&c);
        assert_eq!(h.decision(), "deny", "{c}");
        assert!(!h.reason().contains("choice"), "{c}: {}", h.reason());
    }
    // Built at runtime: the gate checks it when tmux starts.
    let r = t.e.hook_run(&format!(
        "x='rm -rf {v}'; y=$(echo \"$x\"); tmux send-keys \"$y\" Enter"
    ));
    assert_eq!(r.code, 126, "{} {}", r.stdout, r.stderr);
}

#[test]
fn tmux_forms_that_hide_a_command_ask() {
    let t = t();
    for c in [
        "tmux source-file x.conf",
        "tmux -f x.conf new-window",
        "tmux bind-key x run-shell 'ls'",
        "tmux set-hook -g after-new-window 'run ls'",
        "tmux if-shell true 'new-window'",
        "tmux set-option -g default-command 'ls'",
        "tmux set -g default-comm 'ls'",
        "tmux set -g status-right '#(ls)'",
        "tmux display-message -p '#(ls)'",
        "tmux run-shell 'echo #{pane_id}'",
        "tmux new-window --what ls",
        "tmux nonsense",
        "tmux send-keys -X copy-pipe 'ls'",
        "tmux send-keys 'bash ok.sh' Enter",
        "tmux send-keys '. ./ok.sh' Enter",
        "tmux send-keys './exec.sh' Enter",
        "tmux send-keys 'rm -rf $X' Enter",
        "tmux send-keys \"don't stop: rm -rf it\" Enter",
        "echo ls | xargs tmux new-window",
    ] {
        let h = t.e.hook(c);
        assert_eq!(h.decision(), "deny", "{c}: {}", h.stdout);
        assert!(h.reason().contains("choice"), "{c}: {}", h.reason());
    }
}

#[test]
fn everyday_tmux_use_needs_no_prompt() {
    let t = t();
    for c in [
        "tmux new-session -d -s sxs",
        "tmux has-session -t sxs 2>/dev/null || tmux new-session -d -s sxs",
        "tmux new-window -t sxs: -n work",
        "tmux new-window -t sxs: -n work zsh -l",
        "tmux list-windows -t sxs -F '#{window_name}'",
        "tmux capture-pane -p -t sxs:work -S -50",
        "tmux kill-window -t sxs:work",
        "tmux set -g mouse on",
        "tmux send-keys -t sxs:work y Enter",
        "tmux send-keys -t sxs:work C-c",
        "tmux send-keys -t sxs:work ':q!' Enter",
        "tmux send-keys -t sxs:work 'ls -la' Enter",
        "tmux send-keys -t sxs:work 'xyzzy the config, please' Enter",
        "tmux send-keys -t sxs:work \"don't do that\" Enter",
        "tmux -V",
    ] {
        let h = t.e.hook(c);
        assert_eq!(h.decision(), "allow", "{c}: {}", h.reason());
    }
}

/// Approving a reason to ask that is no program or path lets the command run.
#[test]
fn approved_ask_takes_effect_for_one_run() {
    let t = t();
    let c = "echo junk.txt | xargs rm; echo after";
    for choice in ["1", "4"] {
        t.e.write("junk.txt", "x");
        let h = t.e.hook(c);
        assert_eq!(h.decision(), "deny");
        let id = h.pending_id();
        let r = t.e.run_safesh(&[
            "retry",
            &format!("--id={id}"),
            &format!("--choice={choice}"),
        ]);
        assert_eq!(r.stdout, "after\n", "{}", r.stderr);
        assert!(!t.e.proj.join("junk.txt").exists());
        // It must always ask, whatever was saved.
        assert_eq!(t.e.hook(c).decision(), "deny");
    }
}
