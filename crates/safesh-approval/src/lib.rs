//! Approval prompt types shared by the `safesh` hook and the `safesh-dash` app.

pub mod dash;

use safesh_policy::state::pending::PathOperation;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// What the user is asked to approve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Request {
    Command {
        /// Command names to grant.
        commands: Vec<String>,
        /// The agent's full command line, shown for context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
    },
    Path {
        path: String,
        op: PathOperation,
        /// The agent's command that touches the path, shown for context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
    },
    /// A Claude Code permission prompt for any tool, sent by its `PermissionRequest` hook.
    Tool {
        tool: String,
        /// The tool's input as text: the command for Bash, else pretty JSON.
        detail: String,
        /// Claude offered rules that stop it asking again, so "Allow for session" is offered.
        remember: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompt {
    /// Pending id. Also names the prompt and answer files, so it must pass `check_id`.
    pub id: String,
    pub cwd: String,
    pub request: Request,
    /// The agent's tmux pane as `session:window (name)`, so the user knows who is asking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux: Option<String>,
    /// The agent's session id. The app shows each session's prompts in its own tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Choice {
    Once,
    Project,
    Session,
    Global,
    Deny,
}

impl Request {
    /// Choices offered, in display order. Paths have no global scope, like `retry-path`.
    #[must_use]
    pub fn choices(&self) -> &'static [Choice] {
        match self {
            Self::Command { .. } => &[
                Choice::Once,
                Choice::Project,
                Choice::Session,
                Choice::Global,
                Choice::Deny,
            ],
            Self::Path { .. } => &[Choice::Once, Choice::Session, Choice::Project, Choice::Deny],
            Self::Tool { remember: true, .. } => &[Choice::Once, Choice::Session, Choice::Deny],
            Self::Tool { .. } => &[Choice::Once, Choice::Deny],
        }
    }

    /// Fixed one-line title. Never built from agent text.
    #[must_use]
    pub fn title(&self) -> &'static str {
        match self {
            Self::Command { .. } => "safesh: allow these commands?",
            Self::Path {
                op: PathOperation::Read,
                ..
            } => "safesh: allow reading this path?",
            Self::Path { .. } => "safesh: allow writing this path?",
            Self::Tool { .. } => "Claude: allow this tool call?",
        }
    }
}

impl Choice {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Once => "Allow once",
            Self::Project => "Always allow (this project)",
            Self::Session => "Allow for session",
            Self::Deny => "Deny",
            Self::Global => "Always allow (all projects)",
        }
    }
}

/// Numbered labels as shown in every channel: `"1. Allow once"`.
#[must_use]
pub fn numbered_labels(req: &Request) -> Vec<String> {
    req.choices()
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{}. {}", i + 1, c.label()))
        .collect()
}

/// Maps a picked label (as a channel returns it) back to a choice.
#[must_use]
pub fn choice_from_label(req: &Request, label: &str) -> Option<Choice> {
    let label = label.trim();
    numbered_labels(req)
        .iter()
        .position(|l| l == label)
        .map(|i| req.choices()[i])
}

/// Lines with at most this many characters, and at most `MAX_LINES` of them, are shown.
const MAX_LINE: usize = 200;
const MAX_LINES: usize = 8;

/// Body text: the agent's commands, or the path and its command. Plain and truncated.
#[must_use]
pub fn body_lines(prompt: &Prompt) -> Vec<String> {
    let items: Vec<String> = match &prompt.request {
        Request::Command { commands, command } => {
            let mut v = commands.clone();
            v.extend(command.iter().map(|c| format!("command: {c}")));
            v
        }
        Request::Path { path, command, .. } => {
            let mut v = vec![format!("path: {path}")];
            v.extend(command.iter().map(|c| format!("command: {c}")));
            v
        }
        Request::Tool { tool, detail, .. } => vec![format!("tool: {tool}"), detail.clone()],
    };
    let mut out: Vec<String> = items
        .iter()
        .flat_map(|s| s.lines().map(str::to_string).collect::<Vec<_>>())
        .map(|l| clip(&l))
        .collect();
    if out.len() > MAX_LINES {
        let more = out.len() - (MAX_LINES - 1);
        out.truncate(MAX_LINES - 1);
        out.push(format!("+{more} more"));
    }
    out.push(String::new());
    out.push(format!("in {}", clip(&prompt.cwd)));
    if let Some(t) = &prompt.tmux {
        out.push(format!("tmux: {}", clip(t)));
    }
    out
}

fn clip(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    if s.chars().count() <= MAX_LINE {
        return s;
    }
    let mut t: String = s.chars().take(MAX_LINE - 1).collect();
    t.push('…');
    t
}

/// 32 random hex chars. An answer must carry its prompt's nonce.
#[must_use]
pub fn nonce() -> String {
    let mut b = [0u8; 16];
    #[cfg(unix)]
    let filled = {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut b))
            .is_ok()
    };
    #[cfg(not(unix))]
    let filled = false;

    if !filled {
        b = fallback_nonce_bytes();
    }
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

fn fallback_nonce_bytes() -> [u8; 16] {
    use sha2::{Digest, Sha256};
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut h = Sha256::new();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    h.update(nanos.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(n.to_le_bytes());
    h.update(RandomState::new().hash_one(n).to_le_bytes());
    h.update(RandomState::new().hash_one(nanos).to_le_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize()[..16]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_is_32_hex_chars_and_unique() {
        let a = nonce();
        let b = nonce();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_ne!(fallback_nonce_bytes(), fallback_nonce_bytes());
    }
}
