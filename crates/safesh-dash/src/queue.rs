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
        }
    }

    fn valid(&self, p: &Pick) -> bool {
        match p {
            Pick::Waiting(id) => self.find(id).is_some(),
            Pick::Done(key) => self.history.iter().any(|d| d.key == *key),
        }
    }

    fn shown_pick(&self) -> Option<Pick> {
        self.picked.clone().filter(|p| self.valid(p)).or_else(|| {
            self.items
                .first()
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
        // A new prompt takes the screen from a past one, not from a waiting one the user picked.
        if arrived && matches!(self.picked, Some(Pick::Done(_))) {
            self.picked = None;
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

    /// Moves `delta` places through the waiting list, then the history (up when negative).
    pub fn step(&mut self, delta: isize, now: Instant) {
        let all: Vec<Pick> = self
            .items
            .iter()
            .map(|p| Pick::Waiting(p.prompt.id.clone()))
            .chain(self.history.iter().map(|d| Pick::Done(d.key)))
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
            },
            nonce: "n".into(),
            arrived_ms,
            deadline_ms: u64::MAX,
        }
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
        let mut q = Queue::new(t);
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
        let mut q = Queue::new(t);
        q.set(vec![pf("a", 1), pf("b", 2)], t);
        q.pick("b", t);
        q.set(vec![pf("a", 1)], t);
        assert_eq!(open_id(&q), Some("a"));
        assert_eq!(history(&q), [("b", Outcome::Expired)]);
    }

    #[test]
    fn answered_prompts_go_to_history_newest_first() {
        let t = Instant::now();
        let mut q = Queue::new(t);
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
    fn a_past_prompt_shown_can_not_be_answered() {
        let t = Instant::now();
        let mut q = Queue::new(t);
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
        let mut q = Queue::new(t);
        q.set(vec![pf("a", 1)], t);
        q.answered(Choice::Once, t);
        q.pick_done(q.history[0].key, t);
        q.set(vec![pf("b", 2)], t);
        assert_eq!(open_id(&q), Some("b"));
    }

    #[test]
    fn step_walks_waiting_then_history() {
        let t = Instant::now();
        let mut q = Queue::new(t);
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
        let mut q = Queue::new(t);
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
}
