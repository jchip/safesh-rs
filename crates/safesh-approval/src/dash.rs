//! Files the hook and a dashboard app share: `safesh-dash` under `<state>/approvals-dash/`,
//! and `safesh-tui` under `<state>/approvals-tui/`. Both apps speak the same protocol.
//!
//! The app holds an OS lock on `app.lock` while it runs. On Unix it also listens on `dash.sock`:
//! the hook sends one [`SockRequest`] line and waits on the connection for one [`SockAnswer`]
//! line. Closing the connection means no answer. When the hook can't connect, it writes
//! `<id>.prompt.json`, and the app answers with `<id>.answer.json`, carrying the prompt's nonce.
//! The state dir is on the deny-write list, so the agent's shell can't write answers.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use safesh_policy::compat::fs::{DirBuilderExt, OpenOptionsExt};
use safesh_policy::state::temp::check_id;
use serde::{Deserialize, Serialize};

use crate::{Choice, Prompt};

const PROMPT_EXT: &str = ".prompt.json";

/// Which dashboard app. Each has its own dir, lock and socket, so both can run at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    /// `safesh-dash`, the desktop app.
    Dash,
    /// `safesh-tui`, the terminal app.
    Tui,
}

#[must_use]
pub fn dir(state_dir: &Path, app: App) -> PathBuf {
    state_dir.join(match app {
        App::Dash => "approvals-dash",
        App::Tui => "approvals-tui",
    })
}

/// A waiting prompt, as the hook wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptFile {
    pub prompt: Prompt,
    pub nonce: String,
    /// When the hook wrote it, in ms since the Unix epoch. The queue is sorted by this.
    pub arrived_ms: u64,
    /// When the hook stops waiting, in ms since the Unix epoch.
    pub deadline_ms: u64,
}

/// What the hook sends on the socket, as one JSON line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SockRequest {
    pub prompt: Prompt,
    /// When the hook stops waiting, in ms since the Unix epoch.
    pub deadline_ms: u64,
}

/// What the app sends back on the socket, as one JSON line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SockAnswer {
    pub choice: Choice,
}

#[derive(Serialize, Deserialize)]
struct AnswerFile {
    nonce: String,
    choice: Choice,
}

fn prompt_path(state_dir: &Path, app: App, id: &str) -> PathBuf {
    dir(state_dir, app).join(format!("{id}{PROMPT_EXT}"))
}

fn answer_path(state_dir: &Path, app: App, id: &str) -> PathBuf {
    dir(state_dir, app).join(format!("{id}.answer.json"))
}

/// Where the app listens on Unix.
#[must_use]
pub fn socket_path(state_dir: &Path, app: App) -> PathBuf {
    dir(state_dir, app).join("dash.sock")
}

fn lock_path(state_dir: &Path, app: App) -> PathBuf {
    dir(state_dir, app).join("app.lock")
}

#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn ensure_dir(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    safesh_policy::compat::restrict_dir(dir)
}

/// Writes through a temp file and a rename, so a reader never sees half a file.
fn write_atomic(dir: &Path, path: &Path, body: &[u8]) -> Option<()> {
    let tmp = dir.join(format!(".{}.tmp", crate::nonce()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .ok()?;
    if f.write_all(body).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    drop(f);
    fs::rename(&tmp, path).ok()
}

/// Held by the app while it runs. Dropping it, or the app dying, frees the lock.
pub struct AppLock {
    _file: File,
}

/// Takes the app lock. `None` if another app holds it or the dir can't be made.
#[must_use]
pub fn lock_app(state_dir: &Path, app: App) -> Option<AppLock> {
    ensure_dir(&dir(state_dir, app)).ok()?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(state_dir, app))
        .ok()?;
    file.try_lock().ok()?;
    Some(AppLock { _file: file })
}

/// Whether an app holds the lock right now.
#[must_use]
pub fn app_running(state_dir: &Path, app: App) -> bool {
    let Ok(file) = OpenOptions::new()
        .write(true)
        .open(lock_path(state_dir, app))
    else {
        return false;
    };
    // Taking the lock means nobody holds it. It is freed again when `file` drops.
    file.try_lock().is_err()
}

/// Hook side: queues `prompt` and returns the nonce its answer must carry.
#[must_use]
pub fn write_prompt(
    state_dir: &Path,
    app: App,
    prompt: &Prompt,
    deadline_ms: u64,
) -> Option<String> {
    check_id(&prompt.id).ok()?;
    let d = dir(state_dir, app);
    ensure_dir(&d).ok()?;
    clear(state_dir, app, &prompt.id);
    let file = PromptFile {
        prompt: prompt.clone(),
        nonce: crate::nonce(),
        arrived_ms: now_ms(),
        deadline_ms,
    };
    let body = serde_json::to_vec(&file).ok()?;
    write_atomic(&d, &prompt_path(state_dir, app, &prompt.id), &body)?;
    Some(file.nonce)
}

/// Hook side: the answer, if one with the right nonce is there. Leaves the files in place.
#[must_use]
pub fn read_answer(state_dir: &Path, app: App, id: &str, nonce: &str) -> Option<Choice> {
    let a: AnswerFile =
        serde_json::from_slice(&fs::read(answer_path(state_dir, app, id)).ok()?).ok()?;
    (a.nonce == nonce).then_some(a.choice)
}

/// Removes a prompt and its answer.
pub fn clear(state_dir: &Path, app: App, id: &str) {
    if check_id(id).is_err() {
        return;
    }
    let _ = fs::remove_file(prompt_path(state_dir, app, id));
    let _ = fs::remove_file(answer_path(state_dir, app, id));
}

/// App side: prompts still waiting, oldest first. Prompts past their deadline are removed.
#[must_use]
pub fn list_prompts(state_dir: &Path, app: App) -> Vec<PromptFile> {
    let Ok(entries) = fs::read_dir(dir(state_dir, app)) else {
        return Vec::new();
    };
    let now = now_ms();
    let mut out: Vec<PromptFile> = entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let id = name.strip_suffix(PROMPT_EXT)?;
            check_id(id).ok()?;
            let body = fs::read(prompt_path(state_dir, app, id)).ok()?;
            let p: PromptFile = serde_json::from_slice(&body).ok()?;
            if p.prompt.id != id {
                return None;
            }
            if p.deadline_ms <= now {
                clear(state_dir, app, id);
                return None;
            }
            // Answered, and the hook hasn't picked it up yet.
            if answer_path(state_dir, app, id).exists() {
                return None;
            }
            Some(p)
        })
        .collect();
    out.sort_by(|a, b| (a.arrived_ms, &a.prompt.id).cmp(&(b.arrived_ms, &b.prompt.id)));
    out
}

