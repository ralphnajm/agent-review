//! What reaches a thread's agent, and when: as soon as the agent can take
//! it in, in order.
//!
//! Everything a thread's agent is told goes through its [`Delivery`]: the
//! user's messages, review answers, task messages, workers' reports. A
//! message sent while the agent is idle goes at once, starting a turn. While
//! a turn runs, it goes at the earliest point the agent can take it in,
//! which its adapter says ([`Steering`]): an agent that can't take messages
//! during a turn gets it when the turn has finished. When the thread has no
//! session (it ended, or the app restarted) the session is started, resuming
//! the conversation, first. A turn that fails or is stopped pauses the queue
//! until [`Delivery::release`], so nothing is sent on top of a problem the
//! user hasn't seen. The caller can also take the session for a turn of its
//! own that isn't the conversation's ([`Delivery::reserve`]): what's
//! delivered meanwhile waits until it gives the session back, or ends it.
//!
//! Until the agent takes it in, the user's message can be taken back, to
//! edit or remove it, and the user's further messages join it, to go as one.
//! A message the agent keeps until its next point is asked back for that;
//! the agent gives it back, or says it took it in after all.
//!
//! The delivery only decides; the caller carries out its [`Step`]s and saves
//! [`Delivery::pending`] (`ar_store::threads::ThreadStore::save_queue`), so
//! waiting messages survive a restart.

use std::collections::VecDeque;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::Event;

mod notices;
pub use notices::{BotNotice, NoticeBatch, NoticeKind, WorkerRequest};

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
    /// Operator-facing cards. The prompt sent to the agent is always `text`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<MessageCard>,
    /// Usage-limit notices stay structured until the receiving agent can take them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pauses: Vec<PauseNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseNotice {
    pub origin: Origin,
    pub thread: String,
    pub since: i64,
    pub label: String,
    pub card: MessageCard,
    /// Another agent the thread could go on with, as it paused, if one had room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<LimitOffer>,
}

/// An agent with room a thread paused at its agent's usage limit could go on
/// with (`thread_continue_with`): only offered, never moved to by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitOffer {
    pub to: crate::AgentKind,
    /// Why its agent is out, such as "Claude Code hit its 5-hour limit (resets 14:30)".
    pub reason: String,
}

/// One update in the conversation. Several updates may share a single prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageCard {
    pub title: String,
    pub text: String,
    pub source: Option<MessageSource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSource {
    #[serde(alias = "project")]
    pub repo: PathBuf,
    pub thread: String,
    pub agent: crate::AgentKind,
}

impl Queued {
    /// Adds `later` to the end of this message, on a line of its own, with its files and images.
    fn join(&mut self, later: Self) {
        if !later.text.is_empty() {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str(&later.text);
        }
        self.attachments.extend(later.attachments);
        self.images.extend(later.images);
    }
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
    /// A submitted code review, delivered in a turn of its own.
    ReviewRound,
    /// From a task the thread works on.
    Task,
    /// A worker's report to the thread that started it.
    Worker,
    /// Another thread's agent: a message it sent, or what a thread it
    /// watches did.
    Thread,
    /// Agent Hub itself, such as an automation's message to its bot.
    App,
    /// What a bot's last session wrote for its next one, which starts with
    /// it: the conversation doesn't show it as a message.
    Handoff,
    /// Something the user wrote elsewhere (a comment on a review): the
    /// agent hears it, the conversation doesn't show it.
    Quiet,
}

impl Origin {
    /// Whether the user wrote it: typed it, or answered a review.
    pub fn is_user(self) -> bool {
        matches!(self, Self::User | Self::Review)
    }
}

/// How an agent takes a message sent while a turn runs: its adapter's
/// capability ([`crate::Protocol::steering`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Steering {
    /// Only between turns: the message waits for the turn to finish.
    #[default]
    BetweenTurns,
    /// Into the running turn, as soon as it's sent.
    AtOnce,
    /// The agent keeps it until the next point it can take it in, such as
    /// when the running tool call ends, and can give it back until then.
    NextPoint,
}

/// What the caller does for the delivery, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Start the thread's session, resuming its conversation if it has one.
    Start,
    /// Send this message to the session, starting a turn.
    Send(Queued),
    /// Send this message into the running turn ([`crate::Session::steer`]);
    /// the agent says when it takes it in ([`Event::Steered`]).
    Steer(Queued),
    /// Ask the agent to give back the message of this id, sent into the
    /// turn and not taken in yet ([`crate::Session::recall`]).
    Recall(String),
    /// The agent took this message, sent into the turn, in: it joins the
    /// conversation here.
    Taken(Queued),
}

/// Where the thread's session is, as the delivery follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    /// None running: it ended, or hasn't started since the app did.
    None,
    Idle,
    /// A turn is running.
    Busy,
    /// The turn finished while messages sent into it were still to be taken
    /// in: the agent may start a turn for them, or give them back.
    Carried,
}

