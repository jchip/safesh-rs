//! The dashboard apps: `safesh-dash` (desktop) and `safesh-tui` (terminal). Each queues every
//! waiting prompt in one view. They are non-modal, like TOA, so several hooks can wait on them
//! at once. The desktop app plays its own sound.
//!
//! The prompt goes over the app's socket when the hook can connect, and through files when not.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use safesh_approval::dash::{self, App};

use super::{Channel, Choice, Env, Prompt};

const POLL: Duration = Duration::from_millis(100);

pub struct Dash(pub App);

impl Channel for Dash {
    fn name(&self) -> &'static str {
        match self.0 {
            App::Dash => "dashboard",
            App::Tui => "tui",
        }
    }

    fn available(&self, env: &Env) -> bool {
        dash::app_running(&env.state_dir, self.0)
    }

    fn is_modal(&self) -> bool {
        false
    }

    fn chimes(&self) -> bool {
        self.0 == App::Tui
    }

    fn ask(
        &self,
        env: &Env,
        prompt: &Prompt,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Option<Choice> {
        // Once the app has the prompt, no answer means no answer. Files are only for a prompt
        // that never reached it, so it doesn't show twice.
        #[cfg(unix)]
        if let Some(conn) = socket::send(&env.state_dir, self.0, prompt, deadline) {
            return socket::wait(&conn, deadline, cancel);
        }
        ask_files(env, self.0, prompt, deadline, cancel)
    }
}

