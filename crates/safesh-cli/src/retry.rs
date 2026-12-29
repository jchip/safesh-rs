//! `safesh retry` and `safesh retry-path`: apply the user's choice, then run the cached script.

use std::path::{Path, PathBuf};

use safesh_policy::config::{add_commands_to_config, add_paths_to_config, save_to_global_json};
use safesh_policy::host::HostEnv;
use safesh_policy::project::{FindProjectRootOptions, find_project_root};
use safesh_policy::state::pending::{
    PathOperation, PendingKind, delete_pending, read_pending_command, read_pending_path,
};
use safesh_policy::state::session::{add_session_commands, add_session_paths};

use crate::context::Context;
use crate::{cache, command_args, execute, fail};

/// Where a grant lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Once,
    Session,
    Project,
    Global,
}

/// Runs the cached script in `cwd` with `extra` grants applied for this run only.
fn rerun(
    host: HostEnv,
    cwd: &Path,
    session: Option<&str>,
    script_id: &str,
    background: bool,
    grant: impl FnOnce(&mut safesh_policy::config::Config),
) -> u8 {
    crate::trace::set_context(Some(script_id), session, Some(cwd));
    let script = match cache::load(&host, script_id) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    if let Err(e) = std::env::set_current_dir(cwd) {
        return fail(&format!("{}: {e}", cwd.display()));
    }
    let ctx = match Context::load_granted(host, cwd, session, grant) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    execute(
        ctx,
        command_args(script),
        Some(script_id.to_string()),
        background,
        false,
    )
}

/// Saves a command grant for `scope`. Returns the scope used: a session grant without a
/// session id becomes once.
pub fn save_command_grant(
    host: &HostEnv,
    commands: &[String],
    project: &Path,
    session: Option<&str>,
    scope: Scope,
) -> Result<Scope, String> {
    match (scope, session) {
        (Scope::Project, _) => {
            add_commands_to_config(commands, project).map_err(|e| e.to_string())?;
        }
        (Scope::Global, _) => save_to_global_json(host, commands).map_err(|e| e.to_string())?,
        (Scope::Session, Some(sid)) => {
            add_session_commands(host, commands, Some(project), sid).map_err(|e| e.to_string())?;
        }
        (Scope::Session, None) => {
            eprintln!("safesh: no session id; allowing once instead");
            return Ok(Scope::Once);
        }
        (Scope::Once, _) => {}
    }
    Ok(scope)
}

/// Path version of [`save_command_grant`]. Paths have no global scope; it is saved as once.
pub fn save_path_grant(
    host: &HostEnv,
    read: &[String],
    write: &[String],
    project: &Path,
    session: Option<&str>,
    scope: Scope,
) -> Result<Scope, String> {
    match (scope, session) {
        (Scope::Project, _) => {
            add_paths_to_config(read, write, project).map_err(|e| e.to_string())?;
        }
        (Scope::Session, Some(sid)) => {
            add_session_paths(host, read, write, Some(project), sid).map_err(|e| e.to_string())?;
        }
        (Scope::Session, None) => {
            eprintln!("safesh: no session id; allowing once instead");
            return Ok(Scope::Once);
        }
        (Scope::Global | Scope::Once, _) => return Ok(Scope::Once),
    }
    Ok(scope)
}

pub fn retry(id: &str, choice: &str) -> u8 {
    let host = HostEnv::from_process();
    let Some(p) = read_pending_command(&host, id) else {
        return fail(&format!("no pending approval {id}; it may have expired"));
    };
    let scope = match choice {
        "1" => Scope::Once,
        "2" => Scope::Session,
        "3" => Scope::Project,
        "4" => Scope::Global,
        "5" => {
            eprintln!("[safesh] Command denied by user.");
            delete_pending(&host, id, PendingKind::Command);
            return 0;
        }
        _ => return fail("--choice must be 1-5"),
    };
    let cwd = PathBuf::from(&p.cwd);
    let project = p
        .project_dir
        .as_ref()
        .map_or_else(|| cwd.clone(), PathBuf::from);
    let session = p.session_id.as_deref();
    let saved = save_command_grant(&host, &p.commands, &project, session, scope);
    if let Err(e) = saved {
        return fail(&e);
    }
    delete_pending(&host, id, PendingKind::Command);
    let (commands, argvs) = (p.commands.clone(), p.argvs.clone());
    rerun(
        host,
        &cwd,
        session,
        &p.script_hash,
        p.run_in_background == Some(true),
        // Every scope also grants for this run, so the rerun can't block on the same command.
        move |c| {
            let run = c
                .permissions
                .get_or_insert_with(Default::default)
                .run
                .get_or_insert_with(Vec::new);
            run.extend(commands);
            c.once_argvs.extend(argvs);
        },
    )
}

