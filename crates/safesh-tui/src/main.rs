//! `safesh-tui`: a terminal dashboard that queues safesh approval prompts, oldest first.
//!
//! While it runs, hooks send prompts here (channel `tui`), over its socket on Unix or through
//! files. Pick a prompt with Up/Down or j/k and answer it with a digit. Digits are ignored for a
//! moment after the selected prompt changes, so a key meant for something else can't answer.

mod model;
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix listener makes events")
)]
mod sock;

use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use safesh_approval::dash::{self, PromptFile};
use safesh_approval::{Choice, Prompt, Request, numbered_labels};
use safesh_policy::host::HostEnv;

use model::{Model, Outcome};

/// How often the prompt files are read.
const POLL_FILES: Duration = Duration::from_millis(500);
/// How long to wait for a key before redrawing.
const TICK: Duration = Duration::from_millis(200);
/// Lines moved by Page Up and Page Down in the detail pane.
const PAGE: u16 = 5;

fn main() {
    let state_dir = HostEnv::from_process().state_dir;
    // Held until `main` returns. Hooks see the channel as available while it is held.
    let Some(_lock) = dash::lock_app(&state_dir, dash::App::Tui) else {
        eprintln!(
            "safesh-tui: already running, or {} is not usable",
            dash::dir(&state_dir, dash::App::Tui).display()
        );
        std::process::exit(1);
    };
    let (tx, rx) = mpsc::channel();
    sock::listen(&state_dir, tx);
    // Restores the terminal on panic too.
    let mut terminal = ratatui::init();
    let result = App::new(state_dir, rx).run(&mut terminal);
    ratatui::restore();
    if let Err(e) = result {
        eprintln!("safesh-tui: {e}");
        std::process::exit(1);
    }
}

struct App {
    state_dir: PathBuf,
    events: Receiver<sock::Event>,
    model: Model,
    /// Socket prompts still waiting, with their reply.
    sock: Vec<sock::Arrival>,
    /// File prompts from the last read.
    files: Vec<PromptFile>,
    read_at: Option<Instant>,
    /// Detail pane scroll, for the prompt with this id.
    scroll: u16,
    scroll_for: Option<String>,
    error: Option<String>,
}

impl App {
    fn new(state_dir: PathBuf, events: Receiver<sock::Event>) -> Self {
        Self {
            state_dir,
            events,
            model: Model::new(Instant::now()),
            sock: Vec::new(),
            files: Vec::new(),
            read_at: None,
            scroll: 0,
            scroll_for: None,
            error: None,
        }
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        loop {
            self.refresh(Instant::now());
            terminal.draw(|f| self.draw(f))?;
            if event::poll(TICK)?
                && let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
            {
                // So a prompt that left since the draw can't take the key.
                self.refresh(Instant::now());
                if self.key(k, Instant::now()) {
                    return Ok(());
                }
            }
        }
    }

    /// Takes socket events, reads the files when due, and updates the model.
    fn refresh(&mut self, now: Instant) {
        while let Ok(e) = self.events.try_recv() {
            match e {
                sock::Event::Arrived(a) => {
                    self.sock.retain(|s| s.file.prompt.id != a.file.prompt.id);
                    self.sock.push(*a);
                }
                sock::Event::Gone(id) => self.sock.retain(|s| s.file.prompt.id != id),
            }
        }
        if self.read_at.is_none_or(|t| now >= t + POLL_FILES) {
            self.files = dash::list_prompts(&self.state_dir, dash::App::Tui);
            self.read_at = Some(now);
        }
        let mut items = self.files.clone();
        items.extend(self.sock.iter().map(|s| s.file.clone()));
        self.model.set(items, dash::now_ms(), now);
        let id = self.model.selected().map(|p| p.prompt.id.clone());
        if id != self.scroll_for {
            self.scroll = 0;
            self.scroll_for = id;
        }
    }

