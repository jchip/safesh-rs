//! safesh command line entry point.

mod approval;
mod cache;
mod context;
mod evaluate;
mod gate;
mod hook;
mod install;
mod messages;
mod permission;
mod retry;
mod trace;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use serde_json::json;

use context::Context;
use gate::PolicyGate;

#[derive(Parser)]
#[command(
    name = "safesh",
    version,
    about = "A bash runner for AI agents with a guard at every exec"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Agent `PreToolUse` hook. Reads hook JSON on stdin.
    Hook {
        /// claude, gemini, codex or agy.
        agent: safesh_hooks::Agent,
        /// Most seconds to wait for the user. `safesh install` sets it below the hook timeout.
        #[arg(long)]
        budget_sec: Option<u64>,
    },
    /// Run a cached, approved script.
    Run {
        #[arg(long)]
        id: String,
        /// Agent session id, for session grants.
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        background: bool,
        /// Pending id whose once-grant applies to this run.
        #[arg(long)]
        pending: Option<String>,
    },
    /// Nested shell entry: `bash`, `sh`, `dash` and `zsh` re-routed by the runtime gate.
    #[command(hide = true)]
    Shell {
        #[arg(long, default_value = "bash")]
        shell_name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Approve a pending command, then run its script.
    Retry {
        #[arg(long)]
        id: String,
        /// 1 once, 2 this session, 3 always (this project), 4 always (all projects), 5 deny.
        #[arg(long)]
        choice: String,
    },
    /// Approve a pending path, then run its script.
    RetryPath {
        #[arg(long)]
        id: String,
        /// `r`, `w` or `rw`, then 1 once, 2 session, 3 always, optional `d` for the directory; or `5`/`deny`.
        #[arg(long)]
        choice: String,
    },
    /// Approval picker shown inside a tmux popup.
    #[command(hide = true)]
    ApproveUi {
        #[arg(long)]
        id: String,
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        deadline_ms: u64,
        /// The asking process. The picker exits when it is gone.
        #[arg(long)]
        parent_pid: Option<u32>,
    },
    /// Show one approval prompt and print the choice. For tests.
    #[command(hide = true)]
    ApproveAsk {
        #[arg(long)]
        id: String,
        /// Commands to approve. With `--path`, the first one is shown as the path's command.
        #[arg(long = "command")]
        commands: Vec<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        write: bool,
        #[arg(long, value_delimiter = ',', default_value = "tmux,gui")]
        channels: Vec<String>,
        #[arg(long, default_value_t = 60)]
        show_sec: u64,
        #[arg(long, default_value_t = 120)]
        give_up_sec: u64,
        #[arg(long)]
        bin_dir: Vec<PathBuf>,
    },
    /// Show what the pre-check decides for a script.
    Check {
        script: String,
        #[arg(long)]
        session: Option<String>,
    },
    /// Install the hook for an agent.
    Install {
        /// claude, codex or agy.
        agent: String,
        /// Print the settings change without writing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// List hooks and runs in progress, and what each is doing now.
    Status,
    /// Show the event log of hooks and runs.
    Log {
        /// Only events of this script or pending id (a prefix is enough).
        #[arg(long)]
        id: Option<String>,
        /// Only events of this agent session (a prefix is enough).
        #[arg(long)]
        session: Option<String>,
        /// Day to read, `YYYY-MM-DD`. Today by default.
        #[arg(long)]
        date: Option<String>,
        /// How many of the last matching events to show.
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
        /// Keep printing new events as they come.
        #[arg(short, long)]
        follow: bool,
    },
}

fn state_dir() -> PathBuf {
    safesh_policy::host::HostEnv::from_process().state_dir
}

fn env_session() -> Option<String> {
    std::env::var(context::ENV_SESSION).ok()
}

/// Starts the trace for commands that run or check scripts. Others are not traced.
fn start_trace(cmd: &Cmd) {
    let (kind, id, session, fields) = match cmd {
        Cmd::Hook { agent, .. } => (
            "hook",
            None,
            None,
            json!({ "agent": format!("{agent:?}").to_lowercase() }),
        ),
        Cmd::Run {
            id,
            session,
            background,
            pending,
        } => (
            "run",
            Some(id.clone()),
            session.clone().or_else(env_session),
            json!({ "background": background, "pending": pending }),
        ),
        Cmd::Shell { shell_name, args } => (
            "shell",
            std::env::var(context::ENV_SCRIPT).ok(),
            env_session(),
            json!({
                "shell": shell_name,
                "args": trace::preview(&args.join(" ")),
                "parents": std::env::var("SAFESH_PARENT_PIDS").ok(),
            }),
        ),
        Cmd::Retry { id, choice } | Cmd::RetryPath { id, choice } => (
            "retry",
            None,
            None,
            json!({ "pending": id, "choice": choice }),
        ),
        _ => return,
    };
    trace::start(
        &state_dir(),
        kind,
        id.as_deref(),
        session.as_deref(),
        fields,
    );
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    start_trace(&cli.cmd);
    let code = match cli.cmd {
        Cmd::Hook { agent, budget_sec } => hook::run(agent, budget_sec),
        Cmd::Run {
            id,
            session,
            background,
            pending,
        } => run_cached(&id, session.as_deref(), background, pending.as_deref()),
        Cmd::Shell { shell_name, args } => shell(&shell_name, &args),
        Cmd::Retry { id, choice } => retry::retry(&id, &choice),
        Cmd::RetryPath { id, choice } => retry::retry_path(&id, &choice),
        Cmd::Status => trace::status(&state_dir()),
        Cmd::Log {
            id,
            session,
            date,
            lines,
            follow,
        } => trace::log(
            &state_dir(),
            &trace::LogQuery {
                id,
                session,
                date,
                lines,
                follow,
            },
        ),
        Cmd::ApproveUi {
            id,
            state_dir,
            deadline_ms,
            parent_pid,
        } => approval::ui::run(&id, &state_dir, deadline_ms, parent_pid),
        Cmd::ApproveAsk {
            id,
            commands,
            path,
            write,
            channels,
            show_sec,
            give_up_sec,
            bin_dir,
        } => {
            use safesh_policy::state::pending::PathOperation;
            let request = match path {
                Some(path) => approval::Request::Path {
                    path,
                    op: if write {
                        PathOperation::Write
                    } else {
                        PathOperation::Read
                    },
                    command: commands.into_iter().next(),
                },
                None => approval::Request::Command {
                    commands,
                    command: None,
                },
            };
            let timing = approval::Timing {
                show: std::time::Duration::from_secs(show_sec),
                give_up_at: std::time::Instant::now() + std::time::Duration::from_secs(give_up_sec),
            };
            approval::cli_ask(&id, request, &channels, timing, bin_dir)
        }
        Cmd::Check { script, session } => check(&script, session.as_deref()),
        Cmd::Install { agent, dry_run } => install::install(&agent, dry_run),
    };
    trace::end(code);
    ExitCode::from(code)
}

fn fail(msg: &str) -> u8 {
    eprintln!("safesh: {msg}");
    trace::event("error", json!({ "msg": msg }));
    1
}

fn self_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("safesh"))
}

