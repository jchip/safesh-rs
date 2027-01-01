//! Runtime gate: turns policy problems into pending files and user-facing messages.
//!
//! A block the user can approve is asked through the approval channels first. An approved
//! block is granted for the rest of this run, and the run goes on.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use safesh_exec::{Access, ExecRequest, Gate};
use safesh_policy::effect::{Decision, Reason};
use safesh_policy::policy::Problem;
use safesh_policy::spec::is_destructive;
use safesh_policy::state::pending::{
    PathOperation, PendingCommand, PendingKind, PendingPathRequest, delete_pending,
    generate_pending_id, write_pending_command, write_pending_path,
};

use crate::approval::once::OnceGrant;
use crate::approval::{self, Choice, Request};
use crate::context::Context;
use crate::evaluate::{exec_problems, is_ask};
use crate::retry::{Scope, save_command_grant, save_path_grant};
use crate::{messages, trace};
use serde_json::json;

pub struct PolicyGate {
    /// Replaced when the user approves a block at runtime.
    ctx: RwLock<Arc<Context>>,
    /// Cached script this run executes. Without it there is nothing to retry.
    script_id: Option<String>,
    run_in_background: bool,
    /// Set once the foreground script has ended and the process is tearing down.
    shutting_down: AtomicBool,
}

/// A stop the gate hands back: the message, and the prompt to show if the user can approve it.
struct Block {
    message: String,
    ask: Option<Box<Ask>>,
}

impl Block {
    fn text(message: String) -> Self {
        Self { message, ask: None }
    }
}

struct Ask {
    pending_id: String,
    kind: PendingKind,
    request: Request,
    destructive: bool,
    /// See `PendingCommand::argvs`.
    argvs: Vec<Vec<String>>,
}

