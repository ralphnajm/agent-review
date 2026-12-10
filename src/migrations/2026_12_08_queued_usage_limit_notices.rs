//! Waiting usage-limit notices used to be stored as ready-to-send text.
//! Recover their source threads so delivery can recheck the pause, and
//! discard old notices that no longer describe a pause.

use ar_agents::delivery::{Origin, PauseNotice, Queued};
use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Reader, Refused, Tx};
use ar_store::thread_data::{StoredQueue, StoredThread};

pub const SCRIPT: Script = Script { name: "2026_12_08_queued_usage_limit_notices", run };

const OLD_TASK_HINT: &str = "continue it with an agent that has room: thread_continue_with, giving thread \"";
const OLD_WATCH_HINT: &str =
    "thread_continue_with carries it on now with an agent that has room (usage_status shows which).";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let rows = run.read(|read| {
        let candidates = read.filter::<StoredQueue>(
            "body LIKE '%usage limit is reached.%' AND body LIKE '%thread_continue_with%'",
            &[],
        )?;
        let mut changed = Vec::new();
        for mut queue in candidates {
            let mut items = Vec::new();
            for message in &queue.items {
                items.extend(convert(message, read)?);
            }
            if items != queue.items {
                queue.items = items;
                changed.push(queue);
            }
        }
        Ok(changed)
    })?;
    let count = rows.len();
    if count > 0 {
        run.apply(&SaveQueues(rows))?;
    }
    Ok(count)
}

#[derive(Debug)]
struct SaveQueues(Vec<StoredQueue>);

impl Action for SaveQueues {
    fn name(&self) -> &'static str {
        "thread.convert_queued_usage_limit_notices"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for queue in &self.0 {
            if queue.items.is_empty() {
                tx.delete::<StoredQueue>(&queue.thread);
            } else {
                tx.put(queue);
            }
        }
        Ok(())
    }
}

fn convert(message: &Queued, read: &Reader<'_>) -> Result<Vec<Queued>, Error> {
    if !message.pauses.is_empty() || !message.attachments.is_empty() || !message.images.is_empty() {
        return Ok(vec![message.clone()]);
    }
    let mut ordinary = message.clone();
    let mut pauses = Vec::new();
    if message.origin == Origin::Task
        && message.text == message.cards.iter().map(|card| card.text.as_str()).collect::<Vec<_>>().join("\n\n")
    {
        ordinary.cards.clear();
        for card in &message.cards {
            let parsed = card.text.split_once(OLD_TASK_HINT).and_then(|(heading, hint)| {
                let (thread, _) = hint.split_once("\" and the agent (usage_status shows which has room).")?;
                let (label, usage) = heading.split_once(" is paused: ")?;
                let (agent, when) = usage.split_once("'s usage limit is reached. It goes on by itself ")?;
                Some((thread, label, agent, when.strip_suffix("; to go on sooner, ")?))
            });
            let Some((thread, label, agent, when)) = parsed else {
                ordinary.cards.push(card.clone());
                continue;
            };
            if let Some(record) = read.get::<StoredThread>(thread)?
                && record.meta.agent.name() == agent
                && let Some(pause) = record.meta.paused
            {
                let reset = pause
                    .until
                    .and_then(|until| jiff::Timestamp::from_second(until).ok())
                    .map_or_else(|| "when it resets".to_owned(), |until| format!("at {until}"));
                if reset == when {
                    pauses.push(PauseNotice {
                        origin: message.origin,
                        thread: thread.to_owned(),
                        since: pause.since,
                        label: label.to_owned(),
                        card: card.clone(),
                        offer: None,
                    });
                }
            }
        }
        ordinary.text = ordinary.cards.iter().map(|card| card.text.as_str()).collect::<Vec<_>>().join("\n\n");
    } else if message.origin == Origin::Thread
        && let [card] = message.cards.as_slice()
        && message.text.ends_with(OLD_WATCH_HINT)
        && let Some((label, _)) = message
            .text
            .split_once(" is paused: its agent's usage limit is reached. It goes on by itself when the limit resets; ")
        && let Some(thread) = label.strip_prefix("thread ").and_then(|name| name.split_whitespace().next())
    {
        if let Some(record) = read.get::<StoredThread>(thread)?
            && let Some(pause) = record.meta.paused
        {
            pauses.push(PauseNotice {
                origin: message.origin,
                thread: thread.to_owned(),
                since: pause.since,
                label: label.to_owned(),
                card: card.clone(),
                offer: None,
            });
        }
        ordinary.text.clear();
        ordinary.cards.clear();
    } else {
        return Ok(vec![message.clone()]);
    }

    let mut items = Vec::new();
    if !ordinary.text.is_empty() || !ordinary.cards.is_empty() {
        items.push(ordinary);
    }
    if !pauses.is_empty() {
        items.push(Queued {
            id: if items.is_empty() { message.id.clone() } else { format!("{}-pauses", message.id) },
            text: String::new(),
            cards: Vec::new(),
            pauses,
            ..message.clone()
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use ar_agents::{AgentKind, delivery::MessageCard};
    use ar_data::{Actor, Hub};
    use ar_store::threads::{Pause, ThreadMeta};

    use super::*;

    #[derive(Debug)]
    struct LegacyQueue;

    impl Action for LegacyQueue {
        fn name(&self) -> &'static str {
            "test.legacy_pause_queue"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for id in ["a", "b"] {
                let mut meta: ThreadMeta = serde_json::from_value(serde_json::json!({
                    "id": id, "agent": AgentKind::Codex, "title": id, "created": 1, "updated": 2,
                }))
                .unwrap();
                meta.paused = (id == "a").then_some(Pause::limit(2, None, true));
                tx.put(&StoredThread { project_key: "project".into(), meta });
            }
            let card = |text| MessageCard { title: String::new(), text, source: None };
            let old = |label, id| {
                card(format!(
                    "{label} is paused: Codex's usage limit is reached. It goes on by itself when it resets; to go on sooner, \
                 {OLD_TASK_HINT}{id}\" and the agent (usage_status shows which has room). It carries on in the same \
                 thread and folder, and the task's agent follows."
                ))
            };
            let cards = vec![old("t1", "a"), card("t3 is in review".into()), old("t2", "b")];
            let message = Queued {
                id: "batch".into(),
                text: cards.iter().map(|card| card.text.as_str()).collect::<Vec<_>>().join("\n\n"),
                attachments: Vec::new(),
                images: Vec::new(),
                origin: Origin::Task,
                cards,
                pauses: Vec::new(),
            };
            tx.put(&StoredQueue {
                project_key: "project".into(),
                thread: "bot".into(),
                items: vec![message],
                held: true,
                notices: None,
            });
            Ok(())
        }
    }

    #[test]
    fn old_batches_keep_ordinary_messages_and_only_the_pauses_that_still_hold() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &LegacyQueue).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let queue = hub.read(|read| read.get::<StoredQueue>("bot")).unwrap().unwrap();
        assert!(queue.held);
        let [ordinary, batch] = queue.items.as_slice() else { panic!("{queue:?}") };
        assert_eq!(ordinary.text, "t3 is in review");
        assert_eq!(batch.text, "");
        assert_eq!(batch.pauses.len(), 1);
        assert_eq!((&*batch.pauses[0].thread, batch.pauses[0].since, &*batch.pauses[0].label), ("a", 2, "t1"));
    }
}
