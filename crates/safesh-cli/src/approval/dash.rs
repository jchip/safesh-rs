//! The `safesh-dash` app: one window that queues every waiting prompt. It is non-modal, like
//! TOA, so several hooks can wait on it at once. The app plays its own sound.

use std::thread::sleep;
use std::time::{Duration, Instant};

use safesh_approval::dash;

use super::{Channel, Choice, Env, Prompt};

const POLL: Duration = Duration::from_millis(100);

pub struct Dash;

impl Channel for Dash {
    fn name(&self) -> &'static str {
        "dashboard"
    }

    fn available(&self, env: &Env) -> bool {
        dash::app_running(&env.state_dir)
    }

    fn is_modal(&self) -> bool {
        false
    }

    fn chimes(&self) -> bool {
        false
    }

    fn ask(&self, env: &Env, prompt: &Prompt, deadline: Instant) -> Option<Choice> {
        let state = &env.state_dir;
        let left = deadline.saturating_duration_since(Instant::now());
        let deadline_ms = dash::now_ms() + u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
        let nonce = dash::write_prompt(state, prompt, deadline_ms)?;
        // Stop early if the app quits, so a later channel can still ask. The last read
        // catches an answer written just before the app quit.
        let read = || dash::read_answer(state, &prompt.id, &nonce);
        let answer = loop {
            if let Some(a) = read() {
                break Some(a);
            }
            if Instant::now() >= deadline || !dash::app_running(state) {
                break read();
            }
            sleep(POLL);
        };
        dash::clear(state, &prompt.id);
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::Request;

    fn setup() -> (tempfile::TempDir, Env, Prompt) {
        let t = tempfile::tempdir().unwrap();
        let env = Env {
            state_dir: t.path().to_path_buf(),
            ..Env::default()
        };
        let prompt = Prompt {
            id: "d1".into(),
            cwd: "/p".into(),
            request: Request::Command {
                commands: vec!["curl".into()],
                command: None,
            },
            tmux: None,
        };
        (t, env, prompt)
    }

    #[test]
    fn answer_from_the_app_is_returned() {
        let (_t, env, prompt) = setup();
        assert!(!Dash.available(&env));
        let lock = dash::lock_app(&env.state_dir).unwrap();
        assert!(Dash.available(&env));
        let state = env.state_dir.clone();
        let app = std::thread::spawn(move || {
            let _lock = lock;
            loop {
                if let Some(p) = dash::list_prompts(&state).pop() {
                    dash::write_answer(&state, &p.prompt.id, &p.nonce, Choice::Session).unwrap();
                    return;
                }
                sleep(Duration::from_millis(10));
            }
        });
        let got = Dash.ask(&env, &prompt, Instant::now() + Duration::from_secs(10));
        app.join().unwrap();
        assert_eq!(got, Some(Choice::Session));
        assert!(dash::list_prompts(&env.state_dir).is_empty());
    }

    #[test]
    fn app_quitting_ends_the_wait() {
        let (_t, env, prompt) = setup();
        let lock = dash::lock_app(&env.state_dir).unwrap();
        let quit = std::thread::spawn(move || {
            sleep(Duration::from_millis(300));
            drop(lock);
        });
        let start = Instant::now();
        let got = Dash.ask(&env, &prompt, Instant::now() + Duration::from_secs(10));
        quit.join().unwrap();
        assert_eq!(got, None);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(dash::list_prompts(&env.state_dir).is_empty());
    }
}
