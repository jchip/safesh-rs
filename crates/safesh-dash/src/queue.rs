//! The prompt queue, the history of past prompts, and which entry is shown. No UI here, so it
//! can be tested.

use std::time::{Duration, Instant};

use safesh_approval::Choice;
use safesh_approval::dash::{self, PromptFile};

/// Choices are ignored for this long after a prompt opens or the window is raised, so a key
/// meant for another app can't answer it.
pub const ARM_DELAY: Duration = Duration::from_secs(1);

/// History keeps at most this many entries. It lives in memory only.
const HISTORY_MAX: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Answered(Choice),
    /// Allowed once by auto drive, with no look from the user.
    Auto,
    /// Left the queue without an answer here: the hook stopped waiting or quit.
    Expired,
}

/// A prompt that has left the queue.
pub struct Done {
    pub key: u64,
    pub file: PromptFile,
    pub outcome: Outcome,
    /// When it left the queue, in ms since the Unix epoch.
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pick {
    Waiting(String),
    Done(u64),
}

/// The tab of one tmux pane, or of one agent session outside tmux.
pub struct Tab {
    pub key: String,
    pub label: String,
    pub waiting: usize,
}

/// The tab a prompt goes in: its tmux pane, which outlives the agent sessions run in it. Outside
/// tmux it is the agent session, or `""` when the hook sent none.
#[must_use]
pub fn tab_key(p: &PromptFile) -> &str {
    let p = &p.prompt;
    p.pane.as_deref().or(p.session.as_deref()).unwrap_or("")
}

fn add_tab(keys: &mut Vec<String>, key: &str) {
    if !keys.iter().any(|k| k == key) {
        keys.push(key.to_string());
    }
}

/// The tmux pane's name. Without one, the directory name and the start of the session id.
fn tab_label(p: &PromptFile) -> String {
    if let (Some(_), Some(tmux)) = (&p.prompt.pane, &p.prompt.tmux) {
        return tmux.clone();
    }
    let Some(session) = &p.prompt.session else {
        return "Other".into();
    };
    let place = p.prompt.tmux.clone().unwrap_or_else(|| {
        let cwd = p.prompt.cwd.trim_end_matches('/');
        cwd.rsplit('/').next().unwrap_or(cwd).to_string()
    });
    let short: String = session.chars().take(6).collect();
    format!("{place} · {short}")
}

/// What the detail pane shows.
pub enum Shown<'a> {
    Waiting(&'a PromptFile),
    Done(&'a Done),
}

pub struct Queue {
    /// Waiting prompts, oldest first.
    pub items: Vec<PromptFile>,
    /// Past prompts, newest first.
    pub history: Vec<Done>,
    /// The user's pick. `None` means the top waiting prompt is shown.
    picked: Option<Pick>,
    shown: Option<Pick>,
    shown_at: Instant,
    next_key: u64,
    /// The key of the tab shown. `None` is the all-sessions view.
    pub tab: Option<String>,
    /// The prompt open on the review screen of the all-sessions view.
    reviewing: Option<String>,
    /// Tab keys in the order they first showed up.
    tab_keys: Vec<String>,
}

impl Queue {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            items: Vec::new(),
            history: Vec::new(),
            picked: None,
            shown: None,
            shown_at: now,
            next_key: 0,
            tab: None,
            reviewing: None,
            tab_keys: Vec::new(),
        }
    }

    #[must_use]
    pub fn in_tab(&self, p: &PromptFile) -> bool {
        self.tab.as_deref().is_none_or(|t| tab_key(p) == t)
    }

    /// Tabs that have a prompt waiting or in the history.
    #[must_use]
    pub fn tabs(&self) -> Vec<Tab> {
        let mut tabs: Vec<Tab> = self
            .tab_keys
            .iter()
            .filter_map(|k| {
                let mine = |p: &&PromptFile| tab_key(p) == k;
                let latest = self
                    .items
                    .iter()
                    .rev()
                    .find(mine)
                    .or_else(|| self.history.iter().map(|d| &d.file).find(mine))?;
                Some(Tab {
                    key: k.clone(),
                    label: tab_label(latest),
                    waiting: self.items.iter().filter(mine).count(),
                })
            })
            .collect();
        // A closed window's number and name can be used again. The pane id tells them apart.
        let labels: Vec<String> = tabs.iter().map(|t| t.label.clone()).collect();
        for t in &mut tabs {
            if labels.iter().filter(|l| **l == t.label).count() > 1
                && let Some((_, pane)) = t.key.rsplit_once(' ')
            {
                t.label = format!("{} · {pane}", t.label);
            }
        }
        tabs
    }

