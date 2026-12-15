//! Which repos sync their pull requests from GitHub is the repo's own setting now (a `repo_sync`
//! row per repo, where no row means it syncs), not a list of `owner/name`s kept on the GitHub
//! connection. Each name still in the connection's `scope.repos_off` is looked up among the
//! repos the connection read (name to folder), written as an off row for them and removed from
//! the list. A name the connection can't resolve (it was disconnected, so it knows no repos) stays
//! and is tried again at the next start.

use std::collections::BTreeSet;

use ar_data::data_migrations::{EntityRow, Run, Script};
use ar_data::{Action, Entity as _, Error, Refused, Tx};
use ar_tasks::Connection;
use ar_tasks::connection::RepoSync;
use serde_json::{Value, json};

pub const SCRIPT: Script = Script { name: "2026_12_15_github_repo_sync_per_repo", run };

const OLD: &str = "id = 'github' AND json_type(body, '$.scope.repos_off') = 'array'
    AND json_array_length(body, '$.scope.repos_off') > 0";

/// What a connection's switched-off names come to: the folders they are, the names that
/// resolved and the names left.
fn resolve(body: &Value) -> (Vec<String>, usize, Vec<String>) {
    let names: Vec<String> = body["scope"]["repos_off"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let (mut paths, mut done, mut left) = (Vec::new(), 0, Vec::new());
    for name in names {
        let found: Vec<&str> = body["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|repo| repo["name"].as_str() == Some(name.as_str()))
            .filter_map(|repo| repo["path"].as_str())
            .collect();
        if found.is_empty() {
            left.push(name);
        } else {
            paths.extend(found.into_iter().map(str::to_owned));
            done += 1;
        }
    }
    (paths, done, left)
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let rows = run.read(|read| EntityRow::matching(read, Connection::KIND, OLD, &[]))?;
    let converted: usize = rows.iter().map(|row| resolve(&row.body).1).sum();
    if converted > 0 {
        run.apply(&PerRepo)?;
    }
    Ok(converted)
}

struct PerRepo;

impl Action for PerRepo {
    fn name(&self) -> &'static str {
        "connection.github_repo_sync_per_repo"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let rows = EntityRow::matching(&tx.read(), Connection::KIND, OLD, &[])
            .map_err(|error| Refused::Invalid(error.to_string()))?;
        for mut row in rows {
            let (paths, done, left) = resolve(&row.body);
            if done == 0 {
                continue;
            }
            for path in paths.into_iter().collect::<BTreeSet<_>>() {
                tx.put(&RepoSync { repo: path.into(), github_pulls: false });
            }
            row.body["scope"]["repos_off"] = json!(left);
            row.put(tx, Connection::KIND);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use ar_tasks::connection::repo_sync_off;

    use super::*;

    #[derive(serde::Serialize, serde::Deserialize)]
    #[serde(transparent)]
    struct Old(Value);

    impl ar_data::Entity for Old {
        const KIND: &'static str = Connection::KIND;

        fn id(&self) -> String {
            self.0["id"].as_str().unwrap_or_default().to_owned()
        }
    }

    impl Action for Old {
        fn name(&self) -> &'static str {
            "test.old_github_connection"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(self);
            Ok(())
        }
    }

    fn connection(repos_off: &Value) -> Value {
        json!({
            "id": "github", "host": "github", "on": true,
            "repos": [
                {"path": "/work/one", "name": "o/one", "reachable": true},
                {"path": "/work/two", "name": "o/two", "reachable": true}
            ],
            "scope": {"repos_off": repos_off, "pull_requests": "all_open"}
        })
    }

    #[test]
    fn switched_off_repos_become_their_own_settings_once() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Old(connection(&json!(["o/two", "o/gone"])))).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "a name nothing resolves is left");
        let off = hub.read(repo_sync_off).unwrap();
        assert_eq!(off.into_iter().collect::<Vec<_>>(), [std::path::PathBuf::from("/work/two")]);
        let row = hub.read(|read| EntityRow::matching(read, Connection::KIND, "1", &[])).unwrap();
        assert_eq!(row[0].body["scope"]["repos_off"], json!(["o/gone"]));
        assert_eq!(row[0].body["scope"]["pull_requests"], "all_open", "nothing else changes");
    }

    #[test]
    fn nothing_to_convert_is_left_alone() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Old(connection(&json!([])))).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        assert!(hub.read(repo_sync_off).unwrap().is_empty());
    }
}