fn deadline_ms(deadline: Instant) -> u64 {
    let left = deadline.saturating_duration_since(Instant::now());
    dash::now_ms().saturating_add(u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(unix)]
mod socket {
    use std::io::{BufRead, BufReader, ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use safesh_approval::dash::{self, App, SockAnswer, SockRequest};

    use super::{Choice, POLL, Prompt, deadline_ms};

    /// Connects to the app and sends the prompt. `None` when the app didn't get it.
    pub fn send(
        state_dir: &Path,
        app: App,
        prompt: &Prompt,
        deadline: Instant,
    ) -> Option<UnixStream> {
        let mut conn = UnixStream::connect(dash::socket_path(state_dir, app)).ok()?;
        let req = SockRequest {
            prompt: prompt.clone(),
            deadline_ms: deadline_ms(deadline),
        };
        let mut line = serde_json::to_vec(&req).ok()?;
        line.push(b'\n');
        conn.write_all(&line).ok()?;
        Some(conn)
    }

    /// The answer line, or `None` when the deadline passes, `cancel` is set, or the app closes
    /// the connection. Dropping the connection then tells the app to drop the prompt.
    pub fn wait(conn: &UnixStream, deadline: Instant, cancel: &AtomicBool) -> Option<Choice> {
        let mut reader = BufReader::new(conn);
        let mut line = String::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || cancel.load(Ordering::Relaxed) {
                return None;
            }
            conn.set_read_timeout(Some(left.min(POLL))).ok()?;
            match reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => {
                    return serde_json::from_str::<SockAnswer>(&line)
                        .ok()
                        .map(|a| a.choice);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
    }
}

fn ask_files(
    env: &Env,
    app: App,
    prompt: &Prompt,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Option<Choice> {
    let state = &env.state_dir;
    let nonce = dash::write_prompt(state, app, prompt, deadline_ms(deadline))?;
    // Stop early if the app quits. The last read catches an answer written just before the
    // app quit.
    let read = || dash::read_answer(state, app, &prompt.id, &nonce);
    let answer = loop {
        if let Some(a) = read() {
            break Some(a);
        }
        if cancel.load(Ordering::Relaxed) {
            break None;
        }
        if Instant::now() >= deadline || !dash::app_running(state, app) {
            break read();
        }
        sleep(POLL);
    };
    dash::clear(state, app, &prompt.id);
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::Request;

    const D: Dash = Dash(App::Dash);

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
            session: None,
            pane: None,
            destructive: false,
        };
        (t, env, prompt)
    }

    #[test]
    fn answer_from_the_app_is_returned() {
        let (_t, env, prompt) = setup();
        assert!(!D.available(&env));
        let lock = dash::lock_app(&env.state_dir, App::Dash).unwrap();
        assert!(D.available(&env));
        let state = env.state_dir.clone();
        let app = std::thread::spawn(move || {
            let _lock = lock;
            loop {
                if let Some(p) = dash::list_prompts(&state, App::Dash).pop() {
                    dash::write_answer(&state, App::Dash, &p.prompt.id, &p.nonce, Choice::Session)
                        .unwrap();
                    return;
                }
                sleep(Duration::from_millis(10));
            }
        });
        let got = D.ask(
            &env,
            &prompt,
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
        );
        app.join().unwrap();
        assert_eq!(got, Some(Choice::Session));
        assert!(dash::list_prompts(&env.state_dir, App::Dash).is_empty());
    }

    #[test]
    fn app_quitting_ends_the_wait() {
        let (_t, env, prompt) = setup();
        let lock = dash::lock_app(&env.state_dir, App::Dash).unwrap();
        let quit = std::thread::spawn(move || {
            sleep(Duration::from_millis(300));
            drop(lock);
        });
        let start = Instant::now();
        let got = D.ask(
            &env,
            &prompt,
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
        );
        quit.join().unwrap();
        assert_eq!(got, None);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(dash::list_prompts(&env.state_dir, App::Dash).is_empty());
    }

    /// A fake app on the socket. `reply` gets the request and returns the answer line to send,
    /// or `None` to close the connection without one.
    #[cfg(unix)]
    fn socket_app(
        env: &Env,
        reply: impl FnOnce(dash::SockRequest) -> Option<String> + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead, BufReader, Write};
        let lock = dash::lock_app(&env.state_dir, App::Dash).unwrap();
        let listener =
            std::os::unix::net::UnixListener::bind(dash::socket_path(&env.state_dir, App::Dash))
                .unwrap();
        std::thread::spawn(move || {
            let _lock = lock;
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            if let Some(answer) = reply(serde_json::from_str(&line).unwrap()) {
                conn.write_all(answer.as_bytes()).unwrap();
            }
        })
    }

    #[cfg(unix)]
    fn no_prompt_files(env: &Env) -> bool {
        std::fs::read_dir(dash::dir(&env.state_dir, App::Dash))
            .unwrap()
            .all(|e| {
                !e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".prompt.json")
            })
    }

    #[cfg(unix)]
    #[test]
    fn socket_answer_is_returned() {
        let (_t, env, prompt) = setup();
        let app = socket_app(&env, |req| {
            assert_eq!(req.prompt.id, "d1");
            assert!(req.deadline_ms > dash::now_ms());
            Some("{\"choice\":\"project\"}\n".into())
        });
        let got = D.ask(
            &env,
            &prompt,
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
        );
        app.join().unwrap();
        assert_eq!(got, Some(Choice::Project));
        assert!(no_prompt_files(&env));
    }

    #[cfg(unix)]
    #[test]
    fn socket_closed_without_answer_does_not_fall_back_to_files() {
        let (_t, env, prompt) = setup();
        let app = socket_app(&env, |_| None);
        let start = Instant::now();
        let got = D.ask(
            &env,
            &prompt,
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
        );
        app.join().unwrap();
        assert_eq!(got, None);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(no_prompt_files(&env));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_ends_the_socket_wait_and_hangs_up() {
        use std::io::{BufRead, BufReader, Read};
        let (_t, env, prompt) = setup();
        let lock = dash::lock_app(&env.state_dir, App::Dash).unwrap();
        let listener =
            std::os::unix::net::UnixListener::bind(dash::socket_path(&env.state_dir, App::Dash))
                .unwrap();
        // The app keeps the prompt until the hook hangs up, and reports that it saw it.
        let app = std::thread::spawn(move || {
            let _lock = lock;
            let (conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(conn);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            rest.is_empty()
        });
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c = std::sync::Arc::clone(&cancel);
        let stop = std::thread::spawn(move || {
            sleep(Duration::from_millis(200));
            c.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let got = D.ask(
            &env,
            &prompt,
            Instant::now() + Duration::from_secs(10),
            &cancel,
        );
        stop.join().unwrap();
        assert_eq!(got, None);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(app.join().unwrap(), "the app saw the hang-up");
    }

    #[test]
    fn cancel_ends_the_file_wait_and_clears_the_prompt() {
        let (_t, env, prompt) = setup();
        let _lock = dash::lock_app(&env.state_dir, App::Dash).unwrap();
        let got = D.ask(
            &env,
            &prompt,
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(true),
        );
        assert_eq!(got, None);
        assert!(dash::list_prompts(&env.state_dir, App::Dash).is_empty());
    }

    #[test]
    fn each_app_is_its_own_channel() {
        let (_t, env, _prompt) = setup();
        let _lock = dash::lock_app(&env.state_dir, App::Tui).unwrap();
        assert!(Dash(App::Tui).available(&env));
        assert!(!D.available(&env));
        assert_eq!(Dash(App::Tui).name(), "tui");
        assert!(Dash(App::Tui).chimes() && !D.chimes());
    }
}
