//! Deletes get a stricter check than writes: only a path strictly inside the workspace, a temp
//! dir or a saved write path is allowed. Anything else is denied.

mod policy_common;
use policy_common::*;
use safesh_policy::config::Config;
use safesh_policy::effect::{Decision, Reason};
use safesh_policy::policy::{Policy, Problem};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
enum Got {
    Allow,
    Ask,
    /// Refused as a dangerous delete. No grant can approve it.
    Dangerous,
    Deny,
}
use Got::{Allow, Ask, Dangerous, Deny};

fn check(p: &Policy, cwd: &Path, argv: &[&str]) -> Got {
    let problems = p.check_exec(&s(argv), None, cwd);
    let mut got = Allow;
    for problem in &problems {
        match problem {
            Problem::Path {
                decision:
                    Decision::Deny {
                        reason: Reason::DangerousDelete,
                        ..
                    },
                ..
            } => return Dangerous,
            p if p.is_hard() => got = Deny,
            _ if got == Allow => got = Ask,
            _ => {}
        }
    }
    got
}

struct T {
    fx: Fx,
    proj: PathBuf,
    home: PathBuf,
}

/// A project outside home, and a home with a dot dir, which the default write list covers.
fn setup() -> T {
    let fx = fx();
    let proj = fx.root.join("work").join("proj");
    let home = fx.root.join("home");
    write(&proj.join("src/a.txt"), "");
    write(&home.join(".ssh/id"), "");
    write(&home.join("Documents/d.txt"), "");
    T { fx, proj, home }
}

impl T {
    fn cfg(&self) -> Config {
        with_run(cfg(&self.proj), &["find", "env", "shred"])
    }

    fn go(&self, argv: &[&str]) -> Got {
        self.go_with(&self.cfg(), argv)
    }

    fn go_with(&self, c: &Config, argv: &[&str]) -> Got {
        check(&policy(c, &self.proj, &self.fx.host), &self.proj, argv)
    }

    fn rm(&self, p: &Path) -> Got {
        self.go(&["rm", "-rf", &p.to_string_lossy()])
    }
}

fn granted(c: Config, p: &Path) -> Config {
    let p = p.to_string_lossy().into_owned();
    with_perms(c, |perms| perms.write = Some(vec![p]))
}

#[test]
fn inside_workspace_and_temp_is_allowed() {
    let t = setup();
    assert_eq!(t.go(&["rm", "-rf", "src"]), Allow);
    assert_eq!(t.go(&["rm", "src/a.txt", "missing"]), Allow);
    assert_eq!(t.rm(&t.proj.join("src")), Allow);
    #[cfg(unix)]
    assert_eq!(t.go(&["rm", "-rf", "/tmp/safesh-nothing-here"]), Allow);
}

#[test]
fn critical_dirs_are_refused() {
    let t = setup();
    for p in [
        t.home.as_path(),
        t.home.parent().unwrap(),
        &t.proj,
        t.proj.parent().unwrap(),
        Path::new("/"),
    ] {
        assert_eq!(t.rm(p), Dangerous, "{}", p.display());
    }
    assert_eq!(t.go(&["rm", "-rf", "src/../../proj"]), Dangerous);
    assert_eq!(t.go(&["rm", "-rf", "src", "/"]), Dangerous);
    assert_eq!(t.go(&["env", "A=1", "rm", "-rf", "/"]), Dangerous);
    assert_eq!(t.go(&["shred", "/"]), Dangerous);
}

#[test]
#[cfg(unix)]
fn system_dirs_and_temp_dir_itself_are_refused() {
    let t = setup();
    for p in [
        "/usr",
        "/etc",
        "/etc/",
        "/tmp",
        "/tmp/.",
        "//",
        "/Users",
        "/Users/bob",
    ] {
        assert_eq!(t.go(&["rm", "-rf", p]), Dangerous, "{p}");
    }
    assert_eq!(t.go(&["rm", "-rf", "/usr/bin"]), Deny);
    assert_eq!(t.go(&["rm", "/dev/null"]), Deny);
}

#[test]
fn a_write_grant_cannot_unlock_a_critical_dir() {
    let t = setup();
    for p in [t.home.as_path(), &t.proj, Path::new("/")] {
        let c = granted(t.cfg(), p);
        let arg = p.to_string_lossy();
        assert_eq!(t.go_with(&c, &["rm", "-rf", &arg]), Dangerous, "{arg}");
    }
}

#[test]
fn home_dot_dirs_are_denied_though_they_are_writable() {
    let t = setup();
    let key = t.home.join(".ssh/id");
    let arg = key.to_string_lossy();
    assert_eq!(t.go(&["touch", &arg]), Allow);
    assert_eq!(t.rm(&t.home.join(".ssh")), Deny);
    assert_eq!(t.rm(&key), Deny);
    assert_eq!(t.go_with(&granted(t.cfg(), &key), &["rm", &arg]), Allow);
}

#[test]
fn home_as_workspace_or_write_path_does_not_open_home_to_deletes() {
    let t = setup();
    let docs = t.home.join("Documents");
    let arg = docs.to_string_lossy();
    let as_root = with_run(cfg(&t.home), &[]);
    let p = policy(&as_root, &t.home, &t.fx.host);
    assert_eq!(check(&p, &t.home, &["rm", "-rf", &arg]), Ask);
    let as_write = granted(t.cfg(), &t.home);
    assert_eq!(t.go_with(&as_write, &["rm", "-rf", &arg]), Ask);
    assert_eq!(
        t.go_with(&granted(t.cfg(), &docs), &["rm", "-rf", &arg]),
        Allow
    );
}

