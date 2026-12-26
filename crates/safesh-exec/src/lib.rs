//! brush-core embedding: runs a script with a policy gate on every exec and file open.
//!
//! Nested `bash`, `sh` and `dash` are re-routed to `safesh shell`, so their commands hit the gate too.
//! So are `#!` shell scripts the agent can write, such as `./build.sh` in the project.
//! A denial prints the gate's message and stops the whole run with status 126.

mod args;
#[cfg(unix)]
mod builtin_kill;
mod builtin_timeout;
mod builtin_wait;
mod shebang;

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::extensions::{DefaultProcessLauncher, ProcessLauncher, ShellExtensionsImpl};
use brush_core::processes::{ChildProcess, LaunchRequest};
use safesh_policy::spec::{self, Takeover};

pub use args::{ShellArgs, parse_bash_args};
pub use safesh_policy::effect::Access;

/// Exit status for a run stopped by policy.
pub const DENIED_STATUS: u8 = 126;

/// One exec the shell is about to start.
#[derive(Debug, Clone)]
pub struct ExecRequest<'a> {
    /// Program as resolved by the shell; may be relative to `cwd`.
    pub program: &'a Path,
    /// `argv[0]` as the process will see it, then the arguments.
    pub argv: Vec<String>,
    pub cwd: &'a Path,
}

/// Decides execs and opens. On a denial it returns the text to show the user; it is responsible
/// for any side effects such as writing a pending file.
pub trait Gate: Send + Sync {
    fn check_exec(&self, req: &ExecRequest<'_>) -> Result<(), String>;
    /// `path` is absolute.
    fn check_open(&self, path: &Path, access: Access) -> Result<(), String>;
    /// Whether `program` (absolute) is a script the engine must run itself when its `#!` names
    /// a shell, instead of letting the kernel start that shell outside the gate.
    fn runs_in_engine(&self, program: &Path, cwd: &Path) -> bool;
    /// Called with the pid of each child right after it starts.
    fn spawned(&self, _pid: i32) {}
}

/// Settings shared by every launch in one run.
#[derive(Clone)]
struct Ctx {
    gate: Arc<dyn Gate>,
    self_exe: PathBuf,
    /// Env vars passed to nested shells so they rebuild the same policy.
    nested_env: Vec<(String, String)>,
    window: bool,
}

/// `Default` is required by brush. A launcher without a context denies everything.
#[derive(Clone, Default)]
struct PolicyLauncher {
    ctx: Option<Arc<Ctx>>,
}

type Extensions = ShellExtensionsImpl<
    brush_core::extensions::DefaultErrorFormatter,
    PolicyLauncher,
    brush_core::extensions::DefaultTaskSpawner,
>;

impl PolicyLauncher {
    fn ctx(&self) -> Result<&Ctx, io::Error> {
        self.ctx
            .as_deref()
            .ok_or_else(|| abort("[SAFESH] BLOCKED: no policy loaded"))
    }

    fn check_exec(&self, req: &LaunchRequest) -> Result<(), io::Error> {
        let ctx = self.ctx()?;
        let mut argv = Vec::with_capacity(req.args.len() + 1);
        argv.push(req.argv0.clone());
        argv.extend(req.args.iter().cloned());
        let exec = ExecRequest {
            program: &req.program,
            argv,
            cwd: &req.working_dir,
        };
        ctx.gate.check_exec(&exec).map_err(|m| abort(&m))
    }

    /// Re-route nested shells, and agent scripts whose `#!` names a shell, to `safesh shell`,
    /// keeping their arguments. A direct `safesh` exec keeps its arguments. Both get the run's
    /// context env over whatever the script set.
    fn reroute_shell(&self, req: &mut LaunchRequest, add_self_pid: bool) -> Result<(), io::Error> {
        let Some(ctx) = self.ctx.as_deref() else {
            return Ok(());
        };
        if is_safesh(&req.program) {
            Self::set_nested_env(ctx, req, add_self_pid);
            return Ok(());
        }
        let mut name = req.argv0.clone();
        let mut lead = Vec::new();
        // Windows: `C:\Git\usr\bin\bash.exe` is `bash`, so it is rerouted too.
        if !shebang::is_shell(&req.program.to_string_lossy()) {
            let abs = req.working_dir.join(&req.program);
            if !ctx.gate.runs_in_engine(&abs, &req.working_dir) {
                return Self::take_over(ctx, req, add_self_pid);
            }
            // Start the shell the way the kernel would: `<shell> [opts] <script> <args>`.
            let exec = match shebang::classify_script(&abs) {
                Some(shebang::ScriptKind::Shell(exec)) => exec,
                Some(shebang::ScriptKind::Native) | None => {
                    return Self::take_over(ctx, req, add_self_pid);
                }
                Some(shebang::ScriptKind::Unsupported(reason)) => {
                    return Err(abort(&format!("[SAFESH] BLOCKED: {reason}")));
                }
            };
            if exec.clear_env {
                req.env.clear();
            }
            for k in &exec.unset_vars {
                req.env.retain(|(ek, _)| ek != k);
            }
            for (k, v) in &exec.set_vars {
                req.env.retain(|(ek, _)| ek != k);
                req.env.push((k.clone(), v.clone()));
            }
            let script_arg = if let Some(dir) = &exec.chdir {
                req.working_dir = req.working_dir.join(dir);
                abs.to_string_lossy().into_owned()
            } else {
                req.program.to_string_lossy().into_owned()
            };
            name = exec.interp;
            lead = exec.opts;
            lead.push(script_arg);
        }
        req.program.clone_from(&ctx.self_exe);
        let mut args = vec![
            "shell".to_string(),
            "--shell-name".into(),
            name,
            "--".into(),
        ];
        args.append(&mut lead);
        args.append(&mut req.args);
        req.args = args;
        req.argv0 = "safesh".into();
        Self::set_nested_env(ctx, req, add_self_pid);
        Ok(())
    }

