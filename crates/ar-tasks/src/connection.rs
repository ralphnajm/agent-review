//! Connections: the user's account on a host (Linear, GitHub) that items sync
//! through. One per host for now; a [`Remote`](crate::Remote)'s `connection`
//! names it, so a second account later is more rows, not a new model.
//!
//! A connection holds who the token belongs to, what that account reaches and
//! what the user chose to sync. It never holds the token: that's a keyring
//! item the app keeps, and the connector (named as the connection's id)
//! reports `NeedsSignIn` without one. The app changes a connection (a token
//! saved, a choice made); the connector alone records what the host said.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};
use serde::{Deserialize, Serialize};

use crate::model::Status;
use crate::remote::{Account, Host};

/// A Linear team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    /// What its tickets are numbered after: `WW`.
    pub key: String,
    pub name: String,
}

/// One workflow state of a Linear team, as Linear has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowState {
    pub id: String,
    pub name: String,
    /// Linear's type: `triage`, `backlog`, `unstarted`, `started`, `completed` or `canceled`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

impl WorkflowState {
    /// Whether it's a started state named for planning: the status Planning is that, and sent as it.
    pub fn is_planning(&self) -> bool {
        self.kind == "started" && self.name.trim().eq_ignore_ascii_case("planning")
    }

    /// The status a state of this type means here, until the team's map says otherwise.
    pub fn default_status(&self) -> Status {
        match self.kind.as_str() {
            "unstarted" => Status::ToDo,
            "started" if self.is_planning() => Status::Planning,
            "started" if self.name.to_lowercase().contains("review") => Status::InReview,
            "started" => Status::InDevelopment,
            "completed" => Status::Done,
            "canceled" => Status::Cancelled,
            // Backlog and triage.
            _ => Status::Backlog,
        }
    }
}

/// Both directions between one team's workflow states and our statuses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateMap {
    /// Its states, in Linear's order.
    #[serde(default)]
    pub states: Vec<WorkflowState>,
    /// State id → our status.
    #[serde(default)]
    pub into: BTreeMap<String, Status>,
    /// Our status → the state id it's sent as; a status with none is set here and not sent
    /// (Blocked, and In review when no state is named for review).
    #[serde(default)]
    pub out: Vec<(Status, String)>,
    /// Statuses explicitly kept local even when a matching Linear state exists.
    #[serde(default)]
    pub local: Vec<Status>,
}

impl StateMap {
    /// The default map of `states`, which must be in Linear's order.
    pub fn build(states: Vec<WorkflowState>) -> Self {
        let mut map = Self::default();
        map.merge(states);
        map
    }

    /// Learns of `fresh` (the team's states, in Linear's order): states not seen get their
    /// default, gone ones are dropped, and what was mapped stays as it is.
    pub fn merge(&mut self, fresh: Vec<WorkflowState>) {
        for state in &fresh {
            self.into.entry(state.id.clone()).or_insert_with(|| state.default_status());
        }
        self.into.retain(|id, _| fresh.iter().any(|state| state.id == *id));
        self.out.retain(|(_, id)| fresh.iter().any(|state| state.id == *id));
        for status in Status::ALL {
            if status == Status::Blocked || self.local.contains(&status) || self.outgoing(status).is_some() {
                continue;
            }
            // The first state of the matching type; In review only for a state named for it.
            let state = fresh.iter().find(|state| self.into.get(&state.id) == Some(&status));
            // Planning without a state of its own is the team's first started state.
            let state =
                state.or_else(|| fresh.iter().find(|state| status == Status::Planning && state.kind == "started"));
            if let Some(state) = state {
                self.out.push((status, state.id.clone()));
            }
        }
        self.states = fresh;
    }

    pub fn outgoing(&self, status: Status) -> Option<&str> {
        self.out.iter().find(|(from, _)| *from == status).map(|(_, id)| id.as_str())
    }

    /// Whether the map is from before Planning: a started state named for it still maps to In
    /// development, or no state is sent for Planning though the team has a started one.
    pub fn needs_planning(&self) -> bool {
        let has_started = self.states.iter().any(|state| state.kind == "started");
        let unmapped =
            self.states.iter().any(|state| state.is_planning() && self.into.get(&state.id) != Some(&Status::Planning));
        let kept_local = self.local.contains(&Status::Planning);
        unmapped || (has_started && !kept_local && self.outgoing(Status::Planning).is_none())
    }

