//! Ask the user directly for an approval: tmux popup or desktop dialog (osascript, zenity or
//! kdialog, or a Windows Forms dialog run by `powershell.exe` on Windows), the `safesh-dash` or
//! `safesh-tui` app, or TOA. A prompt shows on every available channel at once, and the first
//! answer wins. The tmux popup is held back while the desktop dashboard or dialog shows it.
//!
//! A channel either returns the user's choice or `None`. `None` means the caller falls back to
//! the text menu. It never means allow.

mod chime;
mod dash;
mod files;
mod gui;
pub mod once;
mod proc;
mod tmux;
pub mod toa;
pub mod ui;

#[allow(unused_imports)]
pub use toa::{
    ApprovalOutcome, CommandApprovalRequest, PathAccessMode, PathApprovalOutcome,
    PathApprovalRequest, ToaChannel, resolve_approval, resolve_path_approval,
};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use safesh_approval::dash::App;
pub use safesh_approval::{
    Choice, Prompt, Request, body_lines, choice_from_label, numbered_labels,
};
use safesh_policy::config::Sound;
use safesh_policy::host::host_var_str;

/// `Prompt::tmux` and `Prompt::pane`.
#[must_use]
pub fn tmux_place(env: &Env) -> (Option<String>, Option<String>) {
    tmux::place(env).unzip()
}

/// The env vars channels look at, captured once.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub vars: HashMap<String, String>,
    pub macos: bool,
    pub windows: bool,
    /// Windows dir (`C:\Windows`), from Win32. The dialog child gets it as `SystemRoot`.
    pub win_root: Option<PathBuf>,
    /// Path to this safesh binary, for the tmux popup.
    pub exe: PathBuf,
    pub state_dir: PathBuf,
    /// Where `tmux`, `osascript`, `zenity`, `kdialog` and `powershell.exe` are looked up. Never
    /// `$PATH`: at runtime the env comes from the agent's shell, which could put a fake dialog
    /// first. On Windows it is `System32\WindowsPowerShell\v1.0`, with the system dir from Win32.
    pub bin_dirs: Vec<PathBuf>,
    /// A desktop of this user is on screen, so a dialog can be seen. Only the GUI channel reads it.
    pub desktop: bool,
    /// The plain `TMUX_PANE`. It differs from the pinned one when an agent opened this pane and
    /// started another agent in it. A script can fake it, so it is only compared.
    pub own_pane: Option<String>,
}

impl Env {
    /// Channel settings. A nested safesh takes them from the pins, like policy's `HOST_KEYS`.
    pub const KEYS: &[&str] = &[
        "SAFESH_APPROVAL",
        "TMUX",
        "TMUX_PANE",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
        // Windows: `Console` or `RDP-Tcp#N` in a desktop session; unset over SSH and in services.
        "SESSIONNAME",
        // TOA Gateway and Host Engine environment variables.
        "TOA_GATEWAY_URL",
        "TOA_HOOK_TOKEN",
        "TOA_TERMINAL_ID",
        "TOA_API_DISCOVERY",
    ];

    #[cfg(not(windows))]
    const BIN_DIRS: &[&str] = &["/usr/bin", "/bin", "/opt/homebrew/bin", "/usr/local/bin"];

