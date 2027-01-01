//! `safesh hook claude` on a `PermissionRequest`: sends Claude's own permission prompt to every
//! available approval channel. Claude shows its terminal prompt at the same time, and the first
//! answer wins. When the terminal answers first, Claude kills the hook, and the hook takes the
//! prompt off the channels before it exits. With no answer the hook prints nothing, so the
//! terminal prompt is left.

use std::path::Path;
use std::time::{Duration, Instant};

use safesh_policy::config::ApprovalConfig;
use safesh_policy::host::HostEnv;
use safesh_policy::policy::load_session_config;

use serde_json::{Value, json};

use crate::approval::{self, Choice, Prompt, Request};
use crate::evaluate::script_is_destructive;
use crate::{cache, trace};

/// Tools whose prompt asks the user a question rather than for a yes or no. They stay in the
/// terminal.
const TERMINAL_ONLY: &[&str] = &["AskUserQuestion", "ExitPlanMode"];
/// Most characters of tool input sent to the app.
const MAX_DETAIL: usize = 32 * 1024;

pub fn is_permission_request(stdin: &str) -> bool {
    serde_json::from_str::<Value>(stdin).is_ok_and(|v| v["hook_event_name"] == "PermissionRequest")
}

pub fn run(stdin: &str, budget: Duration) -> u8 {
    let Ok(root) = serde_json::from_str::<Value>(stdin) else {
        return 0;
    };
    let Some(mut prompt) = prompt(&root) else {
        return 0;
    };
    let host = HostEnv::from_process();
    let env = approval::Env::from_process(&host.state_dir);
    (prompt.tmux, prompt.pane) = approval::tmux_place(&env);
    let cwd = Path::new(&prompt.cwd);
    let cfg = load_session_config(cwd, prompt.session.as_deref(), &host)
        .ok()
        .and_then(|l| l.config.approval);
    let cfg = ApprovalConfig::resolved(cfg.as_ref());
    let timing = approval::Timing {
        show: cfg.timeout.min(budget),
        give_up_at: Instant::now() + budget,
    };
    let signals = approval::SignalStop::install();
    let choice = approval::ask_user(
        &cfg.channels,
        &env,
        &prompt,
        timing,
        &cfg.sound,
        signals.flag(),
    );
    drop(signals);
    trace::event("permission.answer", json!({ "choice": choice }));
    if let Some(out) = output(choice, root.get("permission_suggestions")) {
        print!("{out}");
    }
    0
}

fn prompt(root: &Value) -> Option<Prompt> {
    let tool = root.get("tool_name")?.as_str()?;
    if TERMINAL_ONLY.contains(&tool) {
        return None;
    }
    let input = root.get("tool_input").unwrap_or(&Value::Null);
    let detail = match input.get("command").and_then(Value::as_str) {
        Some(c) if tool == "Bash" => c.to_string(),
        _ => serde_json::to_string_pretty(input).unwrap_or_default(),
    };
    // Claude shows the hook's rewrite, so look at the script it runs. A retry approves a
    // blocked command, which only the user may do.
    let destructive = tool == "Bash"
        && (detail.contains("safesh retry")
            || script_is_destructive(&detail)
            || cached_script(&detail).is_some_and(|s| script_is_destructive(&s)));
    let remember = root
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let text = |k: &str| root.get(k).and_then(Value::as_str).map(str::to_string);
    Some(Prompt {
        id: safesh_approval::nonce(),
        cwd: text("cwd").unwrap_or_default(),
        request: Request::Tool {
            tool: tool.to_string(),
            detail: clip(detail),
            remember,
        },
        tmux: None,
        session: text("session_id"),
        pane: None,
        destructive,
    })
}

/// The cached script that a `safesh run --id <id>` command runs.
fn cached_script(command: &str) -> Option<String> {
    let id = command
        .split_once(" run --id ")?
        .1
        .split_whitespace()
        .next()?;
    cache::load(&HostEnv::from_process(), id).ok()
}

fn clip(s: String) -> String {
    match s.char_indices().nth(MAX_DETAIL) {
        Some((i, _)) => format!("{}\n… (cut)", &s[..i]),
        None => s,
    }
}

