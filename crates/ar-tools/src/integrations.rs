//! MCP tools for the integrations (`ar_tasks::connection`): Linear and GitHub, read and changed as
//! the Manage dialog does. A key or token is never read or set here: it's the user's to enter in
//! Settings, and nothing in an answer comes from the keyring.

use ar_data::sync::{ConnectorState, ConnectorStatus};
use ar_data::{Actor, Hub};
use ar_tasks::connection::{Connection, PullRequests, StateMap, connection, repo_sync_off};
use ar_tasks::{ConnectionAction, Host, Status};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    IntegrationList,
    IntegrationGet { service: String },
    IntegrationUpdate(Box<Update>),
}

/// An `integration_update` call: only the fields its action uses are given.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[allow(clippy::option_option)]
pub struct Update {
    pub service: String,
    pub action: String,
    pub team: Option<String>,
    /// A state; null (`Some(None)`) in `set_state_out` keeps the status local, which left out isn't.
    #[serde(default, deserialize_with = "present")]
    pub state: Option<Option<String>>,
    pub status: Option<String>,
    pub on: Option<bool>,
    pub value: Option<String>,
    pub repo: Option<String>,
}

/// A field that is there (`Some`), `null` included (`Some(None)`), apart from one left out.
#[allow(clippy::option_option)]
fn present<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Option<String>>, D::Error> {
    Ok(Some(Option::<String>::deserialize(input)?))
}

pub const NAMES: &[&str] = &["integration_list", "integration_get", "integration_update"];

/// Reads the call of `tool`.
///
/// # Errors
/// When the arguments aren't the tool's.
pub fn parse(tool: &str, arguments: &Value) -> serde_json::Result<Call> {
    let service = || -> serde_json::Result<String> {
        #[derive(Deserialize)]
        struct Named {
            service: String,
        }
        Ok(serde_json::from_value::<Named>(arguments.clone())?.service)
    };
    match tool {
        "integration_list" => Ok(Call::IntegrationList),
        "integration_get" => Ok(Call::IntegrationGet { service: service()? }),
        _ => Ok(Call::IntegrationUpdate(Box::new(serde_json::from_value(arguments.clone())?))),
    }
}

/// What the app does that isn't the data layer's: the saved key and the GitHub CLI's use.
pub trait Effects {
    /// Checks the service now; GitHub connects again with what's there (the CLI's sign-in).
    fn sync_now(&mut self, host: Host, actor: &Actor);
    /// Forgets the saved key and stops syncing.
    fn disconnect(&mut self, host: Host, actor: &Actor);
}

/// What an update did: what to tell the caller, and what to call it to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub text: String,
    /// `the Linear status map`, for "Hubie changed the Linear status map"; none for a sync.
    pub what: Option<String>,
}

fn host_named(text: &str) -> Result<Host, String> {
    let text = text.trim().to_lowercase();
    Host::from_key(&text).ok_or_else(|| format!("service is linear or github, not {text:?}"))
}

fn status_named(text: &str) -> Result<Status, String> {
    let wanted = text.trim().to_lowercase().replace([' ', '-'], "_");
    Status::ALL.into_iter().find(|status| status_key(*status) == wanted).ok_or_else(|| {
        let all: Vec<_> = Status::ALL.iter().map(|status| status_key(*status)).collect();
        format!("status is {}, not {text:?}", all.join(", "))
    })
}

fn status_key(status: Status) -> &'static str {
    crate::tasks::status_name(status)
}

/// The connections, their connectors' states and the repos whose sync is off.
type Read = (Vec<Connection>, Vec<ConnectorState>, std::collections::BTreeSet<std::path::PathBuf>);

fn read(hub: &Hub) -> Result<Read, String> {
    hub.read(|read| Ok((ar_tasks::connection::connections(read)?, read.connector_states()?, repo_sync_off(read)?)))
        .map_err(|err| err.to_string())
}

