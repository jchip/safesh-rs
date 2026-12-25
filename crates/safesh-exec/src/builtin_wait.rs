//! Built-in `wait` command supporting both job specs (`%1`) and process IDs (`wait $!`).

use std::io::Write;

use brush_core::builtins::{ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::ExecutionContext;
use brush_core::results::{ExecutionExitCode, ExecutionResult};
use brush_core::{Error, error};

pub struct WaitCommand {
    wait_for_first_or_next: bool,
    variable_to_receive_id: Option<String>,
    ids: Vec<String>,
    error: Option<String>,
}

impl WaitCommand {
    fn err(msg: impl Into<String>) -> Self {
        Self {
            wait_for_first_or_next: false,
            variable_to_receive_id: None,
            ids: Vec::new(),
            error: Some(msg.into()),
        }
    }
}

impl ParseArgs for WaitCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [-fn] [-p var] [id ...]\n"),
            _ => format!("{name} - Wait for job completion and return exit status.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut iter = invocation.into_args().into_iter().map(String::from);
        let mut wait_for_first_or_next = false;
        let mut variable_to_receive_id = None;
        let mut ids = Vec::new();

        while let Some(arg) = iter.next() {
            if arg == "--" {
                ids.extend(iter);
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                ids.push(arg);
                ids.extend(iter);
                break;
            }

            let mut chars = arg[1..].chars().peekable();
            while let Some(ch) = chars.next() {
                match ch {
                    'f' => {}
                    'n' => wait_for_first_or_next = true,
                    'p' => {
                        let rest: String = chars.collect();
                        let var = if rest.is_empty() {
                            match iter.next() {
                                Some(v) => v,
                                None => {
                                    return Ok(Self::err("-p: option requires an argument"));
                                }
                            }
                        } else {
                            rest
                        };
                        variable_to_receive_id = Some(var);
                        break;
                    }
                    other => {
                        return Ok(Self::err(format!("-{other}: invalid option")));
                    }
                }
            }
        }

        Ok(Self {
            wait_for_first_or_next,
            variable_to_receive_id,
            ids,
            error: None,
        })
    }
}

impl<SE: brush_core::ShellExtensions> brush_core::builtins::Builtin<SE> for WaitCommand {
    type Error = Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if let Some(err) = self.error {
            writeln!(context.stderr(), "{}: {err}", context.command_name)?;
            return Ok(ExecutionExitCode::InvalidUsage.into());
        }
        if self.wait_for_first_or_next {
            return error::unimp("wait -n");
        }
        if self.variable_to_receive_id.is_some() {
            return error::unimp("wait -p");
        }

        if self.ids.is_empty() {
            let jobs = context.shell.jobs_mut().wait_all().await?;
            if context.shell.options().enable_job_control {
                for job in jobs {
                    writeln!(context.stdout(), "{job}")?;
                }
            }
            return Ok(ExecutionResult::success());
        }

        let mut result = ExecutionResult::success();
        for id in &self.ids {
            if id.starts_with('%') {
                if let Some(res) = context.shell.jobs_mut().wait_for_job_spec(id).await? {
                    result = res.exit_code.into();
                } else {
                    writeln!(
                        context.stderr(),
                        "{}: {id}: no such job",
                        context.command_name
                    )?;
                    result = ExecutionExitCode::from(127).into();
                }
            } else if let Ok(pid) = id.parse::<i32>()
                && pid > 0
            {
                if let Some(res) = context.shell.jobs_mut().wait_for_pid(pid).await? {
                    result = res.exit_code.into();
                } else {
                    writeln!(
                        context.stderr(),
                        "{}: pid {pid} is not a child of this shell",
                        context.command_name
                    )?;
                    result = ExecutionExitCode::from(127).into();
                }
            } else {
                writeln!(
                    context.stderr(),
                    "{}: `{id}': not a pid or valid job spec",
                    context.command_name
                )?;
                result = ExecutionExitCode::InvalidUsage.into();
            }
        }

        Ok(result)
    }
}