    /// Handles a key press. Returns whether to quit.
    fn key(&mut self, k: KeyEvent, now: Instant) -> bool {
        match k.code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Up | KeyCode::Char('k') => self.model.step(-1, now),
            KeyCode::Down | KeyCode::Char('j') => self.model.step(1, now),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(PAGE),
            KeyCode::PageDown => {
                let max = self.model.selected().map_or(0, |p| detail(&p.prompt).len());
                let max = u16::try_from(max).unwrap_or(u16::MAX);
                self.scroll = self.scroll.saturating_add(PAGE).min(max);
            }
            KeyCode::Char(c) => {
                if let Some(n) = c.to_digit(10) {
                    self.answer(n as usize, now);
                }
            }
            _ => {}
        }
        false
    }

    fn answer(&mut self, n: usize, now: Instant) {
        let Some((id, nonce, choice)) = self
            .model
            .choice(n, now)
            .map(|(p, c)| (p.prompt.id.clone(), p.nonce.clone(), c))
        else {
            return;
        };
        let sent = if let Some(i) = self.sock.iter().position(|s| s.file.prompt.id == id) {
            // Taken out either way: if its hook is gone, the next refresh shows it expired.
            self.sock.remove(i).reply.send(choice)
        } else {
            // So the next refresh doesn't bring it back before the files are read again.
            self.files.retain(|f| f.prompt.id != id);
            dash::write_answer(&self.state_dir, dash::App::Tui, &id, &nonce, choice).is_some()
        };
        if sent {
            self.error = None;
            self.model.answered(&id, choice, now);
        } else {
            self.error = Some("Could not send the answer.".into());
        }
    }

    fn draw(&self, f: &mut Frame) {
        let [main, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(main);
        let [list, history] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(10)]).areas(left);
        self.draw_waiting(f, list);
        self.draw_history(f, history);
        self.draw_detail(f, right);

        let mut help = vec![Span::raw(
            " Up/Down j/k: select   1-9: answer   PgUp/PgDn: scroll   q: quit",
        )];
        if let Some(e) = &self.error {
            help.push(Span::raw("   "));
            help.push(Span::styled(e.as_str(), Style::new().fg(Color::Red)));
        }
        f.render_widget(Line::from(help).dim(), footer);
    }

    fn draw_waiting(&self, f: &mut Frame, area: Rect) {
        let block = Block::bordered().title(format!(" Waiting ({}) ", self.model.waiting.len()));
        if self.model.waiting.is_empty() {
            f.render_widget(Paragraph::new("Nothing waiting").dim().block(block), area);
            return;
        }
        let now_ms = dash::now_ms();
        let items: Vec<ListItem> = self
            .model
            .waiting
            .iter()
            .map(|p| {
                let secs = p.deadline_ms.saturating_sub(now_ms) / 1000;
                let mut spans = vec![
                    Span::raw(p.prompt.request.title()),
                    Span::raw("  "),
                    Span::raw(place(&p.prompt)).fg(Color::Cyan),
                ];
                if let Some(s) = &p.prompt.session {
                    spans.push(Span::raw(format!("  {}", short(s))).dim());
                }
                spans.push(Span::raw(format!("  {secs}s")).fg(Color::Yellow));
                ListItem::new(Line::from(spans))
            })
            .collect();
        let selected = self.model.selected().and_then(|s| {
            self.model
                .waiting
                .iter()
                .position(|p| p.prompt.id == s.prompt.id)
        });
        let mut state = ListState::default().with_selected(selected);
        let list = List::new(items)
            .block(block)
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .highlight_symbol("> ");
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_history(&self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .model
            .history
            .iter()
            .map(|d| {
                let outcome = match d.outcome {
                    Outcome::Answered(Choice::Deny) => Span::raw("Deny").fg(Color::Red),
                    Outcome::Answered(c) => Span::raw(c.label()).fg(Color::Green),
                    Outcome::Expired => Span::raw("Expired").dim(),
                };
                ListItem::new(Line::from(vec![
                    outcome,
                    Span::raw("  "),
                    Span::raw(d.file.prompt.request.title()),
                    Span::raw("  "),
                    Span::raw(place(&d.file.prompt)).fg(Color::Cyan),
                ]))
            })
            .collect();
        f.render_widget(
            List::new(items).block(Block::bordered().title(" History ")),
            area,
        );
    }

    fn draw_detail(&self, f: &mut Frame, area: Rect) {
        let Some(p) = self.model.selected() else {
            f.render_widget(Block::bordered().title(" Prompt "), area);
            return;
        };
        let labels = numbered_labels(&p.prompt.request);
        let rows = u16::try_from(labels.len()).unwrap_or(0) + 2;
        let [body, choices] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(rows)]).areas(area);

        let mut lines = vec![Line::from(p.prompt.request.title()).bold(), Line::raw("")];
        lines.extend(detail(&p.prompt).into_iter().map(Line::raw));
        let text = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((self.scroll, 0))
            .block(Block::bordered().title(" Prompt "));
        f.render_widget(text, body);

        let armed = self.model.armed(Instant::now());
        let (title, style) = if armed {
            (" Choices ", Style::new())
        } else {
            (
                " Choices (not armed yet) ",
                Style::new().add_modifier(Modifier::DIM),
            )
        };
        let lines: Vec<Line> = labels.into_iter().map(Line::raw).collect();
        f.render_widget(
            Paragraph::new(lines)
                .style(style)
                .block(Block::bordered().title(title)),
            choices,
        );
    }
}

/// The tmux pane, else the cwd's last component.
fn place(p: &Prompt) -> String {
    clean(p.tmux.as_deref().unwrap_or_else(|| {
        let cwd = p.cwd.trim_end_matches(['/', '\\']);
        cwd.rsplit(['/', '\\']).next().unwrap_or(cwd)
    }))
}

/// The first 6 chars of a session id.
fn short(session: &str) -> String {
    clean(&session.chars().take(6).collect::<String>())
}

/// Agent text without control chars, so it can't drive the terminal.
fn clean(s: &str) -> String {
    s.replace('\t', "    ")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// The full request text, then where it comes from. One entry per line.
fn detail(p: &Prompt) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |label: &str, text: &str| {
        let pad = " ".repeat(label.len());
        let mut lines = text.lines();
        out.push(format!("{label}{}", clean(lines.next().unwrap_or(""))));
        out.extend(lines.map(|l| format!("{pad}{}", clean(l))));
    };
    match &p.request {
        Request::Command { commands, command } => {
            add("commands: ", &commands.join(", "));
            if let Some(c) = command {
                add("command: ", c);
            }
        }
        Request::Path { path, command, .. } => {
            add("path: ", path);
            if let Some(c) = command {
                add("command: ", c);
            }
        }
        Request::Tool { tool, detail, .. } => {
            add("tool: ", tool);
            add("", detail);
        }
    }
    add("", "");
    add("cwd: ", &p.cwd);
    if let Some(t) = &p.tmux {
        add("tmux: ", t);
    }
    if let Some(s) = &p.session {
        add("session: ", s);
    }
    out
}
