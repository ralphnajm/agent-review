//! Structured bot notices remain grouped and editable until delivery.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::{MessageCard, Origin, PauseNotice, Queued};

const QUIET_MS: i64 = 20_000;
const LIMIT_MS: i64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeBatch {
    pub id: String,
    first: i64,
    last: i64,
    urgent: Option<i64>,
    entries: Vec<BotNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotNotice {
    /// Stable group identity, such as a ticket ID or thread ID.
    pub group: String,
    pub origin: Origin,
    pub card: MessageCard,
    pub kind: NoticeKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoticeKind {
    Message(String),
    /// A ticket was assigned to the bot.
    Assigned(String),
    Comment,
    ReviewComment,
    Status {
        path: Vec<String>,
        outcome: Option<String>,
    },
    Request {
        text: String,
        pending: Option<WorkerRequest>,
    },
    Pause(PauseNotice),
}

/// The persisted transcript item whose decision still waits for the bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRequest {
    pub thread: String,
    pub index: usize,
    pub id: String,
}

struct Group<'a> {
    key: &'a str,
    title: &'a str,
    entries: Vec<(String, MessageCard)>,
}

impl NoticeBatch {
    pub fn new(id: String, at: i64, notice: BotNotice) -> Self {
        let mut batch = Self { id, first: at, last: at, urgent: None, entries: Vec::new() };
        batch.push(at, notice);
        batch
    }

    pub fn push(&mut self, at: i64, mut notice: BotNotice) {
        self.last = at;
        match &mut notice.kind {
            NoticeKind::Request { .. } => {
                self.urgent.get_or_insert(at);
            }
            NoticeKind::Comment
                if self.entries.iter().any(|entry| {
                    entry.group == notice.group
                        && entry.kind == NoticeKind::Comment
                        && entry.card.text == notice.card.text
                }) =>
            {
                return;
            }
            NoticeKind::Assigned(_) => {
                self.entries.retain(|entry| !(entry.group == notice.group && matches!(entry.kind, NoticeKind::Assigned(_))));
            }
            NoticeKind::Pause(pause) => {
                if let Some(index) = self.entries.iter().position(|entry| {
                    matches!(&entry.kind, NoticeKind::Pause(other) if other.thread == pause.thread && other.since == pause.since)
                }) {
                    if self.entries[index].origin == Origin::Task {
                        return;
                    }
                    self.entries.remove(index);
                }
            }
            NoticeKind::Status { path, .. } => {
                if let Some(index) = self
                    .entries
                    .iter()
                    .position(|entry| entry.group == notice.group && matches!(entry.kind, NoticeKind::Status { .. }))
                {
                    let old = self.entries.remove(index);
                    let NoticeKind::Status { path: mut earlier, .. } = old.kind else { unreachable!() };
                    if !earlier.ends_with(path) {
                        for status in std::mem::take(path) {
                            if earlier.last() != Some(&status) {
                                earlier.push(status);
                            }
                        }
                    }
                    *path = earlier;
                }
            }
            _ => {}
        }
        self.entries.push(notice);
    }

    pub(super) fn append(&mut self, later: Self) {
        let first_request = self.urgent.or(later.urgent);
        for notice in later.entries {
            self.push(later.last, notice);
        }
        self.urgent = first_request;
    }

    pub fn has_status(&self, group: &str) -> bool {
        self.entries.iter().any(|entry| entry.group == group && matches!(entry.kind, NoticeKind::Status { .. }))
    }

    pub(super) fn waits_for_quiet(&self) -> bool {
        self.entries.iter().any(|entry| entry.kind == NoticeKind::ReviewComment)
    }

    pub fn deadline(&self) -> i64 {
        let deadline = (self.first + LIMIT_MS).min(self.last + QUIET_MS);
        self.urgent.map_or(deadline, |at| deadline.min(at + QUIET_MS))
    }