    #[must_use]
    pub fn from_process(state_dir: &Path) -> Self {
        let vars: HashMap<String, String> = Self::KEYS
            .iter()
            .filter_map(|k| host_var_str(k).map(|v| ((*k).to_string(), v)))
            .collect();
        #[cfg(windows)]
        let win_root =
            safesh_policy::compat::system_dir().and_then(|d| d.parent().map(Path::to_path_buf));
        #[cfg(not(windows))]
        let win_root = None;
        let desktop = gui::desktop_on_screen(&vars);
        Self {
            vars,
            macos: cfg!(target_os = "macos"),
            windows: cfg!(windows),
            win_root,
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("safesh")),
            state_dir: state_dir.to_path_buf(),
            bin_dirs: Self::bin_dirs(),
            desktop,
            own_pane: std::env::var("TMUX_PANE").ok().filter(|p| !p.is_empty()),
        }
    }

    /// Debug builds let e2e tests point at fake channel binaries. Release builds never do.
    fn bin_dirs() -> Vec<PathBuf> {
        #[cfg(debug_assertions)]
        if let Some(d) = std::env::var_os("SAFESH_TEST_BIN_DIRS") {
            return std::env::split_paths(&d).collect();
        }
        #[cfg(windows)]
        return safesh_policy::compat::system_dir()
            .map(|d| d.join("WindowsPowerShell").join("v1.0"))
            .into_iter()
            .collect();
        #[cfg(not(windows))]
        Self::BIN_DIRS.iter().map(PathBuf::from).collect()
    }

    /// First executable file called `name` in `bin_dirs`.
    #[must_use]
    pub fn find_bin(&self, name: &str) -> Option<PathBuf> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        self.bin_dirs.iter().map(|d| d.join(name)).find(|p| {
            #[cfg(unix)]
            let exec = |m: &std::fs::Metadata| m.permissions().mode() & 0o111 != 0;
            // Windows has no exec bit; the name carries `.exe`.
            #[cfg(not(unix))]
            let exec = |_: &std::fs::Metadata| true;
            p.metadata().is_ok_and(|m| m.is_file() && exec(&m))
        })
    }

    #[must_use]
    pub fn var(&self, k: &str) -> Option<&str> {
        self.vars.get(k).map(String::as_str)
    }

    fn over_ssh(&self) -> bool {
        ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|k| self.var(k).is_some())
    }
}

pub trait Channel: Send + Sync {
    fn available(&self, env: &Env) -> bool;
    /// `None` means no answer: timeout, closed window, channel error, or `cancel` set. Once
    /// `cancel` is set, the channel takes its prompt off the screen and returns soon.
    fn ask(
        &self,
        env: &Env,
        prompt: &Prompt,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Option<Choice>;
    /// Whether this channel requires modal serialization via `files::Queue::wait_turn`.
    /// Desktop dialogs and tmux popups are modal and collide if shown simultaneously.
    /// Non-modal channels such as TOA (`ToaChannel`) manage multiplexed queues centrally
    /// and must not acquire the local machine-wide UI lock.
    fn is_modal(&self) -> bool {
        true
    }
    /// Whether the hook plays the chime while this channel asks. The desktop dashboard plays
    /// its own.
    fn chimes(&self) -> bool {
        true
    }
    /// Config name, for the trace.
    fn name(&self) -> &'static str {
        "channel"
    }
}

/// Approval channels by config name. `ask` is not here: it is hook output, not a channel driver.
fn channel(name: &str) -> Option<Arc<dyn Channel>> {
    match name {
        "dashboard" => Some(Arc::new(dash::Dash(App::Dash))),
        "tui" => Some(Arc::new(dash::Dash(App::Tui))),
        "toa" => Some(Arc::new(toa::ToaChannel)),
        "tmux" => Some(Arc::new(tmux::Tmux)),
        "gui" => Some(Arc::new(gui::Gui)),
        _ => None,
    }
}

/// How long a prompt may take.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Time the user gets once the prompt is on screen.
    pub show: Duration,
    /// Hard stop for queue wait plus showing. The caller sets it to fit its own outer timeout
    /// (hook timeout, or the agent's Bash tool timeout).
    pub give_up_at: Instant,
}

/// After the first answer, how long the other channels get to take the prompt off the screen.
const CLOSE_GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(100);

/// Fields of the `approval.end` trace event: the prompt's kind, the numbers it offered, and
/// the picked choice with its number, so a trace shows exactly what the user picked.
pub fn end_fields(pending: &str, request: &Request, choice: Option<Choice>) -> serde_json::Value {
    let kind = match request {
        Request::Command { .. } => "command",
        Request::Path { .. } => "path",
        Request::Tool { .. } => "tool",
    };
    let offered: Vec<u8> = request.choices().iter().map(|c| c.number()).collect();
    serde_json::json!({
        "pending": pending,
        "request": kind,
        "offered": offered,
        "choice": choice.map(Choice::label),
        "number": choice.map(Choice::number),
    })
}

/// Shows the prompt on every available channel in `order` at once, except the tmux popup while
/// the desktop dashboard or dialog shows it. The first answer wins, and the other channels
/// close the prompt. `sound` plays when the prompt first shows, then every
/// 5 seconds for up to 30 seconds, until the call returns. Setting `stop` ends the call with no
/// answer.
#[must_use]
pub fn ask_user(
    order: &[String],
    env: &Env,
    prompt: &Prompt,
    timing: Timing,
    sound: &Sound,
    stop: &AtomicBool,
) -> Option<Choice> {
    let channels: Vec<Arc<dyn Channel>> = order.iter().filter_map(|n| channel(n)).collect();
    ask_with(&channels, env, prompt, timing, sound, stop)
}

