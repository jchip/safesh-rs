#![allow(
    clippy::default_trait_access,
    clippy::many_single_char_names,
    clippy::semicolon_if_nothing_returned,
    clippy::ref_option
)]
mod policy_common;

use std::path::Path;

use policy_common::*;
use safesh_policy::effect::Access;
use safesh_policy::policy::{Policy, PolicyOptions, load_session_config};

#[test]
fn pu_13_project_read_allowed() {
    let f = fx();
    let t = f.root.join("t");
    let p = policy(&cfg(&t), &t, &f.host);
    assert_allow(&read(&p, &t.join("file.txt"), &t), &t.join("file.txt"));
}

#[test]
fn pu_14_project_write_blocked() {
    let f = fx();
    let t = f.root.join("t");
    let mut c = cfg(&t);
    c.block_project_dir_write = Some(true);
    let p = policy(&c, &t, &f.host);
    assert_blocked(&write_access(&p, &t.join("file.txt"), &t));
}

#[test]
fn pu_15_project_write_allowed_when_not_blocked() {
    let f = fx();
    let t = f.root.join("t");
    let mut c = cfg(&t);
    c.block_project_dir_write = Some(false);
    let p = policy(&c, &t, &f.host);
    assert!(write_access(&p, &t.join("file.txt"), &t).is_allow());
}

#[test]
fn pu_16_explicit_read_allowed() {
    let f = fx();
    let t = f.root.join("t");
    let c = with_perms(Default::default(), |p| {
        p.read = Some(s(&[t.to_str().unwrap()]))
    });
    let p = policy(&c, &t, &f.host);
    assert!(read(&p, &t.join("file.txt"), &t).is_allow());
}

#[test]
fn pu_17_path_outside_read_list_not_allowed() {
    // TS checkPathPermission has no default lists; the facade always adds cwd to read,
    // so the cwd sits outside the target dir.
    let f = fx();
    let t = f.root.join("t");
    let cwd = f.root.join("elsewhere");
    let c = with_perms(Default::default(), |p| {
        p.read = Some(s(&["/some/other/path"]));
    });
    let p = policy(&c, &cwd, &f.host);
    assert_ask(&read(&p, &t.join("file.txt"), &cwd));
}

#[test]
fn pu_18_empty_config_not_allowed() {
    let f = fx();
    let t = f.root.join("t");
    let p = policy(&Default::default(), &t, &f.host);
    assert_ask(&read(&p, Path::new("/any/path"), &t));
}

#[test]
#[cfg(unix)] // symlinks need admin or Developer Mode on Windows
fn tp_12_symlink_to_outside_not_allowed() {
    let f = fx();
    let allowed = f.root.join("allowed");
    let secret = f.host.home.join(".safesh-test-symlink-outside/secret.txt");
    write(&secret, "x");
    fs_err::create_dir_all(&allowed).unwrap();
    std::os::unix::fs::symlink(&secret, allowed.join("link.txt")).unwrap();
    let mut c = with_perms(Default::default(), |p| {
        p.read = Some(s(&[allowed.to_str().unwrap()]));
    });
    c.include_home_in_default_read = Some(false);
    let cwd = f.root.join("cwd");
    let p = policy(&c, &cwd, &f.host);
    assert_ask(&read(&p, &allowed.join("link.txt"), &cwd));
}

#[test]
#[cfg(unix)] // symlinks need admin or Developer Mode on Windows
fn tp_13_symlink_resolves_to_target() {
    let f = fx();
    let dir = f.root.join("dir");
    write(&dir.join("target.txt"), "x");
    std::os::unix::fs::symlink(dir.join("target.txt"), dir.join("link.txt")).unwrap();
    let c = with_perms(Default::default(), |p| {
        p.read = Some(s(&[dir.to_str().unwrap()]))
    });
    let p = policy(&c, &f.root.join("cwd"), &f.host);
    let d = read(&p, &dir.join("link.txt"), &f.root);
    assert_allow(&d, &dir.join("target.txt"));
}

