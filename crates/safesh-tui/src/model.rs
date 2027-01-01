//! Waiting prompts, the selection, the arm delay and the history. No IO here, so it can be
//! tested.

use std::time::{Duration, Instant};

use safesh_approval::dash::PromptFile;
use safesh_approval::{Choice, choice_for_number};

/// Digits are ignored for this long after the selected prompt changes, so a key meant for
/// something else can't answer it.
pub const ARM_DELAY: Duration = Duration::from_secs(1);

/// History keeps at most this many entries. It lives in memory only.
const HISTORY_MAX: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Answered(Choice),
    /// Left the queue without an answer here: the hook stopped waiting, quit, or hit its deadline.
    Expired,
}

/// A prompt that has left the queue.
pub struct Done {
    pub file: PromptFile,
    pub outcome: Outcome,
}

pub struct Model {
    /// Waiting prompts, oldest first.
    pub waiting: Vec<PromptFile>,
    /// Past prompts, newest first.
    pub history: Vec<Done>,
    /// The user's pick. `None`, or a pick that left, means the top prompt.
    picked: Option<String>,
    /// The selected id when it last changed, and when that was.
    shown: Option<String>,
    shown_at: Instant,
}

impl Model {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            waiting: Vec::new(),
            history: Vec::new(),
            picked: None,
            shown: None,
            shown_at: now,
        }
    }

    /// Replaces the queue with a fresh listing. Prompts past their deadline are dropped. Prompts
    /// that left without an answer go to the history as expired.
    pub fn set(&mut self, mut items: Vec<PromptFile>, now_ms: u64, now: Instant) {
        items.retain(|p| p.deadline_ms > now_ms);
        items.sort_by(|a, b| (a.arrived_ms, &a.prompt.id).cmp(&(b.arrived_ms, &b.prompt.id)));
        let old = std::mem::replace(&mut self.waiting, items);
        for p in old {
            if self.find(&p.prompt.id).is_none() {
                self.record(p, Outcome::Expired);
            }
        }
        if self
            .picked
            .as_deref()
            .is_some_and(|id| self.find(id).is_none())
        {
            self.picked = None;
        }
        self.sync(now);
    }

    /// The selected waiting prompt: the user's pick, or the top one.
    #[must_use]
    pub fn selected(&self) -> Option<&PromptFile> {
        self.picked
            .as_deref()
            .and_then(|id| self.find(id))
            .or_else(|| self.waiting.first())
    }

    /// Moves the selection `delta` places through the waiting list (up when negative).
    pub fn step(&mut self, delta: isize, now: Instant) {
        let Some(i) = self
            .selected()
            .and_then(|s| self.waiting.iter().position(|p| p.prompt.id == s.prompt.id))
        else {
            return;
        };
        let j = i.saturating_add_signed(delta).min(self.waiting.len() - 1);
        self.picked = Some(self.waiting[j].prompt.id.clone());
        self.sync(now);
    }

    #[must_use]
    pub fn armed(&self, now: Instant) -> bool {
        now >= self.shown_at + ARM_DELAY
    }

    /// The choice digit `n` picks for the selected prompt, once armed.
    #[must_use]
    pub fn choice(&self, n: usize, now: Instant) -> Option<(&PromptFile, Choice)> {
        if !self.armed(now) {
            return None;
        }
        let p = self.selected()?;
        let c = choice_for_number(&p.prompt.request, n)?;
        Some((p, c))
    }

    /// Moves a prompt to the history once its answer is sent.
    pub fn answered(&mut self, id: &str, choice: Choice, now: Instant) {
        if let Some(i) = self.waiting.iter().position(|p| p.prompt.id == id) {
            let p = self.waiting.remove(i);
            self.record(p, Outcome::Answered(choice));
        }
        self.sync(now);
    }

    fn find(&self, id: &str) -> Option<&PromptFile> {
        self.waiting.iter().find(|p| p.prompt.id == id)
    }

    fn record(&mut self, file: PromptFile, outcome: Outcome) {
        self.history.insert(0, Done { file, outcome });
        self.history.truncate(HISTORY_MAX);
    }

    /// Starts the arm delay when the selected prompt changes.
    fn sync(&mut self, now: Instant) {
        let s = self.selected().map(|p| p.prompt.id.clone());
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
            deadline_ms: 10_000,
        }
    }

    fn ids(m: &Model) -> Vec<&str> {
        m.waiting.iter().map(|p| p.prompt.id.as_str()).collect()
    }

    fn sel(m: &Model) -> Option<&str> {
        m.selected().map(|p| p.prompt.id.as_str())
    }

    fn history(m: &Model) -> Vec<(&str, Outcome)> {
        m.history
            .iter()
            .map(|d| (d.file.prompt.id.as_str(), d.outcome))
            .collect()
    }

    #[test]
    fn waiting_is_oldest_first() {
        let t = Instant::now();
        let mut m = Model::new(t);
        m.set(vec![pf("c", 3), pf("a", 1), pf("b", 2)], 0, t);
        assert_eq!(ids(&m), ["a", "b", "c"]);
        assert_eq!(sel(&m), Some("a"));
    }

    #[test]
    fn selection_moves_and_stays_in_bounds() {
        let t = Instant::now();
        let mut m = Model::new(t);
        m.set(vec![pf("a", 1), pf("b", 2), pf("c", 3)], 0, t);
        m.step(1, t);
        assert_eq!(sel(&m), Some("b"));
        m.step(5, t);
        assert_eq!(sel(&m), Some("c"));
        m.step(-9, t);
        assert_eq!(sel(&m), Some("a"));
        // A new arrival doesn't move the user's pick.
        m.step(1, t);
        m.set(vec![pf("a", 1), pf("b", 2), pf("c", 3), pf("d", 4)], 0, t);
        assert_eq!(sel(&m), Some("b"));
    }

    /// A digit picks the choice with that number. A path prompt has no 4, so 4 picks nothing
    /// and Deny stays on 5.
    #[test]
    fn digits_pick_by_choice_number() {
        let t = Instant::now();
        let mut m = Model::new(t);
        let mut p = pf("a", 1);
        p.prompt.request = Request::Path {
            path: "/x".into(),
            op: safesh_policy::state::pending::PathOperation::Write,
            command: None,
        };
        m.set(vec![p], 0, t);
        let later = t + ARM_DELAY;
        assert!(m.choice(4, later).is_none());
        assert_eq!(m.choice(5, later).map(|(_, c)| c), Some(Choice::Deny));
    }

    #[test]
    fn digits_wait_for_the_arm_delay() {
        let t = Instant::now();
        let mut m = Model::new(t);
        m.set(vec![pf("a", 1), pf("b", 2)], 0, t);
        assert!(m.choice(1, t).is_none(), "not armed right after arrival");
        let later = t + ARM_DELAY;
        assert_eq!(m.choice(1, later).unwrap().1, Choice::Once);
        assert_eq!(m.choice(5, later).unwrap().1, Choice::Deny);
        assert!(m.choice(0, later).is_none());
        assert!(m.choice(6, later).is_none());

        // Moving the selection starts the delay again.
        m.step(1, later);
        assert!(m.choice(1, later).is_none());
        assert!(m.choice(1, later + ARM_DELAY).is_some());

        // So does the selected prompt leaving.
        let t2 = later + ARM_DELAY;
        m.set(vec![pf("a", 1)], 0, t2);
        assert_eq!(sel(&m), Some("a"));
        assert!(m.choice(1, t2).is_none());

        // An arrival below the selection doesn't.
        let t3 = t2 + ARM_DELAY;
        m.set(vec![pf("a", 1), pf("b", 2)], 0, t3);
        assert!(m.choice(1, t3).is_some());
        // An arrival at the top does, when the selection follows the top.
        m.set(vec![pf("z", 0), pf("a", 1), pf("b", 2)], 0, t3);
        assert_eq!(sel(&m), Some("z"));
        assert!(m.choice(1, t3).is_none());
    }

    #[test]
    fn answer_moves_the_prompt_to_history() {
        let t = Instant::now();
        let mut m = Model::new(t);
        m.set(vec![pf("a", 1), pf("b", 2)], 0, t);
        m.answered("a", Choice::Project, t);
        assert_eq!(ids(&m), ["b"]);
        assert_eq!(history(&m), [("a", Outcome::Answered(Choice::Project))]);
        // The next listing no longer has it, and it isn't recorded twice.
        m.set(vec![pf("b", 2)], 0, t);
        assert_eq!(m.history.len(), 1);
    }

    #[test]
    fn gone_prompt_is_kept_as_expired() {
        let t = Instant::now();
        let mut m = Model::new(t);
        m.set(vec![pf("a", 1), pf("b", 2)], 0, t);
        m.set(vec![pf("b", 2)], 0, t);
        assert_eq!(ids(&m), ["b"]);
        assert_eq!(history(&m), [("a", Outcome::Expired)]);
    }

    #[test]
    fn deadline_passing_expires_the_prompt() {
        let t = Instant::now();
        let mut m = Model::new(t);
        let mut late = pf("b", 2);
        late.deadline_ms = 20_000;
        m.set(vec![pf("a", 1), late.clone()], 5_000, t);
        assert_eq!(ids(&m), ["a", "b"]);
        m.set(vec![pf("a", 1), late], 10_000, t);
        assert_eq!(ids(&m), ["b"]);
        assert_eq!(history(&m), [("a", Outcome::Expired)]);
    }

    #[test]
    fn history_is_capped() {
        let t = Instant::now();
        let mut m = Model::new(t);
        for i in 0..250 {
            let id = format!("p{i}");
            m.set(vec![pf(&id, i)], 0, t);
            m.answered(&id, Choice::Once, t);
        }
        assert_eq!(m.history.len(), HISTORY_MAX);
        assert_eq!(m.history[0].file.prompt.id, "p249");
    }
}
