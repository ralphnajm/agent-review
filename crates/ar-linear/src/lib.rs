//! Linear: the calls to its GraphQL API, and the connector. The connector
//! checks the key, reads the workspace's reference data (teams, workflow states,
//! users) and pulls the issues of the teams the user chose, with their comments,
//! into hosted tickets (`ar_tasks::hosted`), and sends queued ticket and comment edits.
//!
//! What it asks, and when (docs/integrations.md, "Pull"):
//!
//! - every pull checks the key (viewer and teams);
//! - the reference data every 15 minutes;
//! - a team just chosen is imported first, a page of issues a pull: every open
//!   issue, and those closed in the last 90 days;
//! - after that, the issues and comments changed since the cursor, every minute;
//! - the tickets on screen, or asked for, every 15 seconds;
//! - every 15 minutes the open hosted tickets are asked for by id, and those
//!   Linear no longer returns are archived here.

mod push;
mod queries;
mod wire;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::{Action, Effect, Entity as _};
use ar_http::{Http, Request, Response};
use ar_tasks::connection::{Connection, Team, connection};
use ar_tasks::hosted::{
    HostRefreshRequest, HostedAction, Pulled, PulledTicket, open_remote_ids, requests, task_by_remote,
};
use ar_tasks::{Account, ConnectionAction, Host, Task, TaskId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const API: &str = "https://api.linear.app/graphql";
/// How often the reference data is read again.
const REFERENCE_EVERY: i64 = 15 * 60;
/// How often the open hosted tickets are checked for having disappeared.
const ARCHIVE_EVERY: i64 = 15 * 60;
/// How long ago an issue closed and is still imported.
const CLOSED_FOR: i64 = 90 * 24 * 60 * 60;
/// Each change query asks from this long before the newest it has seen: storing is an upsert,
/// so what comes twice changes nothing.
const OVERLAP: i64 = 1;
/// How often the ticket on screen is read again.
const ON_SCREEN_EVERY: Duration = Duration::from_secs(15);
/// How often everything is looked at for changes.
const POLL_EVERY: Duration = Duration::from_mins(1);

/// Who an API key is, and what its workspace has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub viewer: Account,
    pub teams: Vec<Team>,
}

/// Why Linear's answer isn't what was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Linear refused the key; the reason is safe to show.
    Rejected(String),
    Unreachable(ar_http::Error),
    /// Linear answered with an error, such as its rate limit; safe to show.
    Failed(String),
}

/// Reads the workspace `key` is for.
pub fn workspace(http: &Http, key: &str) -> Result<Workspace, Failure> {
    let response = http.send(&queries::workspace(key)).map_err(Failure::Unreachable)?;
    parse(&response, key)
}

/// The `code` of the first error Linear's answer carries.
fn error_code(response: &Response) -> Option<String> {
    let json = response.json().ok()?;
    json["errors"][0]["extensions"]["code"].as_str().map(str::to_owned)
}

/// Why `response`, which has no data, isn't an answer: a refused key, or Linear's own error.
fn refusal(response: &Response, key: &str) -> Failure {
    let code = error_code(response);
    let reason = response.reason(key);
    if code.as_deref() == Some("RATELIMITED") {
        return Failure::Failed("Linear's rate limit is reached, trying again later".into());
    }
    // Linear answers a bad key with 400 or 401 and an authentication error in the body.
    if response.unauthorized() || code.as_deref() == Some("AUTHENTICATION_ERROR") {
        return Failure::Rejected(format!("Linear didn't accept this key: {reason}"));
    }
    Failure::Failed(format!("Linear answered: {reason}"))
}