    /// Shows one tab's prompts, or the all-sessions view with `None`.
    pub fn set_tab(&mut self, tab: Option<String>, now: Instant) {
        self.tab = tab;
        self.picked = None;
        self.reviewing = None;
        self.sync(now);
    }

    /// Closes every tab with nothing waiting, and drops their history.
    pub fn close_idle(&mut self, now: Instant) {
        for t in self.tabs() {
            self.close_tab(&t.key, now);
        }
    }

    /// Closes an idle tab and drops its history. Does nothing while prompts still wait in it; if
    /// a new prompt arrives for it later, the tab comes back.
    pub fn close_tab(&mut self, key: &str, now: Instant) {
        if self.items.iter().any(|p| tab_key(p) == key) {
            return;
        }
        self.tab_keys.retain(|k| k != key);
        self.history.retain(|d| tab_key(&d.file) != key);
        if self.tab.as_deref() == Some(key) {
            self.tab = None;
            self.picked = None;
            self.reviewing = None;
        }
        self.sync(now);
    }

    /// Waiting prompt ids of the all-sessions view, grouped by tab as it lists them.
    #[must_use]
    pub fn grouped(&self) -> Vec<&str> {
        self.tab_keys
            .iter()
            .flat_map(|k| self.items.iter().filter(move |p| tab_key(p) == k))
            .map(|p| p.prompt.id.as_str())
            .collect()
    }

    /// The highlighted entry of the all-sessions view: the user's pick, or the first one.
    #[must_use]
    pub fn selected(&self) -> Option<&str> {
        let grouped = self.grouped();
        match &self.picked {
            Some(Pick::Waiting(id)) if grouped.contains(&id.as_str()) => Some(id.as_str()),
            _ => grouped.first().copied(),
        }
    }

    /// Whether the all-sessions view shows a prompt's review screen.
    #[must_use]
    pub fn is_reviewing(&self) -> bool {
        self.tab.is_none() && self.shown_pick().is_some()
    }

    /// Opens the review screen of the all-sessions view for this waiting prompt.
    pub fn review(&mut self, id: &str, now: Instant) {
        if self.tab.is_none() && self.find(id).is_some() {
            self.picked = Some(Pick::Waiting(id.to_string()));
            self.reviewing = Some(id.to_string());
            self.sync(now);
        }
    }

    /// Leaves the review screen without an answer.
    pub fn back(&mut self, now: Instant) {
        self.reviewing = None;
        self.sync(now);
    }

    /// When the tab has nothing waiting, moves to the tab of the oldest waiting prompt.
    fn follow(&mut self) {
        if self.tab.is_some()
            && !self.items.iter().any(|p| self.in_tab(p))
            && let Some(p) = self.items.first()
        {
            self.tab = Some(tab_key(p).to_string());
            self.picked = None;
        }
    }

    /// The entry exists and is in the tab shown.
    fn valid(&self, p: &Pick) -> bool {
        match p {
            Pick::Waiting(id) => self.find(id).is_some_and(|f| self.in_tab(f)),
            Pick::Done(key) => self
                .history
                .iter()
                .any(|d| d.key == *key && self.in_tab(&d.file)),
        }
    }

    fn shown_pick(&self) -> Option<Pick> {
        // The all-sessions view shows a prompt only on its review screen.
        if self.tab.is_none() {
            return self
                .reviewing
                .clone()
                .filter(|id| self.find(id).is_some())
                .map(Pick::Waiting);
        }
        self.picked.clone().filter(|p| self.valid(p)).or_else(|| {
            self.items
                .iter()
                .find(|p| self.in_tab(p))
                .map(|p| Pick::Waiting(p.prompt.id.clone()))
        })
    }

