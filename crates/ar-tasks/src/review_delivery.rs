//! Review feedback enters the outbox with the review change. The connector
//! moves it to the app's inbox, where the author runner takes it into its
//! durable queue or notice batch.

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError};
use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};
use serde::{Deserialize, Serialize};

use crate::model::ThreadRef;
use crate::sync::{self, Effect};
use crate::{Applied, ReviewId, Tasks};

const CONNECTOR: &str = "review-delivery";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Round,
    Immediate,
    /// Immediate, with no card in the chat: the operator wrote it themselves.
    Quiet,
    Batched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feedback {
    pub review: ReviewId,
    pub thread: ThreadRef,
    pub text: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incoming {
    pub id: String,
    pub feedback: Feedback,
}

impl Entity for Incoming {
    const KIND: &'static str = "review_delivery";

    fn id(&self) -> String {
        self.id.clone()
    }
}

pub fn incoming(read: &Reader<'_>) -> Result<Vec<Incoming>, Error> {
    let mut items = read.all::<Incoming>()?;
    // Effect IDs are action sequence numbers followed by an index.
    items.sort_by_key(|item| {
        item.id
            .split_once('.')
            .map(|(seq, index)| (seq.parse::<u64>().unwrap_or_default(), index.parse::<u64>().unwrap_or_default()))
    });
    Ok(items)
}

pub(crate) fn queue(tx: &mut Tx<'_>, tasks: &Tasks, applied: &Applied) -> Result<(), Refused> {
    for effect in sync::review_effects(tasks, applied) {
        let (review, thread, text, kind) = match effect {
            Effect::ReviewRound { review, thread, text } => (review, thread, text, Kind::Round),
            Effect::ReviewDeliver { review, thread, text } => (review, thread, text, Kind::Immediate),
            Effect::ReviewDeliverQuiet { review, thread, text } => (review, thread, text, Kind::Quiet),
            Effect::ReviewBatch { review, thread, text } => (review, thread, text, Kind::Batched),
            _ => continue,
        };
        let payload = serde_json::to_value(Feedback { review, thread, text, kind })
            .map_err(|err| Refused::Invalid(err.to_string()))?;
        tx.effect(CONNECTOR, "review.feedback", payload);
    }
    Ok(())
}

/// Sends `text` about review `review` to the agent of `thread` at once, as
/// the app's own word on it (such as why its diff couldn't be pinned).
pub(crate) fn deliver(tx: &mut Tx<'_>, review: ReviewId, thread: ThreadRef, text: String) -> Result<(), Refused> {
    let payload = serde_json::to_value(Feedback { review, thread, text, kind: Kind::Immediate })
        .map_err(|err| Refused::Invalid(err.to_string()))?;
    tx.effect(CONNECTOR, "review.feedback", payload);
    Ok(())
}

struct Receive(Incoming);

impl Action for Receive {
    fn name(&self) -> &'static str {
        "review.receive_feedback"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        tx.put(&self.0);
        Ok(())
    }
}

/// Acknowledges an inbox item together with the action that queues it.
pub struct Take<'a> {
    pub id: &'a str,
    pub queue: Option<&'a ar_store::thread_data::ThreadAction>,
}

impl Action for Take<'_> {
    fn name(&self) -> &'static str {
        "review.take_feedback"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("Only the app queues review feedback".into()));
        }
        tx.read()
            .get::<Incoming>(self.id)
            .map_err(crate::data::invalid)?
            .ok_or_else(|| Refused::NotFound(format!("Review delivery {} was already taken", self.id)))?;
        if let Some(queue) = self.queue {
            queue.apply(tx)?;
        }
        tx.delete::<Incoming>(self.id);
        Ok(())
    }
}

pub struct DeliveryConnector;

impl Connector for DeliveryConnector {
    fn name(&self) -> &str {
        CONNECTOR
    }

    fn pull(&self, _: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        Ok(Vec::new())
    }

    fn push(&self, effect: &ar_data::Effect, cx: &Context<'_>) -> Result<Outcome, SyncError> {
        let feedback = serde_json::from_value(effect.payload.clone())
            .map_err(|err| SyncError::Failed(format!("Unreadable review feedback: {err}")))?;
        cx.apply_effect(effect, &Receive(Incoming { id: effect.id.clone(), feedback }))?;
        Ok(Outcome::Done)
    }

    fn schedule(&self) -> Schedule {
        Schedule::default()
    }

    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }
}