/// Most prompts for one exec or open. An exec can need a command grant, then a path grant.
const MAX_ASKS: usize = 3;

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl PolicyGate {
    pub fn new(ctx: Context, script_id: Option<String>, run_in_background: bool) -> Self {
        Self {
            ctx: RwLock::new(Arc::new(ctx)),
            script_id,
            run_in_background,
            shutting_down: AtomicBool::new(false),
        }
    }

    /// Marks the run as exiting so detached background threads cannot prompt, write pending
    /// files, log denials, or execute anything after the foreground script ends.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    fn park_if_shutting_down(&self) {
        while self.shutting_down.load(Ordering::Acquire) {
            std::thread::park();
        }
    }

    fn ctx(&self) -> Arc<Context> {
        Arc::clone(&self.ctx.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn block_command(
        &self,
        commands: &[String],
        argv: &[String],
        cwd: &Path,
        reasons: &[String],
        argvs: Vec<Vec<String>>,
    ) -> Block {
        let Some(script) = &self.script_id else {
            return Block::text(messages::denied(&commands.join(", "), reasons));
        };
        let ctx = self.ctx();
        let pending = PendingCommand {
            id: generate_pending_id(),
            script_hash: script.clone(),
            commands: commands.to_vec(),
            argvs: argvs.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
            project_dir: Some(ctx.project_dir.to_string_lossy().into_owned()),
            timeout: None,
            run_in_background: self.run_in_background.then_some(true),
            session_id: ctx.session_id.clone(),
            created_at: now_iso(),
        };
        match write_pending_command(&ctx.host, &pending) {
            Ok(()) => Block {
                message: messages::blocked(commands, &pending.id, reasons),
                ask: Some(Box::new(Ask {
                    pending_id: pending.id,
                    kind: PendingKind::Command,
                    request: Request::Command {
                        commands: commands.to_vec(),
                        command: Some(argv.join(" ")),
                    },
                    destructive: is_destructive(argv),
                    argvs,
                })),
            },
            Err(e) => Block::text(messages::denied(
                &commands.join(", "),
                &[format!("cannot save pending approval: {e}")],
            )),
        }
    }

    fn block_path(
        &self,
        path: &Path,
        access: Access,
        cwd: &Path,
        argv: Option<&[String]>,
    ) -> Block {
        let Some(script) = &self.script_id else {
            return Block::text(messages::denied(
                &path.to_string_lossy(),
                &["path is outside the allowed lists".into()],
            ));
        };
        let ctx = self.ctx();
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
            session_id: ctx.session_id.clone(),
            created_at: now_iso(),
        };
        match write_pending_path(&ctx.host, &pending) {
            Ok(()) => Block {
                message: messages::path_blocked(
                    &pending.path,
                    access == Access::Write,
                    path.is_dir(),
                    &pending.id,
                ),
                ask: Some(Box::new(Ask {
                    pending_id: pending.id.clone(),
                    kind: PendingKind::Path,
                    request: Request::Path {
                        path: pending.path,
                        op: pending.operation,
                        command: argv.map(|a| a.join(" ")),
                    },
                    destructive: argv.is_some_and(is_destructive),
                    argvs: Vec::new(),
                })),
            },
            Err(e) => Block::text(messages::denied(
                &pending.path,
                &[format!("cannot save pending approval: {e}")],
            )),
        }
    }

    /// Runs `decide`. When it blocks with something the user can approve, asks the user, and
    /// on an allow grants it for this run and decides again.
    fn resolve(&self, decide: impl Fn() -> Result<(), Block>) -> Result<(), String> {
        let mut last: Option<Request> = None;
        for _ in 0..=MAX_ASKS {
            let block = match decide() {
                Ok(()) => return Ok(()),
                Err(b) => b,
            };
            // The same request again means the grant did not take; asking again would loop.
            let Some(ask) = block.ask.filter(|a| last.as_ref() != Some(&a.request)) else {
                return Err(block.message);
            };
            let Some(choice) = self.ask_user(&ask) else {
                return Err(block.message);
            };
            self.answered(&ask, choice)?;
            last = Some(ask.request);
        }
        Err(messages::denied(
            "this command",
            &["too many prompts".into()],
        ))
    }

    fn ask_user(&self, ask: &Ask) -> Option<Choice> {
        let ctx = self.ctx();
        let wait = ctx.approval.runtime_timeout;
        if wait.is_zero() {
            return None;
        }
        let env = approval::Env::from_process(&ctx.host.state_dir);
        let (tmux, pane) = approval::tmux_place(&env);
        let prompt = approval::Prompt {
            id: ask.pending_id.clone(),
            cwd: ctx.base_cwd.to_string_lossy().into_owned(),
            request: ask.request.clone(),
            tmux,
            session: ctx.session_id.clone(),
            pane,
            destructive: ask.destructive,
        };
        let timing = approval::Timing {
            show: wait,
            give_up_at: Instant::now() + wait,
        };
        trace::event(
            "approval.start",
            json!({
                "pending": ask.pending_id,
                "channels": ctx.approval.channels,
                "show_sec": wait.as_secs(),
                "runtime": true,
            }),
        );
        let choice = approval::ask_user(
            &ctx.approval.channels,
            &env,
            &prompt,
            timing,
            &ctx.approval.sound,
            &AtomicBool::new(false),
        );
        trace::event(
            "approval.end",
            approval::end_fields(&ask.pending_id, &ask.request, choice),
        );
        choice
    }

    /// Applies the user's answer: saves the grant at its scope and adds it to this run.
    fn answered(&self, ask: &Ask, choice: Choice) -> Result<(), String> {
        let ctx = self.ctx();
        let host = &ctx.host;
        delete_pending(host, &ask.pending_id, ask.kind);
        let what = match &ask.request {
            Request::Command { commands, .. } => commands.join(", "),
            Request::Path { path, .. } => path.clone(),
            Request::Tool { .. } => unreachable!("safesh never asks about a tool call"),
        };
        let scope = match choice {
            Choice::Deny => return Err(format!("[SAFESH] DENIED by the user: {what}")),
            Choice::Once => Scope::Once,
            Choice::Project => Scope::Project,
            Choice::Session => Scope::Session,
            Choice::Global => Scope::Global,
        };
        let session = ctx.session_id.as_deref();
        let mut grant = OnceGrant {
            argvs: ask.argvs.clone(),
            ..OnceGrant::default()
        };
        let saved = match &ask.request {
            Request::Command { commands, .. } => {
                grant.commands.clone_from(commands);
                save_command_grant(host, commands, &ctx.project_dir, session, scope)
            }
            Request::Path { path, op, .. } => {
                let paths = vec![path.clone()];
                if *op == PathOperation::Read {
                    grant.read = paths;
                } else {
                    grant.write = paths;
                }
                let (r, w) = (&grant.read, &grant.write);
                save_path_grant(host, r, w, &ctx.project_dir, session, scope)
            }
            Request::Tool { .. } => unreachable!("safesh never asks about a tool call"),
        };
        saved.map_err(|e| messages::denied(&what, &[e]))?;
        {
            let mut guard = self.ctx.write().unwrap_or_else(PoisonError::into_inner);
            let next = guard
                .with_grant(grant)
                .map_err(|e| messages::denied(&what, &[e]))?;
            *guard = Arc::new(next);
        }
        trace::step("approved, going on");
        Ok(())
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
                Reason::DangerousDelete => messages::DANGEROUS_DELETE,
                Reason::DeleteOutside => messages::DELETE_OUTSIDE,
            }
            .to_string(),
        ),
        _ => None,
    }
}

impl PolicyGate {
    fn decide_exec(&self, req: &ExecRequest<'_>) -> Result<(), Block> {
        let program: PathBuf = if req.program.is_absolute() {
            req.program.to_path_buf()
        } else {
            req.cwd.join(req.program)
        };
        let found = exec_problems(&self.ctx(), &req.argv, Some(&program), req.cwd);
        let has_ask = found.iter().any(is_ask);
        let problems: Vec<Problem> = found.into_iter().map(|(_, p)| p).collect();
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
            return Err(Block::text(messages::denied(
                &what,
                &why.into_iter().collect::<Vec<_>>(),
            )));
        }
        // Only path problems: offer a path grant, as TS did for sandbox path errors. With more
        // than one, ask for the first; the next check asks for the next. A command grant can't
        // clear a path problem, so asking for the command would block again on every retry.
        if let Some(Problem::Path { path, access, .. }) = problems.first()
            && problems.iter().all(|p| matches!(p, Problem::Path { .. }))
        {
            return Err(self.block_path(path, *access, req.cwd, Some(&req.argv)));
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
        let asked = if has_ask {
            vec![req.argv.clone()]
        } else {
            Vec::new()
        };
        Err(self.block_command(&commands, &req.argv, req.cwd, &reasons, asked))
    }

