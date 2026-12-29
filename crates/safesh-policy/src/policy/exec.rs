//! Whole-exec decisions: run check, spec-table paths and argv rules together.

use std::path::{Path, PathBuf};

use super::{Policy, is_hard_denied_command};
use crate::effect::{Access, Decision, Reason};
use crate::paths::{has_path_sep, resolve_lexical};
use crate::rules::{self, RuleAction};
use crate::spec::{self, Item};

/// One reason an exec is not allowed outright.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The program is not allowed, or not found.
    Run { command: String, decision: Decision },
    /// A path argument is outside the allow lists or on a deny list.
    Path {
        path: PathBuf,
        access: Access,
        decision: Decision,
    },
    /// An argv rule said ask or deny.
    Rule { action: RuleAction },
    /// The spec table always asks for this shape.
    Ask(String),
}

impl Problem {
    /// A problem approval can't fix: a deny-list or deny-rule hit, or a missing program.
    #[must_use]
    pub fn is_hard(&self) -> bool {
        match self {
            Self::Run { decision, .. } | Self::Path { decision, .. } => {
                matches!(decision, Decision::Deny { .. })
            }
            Self::Rule { action } => *action == RuleAction::Deny,
            Self::Ask(_) => false,
        }
    }
}

fn path_problem(decision: Decision, access: Access) -> Option<Problem> {
    let path = match &decision {
        Decision::Allow { .. } => return None,
        Decision::Ask { resolved, .. } | Decision::Deny { resolved, .. } => resolved.clone(),
    };
    Some(Problem::Path {
        path,
        access,
        decision,
    })
}

impl Policy {
    /// Decides one exec. `program` is the path the shell resolved, when known; it replaces
    /// `argv[0]` for the outer run check (D2). An empty result means allowed.
    #[must_use]
    pub fn check_exec(&self, argv: &[String], program: Option<&Path>, cwd: &Path) -> Vec<Problem> {
        let mut problems = Vec::new();
        let rule = rules::evaluate(&self.rules, argv);
        let (items, commands) = spec::interpret_for_policy(argv);
        let mut outer = true;
        for item in items {
            let is_starter = matches!(item, Item::Starter(_));
            let (name, script) = match item {
                Item::Run(name) | Item::Starter(name) => (name, None),
                Item::RunScript { program, script } => (program, Some(script)),
                Item::Path { path, access } => {
                    let decision = self.check_path(Path::new(&path), cwd, access);
                    problems.extend(path_problem(decision, access));
                    continue;
                }
                Item::Delete { path, filtered } => {
                    let decision = self.check_delete(Path::new(&path), cwd, filtered);
                    problems.extend(path_problem(decision, Access::Write));
                    continue;
                }
                Item::Ask(reason) => {
                    problems.push(Problem::Ask(reason));
                    continue;
                }
            };
            let is_outer = std::mem::take(&mut outer) && argv.first() == Some(&name);
            let target = match program {
                Some(p) if is_outer => p.to_string_lossy().into_owned(),
                _ => name.clone(),
            };
            // Its command is checked instead. A path counts only as the program PATH has (D2).
            if is_starter
                && (!has_path_sep(&target)
                    || self
                        .resolves_by_name(&resolve_lexical(&cwd.to_string_lossy(), &target), cwd))
            {
                continue;
            }
            if is_outer
                && !is_hard_denied_command(&target)
                && rule == Some(RuleAction::Allow)
                && self.allow_rule_covers(argv, &target, cwd)
            {
                continue;
            }
            let decision = self.check_run(&target, cwd);
            if decision.is_allow() {
                continue;
            }
            // An interpreter with a script file is judged by the script.
            if let Some((script, decision)) =
                script.and_then(|s| self.check_script(&target, &s, cwd))
            {
                if !decision.is_allow() {
                    problems.push(Problem::Run {
                        command: script,
                        decision,
                    });
                }
                continue;
            }
            // Ask about a bare name by that name when PATH gives this program for it.
            // A name grant covers its PATH program (D2) and the pre-check's bare
            // name; a grant of the full path covers only the path.
            let command =
                if target != name && !has_path_sep(&name) && self.resolves_by_name(&target, cwd) {
                    name
                } else {
                    target
                };
            problems.push(Problem::Run { command, decision });
        }
        // A wrapper's allow rule must not hide a restriction on the command it starts.
        // Inner allow rules do not grant permission to the wrapper or to another executable.
        let restriction = rule
            .into_iter()
            .chain(commands.iter().filter_map(|cmd| {
                if cmd.unknown_tail {
                    rules::evaluate_unknown_tail(&self.rules, &cmd.argv)
                } else {
                    rules::evaluate(&self.rules, &cmd.argv)
                }
            }))
            .max();
        if let Some(action @ (RuleAction::Ask | RuleAction::Deny)) = restriction {
            problems.push(Problem::Rule { action });
        }
        problems
    }

    /// The run decision for `interpreter`'s script, made absolute, in place of the interpreter's
    /// own. It decides like running the file directly: project roots, scratchpad, grants. A
    /// missing operand counts when it looks like a script path, since the same command may write
    /// it first. `None` for a dir, for a missing operand that doesn't look like a script, or when
    /// `interpreter` is a path other than the program its name finds on PATH (D2).
    fn check_script(
        &self,
        interpreter: &str,
        script: &str,
        cwd: &Path,
    ) -> Option<(String, Decision)> {
        let cwd_s = cwd.to_string_lossy();
        if has_path_sep(interpreter)
            && !self.resolves_by_name(&resolve_lexical(&cwd_s, interpreter), cwd)
        {
            return None;
        }
        let abs = resolve_lexical(&cwd_s, script);
        let path = Path::new(&abs);
        let missing = !path.exists();
        if (missing && !looks_like_script(script)) || (!missing && !path.is_file()) {
            return None;
        }
        let decision = match self.check_run(&abs, cwd) {
            // Not written yet. The gate checks it again right before it runs.
            Decision::Deny {
                resolved,
                reason: Reason::NotFound,
            } if missing => Decision::Allow { resolved },
            d => d,
        };
        Some((abs, decision))
    }

    /// Whether an allow rule may stand in for the run check of `target`. Rules match `argv[0]` by
    /// basename, so on its own a `git` rule would let `/any/dir/git` run. It covers only the
    /// program the rule is about (D2):
    /// - a bare name: the runtime check sees it again as the resolved path;
    /// - the program the session's PATH finds for that name;
    /// - a path an allow rule spells out itself.
    fn allow_rule_covers(&self, argv: &[String], target: &str, cwd: &Path) -> bool {
        if !has_path_sep(target) {
            return true;
        }
        let abs = resolve_lexical(&cwd.to_string_lossy(), target);
        if self.resolves_by_name(&abs, cwd) {
            return true;
        }
        let mut literal = argv.to_vec();
        if let Some(first) = literal.first_mut() {
            first.clone_from(&abs);
        }
        rules::evaluate_literal(&self.rules, &literal) == Some(RuleAction::Allow)
    }

    /// Decides a pipeline seen whole by the static pre-check, for `|`-shaped rules.
    #[must_use]
    pub fn check_pipeline(&self, stages: &[Vec<String>]) -> Option<RuleAction> {
        rules::evaluate_pipeline(&self.rules, stages)
    }
}

/// A path-like operand, or one with a JS or TS extension.
fn looks_like_script(operand: &str) -> bool {
    const EXTS: [&str; 8] = ["js", "mjs", "cjs", "ts", "mts", "cts", "jsx", "tsx"];
    has_path_sep(operand)
        || Path::new(operand)
            .extension()
            .is_some_and(|e| EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}