#[test]
fn tp_14_nonexistent_file_in_allowed_dir() {
    let f = fx();
    let dir = f.root.join("dir");
    fs_err::create_dir_all(&dir).unwrap();
    let c = with_perms(Default::default(), |p| {
        p.read = Some(s(&[dir.to_str().unwrap()]))
    });
    let p = policy(&c, &f.root.join("cwd"), &f.host);
    assert_allow(
        &read(&p, &dir.join("newfile.txt"), &f.root),
        &dir.join("newfile.txt"),
    );
}

#[test]
fn tp_15_etc_passwd_not_allowed() {
    let f = fx();
    let c = with_perms(Default::default(), |p| p.read = Some(s(&["/tmp/allowed"])));
    let p = policy(&c, &f.root.join("cwd"), &f.host);
    assert_ask(&read(&p, Path::new("/etc/passwd"), &f.root));
}

#[test]
fn tp_16_traversal_not_allowed() {
    let f = fx();
    let dir = f.root.join("traversal");
    fs_err::create_dir_all(&dir).unwrap();
    let c = with_perms(Default::default(), |p| {
        p.read = Some(s(&[dir.to_str().unwrap()]))
    });
    let p = policy(&c, &f.root.join("cwd"), &f.host);
    let escape = dir.join("../../../etc/passwd");
    assert_ask(&read(&p, &escape, &f.root));
}

#[test]
fn tp_17_read_and_write_lists_are_separate() {
    let f = fx();
    let c = with_perms(Default::default(), |p| {
        p.read = Some(s(&["/custom/readable"]));
        p.write = Some(s(&["/custom/writable"]));
    });
    let cwd = f.root.join("cwd");
    let p = policy(&c, &cwd, &f.host);
    assert_ask(&read(&p, Path::new("/custom/writable/file.txt"), &cwd));
    assert_ask(&write_access(
        &p,
        Path::new("/custom/readable/file.txt"),
        &cwd,
    ));
}

#[test]
fn pd_11_project_dir_implicit_read_write() {
    let f = fx();
    let t = f.root.join("project");
    let file = t.join("src/file.ts");
    write(&file, "x");
    let c = with_perms(cfg(&t), |p| {
        p.read = Some(vec![]);
        p.write = Some(vec![]);
    });
    let p = policy(&c, &f.root.join("cwd"), &f.host);
    assert_allow(&read(&p, &file, &f.root), &file);
    assert_allow(&write_access(&p, &file, &f.root), &file);
}

#[test]
fn pd_12_outside_project_not_allowed() {
    let f = fx();
    let t = f.root.join("project");
    fs_err::create_dir_all(&t).unwrap();
    let outside = f.host.home.join(".safesh-test-projdir-outside/file.ts");
    write(&outside, "x");
    let mut c = with_perms(cfg(&t), |p| {
        p.read = Some(vec![]);
        p.write = Some(vec![]);
    });
    c.include_home_in_default_read = Some(false);
    let p = policy(&c, &t, &f.host);
    assert_ask(&read(&p, &outside, &t));
}

fn block_fx(block: Option<bool>) -> (Fx, std::path::PathBuf, std::path::PathBuf, Policy) {
    let f = fx();
    let t = f.root.join("project");
    let file = t.join("src/file.ts");
    write(&file, "x");
    let mut c = with_perms(cfg(&t), |p| {
        p.read = Some(vec![]);
        p.write = Some(vec![]);
    });
    c.block_project_dir_write = block;
    let p = policy(&c, &f.root.join("cwd"), &f.host);
    (f, t, file, p)
}

#[test]
fn pd_25_block_write_true() {
    let (f, _t, file, p) = block_fx(Some(true));
    assert_allow(&read(&p, &file, &f.root), &file);
    assert_blocked(&write_access(&p, &file, &f.root));
}

#[test]
fn pd_26_block_write_false() {
    let (f, _t, file, p) = block_fx(Some(false));
    assert_allow(&read(&p, &file, &f.root), &file);
    assert_allow(&write_access(&p, &file, &f.root), &file);
}