/// Why a message sent into the turn was asked back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recall {
    /// The user took it back: it's gone from the delivery.
    Drop,
    /// To join the user's next message, and go again with it.
    Merge,
    /// The turn was stopped or failed: it waits with the rest.
    Hold,
}

/// A message sent into the running turn that the agent hasn't taken in yet.
#[derive(Debug, Clone)]
struct Sent {
    message: Queued,
    recall: Option<Recall>,
    notices: Option<SteeredNotices>,
}

#[derive(Debug, Clone)]
struct SteeredNotices {
    batch: NoticeBatch,
    combined: Queued,
    /// The batch's own message, shown after the user's.
    rendered: Queued,
}

#[derive(Debug)]
struct SendingNotices {
    batch: NoticeBatch,
    /// The user or review message before the batch was appended.
    original: Option<Queued>,
    /// The batch's own message, shown after the user's when it rode along.
    rendered: Queued,
}

/// A thread's messages on their way to its agent.
#[derive(Debug)]
pub struct Delivery {
    session: Session,
    steering: Steering,
    /// What waits with the delivery, in the order it goes.
    queue: VecDeque<Queued>,
    /// Sent into the running turn, oldest first, until the agent takes each in or gives it back.
    sent: Vec<Sent>,
    /// Set by a turn that failed or was stopped; nothing is sent until released.
    paused: bool,
    /// The agent refused a message during this turn, or the turn is one
    /// message's alone ([`Self::deliver_alone`]): the rest waits for the turn to finish.
    refused: bool,
    /// The caller has the session for a turn of its own: nothing is sent until it gives it back.
    reserved: bool,
    /// The running turn is being stopped ([`Self::stopped`]): nothing more goes into it, and its
    /// end holds what waits only if nothing released it meanwhile.
    stopping: bool,
    /// The next turn is one message's alone ([`Self::deliver_alone`] while a turn was ending).
    alone: bool,
    prepare_pauses: Option<fn(Queued) -> Option<Queued>>,
    request_waits: Option<fn(&WorkerRequest) -> bool>,
    notices: Option<NoticeBatch>,
    notices_ready: bool,
    sending_notices: Option<SendingNotices>,
}

impl Default for Delivery {
    fn default() -> Self {
        Self {
            session: Session::None,
            steering: Steering::BetweenTurns,
            queue: VecDeque::new(),
            sent: Vec::new(),
            paused: false,
            refused: false,
            reserved: false,
            stopping: false,
            alone: false,
            prepare_pauses: None,
            request_waits: None,
            notices: None,
            notices_ready: false,
            sending_notices: None,
        }
    }
}

impl Delivery {
    /// The delivery of a thread loaded with `pending` messages still waiting
    /// from before a restart, and no session yet. Call [`Self::release`] to
    /// send them, resuming the session.
    pub fn restore(pending: Vec<Queued>) -> Self {
        let mut delivery = Self::default();
        for message in pending {
            delivery.enqueue(message);
        }
        delivery
    }

    /// Renders pause batches at the point of sending, or drops a batch that is no longer relevant.
    pub fn set_pause_renderer(&mut self, render: fn(Queued) -> Option<Queued>) {
        self.prepare_pauses = Some(render);
    }

    pub fn set_request_filter(&mut self, waits: fn(&WorkerRequest) -> bool) {
        self.request_waits = Some(waits);
    }

    pub fn restore_notices(&mut self, batch: Option<NoticeBatch>) {
        self.notices = batch;
    }

    pub fn notices(&self) -> Option<&NoticeBatch> {
        self.notices.as_ref()
    }

    /// Includes notices an adapter may still give back to the delivery.
    pub fn pending_notices(&self) -> Option<NoticeBatch> {
        let mut pending = None;
        for batch in self
            .sent
            .iter()
            .filter_map(|sent| sent.notices.as_ref().map(|notices| &notices.batch))
            .chain(self.notices.iter())
        {
            append_notices(&mut pending, batch.clone());
        }
        pending
    }

    /// Whether a batch has something to send after the current reservation.
    pub fn has_ready_notices(&self) -> bool {
        self.notices_ready && self.has_deliverable_notices()
    }

    /// A pending batch can still contain only updates that have gone stale.
    pub fn has_deliverable_notices(&self) -> bool {
        self.notices.as_ref().is_some_and(|batch| batch.render(self.prepare_pauses, self.request_waits).is_some())
    }

    pub fn queue_notice(&mut self, id: impl FnOnce() -> String, at: i64, notice: BotNotice) {
        if notice.kind == NoticeKind::ReviewComment {
            self.notices_ready = false;
        }
        if let Some(batch) = &mut self.notices {
            batch.push(at, notice);
        } else {
            self.notices = Some(NoticeBatch::new(id(), at, notice));
        }
    }