#[test]
fn mv_sources_are_checked_like_rm() {
    let t = setup();
    write(&t.proj.join(".git/HEAD"), "");
    let ssh = t.home.join(".ssh").to_string_lossy().into_owned();
    let home = t.home.to_string_lossy().into_owned();
    let proj = t.proj.to_string_lossy().into_owned();
    assert_eq!(t.go(&["mv", "src", "lib"]), Allow);
    assert_eq!(t.go(&["mv", &ssh, "x"]), Deny);
    assert_eq!(t.go(&["mv", "-t", "src", &ssh]), Deny);
    assert_eq!(t.go(&["mv", ".git", "x"]), Ask);
    assert_eq!(t.go(&["mv", &home, "x"]), Dangerous);
    assert_eq!(t.go(&["mv", &proj, "/tmp/x"]), Dangerous);
    // The destination is a plain write, so a dir that must not be deleted is fine there.
    assert_eq!(t.go(&["mv", "src/a.txt", "."]), Allow);
    assert_eq!(t.go(&["mv", "src/a.txt", &ssh]), Allow);
}

#[test]
fn git_data_asks() {
    let t = setup();
    write(&t.proj.join(".git/HEAD"), "");
    write(&t.proj.join(".git/index.lock"), "");
    write(&t.proj.join("vendor/lib/.git/HEAD"), "");
    assert_eq!(t.go(&["rm", "-rf", ".git"]), Ask);
    assert_eq!(t.go(&["rm", "-rf", ".git/objects"]), Ask);
    assert_eq!(t.go(&["rm", "-rf", "vendor/lib"]), Ask);
    assert_eq!(t.go(&["rm", "-f", ".git/index.lock"]), Allow);
    let c = granted(t.cfg(), &t.proj.join(".git"));
    assert_eq!(t.go_with(&c, &["rm", "-rf", ".git"]), Allow);
}

#[test]
fn a_dir_holding_a_denied_path_is_refused() {
    let t = setup();
    write(&t.proj.join("data/secret/k"), "");
    let secret = t.proj.join("data/secret").to_string_lossy().into_owned();
    let c = with_perms(t.cfg(), |p| p.deny_write = Some(vec![secret]));
    assert_eq!(t.go_with(&c, &["rm", "-rf", "data"]), Dangerous);
    assert_eq!(t.go_with(&c, &["rm", "-rf", "data/secret"]), Deny);
    assert_eq!(t.go_with(&c, &["rm", "-rf", "src"]), Allow);
}

#[test]
#[cfg(unix)]
fn a_symlink_is_checked_where_it_sits_and_where_it_points() {
    let t = setup();
    let from_home = t.home.join("into-proj");
    std::os::unix::fs::symlink(t.proj.join("src"), &from_home).unwrap();
    assert_eq!(t.rm(&from_home), Deny);
    std::os::unix::fs::symlink(&t.home, t.proj.join("to-home")).unwrap();
    assert_eq!(t.go(&["rm", "-rf", "to-home/"]), Dangerous);
    assert_eq!(t.go(&["rm", "-rf", "to-home/.ssh"]), Deny);
}

#[test]
fn find_deletes_are_checked_like_rm() {
    let t = setup();
    let ssh = t.home.join(".ssh").to_string_lossy().into_owned();
    let home = t.home.to_string_lossy().into_owned();
    // A filter picks some files, so the workspace root itself is a fine place to search.
    assert_eq!(t.go(&["find", ".", "-name", "*.o", "-delete"]), Allow);
    assert_eq!(
        t.go(&["find", ".", "-name", "x", "-exec", "rm", "-rf", "{}", "+"]),
        Allow
    );
    assert_eq!(
        t.go(&[
            "find", ".", "(", "-name", "a", "-o", "-name", "b", ")", "-delete"
        ]),
        Allow
    );
    assert_eq!(t.go(&["find", "src", "-delete"]), Allow);
    // No filter that narrows it: the same as `rm -rf .`.
    for args in [
        &["-delete"][..],
        &["-type", "f", "-delete"],
        &["-mindepth", "1", "-delete"],
        &["-name", "*", "-delete"],
        &["!", "-name", "keep", "-delete"],
        &["-not", "(", "-name", "keep", ")", "-delete"],
        &["-delete", "-name", "x"],
        &["-name", "x", "-o", "-delete"],
        &["-exec", "rm", "-rf", "{}", ";"],
    ] {
        let argv = [&["find", "."], args].concat();
        assert_eq!(t.go(&argv), Dangerous, "{argv:?}");
    }
    assert_eq!(t.go(&["find", &ssh, "-name", "id", "-delete"]), Deny);
    assert_eq!(t.go(&["find", &home, "-name", "id", "-delete"]), Deny);
    assert_eq!(t.go(&["find", &home, "-delete"]), Dangerous);
}

#[test]
fn a_once_grant_does_not_allow_a_delete_outside() {
    // Auto drive can approve a write once. That must not open the path to `rm`.
    let t = setup();
    let docs = t.home.join("Documents");
    let arg = docs.to_string_lossy().into_owned();
    let mut c = granted(t.cfg(), &docs);
    c.once_write = vec![arg.clone()];
    assert_eq!(t.go_with(&c, &["touch", &arg]), Allow);
    assert_eq!(t.go_with(&c, &["rm", "-rf", &arg]), Deny);
    // Git data inside the workspace asks, and one approval is enough for it.
    let git = t.proj.join(".git");
    write(&git.join("HEAD"), "");
    let mut c = granted(t.cfg(), &git);
    c.once_write = vec![git.to_string_lossy().into_owned()];
    assert_eq!(t.go_with(&c, &["rm", "-rf", ".git"]), Allow);
}
