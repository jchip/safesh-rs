//! `safesh-dash`: one window that queues safesh approval prompts, oldest first.
//!
//! While it runs, hooks send prompts here (channel `dashboard`), over its socket on Unix or
//! through files. The first tab lists every session's waiting prompts; double-click one, or
//! press Enter, to review and answer it. Each session also has its own tab, where the top prompt
//! is open and any other can be picked from the list. A sound plays when a prompt arrives and repeats while
//! prompts wait. The window comes to the front on arrival, and choices are ignored for a moment
//! after that. Answer keys work only after a click in the window, so keys typed into another app
//! can't answer. With auto drive on, every prompt is allowed once after a short countdown,
//! except for commands that delete or wipe data.

#[cfg(target_os = "macos")]
mod macos;
mod queue;
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix listener makes events")
)]
mod sock;

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iced::keyboard::{self, Key, key::Named};
use iced::widget::text::Wrapping;
use iced::widget::text_editor::{self, Binding};
use iced::widget::{
    button, column, container, mouse_area, pane_grid, progress_bar, row, rule, scrollable, space,
    text, text_editor as editor,
};
use iced::{
    Border, Center, Color, Element, Fill, Font, Padding, Size, Subscription, Task, Theme, font,
    time, window,
};
use safesh_approval::dash::{self, PromptFile};
use safesh_approval::{Choice, Request, choice_for_number};
use safesh_policy::config::{Config, Sound, get_global_config_json_path};
use safesh_policy::host::HostEnv;
use safesh_policy::state::pending::PathOperation;

use queue::{Done, Outcome, Queue, Shown, tab_key};

const POLL: Duration = Duration::from_millis(200);
const CHIME_EVERY: Duration = Duration::from_secs(5);
const CHIME_FOR: Duration = Duration::from_secs(30);
/// How long the floating toast stays on screen after a new prompt arrives.
const TOAST_FOR: Duration = Duration::from_secs(6);
/// How long auto drive counts down before it allows a prompt, so the user can step in.
const AUTO_WAIT: Duration = Duration::from_secs(10);
/// The list's share of the window width at start. Drag the divider to change it.
const LIST_RATIO: f32 = 0.34;
/// Under this many seconds left, the expiry badge turns to the warning colour.
const SOON_S: u64 = 15;
/// iced's bundled sans font has no bold, so bold text would fall back to another font. macOS
/// gets a system font that has one.
const UI: Font = if cfg!(target_os = "macos") {
    Font::with_name("Helvetica Neue")
} else {
    Font::DEFAULT
};
const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..UI
};

