//! Maps a Linear team's Planning state to the status Planning. Until now a started state named
//! "Planning" meant In development, and a team's maps keep what they mapped (so a state named
//! for planning wouldn't change by itself), while Planning is sent as that state, or as the
//! team's first started state when it has none. The tickets Linear has in such a state move from
//! In development to Planning too: a pull keeps a ticket's status while its state is unchanged.
//! Reads the connections and tickets as stored now, so it needs nothing before it.

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_tasks::{LearnPlanning, unmapped_planning};

pub const SCRIPT: Script = Script { name: "2026_12_14_linear_planning_state", run };

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    // A handful of rows at most: one per host.
    let count = run.read(|read| Ok(unmapped_planning(read)?.len()))?;
    if count > 0 {
        run.apply(&LearnPlanning)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use ar_tasks::connection::{StateMap, WorkflowState};
    use ar_tasks::model::Status;
    use ar_tasks::remote::Host;
    use ar_tasks::{Connection, TaskId};
    use serde_json::json;

    use super::*;
    use crate::migrations::run_one;
    use crate::migrations::split_task_assignments::CombinedAssignment;

    fn state(id: &str, name: &str, kind: &str) -> WorkflowState {
        WorkflowState { id: id.into(), name: name.into(), kind: kind.into(), color: None }
    }

    #[derive(Debug)]
    struct Before;

    impl ar_data::Action for Before {
        fn name(&self) -> &'static str {
            "test.before_linear_planning_state"
        }

        fn apply(&self, tx: &mut ar_data::Tx<'_>) -> Result<(), ar_data::Refused> {
            // A team as it was kept: its Planning state meant In development, and was what
            // In development was sent as.
            let mut connection = Connection::new(Host::Linear);
            let mut map = StateMap {
                states: vec![
                    state("todo", "Todo", "unstarted"),
                    state("plan", "Planning", "started"),
                    state("doing", "In Progress", "started"),
                ],
                ..StateMap::default()
            };
            map.into.insert("todo".into(), Status::ToDo);
            map.into.insert("plan".into(), Status::InDevelopment);
            map.into.insert("doing".into(), Status::InDevelopment);
            map.out = vec![(Status::ToDo, "todo".into()), (Status::InDevelopment, "plan".into())];
            connection.states.insert("team".into(), map);
            tx.put(&connection);
            for (n, remote) in [(1, "plan"), (2, "doing")] {
                tx.put(&CombinedAssignment(json!({
                    "id": format!("t{n}"), "title": "t", "status": "in_development",
                    "created_by": {"type": "operator"}, "created": 1, "updated": 2, "documents": [],
                    "remote_state": {"id": remote, "name": remote},
                })));
            }
            Ok(())
        }
    }

    #[test]
    fn a_planning_state_maps_to_planning_once_and_moves_its_tickets() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 1);
        assert_eq!(run_one(&hub, SCRIPT), 0);
        hub.read(|read| {
            let connection = ar_tasks::connection::connection(read, Host::Linear)?.unwrap();
            let map = &connection.states["team"];
            assert_eq!(map.into["plan"], Status::Planning);
            assert_eq!(map.into["doing"], Status::InDevelopment);
            let sent = |status: Status| map.out.iter().find(|(has, _)| *has == status).map(|(_, id)| id.as_str());
            assert_eq!((sent(Status::Planning), sent(Status::InDevelopment)), (Some("plan"), Some("doing")));
            let tasks = ar_tasks::data::load(read)?;
            assert_eq!(tasks.get(TaskId(1)).unwrap().status, Status::Planning);
            assert_eq!(tasks.get(TaskId(2)).unwrap().status, Status::InDevelopment);
            Ok(())
        })
        .unwrap();
    }

    /// Stores a connection as it is.
    #[derive(Debug)]
    struct Keep(Connection);

    impl ar_data::Action for Keep {
        fn name(&self) -> &'static str {
            "test.keep_connection"
        }

        fn apply(&self, tx: &mut ar_data::Tx<'_>) -> Result<(), ar_data::Refused> {
            tx.put(&self.0);
            Ok(())
        }
    }

    #[test]
    fn a_team_that_already_sends_planning_somewhere_is_left_as_it_is() {
        let hub = Hub::in_memory().unwrap();
        let mut connection = Connection::new(Host::Linear);
        connection.states.insert(
            "team".into(),
            StateMap::build(vec![state("todo", "Todo", "unstarted"), state("doing", "In Progress", "started")]),
        );
        hub.apply(&Actor::App, &Keep(connection)).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 0);
    }
}