fn parse(response: &Response, key: &str) -> Result<Workspace, Failure> {
    let data = response.json().ok().map(|json| json["data"].clone());
    let viewer = data.as_ref().map(|data| &data["viewer"]).filter(|viewer| viewer["id"].is_string());
    let Some(viewer) = viewer.filter(|_| response.ok()) else {
        return Err(refusal(response, key));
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

/// Sends `request` and returns its `data`.
fn call(http: &Http, request: &Request, key: &str) -> Result<Value, Failure> {
    let response = http.send(request).map_err(Failure::Unreachable)?;
    let data = response.json().ok().map(|json| json["data"].clone()).filter(|data| !data.is_null());
    match data {
        Some(data) if response.ok() => Ok(data),
        _ => Err(refusal(&response, key)),
    }
}

/// What the connector keeps between pulls (the engine saves it after each pull's actions).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// The teams whose import is done.
    #[serde(default)]
    pub teams: BTreeSet<String>,
    /// The import going on, a page a pull.
    #[serde(default)]
    pub import: Option<Import>,
    /// Issues changed after this (Unix seconds) are pulled, from `issues_page` when paging.
    #[serde(default)]
    pub issues_after: Option<i64>,
    #[serde(default)]
    pub issues_page: Option<String>,
    /// The newest change seen while paging.
    #[serde(default)]
    pub issues_newest: i64,
    #[serde(default)]
    pub comments_after: Option<i64>,
    #[serde(default)]
    pub comments_page: Option<String>,
    #[serde(default)]
    pub comments_newest: i64,
    /// When the reference data was last read (Unix seconds).
    #[serde(default)]
    pub reference_at: i64,
    /// When the open tickets were last checked for having disappeared, and where the pass
    /// that's going on is in them.
    #[serde(default)]
    pub archive_at: i64,
    #[serde(default)]
    pub archive_from: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    /// The teams it imports.
    pub teams: Vec<String>,
    /// When it started (Unix seconds): what changes later is the incremental pull's.
    pub started: i64,
    /// Issues closed before this aren't imported.
    pub since: i64,
    pub after: Option<String>,
}

impl Cursor {
    fn of(value: Option<&Value>) -> Self {
        value.and_then(|value| serde_json::from_value(value.clone()).ok()).unwrap_or_default()
    }

    /// Whether there's more to pull now than the next poll: a team to import or pages to go.
    fn busy(&self, wanted: &BTreeSet<String>) -> bool {
        self.import.is_some()
            || self.issues_page.is_some()
            || self.comments_page.is_some()
            || self.archive_from > 0
            || wanted.difference(&self.teams).next().is_some()
    }
}

/// What one pull knows of the app's side.
pub struct Env<'a> {
    /// Now, in Unix seconds.
    pub now: i64,
    pub connection: &'a Connection,
    pub cursor: Cursor,
    /// Whether the ticket that is issue `id` is stored.
    pub stored: &'a dyn Fn(&str) -> bool,
    /// Issue ids to read now: on screen, or asked for.
    pub fresh: Vec<String>,
    /// The issue ids of the open hosted tickets.
    pub open: &'a dyn Fn() -> Vec<String>,
}

