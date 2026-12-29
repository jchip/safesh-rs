//! `node`, `bun`, `deno` and `tsx` with a script file are judged by the script, not the
//! interpreter. Inline code and other subcommands are judged by the interpreter, as before.
#![allow(clippy::semicolon_if_nothing_returned)]
mod policy_common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use policy_common::*;
use safesh_policy::config::Config;
use safesh_policy::policy::{Policy, Problem};

const INTERPRETERS: [&str; 4] = ["node", "bun", "deno", "tsx"];

struct Fix {
    f: Fx,
    /// Project root, with `app.js` and `setup.js` in it.
    proj: PathBuf,
    /// A script outside the roots.
    outside: PathBuf,
    /// Dir on PATH holding the interpreters.
    bin: PathBuf,
    /// Dir off PATH holding a second copy of each interpreter.
    other: PathBuf,
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn fix() -> Fix {
    let mut f = fx();
    let proj = f.root.join("project");
    write(&proj.join("app.js"), "");
    write(&proj.join("setup.js"), "");
    write(&proj.join("deno.json"), "{}");
    write(&proj.join(".env"), "");
    let outside = f.root.join("outside").join("evil.js");
    write(&outside, "");
    let bin = f.root.join("bin");
    let other = f.root.join("other");
    for name in INTERPRETERS {
        exe(&bin.join(exe_name(name)));
        exe(&other.join(exe_name(name)));
    }
    f.host.path = Some(OsString::from(bin.as_os_str()));
    Fix {
        f,
        proj,
        outside,
        bin,
        other,
    }
}

fn proj_cfg(fx: &Fix, run: &[&str]) -> Config {
    let mut c = with_run(cfg(&fx.proj), run);
    c.allow_project_commands = Some(true);
    c
}

fn pol(fx: &Fix, run: &[&str]) -> Policy {
    policy(&proj_cfg(fx, run), &fx.proj, &fx.f.host)
}

/// What the exec asks about: the commands of its run problems. Panics on any other problem.
fn asks(p: &Policy, argv: &[&str], program: Option<&Path>, cwd: &Path) -> Vec<String> {
    p.check_exec(&s(argv), program, cwd)
        .into_iter()
        .map(|problem| match problem {
            Problem::Run { command, .. } => command,
            other => panic!("{argv:?}: {other:?}"),
        })
        .collect()
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Every interpreter, in the forms that run a script file.
fn script_forms(name: &str, script: &str) -> Vec<Vec<String>> {
    let v = |parts: &[&str]| parts.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    match name {
        "node" => vec![v(&["node", script]), v(&["node", "--", script])],
        "bun" => vec![v(&["bun", script]), v(&["bun", "run", script])],
        "deno" => vec![v(&["deno", "run", script]), v(&["deno", script])],
        "tsx" => vec![v(&["tsx", script]), v(&["tsx", "watch", script])],
        _ => unreachable!(),
    }
}

fn argv_refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

#[test]
fn project_script_allowed_for_each_interpreter() {
    let fx = fix();
    let p = pol(&fx, &[]);
    for name in INTERPRETERS {
        for form in script_forms(name, "app.js") {
            let argv = argv_refs(&form);
            // Pre-check: bare name. Runtime: the program PATH gives for it.
            assert!(asks(&p, &argv, None, &fx.proj).is_empty(), "{argv:?}");
            let program = fx.bin.join(exe_name(name));
            assert!(
                asks(&p, &argv, Some(&program), &fx.proj).is_empty(),
                "{argv:?} at runtime"
            );
        }
    }
}

#[test]
fn absolute_project_script_allowed_from_another_cwd() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let app = path_str(&fx.proj.join("app.js"));
    assert!(asks(&p, &["node", &app], None, &fx.f.root).is_empty());
}

#[test]
fn outside_script_asks_about_the_script() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let evil = path_str(&fx.outside);
    for name in INTERPRETERS {
        for form in script_forms(name, &evil) {
            let argv = argv_refs(&form);
            assert_eq!(asks(&p, &argv, None, &fx.proj), [evil.as_str()], "{argv:?}");
            let program = fx.bin.join(exe_name(name));
            assert_eq!(
                asks(&p, &argv, Some(&program), &fx.proj),
                [evil.as_str()],
                "{argv:?} at runtime"
            );
        }
    }
}

#[test]
fn relative_outside_script_asks_by_absolute_path() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let cwd = fx.f.root.join("outside");
    assert_eq!(
        asks(&p, &["node", "evil.js"], None, &cwd),
        [path_str(&fx.outside)]
    );
}