fn needs_key(host: Host) -> String {
    match host {
        Host::Linear => "Linear needs an API key: the user enters it in Settings › Integrations (Enable Linear). I can't set keys.".to_owned(),
        Host::Github => "GitHub needs the GitHub CLI signed in or a token: the user sets it up in Settings › Integrations (Enable GitHub). I can't set tokens.".to_owned(),
    }
}

fn time(at: i64) -> Option<String> {
    jiff::Timestamp::from_second(at).ok().map(|at| at.to_string())
}

fn team_entry(connection: &Connection, team: &ar_tasks::connection::Team) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), team.id.clone().into());
    out.insert("key".into(), team.key.clone().into());
    out.insert("name".into(), team.name.clone().into());
    out.insert("on".into(), connection.scope.teams.contains(&team.id).into());
    if let Some(map) = connection.states.get(&team.id) {
        out.insert(
            "states".into(),
            map.states
                .iter()
                .map(|state| json!({"id": state.id, "name": state.name, "kind": state.kind}))
                .collect::<Vec<_>>()
                .into(),
        );
        out.insert("into".into(), into_map(map));
        out.insert("out".into(), out_map(map));
    }
    Value::Object(out)
}

/// Linear's states and the status each becomes here.
fn into_map(map: &StateMap) -> Value {
    map.states
        .iter()
        .filter_map(|state| {
            map.into
                .get(&state.id)
                .map(|status| json!({"state": state.id, "name": state.name, "status": status_key(*status)}))
        })
        .collect::<Vec<_>>()
        .into()
}

/// Each status and the state it's sent as: none for a status kept local or never sent.
fn out_map(map: &StateMap) -> Value {
    Status::ALL
        .into_iter()
        .map(|status| {
            let sent = map.outgoing(status).and_then(|id| map.state(id));
            let mut entry = json!({"status": status_key(status), "state": sent.map(|state| &state.id), "name": sent.map(|state| &state.name)});
            if sent.is_none() {
                entry["note"] = if map.local.contains(&status) { "kept local".into() } else { "not sent".into() };
            }
            entry
        })
        .collect::<Vec<_>>()
        .into()
}

