//! Threads talking to each other: which thread watches which for what, and
//! the replies a thread waits for after messaging another. Each is a
//! [`Watch`] in the data layer (a `thread_watch` entity), so it outlives a
//! restart, changed through [`LinkAction`]s. [`Guard`] keeps agents from
//! messaging each other without end.
//!
//! The app carries messages and notices into threads; what fires and what
//! ends is decided here ([`fired`]).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};

/// A thread, by its project and id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Thread {
    pub project: PathBuf,
    pub id: String,
}

/// What happens in a thread that a watcher can be told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchEvent {
    /// Its agent finished a turn.
    TurnEnd,
    /// Its agent asks the user something: a question, a permission, a plan.
    Question,
    /// Its turn failed, or stopped before finishing.
    Error,
    /// Its agent's usage limit paused it.
    Paused,
    /// It was marked done; watching it ends there.
    Done,
}

impl WatchEvent {
    pub const ALL: [Self; 5] = [Self::TurnEnd, Self::Question, Self::Error, Self::Paused, Self::Done];

    /// As the tools name it: `turn_end`.
    pub fn name(self) -> &'static str {
        match self {
            Self::TurnEnd => "turn_end",
            Self::Question => "question",
            Self::Error => "error",
            Self::Paused => "paused",
            Self::Done => "done",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.name() == name)
    }
}

/// `watcher` is told when `watched` does one of `events`; or, for a reply,
/// once, when `watched` next finishes a turn (or fails), with what it said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    pub watcher: Thread,
    pub watched: Thread,
    #[serde(default)]
    pub events: Vec<WatchEvent>,
    /// The reply to a message `watcher` sent `watched`.
    #[serde(default)]
    pub reply: bool,
    /// When it was set, in Unix seconds.
    #[serde(default)]
    pub since: i64,
}

impl Watch {
    /// One watch per watcher (`by`) and watched thread (`of`), and one reply awaited.
    pub fn key(by: &str, of: &str, reply: bool) -> String {
        format!("{by}>{of}{}", if reply { ":reply" } else { "" })
    }

    /// Whether `event` tells its watcher.
    pub fn fires_on(&self, event: WatchEvent) -> bool {
        if self.reply {
            matches!(event, WatchEvent::TurnEnd | WatchEvent::Error | WatchEvent::Done)
        } else {
            self.events.contains(&event)
        }
    }
}

impl Entity for Watch {
    const KIND: &'static str = "thread_watch";
    fn id(&self) -> String {
        Self::key(&self.watcher.id, &self.watched.id, self.reply)
    }
}

/// The changes to the watches. The app makes them, for the agents whose
/// calls it checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkAction {
    /// Sets a watch, replacing the one of the same threads.
    Put(Watch),
    /// Ends the watches with these ids.
    Remove(Vec<String>),
}

impl Action for LinkAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Put(_) => "thread_watch.put",
            Self::Remove(_) => "thread_watch.remove",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only Agent Hub links threads, for the agents it checked".into()));
        }
        match self {
            Self::Put(watch) => {
                if watch.watcher.id == watch.watched.id {
                    return Err(Refused::Invalid("A thread doesn't watch itself".into()));
                }
                if !watch.reply && watch.events.is_empty() {
                    return Err(Refused::Invalid("Say which events to watch for".into()));
                }
                tx.put(watch);
            }
            Self::Remove(ids) => {
                for id in ids {
                    tx.delete::<Watch>(id);
                }
            }
        }
        Ok(())
    }
}

/// Every watch.
pub fn all(read: &Reader<'_>) -> Result<Vec<Watch>, Error> {
    read.all::<Watch>()
}

/// What `event` in `thread` leads to: the watches it fires, and
/// the ids of those it ends (replies, once given; every watch on a thread
/// marked done, and every watch it had on others).
pub fn fired<'a>(watches: &'a [Watch], thread: &str, event: WatchEvent) -> (Vec<&'a Watch>, Vec<String>) {
    let fire: Vec<&Watch> =
        watches.iter().filter(|watch| watch.watched.id == thread && watch.fires_on(event)).collect();
    let ended = watches
        .iter()
        .filter(|watch| {
            let replied = watch.reply && fire.contains(watch);
            let finished = event == WatchEvent::Done && (watch.watched.id == thread || watch.watcher.id == thread);
            replied || finished
        })
        .map(Entity::id)
        .collect();
    (fire, ended)
}

/// The watches in the app's data.
#[derive(Debug, Clone)]
pub struct LinkStore {
    hub: Arc<Hub>,
}

impl LinkStore {
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }

    pub fn all(&self) -> Vec<Watch> {
        self.hub.read(all).unwrap_or_else(|err| {
            tracing::error!("Could not read which threads watch others: {err}");
            Vec::new()
        })
    }

    pub fn put(&self, watch: Watch) -> Result<(), Error> {
        self.hub.apply(&Actor::App, &LinkAction::Put(watch)).map(drop)
    }

    pub fn remove(&self, ids: Vec<String>) -> Result<(), Error> {
        if ids.is_empty() {
            return Ok(());
        }
        self.hub.apply(&Actor::App, &LinkAction::Remove(ids)).map(drop)
    }
}

