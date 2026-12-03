//! What reaches a thread's agent, and when: one message per turn, in order.
//!
//! Everything a thread's agent is told goes through its [`Delivery`]: the
//! user's messages, review answers, task messages, workers' reports. A
//! message sent while the agent is idle goes at once; while a turn runs it
//! waits, and goes when the turn has finished; when the thread has no
//! session (it ended, or the app restarted) the session is started, resuming
//! the conversation, first. A turn that fails or is stopped pauses the
//! queue until [`Delivery::release`], so nothing is sent on top of a
//! problem the user hasn't seen.
//!
//! The delivery only decides; the caller carries out its [`Step`]s and saves
//! [`Delivery::pending`] (`ar_store::threads::ThreadStore::save_queue`), so
//! waiting messages survive a restart.

use std::collections::VecDeque;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::Event;

/// A message for a thread's agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    /// Identifies it while it waits, such as to take it back.
    pub id: String,
    pub text: String,
    /// Files and folders that go with it, which the agent reads itself.
    #[serde(default)]
    pub attachments: Vec<PathBuf>,
    /// Images that go with it, as files, such as pasted screenshots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<PathBuf>,
    pub origin: Origin,
}

/// Who a message is from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The user typed it.
    #[default]
    User,
    /// The user's answer to the agent's request for a review.
    Review,
    /// From a task the thread works on.
    Task,
    /// A worker's report to the thread that started it.
    Worker,
    /// Another thread's agent: a message it sent, or what a thread it
    /// watches did.
    Thread,
    /// Agent Hub itself, such as asking a bot to save its memory.
    App,
}

impl Origin {
    /// Whether the user wrote it: typed it, or answered a review.
    pub fn is_user(self) -> bool {
        matches!(self, Self::User | Self::Review)
    }
}

/// What the caller does for the delivery, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Start the thread's session, resuming its conversation if it has one.
    Start,
    /// Send this message to the session.
    Send(Queued),
}

/// Where the thread's session is, as the delivery follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    /// None running: it ended, or hasn't started since the app did.
    None,
    Idle,
    /// A turn is running.
    Busy,
}

/// A thread's messages on their way to its agent.
#[derive(Debug)]
pub struct Delivery {
    session: Session,
    queue: VecDeque<Queued>,
    /// Set by a turn that failed or was stopped; nothing is sent until released.
    paused: bool,
}

impl Default for Delivery {
    fn default() -> Self {
        Self { session: Session::None, queue: VecDeque::new(), paused: false }
    }
}

impl Delivery {
    /// The delivery of a thread loaded with `pending` messages still waiting
    /// from before a restart, and no session yet. Call [`Self::release`] to
    /// send them, resuming the session.
    pub fn restore(pending: Vec<Queued>) -> Self {
        Self { session: Session::None, queue: pending.into(), paused: false }
    }

    /// Sends `message` as soon as it can; returns what to do now.
    pub fn deliver(&mut self, message: Queued) -> Vec<Step> {
        self.queue.push_back(message);
        self.flush()
    }

    /// Follows the thread's session through `event`; returns what to do now.
    pub fn observe(&mut self, event: &Event) -> Vec<Step> {
        match event {
            Event::TurnFinished { error } => {
                self.session = Session::Idle;
                if error.is_some() {
                    self.paused = true;
                }
            }
            Event::Exited { .. } => {
                // A session that ends during a turn didn't finish it.
                if self.session == Session::Busy {
                    self.paused = true;
                }
                self.session = Session::None;
            }
            _ => {}
        }
        self.flush()
    }

    /// The caller ended the session itself (stopped it, or the app quits).
    pub fn ended(&mut self) {
        self.session = Session::None;
    }

    /// The user stopped the running turn: what waits stays until released.
    pub fn stopped(&mut self) {
        self.paused = true;
    }

    /// Sends what waits again, after a pause; returns what to do now.
    pub fn release(&mut self) -> Vec<Step> {
        self.paused = false;
        self.flush()
    }