fn service(
    host: Host,
    connection: Option<&Connection>,
    state: Option<&ConnectorState>,
    off: &std::collections::BTreeSet<std::path::PathBuf>,
) -> Value {
    let mut out = Map::new();
    out.insert("service".into(), host.key().into());
    out.insert("name".into(), host.label().into());
    let Some(connection) = connection.filter(|connection| connection.on) else {
        out.insert("on".into(), false.into());
        out.insert("note".into(), needs_key(host).replace("I can't", "Tools can't").into());
        return Value::Object(out);
    };
    out.insert("on".into(), true.into());
    out.insert("account".into(), connection.viewer.as_ref().and_then(|viewer| viewer.login.clone()).into());
    let authorized = match host {
        Host::Linear => "api_key",
        Host::Github if connection.from_cli => "github_cli",
        Host::Github => "token",
    };
    out.insert("authorized_by".into(), authorized.into());
    let status = match state.map(|state| &state.status) {
        None | Some(ConnectorStatus::Syncing) => "syncing",
        Some(ConnectorStatus::Synced { .. }) => "synced",
        Some(ConnectorStatus::Offline) => "offline",
        Some(ConnectorStatus::Error { .. }) => "error",
        Some(ConnectorStatus::NeedsSignIn) => "needs_sign_in",
    };
    out.insert("status".into(), status.into());
    out.insert(
        "last_sync".into(),
        state.and_then(|state| state.last_synced_at).filter(|at| *at > 0).and_then(time).into(),
    );
    let error = connection.token_error.clone().or_else(|| match state.map(|state| &state.status) {
        Some(ConnectorStatus::Error { message }) => Some(message.clone()),
        _ => None,
    });
    out.insert("error".into(), error.into());
    match host {
        Host::Linear => {
            let teams: Vec<Value> = connection.teams.iter().map(|team| team_entry(connection, team)).collect();
            out.insert("teams".into(), teams.into());
        }
        Host::Github => {
            let scope = serde_json::to_value(connection.scope.pull_requests).unwrap_or_default();
            out.insert("pull_requests".into(), scope);
            let repos: Vec<Value> = connection
                .repos
                .iter()
                .map(|repo| json!({"path": repo.path, "name": repo.name, "reachable": repo.reachable, "sync": !off.contains(&repo.path)}))
                .collect();
            out.insert("repo_sync".into(), repos.into());
        }
    }
    Value::Object(out)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// Every service, in JSON.
///
/// # Errors
/// When the store can't be read.
pub fn list(hub: &Hub) -> Result<String, String> {
    let (connections, states, off) = read(hub)?;
    let all: Vec<Value> = Host::ALL
        .into_iter()
        .map(|host| {
            let state = states.iter().find(|state| state.name == host.key());
            service(host, connections.iter().find(|each| each.host == host), state, &off)
        })
        .collect();
    Ok(pretty(&Value::Array(all)))
}

/// One service, in JSON.
///
/// # Errors
/// When the service isn't one, or the store can't be read.
pub fn get(hub: &Hub, name: &str) -> Result<String, String> {
    let host = host_named(name)?;
    let (connections, states, off) = read(hub)?;
    let state = states.iter().find(|state| state.name == host.key());
    Ok(pretty(&service(host, connections.iter().find(|each| each.host == host), state, &off)))
}

/// The connection to `host`, which has to be on.
fn on(hub: &Hub, host: Host) -> Result<Connection, String> {
    let found = hub.read(|read| connection(read, host)).map_err(|err| err.to_string())?;
    found.filter(|connection| connection.on).ok_or_else(|| needs_key(host))
}

fn one_of<'a, T>(
    found: &'a [T],
    matches: impl Fn(&T) -> bool,
    what: &str,
    say: impl Fn(&T) -> String,
) -> Result<&'a T, String> {
    found.iter().find(|each| matches(each)).ok_or_else(|| {
        let all: Vec<String> = found.iter().map(say).collect();
        format!(
            "There's no {what} like that: {}",
            if all.is_empty() { "none are known".to_owned() } else { all.join(", ") }
        )
    })
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn need<'a, T>(value: Option<&'a T>, action: &str, field: &str) -> Result<&'a T, String> {
    value.ok_or_else(|| format!("{action} needs `{field}`"))
}