/// How many messages a thread may send another within [`PAIR_WINDOW`], and
/// all others within [`SENDER_WINDOW`]: enough to work together, too few to
/// go back and forth without end.
pub const PAIR_LIMIT: usize = 8;
pub const PAIR_WINDOW: i64 = 10 * 60;
pub const SENDER_LIMIT: usize = 40;
pub const SENDER_WINDOW: i64 = 60 * 60;

/// The messages threads sent each other lately, to refuse the ones past the
/// limits. Kept while the app runs.
#[derive(Debug, Clone, Default)]
pub struct Guard {
    /// When, from which thread, to which.
    sent: VecDeque<(i64, String, String)>,
}

impl Guard {
    /// Notes a message from `from` to `to` at `now` (Unix seconds), or says
    /// why it can't go.
    pub fn admit(&mut self, from: &str, to: &str, now: i64) -> Result<(), String> {
        while self.sent.front().is_some_and(|(at, ..)| *at <= now - SENDER_WINDOW.max(PAIR_WINDOW)) {
            self.sent.pop_front();
        }
        let pair = self.sent.iter().filter(|(at, f, t)| *at > now - PAIR_WINDOW && f == from && t == to).count();
        if pair >= PAIR_LIMIT {
            return Err(format!(
                "You sent thread {to} {pair} messages in the last {} minutes: wait for it to answer, or ask the user",
                PAIR_WINDOW / 60
            ));
        }
        let all = self.sent.iter().filter(|(at, f, _)| *at > now - SENDER_WINDOW && f == from).count();
        if all >= SENDER_LIMIT {
            return Err(format!(
                "You sent {all} messages to other threads in the last hour, the most: ask the user before sending more"
            ));
        }
        self.sent.push_back((now, from.to_owned(), to.to_owned()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str) -> Thread {
        Thread { project: PathBuf::from("/p"), id: id.into() }
    }

    fn watch(by: &str, of: &str, events: &[WatchEvent], reply: bool) -> Watch {
        Watch { watcher: thread(by), watched: thread(of), events: events.to_vec(), reply, since: 1 }
    }

    #[test]
    fn events_read_and_write_by_name() {
        for event in WatchEvent::ALL {
            assert_eq!(WatchEvent::parse(event.name()), Some(event));
        }
        assert_eq!(WatchEvent::parse("finished"), None);
    }

    #[test]
    fn a_watch_fires_on_its_events_and_a_reply_once() {
        let watches = vec![
            watch("a", "b", &[WatchEvent::Question, WatchEvent::Done], false),
            watch("a", "b", &[], true),
            watch("c", "b", &[WatchEvent::TurnEnd], false),
            watch("b", "d", &[WatchEvent::TurnEnd], false),
        ];
        let (fire, ended) = fired(&watches, "b", WatchEvent::TurnEnd);
        assert_eq!(fire, [&watches[1], &watches[2]]);
        // The reply is given: it ends; the watch goes on.
        assert_eq!(ended, ["a>b:reply"]);
        let (fire, ended) = fired(&watches, "b", WatchEvent::Question);
        assert_eq!((fire, ended), (vec![&watches[0]], Vec::<String>::new()));
        // Done ends everything about the thread, both ways.
        let (fire, ended) = fired(&watches, "b", WatchEvent::Done);
        assert_eq!(fire, [&watches[0], &watches[1]]);
        assert_eq!(ended, ["a>b", "a>b:reply", "c>b", "b>d"]);
    }

    #[test]
    fn watches_are_kept_and_only_the_app_sets_them() {
        let store = LinkStore::new(Arc::new(Hub::in_memory().unwrap()));
        store.put(watch("a", "b", &[WatchEvent::Done], false)).unwrap();
        // Watching again replaces it.
        store.put(watch("a", "b", &[WatchEvent::Error], false)).unwrap();
        store.put(watch("a", "b", &[], true)).unwrap();
        let kept = store.all();
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().any(|watch| watch.events == [WatchEvent::Error]));
        store.remove(vec!["a>b:reply".into()]).unwrap();
        assert_eq!(store.all().len(), 1);
        assert!(store.put(watch("a", "a", &[WatchEvent::Done], false)).is_err());
        assert!(store.put(watch("a", "c", &[], false)).is_err());
        let by_agent = store
            .hub
            .apply(&Actor::Agent { thread: "a".into() }, &LinkAction::Put(watch("a", "c", &[WatchEvent::Done], false)));
        assert!(matches!(by_agent, Err(Error::Refused(Refused::NotAllowed(_)))));
    }

    #[test]
    fn the_guard_stops_endless_back_and_forth() {
        let mut guard = Guard::default();
        for n in 0..PAIR_LIMIT {
            guard.admit("a", "b", 100 + i64::try_from(n).unwrap()).unwrap();
        }
        assert!(guard.admit("a", "b", 200).unwrap_err().contains("wait for it to answer"));
        // Others aren't held up, and the pair can go on later.
        guard.admit("b", "a", 200).unwrap();
        guard.admit("a", "b", 100 + PAIR_WINDOW + 10).unwrap();
        let mut busy = Guard::default();
        for n in 0..SENDER_LIMIT {
            busy.admit("a", &format!("t{n}"), 10 * i64::try_from(n).unwrap()).unwrap();
        }
        assert!(busy.admit("a", "z", 500).unwrap_err().contains("ask the user"));
    }
}