fn main() -> iced::Result {
    let host = HostEnv::from_process();
    if !std::env::args().any(|a| a == "--foreground") {
        // Checked here so the error shows in the shell. The detached copy takes the lock again.
        if dash::lock_app(&host.state_dir, dash::App::Dash).is_none() {
            already_running(&host);
        }
        detach();
    }
    // Held until `main` returns. Hooks see the app as running while it is held.
    let Some(_lock) = dash::lock_app(&host.state_dir, dash::App::Dash) else {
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
    .default_font(UI)
    .window(window::Settings {
        size: Size::new(1240.0, 780.0),
        min_size: Some(Size::new(600.0, 380.0)),
        ..window::Settings::default()
    })
    .run()
}

fn platform_init() {
    #[cfg(target_os = "macos")]
    macos::init();
}

fn platform_set_waiting(count: usize) {
    #[cfg(target_os = "macos")]
    macos::set_waiting(count);
    #[cfg(not(target_os = "macos"))]
    let _ = count;
}

fn platform_show_toast(title: &str, body: &str, sub: &str) {
    #[cfg(target_os = "macos")]
    macos::show_toast(title, body, sub);
    #[cfg(not(target_os = "macos"))]
    let _ = (title, body, sub);
}

fn platform_hide_toast() {
    #[cfg(target_os = "macos")]
    macos::hide_toast();
}

fn platform_take_activated() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::take_activated()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn already_running(host: &HostEnv) -> ! {
    eprintln!(
        "safesh-dash: already running, or {} is not usable",
        dash::dir(&host.state_dir, dash::App::Dash).display()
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
    /// In-window highlight banner text for an unacknowledged arrival.
    alert: Option<String>,
    /// Auto-hide deadline for the floating toast.
    toast_until: Option<Instant>,
    error: Option<String>,
    /// Whether answer keys work: the user clicked in the window since it last lost focus.
    keys: bool,
    panes: pane_grid::State<Pane>,
    /// The shown prompt's command, in a read-only editor so it can be selected and copied.
    body: text_editor::Content,
    /// Which prompt `body` holds.
    body_for: String,
    /// Prompts that came over the socket, each with its way back to the hook.
    sock: Vec<sock::Arrival>,
    /// Auto drive: allow every prompt but destructive ones once after `AUTO_WAIT`. Never saved, so it starts off.
    auto: bool,
    /// When auto drive allows each waiting prompt, by prompt id. Empty while it is off.
    auto_due: HashMap<String, Instant>,
}

#[derive(Clone, Copy)]
enum Pane {
    List,
    Detail,
}

#[derive(Debug, Clone)]
enum Message {
    Window(Option<window::Id>),
    Tick,
    Pick(String),
    PickDone(u64),
    /// Shows one tab, or the all-sessions view with `None`.
    Tab(Option<String>),
    CloseTab(String),
    CloseIdle,
    DismissAlert,
    ToggleAuto,
    Review(String),
    Back,
    Answer(Choice),
    Key(keyboard::Event),
    Clicked,
    Unfocused,
    Sock(sock::Event),
    Resized(pane_grid::ResizeEvent),
    Body(text_editor::Action),
}

impl App {
    fn new(state_dir: std::path::PathBuf, sound: Option<String>) -> (Self, Task<Message>) {
        let (mut panes, list) = pane_grid::State::new(Pane::List);
        if let Some((_, split)) = panes.split(pane_grid::Axis::Vertical, list, Pane::Detail) {
            panes.resize(split, LIST_RATIO);
        }
        let app = Self {
            state_dir,
            sound,
            queue: Queue::new(Instant::now()),
            window: None,
            chime: None,
            alert: None,
            toast_until: None,
            error: None,
            keys: false,
            panes,
            body: text_editor::Content::new(),
            body_for: String::new(),
            sock: Vec::new(),
            auto: false,
            auto_due: HashMap::new(),
        };
        (app, window::latest().map(Message::Window))
    }

    fn title(&self) -> String {
        if self.auto {
            return "safesh: auto drive on".into();
        }
        match self.queue.items.len() {
            0 => "safesh".into(),
            n => format!("safesh: {n} waiting"),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            time::every(POLL).map(|_| Message::Tick),
            keyboard::listen().map(Message::Key),
            iced::event::listen_with(|event, _, _| match event {
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(_)) => Some(Message::Clicked),
                iced::Event::Window(window::Event::Unfocused) => Some(Message::Unfocused),
                _ => None,
            }),
            Subscription::run_with(self.state_dir.clone(), sock::listen).map(Message::Sock),
        ])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        self.sync_body();
        task
    }

    fn acknowledge(&mut self) {
        self.chime = None;
        self.alert = None;
        if self.toast_until.take().is_some() {
            platform_hide_toast();
        }
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        let now = Instant::now();
        match message {
            Message::Window(id) => {
                self.window = id;
                // After winit has made the app object: it panics if one exists before it.
                platform_init();
                platform_set_waiting(self.queue.items.len());
            }
            Message::Clicked => {
                self.keys = true;
                self.acknowledge();
            }
            Message::Unfocused => self.keys = false,
            Message::DismissAlert => self.acknowledge(),
            Message::ToggleAuto => {
                self.acknowledge();
                self.auto = !self.auto;
                self.auto_due.clear();
                return self.tick(now);
            }
            Message::Sock(sock::Event::Arrived(a)) => {
                self.sock.retain(|s| s.file.prompt.id != a.file.prompt.id);
                self.sock.push(*a);
                return self.tick(now);
            }
            Message::Sock(sock::Event::Gone(id)) => {
                self.sock.retain(|s| s.file.prompt.id != id);
                return self.tick(now);
            }
            Message::Resized(e) => self.panes.resize(e.split, e.ratio),
            Message::Body(action) => {
                self.acknowledge();
                if !action.is_edit() {
                    self.body.perform(action);
                }
            }
            Message::Tick => return self.tick(now),
            Message::Pick(id) => {
                self.acknowledge();
                self.queue.pick(&id, now);
            }
            Message::PickDone(key) => {
                self.acknowledge();
                self.queue.pick_done(key, now);
            }
            Message::Tab(tab) => {
                self.acknowledge();
                self.queue.set_tab(tab, now);
            }
            Message::CloseTab(key) => {
                self.acknowledge();
                self.queue.close_tab(&key, now);
            }
            Message::CloseIdle => {
                self.acknowledge();
                self.queue.close_idle(now);
            }
            Message::Review(id) => {
                self.acknowledge();
                self.queue.review(&id, now);
            }
            Message::Back => {
                self.acknowledge();
                self.queue.back(now);
            }
            Message::Answer(choice) => {
                self.acknowledge();
                self.answer(choice, now);
            }
            Message::Key(keyboard::Event::KeyPressed {
                key, repeat: false, ..
            }) => {
                self.acknowledge();
                match key.as_ref() {
                    Key::Named(Named::ArrowUp) => self.queue.step(-1, now),
                    Key::Named(Named::ArrowDown) => self.queue.step(1, now),
                    Key::Named(Named::Enter) if self.queue.tab.is_none() => {
                        if let Some(id) = self.queue.selected().map(str::to_string) {
                            self.queue.review(&id, now);
                        }
                    }
                    Key::Named(Named::Escape) => self.queue.back(now),
                    Key::Character(c) if self.keys => {
                        let choice = self
                            .queue
                            .open()
                            .and_then(|p| key_choice(&p.prompt.request, c));
                        if let Some(choice) = choice {
                            self.answer(choice, now);
                        }
                    }
                    Key::Character(_) | Key::Named(_) | Key::Unidentified => {}
                }
            }
            Message::Key(_) => {}
        }
        Task::none()
    }

    /// Loads the shown prompt's command into `body` when a different prompt is shown.
    fn sync_body(&mut self) {
        let (key, file) = match self.queue.shown() {
            Some(Shown::Waiting(p)) => (format!("w{}", p.prompt.id), Some(p)),
            Some(Shown::Done(d)) => (format!("d{}", d.key), Some(&d.file)),
            None => (String::new(), None),
        };
        if key != self.body_for {
            self.body = text_editor::Content::with_text(&file.map(body_text).unwrap_or_default());
            self.body_for = key;
        }
    }

    fn tick(&mut self, now: Instant) -> Task<Message> {
        let mut items = dash::list_prompts(&self.state_dir, dash::App::Dash);
        items.extend(self.sock.iter().map(|s| s.file.clone()));
        items.sort_by(|a, b| (a.arrived_ms, &a.prompt.id).cmp(&(b.arrived_ms, &b.prompt.id)));
        if self.auto {
            self.auto_due
                .retain(|id, _| items.iter().any(|p| p.prompt.id == *id));
            items.retain(|p| {
                // Deletes and wipes wait for the user.
                if p.prompt.destructive {
                    return true;
                }
                let due = *self
                    .auto_due
                    .entry(p.prompt.id.clone())
                    .or_insert(now + AUTO_WAIT);
                if now < due || !self.send(p, Choice::Once) {
                    return true;
                }
                self.queue.auto_answered(p.clone(), now);
                false
            });
        }
        let is_new = |p: &&PromptFile| !self.queue.items.iter().any(|q| q.prompt.id == p.prompt.id);
        let newest = items.iter().rev().find(is_new).cloned();
        let needs_user = items.iter().filter(is_new).any(|p| p.prompt.destructive);
        let arrived = self.queue.set(items, now);
        platform_set_waiting(self.queue.items.len());
        if platform_take_activated() {
            self.acknowledge();
        }
        let mut task = Task::none();
        if arrived && self.auto && !needs_user {
            // The toast counts down until the last prompt is due. No chime or focus.
            self.toast_until = self.auto_due.values().max().copied();
        } else if arrived {
            self.chime = Some(Chime {
                next: now,
                until: now + CHIME_FOR,
            });
            let detail = newest
                .as_ref()
                .map_or_else(|| "New approval prompt waiting".into(), summary);
            let sub = newest.as_ref().map_or_else(
                || "Click to open".into(),
                |p| format!("{} · Click to open", place(p)),
            );
            let toast_title = match self.queue.items.len() {
                0 | 1 => "Safesh Approval Needed".into(),
                n => format!("Safesh · {n} waiting"),
            };
            self.alert = Some(detail.clone());
            platform_show_toast(&toast_title, &detail, &sub);
            self.toast_until = Some(now + TOAST_FOR);
            self.queue.rearm(now);
            if let Some(id) = self.window {
                task = Task::batch([
                    window::request_user_attention(id, Some(window::UserAttention::Informational)),
                    window::minimize(id, false),
                    window::gain_focus(id),
                ]);
            }
        }
        if self.queue.items.is_empty() {
            self.alert = None;
            if self.toast_until.take().is_some() {
                platform_hide_toast();
            }
        } else if self.toast_until.is_some_and(|until| now >= until) {
            self.toast_until = None;
            platform_hide_toast();
        }
        if self.toast_until.is_some()
            && let Some((p, left)) = self.next_auto(now)
        {
            platform_show_toast(
                &format!("Auto drive allows this in {}s", secs(left)),
                &summary(p),
                &format!("{} · Click to open", place(p)),
            );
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

    /// How long until auto drive allows this prompt. `None` while it is off.
    fn auto_left(&self, p: &PromptFile, now: Instant) -> Option<Duration> {
        let due = self.auto_due.get(&p.prompt.id)?;
        Some(due.saturating_duration_since(now))
    }

    /// The waiting prompt auto drive allows next, and how long until then.
    fn next_auto(&self, now: Instant) -> Option<(&PromptFile, Duration)> {
        self.queue
            .items
            .iter()
            .filter_map(|p| Some((p, self.auto_left(p, now)?)))
            .min_by_key(|(_, left)| *left)
    }

    /// The line under a waiting prompt in a list: its countdown if it has one, its age, `place`.
    fn waiting_note<'a>(&self, p: &PromptFile, place: &str) -> Element<'a, Message> {
        let mut r = row![].spacing(4);
        if let Some(left) = self.auto_left(p, Instant::now()) {
            r = r.push(
                text(format!("Allowed in {}s ·", secs(left)))
                    .size(11)
                    .font(BOLD)
                    .style(text::warning),
            );
        }
        r.push(
            text(format!("{} · {place}", ago(p.arrived_ms)))
                .size(11)
                .style(text::secondary),
        )
        .into()
    }

    fn answer(&mut self, choice: Choice, now: Instant) {
        if !self.queue.armed(now) {
            return;
        }
        let Some(p) = self.queue.open().cloned() else {
            return;
        };
        if !p.prompt.request.choices().contains(&choice) {
            return;
        }
        if self.send(&p, choice) {
            self.error = None;
            self.queue.answered(choice, now);
            platform_set_waiting(self.queue.items.len());
        } else {
            self.error = Some("Could not send the answer.".into());
        }
    }

    /// Sends the answer to the prompt's hook. Returns whether it went out.
    fn send(&mut self, p: &PromptFile, choice: Choice) -> bool {
        match self
            .sock
            .iter()
            .position(|s| s.file.prompt.id == p.prompt.id)
        {
            // Taken out either way: if its hook is gone, the next tick shows it expired.
            Some(i) => self.sock.remove(i).reply.send(choice),
            None => dash::write_answer(
                &self.state_dir,
                dash::App::Dash,
                &p.prompt.id,
                &p.nonce,
                choice,
            )
            .is_some(),
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let body = if self.queue.tab.is_some() {
            let grid = pane_grid(&self.panes, |_, pane, _| {
                pane_grid::Content::new(match pane {
                    Pane::List => self.list(),
                    Pane::Detail => self.detail(),
                })
            })
            .spacing(1)
            .min_size(200)
            .on_resize(8, Message::Resized);
            // The 1px gap between the panes shows this background, which draws the divider.
            container(grid)
                .style(|t: &Theme| {
                    container::background(t.extended_palette().background.strong.color)
                })
                .into()
        } else if self.queue.is_reviewing() {
            self.review()
        } else {
            self.overview()
        };
        let mut root = column![self.tab_bar(), rule::horizontal(1), body];
        if let Some((p, left)) = self.next_auto(Instant::now()) {
            root =
                root.push(rule::horizontal(1))
                    .push(auto_banner(p, left, self.queue.items.len()));
        } else if let Some(detail) = &self.alert {
            root = root
                .push(rule::horizontal(1))
                .push(alert_banner(detail, self.queue.items.len()));
        }
        let highlighted = self.alert.is_some();
        container(root)
            .width(Fill)
            .height(Fill)
            .style(move |t: &Theme| container::Style {
                border: Border {
                    color: if highlighted {
                        t.extended_palette().warning.base.color
                    } else {
                        Color::TRANSPARENT
                    },
                    width: 3.0,
                    radius: 0.0.into(),
                },
                ..container::Style::default()
            })
            .into()
    }

    /// "All sessions", then one tab per tmux pane or session, each with its count of waiting
    /// prompts. Idle tabs (0 waiting) show a close button. On the right are the button that
    /// closes all idle tabs and the auto drive switch.
    fn tab_bar(&self) -> Element<'_, Message> {
        let all = tab_button(
            "All sessions".into(),
            self.queue.items.len(),
            self.queue.tab.is_none(),
            Message::Tab(None),
        );
        let tabs = self.queue.tabs();
        let idle = tabs.iter().filter(|t| t.waiting == 0).count();
        let tabs = tabs.into_iter().map(|t| {
            let selected = self.queue.tab.as_deref() == Some(t.key.as_str());
            if t.waiting == 0 {
                closeable_tab(t.label, selected, t.key)
            } else {
                tab_button(t.label, t.waiting, selected, Message::Tab(Some(t.key)))
            }
        });
        let bar = row![all].extend(tabs).spacing(4).padding([6, 10]);
        let highlighted = self.alert.is_some();
        let tabs = scrollable(bar)
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::new().width(4).scroller_width(4),
            ))
            .width(Fill);
        container(
            row![tabs]
                .push((idle > 0).then(|| close_idle_button(idle)))
                .push(auto_button(self.auto))
                .spacing(8)
                .padding(Padding::ZERO.right(10.0))
                .align_y(Center),
        )
        .width(Fill)
        .style(move |t: &Theme| {
            let p = t.extended_palette();
            container::background(if highlighted {
                p.warning.weak.color
            } else {
                p.background.weakest.color
            })
        })
        .into()
    }

    /// The all-sessions view: each tab with its waiting prompts. Nothing answers here.
    fn overview(&self) -> Element<'_, Message> {
        let groups: Vec<_> = self
            .queue
            .tabs()
            .into_iter()
            .filter(|t| t.waiting > 0)
            .collect();
        if groups.is_empty() {
            return nothing_waiting();
        }
        let selected = self.queue.selected();
        let mut col = column![].spacing(16);
        for t in groups {
            let entries = self
                .queue
                .items
                .iter()
                .filter(|p| tab_key(p) == t.key)
                .map(|p| {
                    let sub = self.waiting_note(p, &p.prompt.cwd);
                    let id = &p.prompt.id;
                    mouse_area(entry(summary(p), sub, selected == Some(id.as_str())))
                        .on_press(Message::Pick(id.clone()))
                        .on_double_click(Message::Review(id.clone()))
                        .into()
                });
            col = col.push(
                column![section(t.label, t.waiting)]
                    .extend(entries)
                    .spacing(2),
            );
        }
        col = col.push(
            text("Double-click a prompt, or press Enter, to review it")
                .size(12)
                .style(text::secondary),
        );
        page(col, 900.0)
    }

    /// One prompt of the all-sessions view, with its choices and a way back.
    fn review(&self) -> Element<'_, Message> {
        let Some(Shown::Waiting(p)) = self.queue.shown() else {
            return self.overview();
        };
        let back = button(text("← Back").size(13))
            .padding([6, 12])
            .style(quiet_button)
            .on_press(Message::Back);
        page(column![back, self.waiting_detail(p)].spacing(16), 820.0)
    }

    fn list(&self) -> Element<'_, Message> {
        let open_id = self.queue.open().map(|p| p.prompt.id.as_str());
        let mine = |p: &PromptFile| self.queue.in_tab(p);
        let waiting = self.queue.items.iter().filter(|p| mine(p)).map(|p| {
            item(
                summary(p),
                self.waiting_note(p, place(p)),
                Some(p.prompt.id.as_str()) == open_id,
                Message::Pick(p.prompt.id.clone()),
            )
        });
        let past = self
            .queue
            .history
            .iter()
            .filter(|d| mine(&d.file))
            .map(|d| {
                let sub = row![
                    text(outcome(d.outcome))
                        .size(11)
                        .font(BOLD)
                        .style(move |t| outcome_text(t, d.outcome)),
                    text(format!("· {}", ago(d.at_ms)))
                        .size(11)
                        .style(text::secondary),
                ]
                .spacing(4);
                item(
                    summary(&d.file),
                    sub.into(),
                    self.queue.is_shown_done(d.key),
                    Message::PickDone(d.key),
                )
            });
        let n_waiting = self.queue.items.iter().filter(|p| mine(p)).count();
        let n_past = self.queue.history.iter().filter(|d| mine(&d.file)).count();
        let mut col = column![section("Waiting", n_waiting)].spacing(2);
        col = if n_waiting == 0 {
            col.push(empty_note("Nothing waiting"))
        } else {
            col.extend(waiting)
        };
        col = col
            .push(container(rule::horizontal(1)).padding([10, 4]))
            .push(section("History", n_past));
        col = if n_past == 0 {
            col.push(empty_note("Answered prompts show here"))
        } else {
            col.extend(past)
        };
        container(scrollable(col.padding(10)).height(Fill))
            .width(Fill)
            .height(Fill)
            .style(|t: &Theme| container::background(t.extended_palette().background.weakest.color))
            .into()
    }

    fn detail(&self) -> Element<'_, Message> {
        let content = match self.queue.shown() {
            Some(Shown::Waiting(p)) => self.waiting_detail(p),
            Some(Shown::Done(d)) => self.done_detail(d),
            None => return nothing_waiting(),
        };
        page(content, 820.0)
    }

    fn waiting_detail<'a>(&'a self, p: &'a PromptFile) -> Element<'a, Message> {
        let req = &p.prompt.request;
        let armed = self.queue.armed(Instant::now());
        let left_s = p.deadline_ms.saturating_sub(dash::now_ms()) / 1000;
        let (status, tone) = match self.auto_left(p, Instant::now()) {
            Some(left) => (format!("Allowed in {}s", secs(left)), Tone::Warning),
            None if left_s < SOON_S => (format!("Expires in {left_s}s"), Tone::Warning),
            None => (format!("Expires in {left_s}s"), Tone::Neutral),
        };
        let choices = column(
            req.choices()
                .iter()
                .map(|c| choice_button(*c, usize::from(c.number()), armed)),
        )
        .spacing(8)
        .max_width(380);
        let copy = if cfg!(target_os = "macos") {
            "⌘C"
        } else {
            "Ctrl+C"
        };
        let mut col = column![
            header(p, badge(status, tone)),
            rule::horizontal(1),
            self.body_box(p),
            fields(p),
            rule::horizontal(1),
            choices,
            text(if self.keys && self.queue.is_reviewing() {
                format!(
                    "Keys 1-{} answer · Esc goes back · {copy} copies selected text",
                    last_number(req)
                )
            } else if self.keys {
                format!(
                    "Keys 1-{} answer · ↑ ↓ move between prompts · {copy} copies selected text",
                    last_number(req)
                )
            } else {
                format!(
                    "Click in the window to answer with keys 1-{}",
                    last_number(req)
                )
            })
            .size(12)
            .style(text::secondary),
        ]
        .spacing(18);
        if let Some(e) = &self.error {
            col = col.push(text(e).size(13).style(text::danger));
        }
        col.into()
    }

    /// A past prompt. Read only: nothing here can answer.
    fn done_detail<'a>(&'a self, d: &'a Done) -> Element<'a, Message> {
        let tone = match d.outcome {
            Outcome::Answered(Choice::Deny) => Tone::Danger,
            Outcome::Answered(_) => Tone::Success,
            Outcome::Auto => Tone::Warning,
            Outcome::Expired => Tone::Neutral,
        };
        column![
            header(&d.file, badge(outcome(d.outcome), tone)),
            rule::horizontal(1),
            self.body_box(&d.file),
            fields(&d.file),
            text(format!("{} {}", outcome(d.outcome), ago(d.at_ms)))
                .size(13)
                .style(text::secondary),
        ]
        .spacing(18)
        .into()
    }

    /// The command in a read-only editor. Only selecting and copying keys reach it, so the
    /// answer keys and arrows still work while it has focus.
    fn body_box<'a>(&'a self, p: &'a PromptFile) -> Element<'a, Message> {
        let label = match &p.prompt.request {
            Request::Command { .. } => "COMMAND",
            Request::Path { .. } => "PATH",
            Request::Tool { .. } => "INPUT",
        };
        column![
            field_label(label),
            editor(&self.body)
                .on_action(Message::Body)
                .key_binding(|k| {
                    Binding::from_key_press(k).filter(|b| {
                        matches!(
                            b,
                            Binding::Copy
                                | Binding::SelectAll
                                | Binding::Select(_)
                                | Binding::Unfocus
                        )
                    })
                })
                .font(Font::MONOSPACE)
                .size(13)
                .padding(12)
                .style(code_box),
        ]
        .spacing(6)
        .into()
    }
}