    pub(super) fn render(
        &self,
        render_pauses: Option<fn(Queued) -> Option<Queued>>,
        request_waits: Option<fn(&WorkerRequest) -> bool>,
    ) -> Option<Queued> {
        let origin = if self.entries.iter().any(|entry| entry.origin == Origin::Task) {
            Origin::Task
        } else {
            self.entries.first()?.origin
        };
        let mut message = Queued {
            id: self.id.clone(),
            text: String::new(),
            origin,
            attachments: Vec::new(),
            images: Vec::new(),
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let mut groups: Vec<Group<'_>> = Vec::new();
        for entry in &self.entries {
            let mut card = entry.card.clone();
            let text = match &entry.kind {
                NoticeKind::Message(text) | NoticeKind::Assigned(text) => text.clone(),
                NoticeKind::Request { text, pending } => {
                    if pending.as_ref().zip(request_waits).is_some_and(|(request, waits)| !waits(request)) {
                        continue;
                    }
                    text.clone()
                }
                NoticeKind::Comment | NoticeKind::ReviewComment => card.text.clone(),
                NoticeKind::Status { path, outcome } => {
                    let mut text = format!("{}: {}", entry.group, path.join(" → "));
                    if let Some(outcome) = outcome {
                        let _ = write!(text, ". {outcome}");
                    }
                    card.text.clone_from(&text);
                    text
                }
                NoticeKind::Pause(notice) => {
                    let Some(rendered) = render_pauses
                        .and_then(|render| render(Queued { pauses: vec![notice.clone()], ..message.clone() }))
                    else {
                        continue;
                    };
                    card.text = rendered.cards.into_iter().next().map_or_else(String::new, |card| card.text);
                    rendered.text
                }
            };
            let group = if let Some(index) = groups.iter().position(|group| group.key == entry.group) {
                &mut groups[index]
            } else {
                groups.push(Group { key: &entry.group, title: &entry.card.title, entries: Vec::new() });
                groups.last_mut().expect("just added the group")
            };
            group.entries.push((text, card));
        }
        if groups.is_empty() {
            return None;
        }
        message.text.push_str("Updates");
        for group in groups {
            let _ = write!(message.text, "\n\n{}", group.title);
            for (text, card) in group.entries {
                let _ = write!(message.text, "\n- {}", text.replace('\n', "\n  "));
                message.cards.push(card);
            }
        }
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Event,
        delivery::{Delivery, Step},
    };

    fn notice(group: &str, text: &str, kind: NoticeKind) -> BotNotice {
        let card = MessageCard { title: group.to_owned(), text: text.to_owned(), source: None };
        BotNotice { group: group.to_owned(), origin: Origin::Task, card, kind }
    }

    fn update(group: &str, text: &str) -> BotNotice {
        notice(group, text, NoticeKind::Message(text.to_owned()))
    }

    #[test]
    fn five_notices_in_ten_seconds_wake_the_bot_once_after_quiet() {
        let mut delivery = Delivery::default();
        for (index, group) in ["t1", "t2", "t1", "t2", "t1"].into_iter().enumerate() {
            delivery.queue_notice(
                || "batch".into(),
                i64::try_from(index).unwrap() * 2_500,
                update(group, &index.to_string()),
            );
        }
        assert_eq!(delivery.wake_notices(29_999), []);
        let steps = delivery.wake_notices(30_000);
        let [Step::Start, Step::Send(message)] = steps.as_slice() else {
            panic!("expected one turn");
        };
        assert_eq!(message.text, "Updates\n\nt1\n- 0\n- 2\n- 4\n\nt2\n- 1\n- 3");
        assert!(delivery.original_message(message).is_none());
        delivery.finish_notices(true);
        assert_eq!(delivery.observe(&Event::TurnFinished { error: None }), []);
    }

    #[test]
    fn reviewer_comments_wait_for_quiet_even_if_the_author_finishes_work() {
        let mut delivery = Delivery::default();
        let [Step::Start, Step::Send(_)] = delivery.deliver(notice_message()).as_slice() else {
            panic!("expected the author's first turn");
        };
        for (at, text) in [(0, "One"), (1_000, "Two"), (2_000, "Three")] {
            delivery.queue_notice(|| "batch".into(), at, notice("r1", text, NoticeKind::ReviewComment));
        }
        assert_eq!(delivery.observe(&Event::TurnFinished { error: None }), []);
        assert_eq!(delivery.wake_notices(21_999), []);
        let steps = delivery.wake_notices(22_000);
        let [Step::Send(message)] = steps.as_slice() else { panic!("expected one feedback turn") };
        assert_eq!(message.text, "Updates\n\nr1\n- One\n- Two\n- Three");
        delivery.finish_notices(true);
        assert!(delivery.pending_notices().is_none());
    }

    fn notice_message() -> Queued {
        Queued {
            id: "round".into(),
            text: "Review r1: changes requested".into(),
            origin: Origin::ReviewRound,
            attachments: Vec::new(),
            images: Vec::new(),
            cards: Vec::new(),
            pauses: Vec::new(),
        }
    }

    #[test]
    fn submitted_rounds_wait_for_their_own_turn_even_with_steering() {
        let mut delivery = Delivery::default();
        delivery.set_steering(crate::delivery::Steering::AtOnce);
        let first = notice_message();
        let next = Queued { id: "next".into(), ..first.clone() };
        assert_eq!(delivery.deliver(first.clone()), [Step::Start, Step::Send(first)]);
        assert_eq!(delivery.deliver(next.clone()), []);
        assert_eq!(delivery.observe(&Event::TurnFinished { error: None }), [Step::Send(next)]);
    }

    #[test]
    fn steady_updates_hit_the_cap_and_a_question_keeps_its_own_deadline() {
        let mut delivery = Delivery::default();
        for at in (0..120_000).step_by(10_000) {
            delivery.queue_notice(|| "batch".into(), at, update("t1", "More news"));
        }
        assert_eq!(delivery.wake_notices(119_999), []);
        assert_eq!(delivery.wake_notices(120_000).len(), 2);

        let mut delivery = Delivery::default();
        delivery.queue_notice(|| "batch".into(), 0, update("t1", "More news"));
        delivery.queue_notice(
            || "batch".into(),
            10_000,
            notice("t2", "", NoticeKind::Request { text: "Which colour?".into(), pending: None }),
        );
        delivery.queue_notice(|| "batch".into(), 25_000, update("t3", "More news"));
        assert_eq!(delivery.wake_notices(29_999), []);
        let steps = delivery.wake_notices(30_000);
        let [Step::Start, Step::Send(message)] = steps.as_slice() else {
            panic!("expected one turn with the question");
        };
        assert!(message.text.contains("Which colour?"));
    }

    #[test]
    fn a_user_message_takes_the_batch_when_it_goes() {
        let mut delivery = Delivery::default();
        let user = Queued {
            id: "user".into(),
            origin: Origin::User,
            text: "Hello".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        delivery.queue_notice(|| "batch".into(), 0, update("t1", "News one"));
        let steps = delivery.deliver_first(user.clone());
        let [Step::Start, Step::Send(message)] = steps.as_slice() else {
            panic!("the user should start a turn immediately");
        };
        assert_eq!(message.id, user.id);
        assert_eq!(message.text, "Hello\n\nUpdates\n\nt1\n- News one");
        assert_eq!(delivery.original_message(message), Some(&user));
        // The transcript shows exactly what the user typed, then the updates as a batch alone shows.
        let (shown, updates) = delivery.shown(message);
        assert_eq!(shown, &user);
        let updates = updates.expect("the updates went along");
        assert_eq!(updates.origin, Origin::Task);
        assert_eq!(updates.text, "Updates\n\nt1\n- News one");
        assert_eq!(updates.cards.len(), 1);
        delivery.finish_notices(true);

        delivery.queue_notice(|| "batch".into(), 1, update("t2", "News two"));
        delivery.queue_notice(|| "batch".into(), 2, update("t3", "News three"));
        assert_eq!(delivery.deliver(user), []);
        let steps = delivery.observe(&Event::TurnFinished { error: None });
        let [Step::Send(message)] = steps.as_slice() else {
            panic!("the user and both updates should share a turn");
        };
        assert_eq!(message.text, "Hello\n\nUpdates\n\nt2\n- News two\n\nt3\n- News three");
    }

    #[test]
    fn a_steered_user_message_is_shown_apart_from_the_updates_sent_with_it() {
        let user = Queued {
            id: "user".into(),
            origin: Origin::User,
            text: "Hello".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        for steering in [crate::delivery::Steering::NextPoint, crate::delivery::Steering::AtOnce] {
            let mut delivery = Delivery::default();
            delivery.set_steering(steering);
            assert_eq!(delivery.deliver_first(user.clone()).len(), 2);
            delivery.queue_notice(|| "batch".into(), 0, update("t1", "News"));
            let steps = delivery.deliver(Queued { id: "second".into(), ..user.clone() });
            let [Step::Steer(message)] = steps.as_slice() else { panic!("expected immediate steering") };
            // The agent gets one prompt; the transcript gets two items.
            assert_eq!(message.text, "Hello\n\nUpdates\n\nt1\n- News");
            let taken = delivery.observe(&Event::Steered { id: "second".into(), taken: true });
            let [Step::Taken(first), Step::Taken(updates)] = taken.as_slice() else {
                panic!("expected the message and the updates apart")
            };
            assert_eq!(first.text, "Hello");
            assert_eq!(first.cards.len(), 0);
            assert_eq!(updates.origin, Origin::Task);
            assert_eq!(updates.text, "Updates\n\nt1\n- News");
            assert_eq!(updates.cards.len(), 1);
        }
    }

    #[test]
    fn steering_a_user_message_keeps_its_notices_until_the_agent_takes_it() {
        let user = Queued {
            id: "user".into(),
            origin: Origin::User,
            text: "Hello".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let mut delivery = Delivery::default();
        delivery.set_steering(crate::delivery::Steering::NextPoint);
        assert_eq!(delivery.deliver_first(user.clone()).len(), 2);

        delivery.queue_notice(|| "batch".into(), 0, update("t1", "News"));
        let steps = delivery.deliver(user.clone());
        let [Step::Steer(message)] = steps.as_slice() else {
            panic!("expected immediate steering");
        };
        assert_eq!(message.text, "Hello\n\nUpdates\n\nt1\n- News");
        assert_eq!(delivery.waiting(), std::slice::from_ref(&user));
        assert!(delivery.pending_notices().is_some());

        let (recalled, steps) = delivery.take_user();
        assert_eq!(recalled, Some(user.clone()));
        assert_eq!(steps, [Step::Recall(user.id.clone())]);
        assert_eq!(delivery.observe(&Event::Steered { id: user.id, taken: false }), []);
        let steps = delivery.observe(&Event::TurnFinished { error: None });
        let [Step::Send(message)] = steps.as_slice() else {
            panic!("expected the recalled batch");
        };
        assert_eq!(message.text, "Updates\n\nt1\n- News");
    }

    #[test]
    fn a_repeated_status_or_comment_appears_once() {
        let status = |from: &str, to: &str| {
            notice("t14", "", NoticeKind::Status { path: vec![from.into(), to.into()], outcome: None })
        };
        let comment = notice("t14", "Check the index", NoticeKind::Comment);
        let mut batch = NoticeBatch::new("batch".into(), 0, status("in development", "in review"));
        batch.push(1, comment.clone());
        batch.push(2, status("in development", "in review"));
        batch.push(3, comment);
        batch.push(4, status("in review", "done"));
        assert_eq!(
            batch.render(None, None).unwrap().text,
            "Updates\n\nt14\n- Check the index\n- t14: in development → in review → done"
        );
    }

    #[test]
    fn an_assignment_is_told_once_per_ticket_in_a_batch() {
        let assigned = |text: &str| notice("t15", text, NoticeKind::Assigned(text.to_owned()));
        let mut batch = NoticeBatch::new("batch".into(), 0, assigned("Genie assigned t15 to you."));
        batch.push(1, assigned("Genie assigned t15 to you."));
        batch.push(2, notice("t16", "", NoticeKind::Assigned("Genie assigned t16 to you.".into())));
        assert_eq!(
            batch.render(None, None).unwrap().text,
            "Updates\n\nt15\n- Genie assigned t15 to you.\n\nt16\n- Genie assigned t16 to you."
        );
    }
}