#[test]
fn pd_27_block_write_unset() {
    let (f, _t, file, p) = block_fx(None);
    assert_allow(&read(&p, &file, &f.root), &file);
    assert_allow(&write_access(&p, &file, &f.root), &file);
}

fn explicit_write_fx(deny: Option<&str>) -> (Fx, std::path::PathBuf, Policy) {
    let f = fx();
    let t = f.root.join("project");
    fs_err::create_dir_all(t.join("build")).unwrap();
    let mut c = with_perms(cfg(&t), |p| {
        p.write = Some(s(&[t.join("build").to_str().unwrap()]));
        if let Some(d) = deny {
            p.deny_write = Some(s(&[&t.join(d).to_string_lossy()]));
        }
    });
    c.block_project_dir_write = Some(true);
    let p = policy(&c, &t, &f.host);
    (f, t, p)
}

#[test]
fn pd_37_explicit_write_punches_through_block() {
    let (_f, t, p) = explicit_write_fx(None);
    assert_allow(
        &write_access(&p, &t.join("build/out.txt"), &t),
        &t.join("build/out.txt"),
    );
    assert_blocked(&write_access(&p, &t.join("src.txt"), &t));
    assert_allow(&read(&p, &t.join("src.txt"), &t), &t.join("src.txt"));
}

#[test]
fn pd_38_user_deny_beats_explicit_write() {
    let (_f, t, p) = explicit_write_fx(Some("build/secrets"));
    assert_denied(&write_access(&p, &t.join("build/secrets/key.pem"), &t));
}

#[test]
fn pd_21_worktree_roots_allow_top_checkout() {
    let f = fx_outside_repo();
    let r = &f.root;
    let top = r.join("workflow-engine");
    let wt = r.join("full-local");
    fs_err::create_dir_all(top.join(".git/worktrees/full-local")).unwrap();
    let doc = top.join("notes/oauth-tenant-tech.md");
    write(&doc, "x");
    let cwd = wt.join("notes");
    fs_err::create_dir_all(&cwd).unwrap();
    write(
        &wt.join(".git"),
        &format!(
            "gitdir: {}\n",
            top.join(".git/worktrees/full-local").display()
        ),
    );

    let loaded = load_session_config(&cwd, None, &f.host).unwrap();
    assert_eq!(loaded.config.project_dir.as_deref(), wt.to_str());
    assert_eq!(
        loaded.config.workspace_roots,
        Some(s(&[wt.to_str().unwrap(), top.to_str().unwrap()]))
    );
    let p = Policy::new(&loaded.config, &cwd, &f.host, &PolicyOptions::default()).unwrap();
    assert_allow(&p.check_path(&doc, &cwd, Access::Read), &doc);
}

#[test]
fn perm_13_existing_home_dot_dirs_are_writable() {
    // TS DEFAULT_CONFIG adds every existing `~/.dir` to write; the facade adds them at build time.
    let f = fx();
    let dot = f.host.home.join(".toolrc.d");
    std::fs::create_dir_all(&dot).unwrap();
    let cwd = f.root.join("elsewhere");
    let p = policy(&Default::default(), &cwd, &f.host);
    assert!(write_access(&p, &dot.join("x"), &cwd).is_allow());
    assert_ask(&write_access(&p, &f.host.home.join("plain/x"), &cwd));
}

#[test]
fn device_paths_need_no_grant() {
    let f = fx();
    let cwd = f.root.join("elsewhere");
    let p = policy(&Default::default(), &cwd, &f.host);
    for d in [
        "/dev/null",
        "/dev/stderr",
        "/dev/stdout",
        "/dev/fd/2",
        "/dev/tty",
    ] {
        assert!(read(&p, Path::new(d), &cwd).is_allow(), "read {d}");
        assert!(write_access(&p, Path::new(d), &cwd).is_allow(), "write {d}");
    }
    assert_ask(&write_access(&p, Path::new("/dev/disk0"), &cwd));
}