    /// Maps the team's Planning state to Planning and sends Planning as it (or the first
    /// started state). The states mapped to Planning are returned.
    pub fn learn_planning(&mut self) -> Vec<String> {
        let planning: Vec<String> =
            self.states.iter().filter(|state| state.is_planning()).map(|state| state.id.clone()).collect();
        for id in &planning {
            if self.into.get(id) == Some(&Status::InDevelopment) {
                self.into.insert(id.clone(), Status::Planning);
            }
            // What was sent as In development stops being that state.
            self.out.retain(|(status, out)| !(*status == Status::InDevelopment && out == id));
        }
        let states = self.states.clone();
        self.merge(states);
        planning
    }

    pub fn state(&self, id: &str) -> Option<&WorkflowState> {
        self.states.iter().find(|state| state.id == id)
    }
}

/// A project status of the workspace, as Linear has it: a workspace entity with a type, which is
/// what ours map to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStatusDef {
    pub id: String,
    pub name: String,
    /// Linear's type: `backlog`, `planned`, `started`, `paused`, `completed` or `canceled`.
    pub kind: String,
    #[serde(default)]
    pub position: i64,
}

impl ProjectStatusDef {
    /// The status of ours this one is.
    pub fn status(&self) -> Option<crate::ProjectStatus> {
        use crate::ProjectStatus as S;
        Some(match self.kind.as_str() {
            "backlog" => S::Backlog,
            "planned" => S::Planned,
            "started" => S::Started,
            "paused" => S::Paused,
            "completed" => S::Completed,
            "canceled" => S::Cancelled,
            _ => return None,
        })
    }
}

/// A repo of the user's with a github.com origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedRepo {
    /// The folder.
    pub path: PathBuf,
    /// `owner/name`.
    pub name: String,
    /// Whether the connected account can see it there.
    pub reachable: bool,
}

/// Which pull requests a GitHub connection syncs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequests {
    /// Those the viewer wrote, is asked to review, is assigned or is mentioned in.
    #[default]
    InvolvingMe,
    /// Every open one.
    AllOpen,
}

impl PullRequests {
    pub const ALL: [Self; 2] = [Self::InvolvingMe, Self::AllOpen];

    pub fn label(self) -> &'static str {
        match self {
            Self::InvolvingMe => "Involving me",
            Self::AllOpen => "All open",
        }
    }
}

/// What the user chose to sync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    /// Linear: the teams on. None are until picked, so connecting doesn't import a company.
    #[serde(default)]
    pub teams: BTreeSet<String>,
    #[serde(default)]
    pub pull_requests: PullRequests,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// `linear` or `github`: also the connector's name.
    pub id: String,
    pub host: Host,
    /// Who the token is, once the host said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<Account>,
    /// Linear: the workspace's teams, as last read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub teams: Vec<Team>,
    /// GitHub: the user's repos that are on github.com, as last read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<HostedRepo>,
    #[serde(default)]
    pub scope: Scope,
    /// Linear: each team's states and how they map to statuses, by team id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub states: BTreeMap<String, StateMap>,
    /// Linear: the workspace's project statuses, as last read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_statuses: Vec<ProjectStatusDef>,
    /// Why the host refused the token, for showing under its field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_error: Option<String>,
    /// Whether the token came from the GitHub CLI rather than the keyring.
    #[serde(default)]
    pub from_cli: bool,
    /// An explicit refresh, including those requested when the app regains focus.
    #[serde(default)]
    pub refresh: u64,
    /// Off after Disconnect, until a token is saved or the user connects again.
    pub on: bool,
}

impl Connection {
    /// The project status `id` is.
    pub fn project_status_of(&self, id: &str) -> Option<crate::ProjectStatus> {
        self.project_statuses.iter().find(|def| def.id == id)?.status()
    }

    /// The id a project's status is sent as: the first status of its type, by position.
    pub fn project_status_id(&self, status: crate::ProjectStatus) -> Option<&str> {
        self.project_statuses
            .iter()
            .filter(|def| def.status() == Some(status))
            .min_by_key(|def| def.position)
            .map(|def| def.id.as_str())
    }
}

impl Entity for Connection {
    const KIND: &'static str = "connection";
    fn id(&self) -> String {
        self.id.clone()
    }
}

