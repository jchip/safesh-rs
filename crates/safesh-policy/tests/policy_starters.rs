//! Starter commands (`nice`, `lockf`, `arch`...) are judged by the command they start.
#![allow(clippy::semicolon_if_nothing_returned)]
mod policy_common;

use std::ffi::OsString;
use std::path::PathBuf;

use policy_common::*;
use safesh_policy::policy::{Policy, Problem};
use safesh_policy::rules::{Rule, RuleAction};

/// Each starter with the args that come before its command. `L` is a file in the project.
const STARTERS: &[&[&str]] = &[
    &["env", "A=1"],
    &["nice", "-n", "15"],
    &["nohup"],
    &["time", "-p"],
    &["timeout", "5"],
    &["stdbuf", "-oL"],
    &["lockf", "-k", "-t", "3", "L"],
    &["flock", "-w", "3", "L"],
    &["caffeinate", "-di"],
    &["taskpolicy", "-c", "background"],
    &["arch"],
    &["arch", "-x86_64"],
    &["arch", "-arch", "arm64", "-e", "A=1"],
    &["setsid", "-w"],
    &["ionice", "-c", "3"],
    &["chrt", "-b", "0"],
    &["watch", "-n", "1"],
    &["watch", "-x"],
    &["parallel", "-j", "2"],
    #[cfg(not(target_os = "linux"))]
    &["script", "-q", "-t", "0", "L"],
    &["script", "-q", "L"],
];

struct Fix {
    f: Fx,
    proj: PathBuf,
    bin: PathBuf,
}

fn fix() -> Fix {
    let mut f = fx();
    let proj = f.root.join("project");
    let bin = f.root.join("bin");
    write(&proj.join("x"), "");
    for name in ["nice", "arch"] {
        exe(&bin.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        }));
    }
    f.host.path = Some(OsString::from(bin.as_os_str()));
    Fix { f, proj, bin }
}

impl Fix {
    fn pol(&self, run: &[&str]) -> Policy {
        policy(&with_run(cfg(&self.proj), run), &self.proj, &self.f.host)
    }

    fn check(&self, p: &Policy, argv: &[&str]) -> Vec<Problem> {
        p.check_exec(&s(argv), None, &self.proj)
    }
}