#[test]
fn policy_files_are_not_writable_through_the_shell() {
    // Session grants, project config and safesh state hold grants; writing them would let
    // an agent grant itself access.
    let f = fx();
    let proj = f.root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let p = policy(&cfg(&proj), &proj, &f.host);
    for target in [
        proj.join(".config/safesh/config.local.json"),
        proj.join(".config/safesh/config.json"),
        proj.join(".temp/safesh/session-s1.json"),
        f.host.state_dir.join("pending/pending-1-2.json"),
        f.host.home.join(".config/safesh/config.json"),
    ] {
        assert_denied(&write_access(&p, &target, &proj));
        if target.starts_with(&proj) {
            assert!(
                read(&p, &target, &proj).is_allow(),
                "read {}",
                target.display()
            );
        }
    }
    // Neighbors stay writable.
    for ok in [
        proj.join(".temp/other.txt"),
        proj.join(".config/tool.json"),
        proj.join("src/a.rs"),
    ] {
        assert!(write_access(&p, &ok, &proj).is_allow(), "{}", ok.display());
    }
}

#[test]
fn worktree_and_subdir_load_project_local_config() {
    let f = fx_outside_repo();
    let repo = f.root.join("repo");
    fs_err::create_dir_all(repo.join(".git/worktrees/feat")).unwrap();
    write(
        &repo.join(".config/safesh/config.local.json"),
        r#"{"allowedCommands":["projtool"]}"#,
    );
    let wt = repo.join(".worktrees/feat");
    let wt_sub = wt.join("sub");
    fs_err::create_dir_all(&wt_sub).unwrap();
    write(
        &wt.join(".git"),
        &format!("gitdir: {}\n", repo.join(".git/worktrees/feat").display()),
    );
    write(
        &wt_sub.join(".config/safesh/config.local.json"),
        r#"{"allowedCommands":["subdirtool"]}"#,
    );

    let loaded = load_session_config(&wt_sub, None, &f.host).unwrap();
    assert_eq!(loaded.project_dir, repo);
    let run = loaded
        .config
        .permissions
        .as_ref()
        .and_then(|p| p.run.as_ref())
        .unwrap();
    assert!(run.iter().any(|c| c == "projtool"), "{run:?}");
    assert!(run.iter().any(|c| c == "subdirtool"), "{run:?}");
}

#[test]
#[cfg(unix)] // symlinks need admin or Developer Mode on Windows
fn gap1_symlink_dotdot_escape_is_blocked() {
    let f = fx();
    let proj = f.root.join("proj");
    let proj_sub = proj.join("real_sub");
    let outside = f.root.join("outside");
    let outside_sub = outside.join("sub");
    fs_err::create_dir_all(&proj_sub).unwrap();
    fs_err::create_dir_all(&outside_sub).unwrap();
    write(&outside.join("victim.txt"), "keep");
    std::os::unix::fs::symlink(&outside_sub, proj.join("sublink")).unwrap();

    let p = policy(&cfg(&proj), &proj, &f.host);
    // Relative path with symlink before `..` must resolve to outside/victim.txt and ask.
    assert_ask(&write_access(&p, Path::new("sublink/../victim.txt"), &proj));
    // Logical symlink cwd (as after `cd sublink`) with `../victim.txt` must also ask.
    assert_ask(&write_access(
        &p,
        Path::new("../victim.txt"),
        &proj.join("sublink"),
    ));
    // Control: ordinary `..` inside a real project subdir stays allowed.
    assert_allow(
        &write_access(&p, Path::new("real_sub/../inside.txt"), &proj),
        &proj.join("inside.txt"),
    );
}