/// The connections whose Linear teams' maps are from before Planning ([`StateMap::needs_planning`]).
pub fn unmapped_planning(read: &Reader<'_>) -> Result<Vec<Connection>, Error> {
    Ok(read
        .all::<Connection>()?
        .into_iter()
        .filter(|connection| connection.states.values().any(StateMap::needs_planning))
        .collect())
}

/// Maps the Planning states of every connection's teams, and moves the tickets in them
/// that Linear has in a Planning state from In development to Planning: a ticket whose
/// state hasn't changed keeps its status through a pull, so it wouldn't move by itself.
#[derive(Debug)]
pub struct LearnPlanning;

impl Action for LearnPlanning {
    fn name(&self) -> &'static str {
        "connection.learn_planning"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let mut planning = BTreeSet::new();
        for mut connection in unmapped_planning(&tx.read()).map_err(|err| Refused::Invalid(err.to_string()))? {
            for map in connection.states.values_mut().filter(|map| map.needs_planning()) {
                planning.extend(map.learn_planning());
            }
            tx.put(&connection);
        }
        if planning.is_empty() {
            return Ok(());
        }
        let tasks = tx.read().all::<crate::model::Task>().map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut task in tasks {
            let there = task.remote_state.as_ref().is_some_and(|state| planning.contains(&state.id));
            if there && task.status == Status::InDevelopment {
                task.status = Status::Planning;
                tx.put(&task);
            }
        }
        Ok(())
    }
}

impl Connection {
    /// A connection to `host`, on, with nothing known yet.
    pub fn new(host: Host) -> Self {
        Self {
            id: host.key().to_owned(),
            host,
            viewer: None,
            teams: Vec::new(),
            repos: Vec::new(),
            scope: Scope::default(),
            states: BTreeMap::new(),
            project_statuses: Vec::new(),
            token_error: None,
            from_cli: false,
            on: true,
            refresh: 0,
        }
    }
}

/// Whether a repo's pull requests sync from GitHub: the repo's own setting, kept apart from
/// the connection so it stays with the repo. A repo without a row syncs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSync {
    /// The repo's folder.
    pub repo: PathBuf,
    pub github_pulls: bool,
}

impl Entity for RepoSync {
    const KIND: &'static str = "repo_sync";
    fn id(&self) -> String {
        self.repo.display().to_string()
    }
}

/// The repos whose pull requests are switched off.
pub fn repo_sync_off(read: &Reader<'_>) -> Result<BTreeSet<PathBuf>, Error> {
    Ok(read.all::<RepoSync>()?.into_iter().filter(|sync| !sync.github_pulls).map(|sync| sync.repo).collect())
}

/// The connection to `host`, if the user has one.
pub fn connection(read: &Reader<'_>, host: Host) -> Result<Option<Connection>, Error> {
    read.get(host.key())
}

/// Every connection.
pub fn connections(read: &Reader<'_>) -> Result<Vec<Connection>, Error> {
    read.all()
}

/// Changes to connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionAction {
    /// A token for `host` was saved (in the keyring): connect, and check it.
    TokenSaved {
        host: Host,
    },
    /// Check `host` now. Connects again after Disconnect.
    SyncNow {
        host: Host,
    },
    /// Refresh an existing connection, leaving it off if disconnected.
    Refresh {
        host: Host,
    },
    /// Stop syncing through `host`. What was synced stays, and so does what was chosen.
    Disconnect {
        host: Host,
    },
    /// Turns a Linear team on or off.
    SetTeam {
        host: Host,
        team: String,
        on: bool,
    },
    /// Changes one direction of a Linear team's workflow map.
    SetStateIn {
        team: String,
        state: String,
        status: Status,
    },
    SetStateOut {
        team: String,
        status: Status,
        state: Option<String>,
    },
    /// Turns the sync of a repo's pull requests from GitHub on or off.
    SetRepo {
        repo: PathBuf,
        on: bool,
    },
    SetPullRequests {
        host: Host,
        pull_requests: PullRequests,
    },
    /// What the connector read with the token: who it is and what it reaches.
    Verified {
        host: Host,
        viewer: Account,
        teams: Vec<Team>,
        repos: Vec<HostedRepo>,
        from_cli: bool,
    },
    /// The host refused the token, or it isn't a token for it.
    TokenRejected {
        host: Host,
        message: String,
    },
}