#[test]
fn inline_code_asks_about_the_interpreter() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let cases: &[&[&str]] = &[
        &["node", "-e", "1"],
        &["node", "--eval", "1"],
        &["node", "--eval=1"],
        &["node", "-p", "1"],
        &["node", "--print", "1"],
        &["node", "-pe", "1"],
        &["node", "-e", "1", "app.js"],
        &["node"],
        &["node", "-"],
        &["node", "--run", "build"],
        &["node", "--test"],
        &["bun", "-e", "1"],
        &["bun", "--print", "1"],
        &["deno", "eval", "1"],
        &["deno"],
        &["tsx", "-e", "1"],
        &["tsx"],
    ];
    for argv in cases {
        let name = argv[0];
        assert_eq!(asks(&p, argv, None, &fx.proj), [name], "{argv:?}");
    }
}

#[test]
fn node_skips_options_that_take_values() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let evil = path_str(&fx.outside);
    let prefixes: &[&[&str]] = &[
        &["-r", "./setup.js"],
        &["--require", "./setup.js"],
        &["--require=./setup.js"],
        &["--import", "tsx"],
        &["--loader", "ts-node/esm"],
        &["--experimental-loader", "ts-node/esm"],
        &["-C", "development"],
        &["--conditions", "development"],
        &["--input-type", "module"],
        &["--env-file", ".env"],
        &["--env-file=.env"],
        &["--title", "x", "--watch", "--inspect", "--no-warnings"],
        &["--max-old-space-size=4096", "--enable-source-maps"],
    ];
    for prefix in prefixes {
        let mut argv = vec!["node"];
        argv.extend_from_slice(prefix);
        argv.push("app.js");
        assert!(asks(&p, &argv, None, &fx.proj).is_empty(), "{argv:?}");
        *argv.last_mut().unwrap() = &evil;
        assert_eq!(asks(&p, &argv, None, &fx.proj), [evil.as_str()], "{argv:?}");
    }
}

#[test]
fn deno_run_skips_its_flags() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let evil = path_str(&fx.outside);
    let flags: &[&str] = &[
        "-A",
        "--allow-read",
        "--allow-net=example.com",
        "--config",
        "deno.json",
        "-c",
        "deno.json",
        "--import-map",
        "deno.json",
        "--location",
        "http://x",
        "--seed",
        "1",
        "--watch",
        "-q",
    ];
    let mut argv = vec!["deno", "run"];
    argv.extend_from_slice(flags);
    argv.push("app.js");
    assert!(asks(&p, &argv, None, &fx.proj).is_empty(), "{argv:?}");
    *argv.last_mut().unwrap() = &evil;
    assert_eq!(asks(&p, &argv, None, &fx.proj), [evil.as_str()]);
    // Flags before the script without `run`.
    assert_eq!(asks(&p, &["deno", "-A", &evil], None, &fx.proj), [evil]);
}

#[test]
fn deno_other_subcommands_ask_about_deno() {
    let fx = fix();
    let p = pol(&fx, &[]);
    for sub in ["fmt", "test", "task", "lint", "check", "serve", "install"] {
        let argv = ["deno", sub, "app.js"];
        assert_eq!(asks(&p, &argv, None, &fx.proj), ["deno"], "{argv:?}");
    }
}

#[test]
fn tsx_watch_and_flags() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let evil = path_str(&fx.outside);
    let ok: &[&[&str]] = &[
        &["tsx", "watch", "app.js"],
        &["tsx", "watch", "--clear-screen=false", "app.js"],
        &["tsx", "--tsconfig", "tsconfig.json", "app.js"],
        &["tsx", "watch", "--include", "src", "app.js"],
        &["tsx", "--env-file=.env", "app.js"],
    ];
    for argv in ok {
        assert!(asks(&p, argv, None, &fx.proj).is_empty(), "{argv:?}");
    }
    assert_eq!(asks(&p, &["tsx", "watch", &evil], None, &fx.proj), [evil]);
}

#[test]
fn bun_names_that_are_not_files_ask_about_bun() {
    let fx = fix();
    let p = pol(&fx, &[]);
    let cases: &[&[&str]] = &[
        &["bun", "run", "dev"],
        &["bun", "dev"],
        &["bun", "x", "vite"],
        &["bun", "install"],
        &["bun", "test", "app.js"],
        &["bun", "build", "app.js"],
        &["bun", "--cwd", "sub", "app.js"],
    ];
    for argv in cases {
        assert_eq!(asks(&p, argv, None, &fx.proj), ["bun"], "{argv:?}");
    }
    let flags: &[&str] = &[
        "bun",
        "--watch",
        "-r",
        "./setup.js",
        "run",
        "--hot",
        "app.js",
    ];
    assert!(asks(&p, flags, None, &fx.proj).is_empty());
}

#[test]
fn allow_listed_interpreter_stays_allowed() {
    let fx = fix();
    let p = pol(&fx, &["node", "deno"]);
    let evil = path_str(&fx.outside);
    assert!(asks(&p, &["node", &evil], None, &fx.proj).is_empty());
    assert!(asks(&p, &["node", "-e", "1"], None, &fx.proj).is_empty());
    assert!(asks(&p, &["deno", "run", &evil], None, &fx.proj).is_empty());
    let node = fx.bin.join(exe_name("node"));
    assert!(asks(&p, &["node", &evil], Some(&node), &fx.proj).is_empty());
}

