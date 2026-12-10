//! Drops the kinds of work tickets stated for routing, and what routing kept
//! about them: Agent Hub no longer picks an agent, model and effort from a
//! ticket's kind, only the agent of a ticket that names none, and each agent
//! runs its own defaults.
//!
//! - A ticket with a kind whose agent Agent Hub picked (or was still to pick)
//!   leaves its agent to Agent Hub (`any_agent`); one whose agent was given
//!   keeps it as given. `work_kind` and `routed` go.
//! - Its history's "set the kind" entries go, and the entries after them are
//!   numbered again: a task's entries are numbered by count.
//! - The picks learned per kind (`routing_learned`) go.
//! - The record of each ticket's work (`routing_work`) keeps its picks
//!   without their kind and source.
//!
//! It reads raw rows only, so it runs before the scripts that read typed
//! history, which fails on the old field.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use serde_json::Value;

use super::split_task_assignments::{CombinedAssignment, RawEntry};

pub const SCRIPT: Script = Script { name: "2026_12_09_routing_without_kinds", run };

const ROUTED_TASKS: &str =
    "json_extract(body, '$.work_kind') IS NOT NULL OR json_extract(body, '$.routed') IS NOT NULL";
const KIND_ENTRIES: &str =
    "json_extract(body, '$.change.type') = 'set' AND json_extract(body, '$.change.field') = 'work_kind'";
const EVERY: &str = "1 = 1";
const PICKS_WITH_KINDS: &str = "EXISTS (SELECT 1 FROM json_each(body, '$.picks') \
     WHERE json_type(value, '$.kind') IS NOT NULL OR json_type(value, '$.source') IS NOT NULL)";

/// A learned pick of a kind of work, as it was kept.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct Learned(Value);

impl Entity for Learned {
    const KIND: &'static str = "routing_learned";

    fn id(&self) -> String {
        self.0["kind"].as_str().unwrap_or_default().to_owned()
    }
}

/// The record of a ticket's work, as it is.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct RawWork(Value);

impl Entity for RawWork {
    const KIND: &'static str = "routing_work";

    fn id(&self) -> String {
        format!("{}.{:08}", self.0["task"].as_str().unwrap_or_default(), self.0["cycle"].as_u64().unwrap_or_default())
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let found = run.read(|read| {
        Ok(read.count_where::<CombinedAssignment>(ROUTED_TASKS, &[])?
            + read.count_where::<RawEntry>(KIND_ENTRIES, &[])?
            + read.count_where::<Learned>(EVERY, &[])?
            + read.count_where::<RawWork>(PICKS_WITH_KINDS, &[])?)
    })?;
    if found > 0 {
        run.apply(&DropKinds)?;
    }
    Ok(found)
}

#[derive(Debug)]
struct DropKinds;

impl Action for DropKinds {
    fn name(&self) -> &'static str {
        "task.drop_kinds_of_work"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut row in tx.read().filter::<CombinedAssignment>(ROUTED_TASKS, &[]).map_err(invalid)? {
            let task = row.0.as_object_mut().ok_or_else(|| Refused::Invalid("A task isn't an object".into()))?;
            let kind = task.remove("work_kind").filter(|kind| !kind.is_null());
            let routed = task.remove("routed");
            let picked = matches!(routed.as_ref().and_then(Value::as_str), Some("preset" | "fallback" | "exploration"));
            let agent = task.get("agent").is_some_and(|agent| !agent.is_null());
            if kind.is_some() && (picked || !agent) {
                task.insert("any_agent".into(), Value::Bool(true));
            }
            tx.put(&row);
        }
        let mut tickets: Vec<String> = tx
            .read()
            .filter::<RawEntry>(KIND_ENTRIES, &[])
            .map_err(invalid)?
            .into_iter()
            .filter_map(|row| row.0["task"].as_str().map(str::to_owned))
            .collect();
        tickets.dedup();
        for ticket in tickets {
            let entries =
                tx.read().filter::<RawEntry>("json_extract(body, '$.task') = ?2", &[&ticket]).map_err(invalid)?;
            for entry in &entries {
                tx.delete::<RawEntry>(&entry.id());
            }
            let kept = entries
                .into_iter()
                .filter(|entry| !(entry.0["change"]["type"] == "set" && entry.0["change"]["field"] == "work_kind"));
            for (n, mut entry) in (1u64..).zip(kept) {
                entry.0["n"] = n.into();
                tx.put(&entry);
            }
        }
        for learned in tx.read().filter::<Learned>(EVERY, &[]).map_err(invalid)? {
            tx.delete::<Learned>(&learned.id());
        }
        for mut work in tx.read().filter::<RawWork>(PICKS_WITH_KINDS, &[]).map_err(invalid)? {
            for pick in work.0["picks"].as_array_mut().into_iter().flatten() {
                if let Some(pick) = pick.as_object_mut() {
                    pick.remove("kind");
                    pick.remove("source");
                }
            }
            tx.put(&work);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_agents::AgentKind;
    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::{history, load};
    use ar_tasks::history::Change;
    use ar_tasks::{AgentSpec, TaskId};

    use super::*;
    use crate::migrations::run_one;

    /// Tickets, history and routing records as kind-based routing kept them.
    #[derive(Debug)]
    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_routing_without_kinds"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            let sol = json!({"kind": "codex", "model": "gpt-6.2-sol", "effort": "medium"});
            let fable = json!({"kind": "claude", "model": "fable", "effort": "medium"});
            for (id, kind, agent, routed) in [
                ("t1", Some("small_fix"), Some(sol), Some("preset")),
                ("t2", Some("design"), Some(fable.clone()), Some("override")),
                ("t3", Some("feature"), None, None),
                ("t4", None, Some(fable), None),
            ] {
                let mut task = json!({
                    "id": id, "title": id, "status": "to_do", "created_by": {"type": "operator"},
                    "assignee": {"type": "bot", "id": "hubie"}, "created": 1, "updated": 2,
                });
                for (field, value) in
                    [("work_kind", kind.map(Value::from)), ("agent", agent), ("routed", routed.map(Value::from))]
                {
                    if let Some(value) = value {
                        task[field] = value;
                    }
                }
                tx.put(&CombinedAssignment(task));
            }
            let entry = |n: u64, change: Value| {
                RawEntry(
                    json!({"task": "t1", "n": n, "at": n, "actor": {"type": "bot", "id": "hubie"}, "change": change}),
                )
            };
            tx.put(&entry(1, json!({"type": "created"})));
            tx.put(&entry(2, json!({"type": "set", "field": "work_kind", "from": null, "to": "small_fix"})));
            tx.put(&entry(3, json!({"type": "status", "from": "backlog", "to": "to_do"})));
            tx.put(&Learned(json!({"kind": "small_fix", "since": 0, "changed_at": 5})));
            tx.put(&RawWork(json!({
                "task": "t1", "cycle": 1, "turns": 1, "review_rounds": 0, "review": null,
                "changes_requested": false, "agent_swapped": false, "outcome": null,
                "picks": [{
                    "kind": "small_fix", "agent": "codex", "model": "gpt-6.2-sol", "effort": "medium",
                    "source": "preset", "thread": {"project": "/p", "id": "w1"}, "at": 3,
                    "usage": {"tokens": 10}, "usage_limit_pauses": 0,
                }],
            })));
            Ok(())
        }
    }