/// What the read-only editor shows: the agent's full command, or the path and its command.
fn body_text(p: &PromptFile) -> String {
    match &p.prompt.request {
        Request::Command { commands, command } => {
            command.clone().unwrap_or_else(|| commands.join("\n"))
        }
        Request::Path { path, command, .. } => match command {
            Some(c) => format!("{path}\n\n{c}"),
            None => path.clone(),
        },
        Request::Tool { detail, .. } => detail.clone(),
    }
}

fn header<'a>(p: &'a PromptFile, badge: Element<'a, Message>) -> Element<'a, Message> {
    let (headline, sub) = match &p.prompt.request {
        Request::Command { commands, .. } => (
            "Allow these commands?",
            format!("Grants: {}", commands.join(", ")),
        ),
        Request::Path { op, .. } => match op {
            PathOperation::Read => ("Allow reading this path?", "Read access".into()),
            PathOperation::Write => ("Allow writing this path?", "Write access".into()),
        },
        Request::Tool { tool, .. } => ("Allow this tool call?", format!("Claude Code: {tool}")),
    };
    row![
        column![
            text(headline).size(22).font(BOLD),
            text(sub).size(13).style(text::secondary),
        ]
        .spacing(4)
        .width(Fill),
        badge,
    ]
    .spacing(12)
    .align_y(Center)
    .into()
}