    pub fn wake_notices(&mut self, now: i64) -> Vec<Step> {
        if self.notices.as_ref().is_some_and(|batch| now >= batch.deadline()) {
            self.notices_ready = true;
        }
        self.flush()
    }

    /// The message before notices were added, for retry and draft recovery.
    pub fn original_message<'a>(&'a self, message: &'a Queued) -> Option<&'a Queued> {
        self.sending_notices.as_ref().map_or(Some(message), |sending| sending.original.as_ref())
    }

    /// What the transcript shows for `message`, the one being sent: the user's
    /// own message, and the updates that went along with it, if any.
    pub fn shown<'a>(&'a self, message: &'a Queued) -> (&'a Queued, Option<&'a Queued>) {
        match &self.sending_notices {
            Some(SendingNotices { original: Some(original), rendered, .. }) => (original, Some(rendered)),
            _ => (message, None),
        }
    }

    /// Keep a batch waiting if the session couldn't take the turn.
    pub fn finish_notices(&mut self, sent: bool) {
        if let Some(sending) = self.sending_notices.take()
            && !sent
        {
            self.notices = Some(sending.batch);
            self.notices_ready = true;
        }
    }

    /// How the session's agent takes messages during a turn, once it has started.
    pub fn set_steering(&mut self, steering: Steering) {
        self.steering = steering;
    }

    /// Sends `message` as soon as it can; returns what to do now. The
    /// user's message joins the one of theirs still waiting, if any.
    pub fn deliver(&mut self, message: Queued) -> Vec<Step> {
        let mut steps = Vec::new();
        if message.origin == Origin::User {
            // The user's message the agent still keeps comes back to go with this one.
            steps.extend(self.recall_where(|sent| sent.origin == Origin::User, Recall::Merge));
        }
        self.enqueue(message);
        steps.extend(self.flush());
        steps
    }

    /// Sends `message` ahead of what waits, on its own, releasing a pause;
    /// returns what to do now.
    pub fn deliver_first(&mut self, message: Queued) -> Vec<Step> {
        self.paused = false;
        self.queue.push_front(message);
        self.flush()
    }

    /// Sends `message` ahead of what waits, releasing a pause, in a turn of
    /// its own: what waits goes once that turn has finished, and stays held
    /// if it fails. Returns what to do now.
    pub fn deliver_alone(&mut self, message: Queued) -> Vec<Step> {
        self.paused = false;
        self.queue.push_front(message);
        // It starts a turn that nothing else goes into: now, or once the turn being stopped ends.
        if self.stopping || matches!(self.session, Session::None | Session::Idle) {
            self.alone = true;
        }
        self.flush()
    }

    /// Puts `message`, which couldn't go, first in line again, without sending it.
    pub fn wait_first(&mut self, message: Queued) {
        self.queue.push_front(message);
    }

    /// Follows the thread's session through `event`; returns what to do now.
    pub fn observe(&mut self, event: &Event) -> Vec<Step> {
        let mut steps = Vec::new();
        match event {
            Event::TurnFinished { error } => {
                self.refused = false;
                // A stopped turn ends with an error; released meanwhile, what waits goes on.
                let released = std::mem::take(&mut self.stopping) && !self.paused;
                self.session = if self.sent.is_empty() { Session::Idle } else { Session::Carried };
                if error.is_none()
                    && !self.paused
                    && self.notices.as_ref().is_some_and(|batch| !batch.waits_for_quiet())
                {
                    self.notices_ready = true;
                }
                if error.is_some() && !released {
                    self.paused = true;
                    steps.extend(self.recall_where(|_| true, Recall::Hold));
                }
            }
            Event::Exited { .. } => {
                // A session that ends during a turn didn't finish it, unless that turn was
                // stopped and released meanwhile.
                let released = self.stopping && !self.paused;
                if self.session == Session::Busy && !released {
                    self.paused = true;
                }
                self.ended();
            }
            Event::Steered { id, taken } => steps.extend(self.answered(id, *taken)),
            _ => {}
        }
        steps.extend(self.flush());
        steps
    }

    /// The caller ended the session itself (stopped it, or the app quits):
    /// what it hadn't taken in waits again. A reservation ends with it.
    pub fn ended(&mut self) {
        self.session = Session::None;
        self.refused = false;
        self.reserved = false;
        self.stopping = false;
        for sent in std::mem::take(&mut self.sent).into_iter().rev() {
            self.return_steered_notices(sent.notices);
            if sent.recall != Some(Recall::Drop) {
                self.put_back(sent.message);
            }
        }
    }

    /// The user stopped the running turn: what waits stays until released,
    /// and what the agent keeps is asked back to wait too. Returns what to
    /// do now, before stopping the turn.
    pub fn stopped(&mut self) -> Vec<Step> {
        self.paused = true;
        // The turn's end answers the stop: released before it comes, what waits goes on then.
        self.stopping |= self.session == Session::Busy;
        self.recall_where(|_| true, Recall::Hold)
    }

    /// Sends what waits again, after a pause; returns what to do now.
    pub fn release(&mut self) -> Vec<Step> {
        self.paused = false;
        self.flush()
    }

    /// Send notices that collected during a usage pause at the scheduled resume.
    pub fn release_after_limit(&mut self) -> Vec<Step> {
        self.notices_ready = self.notices.is_some();
        self.release()
    }

    /// Whether a message delivered now would go at once, in a turn of its
    /// own: no turn runs, and nothing waits, is held or keeps the session.
    pub fn is_free(&self) -> bool {
        self.is_between_turns() && self.queue.is_empty() && self.notices.is_none() && !self.reserved
    }

    /// Whether delivery is between turns and unpaused, regardless of queued
    /// messages or a reservation held by the runner.
    pub fn is_between_turns(&self) -> bool {
        matches!(self.session, Session::None | Session::Idle) && self.sent.is_empty() && !self.paused
    }

    /// The caller takes the session for a turn of its own, which isn't the
    /// conversation's (a bot writing its handoff to its next session): what's
    /// delivered meanwhile waits, without being held, until
    /// [`Self::unreserve`] or the session's end ([`Self::ended`]).
    pub fn reserve(&mut self) {
        self.reserved = true;
    }

    /// The caller is done with the session, or ended it; returns what to do
    /// now for what waited.
    pub fn unreserve(&mut self) -> Vec<Step> {
        self.reserved = false;
        self.flush()
    }

    /// Takes back the waiting message `id`, such as to remove it; with what
    /// to do now to have the agent give it back.
    pub fn take(&mut self, id: &str) -> (Option<Queued>, Vec<Step>) {
        if let Some(index) = self.queue.iter().position(|queued| queued.id == id) {
            let message = self.queue.remove(index);
            return (message, self.flush());
        }
        if self.steering != Steering::NextPoint {
            return (None, Vec::new());
        }
        let Some(sent) = self.sent.iter_mut().find(|sent| sent.message.id == id && sent.recall != Some(Recall::Drop))
        else {
            return (None, Vec::new());
        };
        let asked = sent.recall.replace(Recall::Drop);
        let message = sent.message.clone();
        let mut steps = if asked.is_none() { vec![Step::Recall(message.id.clone())] } else { Vec::new() };
        steps.extend(self.flush());
        (Some(message), steps)
    }

    /// Takes back the user's waiting message, joined into one, such as to
    /// edit it; with what to do now to have the agent give it back.
    pub fn take_user(&mut self) -> (Option<Queued>, Vec<Step>) {
        let mut parts = Vec::new();
        let mut steps = Vec::new();
        if self.steering == Steering::NextPoint {
            for sent in &mut self.sent {
                if sent.message.origin == Origin::User && sent.recall != Some(Recall::Drop) {
                    if sent.recall.is_none() {
                        steps.push(Step::Recall(sent.message.id.clone()));
                    }
                    sent.recall = Some(Recall::Drop);
                    parts.push(sent.message.clone());
                }
            }
        }
        for queued in std::mem::take(&mut self.queue) {
            if queued.origin == Origin::User {
                parts.push(queued);
            } else {
                self.queue.push_back(queued);
            }
        }
        let mut parts = parts.into_iter();
        let message = parts.next().map(|mut first| {
            for part in parts {
                first.join(part);
            }
            first
        });
        steps.extend(self.flush());
        (message, steps)
    }

    /// The messages waiting, in the order they'll go: with the delivery,
    /// and those the agent keeps until its next point. As saved, each on
    /// its own.
    pub fn pending(&self) -> impl Iterator<Item = &Queued> {
        self.sent.iter().filter(|sent| sent.recall != Some(Recall::Drop)).map(|sent| &sent.message).chain(&self.queue)
    }

    /// The messages waiting that can still be taken back, as the user sees
    /// them: the user's joined into one, where its first part is.
    pub fn waiting(&self) -> Vec<Queued> {
        let kept =
            self.sent.iter().filter(|sent| self.steering == Steering::NextPoint && sent.recall != Some(Recall::Drop));
        let mut waiting: Vec<Queued> = Vec::new();
        for message in kept.map(|sent| &sent.message).chain(&self.queue) {
            match waiting.iter_mut().find(|waiting| message.origin == Origin::User && waiting.origin == Origin::User) {
                Some(user) => user.join(message.clone()),
                None => waiting.push(message.clone()),
            }
        }
        waiting
    }

    /// Whether messages wait for a release.
    pub fn is_paused(&self) -> bool {
        self.paused
            && (!self.queue.is_empty()
                || self.notices.is_some()
                || self.sent.iter().any(|sent| sent.recall == Some(Recall::Hold)))
    }

    /// Whether a turn runs, or may start for messages sent into the last one.
    pub fn is_busy(&self) -> bool {
        matches!(self.session, Session::Busy | Session::Carried)
    }

    /// Adds `message` to what waits: the user's joins the one of theirs waiting.
    fn enqueue(&mut self, message: Queued) {
        let user = message.origin == Origin::User;
        match self.queue.iter_mut().find(|queued| user && queued.origin == Origin::User) {
            Some(waiting) => waiting.join(message),
            None => self.queue.push_back(message),
        }
    }

    /// Puts `message`, given back, first in line: the user's joins the one of theirs waiting.
    fn put_back(&mut self, mut message: Queued) {
        if message.origin == Origin::User
            && let Some(index) = self.queue.iter().position(|queued| queued.origin == Origin::User)
            && let Some(later) = self.queue.remove(index)
        {
            message.join(later);
        }
        self.queue.push_front(message);
    }

    /// Asks back the messages the agent keeps that `which` picks, not asked back yet.
    fn recall_where(&mut self, which: impl Fn(&Queued) -> bool, why: Recall) -> Vec<Step> {
        if self.steering != Steering::NextPoint {
            return Vec::new();
        }
        let mut steps = Vec::new();
        for sent in &mut self.sent {
            if sent.recall.is_none() && which(&sent.message) {
                sent.recall = Some(why);
                steps.push(Step::Recall(sent.message.id.clone()));
            }
        }
        steps
    }

    /// The agent took the message `id`, sent into the turn, in, or gave it back.
    fn answered(&mut self, id: &str, taken: bool) -> Vec<Step> {
        let Some(index) = self.sent.iter().position(|sent| sent.message.id == id) else { return Vec::new() };
        let Sent { message, recall, notices } = self.sent.remove(index);
        if taken {
            // Taken in after the turn finished: the agent works on it in a turn of its own.
            if self.session == Session::Carried {
                self.session = Session::Busy;
            }
            return match notices {
                Some(notices) => vec![Step::Taken(message), Step::Taken(notices.rendered)],
                None => vec![Step::Taken(message)],
            };
        }
        self.return_steered_notices(notices);
        match recall {
            Some(Recall::Drop) => {}
            Some(Recall::Merge | Recall::Hold) => self.put_back(message),
            // The agent couldn't take it during this turn: it goes when the turn finishes.
            None => {
                self.refused = self.session == Session::Busy;
                self.put_back(message);
            }
        }
        if self.session == Session::Carried && self.sent.is_empty() {
            self.session = Session::Idle;
        }
        Vec::new()
    }

    /// What can go now: the next message, if the session is free; during a
    /// turn, what waits, into it, where the agent takes messages so.
    fn flush(&mut self) -> Vec<Step> {
        let mut steps = Vec::new();
        if self.paused || self.reserved {
            return steps;
        }
        if matches!(self.session, Session::None | Session::Idle) {
            let Some(next) = self.next_turn() else { return steps };
            if self.session == Session::None {
                steps.push(Step::Start);
            }
            self.refused |= next.origin == Origin::ReviewRound || std::mem::take(&mut self.alone);
            steps.push(Step::Send(next));
            self.session = Session::Busy;
        }
        let merging = self.sent.iter().any(|sent| sent.recall == Some(Recall::Merge));
        // Nothing goes into a turn being stopped: it waits for the next.
        if self.session == Session::Busy
            && self.steering != Steering::BetweenTurns
            && !self.refused
            && !merging
            && !self.stopping
        {
            // Pause notices must be checked when they can go in, rather than left with
            // an adapter that may hold a steered message until its next point.
            while self.queue.front().is_some_and(|next| next.pauses.is_empty() && next.origin != Origin::ReviewRound) {
                let next = self.queue.pop_front().expect("checked the head of the queue");
                let notices = if next.origin.is_user() {
                    self.render_notices().map(|(batch, rendered)| SteeredNotices {
                        batch,
                        combined: with_notices(next.clone(), rendered.clone()),
                        rendered,
                    })
                } else {
                    None
                };
                let prompt = notices.as_ref().map_or_else(|| next.clone(), |notices| notices.combined.clone());
                steps.push(Step::Steer(prompt));
                self.sent.push(Sent { message: next, recall: None, notices });
            }
        }
        steps
    }

    fn next_turn(&mut self) -> Option<Queued> {
        while let Some(mut next) = self.queue.pop_front() {
            if next.pauses.is_empty() {
                if next.origin.is_user()
                    && let Some((batch, rendered)) = self.render_notices()
                {
                    let combined = with_notices(next.clone(), rendered.clone());
                    self.sending_notices = Some(SendingNotices { batch, original: Some(next), rendered });
                    return Some(combined);
                }
                return Some(next);
            }
            // The recipient is ready for its next pause notice. Fold in any others
            // that accumulated while it waited, leaving ordinary messages in order.
            self.queue.retain_mut(|other| {
                if other.pauses.is_empty() {
                    return true;
                }
                next.pauses.append(&mut other.pauses);
                false
            });
            if let Some(message) = self.prepare_pauses.and_then(|render| render(next)) {
                return Some(message);
            }
        }
        if self.notices_ready
            && let Some((batch, message)) = self.render_notices()
        {
            self.sending_notices = Some(SendingNotices { batch, original: None, rendered: message.clone() });
            return Some(message);
        }
        None
    }

    fn render_notices(&mut self) -> Option<(NoticeBatch, Queued)> {
        self.notices_ready = false;
        let batch = self.notices.take()?;
        let message = batch.render(self.prepare_pauses, self.request_waits)?;
        Some((batch, message))
    }

    fn return_steered_notices(&mut self, notices: Option<SteeredNotices>) {
        if let Some(notices) = notices {
            let later = self.notices.replace(notices.batch);
            if let Some(later) = later {
                append_notices(&mut self.notices, later);
            }
            // If the adapter gave the message back at the turn boundary, it can go now.
            self.notices_ready |= self.session == Session::Carried;
        }
    }
}