    fn set_nested_env(ctx: &Ctx, req: &mut LaunchRequest, add_self_pid: bool) {
        for (k, v) in Self::nested_env(ctx, add_self_pid, false) {
            req.env.retain(|(ek, _)| *ek != k);
            req.env.push((k, v));
        }
    }

    /// `detached`: for a tmux window. It outlives this run, so it must not signal it.
    fn nested_env(ctx: &Ctx, add_self_pid: bool, detached: bool) -> Vec<(String, String)> {
        let existing = std::env::var(ENV_PARENT_PIDS).unwrap_or_default();
        let parents = next_parent_pids(&existing, std::process::id(), add_self_pid)
            .filter(|_| !detached)
            .unwrap_or_default();
        let window = if detached || ctx.window { "1" } else { "" };
        let mut env = ctx.nested_env.clone();
        env.push((ENV_PARENT_PIDS.to_string(), parents));
        env.push((ENV_WINDOW.to_string(), window.to_string()));
        env
    }

    /// Puts `safesh shell` in place of each shell that the program would start itself
    /// (`nice bash x.sh`, `tmux new-window 'bash x.sh'`). `env` sets the context on the command
    /// line, since the script may have changed the env on the way (`env -i bash x.sh`), and a
    /// tmux server has its own.
    fn take_over(ctx: &Ctx, req: &mut LaunchRequest, add_self_pid: bool) -> Result<(), io::Error> {
        let mut argv = vec![req.argv0.clone()];
        argv.extend(req.args.iter().cloned());
        // From the end, so earlier indexes stay valid.
        let mut takeovers = spec::takeovers(&argv);
        takeovers.sort_by_key(|t| match t {
            Takeover::Shell { at } | Takeover::Script { at } | Takeover::Line { from: at, .. } => {
                std::cmp::Reverse(*at)
            }
        });
        let shell = |env_opts: Vec<String>, name: &str, detached: bool| {
            let mut words = vec!["/usr/bin/env".to_string()];
            words.extend(env_opts);
            words.extend(
                Self::nested_env(ctx, add_self_pid, detached)
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}")),
            );
            words.push(ctx.self_exe.to_string_lossy().into_owned());
            words.extend(["shell", "--shell-name", name, "--"].map(str::to_string));
            words
        };
        for t in takeovers {
            match t {
                Takeover::Shell { at } => {
                    let words = shell(Vec::new(), &argv[at], false);
                    argv.splice(at..=at, words);
                }
                Takeover::Script { at } => {
                    let abs = req.working_dir.join(&argv[at]);
                    if !ctx.gate.runs_in_engine(&abs, &req.working_dir) {
                        continue;
                    }
                    let exec = match shebang::classify_script(&abs) {
                        Some(shebang::ScriptKind::Shell(exec)) if exec.chdir.is_none() => exec,
                        Some(shebang::ScriptKind::Native) | None => continue,
                        Some(shebang::ScriptKind::Shell(_)) => {
                            return Err(abort("[SAFESH] BLOCKED: env -C in the shebang"));
                        }
                        Some(shebang::ScriptKind::Unsupported(reason)) => {
                            return Err(abort(&format!("[SAFESH] BLOCKED: {reason}")));
                        }
                    };
                    let mut opts = Vec::new();
                    if exec.clear_env {
                        opts.push("-i".to_string());
                    }
                    for k in exec.unset_vars {
                        opts.extend(["-u".to_string(), k]);
                    }
                    opts.extend(exec.set_vars.iter().map(|(k, v)| format!("{k}={v}")));
                    let mut words = shell(opts, &exec.interp, false);
                    words.extend(exec.opts);
                    argv.splice(at..at, words);
                }
                Takeover::Line {
                    from,
                    to,
                    text,
                    detached,
                    then_next,
                    escape,
                } => {
                    let mut words = shell(Vec::new(), "sh", detached);
                    words.extend(["-c".to_string(), text]);
                    let mut line = words
                        .iter()
                        .map(|w| spec::quote(w))
                        .collect::<Vec<_>>()
                        .join(" ");
                    for c in escape.chars() {
                        line = line.replace(c, &format!("{c}{c}"));
                    }
                    let next = then_next.then(|| ";".to_string());
                    argv.splice(from..to, std::iter::once(line).chain(next));
                }
            }
        }
        req.args = argv.split_off(1);
        Ok(())
    }
}