    /// Takes back a waiting message, such as to edit it.
    pub fn take(&mut self, id: &str) -> Option<Queued> {
        let index = self.queue.iter().position(|queued| queued.id == id)?;
        self.queue.remove(index)
    }

    /// The messages waiting, in the order they'll go.
    pub fn pending(&self) -> impl Iterator<Item = &Queued> {
        self.queue.iter()
    }

    /// Whether messages wait for a release.
    pub fn is_paused(&self) -> bool {
        self.paused && !self.queue.is_empty()
    }

    /// The next message, if the session can take one now.
    fn flush(&mut self) -> Vec<Step> {
        if self.paused || self.session == Session::Busy {
            return Vec::new();
        }
        let Some(next) = self.queue.pop_front() else { return Vec::new() };
        let mut steps = Vec::new();
        if self.session == Session::None {
            steps.push(Step::Start);
        }
        steps.push(Step::Send(next));
        self.session = Session::Busy;
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str) -> Queued {
        Queued { id: id.into(), text: id.into(), attachments: Vec::new(), images: Vec::new(), origin: Origin::User }
    }

    fn finished(error: Option<&str>) -> Event {
        Event::TurnFinished { error: error.map(str::to_owned) }
    }

    #[test]
    fn starts_the_session_then_sends_and_queues_during_a_turn() {
        let mut delivery = Delivery::default();
        assert_eq!(delivery.deliver(message("a")), [Step::Start, Step::Send(message("a"))]);
        assert_eq!(delivery.deliver(message("b")), []);
        assert_eq!(delivery.deliver(message("c")), []);
        assert_eq!(delivery.pending().map(|queued| queued.id.as_str()).collect::<Vec<_>>(), ["b", "c"]);
        // One message per turn, in order.
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(message("b"))]);
        assert_eq!(delivery.observe(&Event::TextDelta("…".into())), []);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(message("c"))]);
        assert_eq!(delivery.observe(&finished(None)), []);
        // Idle: the next goes at once, without starting again.
        assert_eq!(delivery.deliver(message("d")), [Step::Send(message("d"))]);
    }

    #[test]
    fn a_failed_or_stopped_turn_holds_the_queue_until_released() {
        let mut delivery = Delivery::default();
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        assert_eq!(delivery.observe(&finished(Some("Overloaded"))), []);
        assert!(delivery.is_paused());
        assert_eq!(delivery.release(), [Step::Send(message("b"))]);

        delivery.deliver(message("c"));
        delivery.stopped();
        assert_eq!(delivery.observe(&finished(Some("Stopped"))), []);
        assert_eq!(delivery.take("c"), Some(message("c")));
        assert!(!delivery.is_paused());
        assert_eq!(delivery.release(), []);
    }

    #[test]
    fn an_ended_session_is_resumed_for_the_next_message() {
        let mut delivery = Delivery::default();
        delivery.deliver(message("a"));
        delivery.observe(&finished(None));
        assert_eq!(delivery.observe(&Event::Exited { error: None }), []);
        assert_eq!(delivery.deliver(message("b")), [Step::Start, Step::Send(message("b"))]);
        // Ending during a turn holds what waits.
        delivery.deliver(message("c"));
        assert_eq!(delivery.observe(&Event::Exited { error: Some("killed".into()) }), []);
        assert_eq!(delivery.release(), [Step::Start, Step::Send(message("c"))]);
        delivery.ended();
        assert_eq!(delivery.deliver(message("d")), [Step::Start, Step::Send(message("d"))]);
    }

    #[test]
    fn messages_from_before_a_restart_resume_the_session() {
        let mut delivery = Delivery::restore(vec![message("a"), message("b")]);
        assert_eq!(delivery.release(), [Step::Start, Step::Send(message("a"))]);
        assert_eq!(delivery.deliver(message("c")), []);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(message("b"))]);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(message("c"))]);
        assert_eq!(Delivery::restore(Vec::new()).release(), []);
    }
}
