//! Threads kept a review state of their own (`needs_review`) while a review
//! their agent asked for waited on its reviewer. A thread's state is only
//! what its agent is doing now, and the review has its own state, so those
//! threads load as idle: the agent had ended its turn.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_store::thread_data::StoredThread;

pub const SCRIPT: Script = Script { name: "2026_12_08_threads_without_review_state", run };

/// A thread row read in full, so its other fields survive.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct ThreadRow(serde_json::Value);

impl Entity for ThreadRow {
    const KIND: &'static str = StoredThread::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

/// The thread rows in the old shape: a scan of the threads.
const IN_REVIEW: &str = "json_extract(body, '$.state') = 'needs_review'";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| read.count_where::<ThreadRow>(IN_REVIEW, &[]))?;
    if old > 0 {
        run.apply(&MakeIdle)?;
    }
    Ok(old)
}

#[derive(Debug)]
struct MakeIdle;

impl Action for MakeIdle {
    fn name(&self) -> &'static str {
        "thread.drop_review_state"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let rows = tx.read().filter::<ThreadRow>(IN_REVIEW, &[]).map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut row in rows {
            row.0["state"] = "idle".into();
            tx.put(&row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_data::{Actor, Hub};
    use ar_store::threads::ThreadState;

    use super::*;

    #[test]
    fn threads_in_review_load_as_idle_once_and_keep_the_rest() {
        #[derive(Debug)]
        struct BeforeReviewStateWent;

        impl Action for BeforeReviewStateWent {
            fn name(&self) -> &'static str {
                "test.before_review_state_went"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                for (id, state) in [("asked", "needs_review"), ("working", "running"), ("finished", "done")] {
                    tx.put(&ThreadRow(json!({
                        "project_key": "k", "id": id, "agent": "claude", "title": format!("Thread {id}"),
                        "created": 1, "updated": 2, "state": state, "branch": "fix"
                    })));
                }
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &BeforeReviewStateWent).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let threads = hub.read(ar_store::thread_data::all).unwrap();
        let state = |id: &str| threads.iter().find(|thread| thread.meta.id == id).unwrap().meta.state;
        assert_eq!(
            (state("asked"), state("working"), state("finished")),
            (ThreadState::Idle, ThreadState::Running, ThreadState::Done)
        );
        let asked = &threads.iter().find(|thread| thread.meta.id == "asked").unwrap().meta;
        assert_eq!((asked.title.as_str(), asked.branch.as_deref(), asked.updated), ("Thread asked", Some("fix"), 2));
    }
}
