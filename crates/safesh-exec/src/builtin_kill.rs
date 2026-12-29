//! Built-in `kill` command that safely handles synthetic PIDs for in-process background jobs.
//!
//! Synthetic PIDs (`>= SYNTHETIC_PID_BASE`) are never forwarded to OS `kill()`; they check or end the
//! matching in-process job inside safesh.
//!
//! Every negative target (`-PID` for a process group, `-1` for every process) is refused, whatever
//! the signal: the policy gate does not see this builtin, so nobody would be asked.

use std::io::Write;

use brush_core::builtins::{ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::ExecutionContext;
use brush_core::jobs::{SyntheticKillOutcome, is_synthetic_pid};
use brush_core::results::{ExecutionExitCode, ExecutionResult};
use brush_core::traps::TrapSignal;
use brush_core::{Error, sys};

pub struct KillCommand {
    list_signals: bool,
    signal_zero: bool,
    signal: Option<TrapSignal>,
    targets: Vec<String>,
    error: Option<(String, ExecutionExitCode)>,
}

impl KillCommand {
    fn err(msg: impl Into<String>, code: ExecutionExitCode) -> Self {
        Self {
            list_signals: false,
            signal_zero: false,
            signal: None,
            targets: Vec::new(),
            error: Some((msg.into(), code)),
        }
    }
}

fn default_signal() -> Option<TrapSignal> {
    TrapSignal::try_from("SIGTERM").ok()
}

fn parse_signal_name(spec: &str) -> Result<(bool, Option<TrapSignal>), String> {
    if spec == "0" {
        return Ok((true, None));
    }
    if let Ok(num) = spec.parse::<i32>() {
        if num == 0 {
            return Ok((true, None));
        }
        return TrapSignal::try_from(num)
            .map(|sig| (false, Some(sig)))
            .map_err(|_| format!("{spec}: invalid signal specification"));
    }
    TrapSignal::try_from(spec)
        .map(|sig| (false, Some(sig)))
        .map_err(|_| format!("{spec}: invalid signal specification"))
}

impl ParseArgs for KillCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!(
                "{name}: {name} [-s sigspec | -n signum | -sigspec] pid | jobspec ... or {name} -l [sigspec]\n"
            ),
            _ => format!("{name} - Send a signal to a job or process.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut iter = invocation.into_args().into_iter().map(String::from);
        let mut list_signals = false;
        let mut signal_zero = false;
        let mut signal = default_signal();
        let mut signal_set = false;
        let mut targets = Vec::new();

        while let Some(arg) = iter.next() {
            if arg == "--" {
                targets.extend(iter);
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                targets.push(arg);
                targets.extend(iter);
                break;
            }

            if arg == "-l" || arg == "-L" {
                list_signals = true;
                targets.extend(iter);
                break;
            }

            if arg == "-s" {
                let Some(spec) = iter.next() else {
                    return Ok(Self::err(
                        "-s: option requires an argument",
                        ExecutionExitCode::InvalidUsage,
                    ));
                };
                match parse_signal_name(&spec) {
                    Ok((zero, sig)) => {
                        signal_zero = zero;
                        signal = sig;
                        signal_set = true;
                    }
                    Err(msg) => return Ok(Self::err(msg, ExecutionExitCode::InvalidUsage)),
                }
                continue;
            }

            if arg == "-n" {
                let Some(spec) = iter.next() else {
                    return Ok(Self::err(
                        "-n: option requires an argument",
                        ExecutionExitCode::InvalidUsage,
                    ));
                };
                let Ok(num) = spec.parse::<i32>() else {
                    return Ok(Self::err(
                        format!("{spec}: invalid signal specification"),
                        ExecutionExitCode::InvalidUsage,
                    ));
                };
                if num == 0 {
                    signal_zero = true;
                    signal = None;
                    signal_set = true;
                } else if let Ok(sig) = TrapSignal::try_from(num) {
                    signal_zero = false;
                    signal = Some(sig);
                    signal_set = true;
                } else {
                    return Ok(Self::err(
                        format!("{spec}: invalid signal specification"),
                        ExecutionExitCode::InvalidUsage,
                    ));
                }
                continue;
            }

            // If a signal was already specified (e.g. `kill -TERM -1234`), a following `-<digits>`
            // is a negative PID (process group), not another signal option.
            if signal_set {
                targets.push(arg);
                targets.extend(iter);
                break;
            }

            let spec = &arg[1..];
            match parse_signal_name(spec) {
                Ok((zero, sig)) => {
                    signal_zero = zero;
                    signal = sig;
                    signal_set = true;
                }
                Err(msg) => return Ok(Self::err(msg, ExecutionExitCode::GeneralError)),
            }
        }

        Ok(Self {
            list_signals,
            signal_zero,
            signal,
            targets,
            error: None,
        })
    }
}

impl<SE: brush_core::ShellExtensions> brush_core::builtins::Builtin<SE> for KillCommand {
    type Error = Error;

    #[allow(clippy::too_many_lines)]
    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if let Some((err, code)) = self.error {
            writeln!(context.stderr(), "{}: {err}", context.command_name)?;
            return Ok(code.into());
        }

