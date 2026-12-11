//! A ticket's link to another tracker (`external`: source, id, url) becomes its
//! `remote`, so the domain code reads only that. Nothing set `external`, so this
//! matches no row today; it's here so none is left behind. A source that isn't a
//! host the app knows (`linear`, `github`) is dropped: it names nothing to sync.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use serde_json::{Value, json};

use super::split_task_assignments::CombinedAssignment;

pub const SCRIPT: Script = Script { name: "2026_12_11_task_external_as_remote", run };

const OLD: &str = "json_extract(body, '$.external') IS NOT NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<CombinedAssignment>(OLD, &[]))?;
    if count > 0 {
        run.apply(&ExternalAsRemote)?;
    }
    Ok(count)
}

/// `external` as the remote it is, if its source is a known host.
fn remote_of(external: &Value) -> Option<Value> {
    let source = external["source"].as_str()?;
    if !matches!(source, "linear" | "github") {
        return None;
    }
    let mut remote = json!({"host": source, "connection": source});
    if let Some(id) = external["id"].as_str() {
        remote["id"] = json!(id);
    }
    if let Some(url) = external["url"].as_str() {
        remote["url"] = json!(url);
    }
    Some(remote)
}

struct ExternalAsRemote;

impl Action for ExternalAsRemote {
    fn name(&self) -> &'static str {
        "task.external_as_remote"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let old = tx.read().filter::<CombinedAssignment>(OLD, &[]).map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut ticket in old {
            if let Some(object) = ticket.0.as_object_mut()
                && let Some(external) = object.remove("external")
                && object.get("remote").is_none()
                && let Some(remote) = remote_of(&external)
            {
                object.insert("remote".into(), remote);
            }
            tx.put(&ticket);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_data::{Actor, Hub};

    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_task_external_as_remote"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            let ticket = |id: &str, extra: Value| {
                let mut body = json!({
                    "id": id, "title": "Ticket", "created_by": {"type": "operator"}, "created": 1, "updated": 2
                });
                body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                CombinedAssignment(body)
            };
            tx.put(&ticket(
                "t1",
                json!({"external": {"source": "linear", "id": "abc", "url": "https://linear.app/x"}}),
            ));
            tx.put(&ticket("t2", json!({"external": {"source": "jira", "id": "J-1"}})));
            tx.put(&ticket("t3", json!({})));
            Ok(())
        }
    }

    #[test]
    fn moves_external_into_remote_once_and_leaves_local_tickets_alone() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 2);
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 0);
        hub.read(|read| {
            let rows = read.all::<CombinedAssignment>()?;
            assert_eq!(
                rows[0].0["remote"],
                json!({"host": "linear", "connection": "linear", "id": "abc", "url": "https://linear.app/x"})
            );
            assert!(rows[0].0.get("external").is_none());
            assert!(rows[1].0.get("remote").is_none() && rows[1].0.get("external").is_none(), "an unknown source");
            assert!(rows[2].0.get("remote").is_none());
            // They still load as tickets.
            read.all::<ar_tasks::Task>()?;
            Ok(())
        })
        .unwrap();
    }
}