/// One pull: what to store, with `env.cursor` moved on. Reads and writes nothing of the app
/// itself.
pub fn run(http: &Http, key: &str, env: &mut Env<'_>) -> Result<Vec<Box<dyn Action>>, Failure> {
    let mut actions: Vec<Box<dyn Action>> = Vec::new();
    let host = Host::Linear;
    let mut wanted = env.connection.scope.teams.clone();
    let mid_work = env.cursor.busy(&wanted) && env.connection.viewer.is_some();
    // Mid-import the key isn't asked about again at every page.
    if !mid_work {
        let Workspace { viewer, teams } = workspace(http, key)?;
        wanted.retain(|team| teams.iter().any(|known| known.id == *team));
        actions.push(Box::new(ConnectionAction::Verified { host, viewer, teams, repos: Vec::new(), from_cli: false }));
    }
    env.cursor.teams.retain(|team| wanted.contains(team));
    if wanted.is_empty() || !env.connection.on {
        return Ok(actions);
    }
    let teams: Vec<String> = wanted.iter().cloned().collect();

    if env.cursor.reference_at == 0 || env.now - env.cursor.reference_at >= REFERENCE_EVERY {
        actions.push(Box::new(read_reference(http, key)?));
        env.cursor.reference_at = env.now;
    }

    // The tickets on screen, or asked for, whatever else is going on.
    if !env.fresh.is_empty() {
        let mut ids = env.fresh.clone();
        ids.truncate(queries::IDS_PER_REQUEST);
        let data = call(http, &queries::issues_by_id(&ids, None, key), key)?;
        let page = wire::issues(&data);
        let mut pulled = pulled(page.tickets, page.comments);
        pulled.asked_at = Some(env.now);
        actions.push(Box::new(HostedAction::store(pulled)));
    }

    if env.cursor.import.is_none() {
        let pending: Vec<String> = wanted.difference(&env.cursor.teams).cloned().collect();
        if !pending.is_empty() {
            env.cursor.import =
                Some(Import { teams: pending, started: env.now, since: env.now - CLOSED_FOR, after: None });
        }
    }
    if let Some(import) = env.cursor.import.clone() {
        // One page a pull: the cursor moves with each, so stopping loses at most a page.
        let request = queries::import_page(&import.teams, &wire::iso(import.since), import.after.as_deref(), key);
        let page = wire::issues(&call(http, &request, key)?);
        store_page(http, key, env, &teams, &mut actions, page.tickets, page.comments)?;
        if let Some(next) = page.next {
            env.cursor.import = Some(Import { after: Some(next), ..import });
        } else {
            {
                env.cursor.teams.extend(import.teams);
                env.cursor.import = None;
                env.cursor.issues_after.get_or_insert(import.started - OVERLAP);
                env.cursor.comments_after.get_or_insert(import.started - OVERLAP);
                env.cursor.archive_at = env.now;
            }
        }
        return Ok(actions);
    }

    let imported: Vec<String> = env.cursor.teams.iter().cloned().collect();
    if let Some(after) = env.cursor.issues_after {
        let request =
            queries::changed_issues(&imported, &wire::iso(after - OVERLAP), env.cursor.issues_page.as_deref(), key);
        let page = wire::issues(&call(http, &request, key)?);
        let newest = page.tickets.iter().map(|ticket| ticket.updated).max().unwrap_or(0);
        env.cursor.issues_newest = env.cursor.issues_newest.max(newest);
        store_page(http, key, env, &teams, &mut actions, page.tickets, page.comments)?;
        if let Some(next) = page.next {
            env.cursor.issues_page = Some(next);
        } else {
            {
                env.cursor.issues_after = Some(after.max(env.cursor.issues_newest));
                env.cursor.issues_page = None;
                env.cursor.issues_newest = 0;
            }
        }
    }
    if let Some(after) = env.cursor.comments_after {
        let request =
            queries::changed_comments(&imported, &wire::iso(after - OVERLAP), env.cursor.comments_page.as_deref(), key);
        let page = wire::comments(&call(http, &request, key)?);
        env.cursor.comments_newest = env.cursor.comments_newest.max(page.newest.unwrap_or(0));
        actions.push(Box::new(HostedAction::store(pulled(Vec::new(), page.comments))));
        if let Some(next) = page.next {
            env.cursor.comments_page = Some(next);
        } else {
            {
                env.cursor.comments_after = Some(after.max(env.cursor.comments_newest));
                env.cursor.comments_page = None;
                env.cursor.comments_newest = 0;
            }
        }
    }
    if env.now - env.cursor.archive_at >= ARCHIVE_EVERY || env.cursor.archive_from > 0 {
        archive_pass(http, key, env, &mut actions)?;
    }
    Ok(actions)
}

fn pulled(tickets: Vec<PulledTicket>, comments: Vec<ar_tasks::hosted::PulledComment>) -> Pulled {
    let mut pulled = Pulled::new(Host::Linear);
    pulled.tickets = tickets;
    pulled.comments = comments;
    pulled
}

/// The reference data: the viewer, the teams and their states, and the people (all their pages).
fn read_reference(http: &Http, key: &str) -> Result<HostedAction, Failure> {
    let mut found = wire::reference(&call(http, &queries::reference(None, key), key)?);
    let mut next = found.next_users.take();
    for _ in 1..queries::USER_PAGES {
        let Some(after) = next else { break };
        let more = wire::reference(&call(http, &queries::reference(Some(&after), key), key)?);
        found.users.extend(more.users);
        next = more.next_users;
    }
    let mut reference = Pulled::new(Host::Linear);
    reference.teams = found.teams;
    reference.people = found.users;
    reference.viewer = found.viewer;
    Ok(HostedAction::store(reference))
}