        if self.list_signals {
            return print_signals(&context, &self.targets);
        }

        if self.targets.is_empty() {
            writeln!(context.stderr(), "{}: invalid usage", context.command_name)?;
            return Ok(ExecutionExitCode::InvalidUsage.into());
        }

        // Jobs share one runtime thread. Without this, `while kill -0 $p; do :; done` never lets
        // the job finish or its child be reaped.
        tokio::task::yield_now().await;

        let mut overall = ExecutionResult::success();
        for target in &self.targets {
            // Checked on the text, so `-0` (this process group) is refused too.
            if target.starts_with('-') {
                writeln!(
                    context.stderr(),
                    "{}: ({target}) - negative targets (process groups, or -1 for every process) are not allowed",
                    context.command_name
                )?;
                overall = ExecutionResult::general_error();
                continue;
            }

            if target.starts_with('%') {
                if let Some(job) = context.shell.jobs_mut().resolve_job_spec(target) {
                    if self.signal_zero {
                        job.check_signalable()?;
                    } else if let Some(sig) = self.signal {
                        job.kill(sig)?;
                    } else {
                        return Err(brush_core::ErrorKind::NotSupportedOnThisPlatform(
                            "killing process",
                        )
                        .into());
                    }
                } else {
                    writeln!(
                        context.stderr(),
                        "{}: {target}: no such job",
                        context.command_name
                    )?;
                    overall = ExecutionResult::general_error();
                }
                continue;
            }

            let Ok(pid) = target.parse::<i32>() else {
                writeln!(
                    context.stderr(),
                    "{}: {target}: arguments must be process or job IDs",
                    context.command_name
                )?;
                overall = ExecutionResult::general_error();
                continue;
            };

            if is_synthetic_pid(pid) {
                let sig = match (self.signal_zero, self.signal) {
                    (true, _) => default_signal().unwrap_or(TrapSignal::Exit),
                    (false, Some(sig)) => sig,
                    (false, None) => {
                        writeln!(
                            context.stderr(),
                            "{}: ({pid}) - cannot signal internal shell job on this platform",
                            context.command_name
                        )?;
                        overall = ExecutionResult::general_error();
                        continue;
                    }
                };
                match context
                    .shell
                    .jobs_mut()
                    .kill_synthetic_pid(pid, self.signal_zero, sig)?
                {
                    SyntheticKillOutcome::Ok => {}
                    SyntheticKillOutcome::NoSuchProcess => {
                        writeln!(
                            context.stderr(),
                            "{}: ({pid}) - No such process",
                            context.command_name
                        )?;
                        overall = ExecutionResult::general_error();
                    }
                    SyntheticKillOutcome::UnsupportedSignal(name) => {
                        writeln!(
                            context.stderr(),
                            "{}: ({pid}) - cannot send {name} to internal shell job",
                            context.command_name
                        )?;
                        overall = ExecutionResult::general_error();
                    }
                }
                continue;
            }

            if self.signal_zero {
                if let Err(err) = sys::signal::check_signalable(pid) {
                    writeln!(
                        context.stderr(),
                        "{}: ({pid}) - {err}",
                        context.command_name
                    )?;
                    overall = ExecutionResult::general_error();
                }
            } else if let Some(sig) = self.signal {
                if let Err(err) = sys::signal::kill_process(pid, sig) {
                    writeln!(
                        context.stderr(),
                        "{}: ({pid}) - {err}",
                        context.command_name
                    )?;
                    overall = ExecutionResult::general_error();
                }
            } else {
                return Err(
                    brush_core::ErrorKind::NotSupportedOnThisPlatform("killing process").into(),
                );
            }
        }

        Ok(overall)
    }
}

fn print_signals(
    context: &ExecutionContext<'_, impl brush_core::ShellExtensions>,
    signals: &[String],
) -> Result<ExecutionResult, Error> {
    let mut exit_code = ExecutionResult::success();
    if signals.is_empty() {
        return brush_core::traps::format_signals(
            context.stdout(),
            TrapSignal::iterator().filter(|s| !matches!(s, TrapSignal::Exit)),
        )
        .map(|()| ExecutionResult::success());
    }
    for s in signals {
        enum PrintSignal {
            Name(&'static str),
            Num(i32),
        }

        let signal = if let Ok(n) = s.parse::<i32>() {
            TrapSignal::try_from(n)
                .map(|s| PrintSignal::Name(s.as_str().strip_prefix("SIG").unwrap_or(s.as_str())))
        } else {
            TrapSignal::try_from(s.as_str()).map(|sig| {
                i32::try_from(sig).map_or(PrintSignal::Name(sig.as_str()), PrintSignal::Num)
            })
        };

        match signal {
            Ok(PrintSignal::Num(n)) => writeln!(context.stdout(), "{n}")?,
            Ok(PrintSignal::Name(s)) => writeln!(context.stdout(), "{s}")?,
            Err(e) => {
                writeln!(context.stderr(), "{e}")?;
                exit_code = ExecutionResult::general_error();
            }
        }
    }

    Ok(exit_code)
}