/// What every channel thread of one `ask_with` call shares.
struct Shared {
    env: Env,
    prompt: Prompt,
    sound: Sound,
    chime_on: bool,
    chime: Mutex<Option<chime::Chime>>,
    cancel: AtomicBool,
}

impl Shared {
    /// One chime per call, started when the first channel shows the prompt.
    fn start_chime(&self) {
        if !self.chime_on {
            return;
        }
        if let Ok(mut c) = self.chime.lock()
            && c.is_none()
        {
            *c = chime::start(&self.env, &self.sound);
        }
    }

    fn ask(&self, ch: &dyn Channel, deadline: Instant) -> Done {
        let name = ch.name();
        crate::trace::event("approval.ask", serde_json::json!({ "channel": name }));
        let choice = ch.ask(&self.env, &self.prompt, deadline, &self.cancel);
        let ev = if choice.is_some() {
            "approval.answer"
        } else {
            "approval.no_answer"
        };
        crate::trace::event(ev, serde_json::json!({ "channel": name }));
        Done {
            name,
            choice,
            failed: choice.is_none()
                && Instant::now() < deadline
                && !self.cancel.load(Ordering::Relaxed),
        }
    }
}

/// One channel's result in `ask_with`.
struct Done {
    name: &'static str,
    choice: Option<Choice>,
    /// No answer before the deadline, and nothing cancelled it: the app closed the prompt, or
    /// the dialog could not start.
    failed: bool,
}

/// While the desktop dashboard or a desktop dialog shows the prompt, the tmux popup is held
/// back. It would only cover the agent's pane.
fn holds_back_tmux(name: &str) -> bool {
    name == "dashboard" || name == "gui"
}

/// Modal channels (desktop dialog, tmux popup) collide when two prompts are on screen, so
/// they wait for this machine's prompt queue. Then the ones given show this prompt together.
fn spawn_modal(
    shared: &Arc<Shared>,
    modal: Vec<Arc<dyn Channel>>,
    timing: Timing,
    tx: &mpsc::Sender<Done>,
) {
    let (shared, tx) = (Arc::clone(shared), tx.clone());
    std::thread::spawn(move || {
        crate::trace::step("waiting for the prompt queue");
        let s = &shared;
        let turn =
            files::Queue::wait_turn(&s.env.state_dir, &s.prompt.id, timing.give_up_at, &s.cancel);
        if turn.is_none() {
            crate::trace::event("approval.queue_busy", serde_json::json!({}));
            for ch in &modal {
                let _ = tx.send(Done {
                    name: ch.name(),
                    choice: None,
                    failed: false,
                });
            }
            return;
        }
        let deadline = (Instant::now() + timing.show).min(timing.give_up_at);
        s.start_chime();
        std::thread::scope(|scope| {
            for ch in &modal {
                let tx = tx.clone();
                scope.spawn(move || {
                    let _ = tx.send(s.ask(ch.as_ref(), deadline));
                });
            }
        });
        drop(turn);
    });
}

