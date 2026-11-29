//! Runtime gate: turns policy problems into pending files and user-facing messages.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use safesh_exec::{Access, ExecRequest, Gate};
use safesh_policy::effect::{Decision, Reason};
use safesh_policy::policy::Problem;
use safesh_policy::state::pending::{
    PathOperation, PendingCommand, PendingPathRequest, generate_pending_id, write_pending_command,
    write_pending_path,
};

use crate::context::Context;
use crate::{messages, trace};
use serde_json::json;

pub struct PolicyGate {
    pub ctx: Arc<Context>,
    /// Cached script this run executes. Without it there is nothing to retry.
    pub script_id: Option<String>,
    pub run_in_background: bool,
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl PolicyGate {
    fn block_command(&self, commands: &[String], cwd: &Path, reasons: &[String]) -> String {
        let Some(script) = &self.script_id else {
            return messages::denied(&commands.join(", "), reasons);
        };
        let pending = PendingCommand {
            id: generate_pending_id(),
            script_hash: script.clone(),
            commands: commands.to_vec(),
            cwd: cwd.to_string_lossy().into_owned(),
            project_dir: Some(self.ctx.project_dir.to_string_lossy().into_owned()),
            timeout: None,
            run_in_background: self.run_in_background.then_some(true),
            session_id: self.ctx.session_id.clone(),
            created_at: now_iso(),
        };
        match write_pending_command(&self.ctx.host, &pending) {
            Ok(()) => messages::blocked(commands, &pending.id, reasons),
            Err(e) => messages::denied(
                &commands.join(", "),
                &[format!("cannot save pending approval: {e}")],
            ),
        }
    }

    fn block_path(&self, path: &Path, access: Access, cwd: &Path) -> String {
        let Some(script) = &self.script_id else {
            return messages::denied(
                &path.to_string_lossy(),
                &["path is outside the allowed lists".into()],
            );
        };
        let pending = PendingPathRequest {
            id: generate_pending_id(),
            path: path.to_string_lossy().into_owned(),
            operation: match access {
                Access::Read => PathOperation::Read,
                Access::Write => PathOperation::Write,
            },
            cwd: cwd.to_string_lossy().into_owned(),
            script_hash: script.clone(),
            run_in_background: self.run_in_background.then_some(true),
            session_id: self.ctx.session_id.clone(),
            created_at: now_iso(),
        };
        match write_pending_path(&self.ctx.host, &pending) {
            Ok(()) => messages::path_blocked(
                &pending.path,
                access == Access::Write,
                path.is_dir(),
                &pending.id,
            ),
            Err(e) => messages::denied(
                &pending.path,
                &[format!("cannot save pending approval: {e}")],
            ),
        }
    }
}

fn reason_text(decision: &Decision) -> Option<String> {
    match decision {
        Decision::Deny { reason, .. } => Some(
            match reason {
                Reason::Denied => "on a deny list",
                Reason::NotFound => "not found",
                Reason::ProjectDirWriteBlocked => "project dir writes are blocked",
                Reason::NotAllowed => "not allowed",
            }
            .to_string(),
        ),
        _ => None,
    }
}

impl PolicyGate {
    fn decide_exec(&self, req: &ExecRequest<'_>) -> Result<(), String> {
        let program: PathBuf = if req.program.is_absolute() {
            req.program.to_path_buf()
        } else {
            req.cwd.join(req.program)
        };
        let problems = self
            .ctx
            .policy
            .check_exec(&req.argv, Some(&program), req.cwd);
        if problems.is_empty() {
            return Ok(());
        }
        let argv0 = req.argv.first().cloned().unwrap_or_default();
        if let Some(hard) = problems.iter().find(|p| p.is_hard()) {
            let (what, why) = match hard {
                Problem::Run { command, decision } => (command.clone(), reason_text(decision)),
                Problem::Path { path, decision, .. } => {
                    (path.to_string_lossy().into_owned(), reason_text(decision))
                }
                Problem::Rule { .. } => (argv0, Some("denied by a rule".into())),
                Problem::Ask(r) => (argv0, Some(r.clone())),
            };
            return Err(messages::denied(
                &what,
                &why.into_iter().collect::<Vec<_>>(),
            ));
        }
        // Only path problems: offer a path grant, as TS did for sandbox path errors.
        if let [Problem::Path { path, access, .. }] = problems.as_slice() {
            return Err(self.block_path(path, *access, req.cwd));
        }
        let mut commands = Vec::new();
        let mut reasons = Vec::new();
        for p in &problems {
            match p {
                Problem::Run { command, .. } => commands.push(command.clone()),
                Problem::Path { path, access, .. } => reasons.push(format!(
                    "{} {}",
                    if *access == Access::Write {
                        "writes"
                    } else {
                        "reads"
                    },
                    path.display()
                )),
                Problem::Rule { .. } => reasons.push("matches an ask rule".into()),
                Problem::Ask(r) => reasons.push(r.clone()),
            }
        }
        if commands.is_empty() {
            commands.push(argv0);
        }
        Err(self.block_command(&commands, req.cwd, &reasons))
    }