/// `safesh` by file name, the way policy allows it by name.
fn is_safesh(program: &Path) -> bool {
    program
        .file_stem()
        .is_some_and(|n| n.eq_ignore_ascii_case("safesh"))
}

/// Computes the `SAFESH_PARENT_PIDS` value for a rerouted shell.
/// `spawn` appends `self_pid`; `exec` keeps the same PID so it preserves `existing` unchanged.
fn next_parent_pids(existing: &str, self_pid: u32, add_self_pid: bool) -> Option<String> {
    let chain = if add_self_pid {
        if existing.is_empty() {
            self_pid.to_string()
        } else {
            format!("{existing}:{self_pid}")
        }
    } else {
        existing.to_string()
    };
    (!chain.is_empty()).then_some(chain)
}

/// Set on nested shells: pids of every safesh above them, outermost first, `:`-separated.
const ENV_PARENT_PIDS: &str = "SAFESH_PARENT_PIDS";

/// `1` on every nested shell in a tmux window that safesh opened, else empty.
pub const ENV_WINDOW: &str = "SAFESH_WINDOW";

/// Prints the denial and stops the run. Children in a pipeline see a closed pipe and exit.
fn abort(message: &str) -> io::Error {
    let _ = io::stdout().flush();
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{message}");
    let _ = err.flush();
    // A nested shell's denial must stop every safesh above it, not just this child.
    stop_parents();
    std::process::exit(i32::from(DENIED_STATUS));
}

/// Pids of the safesh processes above this one, outermost first.
#[cfg(any(unix, windows))]
fn parent_pids() -> Vec<u32> {
    parse_parent_pids(
        &std::env::var(ENV_PARENT_PIDS).unwrap_or_default(),
        std::process::id(),
    )
}

#[cfg(any(unix, windows))]
fn parse_parent_pids(raw: &str, self_pid: u32) -> Vec<u32> {
    raw.split(':')
        .filter_map(|p| p.parse::<u32>().ok())
        .filter(|&p| p > 0 && p != self_pid)
        .collect()
}

/// Unix: SIGUSR1 to each parent, whose handler exits it with status 126 (see `exit_on_child_denial`).
#[cfg(unix)]
fn stop_parents() {
    for pid in parent_pids() {
        let Some(pid) = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        else {
            continue;
        };
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::USR1);
    }
}

/// Windows has no signal a process can catch, so each parent is terminated with status 126.
/// Outermost first, and each kill waits until that process is gone: a parent never sees its
/// child exit while a safesh above it still runs, so no later command of any script can start.
#[cfg(windows)]
fn stop_parents() {
    /// Bound on each wait, so a parent stuck in the kernel can't hang the denial.
    const WAIT_MS: u32 = 2000;
    for pid in parent_pids() {
        safesh_policy::compat::terminate_and_wait(pid, u32::from(DENIED_STATUS), WAIT_MS);
    }
}

#[cfg(not(any(unix, windows)))]
fn stop_parents() {}

/// SIGUSR1 from a denied nested shell exits this process with status 126 right in the signal
/// handler, so no later command of this script can run first. Windows needs no setup: the child
/// terminates this process directly.
#[cfg(not(unix))]
fn exit_on_child_denial() {}

#[cfg(unix)]
fn exit_on_child_denial() {
    let always = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let _ = signal_hook::flag::register_conditional_shutdown(
        signal_hook::consts::SIGUSR1,
        i32::from(DENIED_STATUS),
        always,
    );
}

impl ProcessLauncher for PolicyLauncher {
    fn spawn(&self, mut request: LaunchRequest) -> Result<ChildProcess, io::Error> {
        self.check_exec(&request)?;
        self.reroute_shell(&mut request, true)?;
        let child = DefaultProcessLauncher.spawn(request)?;
        if let (Ok(ctx), Some(pid)) = (self.ctx(), child.pid()) {
            ctx.gate.spawned(pid);
        }
        Ok(child)
    }