impl ConnectionAction {
    fn host(&self) -> Host {
        match self {
            Self::TokenSaved { host }
            | Self::SyncNow { host }
            | Self::Disconnect { host }
            | Self::Refresh { host }
            | Self::SetTeam { host, .. }
            | Self::SetPullRequests { host, .. }
            | Self::Verified { host, .. }
            | Self::TokenRejected { host, .. } => *host,
            Self::SetStateIn { .. } | Self::SetStateOut { .. } => Host::Linear,
            Self::SetRepo { .. } => Host::Github,
        }
    }
}

impl Action for ConnectionAction {
    fn name(&self) -> &'static str {
        match self {
            Self::TokenSaved { .. } => "connection.token_saved",
            Self::SyncNow { .. } => "connection.sync_now",
            Self::Disconnect { .. } => "connection.disconnect",
            Self::Refresh { .. } => "connection.refresh",
            Self::SetTeam { .. } => "connection.set_team",
            Self::SetStateIn { .. } => "connection.set_state_in",
            Self::SetStateOut { .. } => "connection.set_state_out",
            Self::SetRepo { .. } => "connection.set_repo",
            Self::SetPullRequests { .. } => "connection.set_pull_requests",
            Self::Verified { .. } => "connection.verified",
            Self::TokenRejected { .. } => "connection.token_rejected",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let host = self.host();
        let connector = matches!(tx.actor(), Actor::Connector { name } if name == host.key());
        let by_connector = matches!(self, Self::Verified { .. } | Self::TokenRejected { .. });
        if by_connector && !connector {
            return Err(Refused::NotAllowed(format!("Only the {host} connector records what {host} said")));
        }
        // An agent or a bot may change what the Manage dialog changes, through the app's tools. Saving a key
        // and refreshing are the app's own.
        let by_agent = matches!(tx.actor(), Actor::Agent { .. } | Actor::Bot { .. });
        let app_only = matches!(self, Self::TokenSaved { .. } | Self::Refresh { .. });
        let allowed = matches!(tx.actor(), Actor::Operator | Actor::App) || by_agent && !app_only;
        if !by_connector && !allowed {
            return Err(Refused::NotAllowed(
                "Only the user or the app saves a key or refreshes a connection; agents change its settings".into(),
            ));
        }
        let existing = connection(&tx.read(), host).map_err(|err| Refused::Invalid(err.to_string()))?;
        let missing = || Refused::NotFound(format!("Not connected to {host}"));
        let mut changed = existing.clone();
        match self {
            Self::TokenSaved { .. } | Self::SyncNow { .. } => {
                let mut now = changed.unwrap_or_else(|| Connection::new(host));
                now.on = true;
                now.refresh = now.refresh.saturating_add(1);
                if matches!(self, Self::TokenSaved { .. }) {
                    now.token_error = None;
                }
                changed = Some(now);
            }
            Self::Refresh { .. } => {
                if let Some(now) = changed.as_mut().filter(|now| now.on) {
                    now.refresh = now.refresh.saturating_add(1);
                }
            }
            Self::Disconnect { .. } => {
                if let Some(now) = changed.as_mut() {
                    now.on = false;
                    now.viewer = None;
                    now.teams.clear();
                    now.repos.clear();
                    now.token_error = None;
                    now.from_cli = false;
                }
            }
            Self::SetTeam { team, on, .. } => {
                let now = changed.as_mut().ok_or_else(missing)?;
                if *on {
                    now.scope.teams.insert(team.clone());
                } else {
                    now.scope.teams.remove(team);
                }
            }
            Self::SetStateIn { team, state, status } => {
                let map = changed
                    .as_mut()
                    .ok_or_else(missing)?
                    .states
                    .get_mut(team)
                    .ok_or_else(|| Refused::NotFound("Linear team".into()))?;
                if map.state(state).is_none() {
                    return Err(Refused::NotFound("Linear workflow state".into()));
                }
                if let Some(previous) = map.into.insert(state.clone(), *status).filter(|previous| previous != status) {
                    crate::hosted::linear_edits::remap_status(tx, team, state, previous, *status)?;
                }
            }
            Self::SetStateOut { team, status, state } => {
                let map = changed
                    .as_mut()
                    .ok_or_else(missing)?
                    .states
                    .get_mut(team)
                    .ok_or_else(|| Refused::NotFound("Linear team".into()))?;
                map.out.retain(|(from, _)| from != status);
                map.local.retain(|from| from != status);
                if let Some(state) = state {
                    if map.state(state).is_none() {
                        return Err(Refused::NotFound("Linear workflow state".into()));
                    }
                    map.out.push((*status, state.clone()));
                } else {
                    map.local.push(*status);
                }
            }
            Self::SetRepo { repo, on } => {
                // The repo's own setting: it needs no connection, and outlasts one.
                let sync = RepoSync { repo: repo.clone(), github_pulls: *on };
                let was = tx.read().get::<RepoSync>(&sync.id()).map_err(|err| Refused::Invalid(err.to_string()))?;
                if was.as_ref() != Some(&sync) {
                    tx.put(&sync);
                }
            }
            Self::SetPullRequests { pull_requests, .. } => {
                changed.as_mut().ok_or_else(missing)?.scope.pull_requests = *pull_requests;
            }
            Self::Verified { viewer, teams, repos, from_cli, .. } => match changed.as_mut() {
                // Disconnected while it was reading: what it read is not wanted.
                Some(now) if !now.on => {}
                existing => {
                    let now = existing.map_or_else(|| Connection::new(host), |now| now.clone());
                    changed = Some(Connection {
                        viewer: Some(viewer.clone()),
                        teams: teams.clone(),
                        repos: repos.clone(),
                        from_cli: *from_cli,
                        token_error: None,
                        ..now
                    });
                }
            },
            Self::TokenRejected { message, .. } => {
                if let Some(now) = changed.as_mut().filter(|now| now.on) {
                    now.viewer = None;
                    now.token_error = Some(message.clone());
                }
            }
        }
        // Nothing is written when nothing changed, so no one is woken for it.
        if changed != existing
            && let Some(changed) = changed
        {
            tx.put(&changed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;

    fn connector(host: Host) -> Actor {
        Actor::Connector { name: host.key().into() }
    }

    fn viewer() -> Account {
        Account { id: "u1".into(), login: Some("ada".into()), url: None }
    }

    fn team(key: &str) -> Team {
        Team { id: format!("id-{key}"), key: key.into(), name: key.into() }
    }

    fn verified(host: Host) -> ConnectionAction {
        ConnectionAction::Verified {
            host,
            viewer: viewer(),
            teams: vec![team("WW"), team("OPS")],
            repos: Vec::new(),
            from_cli: false,
        }
    }

    #[test]
    fn saving_a_token_connects_and_the_connector_records_who_it_is() {
        let hub = Hub::in_memory().unwrap();
        let linear = Host::Linear;
        hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: linear }).unwrap();
        let saved = hub.read(|read| connection(read, linear)).unwrap().unwrap();
        assert!(saved.on && saved.viewer.is_none() && saved.scope.teams.is_empty());
        // Only the host's own connector says what the host said.
        assert!(hub.apply(&Actor::App, &verified(linear)).is_err());
        assert!(hub.apply(&connector(Host::Github), &verified(linear)).is_err());
        hub.apply(&connector(linear), &verified(linear)).unwrap();
        let known = hub.read(|read| connection(read, linear)).unwrap().unwrap();
        assert_eq!(known.viewer, Some(viewer()));
        assert_eq!(known.teams.len(), 2);
        // The connector can't make the user's choices.
        let pick = ConnectionAction::SetTeam { host: linear, team: "id-WW".into(), on: true };
        assert!(hub.apply(&connector(linear), &pick).is_err());
        hub.apply(&Actor::Operator, &pick).unwrap();
        assert!(hub.read(|read| connection(read, linear)).unwrap().unwrap().scope.teams.contains("id-WW"));
    }

    #[test]
    fn a_refused_token_is_said_until_the_next_is_saved() {
        let hub = Hub::in_memory().unwrap();
        let github = Host::Github;
        hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: github }).unwrap();
        hub.apply(&connector(github), &verified(github)).unwrap();
        let rejected = ConnectionAction::TokenRejected { host: github, message: "Bad credentials".into() };
        hub.apply(&connector(github), &rejected).unwrap();
        let now = hub.read(|read| connection(read, github)).unwrap().unwrap();
        assert_eq!((now.viewer, now.token_error.as_deref()), (None, Some("Bad credentials")));
        hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: github }).unwrap();
        assert_eq!(hub.read(|read| connection(read, github)).unwrap().unwrap().token_error, None);
    }

    #[test]
    fn disconnecting_keeps_what_was_chosen_and_ignores_what_a_late_read_found() {
        let hub = Hub::in_memory().unwrap();
        let linear = Host::Linear;
        hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: linear }).unwrap();
        hub.apply(&connector(linear), &verified(linear)).unwrap();
        hub.apply(&Actor::Operator, &ConnectionAction::SetTeam { host: linear, team: "id-WW".into(), on: true })
            .unwrap();
        hub.apply(&Actor::Operator, &ConnectionAction::Disconnect { host: linear }).unwrap();
        let off = hub.read(|read| connection(read, linear)).unwrap().unwrap();
        assert!(!off.on && off.viewer.is_none() && off.teams.is_empty());
        assert!(off.scope.teams.contains("id-WW"), "the chosen teams stay");
        // A read that finished after Disconnect isn't kept, nor a refusal.
        hub.apply(&connector(linear), &verified(linear)).unwrap();
        hub.apply(&connector(linear), &ConnectionAction::TokenRejected { host: linear, message: "no".into() }).unwrap();
        assert_eq!(hub.read(|read| connection(read, linear)).unwrap().unwrap(), off);
        // Sync now connects again.
        hub.apply(&Actor::App, &ConnectionAction::SyncNow { host: linear }).unwrap();
        assert!(hub.read(|read| connection(read, linear)).unwrap().unwrap().on);
    }

    #[test]
    fn choices_need_a_connection_and_repeat_harmlessly() {
        let hub = Hub::in_memory().unwrap();
        let github = Host::Github;
        let all = ConnectionAction::SetPullRequests { host: github, pull_requests: PullRequests::AllOpen };
        assert!(hub.apply(&Actor::Operator, &all).is_err());
        hub.apply(&Actor::App, &ConnectionAction::SyncNow { host: github }).unwrap();
        let scope = |hub: &Hub| hub.read(|read| connection(read, github)).unwrap().unwrap();
        hub.apply(&Actor::Operator, &all).unwrap();
        assert_eq!(scope(&hub).scope.pull_requests, PullRequests::AllOpen);
        assert_eq!(hub.read(connections).unwrap().len(), 1);
    }

    #[test]
    fn a_repo_syncs_until_its_own_setting_says_not() {
        let hub = Hub::in_memory().unwrap();
        let (one, other) = (PathBuf::from("/work/one"), PathBuf::from("/work/other"));
        let off = |hub: &Hub| hub.read(repo_sync_off).unwrap();
        assert!(off(&hub).is_empty());
        let set = |repo: &PathBuf, on| ConnectionAction::SetRepo { repo: repo.clone(), on };
        // The setting is the repo's: no connection is needed, and a connector can't make it.
        assert!(hub.apply(&connector(Host::Github), &set(&one, false)).is_err());
        hub.apply(&Actor::Operator, &set(&one, false)).unwrap();
        hub.apply(&Actor::Operator, &set(&one, false)).unwrap();
        assert_eq!(off(&hub), BTreeSet::from([one.clone()]));
        hub.apply(&Actor::Operator, &set(&other, true)).unwrap();
        assert_eq!(off(&hub).len(), 1);
        hub.apply(&Actor::Operator, &set(&one, true)).unwrap();
        assert!(off(&hub).is_empty());
    }

    #[test]
    fn agents_and_bots_make_the_dialogs_choices_but_save_no_key() {
        let hub = Hub::in_memory().unwrap();
        let (linear, github) = (Host::Linear, Host::Github);
        hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: linear }).unwrap();
        hub.apply(&connector(linear), &verified(linear)).unwrap();
        hub.apply(&Actor::App, &ConnectionAction::SyncNow { host: github }).unwrap();
        let map = StateMap::build(vec![state("todo", "Todo", "unstarted"), state("doing", "In Progress", "started")]);
        let mut now = hub.read(|read| connection(read, linear)).unwrap().unwrap();
        now.states.insert("id-WW".into(), map);
        hub.apply(&Actor::App, &LearnNothing(now)).unwrap();

        let agent = Actor::Agent { thread: "t1".into() };
        let bot = Actor::Bot { id: "hubie".into() };
        for actor in [&agent, &bot] {
            let actions = [
                ConnectionAction::SetTeam { host: linear, team: "id-WW".into(), on: true },
                ConnectionAction::SetStateIn { team: "id-WW".into(), state: "todo".into(), status: Status::Backlog },
                ConnectionAction::SetStateOut { team: "id-WW".into(), status: Status::ToDo, state: None },
                ConnectionAction::SetPullRequests { host: github, pull_requests: PullRequests::AllOpen },
                ConnectionAction::SetRepo { repo: "/work/one".into(), on: false },
                ConnectionAction::SyncNow { host: linear },
                ConnectionAction::Disconnect { host: linear },
            ];
            for action in actions {
                hub.apply(actor, &action).unwrap_or_else(|err| panic!("{action:?} by {actor:?}: {err}"));
            }
            hub.apply(&Actor::App, &ConnectionAction::SyncNow { host: linear }).unwrap();
        }
        // A key is saved by the app, which an agent can't claim.
        for action in [
            ConnectionAction::TokenSaved { host: linear },
            ConnectionAction::Refresh { host: linear },
            verified(linear),
            ConnectionAction::TokenRejected { host: linear, message: "no".into() },
        ] {
            assert!(hub.apply(&agent, &action).is_err(), "{action:?}");
            assert!(hub.apply(&bot, &action).is_err(), "{action:?}");
        }
        assert!(
            hub.apply(&connector(linear), &ConnectionAction::SetTeam { host: linear, team: "x".into(), on: true })
                .is_err()
        );
    }

    /// Puts a prepared connection in, as the connector would have read it.
    #[derive(Debug)]
    struct LearnNothing(Connection);

    impl Action for LearnNothing {
        fn name(&self) -> &'static str {
            "test.put_connection"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(&self.0);
            Ok(())
        }
    }

    fn state(id: &str, name: &str, kind: &str) -> WorkflowState {
        WorkflowState { id: id.into(), name: name.into(), kind: kind.into(), color: None }
    }

    fn out(map: &StateMap, status: Status) -> Option<&str> {
        map.out.iter().find(|(has, _)| *has == status).map(|(_, id)| id.as_str())
    }

    #[test]
    fn a_team_with_a_planning_state_maps_it_to_planning_both_ways() {
        let map = StateMap::build(vec![
            state("todo", "Todo", "unstarted"),
            state("plan", "Planning", "started"),
            state("doing", "In Progress", "started"),
            state("review", "In Review", "started"),
            state("done", "Done", "completed"),
        ]);
        assert_eq!(map.into["plan"], Status::Planning);
        assert_eq!(map.into["doing"], Status::InDevelopment);
        assert_eq!(out(&map, Status::Planning), Some("plan"));
        assert_eq!(out(&map, Status::InDevelopment), Some("doing"));
        assert!(!map.needs_planning());
    }

    #[test]
    fn a_team_without_one_sends_planning_as_its_first_started_state() {
        let map = StateMap::build(vec![
            state("todo", "Todo", "unstarted"),
            state("doing", "In Progress", "started"),
            state("review", "In Review", "started"),
            state("done", "Done", "completed"),
        ]);
        assert!(!map.into.values().any(|status| *status == Status::Planning));
        assert_eq!(out(&map, Status::Planning), Some("doing"));
        assert_eq!(out(&map, Status::InDevelopment), Some("doing"));
        // A team with no started state sends nothing for it.
        let none = StateMap::build(vec![state("todo", "Todo", "unstarted"), state("done", "Done", "completed")]);
        assert_eq!(out(&none, Status::Planning), None);
        assert!(!none.needs_planning());
    }

    #[test]
    fn a_map_from_before_planning_learns_it_once() {
        let states = vec![
            state("todo", "Todo", "unstarted"),
            state("plan", "Planning", "started"),
            state("doing", "In Progress", "started"),
        ];
        // As it was kept: the state named for planning meant In development.
        let mut old = StateMap { states: states.clone(), ..StateMap::default() };
        old.into.insert("todo".into(), Status::ToDo);
        old.into.insert("plan".into(), Status::InDevelopment);
        old.into.insert("doing".into(), Status::InDevelopment);
        old.out = vec![(Status::ToDo, "todo".into()), (Status::InDevelopment, "plan".into())];
        assert!(old.needs_planning());
        assert_eq!(old.learn_planning(), ["plan"]);
        assert_eq!(old.into["plan"], Status::Planning);
        assert_eq!(out(&old, Status::Planning), Some("plan"));
        // In development is sent as the other started state now.
        assert_eq!(out(&old, Status::InDevelopment), Some("doing"));
        assert!(!old.needs_planning());
        assert_eq!(old, {
            let mut again = old.clone();
            again.learn_planning();
            again
        });
    }
}
