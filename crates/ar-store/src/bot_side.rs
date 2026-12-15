//! A bot's side threads: one per ticket, in which the bot handles the
//! back-and-forth of that ticket (a worker's question, a plan that's ready, a
//! review) so its main thread stays the user's. A side thread is made when the
//! ticket first needs it and lives as long as the ticket; when the ticket is
//! done or cancelled it ends (its transcript stays readable), and a reopened
//! ticket gets the same thread back.
//!
//! The record is the `bot_side_thread` entity, keyed `<bot>:<ticket key>`,
//! changed only by [`SideAction`]s.

use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Hub, Reader, Refused, Tx};

/// A bot's side thread for one ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideThread {
    pub bot: String,
    /// The ticket's key (`t42`), as `TaskId::key` gives it.
    pub ticket: String,
    /// The thread's id; its record is kept in the bot's home.
    pub thread: String,
    pub created: i64,
    /// When the ticket ended (Unix seconds); unset while the thread is in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
}

impl SideThread {
    pub fn key(bot: &str, ticket: &str) -> String {
        format!("{bot}:{ticket}")
    }
}

impl Entity for SideThread {
    const KIND: &'static str = "bot_side_thread";
    fn id(&self) -> String {
        Self::key(&self.bot, &self.ticket)
    }
}

/// The changes to side threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideAction {
    /// The bot's side thread for `ticket` is `thread`: made, or taken up again
    /// after the ticket ended. A thread already recorded stays the same one.
    Open { bot: String, ticket: String, thread: String },
    /// The ticket ended: the thread is done at `at`.
    End { bot: String, ticket: String, at: i64 },
    /// The bot's side threads are gone with the bot.
    Forget { bot: String },
}

impl Action for SideAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Open { .. } => "bot_side.open",
            Self::End { .. } => "bot_side.end",
            Self::Forget { .. } => "bot_side.forget",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the app opens and ends side threads".into()));
        }
        let get = |tx: &Tx<'_>, id: &str| tx.read().get::<SideThread>(id).map_err(crate::bots::invalid);
        match self {
            Self::Open { bot, ticket, thread } => match get(tx, &SideThread::key(bot, ticket))? {
                Some(known) if known.ended.is_none() => {}
                Some(known) => tx.put(&SideThread { ended: None, ..known }),
                None => tx.put(&SideThread {
                    bot: bot.clone(),
                    ticket: ticket.clone(),
                    thread: thread.clone(),
                    created: tx.now(),
                    ended: None,
                }),
            },
            Self::End { bot, ticket, at } => {
                if let Some(known) = get(tx, &SideThread::key(bot, ticket))?.filter(|known| known.ended.is_none()) {
                    tx.put(&SideThread { ended: Some(*at), ..known });
                }
            }
            Self::Forget { bot } => forget(tx, bot)?,
        }
        Ok(())
    }
}

/// Drops the side threads of `bot`, as it's deleted for good.
pub(crate) fn forget(tx: &mut Tx<'_>, bot: &str) -> Result<(), Refused> {
    let all = tx.read().all::<SideThread>().map_err(crate::bots::invalid)?;
    for side in all.into_iter().filter(|side| side.bot == bot) {
        tx.delete::<SideThread>(&side.id());
    }
    Ok(())
}

/// Every side thread, ended ones too.
pub fn all(read: &Reader<'_>) -> Result<Vec<SideThread>, ar_data::Error> {
    read.all::<SideThread>()
}

/// The side threads of `bot`, newest first.
pub fn of_bot(all: &[SideThread], bot: &str) -> Vec<SideThread> {
    let mut sides: Vec<SideThread> = all.iter().filter(|side| side.bot == bot).cloned().collect();
    sides.sort_by_key(|side| (std::cmp::Reverse(side.created), side.ticket.clone()));
    sides
}

/// Reads the side threads, for a caller that has none loaded.
pub fn list(hub: &Hub) -> Vec<SideThread> {
    hub.read(all).unwrap_or_else(|err| {
        tracing::error!("Could not read the side threads: {err}");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(hub: &Hub, ticket: &str, thread: &str) {
        hub.apply(&Actor::App, &SideAction::Open { bot: "hubie".into(), ticket: ticket.into(), thread: thread.into() })
            .unwrap();
    }

    #[test]
    fn opening_is_idempotent_and_unique_per_bot_and_ticket() {
        let hub = Hub::in_memory().unwrap();
        open(&hub, "t1", "a");
        open(&hub, "t1", "b");
        open(&hub, "t2", "c");
        let sides = list(&hub);
        assert_eq!(sides.len(), 2);
        assert_eq!(sides.iter().find(|side| side.ticket == "t1").unwrap().thread, "a");
    }

    #[test]
    fn a_reopened_ticket_gets_its_thread_back() {
        let hub = Hub::in_memory().unwrap();
        open(&hub, "t1", "a");
        hub.apply(&Actor::App, &SideAction::End { bot: "hubie".into(), ticket: "t1".into(), at: 9 }).unwrap();
        assert_eq!(list(&hub)[0].ended, Some(9));
        open(&hub, "t1", "other");
        let side = &list(&hub)[0];
        assert_eq!((side.thread.as_str(), side.ended), ("a", None));
    }

    #[test]
    fn only_the_app_changes_them_and_forgetting_a_bot_drops_its_threads() {
        let hub = Hub::in_memory().unwrap();
        let action = SideAction::Open { bot: "hubie".into(), ticket: "t1".into(), thread: "a".into() };
        assert!(hub.apply(&Actor::Agent { thread: "x".into() }, &action).is_err());
        open(&hub, "t1", "a");
        hub.apply(&Actor::App, &SideAction::Forget { bot: "hubie".into() }).unwrap();
        assert_eq!(list(&hub), []);
    }
}