fn append_notices(pending: &mut Option<NoticeBatch>, later: NoticeBatch) {
    if let Some(earlier) = pending {
        earlier.append(later);
    } else {
        *pending = Some(later);
    }
}

fn with_notices(mut message: Queued, notices: Queued) -> Queued {
    if !message.text.is_empty() {
        message.text.push_str("\n\n");
    }
    message.text.push_str(&notices.text);
    message.cards.extend(notices.cards);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str) -> Queued {
        Queued {
            id: id.into(),
            text: id.into(),
            attachments: Vec::new(),
            images: Vec::new(),
            origin: Origin::User,
            cards: Vec::new(),
            pauses: Vec::new(),
        }
    }

    fn from(id: &str, origin: Origin) -> Queued {
        Queued { origin, ..message(id) }
    }

    /// The user's messages `ids`, joined into one, as the first's id.
    fn joined(ids: &[&str]) -> Queued {
        Queued { text: ids.join("\n"), ..message(ids[0]) }
    }

    fn finished(error: Option<&str>) -> Event {
        Event::TurnFinished { error: error.map(str::to_owned) }
    }

    fn steered(id: &str, taken: bool) -> Event {
        Event::Steered { id: id.into(), taken }
    }

    fn ids(delivery: &Delivery) -> Vec<&str> {
        delivery.pending().map(|queued| queued.id.as_str()).collect()
    }

    #[test]
    fn between_turns_the_users_messages_wait_as_one_and_go_once() {
        let mut delivery = Delivery::default();
        assert_eq!(delivery.deliver(message("a")), [Step::Start, Step::Send(message("a"))]);
        assert_eq!(delivery.deliver(message("b")), []);
        assert_eq!(delivery.deliver(message("c")), []);
        assert_eq!(delivery.waiting(), [joined(&["b", "c"])]);
        // Others' messages wait on their own, in order.
        assert_eq!(delivery.deliver(from("t", Origin::Thread)), []);
        assert_eq!(ids(&delivery), ["b", "t"]);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(joined(&["b", "c"]))]);
        assert_eq!(delivery.observe(&Event::TextDelta("…".into())), []);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(from("t", Origin::Thread))]);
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
        assert_eq!(delivery.stopped(), []);
        assert_eq!(delivery.observe(&finished(Some("Stopped"))), []);
        assert_eq!(delivery.take("c"), (Some(message("c")), Vec::new()));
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
        let mut delivery = Delivery::restore(vec![message("a"), from("t", Origin::Task)]);
        assert_eq!(delivery.release(), [Step::Start, Step::Send(message("a"))]);
        assert_eq!(delivery.deliver(message("c")), []);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(from("t", Origin::Task))]);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(message("c"))]);
        assert_eq!(Delivery::restore(Vec::new()).release(), []);
    }

    #[test]
    fn the_first_goes_ahead_of_what_waits() {
        let mut delivery = Delivery::default();
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        delivery.stopped();
        delivery.observe(&finished(Some("Stopped")));
        let first = from("go", Origin::App);
        assert_eq!(delivery.deliver_first(first.clone()), [Step::Send(first)]);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(message("b"))]);
    }

    #[test]
    fn what_waits_goes_after_a_message_alone_only_once_its_turn_went_well() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::AtOnce);
        delivery.deliver(message("a"));
        delivery.stopped();
        delivery.observe(&finished(Some("Usage limit")));
        delivery.deliver(from("t1", Origin::Task));
        delivery.deliver(from("t2", Origin::Task));
        // Nothing goes into its turn; refused again, what waits stays held.
        let go = from("go", Origin::App);
        assert_eq!(delivery.deliver_alone(go.clone()), [Step::Send(go.clone())]);
        assert_eq!(delivery.observe(&finished(Some("Usage limit"))), []);
        assert!(delivery.is_paused());
        assert_eq!(ids(&delivery), ["t1", "t2"]);
        // Once its turn finishes well, what waits goes, as it would with the agent.
        assert_eq!(delivery.deliver_alone(go.clone()), [Step::Send(go)]);
        let after = delivery.observe(&finished(None));
        assert_eq!(after, [Step::Send(from("t1", Origin::Task)), Step::Steer(from("t2", Origin::Task))]);
    }

    #[test]
    fn a_release_before_the_stopped_turn_ends_goes_once_it_has() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::AtOnce);
        delivery.deliver(message("a"));
        assert_eq!(delivery.stopped(), []);
        // Resumed before the agent answers the stop: nothing goes into the turn it ends.
        let go = from("go", Origin::App);
        assert_eq!(delivery.deliver_alone(go.clone()), []);
        assert_eq!(delivery.deliver(from("t", Origin::Task)), []);
        assert!(!delivery.is_paused());
        // The stopped turn's end doesn't hold it again: the message goes alone, then what waited.
        assert_eq!(delivery.observe(&finished(Some("Interrupted"))), [Step::Send(go)]);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(from("t", Origin::Task))]);

        // Stopped again and not released, its end holds what waits.
        delivery.stopped();
        assert_eq!(delivery.deliver(message("b")), []);
        assert_eq!(delivery.observe(&finished(Some("Interrupted"))), []);
        assert!(delivery.is_paused());
        // Released before the session ends with the stopped turn: it starts again for it.
        assert_eq!(delivery.release(), [Step::Send(message("b"))]);
        delivery.stopped();
        assert_eq!(delivery.release(), []);
        assert_eq!(delivery.observe(&Event::Exited { error: None }), []);
        assert!(!delivery.is_paused());
        let go = from("go again", Origin::App);
        assert_eq!(delivery.deliver_alone(go.clone()), [Step::Start, Step::Send(go)]);
    }

    #[test]
    fn at_the_next_point_the_agent_keeps_a_message_until_it_takes_it_in() {
        let mut delivery = Delivery::default();
        delivery.deliver(message("a"));
        delivery.set_steering(Steering::NextPoint);
        assert_eq!(delivery.deliver(message("b")), [Step::Steer(message("b"))]);
        assert_eq!(delivery.waiting(), [message("b")]);
        assert_eq!(delivery.observe(&steered("b", true)), [Step::Taken(message("b"))]);
        assert_eq!(delivery.waiting(), []);
        // One turn, one finish.
        assert_eq!(delivery.observe(&finished(None)), []);
        assert!(!delivery.is_busy());
        assert_eq!(delivery.deliver(message("c")), [Step::Send(message("c"))]);
    }

    #[test]
    fn the_users_next_message_joins_the_one_the_agent_keeps() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::NextPoint);
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        // b is asked back to go again with c; d joins them while it comes back.
        assert_eq!(delivery.deliver(message("c")), [Step::Recall("b".into())]);
        assert_eq!(delivery.deliver(message("d")), []);
        assert_eq!(delivery.waiting(), [joined(&["b", "c", "d"])]);
        assert_eq!(delivery.observe(&steered("b", false)), [Step::Steer(joined(&["b", "c", "d"]))]);
        // Taken in before it came back: the rest goes on its own.
        assert_eq!(delivery.deliver(message("e")), [Step::Recall("b".into())]);
        assert_eq!(
            delivery.observe(&steered("b", true)),
            [Step::Taken(joined(&["b", "c", "d"])), Step::Steer(message("e"))]
        );
    }

    #[test]
    fn the_users_message_the_agent_keeps_can_be_taken_back() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::NextPoint);
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        // To edit: it's back with the user at once, and gone once the agent gives it back.
        assert_eq!(delivery.take_user(), (Some(message("b")), vec![Step::Recall("b".into())]));
        assert_eq!(delivery.waiting(), []);
        assert_eq!(ids(&delivery), Vec::<&str>::new());
        assert_eq!(delivery.observe(&steered("b", false)), []);
        // To remove: taken in before it came back, it joins the conversation after all.
        delivery.deliver(message("c"));
        assert_eq!(delivery.take("c"), (Some(message("c")), vec![Step::Recall("c".into())]));
        assert_eq!(delivery.observe(&steered("c", true)), [Step::Taken(message("c"))]);
    }

    #[test]
    fn a_stopped_turn_asks_back_what_the_agent_keeps() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::NextPoint);
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        assert_eq!(delivery.stopped(), [Step::Recall("b".into())]);
        assert_eq!(delivery.observe(&finished(Some("Stopped"))), []);
        assert_eq!(delivery.observe(&steered("b", false)), []);
        assert!(delivery.is_paused());
        assert_eq!(delivery.release(), [Step::Send(message("b"))]);
    }

    #[test]
    fn a_turn_that_finishes_before_taking_a_message_in_carries_it() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::NextPoint);
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        // The agent starts a turn of its own for it.
        assert_eq!(delivery.observe(&finished(None)), []);
        assert!(delivery.is_busy());
        assert_eq!(delivery.deliver(from("t", Origin::Thread)), []);
        assert_eq!(
            delivery.observe(&steered("b", true)),
            [Step::Taken(message("b")), Step::Steer(from("t", Origin::Thread))]
        );
        assert_eq!(delivery.observe(&steered("t", true)), [Step::Taken(from("t", Origin::Thread))]);
        assert_eq!(delivery.observe(&finished(None)), []);
        // Taken back instead: what waits goes as the next turn.
        delivery.deliver(from("go", Origin::App));
        assert_eq!(delivery.deliver(message("c")), [Step::Steer(message("c"))]);
        delivery.observe(&finished(None));
        assert_eq!(delivery.take("c").1, [Step::Recall("c".into())]);
        delivery.deliver(message("d"));
        assert_eq!(delivery.observe(&steered("c", false)), [Step::Send(message("d"))]);
    }

    #[test]
    fn at_once_a_refused_message_waits_for_the_turn_to_finish() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::AtOnce);
        delivery.deliver(message("a"));
        assert_eq!(delivery.deliver(message("b")), [Step::Steer(message("b"))]);
        // Nothing to take back: the agent has it.
        assert_eq!(delivery.waiting(), []);
        assert_eq!(delivery.take_user(), (None, Vec::new()));
        assert_eq!(delivery.observe(&steered("b", true)), [Step::Taken(message("b"))]);
        assert_eq!(delivery.deliver(message("c")), [Step::Steer(message("c"))]);
        assert_eq!(delivery.observe(&steered("c", false)), []);
        assert_eq!(delivery.deliver(message("d")), []);
        assert_eq!(delivery.waiting(), [joined(&["c", "d"])]);
        assert_eq!(delivery.observe(&finished(None)), [Step::Send(joined(&["c", "d"]))]);
    }

    #[test]
    fn what_the_agent_kept_waits_again_when_its_session_ends() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::NextPoint);
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        delivery.deliver(from("t", Origin::Task));
        assert_eq!(ids(&delivery), ["b", "t"]);
        assert_eq!(delivery.observe(&Event::Exited { error: Some("killed".into()) }), []);
        assert_eq!(ids(&delivery), ["b", "t"]);
        assert_eq!(delivery.release(), [Step::Start, Step::Send(message("b")), Step::Steer(from("t", Origin::Task))]);
    }

    #[test]
    fn a_reserved_session_keeps_what_is_delivered_for_the_next_one() {
        let mut delivery = Delivery::default();
        delivery.set_steering(Steering::NextPoint);
        delivery.deliver(message("a"));
        // Not free while a turn runs, nor after one that failed.
        assert!(!delivery.is_free());
        delivery.observe(&finished(Some("boom")));
        assert!(!delivery.is_free());
        delivery.release();
        assert!(delivery.is_free());

        // The caller's own turn: nothing is sent or steered into it, and nothing is held.
        delivery.reserve();
        assert!(!delivery.is_free());
        assert_eq!(delivery.deliver(message("b")), []);
        assert_eq!(delivery.deliver(from("t", Origin::Task)), []);
        assert_eq!(delivery.deliver_first(message("c")), []);
        assert_eq!(delivery.release(), []);
        assert!(!delivery.is_paused());
        assert_eq!(ids(&delivery), ["c", "b", "t"]);

        // The session ended for a fresh one: the handoff starts it, and what waited follows.
        delivery.ended();
        delivery.wait_first(from("handoff", Origin::Handoff));
        assert_eq!(
            delivery.unreserve(),
            [
                Step::Start,
                Step::Send(from("handoff", Origin::Handoff)),
                Step::Steer(message("c")),
                Step::Steer(message("b")),
                Step::Steer(from("t", Origin::Task)),
            ]
        );
    }

    #[test]
    fn a_session_given_back_takes_what_waited() {
        let mut delivery = Delivery::default();
        delivery.deliver(message("a"));
        delivery.observe(&finished(None));
        delivery.reserve();
        assert_eq!(delivery.deliver(message("b")), []);
        assert_eq!(delivery.unreserve(), [Step::Send(message("b"))]);
        assert!(!delivery.is_free());
    }
}