/// Where the prompt came from and when.
fn fields(p: &PromptFile) -> Element<'_, Message> {
    let mut col = column![field("Directory", p.prompt.cwd.clone())].spacing(8);
    if let Some(t) = &p.prompt.tmux {
        col = col.push(field("tmux", t.clone()));
    }
    if let Some(s) = &p.prompt.session {
        col = col.push(field("Session", s.clone()));
    }
    col.push(field("Arrived", ago(p.arrived_ms))).into()
}

fn field(label: &str, value: String) -> Element<'_, Message> {
    row![
        text(label).size(12).style(text::secondary).width(90),
        text(value).size(13).width(Fill),
    ]
    .spacing(12)
    .into()
}

fn field_label<'a>(label: impl text::IntoFragment<'a>) -> Element<'a, Message> {
    text(label)
        .size(11)
        .font(BOLD)
        .style(text::secondary)
        .into()
}

/// A list heading with a count.
fn section<'a>(label: impl text::IntoFragment<'a>, n: usize) -> Element<'a, Message> {
    row![field_label(label), space::horizontal(), count(n)]
        .align_y(Center)
        .padding([6, 8])
        .into()
}

fn count<'a>(n: usize) -> Element<'a, Message> {
    container(text(n.to_string()).size(11).font(BOLD))
        .padding([1, 8])
        .style(|t: &Theme| {
            let pair = t.extended_palette().background.strong;
            container::Style {
                background: Some(pair.color.into()),
                text_color: Some(pair.text),
                border: Border::default().rounded(10),
                ..container::Style::default()
            }
        })
        .into()
}