/// Runs `args` under a gate built from `ctx`.
pub(crate) fn execute(
    ctx: Context,
    args: safesh_exec::ShellArgs,
    script_id: Option<String>,
    background: bool,
    window: bool,
) -> u8 {
    trace::step("running the script");
    let nested_env = ctx.nested_env(script_id.as_deref());
    let gate = Arc::new(PolicyGate::new(ctx, script_id, background));
    let config = safesh_exec::RunConfig {
        args,
        self_exe: self_exe(),
        nested_env,
        window,
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return fail(&e.to_string()),
    };
    let run_gate: Arc<dyn safesh_exec::Gate> = Arc::clone(&gate) as _;
    let code = match rt.block_on(safesh_exec::run(config, run_gate)) {
        Ok(code) => code,
        Err(e) => fail(&e.to_string()),
    };
    // Prevent detached `spawn_blocking` background jobs from touching the gate or trace during
    // teardown, then avoid `Runtime::drop` blocking forever in `BlockingPool::shutdown`.
    gate.shutdown();
    rt.shutdown_background();
    code
}

fn command_args(script: String) -> safesh_exec::ShellArgs {
    safesh_exec::ShellArgs {
        shell_name: "safesh".into(),
        command: Some(script),
        script: None,
        positional: Vec::new(),
        set_options: Vec::new(),
    }
}