    fn decide_open(&self, path: &Path, access: Access) -> Result<(), String> {
        let cwd = path.parent().unwrap_or(path);
        match self.ctx.policy.check_path(path, cwd, access) {
            Decision::Allow { .. } => Ok(()),
            Decision::Ask { resolved, .. } => {
                Err(self.block_path(&resolved, access, &self.ctx.base_cwd))
            }
            d @ Decision::Deny { .. } => Err(messages::denied(
                &path.to_string_lossy(),
                &reason_text(&d).into_iter().collect::<Vec<_>>(),
            )),
        }
    }
}

/// A denial ends the run right after the gate returns (see `safesh_exec::abort`), so it is
/// logged as the end of the run here.
fn trace_denial(ev: &str, fields: serde_json::Value, message: &str) {
    let mut fields = fields;
    fields["message"] = trace::preview(message).into();
    trace::event(ev, fields);
    trace::end(safesh_exec::DENIED_STATUS);
}

impl Gate for PolicyGate {
    fn check_exec(&self, req: &ExecRequest<'_>) -> Result<(), String> {
        let argv = trace::preview(&req.argv.join(" "));
        let r = self.decide_exec(req);
        match &r {
            Ok(()) => {
                trace::event("exec", json!({ "argv": argv }));
                trace::step(format!("exec {argv}"));
            }
            Err(m) => trace_denial("exec.blocked", json!({ "argv": argv }), m),
        }
        r
    }

    fn runs_in_engine(&self, program: &Path, cwd: &Path) -> bool {
        self.ctx.policy.is_agent_script(program, cwd)
    }

    fn spawned(&self, pid: i32) {
        trace::child(pid);
    }

    fn check_open(&self, path: &Path, access: Access) -> Result<(), String> {
        let r = self.decide_open(path, access);
        if let Err(m) = &r {
            let fields = json!({ "path": path, "access": format!("{access:?}").to_lowercase() });
            trace_denial("open.blocked", fields, m);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use safesh_policy::host::HostEnv;
    use safesh_policy::state::pending::read_pending_path;

    #[test]
    fn decide_open_records_base_cwd_in_pending_path() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        // Not in the system temp dir, where writes are allowed by default (`/tmp` on Linux,
        // `%TEMP%` on Windows). Next to the test binary is in this repo, but the project isn't,
        // so the repo is not a workspace root.
        let exe = std::env::current_exe().unwrap();
        let outside_dir = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let outside = outside_dir.path().join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("secret.txt");
        let mut host = HostEnv::from_process();
        host.home = dir.path().join("home");
        host.tmpdir = Some(dir.path().join("tmp"));
        host.state_dir = dir.path().join("state");
        let ctx = Context::load_with(host.clone(), &project, None).unwrap();
        let gate = PolicyGate {
            ctx: Arc::new(ctx),
            script_id: Some("script-1".into()),
            run_in_background: false,
        };
        let err = gate.decide_open(&target, Access::Write).unwrap_err();
        assert!(err.contains("retry-path"), "{err}");

        let id = err
            .split("--id=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .expect("pending id in error message");
        let pending = read_pending_path(&host, id).unwrap();
        assert_eq!(PathBuf::from(pending.cwd), project);
    }
}