fn tab_button<'a>(
    label: String,
    waiting: usize,
    selected: bool,
    on_press: Message,
) -> Element<'a, Message> {
    let mut r = row![text(label).size(13)].spacing(6).align_y(Center);
    if waiting > 0 {
        r = r.push(count(waiting));
    }
    button(r)
        .padding([5, 12])
        .style(move |t, s| item_style(t, s, selected))
        .on_press(on_press)
        .into()
}

/// An idle tab: clicking the label opens it, and `×` closes it and clears its history.
fn closeable_tab<'a>(label: String, selected: bool, key: String) -> Element<'a, Message> {
    let open = button(text(label).size(13))
        .padding(Padding {
            top: 5.0,
            right: 4.0,
            bottom: 5.0,
            left: 12.0,
        })
        .style(|t: &Theme, status| {
            let p = t.extended_palette();
            let background = matches!(status, button::Status::Hovered | button::Status::Pressed)
                .then_some(p.background.weak.color.into());
            button::Style {
                background,
                text_color: p.background.base.text,
                border: Border::default().rounded(5),
                ..button::Style::default()
            }
        })
        .on_press(Message::Tab(Some(key.clone())));
    let close = button(text("×").size(13).font(BOLD))
        .padding([3, 7])
        .style(|t: &Theme, status| {
            let p = t.extended_palette();
            let (background, text_color) = match status {
                button::Status::Hovered | button::Status::Pressed => {
                    (Some(p.danger.weak.color.into()), p.danger.weak.text)
                }
                button::Status::Active | button::Status::Disabled => (None, p.secondary.base.color),
            };
            button::Style {
                background,
                text_color,
                border: Border::default().rounded(4),
                ..button::Style::default()
            }
        })
        .on_press(Message::CloseTab(key));
    container(row![open, close].spacing(2).align_y(Center))
        .padding(Padding {
            top: 0.0,
            right: 4.0,
            bottom: 0.0,
            left: 0.0,
        })
        .style(move |t: &Theme| {
            let p = t.extended_palette();
            container::Style {
                background: selected.then_some(p.background.strong.color.into()),
                border: Border {
                    color: if selected {
                        p.primary.base.color
                    } else {
                        Color::TRANSPARENT
                    },
                    width: 1.0,
                    radius: 6.0.into(),
                },
                ..container::Style::default()
            }
        })
        .into()
}

