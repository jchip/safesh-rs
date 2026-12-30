//! Static pre-check: analyze a script and run every known exec and open through the policy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use safesh_analyze::{Analysis, AnalyzeOptions, Cwd, OpenKind, Word, analyze};
use safesh_policy::effect::{Access, Decision};
use safesh_policy::policy::Problem;
use safesh_policy::rules::RuleAction;
use safesh_policy::spec::{self, TextKind, is_destructive};

use crate::context::Context;

/// What the pre-check found.
pub struct Evaluation {
    pub analysis: Analysis,
    /// Problems in source order, each with the exec or open it came from.
    pub problems: Vec<(String, Problem)>,
    /// Full argvs of the execs with an ask.
    pub argvs: Vec<Vec<String>>,
    /// An exec with a problem deletes or wipes data.
    pub destructive: bool,
}

impl Evaluation {
    pub fn is_allowed(&self) -> bool {
        self.problems.is_empty()
    }

    /// Cwd to restore after the run, when it is known and differs from `base`.
    pub fn final_cwd(&self, base: &Path) -> Option<PathBuf> {
        if !self.analysis.may_change_cwd {
            return None;
        }
        self.analysis
            .final_cwd
            .clone()
            .filter(|c| c.as_path() != base)
    }
}

/// Whether an exec deletes or wipes data. Unknown words count as written.
fn exec_is_destructive(argv: &[Word]) -> bool {
    let argv: Vec<String> = argv
        .iter()
        .map(|(Word::Known(s) | Word::Unknown(s))| s.clone())
        .collect();
    is_destructive(&argv)
}

/// Whether any command in `script` deletes or wipes data. `true` when it can't be parsed.
pub fn script_is_destructive(script: &str) -> bool {
    analyze(script, &AnalyzeOptions::default()).map_or(true, |a| {
        a.execs
            .iter()
            .any(|e| !e.builtin && !e.function && exec_is_destructive(&e.argv))
    })
}

fn known(w: &Word) -> Option<&str> {
    match w {
        Word::Known(s) => Some(s),
        Word::Unknown(_) => None,
    }
}

/// Whether no list can clear this problem. Approving it covers this exact argv in this run.
pub fn is_ask((_, p): &(String, Problem)) -> bool {
    matches!(
        p,
        Problem::Ask(_)
            | Problem::Rule {
                action: RuleAction::Ask,
            }
    )
}

/// What stops an exec, each with the command it came from. This includes shell text in its
/// arguments, such as the command of a new tmux window.
pub fn exec_problems(
    ctx: &Context,
    argv: &[String],
    program: Option<&Path>,
    cwd: &Path,
) -> Vec<(String, Problem)> {
    let name = argv.first().cloned().unwrap_or_default();
    let mut found: Vec<_> = ctx
        .policy
        .check_exec(argv, program, cwd)
        .into_iter()
        .map(|p| (name.clone(), p))
        .collect();
    for t in spec::texts(argv) {
        let dir = t
            .dir
            .as_ref()
            .map_or_else(|| cwd.to_path_buf(), |d| cwd.join(d));
        match (t.kind, evaluate_in(ctx, &t.text, &dir)) {
            (TextKind::Line, Ok(ev)) => found.extend(ev.problems),
            (TextKind::Line, Err(_)) => {
                found.push((
                    name.clone(),
                    Problem::Ask(format!("{name}: cannot read the command it runs")),
                ));
            }
            (TextKind::Typed, ev) => found.extend(typed_problems(ctx, &name, &t.text, &dir, ev)),
        }
    }
    if ctx.config.once_argvs.iter().any(|a| a == argv) {
        found.retain(|f| !is_ask(f));
    }
    found
}

