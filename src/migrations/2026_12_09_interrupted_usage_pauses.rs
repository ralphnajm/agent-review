//! Record that older usage pauses cut off a turn. New pauses also record
//! when no turn was running, so an idle thread can clear its pause quietly.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use ar_store::thread_data::StoredThread;

pub const SCRIPT: Script = Script { name: "2026_12_09_interrupted_usage_pauses", run };

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let rows = run.read(|read| {
        read.filter::<StoredThread>(
            "json_type(body, '$.paused') = 'object' AND json_type(body, '$.paused.interrupted') IS NULL",
            &[],
        )
    })?;
    let count = rows.len();
    if count > 0 {
        run.apply(&SavePauses(rows))?;
    }
    Ok(count)
}

#[derive(Debug)]
struct SavePauses(Vec<StoredThread>);

impl Action for SavePauses {
    fn name(&self) -> &'static str {
        "thread.record_interrupted_usage_pauses"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for row in &self.0 {
            tx.put(row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_data::{Actor, Entity, Hub};
    use serde_json::{Value, json};

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct OldThread(Value);

    impl Entity for OldThread {
        const KIND: &'static str = StoredThread::KIND;

        fn id(&self) -> String {
            self.0["id"].as_str().unwrap().into()
        }
    }

    impl Action for OldThread {
        fn name(&self) -> &'static str {
            "test.old_thread"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(self);
            Ok(())
        }
    }

    #[test]
    fn records_old_pauses_once_and_preserves_idle_pauses() {
        let hub = Hub::in_memory().unwrap();
        for (id, pause) in [("old", json!({"since": 42})), ("idle", json!({"since": 43, "interrupted": false}))] {
            let row = OldThread(json!({
                "id": id, "project_key": "/repo", "agent": "claude", "title": id,
                "created": 1, "updated": 42, "state": "paused", "paused": pause,
            }));
            hub.apply(&Actor::App, &row).unwrap();
        }
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        for (id, interrupted) in [("old", true), ("idle", false)] {
            let row = hub.read(|read| read.get::<OldThread>(id)).unwrap().unwrap();
            assert_eq!(row.0["paused"]["interrupted"], interrupted);
        }
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
    }
}