/// Closes every idle tab at once, and clears their history.
fn close_idle_button<'a>(idle: usize) -> Element<'a, Message> {
    button(text(format!("Close idle ({idle})")).size(13))
        .padding([5, 12])
        .style(quiet_button)
        .on_press(Message::CloseIdle)
        .into()
}

/// The auto drive switch: red while it is on, since prompts are allowed without an answer.
fn auto_button<'a>(on: bool) -> Element<'a, Message> {
    let label = if on {
        "Auto drive: ON"
    } else {
        "Auto drive: off"
    };
    button(text(label).size(13).font(BOLD))
        .padding([5, 12])
        .style(move |t, s| {
            let mut st = if on {
                button::danger(t, s)
            } else {
                quiet_button(t, s)
            };
            st.border = st.border.rounded(6);
            st
        })
        .on_press(Message::ToggleAuto)
        .into()
}

/// Bottom-of-window strip that counts down to the next prompt auto drive allows.
fn auto_banner<'a>(p: &PromptFile, left: Duration, waiting: usize) -> Element<'a, Message> {
    let mut heading = format!("Auto drive allows this in {}s", secs(left));
    if waiting > 1 {
        heading = format!("{heading} ({waiting} waiting)");
    }
    container(
        column![
            row![
                text(heading).size(13).font(BOLD),
                text("·").size(13),
                container(
                    text(summary(p))
                        .size(12)
                        .font(Font::MONOSPACE)
                        .wrapping(Wrapping::None),
                )
                .clip(true)
                .width(Fill),
            ]
            .spacing(8)
            .align_y(Center),
            progress_bar(0.0..=AUTO_WAIT.as_secs_f32(), left.as_secs_f32())
                .girth(6)
                .style(progress_bar::danger),
        ]
        .spacing(6),
    )
    .width(Fill)
    .padding([8, 14])
    .style(|t: &Theme| {
        let pair = t.extended_palette().warning.weak;
        container::Style {
            background: Some(pair.color.into()),
            text_color: Some(pair.text),
            ..container::Style::default()
        }
    })
    .into()
}

/// Whole seconds left, rounded up, so a countdown starts at its full length and ends at 1.
fn secs(left: Duration) -> u128 {
    left.as_millis().div_ceil(1000)
}

/// Bottom-of-window visual alert strip shown when a new prompt arrives until the user interacts.
fn alert_banner(detail: &str, waiting: usize) -> Element<'_, Message> {
    let heading = if waiting > 1 {
        format!("New prompt waiting ({waiting} total)")
    } else {
        "New prompt waiting".into()
    };
    let dismiss = button(text("Dismiss").size(12).font(BOLD))
        .padding([3, 10])
        .style(|t: &Theme, status| {
            let pair = t.extended_palette().warning.weak;
            let background = matches!(status, button::Status::Hovered | button::Status::Pressed)
                .then_some(Color::from_rgba(0.0, 0.0, 0.0, 0.15).into());
            button::Style {
                background,
                text_color: pair.text,
                border: Border {
                    color: pair.text,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..button::Style::default()
            }
        })
        .on_press(Message::DismissAlert);
    container(
        row![
            text(heading).size(13).font(BOLD),
            text("·").size(13),
            container(
                text(detail)
                    .size(12)
                    .font(Font::MONOSPACE)
                    .wrapping(Wrapping::None),
            )
            .clip(true)
            .width(Fill),
            dismiss,
        ]
        .spacing(8)
        .align_y(Center),
    )
    .width(Fill)
    .padding([8, 14])
    .style(|t: &Theme| {
        let pair = t.extended_palette().warning.weak;
        container::Style {
            background: Some(pair.color.into()),
            text_color: Some(pair.text),
            ..container::Style::default()
        }
    })
    .into()
}

/// The page around a detail or a list: scrolls, centred up to `max_width`.
fn page<'a>(content: impl Into<Element<'a, Message>>, max_width: f32) -> Element<'a, Message> {
    container(scrollable(container(content).padding(24).max_width(max_width)).height(Fill))
        .width(Fill)
        .height(Fill)
        .style(|t: &Theme| container::background(t.extended_palette().background.base.color))
        .into()
}

