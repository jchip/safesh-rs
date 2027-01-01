//! The socket side of the channel. Each hook connects, sends one prompt line and waits on the
//! connection. The answer goes back as one line. When the hook hangs up or its deadline passes,
//! the prompt leaves the queue. One thread per connection.

use std::sync::mpsc::Sender;

use safesh_approval::Choice;
use safesh_approval::dash::PromptFile;

pub enum Event {
    Arrived(Box<Arrival>),
    /// The prompt with this id is answered, given up by its hook, or past its deadline.
    Gone(String),
}

pub struct Arrival {
    pub file: PromptFile,
    pub reply: Reply,
}

/// Sends the answer back on the prompt's connection. `None` wakes the connection's thread
/// when the hook hangs up.
pub struct Reply(Sender<Option<Choice>>);

impl Reply {
    /// Whether the answer reached the connection's thread.
    pub fn send(self, choice: Choice) -> bool {
        self.0.send(Some(choice)).is_ok()
    }
}

#[cfg(unix)]
pub use unix::listen;

/// No socket here: hooks use the prompt files.
#[cfg(not(unix))]
pub fn listen(_state_dir: &std::path::Path, _out: Sender<Event>) {}

#[cfg(unix)]
mod unix {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::mpsc::{self, Sender};
    use std::thread;
    use std::time::Duration;

    use safesh_approval::dash::{self, PromptFile, SockAnswer, SockRequest};

    use super::{Arrival, Event, Reply};

    /// Longest prompt line read. A prompt is a few KB.
    const MAX_LINE: u64 = 1 << 20;

    /// Binds the app's socket and serves hooks on a background thread. If the socket can't be
    /// bound, hooks use the prompt files.
    pub fn listen(state_dir: &Path, out: Sender<Event>) {
        let path = dash::socket_path(state_dir, dash::App::Tui);
        // Left by an app that died. The app lock keeps a running one from being cut off.
        let _ = std::fs::remove_file(&path);
        let Ok(listener) = UnixListener::bind(&path) else {
            return;
        };
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { break };
                let out = out.clone();
                thread::spawn(move || serve(&conn, &out));
            }
        });
    }

    /// One hook's prompt: queues it, then sends the answer back or reports it gone.
    fn serve(conn: &UnixStream, out: &Sender<Event>) {
        let Ok(read) = conn.try_clone() else { return };
        let mut read = BufReader::new(read);
        let mut line = String::new();
        if (&mut read).take(MAX_LINE).read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let Ok(req) = serde_json::from_str::<SockRequest>(&line) else {
            return;
        };
        let id = req.prompt.id.clone();
        let left = Duration::from_millis(req.deadline_ms.saturating_sub(dash::now_ms()));
        let (tx, rx) = mpsc::channel();
        let hung_up = tx.clone();
        let arrival = Arrival {
            file: PromptFile {
                prompt: req.prompt,
                nonce: String::new(),
                arrived_ms: dash::now_ms(),
                deadline_ms: req.deadline_ms,
            },
            reply: Reply(tx),
        };
        if out.send(Event::Arrived(Box::new(arrival))).is_err() {
            return;
        }
        // The hook sends nothing more, so a read returns only when it hangs up.
        thread::spawn(move || {
            let _ = read.read(&mut [0u8; 1]);
            let _ = hung_up.send(None);
        });
        if let Ok(Some(choice)) = rx.recv_timeout(left)
            && let Ok(mut answer) = serde_json::to_vec(&SockAnswer { choice })
        {
            answer.push(b'\n');
            let _ = (&*conn).write_all(&answer);
        }
        // Ends the reader thread too.
        let _ = conn.shutdown(Shutdown::Both);
        // Before `Gone`, so a late answer fails instead of counting as sent.
        drop(rx);
        let _ = out.send(Event::Gone(id));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use safesh_approval::dash::{self, SockAnswer, SockRequest};
    use safesh_approval::{Prompt, Request};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);

    /// Starts the listener on a temp state dir and connects as a hook that sends a prompt.
    fn hook_sends(id: &str, deadline_ms: u64) -> (tempfile::TempDir, UnixStream, Receiver<Event>) {
        let t = tempfile::tempdir().unwrap();
        let _lock = dash::lock_app(t.path(), dash::App::Tui).unwrap();
        let (tx, rx) = mpsc::channel();
        listen(t.path(), tx);
        let mut hook = UnixStream::connect(dash::socket_path(t.path(), dash::App::Tui)).unwrap();
        let req = SockRequest {
            prompt: Prompt {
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
            },
            deadline_ms,
        };
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        hook.write_all(&line).unwrap();
        (t, hook, rx)
    }

    fn arrival(rx: &Receiver<Event>) -> Arrival {
        match rx.recv_timeout(WAIT) {
            Ok(Event::Arrived(a)) => *a,
            Ok(Event::Gone(id)) => panic!("expected an arrival, got gone {id}"),
            Err(e) => panic!("expected an arrival, got {e}"),
        }
    }

    fn gone(rx: &Receiver<Event>) -> String {
        match rx.recv_timeout(WAIT) {
            Ok(Event::Gone(id)) => id,
            Ok(Event::Arrived(_)) => panic!("expected gone, got an arrival"),
            Err(e) => panic!("expected gone, got {e}"),
        }
    }

    #[test]
    fn answer_goes_back_on_the_connection() {
        let (_t, hook, rx) = hook_sends("s1", dash::now_ms() + 60_000);
        let a = arrival(&rx);
        assert_eq!(a.file.prompt.id, "s1");

        // Answer through the model, as the app does.
        let now = std::time::Instant::now();
        let mut m = crate::model::Model::new(now);
        m.set(vec![a.file.clone()], dash::now_ms(), now);
        let later = now + crate::model::ARM_DELAY;
        let (p, choice) = m.choice(2, later).unwrap();
        let id = p.prompt.id.clone();
        assert!(a.reply.send(choice));
        m.answered(&id, choice, later);

        let mut line = String::new();
        BufReader::new(&hook).read_line(&mut line).unwrap();
        let answer: SockAnswer = serde_json::from_str(&line).unwrap();
        assert_eq!(answer.choice, Choice::Session);
        assert_eq!(gone(&rx), "s1");
    }

    #[test]
    fn hook_hanging_up_takes_the_prompt_away() {
        let (_t, hook, rx) = hook_sends("s2", dash::now_ms() + 60_000);
        let a = arrival(&rx);
        drop(hook);
        assert_eq!(gone(&rx), "s2");
        assert!(!a.reply.send(Choice::Once), "nobody is left to answer");
    }

    #[test]
    fn deadline_takes_the_prompt_away() {
        let (_t, hook, rx) = hook_sends("s3", dash::now_ms() + 200);
        let _a = arrival(&rx);
        assert_eq!(gone(&rx), "s3");
        let mut line = String::new();
        assert_eq!(BufReader::new(&hook).read_line(&mut line).unwrap(), 0);
    }
}