/// Hook stdout for the user's answer. `None` prints nothing, so the terminal prompt stays.
/// "Allow for session" saves the rules Claude suggested, for this session only.
fn output(choice: Option<Choice>, suggestions: Option<&Value>) -> Option<String> {
    let decision = match choice? {
        Choice::Deny => json!({
            "behavior": "deny",
            "message": "The user denied this in a safesh approval prompt.",
        }),
        Choice::Session => {
            let mut rules = suggestions
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for r in rules.iter_mut().filter_map(Value::as_object_mut) {
                r.insert("destination".into(), json!("session"));
            }
            json!({ "behavior": "allow", "updatedPermissions": rules })
        }
        Choice::Once | Choice::Project | Choice::Global => json!({ "behavior": "allow" }),
    };
    let out = json!({
        "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision },
    });
    Some(format!("{out}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(tool: &str, tool_input: &Value, suggestions: &Value) -> Value {
        json!({
            "session_id": "s-1",
            "cwd": "/p",
            "hook_event_name": "PermissionRequest",
            "tool_name": tool,
            "tool_input": tool_input,
            "permission_suggestions": suggestions,
        })
    }

    #[test]
    fn detects_the_event() {
        assert!(is_permission_request(
            r#"{"hook_event_name":"PermissionRequest"}"#
        ));
        assert!(!is_permission_request(
            r#"{"hook_event_name":"PreToolUse"}"#
        ));
        assert!(!is_permission_request("not json"));
    }

    #[test]
    fn bash_shows_the_command_and_others_show_json() {
        let p = prompt(&input("Bash", &json!({"command": "rm -rf x"}), &json!([]))).unwrap();
        assert_eq!(p.cwd, "/p");
        assert_eq!(p.session.as_deref(), Some("s-1"));
        assert_eq!(
            p.request,
            Request::Tool {
                tool: "Bash".into(),
                detail: "rm -rf x".into(),
                remember: false
            }
        );
        let p = prompt(&input(
            "Write",
            &json!({"file_path": "/p/a.txt", "content": "hi"}),
            &json!([{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]),
        ))
        .unwrap();
        let Request::Tool {
            detail, remember, ..
        } = p.request
        else {
            panic!("not a tool request");
        };
        assert!(detail.contains("\"file_path\": \"/p/a.txt\""), "{detail}");
        assert!(remember);
    }

    #[test]
    fn destructive_commands_are_marked() {
        let marked = |c: &str| {
            prompt(&input("Bash", &json!({ "command": c }), &json!([])))
                .unwrap()
                .destructive
        };
        assert!(marked("cd x && rm -rf y"));
        assert!(marked("safesh retry-path --id=1 --choice=w1"));
        assert!(!marked("make test"));
    }

    #[test]
    fn questions_stay_in_the_terminal() {
        assert!(prompt(&input("AskUserQuestion", &json!({}), &json!([]))).is_none());
        assert!(prompt(&input("ExitPlanMode", &json!({}), &json!([]))).is_none());
    }

    #[test]
    fn long_input_is_cut() {
        let p = prompt(&input(
            "Bash",
            &json!({"command": "x".repeat(MAX_DETAIL + 10)}),
            &json!([]),
        ))
        .unwrap();
        let Request::Tool { detail, .. } = p.request else {
            panic!("not a tool request");
        };
        assert!(detail.ends_with("… (cut)"));
    }

    fn decision(choice: Option<Choice>, suggestions: &Value) -> Option<Value> {
        output(choice, Some(suggestions)).map(|s| {
            let v: Value = serde_json::from_str(&s).unwrap();
            assert_eq!(
                v["hookSpecificOutput"]["hookEventName"],
                "PermissionRequest"
            );
            v["hookSpecificOutput"]["decision"].clone()
        })
    }

    #[test]
    fn answers_map_to_decisions() {
        let rules = json!([
            {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "make:*"}],
             "behavior": "allow", "destination": "localSettings"}
        ]);
        assert_eq!(decision(None, &rules), None);
        assert_eq!(
            decision(Some(Choice::Once), &rules),
            Some(json!({"behavior": "allow"}))
        );
        let deny = decision(Some(Choice::Deny), &rules).unwrap();
        assert_eq!(deny["behavior"], "deny");
        let session = decision(Some(Choice::Session), &rules).unwrap();
        assert_eq!(session["behavior"], "allow");
        assert_eq!(session["updatedPermissions"][0]["destination"], "session");
        assert_eq!(
            session["updatedPermissions"][0]["rules"][0]["ruleContent"],
            "make:*"
        );
    }
}