fn nothing_waiting<'a>() -> Element<'a, Message> {
    container(
        column![
            text("No prompts waiting").size(20).font(BOLD),
            text("New prompts show up here, and the window comes to the front.")
                .size(13)
                .style(text::secondary),
        ]
        .spacing(6)
        .align_x(Center),
    )
    .center(Fill)
    .style(|t: &Theme| container::background(t.extended_palette().background.base.color))
    .into()
}

/// One prompt in the all-sessions view. Not a button, so its `mouse_area` sees double-clicks.
fn entry(title: String, sub: Element<'_, Message>, selected: bool) -> Element<'_, Message> {
    let title = text(title)
        .size(13)
        .font(Font::MONOSPACE)
        .wrapping(Wrapping::None);
    container(column![title, sub].spacing(3))
        .clip(true)
        .padding([8, 10])
        .width(Fill)
        .style(move |t: &Theme| {
            let b = item_style(t, button::Status::Active, selected);
            container::Style {
                background: b.background,
                text_color: Some(b.text_color),
                border: b.border,
                ..container::Style::default()
            }
        })
        .into()
}

fn empty_note(s: &str) -> Element<'_, Message> {
    container(text(s).size(12).style(text::secondary))
        .padding([6, 10])
        .into()
}

/// One prompt in the list: a summary line over a detail line.
fn item(
    title: String,
    sub: Element<'_, Message>,
    selected: bool,
    on_press: Message,
) -> Element<'_, Message> {
    let title = text(title)
        .size(13)
        .font(Font::MONOSPACE)
        .wrapping(Wrapping::None);
    button(container(column![title, sub].spacing(3)).clip(true))
        .padding([8, 10])
        .width(Fill)
        .style(move |t, s| item_style(t, s, selected))
        .on_press(on_press)
        .into()
}

fn item_style(theme: &Theme, status: button::Status, selected: bool) -> button::Style {
    let p = theme.extended_palette();
    let background = if selected {
        Some(p.background.strong.color)
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        Some(p.background.weak.color)
    } else {
        None
    };
    button::Style {
        background: background.map(Into::into),
        text_color: p.background.base.text,
        border: Border {
            color: if selected {
                p.primary.base.color
            } else {
                Color::TRANSPARENT
            },
            width: 1.0,
            radius: 6.0.into(),
        },
        ..button::Style::default()
    }
}

/// The choice a typed key answers: the one with that number, if the prompt offers it.
fn key_choice(req: &Request, key: &str) -> Option<Choice> {
    choice_for_number(req, key.parse().ok()?)
}

/// The highest key a prompt answers to: its last choice's number.
fn last_number(req: &Request) -> u8 {
    req.choices().last().map_or(0, |c| c.number())
}

fn choice_button<'a>(c: Choice, n: usize, armed: bool) -> Element<'a, Message> {
    let key = container(text(n.to_string()).size(11).font(BOLD))
        .padding([1, 7])
        .style(|_: &Theme| container::Style {
            background: Some(Color::from_rgba(1.0, 1.0, 1.0, 0.2).into()),
            border: Border::default().rounded(4),
            ..container::Style::default()
        });
    let style = match c {
        Choice::Deny => button::danger,
        Choice::Once => button::primary,
        _ => quiet_button,
    };
    button(
        row![key, text(c.label()).size(14)]
            .spacing(12)
            .align_y(Center),
    )
    .padding([9, 14])
    .width(Fill)
    .style(move |t, s| {
        let mut st = style(t, s);
        st.border = st.border.rounded(6);
        st
    })
    .on_press_maybe(armed.then_some(Message::Answer(c)))
    .into()
}

/// A choice that is neither the default nor Deny: outlined, so it doesn't look disabled.
fn quiet_button(theme: &Theme, status: button::Status) -> button::Style {
    let p = theme.extended_palette();
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => {
            (p.background.strong.color, p.background.base.text)
        }
        button::Status::Disabled => (p.background.weak.color, p.background.strong.color),
        button::Status::Active => (p.background.weak.color, p.background.base.text),
    };
    button::Style {
        background: Some(background.into()),
        text_color,
        border: Border {
            color: p.background.strong.color,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..button::Style::default()
    }
}

#[derive(Clone, Copy)]
enum Tone {
    Neutral,
    Warning,
    Success,
    Danger,
}

fn badge<'a>(label: String, tone: Tone) -> Element<'a, Message> {
    container(text(label).size(12).font(BOLD))
        .padding([4, 12])
        .style(move |t: &Theme| {
            let p = t.extended_palette();
            let pair = match tone {
                Tone::Neutral => p.background.strong,
                Tone::Warning => p.warning.weak,
                Tone::Success => p.success.weak,
                Tone::Danger => p.danger.weak,
            };
            container::Style {
                background: Some(pair.color.into()),
                text_color: Some(pair.text),
                border: Border::default().rounded(12),
                ..container::Style::default()
            }
        })
        .into()
}

fn outcome_text(theme: &Theme, o: Outcome) -> text::Style {
    match o {
        Outcome::Answered(Choice::Deny) => text::danger(theme),
        Outcome::Answered(_) => text::success(theme),
        Outcome::Auto => text::warning(theme),
        Outcome::Expired => text::secondary(theme),
    }
}

fn code_box(theme: &Theme, status: text_editor::Status) -> text_editor::Style {
    let p = theme.extended_palette();
    let focused = matches!(status, text_editor::Status::Focused { .. });
    text_editor::Style {
        background: p.background.weakest.color.into(),
        border: Border {
            color: if focused {
                p.primary.base.color
            } else {
                p.background.strong.color
            },
            width: 1.0,
            radius: 6.0.into(),
        },
        placeholder: p.secondary.base.color,
        value: p.background.base.text,
        selection: p.primary.weak.color,
    }
}

