//! The socket side of the dashboard channel. Each hook connects, sends one prompt line and
//! waits on the connection. The answer goes back as one line. When the hook hangs up or its
//! deadline passes, the prompt leaves the queue.

use std::fmt;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use iced::futures::SinkExt;
#[cfg(unix)]
use iced::futures::channel::mpsc;
use safesh_approval::Choice;
use safesh_approval::dash::PromptFile;
#[cfg(unix)]
use safesh_approval::dash::{self, SockAnswer, SockRequest};
use tokio::sync::oneshot;

/// Longest prompt line read. A prompt is a few KB.
#[cfg(unix)]
const MAX_LINE: u64 = 1 << 20;

#[derive(Debug, Clone)]
pub enum Event {
    Arrived(Box<Arrival>),
    /// The prompt with this id is answered, given up by its hook, or past its deadline.
    Gone(String),
}

#[derive(Debug, Clone)]
pub struct Arrival {
    pub file: PromptFile,
    pub reply: Reply,
}

/// Sends the answer back on the prompt's connection. Only the first send goes through.
#[derive(Clone)]
pub struct Reply(Arc<Mutex<Option<oneshot::Sender<Choice>>>>);

impl Reply {
    fn new(tx: oneshot::Sender<Choice>) -> Self {
        Self(Arc::new(Mutex::new(Some(tx))))
    }

    /// Whether the answer reached the connection's task.
    pub fn send(&self, choice: Choice) -> bool {
        let tx = self.0.lock().ok().and_then(|mut t| t.take());
        tx.is_some_and(|tx| tx.send(choice).is_ok())
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Reply")
    }
}

/// Listens on the app's socket for as long as the subscription runs. If the socket can't be
/// bound, hooks use the prompt files.
#[cfg(unix)]
#[allow(
    clippy::ptr_arg,
    reason = "iced passes the subscription data by reference"
)]
pub fn listen(state_dir: &std::path::PathBuf) -> impl iced::futures::Stream<Item = Event> + use<> {
    let path = dash::socket_path(state_dir, dash::App::Dash);
    iced::stream::channel(16, async move |out: mpsc::Sender<Event>| {
        // Left by an app that died. The app lock keeps a running one from being cut off.
        let _ = std::fs::remove_file(&path);
        let Ok(listener) = tokio::net::UnixListener::bind(&path) else {
            return;
        };
        while let Ok((conn, _)) = listener.accept().await {
            tokio::spawn(serve(conn, out.clone()));
        }
    })
}

/// No socket here: hooks use the prompt files.
#[cfg(not(unix))]
#[allow(
    clippy::ptr_arg,
    reason = "iced passes the subscription data by reference"
)]
pub fn listen(_state_dir: &std::path::PathBuf) -> impl iced::futures::Stream<Item = Event> + use<> {
    iced::futures::stream::empty()
}

/// One hook's prompt: queues it, then sends the answer back or reports it gone.
#[cfg(unix)]
async fn serve(conn: tokio::net::UnixStream, mut out: mpsc::Sender<Event>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let (read, mut write) = conn.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    if (&mut read)
        .take(MAX_LINE)
        .read_line(&mut line)
        .await
        .unwrap_or(0)
        == 0
    {
        return;
    }
    let Ok(req) = serde_json::from_str::<SockRequest>(&line) else {
        return;
    };
    let id = req.prompt.id.clone();
    let left = Duration::from_millis(req.deadline_ms.saturating_sub(dash::now_ms()));
    let (tx, rx) = oneshot::channel();
    let arrival = Arrival {
        file: PromptFile {
            prompt: req.prompt,
            nonce: String::new(),
            arrived_ms: dash::now_ms(),
            deadline_ms: req.deadline_ms,
        },
        reply: Reply::new(tx),
    };
    if out.send(Event::Arrived(Box::new(arrival))).await.is_err() {
        return;
    }
    let mut more = [0u8; 1];
    tokio::select! {
        Ok(choice) = rx => {
            if let Ok(mut answer) = serde_json::to_vec(&SockAnswer { choice }) {
                answer.push(b'\n');
                let _ = write.write_all(&answer).await;
            }
        }
        // The hook sends nothing more, so a read returns only when it hangs up.
        _ = read.read(&mut more) => {}
        () = tokio::time::sleep(left) => {}
    }
    let _ = out.send(Event::Gone(id)).await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use iced::futures::StreamExt;
    use safesh_approval::{Prompt, Request};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    /// Starts `serve` on one end of a socket pair and sends a prompt from the other end, as the
    /// hook does.
    async fn hook_sends(id: &str) -> (UnixStream, mpsc::Receiver<Event>) {
        let (app, mut hook) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(serve(app, tx));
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
            deadline_ms: dash::now_ms() + 60_000,
        };
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        hook.write_all(&line).await.unwrap();
        (hook, rx)
    }

    async fn arrival(rx: &mut mpsc::Receiver<Event>) -> Arrival {
        match rx.next().await {
            Some(Event::Arrived(a)) => *a,
            other => panic!("expected an arrival, got {other:?}"),
        }
    }

    async fn gone(rx: &mut mpsc::Receiver<Event>) -> String {
        match rx.next().await {
            Some(Event::Gone(id)) => id,
            other => panic!("expected gone, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn answer_goes_back_on_the_connection() {
        let (hook, mut rx) = hook_sends("s1").await;
        let a = arrival(&mut rx).await;
        assert_eq!(a.file.prompt.id, "s1");
        assert!(a.reply.send(Choice::Session));
        assert!(
            !a.reply.send(Choice::Deny),
            "only the first answer goes through"
        );

        let mut line = String::new();
        BufReader::new(hook).read_line(&mut line).await.unwrap();
        let answer: SockAnswer = serde_json::from_str(&line).unwrap();
        assert_eq!(answer.choice, Choice::Session);
        assert_eq!(gone(&mut rx).await, "s1");
    }

    #[tokio::test]
    async fn auto_drive_answers_on_the_connection() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, _) = crate::App::new(t.path().to_path_buf(), None);
        let _ = app.update(crate::Message::ToggleAuto);
        let (hook, mut rx) = hook_sends("s3").await;
        let a = arrival(&mut rx).await;
        let _ = app.update(crate::Message::Sock(Event::Arrived(Box::new(a))));
        let _ = app.tick(std::time::Instant::now() + crate::AUTO_WAIT);

        let mut line = String::new();
        BufReader::new(hook).read_line(&mut line).await.unwrap();
        let answer: SockAnswer = serde_json::from_str(&line).unwrap();
        assert_eq!(answer.choice, Choice::Once);
    }

    #[tokio::test]
    async fn hook_hanging_up_takes_the_prompt_away() {
        let (hook, mut rx) = hook_sends("s2").await;
        let a = arrival(&mut rx).await;
        drop(hook);
        assert_eq!(gone(&mut rx).await, "s2");
        assert!(!a.reply.send(Choice::Once), "nobody is left to answer");
    }
}