/// App side: answers a prompt.
#[must_use]
pub fn write_answer(
    state_dir: &Path,
    app: App,
    id: &str,
    nonce: &str,
    choice: Choice,
) -> Option<()> {
    check_id(id).ok()?;
    let body = serde_json::to_vec(&AnswerFile {
        nonce: nonce.to_string(),
        choice,
    })
    .ok()?;
    write_atomic(
        &dir(state_dir, app),
        &answer_path(state_dir, app, id),
        &body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Request;

    fn prompt(id: &str) -> Prompt {
        Prompt {
            id: id.into(),
            cwd: "/p".into(),
            request: Request::Command {
                commands: vec!["curl".into()],
                command: None,
            },
            tmux: None,
            session: None,
            pane: None,
            destructive: false,
        }
    }

    #[test]
    fn lock_shows_app_running() {
        let t = tempfile::tempdir().unwrap();
        assert!(!app_running(t.path(), App::Dash));
        let lock = lock_app(t.path(), App::Dash).unwrap();
        assert!(app_running(t.path(), App::Dash));
        assert!(
            lock_app(t.path(), App::Dash).is_none(),
            "a second app must not start"
        );
        assert!(
            !app_running(t.path(), App::Tui),
            "each app has its own lock"
        );
        drop(lock);
        assert!(!app_running(t.path(), App::Dash));
    }

    #[test]
    fn round_trip_needs_the_nonce() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let nonce = write_prompt(s, App::Dash, &prompt("a1"), now_ms() + 60_000).unwrap();
        let listed = list_prompts(s, App::Dash);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].nonce, nonce);
        assert!(read_answer(s, App::Dash, "a1", &nonce).is_none());

        write_answer(s, App::Dash, "a1", "wrong", Choice::Once).unwrap();
        assert!(read_answer(s, App::Dash, "a1", &nonce).is_none());
        write_answer(s, App::Dash, "a1", &nonce, Choice::Project).unwrap();
        assert_eq!(
            read_answer(s, App::Dash, "a1", &nonce),
            Some(Choice::Project)
        );
        assert!(
            list_prompts(s, App::Dash).is_empty(),
            "answered prompts leave the queue"
        );

        clear(s, App::Dash, "a1");
        assert!(fs::read_dir(dir(s, App::Dash)).unwrap().all(|e| {
            let n = e.unwrap().file_name();
            n == "app.lock" || !n.to_string_lossy().contains("a1")
        }));
    }

    #[test]
    fn queue_is_oldest_first_and_drops_expired() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path();
        let later = now_ms() + 60_000;
        let _ = write_prompt(s, App::Dash, &prompt("b"), later).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let _ = write_prompt(s, App::Dash, &prompt("a"), later).unwrap();
        let _ = write_prompt(s, App::Dash, &prompt("old"), now_ms()).unwrap();
        let ids: Vec<String> = list_prompts(s, App::Dash)
            .into_iter()
            .map(|p| p.prompt.id)
            .collect();
        assert_eq!(ids, ["b", "a"]);
        assert!(!prompt_path(s, App::Dash, "old").exists());
    }
}