fn outcome(o: Outcome) -> String {
    match o {
        Outcome::Answered(c) => c.label().to_string(),
        Outcome::Auto => format!("{} (auto)", Choice::Once.label()),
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
        Request::Tool { tool, detail, .. } => {
            let flat: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{tool}: {}", flat.chars().take(160).collect::<String>())
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A path prompt has no 4, so the key 4 answers nothing and Deny stays on 5.
    #[test]
    fn keys_answer_by_choice_number() {
        let path = Request::Path {
            path: "/x".into(),
            op: PathOperation::Write,
            command: None,
        };
        assert_eq!(key_choice(&path, "4"), None);
        assert_eq!(key_choice(&path, "5"), Some(Choice::Deny));
        assert_eq!(key_choice(&path, "x"), None);
    }

    /// Queues a prompt through the files, as a hook does, and returns its nonce.
    fn hook_asks(dir: &std::path::Path, id: &str, request: Request) -> String {
        let prompt = safesh_approval::Prompt {
            id: id.into(),
            cwd: "/p".into(),
            request,
            tmux: None,
            session: None,
            pane: None,
            destructive: false,
        };
        dash::write_prompt(dir, dash::App::Dash, &prompt, dash::now_ms() + 60_000).unwrap()
    }

    #[test]
    fn auto_drive_allows_everything_once_after_the_countdown() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let answer = |id: &str, nonce: &str| dash::read_answer(dir, dash::App::Dash, id, nonce);
        let command = || Request::Command {
            commands: vec!["make".into()],
            command: None,
        };
        let (mut app, _) = App::new(dir.to_path_buf(), None);
        let start = Instant::now();
        let second = Duration::from_secs(1);

        let waiting = hook_asks(dir, "a", command());
        let _ = app.tick(start);
        let _ = app.tick(start + AUTO_WAIT * 2);
        assert_eq!(answer("a", &waiting), None, "off at start");
        assert!(app.next_auto(start).is_none());

        // What already waits gets a full countdown from when auto drive is turned on.
        let _ = app.update(Message::ToggleAuto);
        let on = Instant::now();
        assert_eq!(answer("a", &waiting), None);
        let left = app.next_auto(on).unwrap().1;
        assert!(left <= AUTO_WAIT && left + second > AUTO_WAIT);

        // Every kind of prompt that arrives later gets its own.
        let later = on + second * 4;
        let path = hook_asks(
            dir,
            "b",
            Request::Path {
                path: "/x".into(),
                op: PathOperation::Write,
                command: None,
            },
        );
        let tool = hook_asks(
            dir,
            "c",
            Request::Tool {
                tool: "Edit".into(),
                detail: "{}".into(),
                remember: false,
            },
        );
        let _ = app.tick(later);
        assert_eq!(app.queue.items.len(), 3);
        assert!(app.alert.is_none() && app.chime.is_none(), "no chime");
        let _ = app.tick(on + AUTO_WAIT);
        assert_eq!(answer("a", &waiting), Some(Choice::Once));
        assert_eq!(answer("b", &path), None, "still counting down");
        let _ = app.tick(later + AUTO_WAIT);
        assert_eq!(answer("b", &path), Some(Choice::Once));
        assert_eq!(answer("c", &tool), Some(Choice::Once));
        assert!(app.queue.items.is_empty());
        assert_eq!(app.queue.history.len(), 3);
        assert!(app.queue.history.iter().all(|d| d.outcome == Outcome::Auto));
    }

    #[test]
    fn auto_drive_leaves_destructive_commands_to_the_user() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut app, _) = App::new(dir.to_path_buf(), None);
        let _ = app.update(Message::ToggleAuto);
        let prompt = safesh_approval::Prompt {
            id: "a".into(),
            cwd: "/p".into(),
            request: Request::Path {
                path: "/p/.git".into(),
                op: PathOperation::Write,
                command: Some("rm -rf .git".into()),
            },
            tmux: None,
            session: None,
            pane: None,
            destructive: true,
        };
        let nonce =
            dash::write_prompt(dir, dash::App::Dash, &prompt, dash::now_ms() + 60_000).unwrap();
        let start = Instant::now();
        let _ = app.tick(start);
        assert!(app.next_auto(start).is_none(), "no countdown");
        assert!(
            app.alert.is_some() && app.chime.is_some(),
            "alerts the user"
        );
        let _ = app.tick(start + AUTO_WAIT * 2);
        assert_eq!(dash::read_answer(dir, dash::App::Dash, "a", &nonce), None);
        assert_eq!(app.queue.items.len(), 1);
    }

    #[test]
    fn the_user_can_step_in_during_the_countdown() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let answer = |id: &str, nonce: &str| dash::read_answer(dir, dash::App::Dash, id, nonce);
        let command = || Request::Command {
            commands: vec!["make".into()],
            command: None,
        };
        let (mut app, _) = App::new(dir.to_path_buf(), None);
        let _ = app.update(Message::ToggleAuto);
        let start = Instant::now();

        // Denied by the user: auto drive doesn't answer it again.
        let denied = hook_asks(dir, "a", command());
        let _ = app.tick(start);
        app.queue.review("a", start);
        app.answer(Choice::Deny, start + queue::ARM_DELAY);
        let _ = app.tick(start + AUTO_WAIT);
        assert_eq!(answer("a", &denied), Some(Choice::Deny));

        // Turned off mid-count: the prompt waits for the user.
        let kept = hook_asks(dir, "b", command());
        let _ = app.tick(start);
        let _ = app.update(Message::ToggleAuto);
        let _ = app.tick(start + AUTO_WAIT * 2);
        assert_eq!(answer("b", &kept), None);
        assert_eq!(app.queue.items.len(), 1);
    }

    #[test]
    fn countdown_seconds_round_up() {
        assert_eq!(secs(AUTO_WAIT), 10);
        assert_eq!(secs(Duration::from_millis(9_001)), 10);
        assert_eq!(secs(Duration::from_millis(200)), 1);
        assert_eq!(secs(Duration::ZERO), 0);
    }
}