#[test]
#[cfg(unix)]
fn gap6_private_tmp_deny_write_and_protected_dirs_hold() {
    let f = fx();
    let outside = Path::new("/private/tmp/safesh-gap6-outside");
    let proj = Path::new("/private/tmp/safesh-gap6-proj");
    let c = with_perms(cfg(proj), |p| {
        p.deny_write = Some(s(&[outside.to_str().unwrap()]));
    });
    let p = policy(&c, proj, &f.host);

    // denyWrite spelled `/private/tmp/...` must deny both spellings.
    assert_denied(&write_access(&p, &outside.join("a"), proj));
    assert_denied(&write_access(
        &p,
        Path::new("/tmp/safesh-gap6-outside/a"),
        proj,
    ));

    // Protected safesh dirs under a `/private/tmp` project must stay denied.
    assert_denied(&write_access(
        &p,
        Path::new(".config/safesh/config.local.json"),
        proj,
    ));
    assert_denied(&write_access(
        &p,
        Path::new(".temp/safesh/session-s1.json"),
        proj,
    ));

    // Control: ordinary project file under `/private/tmp` stays writable.
    assert!(write_access(&p, Path::new("src/a.rs"), proj).is_allow());
}

#[test]
#[cfg(unix)] // symlinks need admin or Developer Mode on Windows
fn gap6_block_project_dir_write_on_symlinked_project() {
    let mut f = fx();
    let real_proj = f.root.join("project");
    let sym_proj = f.root.join("sym-project");
    fs_err::create_dir_all(real_proj.join("build")).unwrap();
    std::os::unix::fs::symlink(&real_proj, &sym_proj).unwrap();

    // Put `f.root` in default temp write dirs (like `/tmp`), so a missed `within_roots`
    // allows writes outright instead of returning `ProjectDirWriteBlocked`.
    f.host.tmpdir = Some(f.root.clone());
    let mut c = with_perms(cfg(&sym_proj), |p| {
        p.write = Some(s(&[sym_proj.join("build").to_str().unwrap()]));
    });
    c.block_project_dir_write = Some(true);
    let p = policy(&c, &sym_proj, &f.host);

    // Write inside symlinked project must be blocked with ProjectDirWriteBlocked.
    assert_blocked(&write_access(&p, Path::new("inside.txt"), &sym_proj));
    // Control: explicit write subpath and read stay allowed.
    assert!(write_access(&p, Path::new("build/out.txt"), &sym_proj).is_allow());
    assert!(read(&p, Path::new("inside.txt"), &sym_proj).is_allow());

    // Control: when blockProjectDirWrite is false, writing inside sym-project is allowed.
    let mut c_open = cfg(&sym_proj);
    c_open.block_project_dir_write = Some(false);
    let p_open = policy(&c_open, &sym_proj, &f.host);
    assert!(write_access(&p_open, Path::new("inside.txt"), &sym_proj).is_allow());
}

#[test]
fn gap8_literal_var_and_tilde_filenames_are_not_expanded() {
    let f = fx();
    let proj = f.root.join("proj");
    let outside = f.root.join("outside");
    fs_err::create_dir_all(&proj).unwrap();
    fs_err::create_dir_all(&outside).unwrap();
    fs_err::create_dir_all(f.host.home.join("okdir")).unwrap();

    let mut c = with_perms(cfg(&proj), |p| {
        p.write = Some(s(&["${WORKSPACE}/sub", "~/okdir"]));
    });
    c.workspace = Some(proj.to_string_lossy().into_owned());
    let p = policy(&c, &proj, &f.host);

    // Literal filenames like `$WORKSPACE`, `$CWD`, `$HOME`, `~` in `outside` must NOT expand
    // into allowed paths; they must resolve under `outside` and ask.
    for name in ["$WORKSPACE", "${WORKSPACE}", "$CWD", "$HOME", "~", "~/x"] {
        let d = write_access(&p, Path::new(name), &outside);
        assert_ask(&d);
        assert_eq!(
            d,
            safesh_policy::effect::Decision::Ask {
                resolved: outside.join(name),
                reason: safesh_policy::effect::Reason::NotAllowed,
            }
        );
    }

    // Control: config entries using `${WORKSPACE}` and `~` still expand, and project writes work.
    assert!(write_access(&p, &proj.join("sub/f.txt"), &proj).is_allow());
    assert!(write_access(&p, &f.host.home.join("okdir/f.txt"), &proj).is_allow());
    assert!(write_access(&p, Path::new("ok.txt"), &proj).is_allow());
}