/// Carries out an update as `actor`: the action goes through the data layer like the dialog's, and
/// what isn't the data layer's (a key, the GitHub CLI) goes to `effects`.
///
/// # Errors
/// What's wrong with the call, or that the service needs the user to enter a key first.
pub fn update(hub: &Hub, actor: &Actor, call: &Update, effects: &mut dyn Effects) -> Result<Changed, String> {
    let host = host_named(&call.service)?;
    let action = call.action.trim();
    let apply = |action: ConnectionAction| hub.apply(actor, &action).map(|_| ()).map_err(|err| err.to_string());
    let only = |wanted: Host, what: &str| {
        if host == wanted { Ok(()) } else { Err(format!("{action} is for {wanted}, which has {what}")) }
    };
    match action {
        "set_team" => {
            only(Host::Linear, "teams")?;
            let linear = on(hub, host)?;
            let team = one_of(
                &linear.teams,
                |team| {
                    [&team.id, &team.key, &team.name].iter().any(|each| same(each, call.team.as_deref().unwrap_or("")))
                },
                "team",
                |team| format!("{} ({})", team.key, team.name),
            )
            .map_err(|err| format!("{err}; give `team` as its key, name or id"))?;
            let on = *need(call.on.as_ref(), action, "on")?;
            apply(ConnectionAction::SetTeam { host, team: team.id.clone(), on })?;
            let word = if on { "on" } else { "off" };
            Ok(Changed {
                text: format!("Linear team {} ({}) is {word}", team.key, team.name),
                what: Some("the Linear teams".into()),
            })
        }
        "set_state_in" | "set_state_out" => {
            only(Host::Linear, "a status map")?;
            let linear = on(hub, host)?;
            let wanted = need(call.team.as_ref(), action, "team")?;
            let team = one_of(
                &linear.teams,
                |team| [&team.id, &team.key, &team.name].iter().any(|each| same(each, wanted)),
                "team",
                |team| format!("{} ({})", team.key, team.name),
            )?;
            let map = linear
                .states
                .get(&team.id)
                .ok_or_else(|| format!("Linear team {} has no workflow states read yet: sync first", team.key))?;
            let find_state = |text: &str| {
                one_of(
                    &map.states,
                    |state| same(&state.id, text) || same(&state.name, text),
                    "workflow state",
                    |state| state.name.clone(),
                )
                .cloned()
            };
            let status = status_named(need(call.status.as_ref(), action, "status")?)?;
            if action == "set_state_in" {
                let state = find_state(
                    call.state
                        .clone()
                        .flatten()
                        .as_deref()
                        .ok_or("set_state_in needs `state`: a Linear workflow state")?,
                )?;
                apply(ConnectionAction::SetStateIn { team: team.id.clone(), state: state.id.clone(), status })?;
                Ok(Changed {
                    text: format!("Linear {}: the state {} becomes {} here", team.key, state.name, status.label()),
                    what: Some("the Linear status map".into()),
                })
            } else {
                let state = match &call.state {
                    None => return Err("set_state_out needs `state`: the Linear workflow state it's sent as, or null to keep the status local".into()),
                    Some(None) => None,
                    Some(Some(text)) => Some(find_state(text)?),
                };
                apply(ConnectionAction::SetStateOut {
                    team: team.id.clone(),
                    status,
                    state: state.as_ref().map(|state| state.id.clone()),
                })?;
                let to =
                    state.map_or_else(|| "kept local, not sent".to_owned(), |state| format!("sent as {}", state.name));
                Ok(Changed {
                    text: format!("Linear {}: {} is {to}", team.key, status.label()),
                    what: Some("the Linear status map".into()),
                })
            }
        }
        "set_pull_requests" => {
            only(Host::Github, "pull requests")?;
            on(hub, host)?;
            let value = need(call.value.as_ref(), action, "value")?;
            let scope = PullRequests::ALL.into_iter().find(|scope| {
                let key = serde_json::to_value(scope)
                    .ok()
                    .and_then(|key| key.as_str().map(str::to_owned))
                    .unwrap_or_default();
                same(&key, value) || same(scope.label(), value)
            });
            let scope = scope.ok_or_else(|| format!("value is involving_me or all_open, not {value:?}"))?;
            apply(ConnectionAction::SetPullRequests { host, pull_requests: scope })?;
            Ok(Changed {
                text: format!("GitHub syncs the pull requests that are: {}", scope.label()),
                what: Some("the GitHub pull request scope".into()),
            })
        }
        "set_repo" => {
            only(Host::Github, "repos")?;
            let github = on(hub, host)?;
            let wanted = need(call.repo.as_ref(), action, "repo")?;
            let repo = one_of(
                &github.repos,
                |repo| {
                    same(&repo.name, wanted)
                        || same(&repo.path.display().to_string(), wanted)
                        || repo.path.file_name().is_some_and(|name| same(&name.to_string_lossy(), wanted))
                },
                "repo",
                |repo| repo.name.clone(),
            )
            .map_err(|err| format!("{err}; give `repo` as owner/name or its folder"))?;
            let on = *need(call.on.as_ref(), action, "on")?;
            apply(ConnectionAction::SetRepo { repo: repo.path.clone(), on })?;
            let word = if on { "syncs" } else { "doesn't sync" };
            Ok(Changed {
                text: format!("{} {word} its pull requests from GitHub", repo.name),
                what: Some("GitHub repo sync".into()),
            })
        }
        "sync_now" => {
            // GitHub has the CLI's own sign-in to use again; a key is the user's to enter.
            if host == Host::Linear {
                on(hub, host)?;
            }
            effects.sync_now(host, actor);
            Ok(Changed { text: format!("Checking {host} now"), what: None })
        }
        "disconnect" => {
            on(hub, host)?;
            effects.disconnect(host, actor);
            let mut text = format!(
                "Disconnected from {host}: syncing stops and the saved key is forgotten, so the user enters it again to reconnect"
            );
            if host == Host::Github {
                text.push_str(" (or signs in with the GitHub CLI)");
            }
            Ok(Changed { text, what: Some(format!("the {host} connection (disconnected)")) })
        }
        other => Err(format!(
            "action is set_team, set_state_in, set_state_out, set_pull_requests, set_repo, sync_now or disconnect, not {other:?}"
        )),
    }
}