    fn decide_open(&self, path: &Path, access: Access) -> Result<(), Block> {
        let cwd = path.parent().unwrap_or(path);
        let ctx = self.ctx();
        match ctx.policy.check_path(path, cwd, access) {
            Decision::Allow { .. } => Ok(()),
            Decision::Ask { resolved, .. } => {
                Err(self.block_path(&resolved, access, &ctx.base_cwd, None))
            }
            d @ Decision::Deny { .. } => Err(Block::text(messages::denied(
                &path.to_string_lossy(),
                &reason_text(&d).into_iter().collect::<Vec<_>>(),
            ))),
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
        self.park_if_shutting_down();
        let argv = trace::preview(&req.argv.join(" "));
        let r = self.resolve(|| self.decide_exec(req));
        self.park_if_shutting_down();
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
        self.ctx().policy.is_agent_script(program, cwd)
    }

    fn spawned(&self, pid: i32) {
        trace::child(pid);
    }

    fn check_open(&self, path: &Path, access: Access) -> Result<(), String> {
        self.park_if_shutting_down();
        let r = self.resolve(|| self.decide_open(path, access));
        self.park_if_shutting_down();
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
        let gate = PolicyGate::new(ctx, Some("script-1".into()), false);
        let err = gate
            .decide_open(&target, Access::Write)
            .unwrap_err()
            .message;
        assert!(err.contains("retry-path"), "{err}");

        let id = err
            .split("--id=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .expect("pending id in error message");
        let pending = read_pending_path(&host, id).unwrap();
        assert_eq!(PathBuf::from(pending.cwd), project);
    }

    #[test]
    fn exec_with_two_blocked_paths_asks_for_a_path() {
        // Next to the test binary: a delete under the system temp dir is allowed.
        let exe = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let project = dir.path().join("project");
        // Git data in the project: a delete there asks.
        let a = project.join(".git").join("a");
        let b = project.join(".git").join("b");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut host = HostEnv::from_process();
        host.home = dir.path().join("home");
        host.tmpdir = Some(dir.path().join("tmp"));
        host.state_dir = dir.path().join("state");
        // Not `/bin/rm`: on Windows that is not an absolute path.
        let rm = dir.path().join("rm");
        std::fs::write(&rm, "").unwrap();
        let ctx = Context::load_granted(host, &project, None, |c| {
            c.permissions
                .get_or_insert_with(Default::default)
                .run
                .get_or_insert_with(Vec::new)
                .push(rm.to_string_lossy().into_owned());
        })
        .unwrap();
        let gate = PolicyGate::new(ctx, Some("script-1".into()), false);
        let argv: Vec<String> = ["rm", "-rf", &a.to_string_lossy(), &b.to_string_lossy()]
            .iter()
            .map(ToString::to_string)
            .collect();
        let req = ExecRequest {
            program: &rm,
            argv,
            cwd: &project,
        };
        // A command grant can't clear a path problem, so `retry` would block again forever.
        let err = gate.decide_exec(&req).unwrap_err().message;
        assert!(err.contains("retry-path"), "{err}");
        assert!(err.contains(&*a.to_string_lossy()), "{err}");
    }

    #[test]
    fn concurrent_once_grants_do_not_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut host = HostEnv::from_process();
        host.home = dir.path().join("home");
        host.tmpdir = Some(dir.path().join("tmp"));
        host.state_dir = dir.path().join("state");
        let ctx = Context::load_with(host, &project, None).unwrap();
        let gate = Arc::new(PolicyGate::new(ctx, Some("script-1".into()), false));

        let n = 8usize;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let mut tools = Vec::with_capacity(n);
        for i in 0..n {
            let p = dir.path().join(format!("tool-{i}"));
            std::fs::write(&p, "").unwrap();
            tools.push(p);
        }

        let handles: Vec<_> = tools
            .iter()
            .enumerate()
            .map(|(i, tool)| {
                let gate = Arc::clone(&gate);
                let barrier = Arc::clone(&barrier);
                let name = tool.to_string_lossy().into_owned();
                std::thread::spawn(move || {
                    let ask = Ask {
                        pending_id: format!("p-{i}"),
                        kind: PendingKind::Command,
                        request: Request::Command {
                            commands: vec![name.clone()],
                            command: Some(name),
                        },
                        destructive: false,
                        argvs: Vec::new(),
                    };
                    barrier.wait();
                    gate.answered(&ask, Choice::Once).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        for tool in &tools {
            let name = tool.to_string_lossy().into_owned();
            let req = ExecRequest {
                program: tool,
                argv: vec![name],
                cwd: &project,
            };
            assert!(
                gate.decide_exec(&req).is_ok(),
                "once-grant lost for {}",
                tool.display()
            );
        }
    }
}
