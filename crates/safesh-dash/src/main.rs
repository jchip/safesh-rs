//! `safesh-dash`: one window that queues safesh approval prompts, oldest first.
//!
//! While it runs, hooks send prompts here (channel `dashboard`). The top prompt is open, and
//! any other can be picked from the list. A sound plays when a prompt arrives and repeats while
//! prompts wait. The window comes to the front on arrival, and choices are ignored for a moment
//! after that, so keys typed into another app can't answer.

mod queue;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iced::keyboard::{self, Key, key::Named};
use iced::widget::{button, column, container, row, scrollable, text};
use iced::{Element, Fill, Font, Subscription, Task, time, window};
use safesh_approval::dash::{self, PromptFile};
use safesh_approval::{Choice, Request, body_lines, numbered_labels};
use safesh_policy::config::{Config, Sound, get_global_config_json_path};
use safesh_policy::host::HostEnv;
use safesh_policy::state::pending::PathOperation;

use queue::{Done, Outcome, Queue, Shown};

const POLL: Duration = Duration::from_millis(200);
const CHIME_EVERY: Duration = Duration::from_secs(5);
const CHIME_FOR: Duration = Duration::from_secs(30);

fn main() -> iced::Result {
    let host = HostEnv::from_process();
    if !std::env::args().any(|a| a == "--foreground") {
        // Checked here so the error shows in the shell. The detached copy takes the lock again.
        if dash::lock_app(&host.state_dir).is_none() {
            already_running(&host);
        }
        detach();
    }
    // Held until `main` returns. Hooks see the app as running while it is held.
    let Some(_lock) = dash::lock_app(&host.state_dir) else {
        already_running(&host);
    };
    let state_dir = host.state_dir.clone();
    let sound = sound_file(&host);
    iced::application(
        move || App::new(state_dir.clone(), sound.clone()),
        App::update,
        App::view,
    )
    .title(App::title)
    .subscription(App::subscription)
    .window_size((780.0, 480.0))
    .run()
}

fn already_running(host: &HostEnv) -> ! {
    eprintln!(
        "safesh-dash: already running, or {} is not usable",
        dash::dir(&host.state_dir).display()
    );
    std::process::exit(1);
}

/// Starts this app again with `--foreground`, apart from the shell, and exits. The copy has no
/// terminal, and Ctrl-C or closing the shell doesn't reach it.
fn detach() -> ! {
    let mut cmd = Command::new(std::env::current_exe().unwrap_or_else(|_| "safesh-dash".into()));
    cmd.arg("--foreground")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        );
    }
    match cmd.spawn() {
        Ok(_) => std::process::exit(0),
        Err(e) => {
            eprintln!("safesh-dash: can't start: {e}");
            std::process::exit(1);
        }
    }
}

/// The sound from `approval.sound` in the global config. Project configs are not read: the
/// app serves every project.
fn sound_file(host: &HostEnv) -> Option<String> {
    let config: Option<Config> = std::fs::read(get_global_config_json_path(host))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    match config.and_then(|c| c.approval).and_then(|a| a.sound) {
        Some(Sound::On(false)) => None,
        Some(Sound::File(f)) => Some(f),
        Some(Sound::On(true)) | None if cfg!(target_os = "macos") => {
            Some("/System/Library/Sounds/Glass.aiff".into())
        }
        Some(Sound::On(true)) | None => {
            Some("/usr/share/sounds/freedesktop/stereo/message-new-instant.oga".into())
        }
    }
}