    #[test]
    fn tickets_with_a_kind_leave_their_agent_to_agent_hub_unless_it_was_given_once() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &Before).unwrap();
        // Three tickets, one history entry, one learned pick and one work record.
        assert_eq!(run_one(&hub, SCRIPT), 6);
        assert_eq!(run_one(&hub, SCRIPT), 0);

        let tasks = hub.read(load).unwrap();
        let task = |id| tasks.get(TaskId(id)).unwrap();
        let sol =
            AgentSpec { kind: AgentKind::Codex, model: Some("gpt-6.2-sol".into()), effort: Some("medium".into()) };
        let fable = AgentSpec { kind: AgentKind::Claude, model: Some("fable".into()), effort: Some("medium".into()) };
        // Picked by Agent Hub: it picks again, the last pick kept until then.
        assert_eq!(task(1).agent, Some(sol));
        // Given: kept as given.
        assert_eq!(task(2).agent, Some(fable.clone()));
        // Still to be picked.
        assert!(task(3).agent.is_none());
        // No kind: as it was.
        assert_eq!(task(4).agent, Some(fable));
        let raw = hub.read(|read| read.filter::<CombinedAssignment>(EVERY, &[])).unwrap();
        for (row, any) in raw.iter().zip([true, false, true, false]) {
            assert_eq!(row.0["any_agent"].as_bool().unwrap_or_default(), any);
        }
        assert!(raw.iter().all(|row| row.0.get("work_kind").is_none() && row.0.get("routed").is_none()));

        // The history reads, numbered without a gap.
        let entries = hub.read(|read| history(read, TaskId(1))).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].change, Change::Created);
        assert!(matches!(entries[1].change, Change::Status { .. }));
        let numbers: Vec<_> = hub
            .read(|read| read.filter::<RawEntry>(EVERY, &[]))
            .unwrap()
            .iter()
            .map(|row| row.0["n"].clone())
            .collect();
        assert_eq!(numbers, [json!(1), json!(2)]);

        assert_eq!(hub.read(|read| read.count_where::<Learned>(EVERY, &[])).unwrap(), 0);
        let work = hub.read(|read| ar_tasks::routing_history::for_task(read, TaskId(1))).unwrap();
        assert_eq!(work[0].picks[0].route.agent, AgentKind::Codex);
        assert_eq!(work[0].picks[0].usage.tokens, Some(10));
        let raw = hub.read(|read| read.filter::<RawWork>(EVERY, &[])).unwrap();
        assert!(raw[0].0["picks"][0].get("kind").is_none() && raw[0].0["picks"][0].get("source").is_none());
    }
}