fn run_cached(id: &str, session: Option<&str>, background: bool, pending: Option<&str>) -> u8 {
    let cwd = match std::env::current_dir() {
        Ok(c) => c,
        Err(e) => return fail(&e.to_string()),
    };
    let session = session
        .map(str::to_string)
        .or_else(|| std::env::var(context::ENV_SESSION).ok());
    let host = safesh_policy::host::HostEnv::from_process();
    let grant = match pending {
        Some(p) => match approval::once::claim(&host.state_dir, p, id) {
            Some(g) => Some(g),
            None => {
                return fail(&format!(
                    "no once-grant {p} for this script; it may have been used or expired"
                ));
            }
        },
        None => None,
    };
    let ctx = match Context::load_granted(host, &cwd, session.as_deref(), |c| {
        if let Some(g) = grant {
            g.apply(c);
        }
    }) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let script = match cache::load(&ctx.host, id) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    execute(
        ctx,
        command_args(script),
        Some(id.to_string()),
        background,
        false,
    )
}

fn shell(name: &str, raw_args: &[String]) -> u8 {
    let args = match safesh_exec::parse_bash_args(name, raw_args) {
        Ok(a) => a,
        Err(e) => return fail(&e),
    };
    let window = std::env::var(safesh_exec::ENV_WINDOW).is_ok_and(|v| v == "1");
    // `tmux new-window 'make; exec zsh'` keeps the window open for a person. The engine has no
    // prompt, so that shell is the real one, as in a window opened without a command.
    #[cfg(unix)]
    if window && args.command.is_none() && args.script.is_none() && on_terminal() {
        use std::os::unix::process::CommandExt;
        let e = std::process::Command::new(name).args(raw_args).exec();
        return fail(&format!("{name}: {e}"));
    }
    let ctx = match Context::from_env() {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let script_id = std::env::var(context::ENV_SCRIPT).ok();
    execute(ctx, args, script_id, false, window)
}

#[cfg(unix)]
fn on_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn check(script: &str, session: Option<&str>) -> u8 {
    let cwd = match std::env::current_dir() {
        Ok(c) => c,
        Err(e) => return fail(&e.to_string()),
    };
    let ctx = match Context::load(&cwd, session) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    for w in &ctx.warnings {
        println!("warning: {w}");
    }
    if safesh_analyze::is_control_plane(script) {
        println!("control plane: passes through");
        return 0;
    }
    match evaluate::evaluate(&ctx, script) {
        Ok(ev) => {
            for e in &ev.analysis.execs {
                println!(
                    "exec {:?} cwd={:?} builtin={} function={}",
                    e.argv, e.cwd, e.builtin, e.function
                );
            }
            for o in &ev.analysis.opens {
                println!(
                    "open {:?} {:?} {:?} cwd={:?}",
                    o.path, o.access, o.kind, o.cwd
                );
            }
            println!("final cwd: {:?}", ev.final_cwd(&ctx.base_cwd));
            if ev.is_allowed() {
                println!("decision: allow");
            } else {
                for (what, p) in &ev.problems {
                    println!("problem at {what}: {p:?}");
                }
                if ev.problems.iter().any(|(_, p)| p.is_hard()) {
                    println!("decision: deny");
                } else {
                    println!("decision: ask");
                }
            }
            0
        }
        Err(e) => fail(&e),
    }
}
