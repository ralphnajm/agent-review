//! Replace automatic vendor picks with the default assignment. Release
//! synthetic startup waits so the queued ticket can start on its assigned
//! agent or the default. Keep pauses placed by a person or bot. A ticket
//! with an executing thread keeps that thread's agent, as a pick is only
//! replaced for work that hasn't started.

use ar_data::data_migrations::{Run, Script};
use ar_data::usage::AgentUsage;
use ar_data::{Action, Error, Refused, Tx};
use ar_store::thread_data::{StoredThread, ThreadAction};
use ar_store::threads::ThreadState;
use ar_tasks::Task;

use super::split_task_assignments::CombinedAssignment;

pub const SCRIPT: Script = Script { name: "2026_12_10_tasks_use_default_agent", run };

const PICKS: &str = "json_type(body, '$.any_agent') IS NOT NULL OR json_type(body, '$.picked_because') IS NOT NULL";
const WAITS: &str = "json_extract(body, '$.paused.routed') = 1";
const COOLDOWNS: &str = "json_type(body, '$.cooldown_until') IS NOT NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| {
        Ok(read.count_where::<CombinedAssignment>(PICKS, &[])?
            + read.count_where::<StoredThread>(WAITS, &[])?
            + read.count_where::<AgentUsage>(COOLDOWNS, &[])?)
    })?;
    if count > 0 {
        run.apply(&UseDefaultAgent)?;
    }
    Ok(count)
}

#[derive(Debug)]
struct UseDefaultAgent;

impl Action for UseDefaultAgent {
    fn name(&self) -> &'static str {
        "task.use_default_agent"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut row in tx.read().filter::<CombinedAssignment>(PICKS, &[]).map_err(invalid)? {
            let task = row.0.as_object_mut().ok_or_else(|| Refused::Invalid("A task isn't an object".into()))?;
            if task.remove("any_agent").and_then(|any| any.as_bool()) == Some(true) {
                // A ticket with an executing thread keeps that thread's agent; the rest get the default.
                let thread = task
                    .get("threads")
                    .and_then(|threads| threads["executing"]["id"].as_str())
                    .and_then(|id| tx.read().get::<StoredThread>(id).ok().flatten());
                match thread {
                    Some(thread) => {
                        let meta = &thread.meta;
                        task.insert(
                            "agent".into(),
                            serde_json::json!({"kind": meta.agent, "model": meta.model, "effort": meta.effort}),
                        );
                    }
                    None if task.get("threads").is_some_and(|threads| !threads["executing"].is_null()) => {}
                    None => {
                        task.remove("agent");
                    }
                }
            }
            task.remove("picked_because");
            tx.put(&row);
        }
        let default = ar_data::settings::read(&tx.read()).map_err(invalid)?.default_agent();
        for mut row in tx.read().filter::<StoredThread>(WAITS, &[]).map_err(invalid)? {
            let meta = &mut row.meta;
            if meta.state == ThreadState::Paused && meta.session_id.is_none() {
                let tasks = tx
                    .read()
                    .filter::<Task>("json_extract(body, '$.threads.executing.id') = ?2", &[&meta.id])
                    .map_err(invalid)?;
                if let Some(mut task) = tasks.into_iter().find(Task::is_open) {
                    let spec = task.agent_for_start(default);
                    meta.agent = spec.kind;
                    meta.model = crate::agents::ticket_model(&spec, task.strongest);
                    meta.effort.clone_from(&spec.effort);
                    if task.agent.is_none() {
                        task.agent = Some(spec);
                        tx.put(&task);
                    }
                }
            }
            if meta.paused.as_ref().is_some_and(ar_store::threads::Pause::is_limit) {
                meta.paused = None;
                if meta.state == ThreadState::Paused {
                    meta.state = ThreadState::Idle;
                    ThreadAction::Release { thread: meta.id.clone() }.apply(tx)?;
                }
            }
            tx.put(&row);
        }
        for usage in tx.read().filter::<AgentUsage>(COOLDOWNS, &[]).map_err(invalid)? {
            tx.put(&usage);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_agents::AgentKind;
    use ar_data::{Actor, Entity, Hub};
    use ar_store::thread_data::StoredQueue;
    use ar_tasks::TaskId;

    use super::*;
    use crate::migrations::run_one;

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct OldThread(serde_json::Value);

    impl Entity for OldThread {
        const KIND: &'static str = StoredThread::KIND;

        fn id(&self) -> String {
            self.0["id"].as_str().unwrap().into()
        }
    }

    #[derive(Debug)]
    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_tasks_use_default_agent"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for (id, any, thread) in [("t1", true, "waiting"), ("t2", false, "held"), ("t3", true, "started")] {
                // A ticket keeps its thread's agent, whatever the pick said.
                let kind = if thread == "waiting" { "claude" } else { "codex" };
                tx.put(&CombinedAssignment(json!({
                    "id": id, "title": id, "status": "in_development", "created_by": {"type": "operator"},
                    "assignee": {"type": "bot", "id": "hubie"}, "created": 1, "updated": 2,
                    "agent": {"kind": "codex"}, "any_agent": any, "picked_because": "old reason",
                    "threads": {"executing": {"project": "/repo", "id": thread}},
                })));
                let mut pause = json!({"since": 42, "until": 1234, "interrupted": false});
                if thread != "started" {
                    pause["routed"] = json!(true);
                }
                if thread == "held" {
                    pause["by"] = json!({"name": "Hubie"});
                }
                tx.put(&OldThread(json!({
                    "id": thread, "project_key": "/repo", "agent": kind, "title": thread,
                    "created": 1, "updated": 42, "state": "paused", "paused": pause,
                })));
                tx.put(&StoredQueue { thread: thread.to_owned(), held: true, ..StoredQueue::default() });
            }
            // Picked, with no thread yet: it gets the default.
            tx.put(&CombinedAssignment(json!({
                "id": "t4", "title": "t4", "status": "to_do", "created_by": {"type": "operator"},
                "assignee": {"type": "bot", "id": "hubie"}, "created": 1, "updated": 2,
                "agent": {"kind": "codex"}, "any_agent": true,
            })));
            Ok(())
        }
    }

    #[test]
    fn old_picks_use_the_default_and_only_synthetic_pauses_release_the_queue() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 6);
        assert_eq!(run_one(&hub, SCRIPT), 0);

        let tasks = hub.read(ar_tasks::data::load).unwrap();
        // Tickets with an executing thread keep that thread's agent; one without gets the default.
        assert_eq!(tasks.get(TaskId(1)).unwrap().agent.as_ref().unwrap().kind, AgentKind::Claude);
        assert_eq!(tasks.get(TaskId(3)).unwrap().agent.as_ref().unwrap().kind, AgentKind::Codex);
        assert!(tasks.get(TaskId(4)).unwrap().agent.is_none());
        assert_eq!(tasks.get(TaskId(2)).unwrap().agent.as_ref().unwrap().kind, AgentKind::Codex);
        for (id, agent, paused) in [
            ("waiting", AgentKind::Claude, false),
            ("held", AgentKind::Codex, true),
            ("started", AgentKind::Codex, true),
        ] {
            let thread = hub.read(|read| read.get::<StoredThread>(id)).unwrap().unwrap().meta;
            assert_eq!(thread.agent, agent);
            assert_eq!(thread.paused.is_some(), paused);
            assert_eq!(hub.read(|read| ar_store::thread_data::queue(read, id)).unwrap().held, paused);
        }
    }
}
