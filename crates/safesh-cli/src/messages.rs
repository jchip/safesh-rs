//! User-facing denial text for the runtime gate.

use std::fmt::Write as _;

/// Why a delete or move is refused outright. Goes in [`denied`].
pub const DANGEROUS_DELETE: &str = "removes a protected directory: /, home, a workspace root, \
    the temp dir, a system dir, or one that holds a protected path";

/// Why a delete or move outside the workspace is refused. Goes in [`denied`].
pub const DELETE_OUTSIDE: &str = "deletes are allowed only inside a workspace root, a temp dir or \
    a path in permissions.write";

/// A command that needs approval, with the retry menu.
pub fn blocked(commands: &[String], pending_id: &str, reasons: &[String]) -> String {
    let mut msg = safesh_hooks::blocked_message(commands, pending_id);
    for r in reasons {
        let _ = write!(msg, "\nNOTE: {r}");
    }
    msg
}

/// A path that needs approval, with the retry-path menu.
pub fn path_blocked(path: &str, write: bool, is_dir: bool, pending_id: &str) -> String {
    safesh_hooks::path_blocked_message(path, write, is_dir, pending_id)
}

/// A denial approval can't fix, or one with nothing to retry.
pub fn denied(what: &str, reasons: &[String]) -> String {
    if reasons.is_empty() {
        format!("[SAFESH] DENIED: {what}")
    } else {
        format!("[SAFESH] DENIED: {what} ({})", reasons.join("; "))
    }
}