#[test]
fn granted_script_allowed_other_script_asks() {
    let fx = fix();
    let evil = path_str(&fx.outside);
    let other = fx.f.root.join("outside").join("other.js");
    write(&other, "");
    let p = pol(&fx, &[&evil]);
    assert!(asks(&p, &["node", &evil], None, &fx.proj).is_empty());
    let node = fx.bin.join(exe_name("node"));
    assert!(asks(&p, &["node", &evil], Some(&node), &fx.proj).is_empty());
    let other = path_str(&other);
    assert_eq!(asks(&p, &["node", &other], None, &fx.proj), [other]);
}

#[test]
fn interpreter_off_path_keeps_todays_check() {
    let fx = fix();
    let p = pol(&fx, &[]);
    // The PATH program counts by its full path too.
    let node = path_str(&fx.bin.join(exe_name("node")));
    assert!(asks(&p, &[&node, "app.js"], None, &fx.proj).is_empty());
    // Another program named `node` is judged as itself.
    let fake = path_str(&fx.other.join(exe_name("node")));
    assert_eq!(
        asks(&p, &[&fake, "app.js"], None, &fx.proj),
        [fake.as_str()]
    );
    let fake_path = PathBuf::from(&fake);
    assert_eq!(
        asks(&p, &["node", "app.js"], Some(&fake_path), &fx.proj),
        [fake]
    );
}

#[test]
fn wrapped_interpreter_judges_the_script() {
    let fx = fix();
    let p = pol(&fx, &["env", "timeout"]);
    let evil = path_str(&fx.outside);
    assert!(asks(&p, &["timeout", "5", "node", "app.js"], None, &fx.proj).is_empty());
    assert!(asks(&p, &["env", "A=1", "node", "app.js"], None, &fx.proj).is_empty());
    assert_eq!(asks(&p, &["env", "node", &evil], None, &fx.proj), [evil]);
}

#[test]
fn missing_operand_that_is_not_script_like_asks_about_the_interpreter() {
    let fx = fix();
    let p = pol(&fx, &[]);
    assert_eq!(asks(&p, &["node", "nope"], None, &fx.proj), ["node"]);
    // A dir is not a script file.
    assert_eq!(asks(&p, &["node", "."], None, &fx.proj), ["node"]);
}

#[test]
fn script_not_written_yet_is_judged_by_its_path() {
    // The same command may write the script first; the gate checks it again before it runs.
    let fx = fix();
    let p = pol(&fx, &[]);
    for name in INTERPRETERS {
        for argv in [script_forms(name, "gen.mjs"), script_forms(name, "sub/gen")].concat() {
            assert!(
                asks(&p, &argv_refs(&argv), None, &fx.proj).is_empty(),
                "{argv:?}"
            );
        }
    }
    let missing = path_str(&fx.outside.with_file_name("gen.ts"));
    assert_eq!(asks(&p, &["node", &missing], None, &fx.proj), [missing]);
}

#[test]
fn project_script_asks_when_project_commands_are_off() {
    let fx = fix();
    let mut c = proj_cfg(&fx, &[]);
    c.allow_project_commands = Some(false);
    let p = policy(&c, &fx.proj, &fx.f.host);
    let app = path_str(&fx.proj.join("app.js"));
    assert_eq!(asks(&p, &["node", "app.js"], None, &fx.proj), [app]);
}

/// Scratchpad trust needs the real Claude root, `/tmp/claude-<uid>`.
#[cfg(unix)]
#[test]
fn scratchpad_script_allowed() {
    use std::os::unix::fs::MetadataExt;
    let mut fx = fix();
    let uid = fs_err::metadata(&fx.f.root).unwrap().uid();
    fx.f.host.uid = uid;
    let root = PathBuf::from(format!("/tmp/claude-{uid}"));
    fs_err::create_dir_all(&root).unwrap();
    let td = tempfile::Builder::new()
        .prefix("safesh-test-")
        .tempdir_in(&root)
        .unwrap();
    let sid = "interp-test-sid";
    let script = td.path().join(sid).join("scratchpad").join("job.js");
    write(&script, "");
    let mut c = proj_cfg(&fx, &[]);
    c.allow_project_commands = Some(false);
    let p = policy_session(&c, &fx.proj, &fx.f.host);
    // `policy_session` uses the session id `sid`, so build one with ours.
    let opts = safesh_policy::policy::PolicyOptions {
        session_id: Some(sid.into()),
    };
    let ours = Policy::new(&c, &fx.proj, &fx.f.host, &opts).unwrap();
    let script = path_str(&script);
    for name in INTERPRETERS {
        for form in script_forms(name, &script) {
            let argv = argv_refs(&form);
            assert!(asks(&ours, &argv, None, &fx.proj).is_empty(), "{argv:?}");
        }
    }
    // Another session's policy does not trust it.
    assert_eq!(asks(&p, &["node", &script], None, &fx.proj), [script]);
}