pub fn definitions() -> Vec<Value> {
    let service =
        json!({"type": "string", "enum": ["linear", "github"], "description": "The service: linear or github."});
    let text = |description: &str| json!({"type": "string", "description": description});
    let statuses: Vec<_> = Status::ALL.iter().map(|status| status_key(*status)).collect();
    let update = "Changes an integration as the Manage dialog does, and says what changed; the user sees a note that you changed it. `action` is: set_team (`team`, `on`: sync a Linear team); set_state_in (`team`, `state`, `status`: what a Linear workflow state becomes here, and the tickets in it move); set_state_out (`team`, `status`, `state`: the state a status is sent to Linear as, or null to keep the status local); set_pull_requests (`value`: involving_me or all_open); set_repo (`repo`, `on`: sync a repo's GitHub pull requests); sync_now (check the service now); disconnect (stops syncing and forgets the saved key, which the user must enter again: only when asked). Keys and tokens can't be set or read: a service that isn't on is enabled by the user in Settings › Integrations.";
    [
        (
            "integration_list",
            "Reads the integrations, Linear and GitHub: whether each is on, its account, how it's authorized, the last sync, the error, and for Linear the teams and which are on with each team's status map (both directions); for GitHub the pull request scope and each repo's sync switch. Never a key or token.",
            json!({}),
            &[][..],
            true,
        ),
        (
            "integration_get",
            "Reads one integration in full: whether it's on, its account, how it's authorized, the last sync, the error, and for Linear the teams and which are on with each team's status map (state to status, and status to state); for GitHub the pull request scope and each repo's sync switch. Never a key or token.",
            json!({"service": service}),
            &["service"],
            true,
        ),
        (
            "integration_update",
            update,
            json!({
                "service": service,
                "action": {"type": "string", "enum": ["set_team", "set_state_in", "set_state_out", "set_pull_requests", "set_repo", "sync_now", "disconnect"], "description": "What to do."},
                "team": text("The Linear team, by key (WW), name or id."),
                "state": {"type": ["string", "null"], "description": "A Linear workflow state of the team, by name or id; null in set_state_out keeps the status local."},
                "status": {"type": "string", "enum": statuses, "description": "One of our statuses."},
                "on": {"type": "boolean", "description": "Switch it on or off."},
                "value": text("involving_me or all_open (set_pull_requests)."),
                "repo": text("A repo of the GitHub list, by owner/name or folder (integration_get has them)."),
            }),
            &["service", "action"],
            false,
        ),
    ]
    .into_iter()
    .map(|(name, description, properties, required, read_only)| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required},
            "annotations": {"readOnlyHint": read_only},
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use ar_data::Action;
    use ar_tasks::connection::{HostedRepo, Team, WorkflowState};

    use super::*;

    #[derive(Default)]
    struct Fx(Vec<String>);

    impl Effects for Fx {
        fn sync_now(&mut self, host: Host, _: &Actor) {
            self.0.push(format!("sync {host}"));
        }

        fn disconnect(&mut self, host: Host, _: &Actor) {
            self.0.push(format!("disconnect {host}"));
        }
    }

    /// Puts `connection` in as the connector read it.
    #[derive(Debug)]
    struct Put(Connection);

    impl Action for Put {
        fn name(&self) -> &'static str {
            "test.put_connection"
        }

        fn apply(&self, tx: &mut ar_data::Tx<'_>) -> Result<(), ar_data::Refused> {
            tx.put(&self.0);
            Ok(())
        }
    }

    fn state(id: &str, name: &str, kind: &str) -> WorkflowState {
        WorkflowState { id: id.into(), name: name.into(), kind: kind.into(), color: None }
    }

    /// A Linear connection with the team WW on and a map, and a GitHub one with a repo, tokens apart.
    fn hub() -> Hub {
        let hub = Hub::in_memory().unwrap();
        let mut linear = Connection::new(Host::Linear);
        linear.viewer = Some(ar_tasks::Account { id: "u1".into(), login: Some("ada".into()), url: None });
        linear.teams = vec![Team { id: "id-ww".into(), key: "WW".into(), name: "Workgenius".into() }];
        linear.scope.teams.insert("id-ww".into());
        let map = StateMap::build(vec![
            state("todo", "Todo", "unstarted"),
            state("doing", "In Progress", "started"),
            state("review", "In Review", "started"),
            state("done", "Done", "completed"),
        ]);
        linear.states.insert("id-ww".into(), map);
        let mut github = Connection::new(Host::Github);
        github.from_cli = true;
        github.viewer = Some(ar_tasks::Account { id: "u2".into(), login: Some("ada".into()), url: None });
        github.repos = vec![HostedRepo { path: "/work/one".into(), name: "ada/one".into(), reachable: true }];
        hub.apply(&Actor::App, &Put(linear)).unwrap();
        hub.apply(&Actor::App, &Put(github)).unwrap();
        hub
    }

    fn agent() -> Actor {
        Actor::Agent { thread: "t1".into() }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn up(hub: &Hub, fx: &mut Fx, arguments: Value) -> Result<Changed, String> {
        let Call::IntegrationUpdate(call) = parse("integration_update", &arguments).unwrap() else {
            panic!("an update")
        };
        update(hub, &agent(), &call, fx)
    }

    fn linear(hub: &Hub) -> Connection {
        hub.read(|read| connection(read, Host::Linear)).unwrap().unwrap()
    }

    #[test]
    fn the_list_says_what_the_dialog_shows_and_no_key() {
        let hub = hub();
        let all: Vec<Value> = serde_json::from_str(&list(&hub).unwrap()).unwrap();
        let (linear, github) = (&all[0], &all[1]);
        assert_eq!(
            (linear["service"].clone(), linear["on"].clone(), linear["account"].clone()),
            ("linear".into(), true.into(), "ada".into())
        );
        assert_eq!(linear["authorized_by"], "api_key");
        assert_eq!(linear["status"], "syncing");
        let team = &linear["teams"][0];
        assert_eq!((team["key"].clone(), team["on"].clone()), ("WW".into(), true.into()));
        assert_eq!(team["into"][1], json!({"state": "doing", "name": "In Progress", "status": "in_development"}));
        let out = team["out"].as_array().unwrap();
        assert!(out.iter().any(|entry| entry["status"] == "to_do" && entry["state"] == "todo"));
        assert!(out.iter().any(|entry| entry["status"] == "blocked" && entry["note"] == "not sent"));
        assert_eq!(github["authorized_by"], "github_cli");
        assert_eq!(github["pull_requests"], "involving_me");
        assert_eq!(
            github["repo_sync"],
            json!([{"path": "/work/one", "name": "ada/one", "reachable": true, "sync": true}])
        );
        let one = get(&hub, "GitHub").unwrap();
        assert!(one.contains("repo_sync"));
        assert!(get(&hub, "jira").unwrap_err().contains("linear or github"));
    }

    #[test]
    fn a_service_that_is_off_says_the_user_enters_the_key() {
        let hub = Hub::in_memory().unwrap();
        let linear: Value = serde_json::from_str(&get(&hub, "linear").unwrap()).unwrap();
        assert_eq!(linear["on"], false);
        assert!(linear["note"].as_str().unwrap().contains("Settings › Integrations"));
        assert!(linear.get("teams").is_none());
        let mut fx = Fx::default();
        let err = up(&hub, &mut fx, json!({"service": "linear", "action": "sync_now"})).unwrap_err();
        assert!(err.contains("Linear needs an API key") && err.contains("I can't set keys"), "{err}");
        let err = up(&hub, &mut fx, json!({"service": "linear", "action": "set_team", "team": "WW", "on": true}))
            .unwrap_err();
        assert!(err.contains("API key"), "{err}");
        assert_eq!(fx.0.len(), 0);
        assert!(hub.read(|read| connection(read, Host::Linear)).unwrap().is_none(), "nothing was connected");
    }

    #[test]
    fn teams_turn_on_and_off_by_key_name_or_id() {
        let (hub, mut fx) = (hub(), Fx::default());
        let done =
            up(&hub, &mut fx, json!({"service": "linear", "action": "set_team", "team": "ww", "on": false})).unwrap();
        assert_eq!(done.what.as_deref(), Some("the Linear teams"));
        assert!(linear(&hub).scope.teams.is_empty());
        up(&hub, &mut fx, json!({"service": "linear", "action": "set_team", "team": "Workgenius", "on": true}))
            .unwrap();
        assert!(linear(&hub).scope.teams.contains("id-ww"));
        let err = up(&hub, &mut fx, json!({"service": "linear", "action": "set_team", "team": "NOPE", "on": true}))
            .unwrap_err();
        assert!(err.contains("WW (Workgenius)"), "{err}");
        assert!(
            up(&hub, &mut fx, json!({"service": "linear", "action": "set_team", "team": "WW"}))
                .unwrap_err()
                .contains("`on`")
        );
        assert!(
            up(&hub, &mut fx, json!({"service": "github", "action": "set_team", "team": "WW", "on": true}))
                .unwrap_err()
                .contains("for Linear")
        );
    }

    #[test]
    fn the_status_map_changes_in_both_directions() {
        let (hub, mut fx) = (hub(), Fx::default());
        let done = up(
            &hub,
            &mut fx,
            json!({"service": "linear", "team": "WW", "action": "set_state_in", "state": "Todo", "status": "backlog"}),
        )
        .unwrap();
        assert_eq!(done.what.as_deref(), Some("the Linear status map"));
        assert_eq!(linear(&hub).states["id-ww"].into["todo"], Status::Backlog);
        up(&hub, &mut fx, json!({"service": "linear", "team": "WW", "action": "set_state_out", "status": "In review", "state": "review"})).unwrap();
        assert_eq!(linear(&hub).states["id-ww"].outgoing(Status::InReview), Some("review"));
        // null keeps a status local.
        up(
            &hub,
            &mut fx,
            json!({"service": "linear", "team": "WW", "action": "set_state_out", "status": "to_do", "state": null}),
        )
        .unwrap();
        let map = &linear(&hub).states["id-ww"];
        assert_eq!(map.outgoing(Status::ToDo), None);
        assert!(map.local.contains(&Status::ToDo));
        let shown: Value = serde_json::from_str(&get(&hub, "linear").unwrap()).unwrap();
        assert!(
            shown["teams"][0]["out"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["status"] == "to_do" && entry["note"] == "kept local")
        );
        // Mistakes say what's valid.
        let err = up(
            &hub,
            &mut fx,
            json!({"service": "linear", "team": "WW", "action": "set_state_in", "state": "Todo", "status": "soon"}),
        )
        .unwrap_err();
        assert!(err.contains("backlog, to_do, planning"), "{err}");
        let err = up(
            &hub,
            &mut fx,
            json!({"service": "linear", "team": "WW", "action": "set_state_in", "state": "Nope", "status": "done"}),
        )
        .unwrap_err();
        assert!(err.contains("Todo, In Progress"), "{err}");
        let err =
            up(&hub, &mut fx, json!({"service": "linear", "team": "WW", "action": "set_state_out", "status": "done"}))
                .unwrap_err();
        assert!(err.contains("or null"), "{err}");
    }

    #[test]
    fn github_scope_and_each_repos_switch() {
        let (hub, mut fx) = (hub(), Fx::default());
        let done = up(&hub, &mut fx, json!({"service": "github", "action": "set_pull_requests", "value": "all_open"}))
            .unwrap();
        assert_eq!(done.what.as_deref(), Some("the GitHub pull request scope"));
        let github = hub.read(|read| connection(read, Host::Github)).unwrap().unwrap();
        assert_eq!(github.scope.pull_requests, PullRequests::AllOpen);
        assert!(
            up(&hub, &mut fx, json!({"service": "github", "action": "set_pull_requests", "value": "some"}))
                .unwrap_err()
                .contains("involving_me or all_open")
        );
        up(&hub, &mut fx, json!({"service": "github", "action": "set_repo", "repo": "ada/one", "on": false})).unwrap();
        assert_eq!(hub.read(repo_sync_off).unwrap().len(), 1);
        let shown: Value = serde_json::from_str(&get(&hub, "github").unwrap()).unwrap();
        assert_eq!(shown["repo_sync"][0]["sync"], false);
        up(&hub, &mut fx, json!({"service": "github", "action": "set_repo", "repo": "one", "on": true})).unwrap();
        assert!(hub.read(repo_sync_off).unwrap().is_empty());
        let err = up(&hub, &mut fx, json!({"service": "github", "action": "set_repo", "repo": "other/x", "on": true}))
            .unwrap_err();
        assert!(err.contains("ada/one"), "{err}");
    }

    #[test]
    fn syncing_and_disconnecting_go_to_the_app() {
        let (hub, mut fx) = (hub(), Fx::default());
        let sync = up(&hub, &mut fx, json!({"service": "linear", "action": "sync_now"})).unwrap();
        assert_eq!(sync.what, None, "a check isn't a change");
        let gone = up(&hub, &mut fx, json!({"service": "github", "action": "disconnect"})).unwrap();
        assert!(gone.what.is_some() && gone.text.contains("saved key is forgotten"));
        assert_eq!(fx.0, ["sync Linear", "disconnect GitHub"]);
        assert!(up(&hub, &mut fx, json!({"service": "linear", "action": "explode"})).unwrap_err().contains("set_team"));
    }

    #[test]
    fn an_update_that_the_connector_alone_may_make_is_refused() {
        // The actor is the agent's, so what's a connector's (what the host said) isn't reachable from a tool.
        let hub = hub();
        let verified = ConnectionAction::Verified {
            host: Host::Linear,
            viewer: ar_tasks::Account { id: "x".into(), login: None, url: None },
            teams: vec![],
            repos: vec![],
            from_cli: false,
        };
        assert!(hub.apply(&agent(), &verified).is_err());
        assert!(hub.apply(&agent(), &ConnectionAction::TokenSaved { host: Host::Linear }).is_err());
    }

    #[test]
    fn no_answer_holds_a_token() {
        let hub = hub();
        let seed = "lin_api_seed_0123456789";
        // The connection has no field for one; what's said of it is built from named fields.
        let said = format!("{}{}", list(&hub).unwrap(), get(&hub, "linear").unwrap());
        assert!(!said.contains(seed) && !said.to_lowercase().contains("token\":"), "{said}");
        let definitions = serde_json::to_string(&definitions()).unwrap();
        assert!(definitions.contains("Never a key or token"));
    }

    #[test]
    fn the_tools_are_read() {
        assert!(matches!(parse("integration_list", &json!({})), Ok(Call::IntegrationList)));
        assert!(matches!(parse("integration_get", &json!({"service": "linear"})), Ok(Call::IntegrationGet { .. })));
        let names: Vec<_> = definitions().iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, NAMES);
    }
}