/// The commands of the run problems.
fn runs(ps: &[Problem]) -> Vec<&str> {
    ps.iter()
        .filter_map(|p| match p {
            Problem::Run { command, .. } => Some(command.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn starter_gets_the_decision_of_its_command() {
    let fx = fix();
    let outside = fx.f.root.join("outside").to_string_lossy().into_owned();
    // A backslash in the shell line of `watch` is an escape, so there it is checked as `sh`.
    let outside = if cfg!(windows) {
        outside.replace('\\', "/")
    } else {
        outside
    };
    for run in [&["rm"][..], &[]] {
        let p = fx.pol(run);
        for inner in [&["rm", "-rf", &outside][..], &["foobarbaz", "x"]] {
            let plain = fx.check(&p, inner);
            assert!(!plain.is_empty());
            for starter in STARTERS {
                let argv = [starter, inner].concat();
                let mut got = fx.check(&p, &argv);
                if starter[0] == "parallel" && inner[0] == "rm" {
                    // More paths may come from input.
                    assert!(matches!(got.pop(), Some(Problem::Ask(_))));
                }
                assert_eq!(got, plain, "{argv:?}");
            }
        }
    }
}

#[test]
fn allowed_command_needs_no_prompt_behind_a_starter() {
    let fx = fix();
    let p = fx.pol(&["python"]);
    for starter in STARTERS {
        let argv = [starter, &["python", "x.py"][..]].concat();
        assert_eq!(fx.check(&p, &argv), [], "{argv:?}");
    }
}

#[test]
fn runtime_program_path_of_a_starter_is_not_asked_about() {
    let fx = fix();
    let p = fx.pol(&[]);
    let nice = fx.bin.join(if cfg!(windows) { "nice.exe" } else { "nice" });
    let ps = p.check_exec(&s(&["nice", "foobarbaz"]), Some(&nice), &fx.proj);
    assert_eq!(runs(&ps), ["foobarbaz"]);
}

#[test]
fn chained_starters_check_only_the_last_command() {
    let fx = fix();
    let p = fx.pol(&[]);
    let ps = fx.check(
        &p,
        &[
            "lockf",
            "-k",
            "L",
            "nice",
            "-n",
            "15",
            "env",
            "A=1",
            "foobarbaz",
        ],
    );
    assert_eq!(runs(&ps), ["foobarbaz"]);
}

#[test]
fn program_elsewhere_with_a_starter_name_asks_about_itself() {
    let fx = fix();
    let p = fx.pol(&["ls"]);
    let other = fx.f.root.join("other").join("nice");
    exe(&other);
    let other = other.to_string_lossy().into_owned();
    assert_eq!(runs(&fx.check(&p, &[&other, "ls"])), [other.as_str()]);
    // Also at runtime, and behind another starter.
    let ps = p.check_exec(&s(&["nice", "ls"]), Some(other.as_ref()), &fx.proj);
    assert_eq!(runs(&ps), [other.as_str()]);
    assert_eq!(
        runs(&fx.check(&p, &["env", &other, "ls"])),
        [other.as_str()]
    );
}

#[test]
fn starter_without_a_command_is_checked_by_its_own_name() {
    let fx = fix();
    let p = fx.pol(&[]);
    assert_eq!(runs(&fx.check(&p, &["nice"])), ["nice"]);
    assert_eq!(
        runs(&fx.check(&p, &["caffeinate", "-t", "60"])),
        ["caffeinate"]
    );
    assert_eq!(runs(&fx.check(&p, &["arch"])), ["arch"]);
    assert_eq!(runs(&fx.check(&p, &["env"])), ["env"]);
    assert_eq!(fx.check(&fx.pol(&["arch"]), &["arch"]), []);
}

#[test]
fn unknown_flag_before_the_command_asks() {
    let fx = fix();
    let p = fx.pol(&["ls"]);
    for argv in [
        &["nice", "-Z", "ls"][..],
        &["nice", "--what", "ls"],
        &["arch", "-what", "ls"],
        &["watch", "--what", "ls"],
        &["parallel", "--what", "ls"],
        &["env", "--what", "ls"],
        &["chrt", "ls", "x"],
    ] {
        let ps = fx.check(&p, argv);
        assert!(matches!(ps[..], [Problem::Ask(_)]), "{argv:?}: {ps:?}");
    }
}

#[test]
fn paths_of_the_starter_itself_are_checked() {
    let fx = fix();
    let p = fx.pol(&["ls"]);
    let f = fx.f.root.join("outside/f").to_string_lossy().into_owned();
    for argv in [
        &["lockf", &f, "ls"][..],
        &["flock", &f, "ls"],
        &["script", "-q", &f, "ls"],
        &["time", "-o", &f, "ls"],
        &["parallel", "--joblog", &f, "ls", ":::", "a"],
    ] {
        let ps = fx.check(&p, argv);
        assert!(matches!(ps[..], [Problem::Path { .. }]), "{argv:?}: {ps:?}");
    }
}

#[test]
fn shell_strings_are_read_only_when_plain() {
    let fx = fix();
    let p = fx.pol(&["ls"]);
    assert_eq!(fx.check(&p, &["watch", "ls -l"]), []);
    // The engine takes the line over, so its text is checked instead of `sh`.
    #[cfg(unix)]
    for argv in [
        &["watch", "ls; foobarbaz"][..],
        &["watch", "A=1 ls"],
        &["watch", "bash x.sh"],
        &["flock", "L", "-c", "ls"],
    ] {
        assert_eq!(fx.check(&p, argv), [], "{argv:?}");
        assert_eq!(safesh_policy::spec::texts(&s(argv)).len(), 1, "{argv:?}");
        assert_eq!(safesh_policy::spec::takeovers(&s(argv)).len(), 1);
    }
    assert_eq!(runs(&fx.check(&p, &["script", "-c", "ls", "L"])), ["sh"]);
}

#[test]
fn parallel_input_is_not_trusted() {
    let fx = fix();
    let p = fx.pol(&["ls", "rm"]);
    assert_eq!(fx.check(&p, &["parallel", "ls", "{}", ":::", "a", "b"]), []);
    for argv in [
        // Paths, or whole commands, that come from input.
        &["parallel", "rm", "{}", ":::", "a"][..],
        &["parallel", "rm"],
        &["parallel"],
        &["parallel", ":::", "rm x"],
        &["parallel", "-j", "2", "--", "rm", "x"],
        &["parallel", "ls", "{= system(1) =}"],
    ] {
        let ps = fx.check(&p, argv);
        assert!(matches!(ps[..], [Problem::Ask(_)]), "{argv:?}: {ps:?}");
    }
    // The input would name the command.
    assert_eq!(
        runs(&fx.check(&p, &["parallel", "nice", ":::", "a"])),
        ["{}"]
    );
}

#[test]
fn argv_restrictions_follow_commands_through_every_starter() {
    let fx = fix();
    for action in [RuleAction::Ask, RuleAction::Deny] {
        let mut config = with_run(cfg(&fx.proj), &["git"]);
        config.rules = Some(vec![Rule {
            pattern: s(&["git", "push", "--force*"]),
            action,
        }]);
        let p = policy(&config, &fx.proj, &fx.f.host);
        for starter in STARTERS {
            let argv = [*starter, &["git", "push", "--force-with-lease"]].concat();
            let got = fx.check(&p, &argv);
            assert!(got.contains(&Problem::Rule { action }), "{argv:?}: {got:?}");
            let allowed = [*starter, &["git", "status"]].concat();
            assert_eq!(fx.check(&p, &allowed), [], "{allowed:?}");
        }
    }
}

#[test]
fn rules_cover_nested_wrappers_and_find_xargs_commands() {
    let fx = fix();
    let mut config = with_run(cfg(&fx.proj), &["git", "find", "xargs"]);
    config.rules = Some(vec![
        Rule {
            pattern: s(&["env"]),
            action: RuleAction::Allow,
        },
        Rule {
            pattern: s(&["git", "push", "--force*"]),
            action: RuleAction::Deny,
        },
        Rule {
            pattern: s(&["nice", "-n", "10"]),
            action: RuleAction::Ask,
        },
    ]);
    let p = policy(&config, &fx.proj, &fx.f.host);
    for argv in [
        &["env", "nice", "-n", "10", "git", "push", "--force"][..],
        &["find", ".", "-exec", "env", "git", "push", "--force", ";"],
        &["find", ".", "-execdir", "git", "push", "--force", "{}", "+"],
        &[
            "find", ".", "-ok", "git", "status", ";", "-exec", "git", "push", "--force", ";",
        ],
        &["xargs", "-n", "1", "env", "git", "push", "--force"],
        &["parallel", "git", "push", "--force", ":::", "an-input"],
    ] {
        let got = fx.check(&p, argv);
        assert!(
            got.contains(&Problem::Rule {
                action: RuleAction::Deny
            }),
            "{argv:?}: {got:?}"
        );
    }
    assert_eq!(
        fx.check(&p, &["env", "nice", "-n", "10", "git", "status"]),
        [Problem::Rule {
            action: RuleAction::Ask
        }],
    );
    // Merely naming a denied command in another program's arguments is harmless.
    assert_eq!(fx.check(&p, &["git", "show", "git", "push", "--force"]), []);
}

#[test]
fn inner_allow_rule_does_not_authorize_a_different_program() {
    let fx = fix();
    let fake = fx.f.root.join("other/git");
    exe(&fake);
    let fake = fake.to_string_lossy().into_owned();
    let mut config = cfg(&fx.proj);
    config.rules = Some(vec![Rule {
        pattern: s(&["git", "status"]),
        action: RuleAction::Allow,
    }]);
    let p = policy(&config, &fx.proj, &fx.f.host);
    assert_eq!(
        runs(&fx.check(&p, &["env", &fake, "status"])),
        [fake.as_str()]
    );
}

#[test]
fn restrictions_cannot_be_filled_in_from_wrapper_input() {
    let fx = fix();
    for action in [RuleAction::Ask, RuleAction::Deny] {
        let mut config = with_run(cfg(&fx.proj), &["git", "xargs", "find"]);
        config.rules = Some(vec![Rule {
            pattern: s(&["git", "push", "**", "--force*"]),
            action,
        }]);
        let p = policy(&config, &fx.proj, &fx.f.host);
        for argv in [
            &["xargs", "git", "push"][..],
            &["xargs", "env", "git", "push"],
            &["env", "xargs", "git", "push"],
            &["xargs", "-I", "TOKEN", "git", "TOKEN"],
            &["xargs", "--replace=TOKEN", "git", "push", "TOKEN"],
            &["xargs", "-i", "git", "{}"],
            &["xargs", "-J", "TOKEN", "git", "TOKEN"],
            &["parallel", "git", "push", ":::", "--force"],
            &["parallel", "git", "{1}", ":::", "push --force"],
            &["find", ".", "-exec", "git", "push", "{}", ";"],
        ] {
            let got = fx.check(&p, argv);
            assert!(got.contains(&Problem::Rule { action }), "{argv:?}: {got:?}");
        }
        for argv in [
            &["xargs", "git", "status"][..],
            &["parallel", "git", "status", ":::", "a"],
            &["find", ".", "-exec", "git", "status", "{}", ";"],
            // No replacement token occurs, so -I supplies no extra arguments to this command.
            &["xargs", "-I", "TOKEN", "git", "push", "origin"],
        ] {
            assert_eq!(fx.check(&p, argv), [], "{argv:?}");
        }
    }
}