    #[must_use]
    pub fn shown(&self) -> Option<Shown<'_>> {
        match self.shown_pick()? {
            Pick::Waiting(id) => self.find(&id).map(Shown::Waiting),
            Pick::Done(key) => self.history.iter().find(|d| d.key == key).map(Shown::Done),
        }
    }

    /// The waiting prompt on screen, which choices answer. `None` while a past one is shown.
    #[must_use]
    pub fn open(&self) -> Option<&PromptFile> {
        match self.shown()? {
            Shown::Waiting(p) => Some(p),
            Shown::Done(_) => None,
        }
    }

    #[must_use]
    pub fn is_shown_done(&self, key: u64) -> bool {
        self.shown_pick() == Some(Pick::Done(key))
    }

    fn find(&self, id: &str) -> Option<&PromptFile> {
        self.items.iter().find(|p| p.prompt.id == id)
    }

    fn record(&mut self, file: PromptFile, outcome: Outcome) {
        self.history.insert(
            0,
            Done {
                key: self.next_key,
                file,
                outcome,
                at_ms: dash::now_ms(),
            },
        );
        self.next_key += 1;
        self.history.truncate(HISTORY_MAX);
    }

    /// Replaces the queue with a fresh listing. Prompts that left without an answer go to the
    /// history. Returns whether a new prompt arrived.
    pub fn set(&mut self, items: Vec<PromptFile>, now: Instant) -> bool {
        let arrived = items.iter().any(|p| self.find(&p.prompt.id).is_none());
        let old = std::mem::replace(&mut self.items, items);
        for p in old {
            if self.find(&p.prompt.id).is_none() {
                self.record(p, Outcome::Expired);
            }
        }
        for p in &self.items {
            add_tab(&mut self.tab_keys, tab_key(p));
        }
        // A new prompt takes the screen from a past one, not from a waiting one the user picked.
        if arrived {
            if matches!(self.picked, Some(Pick::Done(_))) {
                self.picked = None;
            }
            self.follow();
        }
        self.sync(now);
        arrived
    }

    pub fn pick(&mut self, id: &str, now: Instant) {
        self.pick_as(Pick::Waiting(id.to_string()), now);
    }

    pub fn pick_done(&mut self, key: u64, now: Instant) {
        self.pick_as(Pick::Done(key), now);
    }

    fn pick_as(&mut self, p: Pick, now: Instant) {
        if self.valid(&p) {
            self.picked = Some(p);
            self.sync(now);
        }
    }

    /// Moves `delta` places through the waiting list, then the history (up when negative). In
    /// the all-sessions view it moves the highlight, and does nothing on the review screen.
    pub fn step(&mut self, delta: isize, now: Instant) {
        if self.tab.is_none() {
            if self.reviewing.is_none() {
                let grouped = self.grouped();
                if let Some(i) = self
                    .selected()
                    .and_then(|s| grouped.iter().position(|g| *g == s))
                {
                    let j = i.saturating_add_signed(delta).min(grouped.len() - 1);
                    self.picked = Some(Pick::Waiting(grouped[j].to_string()));
                }
            }
            return;
        }
        let all: Vec<Pick> = self
            .items
            .iter()
            .filter(|p| self.in_tab(p))
            .map(|p| Pick::Waiting(p.prompt.id.clone()))
            .chain(
                self.history
                    .iter()
                    .filter(|d| self.in_tab(&d.file))
                    .map(|d| Pick::Done(d.key)),
            )
            .collect();
        let Some(i) = self
            .shown_pick()
            .and_then(|s| all.iter().position(|p| *p == s))
        else {
            return;
        };
        let j = i.saturating_add_signed(delta).min(all.len() - 1);
        self.pick_as(all[j].clone(), now);
    }

    /// Moves the open prompt to the history once it is answered. The screen goes back to the
    /// top waiting prompt.
    pub fn answered(&mut self, choice: Choice, now: Instant) {
        let Some(id) = self.open().map(|p| p.prompt.id.clone()) else {
            return;
        };
        let i = self.items.iter().position(|p| p.prompt.id == id);
        if let Some(i) = i {
            let p = self.items.remove(i);
            self.record(p, Outcome::Answered(choice));
        }
        self.picked = None;
        self.reviewing = None;
        self.follow();
        self.sync(now);
    }

    /// Puts a prompt that auto drive answered in the history, whether or not it was waiting.
    pub fn auto_answered(&mut self, file: PromptFile, now: Instant) {
        self.items.retain(|p| p.prompt.id != file.prompt.id);
        add_tab(&mut self.tab_keys, tab_key(&file));
        self.record(file, Outcome::Auto);
        self.sync(now);
    }

    /// Starts the arm delay again, as when the window is raised.
    pub fn rearm(&mut self, now: Instant) {
        self.shown_at = now;
    }

    #[must_use]
    pub fn armed(&self, now: Instant) -> bool {
        now >= self.shown_at + ARM_DELAY
    }

    fn sync(&mut self, now: Instant) {
        let s = self.shown_pick();
        if s != self.shown {
            self.shown = s;
            self.shown_at = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use safesh_approval::{Prompt, Request};

    fn pf(id: &str, arrived_ms: u64) -> PromptFile {
        PromptFile {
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
            nonce: "n".into(),
            arrived_ms,
            deadline_ms: u64::MAX,
        }
    }

    fn in_session(id: &str, arrived_ms: u64, session: &str) -> PromptFile {
        let mut p = pf(id, arrived_ms);
        p.prompt.session = Some(session.into());
        p.prompt.cwd = format!("/dev/{session}-proj");
        p
    }

    /// A queue on the tab of prompts with no session, where the top prompt opens by itself.
    fn tabbed(t: Instant) -> Queue {
        let mut q = Queue::new(t);
        q.tab = Some(String::new());
        q
    }

    fn open_id(q: &Queue) -> Option<&str> {
        q.open().map(|p| p.prompt.id.as_str())
    }

    fn history(q: &Queue) -> Vec<(&str, Outcome)> {
        q.history
            .iter()
            .map(|d| (d.file.prompt.id.as_str(), d.outcome))
            .collect()
    }

    #[test]
    fn top_is_open_until_the_user_picks() {
        let t = Instant::now();
        let mut q = tabbed(t);
        assert!(q.set(vec![pf("a", 1), pf("b", 2)], t));
        assert_eq!(open_id(&q), Some("a"));
        q.pick("b", t);
        assert_eq!(open_id(&q), Some("b"));
        // A new arrival doesn't take the user's pick away.
        assert!(q.set(vec![pf("a", 1), pf("b", 2), pf("c", 3)], t));
        assert_eq!(open_id(&q), Some("b"));
        assert!(!q.set(vec![pf("a", 1), pf("b", 2), pf("c", 3)], t));
    }

    #[test]
    fn gone_prompt_is_kept_as_expired() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1), pf("b", 2)], t);
        q.pick("b", t);
        q.set(vec![pf("a", 1)], t);
        assert_eq!(open_id(&q), Some("a"));
        assert_eq!(history(&q), [("b", Outcome::Expired)]);
    }

    #[test]
    fn answered_prompts_go_to_history_newest_first() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1), pf("b", 2), pf("c", 3)], t);
        q.pick("b", t);
        q.answered(Choice::Deny, t);
        assert_eq!(open_id(&q), Some("a"));
        q.answered(Choice::Once, t);
        assert_eq!(open_id(&q), Some("c"));
        assert_eq!(
            history(&q),
            [
                ("a", Outcome::Answered(Choice::Once)),
                ("b", Outcome::Answered(Choice::Deny))
            ]
        );
        // The answered prompt is gone from the next listing: it must not be recorded twice.
        q.set(vec![pf("c", 3)], t);
        assert_eq!(q.history.len(), 2);
    }

    #[test]
    fn auto_answers_are_marked_in_the_history() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1), pf("b", 2)], t);
        // One that was waiting, and one that never got to wait.
        q.auto_answered(pf("a", 1), t);
        q.auto_answered(in_session("c", 3, "s1"), t);
        assert!(!q.set(vec![pf("b", 2)], t), "nothing new is waiting");
        assert_eq!(open_id(&q), Some("b"));
        assert_eq!(history(&q), [("c", Outcome::Auto), ("a", Outcome::Auto)]);
        assert_eq!(q.tabs().len(), 2, "the new session gets its tab");
    }

    #[test]
    fn a_past_prompt_shown_can_not_be_answered() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1), pf("b", 2)], t);
        q.answered(Choice::Once, t);
        let key = q.history[0].key;
        q.pick_done(key, t);
        assert!(q.is_shown_done(key));
        assert!(q.open().is_none());
        q.answered(Choice::Global, t);
        assert_eq!(q.items.len(), 1, "b must stay waiting");
        assert_eq!(q.history.len(), 1);
    }

    #[test]
    fn arrival_leaves_history_for_the_top_prompt() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1)], t);
        q.answered(Choice::Once, t);
        q.pick_done(q.history[0].key, t);
        q.set(vec![pf("b", 2)], t);
        assert_eq!(open_id(&q), Some("b"));
    }

    #[test]
    fn step_walks_waiting_then_history() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1), pf("b", 2)], t);
        q.answered(Choice::Once, t);
        q.set(vec![pf("b", 2), pf("c", 3)], t);
        q.step(-1, t);
        assert_eq!(open_id(&q), Some("b"));
        q.step(1, t);
        assert_eq!(open_id(&q), Some("c"));
        q.step(1, t);
        assert!(q.is_shown_done(q.history[0].key));
        q.step(5, t);
        assert!(q.is_shown_done(q.history[0].key));
    }

    #[test]
    fn arm_delay_restarts_when_the_shown_entry_changes() {
        let t = Instant::now();
        let mut q = tabbed(t);
        q.set(vec![pf("a", 1), pf("b", 2)], t);
        assert!(!q.armed(t));
        let later = t + ARM_DELAY;
        assert!(q.armed(later));
        // Same open prompt: still armed.
        q.set(vec![pf("a", 1), pf("b", 2), pf("c", 3)], later);
        assert!(q.armed(later));
        q.answered(Choice::Once, later);
        assert!(!q.armed(later));
        // Back from a past prompt to a waiting one: the delay starts again.
        let t2 = later + ARM_DELAY;
        q.pick_done(q.history[0].key, t2);
        q.pick("b", t2 + ARM_DELAY);
        assert!(!q.armed(t2 + ARM_DELAY));
        q.rearm(t2 + ARM_DELAY * 2);
        assert!(!q.armed(t2 + ARM_DELAY * 2));
        assert!(q.armed(t2 + ARM_DELAY * 3));
    }

    #[test]
    fn tabs_split_prompts_by_session() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(
            vec![
                in_session("a", 1, "s1"),
                in_session("b", 2, "s2"),
                pf("c", 3),
            ],
            t,
        );
        let tabs: Vec<_> = q
            .tabs()
            .iter()
            .map(|t| (t.label.clone(), t.waiting))
            .collect();
        assert_eq!(
            tabs,
            [
                ("s1-proj · s1".to_string(), 1),
                ("s2-proj · s2".to_string(), 1),
                ("Other".to_string(), 1)
            ]
        );
        q.set_tab(Some("s2".into()), t);
        assert_eq!(open_id(&q), Some("b"));
        // Entries of another tab can't be picked or stepped to.
        q.pick("a", t);
        assert_eq!(open_id(&q), Some("b"));
        q.step(-1, t);
        assert_eq!(open_id(&q), Some("b"));
        q.set_tab(None, t);
        assert_eq!(open_id(&q), None);
        assert_eq!(q.selected(), Some("a"));
    }

    /// A prompt from tmux pane `pane`, whose window is called `name`.
    fn in_pane(id: &str, arrived_ms: u64, session: &str, pane: &str, name: &str) -> PromptFile {
        let mut p = in_session(id, arrived_ms, session);
        p.prompt.pane = Some(pane.into());
        p.prompt.tmux = Some(name.into());
        p
    }

    #[test]
    fn sessions_of_one_pane_share_a_tab() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(vec![in_pane("a", 1, "s1", "srv %1", "0:5 (opus)")], t);
        q.set_tab(Some("srv %1".into()), t);
        q.answered(Choice::Once, t);
        // The agent restarts in the same pane, and the window has moved.
        q.set(
            vec![
                in_pane("b", 2, "s2", "srv %1", "0:6 (opus)"),
                in_pane("c", 3, "s3", "srv %2", "0:7 (lead)"),
            ],
            t,
        );
        let tabs: Vec<_> = q.tabs().into_iter().map(|t| (t.label, t.waiting)).collect();
        assert_eq!(
            tabs,
            [("0:6 (opus)".to_string(), 1), ("0:7 (lead)".to_string(), 1)]
        );
    }

    #[test]
    fn panes_with_the_same_name_show_their_pane_id() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(
            vec![
                in_pane("a", 1, "s1", "srv %1", "0:5 (proj)"),
                in_pane("b", 2, "s2", "srv %2", "0:5 (proj)"),
                in_pane("c", 3, "s3", "srv %3", "0:6 (proj)"),
            ],
            t,
        );
        let labels: Vec<_> = q.tabs().into_iter().map(|t| t.label).collect();
        assert_eq!(labels, ["0:5 (proj) · %1", "0:5 (proj) · %2", "0:6 (proj)"]);
    }

    #[test]
    fn close_idle_keeps_tabs_with_waiting_prompts() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(
            vec![
                in_session("a", 1, "s1"),
                in_session("b", 2, "s2"),
                in_session("c", 3, "s3"),
            ],
            t,
        );
        q.set(vec![in_session("b", 2, "s2")], t);
        q.set_tab(Some("s1".into()), t);
        q.close_idle(t);
        let keys: Vec<_> = q.tabs().into_iter().map(|t| t.key).collect();
        assert_eq!(keys, ["s2"]);
        assert!(q.history.is_empty());
        assert_eq!(q.tab, None, "the tab shown was closed");
        assert_eq!(q.items.len(), 1);
    }

    #[test]
    fn all_sessions_view_answers_only_on_the_review_screen() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(
            vec![
                in_session("a", 1, "s1"),
                in_session("b", 2, "s2"),
                in_session("c", 3, "s1"),
            ],
            t,
        );
        // Grouped by session, then by arrival.
        assert_eq!(q.grouped(), ["a", "c", "b"]);
        assert!(!q.is_reviewing());
        q.answered(Choice::Once, t);
        assert_eq!(q.items.len(), 3, "nothing is open, so nothing is answered");
        q.step(1, t);
        assert_eq!(q.selected(), Some("c"));
        q.review("c", t);
        assert!(q.is_reviewing());
        assert_eq!(open_id(&q), Some("c"));
        q.step(1, t);
        assert_eq!(
            open_id(&q),
            Some("c"),
            "arrows don't move off the review screen"
        );
        q.back(t);
        assert!(!q.is_reviewing());
        assert_eq!(q.items.len(), 3);
        q.review("b", t);
        q.answered(Choice::Deny, t);
        assert!(!q.is_reviewing(), "back to the list after an answer");
        assert_eq!(q.tab, None);
        assert_eq!(q.grouped(), ["a", "c"]);
        // A prompt whose hook gives up closes its review screen.
        q.review("a", t);
        q.set(vec![in_session("c", 3, "s1")], t);
        assert!(!q.is_reviewing());
    }

    #[test]
    fn an_empty_tab_follows_waiting_prompts() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(vec![in_session("a", 1, "s1"), in_session("b", 2, "s2")], t);
        q.set_tab(Some("s1".into()), t);
        q.answered(Choice::Once, t);
        assert_eq!(q.tab.as_deref(), Some("s2"));
        assert_eq!(open_id(&q), Some("b"));
        q.answered(Choice::Once, t);
        assert_eq!(q.tab.as_deref(), Some("s2"), "nothing waits anywhere: stay");
        // A tab the user picks stays put until something arrives.
        q.set_tab(Some("s1".into()), t);
        q.set(vec![], t);
        assert_eq!(q.tab.as_deref(), Some("s1"));
        q.set(vec![in_session("c", 3, "s3")], t);
        assert_eq!(q.tab.as_deref(), Some("s3"));
        assert_eq!(open_id(&q), Some("c"));
    }

    #[test]
    fn closing_an_idle_session_tab_drops_its_history_and_returns_if_active() {
        let t = Instant::now();
        let mut q = Queue::new(t);
        q.set(vec![in_session("a", 1, "s1"), in_session("b", 2, "s2")], t);
        // Active tab with waiting prompt can't be closed.
        q.close_tab("s1", t);
        assert_eq!(q.tabs().len(), 2);

        // Answer s1 so it becomes idle (history only), while viewing s1.
        q.set_tab(Some("s1".into()), t);
        q.answered(Choice::Once, t);
        // answered() followed to s2 because s2 still has a waiting prompt.
        assert_eq!(q.tab.as_deref(), Some("s2"));
        // Switch back to idle s1, then close it.
        q.set_tab(Some("s1".into()), t);
        q.close_tab("s1", t);
        assert_eq!(q.tab, None);
        assert_eq!(
            q.tabs().iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
            ["s2"]
        );
        assert!(q.history.is_empty());

        // Closing an idle non-active tab keeps the active tab intact.
        q.set_tab(Some("s2".into()), t);
        q.answered(Choice::Once, t);
        q.set(vec![in_session("c", 3, "s3")], t);
        q.set_tab(Some("s3".into()), t);
        q.close_tab("s2", t);
        assert_eq!(q.tab.as_deref(), Some("s3"));
        assert_eq!(
            q.tabs().iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
            ["s3"]
        );

        // A new prompt for a previously closed session brings its tab back.
        q.set(vec![in_session("c", 3, "s3"), in_session("d", 4, "s1")], t);
        assert_eq!(
            q.tabs().iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
            ["s3", "s1"]
        );
    }
}