    fn exec(&self, mut request: LaunchRequest) -> io::Error {
        if let Err(e) = self.check_exec(&request) {
            return e;
        }
        if let Err(e) = self.reroute_shell(&mut request, false) {
            return e;
        }
        DefaultProcessLauncher.exec(request)
    }

    fn host_path(&self, path: &Path) -> Option<std::path::PathBuf> {
        safesh_policy::paths::host_path(path)
    }

    fn check_open(&self, path: &Path, write: bool) -> Result<(), io::Error> {
        let ctx = self.ctx()?;
        let access = if write { Access::Write } else { Access::Read };
        ctx.gate.check_open(path, access).map_err(|m| abort(&m))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("shell setup failed: {0}")]
    Setup(String),
}

/// What to run and how.
pub struct RunConfig {
    pub args: ShellArgs,
    /// Path to the running safesh binary, for nested shells.
    pub self_exe: PathBuf,
    /// Env vars nested shells need to rebuild the same policy.
    pub nested_env: Vec<(String, String)>,
    /// This shell runs in a tmux window that safesh opened.
    pub window: bool,
}

/// Runs a script under the gate and returns its exit status.
pub async fn run(config: RunConfig, gate: Arc<dyn Gate>) -> Result<u8, ExecError> {
    let RunConfig {
        args,
        self_exe,
        nested_env,
        window,
    } = config;
    exit_on_child_denial();
    let launcher = PolicyLauncher {
        ctx: Some(Arc::new(Ctx {
            gate,
            self_exe,
            nested_env,
            window,
        })),
    };
    let builder = brush_core::Shell::builder_with_extensions::<Extensions>()
        .process_launcher(launcher)
        .profile(brush_core::ProfileLoadBehavior::Skip)
        .rc(brush_core::RcLoadBehavior::Skip)
        .command_string_mode(args.command.is_some())
        .shell_name(args.shell_name.clone())
        .shell_args(args.positional.clone())
        .default_builtins(BuiltinSet::BashMode);
    // brush has `kill` on Unix only. Elsewhere it stays an external program, behind the gate.
    #[cfg(unix)]
    let builder = builder.builtin(
        "kill",
        brush_core::builtins::Registration::of::<builtin_kill::KillCommand>(),
    );
    let mut shell = builder
        .builtin(
            "timeout",
            brush_core::builtins::Registration::of::<builtin_timeout::TimeoutCommand>(),
        )
        .builtin(
            "wait",
            brush_core::builtins::Registration::of::<builtin_wait::WaitCommand>(),
        )
        .build()
        .await
        .map_err(|e| ExecError::Setup(e.to_string()))?;

    if !args.set_options.is_empty() {
        let set_cmd = format!("set {}", args.set_options.join(" "));
        let params = shell.default_exec_params();
        // A failed `set` stops at the bad option and skips the ones after it, such as `-n`.
        // Nothing may run then, as with bash.
        let r = shell
            .run_string(set_cmd, &brush_core::SourceInfo::default(), &params)
            .await
            .map_err(|e| ExecError::Setup(e.to_string()))?;
        if u8::from(r.exit_code) != 0 {
            return Err(ExecError::Setup("invalid shell option".to_string()));
        }
    }

    let result = match (&args.command, &args.script) {
        (Some(cmd), _) => shell.run_dash_c_command(cmd.clone()).await,
        (None, Some(script)) => {
            shell
                .run_script(script, args.positional.iter().cloned())
                .await
        }
        (None, None) => {
            let mut text = String::new();
            io::Read::read_to_string(&mut io::stdin(), &mut text)
                .map_err(|e| ExecError::Setup(e.to_string()))?;
            shell.run_dash_c_command(text).await
        }
    };
    if !shell.jobs().jobs.is_empty() {
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            shell.jobs_mut().wait_all(),
        )
        .await;
    }
    match result {
        Ok(r) => Ok(u8::from(r.exit_code)),
        Err(e) => {
            eprintln!("safesh: {e}");
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_parent_pids_filters_self_and_zero() {
        assert_eq!(parse_parent_pids("100:0:200:bad:300", 200), vec![100, 300]);
        assert_eq!(parse_parent_pids("42", 42), Vec::<u32>::new());
    }

    #[test]
    fn next_parent_pids_only_appends_self_pid_on_spawn() {
        assert_eq!(next_parent_pids("", 42, true).as_deref(), Some("42"));
        assert_eq!(
            next_parent_pids("10:20", 42, true).as_deref(),
            Some("10:20:42")
        );
        assert_eq!(next_parent_pids("", 42, false), None);
        assert_eq!(
            next_parent_pids("10:20", 42, false).as_deref(),
            Some("10:20")
        );
    }
}
