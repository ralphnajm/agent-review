//! Linear: the calls to its GraphQL API, and the connector. For now the
//! connector only checks the connection: it reads who the API key is and the
//! workspace's teams, and records them (`ConnectionAction`). The issues come
//! later.

use std::sync::Arc;
use std::time::Duration;

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::{Action, Effect};
use ar_http::{Http, Request, Response};
use ar_tasks::connection::Team;
use ar_tasks::{Account, ConnectionAction, Host};
use serde_json::{Value, json};

const API: &str = "https://api.linear.app/graphql";
const VIEWER_AND_TEAMS: &str =
    "query { viewer { id name displayName email url } teams(first: 250) { nodes { id key name } } }";
/// How often the key is checked again while connected.
const CHECK_EVERY: Duration = Duration::from_mins(15);

/// Who an API key is, and what its workspace has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub viewer: Account,
    pub teams: Vec<Team>,
}

/// Why Linear's answer isn't a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Linear refused the key; the reason is safe to show.
    Rejected(String),
    Unreachable(ar_http::Error),
}

/// Reads the workspace `key` is for.
pub fn workspace(http: &Http, key: &str) -> Result<Workspace, Failure> {
    // A personal API key goes as it is, without "Bearer".
    let request = Request::post_json(API, &json!({ "query": VIEWER_AND_TEAMS })).authorization(key);
    let response = http.send(&request).map_err(Failure::Unreachable)?;
    parse(&response, key)
}

fn parse(response: &Response, key: &str) -> Result<Workspace, Failure> {
    let data = response.json().ok().map(|json| json["data"].clone());
    let viewer = data.as_ref().map(|data| &data["viewer"]).filter(|viewer| viewer["id"].is_string());
    let Some(viewer) = viewer.filter(|_| response.ok()) else {
        // Linear answers a bad key with 400 or 401 and an error in the body.
        let refused = response.unauthorized() || response.status == 400;
        let reason = response.reason(key);
        return Err(if refused {
            Failure::Rejected(format!("Linear didn't accept this key: {reason}"))
        } else {
            Failure::Unreachable(ar_http::Error::Failed(format!("Linear answered: {reason}")))
        });
    };
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let account = Account {
        id: text(&viewer["id"]).unwrap_or_default(),
        login: text(&viewer["displayName"]).or_else(|| text(&viewer["name"])),
        url: text(&viewer["url"]),
    };
    let teams = data.as_ref().and_then(|data| data["teams"]["nodes"].as_array()).map_or_else(Vec::new, |nodes| {
        nodes
            .iter()
            .filter_map(|team| {
                Some(Team { id: text(&team["id"])?, key: text(&team["key"])?, name: text(&team["name"])? })
            })
            .collect()
    });
    Ok(Workspace { viewer: account, teams })
}

/// Where the connector gets the API key: the app's, from its keyring.
pub type Key = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Linear as a connector of the sync engine, named as its connection.
pub struct LinearConnector {
    key: Key,
    http: Http,
}

impl std::fmt::Debug for LinearConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinearConnector").finish_non_exhaustive()
    }
}

impl LinearConnector {
    pub fn new(key: Key) -> Self {
        Self { key, http: Http::system() }
    }

    #[must_use]
    pub fn with_http(mut self, http: Http) -> Self {
        self.http = http;
        self
    }
}

impl Connector for LinearConnector {
    fn name(&self) -> &str {
        Host::Linear.key()
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(CHECK_EVERY),
            triggers: vec![
                Trigger::Action("connection.token_saved"),
                Trigger::Action("connection.sync_now"),
                Trigger::Action("connection.disconnect"),
            ],
            ..Schedule::default()
        }
    }

    /// Without a key there's nothing to ask Linear.
    fn status(&self) -> ConnectorStatus {
        if (self.key)().is_some() { ConnectorStatus::Synced { at: 0 } } else { ConnectorStatus::NeedsSignIn }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let Some(key) = (self.key)() else { return Err(SyncError::NeedsSignIn) };
        let host = Host::Linear;
        match workspace(&self.http, &key) {
            Ok(Workspace { viewer, teams }) => Ok(vec![Box::new(ConnectionAction::Verified {
                host,
                viewer,
                teams,
                repos: Vec::new(),
                from_cli: false,
            })]),
            Err(Failure::Rejected(message)) => {
                tracing::warn!("Linear refused the API key");
                ctx.apply(&ConnectionAction::TokenRejected { host, message })?;
                Err(SyncError::NeedsSignIn)
            }
            Err(Failure::Unreachable(ar_http::Error::Offline(_))) => Err(SyncError::Offline),
            Err(Failure::Unreachable(error)) => Err(SyncError::Failed(error.to_string())),
        }
    }

    /// Nothing is queued for Linear yet.
    fn push(&self, _effect: &Effect, _ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        Ok(Outcome::Rejected { message: "Sending changes to Linear isn't built yet".into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(file: &str, status: u16) -> Response {
        let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
        Response { status, body: std::fs::read_to_string(path).unwrap() }
    }

    #[test]
    fn the_viewer_and_the_teams_come_from_the_answer() {
        let workspace = parse(&answer("viewer_and_teams.json", 200), "lin_api_x").unwrap();
        assert_eq!(workspace.viewer.login.as_deref(), Some("ada"));
        assert_eq!(workspace.viewer.id, "7a1c0f3e-5d2b-4e8a-9c61-0b2f4d8e1a35");
        let keys: Vec<_> = workspace.teams.iter().map(|team| team.key.as_str()).collect();
        assert_eq!(keys, ["WW", "OPS"]);
    }

    #[test]
    fn a_refused_key_is_rejected_and_other_failures_are_not() {
        for status in [400, 401] {
            let refused = parse(&answer("not_authenticated.json", status), "lin_api_x");
            assert!(matches!(&refused, Err(Failure::Rejected(message)) if message.contains("not authenticated")));
        }
        let down = parse(&Response { status: 503, body: "upstream down".into() }, "lin_api_x");
        assert!(matches!(down, Err(Failure::Unreachable(_))));
    }

    #[test]
    fn what_linear_echoes_of_the_key_never_reaches_the_message() {
        let response = Response { status: 401, body: r#"{"errors":[{"message":"bad key lin_api_SECRET"}]}"#.into() };
        let Err(Failure::Rejected(message)) = parse(&response, "lin_api_SECRET") else { panic!("not rejected") };
        assert!(!message.contains("SECRET"), "{message}");
    }

    #[test]
    fn it_has_no_status_to_report_without_a_key() {
        let without = LinearConnector::new(Arc::new(|| None));
        assert_eq!(without.status(), ConnectorStatus::NeedsSignIn);
        let with = LinearConnector::new(Arc::new(|| Some("k".into())));
        assert!(matches!(with.status(), ConnectorStatus::Synced { .. }));
        assert_eq!(with.name(), "linear");
    }
}