/// Plays the sound in the background. A missing player or file means no sound.
fn play(file: &str) {
    let player = if cfg!(target_os = "macos") {
        "/usr/bin/afplay"
    } else {
        "/usr/bin/paplay"
    };
    let child = Command::new(player)
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

struct Chime {
    next: Instant,
    until: Instant,
}

struct App {
    state_dir: std::path::PathBuf,
    sound: Option<String>,
    queue: Queue,
    window: Option<window::Id>,
    chime: Option<Chime>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
enum Message {
    Window(Option<window::Id>),
    Tick,
    Pick(String),
    PickDone(u64),
    Answer(Choice),
    Key(keyboard::Event),
}

impl App {
    fn new(state_dir: std::path::PathBuf, sound: Option<String>) -> (Self, Task<Message>) {
        let app = Self {
            state_dir,
            sound,
            queue: Queue::new(Instant::now()),
            window: None,
            chime: None,
            error: None,
        };
        (app, window::latest().map(Message::Window))
    }

    fn title(&self) -> String {
        match self.queue.items.len() {
            0 => "safesh".into(),
            n => format!("safesh: {n} waiting"),
        }
    }

    #[allow(clippy::unused_self, reason = "iced calls it with the state")]
    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            time::every(POLL).map(|_| Message::Tick),
            keyboard::listen().map(Message::Key),
        ])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let now = Instant::now();
        match message {
            Message::Window(id) => self.window = id,
            Message::Tick => return self.tick(now),
            Message::Pick(id) => {
                self.chime = None;
                self.queue.pick(&id, now);
            }
            Message::PickDone(key) => {
                self.chime = None;
                self.queue.pick_done(key, now);
            }
            Message::Answer(choice) => {
                self.chime = None;
                self.answer(choice, now);
            }
            Message::Key(keyboard::Event::KeyPressed {
                key, repeat: false, ..
            }) => {
                self.chime = None;
                match key.as_ref() {
                    Key::Named(Named::ArrowUp) => self.queue.step(-1, now),
                    Key::Named(Named::ArrowDown) => self.queue.step(1, now),
                    Key::Character(c) => {
                        let choice = self.queue.open().and_then(|p| {
                            let n: usize = c.parse().ok()?;
                            p.prompt.request.choices().get(n.checked_sub(1)?).copied()
                        });
                        if let Some(choice) = choice {
                            self.answer(choice, now);
                        }
                    }
                    Key::Named(_) | Key::Unidentified => {}
                }
            }
            Message::Key(_) => {}
        }
        Task::none()
    }

    fn tick(&mut self, now: Instant) -> Task<Message> {
        let arrived = self.queue.set(dash::list_prompts(&self.state_dir), now);
        let mut task = Task::none();
        if arrived {
            self.chime = Some(Chime {
                next: now,
                until: now + CHIME_FOR,
            });
            self.queue.rearm(now);
            if let Some(id) = self.window {
                task = Task::batch([window::minimize(id, false), window::gain_focus(id)]);
            }
        }
        if let Some(c) = &mut self.chime {
            if self.queue.items.is_empty() || now >= c.until {
                self.chime = None;
            } else if now >= c.next {
                if let Some(f) = &self.sound {
                    play(f);
                }
                c.next = now + CHIME_EVERY;
            }
        }
        task
    }

    fn answer(&mut self, choice: Choice, now: Instant) {
        if !self.queue.armed(now) {
            return;
        }
        let Some(p) = self.queue.open() else {
            return;
        };
        if !p.prompt.request.choices().contains(&choice) {
            return;
        }
        if dash::write_answer(&self.state_dir, &p.prompt.id, &p.nonce, choice).is_some() {
            self.error = None;
            self.queue.answered(choice, now);
        } else {
            self.error = Some("Could not save the answer. Try again.".into());
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let open_id = self.queue.open().map(|p| p.prompt.id.as_str());
        let waiting = self.queue.items.iter().map(|p| {
            let style = if open_id == Some(p.prompt.id.as_str()) {
                button::primary
            } else {
                button::text
            };
            button(column![
                text(summary(p)).size(14),
                text(format!("{} · {}", ago(p.arrived_ms), place(p))).size(11)
            ])
            .width(Fill)
            .style(style)
            .on_press(Message::Pick(p.prompt.id.clone()))
            .into()
        });
        let past = self.queue.history.iter().map(|d| {
            let style = if self.queue.is_shown_done(d.key) {
                button::secondary
            } else {
                button::text
            };
            button(column![
                text(summary(&d.file)).size(13),
                text(format!("{} · {}", outcome(d.outcome), ago(d.at_ms))).size(11)
            ])
            .width(Fill)
            .style(style)
            .on_press(Message::PickDone(d.key))
            .into()
        });
        let heading = |s: String| text(s).size(12).into();
        let list = column(
            std::iter::once(heading(format!("Waiting ({})", self.queue.items.len())))
                .chain(waiting)
                .chain(std::iter::once(heading(format!(
                    "History ({})",
                    self.queue.history.len()
                ))))
                .chain(past),
        )
        .spacing(4);
        let list = container(scrollable(list))
            .width(260)
            .height(Fill)
            .padding(8);
        let detail = match self.queue.shown() {
            Some(Shown::Waiting(p)) => self.detail(p),
            Some(Shown::Done(d)) => done_detail(d),
            None => container(text("No prompts waiting").size(16))
                .center(Fill)
                .into(),
        };
        row![list, detail].into()
    }

    fn detail<'a>(&'a self, p: &'a PromptFile) -> Element<'a, Message> {
        let req = &p.prompt.request;
        let armed = self.queue.armed(Instant::now());
        let choices = column(
            req.choices()
                .iter()
                .zip(numbered_labels(req))
                .map(|(c, label)| {
                    let style = match c {
                        Choice::Deny => button::danger,
                        Choice::Once => button::primary,
                        _ => button::secondary,
                    };
                    button(text(label))
                        .width(300)
                        .style(style)
                        .on_press_maybe(armed.then_some(Message::Answer(*c)))
                        .into()
                }),
        )
        .spacing(6);
        let left_s = p.deadline_ms.saturating_sub(dash::now_ms()) / 1000;
        let mut col = column![
            text(req.title()).size(18),
            body(p),
            choices,
            text(format!(
                "Keys 1-{} answer, arrows move. Expires in {left_s}s.",
                req.choices().len()
            ))
            .size(12),
        ]
        .spacing(14);
        if let Some(e) = &self.error {
            col = col.push(text(e).size(12));
        }
        container(scrollable(col)).padding(16).width(Fill).into()
    }
}