/// Like `ask_user`, with the channels given. Tests pass fakes here.
#[must_use]
pub fn ask_with(
    channels: &[Arc<dyn Channel>],
    env: &Env,
    prompt: &Prompt,
    timing: Timing,
    sound: &Sound,
    stop: &AtomicBool,
) -> Option<Choice> {
    if env.var("SAFESH_APPROVAL") == Some("off") {
        return None;
    }
    let mut shown: Vec<Arc<dyn Channel>> = channels
        .iter()
        .filter(|c| c.available(env))
        .cloned()
        .collect();
    // The desktop dashboard is on screen already, so a desktop dialog would only repeat it.
    if shown.iter().any(|c| c.name() == "dashboard") {
        shown.retain(|c| c.name() != "gui");
    }
    // tmux waits in reserve. It shows if every channel that held it back fails.
    let mut held: Vec<Arc<dyn Channel>> = Vec::new();
    let mut holders = shown.iter().filter(|c| holds_back_tmux(c.name())).count();
    if holders > 0 {
        (held, shown) = shown.into_iter().partition(|c| c.name() == "tmux");
    }
    if shown.is_empty() {
        return None;
    }
    crate::trace::step(format!(
        "waiting for the user via {}",
        shown
            .iter()
            .map(|c| c.name())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    let shared = Arc::new(Shared {
        env: env.clone(),
        prompt: prompt.clone(),
        sound: sound.clone(),
        // A channel that plays its own sound is enough.
        chime_on: shown.iter().all(|c| c.chimes()),
        chime: Mutex::new(None),
        cancel: AtomicBool::new(false),
    });
    let mut left = shown.len();
    let (modal, free): (Vec<_>, Vec<_>) = shown.into_iter().partition(|c| c.is_modal());
    let (tx, rx) = mpsc::channel::<Done>();

    // Non-modal channels (dashboards, TOA) queue prompts themselves, so they show at once.
    for ch in free {
        let (shared, tx) = (Arc::clone(&shared), tx.clone());
        std::thread::spawn(move || {
            let deadline = (Instant::now() + timing.show).min(timing.give_up_at);
            shared.start_chime();
            let _ = tx.send(shared.ask(ch.as_ref(), deadline));
        });
    }
    if !modal.is_empty() {
        spawn_modal(&shared, modal, timing, &tx);
    }

    let mut answer = None;
    while left > 0 && answer.is_none() {
        match rx.recv_timeout(POLL) {
            Ok(done) => {
                left -= 1;
                answer = done.choice;
                if holds_back_tmux(done.name) {
                    holders -= 1;
                    // A failed dashboard or dialog must not leave the prompt on no channel.
                    if done.failed && holders == 0 && !held.is_empty() {
                        crate::trace::step(format!("{} failed, showing tmux", done.name));
                        left += held.len();
                        spawn_modal(&shared, std::mem::take(&mut held), timing, &tx);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => {}
            Err(_) => break,
        }
    }
    drop(tx);
    // Take the prompt off every other channel, and give them a moment to do it before the
    // caller moves on or the process exits.
    shared.cancel.store(true, Ordering::Relaxed);
    let end = Instant::now() + CLOSE_GRACE;
    while left > 0
        && rx
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .is_ok()
    {
        left -= 1;
    }
    if let Ok(mut c) = shared.chime.lock() {
        c.take();
    }
    answer
}

/// While alive, SIGTERM, SIGINT and SIGHUP set [`Self::flag`] instead of ending the process.
/// `ask_user` then takes its prompts off every channel. Dropping it ends the process if one of
/// those signals came in, and lets later ones end it as usual.
///
/// An agent kills its hook when the user answers in the agent's own terminal first.
pub struct SignalStop {
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    done: Arc<AtomicBool>,
}

impl SignalStop {
    #[must_use]
    pub fn install() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let done = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        for sig in [
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGHUP,
        ] {
            // The first one listed runs first: once `done`, the default action ends the process.
            let _ = signal_hook::flag::register_conditional_default(sig, Arc::clone(&done));
            let _ = signal_hook::flag::register(sig, Arc::clone(&stop));
        }
        Self {
            stop,
            #[cfg(unix)]
            done,
        }
    }

    #[must_use]
    pub fn flag(&self) -> &AtomicBool {
        &self.stop
    }
}

impl Drop for SignalStop {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            self.done.store(true, Ordering::Relaxed);
            if self.stop.load(Ordering::Relaxed) {
                let _ =
                    signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGTERM);
            }
        }
    }
}

/// `safesh approve-ask`: shows one prompt and prints the choice. For manual and integration
/// tests only. It grants nothing, so `bin_dirs` may be overridden here.
pub fn cli_ask(
    id: &str,
    request: Request,
    channels: &[String],
    timing: Timing,
    bin_dirs: Vec<PathBuf>,
) -> u8 {
    let host = safesh_policy::host::HostEnv::from_process();
    let mut env = Env::from_process(&host.state_dir);
    if !bin_dirs.is_empty() {
        env.bin_dirs = bin_dirs;
        // Fake dialogs need no real desktop.
        env.desktop = true;
    }
    let (tmux, pane) = tmux_place(&env);
    let prompt = Prompt {
        id: id.to_string(),
        cwd: std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        request,
        tmux,
        session: None,
        pane,
        destructive: false,
    };
    // Like the hook: a kill takes the prompt off every channel first.
    let signals = SignalStop::install();
    let choice = ask_user(
        channels,
        &env,
        &prompt,
        timing,
        &Sound::default(),
        signals.flag(),
    );
    drop(signals);
    match choice {
        Some(c) => println!("{c:?}"),
        None => println!("none"),
    }
    0
}

#[cfg(test)]
mod fanout_tests {
    use super::*;

    type Log = Arc<Mutex<Vec<String>>>;

    /// Answers `answer` after `after`, or fails after `fails`, else waits until cancelled or
    /// the deadline passes.
    struct Fake {
        name: &'static str,
        modal: bool,
        chimes: bool,
        available: bool,
        answer: Option<(Duration, Choice)>,
        fails: Option<Duration>,
        log: Log,
    }

    fn new_fake(name: &'static str, modal: bool, log: &Log) -> Fake {
        Fake {
            name,
            modal,
            chimes: name != "dashboard",
            available: true,
            answer: None,
            fails: None,
            log: Arc::clone(log),
        }
    }

    fn fake(
        name: &'static str,
        modal: bool,
        answer: Option<(u64, Choice)>,
        log: &Log,
    ) -> Arc<dyn Channel> {
        Arc::new(Fake {
            answer: answer.map(|(ms, c)| (Duration::from_millis(ms), c)),
            ..new_fake(name, modal, log)
        })
    }

    /// Shows the prompt, then gives up with no answer after `ms`, long before its deadline:
    /// an app that closed the prompt or a dialog that could not start.
    fn failing(name: &'static str, modal: bool, ms: u64, log: &Log) -> Arc<dyn Channel> {
        Arc::new(Fake {
            fails: Some(Duration::from_millis(ms)),
            ..new_fake(name, modal, log)
        })
    }

    /// Not available, like the desktop dialog with no desktop on screen.
    fn unavailable(name: &'static str, modal: bool, log: &Log) -> Arc<dyn Channel> {
        Arc::new(Fake {
            available: false,
            ..new_fake(name, modal, log)
        })
    }

    impl Channel for Fake {
        fn available(&self, _: &Env) -> bool {
            self.available
        }
        fn is_modal(&self) -> bool {
            self.modal
        }
        fn chimes(&self) -> bool {
            self.chimes
        }
        fn name(&self) -> &'static str {
            self.name
        }
        fn ask(
            &self,
            env: &Env,
            prompt: &Prompt,
            deadline: Instant,
            cancel: &AtomicBool,
        ) -> Option<Choice> {
            // A ticket in the queue dir means this call holds the machine-wide prompt turn.
            let holds_turn = std::fs::read_dir(files::ui_dir(&env.state_dir).join("queue"))
                .is_ok_and(|d| {
                    d.flatten()
                        .any(|e| e.file_name().to_string_lossy().ends_with(&prompt.id))
                });
            let log = |s: String| self.log.lock().unwrap().push(s);
            // Only modal channels must hold the turn. Non-modal ones race the modal thread.
            if self.modal {
                log(format!("{} shown turn={holds_turn}", self.name));
            } else {
                log(format!("{} shown", self.name));
            }
            let start = Instant::now();
            loop {
                if let Some((after, c)) = self.answer
                    && start.elapsed() >= after
                {
                    return Some(c);
                }
                if let Some(after) = self.fails
                    && start.elapsed() >= after
                {
                    log(format!("{} failed", self.name));
                    return None;
                }
                if cancel.load(Ordering::Relaxed) {
                    log(format!("{} closed", self.name));
                    return None;
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn prompt(id: &str) -> Prompt {
        Prompt {
            id: id.into(),
            cwd: "/".into(),
            request: Request::Command {
                commands: vec!["ls".into()],
                command: None,
            },
            tmux: None,
            session: None,
            pane: None,
            destructive: false,
        }
    }

    fn timing() -> Timing {
        Timing {
            show: Duration::from_secs(5),
            give_up_at: Instant::now() + Duration::from_secs(10),
        }
    }

    fn env(dir: &tempfile::TempDir) -> Env {
        Env {
            state_dir: dir.path().to_path_buf(),
            ..Env::default()
        }
    }

    fn run(channels: &[Arc<dyn Channel>], stop: &AtomicBool) -> Option<Choice> {
        let dir = tempfile::tempdir().unwrap();
        ask_with(
            channels,
            &env(&dir),
            &prompt("fan-1"),
            timing(),
            &Sound::On(false),
            stop,
        )
    }

    fn sorted(log: &Log) -> Vec<String> {
        let mut v = log.lock().unwrap().clone();
        v.sort();
        v
    }

    #[test]
    fn every_channel_shows_and_the_first_answer_closes_the_rest() {
        let log = Log::default();
        let channels = [
            fake("toa", false, None, &log),
            fake("tui", false, Some((150, Choice::Session)), &log),
            fake("tmux", true, None, &log),
        ];
        let start = Instant::now();
        assert_eq!(
            run(&channels, &AtomicBool::new(false)),
            Some(Choice::Session)
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(
            sorted(&log),
            [
                "tmux closed",
                "tmux shown turn=true",
                "toa closed",
                "toa shown",
                "tui shown",
            ]
        );
    }

    #[test]
    fn tmux_is_held_back_while_the_dashboard_runs() {
        let log = Log::default();
        let channels = [
            fake("dashboard", false, Some((150, Choice::Once)), &log),
            fake("tui", false, None, &log),
            fake("tmux", true, None, &log),
        ];
        assert_eq!(run(&channels, &AtomicBool::new(false)), Some(Choice::Once));
        assert_eq!(sorted(&log), ["dashboard shown", "tui closed", "tui shown"]);
    }

    #[test]
    fn tmux_is_held_back_while_a_desktop_dialog_shows() {
        let log = Log::default();
        let channels = [
            fake("toa", false, None, &log),
            fake("tmux", true, None, &log),
            fake("gui", true, Some((150, Choice::Deny)), &log),
        ];
        assert_eq!(run(&channels, &AtomicBool::new(false)), Some(Choice::Deny));
        assert_eq!(
            sorted(&log),
            ["gui shown turn=true", "toa closed", "toa shown"]
        );
    }

    #[test]
    fn tmux_shows_when_no_dashboard_runs_and_no_dialog_can_show() {
        let log = Log::default();
        let channels = [
            unavailable("dashboard", false, &log),
            fake("toa", false, None, &log),
            fake("tmux", true, Some((150, Choice::Project)), &log),
            unavailable("gui", true, &log),
        ];
        assert_eq!(
            run(&channels, &AtomicBool::new(false)),
            Some(Choice::Project)
        );
        assert_eq!(
            sorted(&log),
            ["tmux shown turn=true", "toa closed", "toa shown"]
        );
    }

    /// The log in arrival order, so a test can see what showed after what.
    fn in_order(log: &Log) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[test]
    fn tmux_comes_back_when_the_dashboard_fails() {
        let log = Log::default();
        let channels = [
            failing("dashboard", false, 100, &log),
            fake("tmux", true, Some((100, Choice::Session)), &log),
        ];
        assert_eq!(
            run(&channels, &AtomicBool::new(false)),
            Some(Choice::Session)
        );
        assert_eq!(
            in_order(&log),
            [
                "dashboard shown",
                "dashboard failed",
                "tmux shown turn=true"
            ]
        );
    }

    #[test]
    fn tmux_comes_back_when_the_desktop_dialog_fails() {
        let log = Log::default();
        let channels = [
            fake("tmux", true, Some((100, Choice::Once)), &log),
            failing("gui", true, 100, &log),
        ];
        assert_eq!(run(&channels, &AtomicBool::new(false)), Some(Choice::Once));
        assert_eq!(
            in_order(&log),
            ["gui shown turn=true", "gui failed", "tmux shown turn=true"]
        );
    }

    #[test]
    fn tmux_stays_away_when_the_dashboard_only_times_out() {
        let log = Log::default();
        let dir = tempfile::tempdir().unwrap();
        let t = Timing {
            show: Duration::from_millis(200),
            give_up_at: Instant::now() + Duration::from_secs(5),
        };
        let channels = [
            fake("dashboard", false, None, &log),
            fake("tmux", true, Some((50, Choice::Once)), &log),
        ];
        let got = ask_with(
            &channels,
            &env(&dir),
            &prompt("timeout-1"),
            t,
            &Sound::On(false),
            &AtomicBool::new(false),
        );
        assert_eq!(got, None);
        assert_eq!(in_order(&log), ["dashboard shown"]);
    }

    #[test]
    fn gui_is_skipped_only_when_the_desktop_dashboard_runs() {
        let log = Log::default();
        let channels = [
            fake("dashboard", false, Some((50, Choice::Once)), &log),
            fake("gui", true, None, &log),
        ];
        assert_eq!(run(&channels, &AtomicBool::new(false)), Some(Choice::Once));
        assert!(log.lock().unwrap().iter().all(|l| !l.starts_with("gui")));

        let log = Log::default();
        let channels = [
            fake("tui", false, Some((150, Choice::Once)), &log),
            fake("gui", true, None, &log),
        ];
        assert_eq!(run(&channels, &AtomicBool::new(false)), Some(Choice::Once));
        assert!(log.lock().unwrap().iter().any(|l| l == "gui closed"));
    }

    #[test]
    fn no_answer_anywhere_is_none() {
        let log = Log::default();
        let dir = tempfile::tempdir().unwrap();
        let t = Timing {
            show: Duration::from_millis(100),
            give_up_at: Instant::now() + Duration::from_secs(5),
        };
        let channels = [
            fake("toa", false, None, &log),
            fake("tmux", true, None, &log),
        ];
        let got = ask_with(
            &channels,
            &env(&dir),
            &prompt("none-1"),
            t,
            &Sound::On(false),
            &AtomicBool::new(false),
        );
        assert_eq!(got, None);
    }

    #[test]
    fn stop_closes_every_channel() {
        let log = Log::default();
        let channels = [
            fake("tui", false, None, &log),
            fake("tmux", true, None, &log),
        ];
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        assert_eq!(run(&channels, &stop), None);
        t.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(
            sorted(&log),
            [
                "tmux closed",
                "tmux shown turn=true",
                "tui closed",
                "tui shown",
            ]
        );
    }

    #[test]
    fn a_busy_queue_leaves_non_modal_channels_asking() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(&dir);
        // Another prompt holds the queue for the whole call.
        let _held = files::Queue::wait_turn(
            &env.state_dir,
            "other",
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(false),
        )
        .unwrap();
        let log = Log::default();
        let channels = [
            fake("tmux", true, None, &log),
            fake("tui", false, Some((300, Choice::Project)), &log),
        ];
        let t = Timing {
            show: Duration::from_secs(5),
            give_up_at: Instant::now() + Duration::from_millis(900),
        };
        // The tmux popup waits for the queue; the tui shows at once and answers.
        let got = ask_with(
            &channels,
            &env,
            &prompt("busy-1"),
            t,
            &Sound::On(false),
            &AtomicBool::new(false),
        );
        assert_eq!(got, Some(Choice::Project));
        assert!(log.lock().unwrap().iter().all(|l| !l.starts_with("tmux")));
    }

    /// Runs `channels` with a fake `paplay` that logs each sound file it gets, and returns
    /// that log.
    #[cfg(unix)]
    fn chime_log(sound: &Sound, names: &[&'static str]) -> String {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sounds = dir.path().join("played");
        let player = dir.path().join("paplay");
        std::fs::write(
            &player,
            format!("#!/bin/sh\necho \"$1\" >> '{}'\n", sounds.display()),
        )
        .unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            state_dir: dir.path().to_path_buf(),
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        let log = Log::default();
        // The last channel answers after the first play had time to land.
        let channels: Vec<Arc<dyn Channel>> = names
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let answer = (i + 1 == names.len()).then_some((600, Choice::Once));
                fake(n, n == "tmux", answer, &log)
            })
            .collect();
        let got = ask_with(
            &channels,
            &env,
            &prompt("chime-1"),
            timing(),
            sound,
            &AtomicBool::new(false),
        );
        assert_eq!(got, Some(Choice::Once));
        // Let a second, unwanted play land before reading.
        std::thread::sleep(Duration::from_millis(200));
        std::fs::read_to_string(&sounds).unwrap_or_default()
    }

    #[cfg(unix)]
    #[test]
    fn chime_plays_once_for_all_channels() {
        let played = chime_log(&Sound::File("/x/ding.oga".into()), &["tui", "tmux"]);
        assert_eq!(played, "/x/ding.oga\n");
    }

    #[cfg(unix)]
    #[test]
    fn no_chime_when_off_or_the_dashboard_plays_its_own() {
        assert_eq!(chime_log(&Sound::On(false), &["tmux"]), "");
        assert_eq!(
            chime_log(&Sound::File("/x/ding.oga".into()), &["dashboard", "tui"]),
            ""
        );
    }
}