/// Text typed into a tmux window. It may be a command, an answer such as `y`, or a message, so
/// a name that is no program is fine. safesh can't follow what it starts, so a script asks.
fn typed_problems(
    ctx: &Context,
    name: &str,
    text: &str,
    cwd: &Path,
    ev: Result<Evaluation, String>,
) -> Vec<(String, Problem)> {
    let ask = |why: &str| {
        (
            name.to_string(),
            Problem::Ask(format!("{name} send-keys: {why}")),
        )
    };
    let Ok(ev) = ev else {
        return if spec::names_destructive(text) {
            vec![ask(
                "cannot read the text, and it names a command that deletes",
            )]
        } else {
            Vec::new()
        };
    };
    let mut found: Vec<_> = ev
        .problems
        .into_iter()
        .filter(|(_, p)| match p {
            Problem::Run { command, .. } => ctx.policy.finds_program(command, cwd),
            _ => true,
        })
        .collect();
    for exec in &ev.analysis.execs {
        let argv: Vec<String> = exec
            .argv
            .iter()
            .map(|(Word::Known(s) | Word::Unknown(s))| s.clone())
            .collect();
        let Some(prog) = argv.first() else { continue };
        let unknown = exec.argv.iter().any(|w| known(w).is_none());
        let sources = exec.builtin && matches!(prog.as_str(), "source" | ".") && argv.len() > 1;
        let shell = spec::is_shell(safesh_policy::paths::command_name(prog))
            && argv[1..].iter().any(|a| !a.starts_with('-') || a == "-c");
        let script = safesh_policy::paths::has_path_sep(prog)
            && ctx.policy.finds_program(prog, cwd)
            && ctx.policy.is_agent_script(Path::new(prog), cwd);
        if sources || shell || script || !spec::takeovers(&argv).is_empty() {
            found.push(ask(&format!(
                "`{}` starts a script it can't check",
                argv.join(" ")
            )));
        } else if unknown && !exec.builtin && is_destructive(&argv) {
            found.push(ask(&format!(
                "cannot tell what `{}` deletes",
                argv.join(" ")
            )));
        }
    }
    found
}

pub fn evaluate(ctx: &Context, script: &str) -> Result<Evaluation, String> {
    evaluate_in(ctx, script, &ctx.base_cwd)
}

fn evaluate_in(ctx: &Context, script: &str, cwd: &Path) -> Result<Evaluation, String> {
    let mut env = BTreeMap::new();
    env.insert(
        "HOME".to_string(),
        ctx.host.home.to_string_lossy().into_owned(),
    );
    let opts = AnalyzeOptions {
        base_cwd: cwd.to_path_buf(),
        env,
    };
    let analysis = analyze(script, &opts).map_err(|e| e.to_string())?;
    let mut problems = Vec::new();
    let mut argvs = Vec::new();
    let mut destructive = false;

    for exec in &analysis.execs {
        if exec.builtin || exec.function {
            continue;
        }
        // Unknown name or cwd: the runtime gate decides.
        let (Some(name), Cwd::Known(cwd)) = (exec.argv.first().and_then(known), &exec.cwd) else {
            continue;
        };
        let argv: Option<Vec<String>> = exec
            .argv
            .iter()
            .map(|w| known(w).map(str::to_string))
            .collect();
        let found = match argv {
            Some(argv) => {
                let found = exec_problems(ctx, &argv, None, cwd);
                argvs.extend(found.iter().any(is_ask).then_some(argv));
                found
            }
            // Some arguments are unknown: check the program now, its paths at runtime.
            None => match ctx.policy.check_run(name, cwd) {
                d if d.is_allow() => Vec::new(),
                decision => vec![(
                    name.to_string(),
                    Problem::Run {
                        command: name.to_string(),
                        decision,
                    },
                )],
            },
        };
        destructive |= !found.is_empty() && exec_is_destructive(&exec.argv);
        problems.extend(found);
    }

    // Pipeline-shaped rules such as `curl ** | sh` need the whole pipeline.
    for stages in &analysis.pipelines {
        let stages: Option<Vec<Vec<String>>> = stages
            .iter()
            .map(|&i| {
                let exec = analysis.execs.get(i)?;
                exec.argv
                    .iter()
                    .map(|w| known(w).map(str::to_string))
                    .collect()
            })
            .collect();
        let Some(stages) = stages else { continue };
        if let Some(action @ (RuleAction::Ask | RuleAction::Deny)) =
            ctx.policy.check_pipeline(&stages)
        {
            let what = stages
                .iter()
                .filter_map(|a| a.first().cloned())
                .collect::<Vec<_>>()
                .join(" | ");
            problems.push((what, Problem::Rule { action }));
        }
    }

    for open in &analysis.opens {
        let (Some(path), Cwd::Known(cwd)) = (known(&open.path), &open.cwd) else {
            continue;
        };
        let access = match open.kind {
            OpenKind::Source => Access::Read,
            OpenKind::Redirect => open.access,
        };
        let decision = ctx.policy.check_path(Path::new(path), cwd, access);
        if !decision.is_allow() {
            let resolved = match &decision {
                Decision::Allow { resolved }
                | Decision::Ask { resolved, .. }
                | Decision::Deny { resolved, .. } => resolved.clone(),
            };
            problems.push((
                path.to_string(),
                Problem::Path {
                    path: resolved,
                    access,
                    decision,
                },
            ));
        }
    }
    Ok(Evaluation {
        analysis,
        problems,
        argvs,
        destructive,
    })
}