/// Parsed `--choice` for retry-path: `<r|w|rw><1|2|3>[d]`.
#[derive(Debug, PartialEq, Eq)]
struct PathChoice {
    read: bool,
    write: bool,
    scope: Scope,
    dir: bool,
}

fn parse_path_choice(choice: &str) -> Option<PathChoice> {
    let (rw, rest) = if let Some(r) = choice.strip_prefix("rw") {
        ((true, true), r)
    } else if let Some(r) = choice.strip_prefix('r') {
        ((true, false), r)
    } else if let Some(r) = choice.strip_prefix('w') {
        ((false, true), r)
    } else {
        return None;
    };
    let (scope, rest) = match rest.split_at_checked(1)? {
        ("1", r) => (Scope::Once, r),
        ("2", r) => (Scope::Session, r),
        ("3", r) => (Scope::Project, r),
        _ => return None,
    };
    let dir = match rest {
        "" => false,
        "d" => true,
        _ => return None,
    };
    Some(PathChoice {
        read: rw.0,
        write: rw.1,
        scope,
        dir,
    })
}

pub fn retry_path(id: &str, choice: &str) -> u8 {
    retry_path_with(HostEnv::from_process(), id, choice)
}

fn retry_path_with(host: HostEnv, id: &str, choice: &str) -> u8 {
    let Some(p) = read_pending_path(&host, id) else {
        return fail(&format!(
            "no pending path approval {id}; it may have expired"
        ));
    };
    if choice == "5" || choice == "deny" {
        eprintln!("[safesh] Path access denied by user.");
        delete_pending(&host, id, PendingKind::Path);
        return 0;
    }
    let Some(c) = parse_path_choice(choice) else {
        return fail("--choice must look like r1, w2, rw3, w2d, or 5 to deny");
    };
    let path = PathBuf::from(&p.path);
    let target = if c.dir {
        if path.is_dir() {
            path
        } else {
            path.parent()
                .map_or_else(|| path.clone(), Path::to_path_buf)
        }
    } else {
        path
    };
    let target = target.to_string_lossy().into_owned();
    let read: Vec<String> = if c.read || p.operation == PathOperation::Read && !c.write {
        vec![target.clone()]
    } else {
        Vec::new()
    };
    let write: Vec<String> = if c.write { vec![target] } else { Vec::new() };
    let cwd = PathBuf::from(&p.cwd);
    let project = find_project_root(&cwd, FindProjectRootOptions::default(), &host);
    let session = p.session_id.as_deref();
    let saved = save_path_grant(&host, &read, &write, &project, session, c.scope);
    if let Err(e) = saved {
        return fail(&e);
    }
    delete_pending(&host, id, PendingKind::Path);
    rerun(
        host,
        &cwd,
        session,
        &p.script_hash,
        p.run_in_background == Some(true),
        move |cfg| {
            let perms = cfg.permissions.get_or_insert_with(Default::default);
            perms.read.get_or_insert_with(Vec::new).extend(read);
            perms.write.get_or_insert_with(Vec::new).extend(write);
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_choices() {
        let c = parse_path_choice("rw3d").unwrap();
        assert!(c.read && c.write && c.dir && c.scope == Scope::Project);
        let c = parse_path_choice("w2").unwrap();
        assert!(!c.read && c.write && !c.dir && c.scope == Scope::Session);
        assert!(parse_path_choice("x1").is_none());
        assert!(parse_path_choice("r4").is_none());
        assert!(parse_path_choice("r1x").is_none());
    }

    #[test]
    fn retry_path_deletes_pending_on_allow() {
        use safesh_policy::state::pending::{PendingPathRequest, write_pending_path};

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut host = HostEnv::from_process();
        host.home = dir.path().join("home");
        host.tmpdir = Some(dir.path().join("tmp"));
        host.state_dir = dir.path().join("state");
        let pending = PendingPathRequest {
            id: "path-del-1".into(),
            path: dir.path().join("out.txt").to_string_lossy().into_owned(),
            operation: PathOperation::Write,
            cwd: cwd.to_string_lossy().into_owned(),
            script_hash: "missing-script".into(),
            run_in_background: None,
            session_id: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
        };
        write_pending_path(&host, &pending).unwrap();
        assert!(read_pending_path(&host, "path-del-1").is_some());

        // Script is not in cache so rerun returns non-zero before touching process cwd,
        // after retry_path_with has deleted the pending entry.
        let code = retry_path_with(host.clone(), "path-del-1", "w1");
        assert_ne!(code, 0);
        assert!(read_pending_path(&host, "path-del-1").is_none());
    }
}