/// Adds a page of issues to `actions`, after the issues it refers to (parents and blockers not
/// stored yet, of the chosen teams), which a ticket can only point at once they're stored.
fn store_page(
    http: &Http,
    key: &str,
    env: &Env<'_>,
    teams: &[String],
    actions: &mut Vec<Box<dyn Action>>,
    tickets: Vec<PulledTicket>,
    comments: Vec<ar_tasks::hosted::PulledComment>,
) -> Result<(), Failure> {
    let here: BTreeSet<&str> = tickets.iter().map(|ticket| ticket.id.as_str()).collect();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for ticket in &tickets {
        for id in ticket.parent.iter().chain(&ticket.blocked_by) {
            if !here.contains(id.as_str()) && !(env.stored)(id) {
                missing.insert(id.clone());
            }
        }
    }
    if !missing.is_empty() {
        let ids: Vec<String> = missing.into_iter().take(queries::IDS_PER_REQUEST).collect();
        let data = call(http, &queries::issues_by_id(&ids, Some(teams), key), key)?;
        let referred = wire::issues(&data);
        actions.push(Box::new(HostedAction::store(pulled(referred.tickets, referred.comments))));
    }
    actions.push(Box::new(HostedAction::store(pulled(tickets, comments))));
    Ok(())
}

/// Asks for a batch of the open hosted tickets by id: those returned are stored (their
/// archived flag may have changed), those not returned are gone from Linear, so archived here.
fn archive_pass(http: &Http, key: &str, env: &mut Env<'_>, actions: &mut Vec<Box<dyn Action>>) -> Result<(), Failure> {
    let open = (env.open)();
    let from = env.cursor.archive_from.min(open.len());
    let batch: Vec<String> = open.iter().skip(from).take(queries::IDS_PER_REQUEST).cloned().collect();
    if !batch.is_empty() {
        let found = wire::issues(&call(http, &queries::issues_by_id(&batch, None, key), key)?);
        let returned: BTreeSet<&str> = found.tickets.iter().map(|ticket| ticket.id.as_str()).collect();
        let mut gone = Pulled::new(Host::Linear);
        gone.missing = batch.iter().filter(|id| !returned.contains(id.as_str())).cloned().collect();
        gone.tickets = found.tickets;
        actions.push(Box::new(HostedAction::store(gone)));
    }
    if from + batch.len() >= open.len() {
        env.cursor.archive_at = env.now;
        env.cursor.archive_from = 0;
    } else {
        env.cursor.archive_from = from + batch.len();
    }
    Ok(())
}

/// Where the connector gets the API key: the app's, from its keyring.
pub type Key = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The hosted tickets on screen: read again every [`ON_SCREEN_EVERY`].
pub type OnScreen = Arc<dyn Fn() -> Vec<TaskId> + Send + Sync>;

/// Linear as a connector of the sync engine, named as its connection.
pub struct LinearConnector {
    key: Key,
    http: Http,
    on_screen: OnScreen,
    /// When to read the tickets on screen next, while there are some.
    on_screen_due: Cell<Option<Instant>>,
    pull_after_push: Cell<bool>,
    rate_limit_until: Cell<Option<Instant>>,
}

impl std::fmt::Debug for LinearConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinearConnector").finish_non_exhaustive()
    }
}

impl LinearConnector {
    pub fn new(key: Key) -> Self {
        Self {
            key,
            http: Http::system(),
            on_screen: Arc::new(Vec::new),
            on_screen_due: Cell::new(None),
            pull_after_push: Cell::new(false),
            rate_limit_until: Cell::new(None),
        }
    }

    #[must_use]
    pub fn with_http(mut self, http: Http) -> Self {
        self.http = http;
        self
    }

    /// Follows the tickets `on_screen` names every 15 seconds.
    #[must_use]
    pub fn with_on_screen(mut self, on_screen: OnScreen) -> Self {
        self.on_screen = on_screen;
        self
    }

    /// The issue ids of the hosted tickets on screen or asked for.
    fn fresh(&self, ctx: &Context<'_>) -> Vec<String> {
        let mut tasks: Vec<TaskId> = (self.on_screen)();
        tasks.extend(ctx.read(requests).unwrap_or_default().into_iter().map(|request| request.task));
        tasks.sort();
        tasks.dedup();
        let mut ids = Vec::new();
        for task in tasks {
            let found = ctx.read(|read| read.get::<Task>(&task.key())).ok().flatten();
            ids.extend(
                found.and_then(|task| task.remote).filter(|remote| remote.host == Host::Linear).and_then(|r| r.id),
            );
        }
        ids
    }
}