/// A past prompt. Read only: nothing here can answer.
fn done_detail(d: &Done) -> Element<'_, Message> {
    let col = column![
        text(d.file.prompt.request.title()).size(18),
        body(&d.file),
        text(format!("{} {}", outcome(d.outcome), ago(d.at_ms))).size(15),
    ]
    .spacing(14);
    container(scrollable(col)).padding(16).width(Fill).into()
}

fn body(p: &PromptFile) -> Element<'_, Message> {
    column(
        body_lines(&p.prompt)
            .into_iter()
            .map(|l| text(l).font(Font::MONOSPACE).size(13).into()),
    )
    .into()
}

fn outcome(o: Outcome) -> String {
    match o {
        Outcome::Answered(c) => c.label().to_string(),
        Outcome::Expired => "Expired".into(),
    }
}

fn summary(p: &PromptFile) -> String {
    match &p.prompt.request {
        Request::Command { commands, .. } => commands.join(", "),
        Request::Path { path, op, .. } => match op {
            PathOperation::Read => format!("read {path}"),
            PathOperation::Write => format!("write {path}"),
        },
    }
}

fn place(p: &PromptFile) -> &str {
    p.prompt.tmux.as_deref().unwrap_or(&p.prompt.cwd)
}

/// `12s ago`, `3m ago` or `2h ago`.
fn ago(ms: u64) -> String {
    let s = dash::now_ms().saturating_sub(ms) / 1000;
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        _ => format!("{}h ago", s / 3600),
    }
}