impl Connector for LinearConnector {
    fn name(&self) -> &str {
        Host::Linear.key()
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(POLL_EVERY),
            triggers: vec![
                Trigger::Action("connection.token_saved"),
                Trigger::Action("connection.sync_now"),
                Trigger::Action("connection.disconnect"),
                Trigger::Action("connection.set_team"),
                Trigger::Change(HostRefreshRequest::KIND),
            ],
            ..Schedule::default()
        }
    }

    /// Without a key there's nothing to ask Linear.
    fn status(&self) -> ConnectorStatus {
        if (self.key)().is_some() { ConnectorStatus::Synced { at: 0 } } else { ConnectorStatus::NeedsSignIn }
    }

    /// Soon while there's more to pull than a poll's worth (an import, pages to go), and every
    /// 15 seconds while a hosted ticket is on screen.
    fn next_pull(&self, ctx: &Context<'_>) -> Option<Instant> {
        let wanted = ctx
            .read(|read| connection(read, Host::Linear))
            .ok()
            .flatten()
            .filter(|connection| connection.on)
            .map(|connection| connection.scope.teams)?;
        if let Some(until) = self.rate_limit_until.get().filter(|until| *until > Instant::now()) {
            return Some(until);
        }
        if self.pull_after_push.get() || Cursor::of(ctx.cursor()).busy(&wanted) {
            return Some(Instant::now());
        }
        let deadline = (!(self.on_screen)().is_empty())
            .then(|| self.on_screen_due.get().unwrap_or_else(|| Instant::now() + ON_SCREEN_EVERY));
        self.on_screen_due.set(deadline);
        deadline
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let Some(key) = (self.key)() else { return Err(SyncError::NeedsSignIn) };
        if self.rate_limit_until.get().is_some_and(|until| until > Instant::now()) {
            return Err(SyncError::Failed(push::LIMITED.into()));
        }
        self.pull_after_push.set(false);
        self.on_screen_due.set(None);
        let host = Host::Linear;
        let linked = ctx.read(|read| connection(read, host))?.unwrap_or_else(|| Connection::new(host));
        let stored = |id: &str| ctx.read(|read| task_by_remote(read, host, id)).ok().flatten().is_some();
        let open =
            || ctx.read(|read| open_remote_ids(read, host)).unwrap_or_default().into_iter().map(|(_, id)| id).collect();
        let mut env = Env {
            now: jiff::Timestamp::now().as_second(),
            connection: &linked,
            cursor: Cursor::of(ctx.cursor()),
            stored: &stored,
            fresh: self.fresh(ctx),
            open: &open,
        };
        match run(&self.http, &key, &mut env) {
            Ok(actions) => {
                let cursor = serde_json::to_value(&env.cursor).ok();
                ctx.set_cursor(cursor);
                Ok(actions)
            }
            Err(Failure::Rejected(message)) => {
                tracing::warn!("Linear refused the API key");
                ctx.apply(&ConnectionAction::TokenRejected { host, message })?;
                Err(SyncError::NeedsSignIn)
            }
            Err(Failure::Unreachable(ar_http::Error::Offline(_))) => Err(SyncError::Offline),
            Err(Failure::Unreachable(error)) => Err(SyncError::Failed(error.to_string())),
            Err(Failure::Failed(message)) => Err(SyncError::Failed(message)),
        }
    }

    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        let Some(key) = (self.key)() else { return Err(SyncError::NeedsSignIn) };
        if let Some(delay) = self.rate_limit_until.get().and_then(|until| until.checked_duration_since(Instant::now()))
        {
            return Ok(Outcome::RetryAfter { delay, message: push::LIMITED.into() });
        }
        let outcome = push::send(&self.http, &key, effect, ctx)?;
        match outcome {
            Outcome::Done | Outcome::AlreadyApplied => self.pull_after_push.set(true),
            Outcome::RetryAfter { delay, .. } => self.rate_limit_until.set(Instant::now().checked_add(delay)),
            Outcome::Rejected { .. } => {}
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
