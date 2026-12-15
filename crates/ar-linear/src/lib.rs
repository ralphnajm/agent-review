//! Linear: the calls to its GraphQL API, and the connector. The connector
//! checks the key, reads the workspace's reference data (teams, workflow states,
//! users) and pulls the issues of the teams the user chose, with their comments,
//! into hosted tickets (`ar_tasks::hosted`), and sends queued ticket and comment edits.
//!
//! What it asks, and when (docs/integrations.md, "Pull"):
//!
//! - every pull checks the key (viewer and teams);
//! - the reference data every 15 minutes: the users, then the workflow states, a page each;
//! - a team just chosen is imported first, a page of issues a pull: every open
//!   issue, and those closed in the last 90 days, each page's comments read after it, a
//!   page at a time, until all are;
//! - after that, the issues and comments changed since the cursor, every minute;
//! - the tickets on screen, or asked for, every 15 seconds;
//! - every 15 minutes the open hosted tickets are asked for by id, and those
//!   Linear no longer returns are archived here;
//! - the projects of those teams and their updates come first (a page of projects, then a
//!   page of their updates, and so on), and then follow the changes like issues do; a project an
//!   issue is in that isn't stored yet is asked for by id.
//!
//! Gradually: every query is small (see `queries`), and every request goes through one
//! [`Pacer`], which keeps a gap between them, slows down when Linear's rate-limit headers
//! say little is left, and holds back after its rate limit is reached. A pull that fails
//! stores nothing and leaves the cursor where it was, so the next one resumes from there.

mod push;
mod push_projects;
mod queries;
mod wire;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::{Action, Effect, Entity as _};
use ar_http::pace::{Paced, Pacer};
use ar_http::{Http, Request, Response};
use ar_tasks::connection::{Connection, Team, connection};
use ar_tasks::hosted::{
    HostRefreshRequest, HostedAction, Pulled, PulledComment, PulledTicket, open_project_ids, open_remote_ids_in,
    project_by_remote, requests, task_by_remote,
};
use ar_tasks::hosted::{PulledProject, PulledProjectUpdate};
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
/// The least time between two requests to Linear.
const MIN_GAP: Duration = Duration::from_millis(400);
/// How many pages of comments a read of tickets by id follows (the rest come with the changes).
const COMMENT_PAGES: usize = 5;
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
    if code.as_deref() == Some("RATELIMITED") || response.status == 429 {
        return Failure::Failed(LIMITED.into());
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

/// The `data` of an answer that has some and no `errors`: with errors (GraphQL can answer 200
/// with part of the data and a null where a field failed) it isn't to be stored, a null
/// description would clear the real one.
fn answered(response: &Response, key: &str) -> Result<Value, Failure> {
    let json = response.json().ok();
    let errors = json.as_ref().is_some_and(|json| json["errors"].as_array().is_some_and(|errors| !errors.is_empty()));
    let data = json.map(|json| json["data"].clone()).filter(|data| !data.is_null());
    match data {
        Some(data) if response.ok() && !errors => Ok(data),
        _ => Err(refusal(response, key)),
    }
}

/// How a pull talks to Linear: the key, and the one pacer every request goes through.
pub struct Net<'a> {
    pub http: &'a Http,
    pub pacer: &'a Pacer,
    pub key: &'a str,
}

impl Net<'_> {
    /// Sends `request` and returns its `data`.
    fn call(&self, request: &Request) -> Result<Value, Failure> {
        let response = self.pacer.send(self.http, request).map_err(stopped)?;
        answered(&response, self.key)
    }

    /// The comments of the issues `issues`, up to `pages` pages of them.
    fn comments(&self, issues: &[String], pages: usize) -> Result<Vec<PulledComment>, Failure> {
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..pages {
            let page = wire::comments(&self.call(&queries::issue_comments(issues, after.as_deref(), self.key))?);
            found.extend(page.comments);
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        Ok(found)
    }
}

const LIMITED: &str = "Linear's rate limit is reached, trying again later";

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
    /// that's going on is in them: the last id it asked about, as the tickets are asked about
    /// in the order of their ids. (An offset would skip tickets once those already checked
    /// were archived, which shrinks the list.)
    #[serde(default)]
    pub archive_at: i64,
    #[serde(default)]
    pub archive_after: Option<String>,
    /// The projects' import going on, a page a pull (also for a cursor from before projects).
    #[serde(default)]
    pub projects_import: Option<ProjectsStep>,
    /// Projects changed after this (Unix seconds) are pulled, as issues are.
    #[serde(default)]
    pub projects_after: Option<i64>,
    #[serde(default)]
    pub projects_page: Option<String>,
    #[serde(default)]
    pub projects_newest: i64,
    #[serde(default)]
    pub updates_after: Option<i64>,
    #[serde(default)]
    pub updates_page: Option<String>,
    #[serde(default)]
    pub updates_newest: i64,
    /// The same pass as `archive_at`, for the open projects.
    #[serde(default)]
    pub archive_projects_at: i64,
    #[serde(default)]
    pub archive_projects_after: Option<String>,
}

/// The import of the projects: a page of them, then all the pages of their updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectsStep {
    /// When it started (Unix seconds): what changes later is the incremental pull's.
    pub started: i64,
    pub after: Option<String>,
    /// The updates of the page of projects just stored.
    #[serde(default)]
    pub updates: Option<UpdatesStep>,
    /// Every page of projects is read.
    #[serde(default)]
    pub projects_done: bool,
}

/// Reading the updates of some projects, a page at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatesStep {
    /// The remote ids of the projects.
    pub projects: Vec<String>,
    pub after: Option<String>,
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
    /// The comments of the page of issues just stored, which are read before the next page.
    #[serde(default)]
    pub comments: Option<CommentsStep>,
    /// Every page of issues is read.
    #[serde(default)]
    pub issues_done: bool,
}

/// Reading the comments of some issues, a page at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentsStep {
    /// The remote ids of the issues.
    pub issues: Vec<String>,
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
            || self.archive_after.is_some()
            || self.projects_import.is_some()
            || self.projects_page.is_some()
            || self.updates_page.is_some()
            || self.archive_projects_after.is_some()
            // The projects of the teams, not read yet (also for a cursor from before them).
            || (!wanted.is_empty() && self.projects_after.is_none())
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
    /// Whether the project that is `id` is stored.
    pub stored_project: &'a dyn Fn(&str) -> bool,
    /// The project ids of the open hosted projects.
    pub open_projects: &'a dyn Fn() -> Vec<String>,
}

/// The pull's stop for a request that wasn't sent or got no answer.
fn stopped(paced: Paced) -> Failure {
    match paced {
        Paced::Held(_) => Failure::Failed(LIMITED.into()),
        Paced::Failed(error) => Failure::Unreachable(error),
    }
}

/// What a team turned off (or gone from Linear) stops: its import, and the pages of the changes
/// being read, which were asked for with it.
fn stop_unwanted(cursor: &mut Cursor, wanted: &BTreeSet<String>) {
    let before = cursor.teams.len();
    cursor.teams.retain(|team| wanted.contains(team));
    if cursor.teams.len() != before {
        // A page cursor belongs to the question it came from.
        cursor.issues_page = None;
        cursor.comments_page = None;
        cursor.projects_page = None;
        cursor.updates_page = None;
    }
    if let Some(import) = cursor.import.as_mut() {
        let before = import.teams.len();
        import.teams.retain(|team| wanted.contains(team));
        if import.teams.len() != before {
            import.after = None;
            import.comments = None;
            import.issues_done = false;
        }
    }
    if cursor.import.as_ref().is_some_and(|import| import.teams.is_empty()) {
        cursor.import = None;
    }
}

/// One pull: what to store, with `env.cursor` moved on. Reads and writes nothing of the app
/// itself.
pub fn run(net: &Net<'_>, env: &mut Env<'_>) -> Result<Vec<Box<dyn Action>>, Failure> {
    let mut actions: Vec<Box<dyn Action>> = Vec::new();
    let host = Host::Linear;
    let mut wanted = env.connection.scope.teams.clone();
    let mid_work = env.cursor.busy(&wanted) && env.connection.viewer.is_some();
    // Mid-import the key isn't asked about again at every page.
    if !mid_work {
        let response = net.pacer.send(net.http, &queries::workspace(net.key)).map_err(stopped)?;
        let Workspace { viewer, teams } = parse(&response, net.key)?;
        wanted.retain(|team| teams.iter().any(|known| known.id == *team));
        // Another account's key: who the operator is gets read again now, not in a quarter of an hour.
        if env.connection.viewer.as_ref().is_none_or(|known| known.id != viewer.id) {
            env.cursor.reference_at = 0;
        }
        actions.push(Box::new(ConnectionAction::Verified { host, viewer, teams, repos: Vec::new(), from_cli: false }));
    }
    stop_unwanted(&mut env.cursor, &wanted);
    if wanted.is_empty() || !env.connection.on {
        return Ok(actions);
    }
    let teams: Vec<String> = wanted.iter().cloned().collect();

    if env.cursor.reference_at == 0 || env.now - env.cursor.reference_at >= REFERENCE_EVERY {
        actions.push(Box::new(read_reference(net)?));
        env.cursor.reference_at = env.now;
    }

    // The tickets on screen, or asked for, whatever else is going on.
    if !env.fresh.is_empty() {
        let ids: Vec<String> = env.fresh.iter().take(queries::IDS_PER_REQUEST).cloned().collect();
        let page = wire::issues(&net.call(&queries::issues_by_id(&ids, Some(&teams), net.key))?);
        let found: Vec<String> = page.tickets.iter().map(|ticket| ticket.id.clone()).collect();
        let comments = if found.is_empty() { Vec::new() } else { net.comments(&found, COMMENT_PAGES)? };
        let mut pulled = pulled(page.tickets, comments);
        pulled.asked_at = Some(env.now);
        // Only the requests for what was asked here are answered: the rest of the queue waits.
        pulled.asked = ids;
        actions.push(Box::new(HostedAction::store(pulled)));
    }

    if env.cursor.import.is_none() {
        let pending: Vec<String> = wanted.difference(&env.cursor.teams).cloned().collect();
        if !pending.is_empty() {
            // A team just chosen has projects of its own to read.
            if !env.cursor.teams.is_empty() {
                env.cursor.projects_after = None;
            }
            env.cursor.import = Some(Import {
                teams: pending,
                started: env.now,
                since: env.now - CLOSED_FOR,
                after: None,
                comments: None,
                issues_done: false,
            });
        }
    }
    if let Some(import) = env.cursor.import.clone() {
        import_step(net, env, &teams, &mut actions, import)?;
        return Ok(actions);
    }

    // The projects follow the import of the issues (one an issue is in, that isn't stored yet,
    // is asked for by id). A cursor from before projects starts their import here too.
    if env.cursor.projects_after.is_none() && env.cursor.projects_import.is_none() {
        env.cursor.projects_import =
            Some(ProjectsStep { started: env.now, after: None, updates: None, projects_done: false });
    }
    if let Some(step) = env.cursor.projects_import.clone() {
        projects_step(net, env, &teams, &mut actions, step)?;
        return Ok(actions);
    }

    let imported: Vec<String> = env.cursor.teams.iter().cloned().collect();
    let key = net.key;
    if let Some(after) = env.cursor.issues_after {
        let request =
            queries::changed_issues(&imported, &wire::iso(after - OVERLAP), env.cursor.issues_page.as_deref(), key);
        let page = wire::issues(&net.call(&request)?);
        let newest = page.tickets.iter().map(|ticket| ticket.updated).max().unwrap_or(0);
        env.cursor.issues_newest = env.cursor.issues_newest.max(newest);
        let referred = store_page(net, env, &teams, &mut actions, page.tickets)?;
        if !referred.is_empty() {
            // Issues a ticket refers to come without their comments, which the changes don't bring.
            let comments = net.comments(&referred, COMMENT_PAGES)?;
            actions.push(Box::new(HostedAction::store(pulled(Vec::new(), comments))));
        }
        if let Some(next) = page.next {
            env.cursor.issues_page = Some(next);
        } else {
            env.cursor.issues_after = Some(after.max(env.cursor.issues_newest));
            env.cursor.issues_page = None;
            env.cursor.issues_newest = 0;
        }
    }
    if let Some(after) = env.cursor.comments_after {
        let request =
            queries::changed_comments(&imported, &wire::iso(after - OVERLAP), env.cursor.comments_page.as_deref(), key);
        let page = wire::comments(&net.call(&request)?);
        env.cursor.comments_newest = env.cursor.comments_newest.max(page.newest.unwrap_or(0));
        actions.push(Box::new(HostedAction::store(pulled(Vec::new(), page.comments))));
        if let Some(next) = page.next {
            env.cursor.comments_page = Some(next);
        } else {
            env.cursor.comments_after = Some(after.max(env.cursor.comments_newest));
            env.cursor.comments_page = None;
            env.cursor.comments_newest = 0;
        }
    }
    if let Some(after) = env.cursor.projects_after {
        let request =
            queries::changed_projects(&teams, &wire::iso(after - OVERLAP), env.cursor.projects_page.as_deref(), key);
        let page = wire::projects(&net.call(&request)?);
        env.cursor.projects_newest = env.cursor.projects_newest.max(page.newest.unwrap_or(0));
        actions.push(Box::new(HostedAction::store(pulled_projects(page.projects, Vec::new()))));
        if let Some(next) = page.next {
            env.cursor.projects_page = Some(next);
        } else {
            env.cursor.projects_after = Some(after.max(env.cursor.projects_newest));
            env.cursor.projects_page = None;
            env.cursor.projects_newest = 0;
        }
    }
    if let Some(after) = env.cursor.updates_after {
        let request = queries::changed_project_updates(
            &teams,
            &wire::iso(after - OVERLAP),
            env.cursor.updates_page.as_deref(),
            key,
        );
        let page = wire::project_updates(&net.call(&request)?);
        env.cursor.updates_newest = env.cursor.updates_newest.max(page.newest.unwrap_or(0));
        actions.push(Box::new(HostedAction::store(pulled_projects(Vec::new(), page.updates))));
        if let Some(next) = page.next {
            env.cursor.updates_page = Some(next);
        } else {
            env.cursor.updates_after = Some(after.max(env.cursor.updates_newest));
            env.cursor.updates_page = None;
            env.cursor.updates_newest = 0;
        }
    }
    if env.now - env.cursor.archive_at >= ARCHIVE_EVERY || env.cursor.archive_after.is_some() {
        archive_pass(net, env, &mut actions)?;
    }
    if env.now - env.cursor.archive_projects_at >= ARCHIVE_EVERY || env.cursor.archive_projects_after.is_some() {
        archive_projects_pass(net, env, &mut actions)?;
    }
    Ok(actions)
}

/// One request of the projects' import: a page of projects, or a page of the updates of the
/// projects just stored. The cursor moves with each, so stopping loses at most a page.
fn projects_step(
    net: &Net<'_>,
    env: &mut Env<'_>,
    teams: &[String],
    actions: &mut Vec<Box<dyn Action>>,
    mut step: ProjectsStep,
) -> Result<(), Failure> {
    if let Some(updates) = step.updates.take() {
        let page = wire::project_updates(&net.call(&queries::project_updates(
            &updates.projects,
            updates.after.as_deref(),
            net.key,
        ))?);
        actions.push(Box::new(HostedAction::store(pulled_projects(Vec::new(), page.updates))));
        step.updates = page.next.map(|next| UpdatesStep { projects: updates.projects, after: Some(next) });
    } else {
        let page = wire::projects(&net.call(&queries::import_projects(teams, step.after.as_deref(), net.key))?);
        let ids: Vec<String> = page.projects.iter().map(|project| project.id.clone()).collect();
        actions.push(Box::new(HostedAction::store(pulled_projects(page.projects, Vec::new()))));
        step.updates = (!ids.is_empty()).then_some(UpdatesStep { projects: ids, after: None });
        match page.next {
            Some(more) => step.after = Some(more),
            None => step.projects_done = true,
        }
    }
    if step.projects_done && step.updates.is_none() {
        env.cursor.projects_import = None;
        env.cursor.projects_after = Some(step.started - OVERLAP);
        env.cursor.updates_after = Some(step.started - OVERLAP);
        env.cursor.archive_projects_at = env.now;
    } else {
        env.cursor.projects_import = Some(step);
    }
    Ok(())
}

fn pulled_projects(projects: Vec<PulledProject>, updates: Vec<PulledProjectUpdate>) -> Pulled {
    let mut pulled = Pulled::new(Host::Linear);
    pulled.projects = projects;
    pulled.project_updates = updates;
    pulled
}

/// Asks for a batch of the open hosted projects by id, as [`archive_pass`] does for tickets.
fn archive_projects_pass(net: &Net<'_>, env: &mut Env<'_>, actions: &mut Vec<Box<dyn Action>>) -> Result<(), Failure> {
    let mut open = (env.open_projects)();
    open.sort();
    let after = env.cursor.archive_projects_after.clone();
    let batch: Vec<String> = open
        .into_iter()
        .filter(|id| after.as_ref().is_none_or(|after| id > after))
        .take(queries::IDS_PER_REQUEST)
        .collect();
    if !batch.is_empty() {
        let found = wire::projects(&net.call(&queries::projects_by_id(&batch, net.key))?);
        let returned: BTreeSet<&str> = found.projects.iter().map(|project| project.id.as_str()).collect();
        let mut gone = Pulled::new(Host::Linear);
        gone.missing_projects = batch.iter().filter(|id| !returned.contains(id.as_str())).cloned().collect();
        gone.projects = found.projects;
        actions.push(Box::new(HostedAction::store(gone)));
    }
    match batch.last() {
        Some(last) if batch.len() == queries::IDS_PER_REQUEST => env.cursor.archive_projects_after = Some(last.clone()),
        _ => {
            env.cursor.archive_projects_at = env.now;
            env.cursor.archive_projects_after = None;
        }
    }
    Ok(())
}

/// One request of the import: a page of the issues, or a page of the comments of the issues
/// just stored (all of them, however many an issue has). The cursor moves with each, so stopping
/// loses at most a page.
fn import_step(
    net: &Net<'_>,
    env: &mut Env<'_>,
    teams: &[String],
    actions: &mut Vec<Box<dyn Action>>,
    mut import: Import,
) -> Result<(), Failure> {
    if let Some(step) = import.comments.take() {
        let page = wire::comments(&net.call(&queries::issue_comments(&step.issues, step.after.as_deref(), net.key))?);
        actions.push(Box::new(HostedAction::store(pulled(Vec::new(), page.comments))));
        import.comments = page.next.map(|next| CommentsStep { issues: step.issues, after: Some(next) });
    } else {
        let request = queries::import_page(&import.teams, &wire::iso(import.since), import.after.as_deref(), net.key);
        let page = wire::issues(&net.call(&request)?);
        let mut issues: Vec<String> = page.tickets.iter().map(|ticket| ticket.id.clone()).collect();
        issues.extend(store_page(net, env, teams, actions, page.tickets)?);
        import.comments = (!issues.is_empty()).then_some(CommentsStep { issues, after: None });
        match page.next {
            Some(more) => import.after = Some(more),
            None => import.issues_done = true,
        }
    }
    if import.issues_done && import.comments.is_none() {
        env.cursor.teams.extend(import.teams);
        env.cursor.import = None;
        env.cursor.issues_after.get_or_insert(import.started - OVERLAP);
        env.cursor.comments_after.get_or_insert(import.started - OVERLAP);
        env.cursor.archive_at = env.now;
    } else {
        env.cursor.import = Some(import);
    }
    Ok(())
}

fn pulled(tickets: Vec<PulledTicket>, comments: Vec<PulledComment>) -> Pulled {
    let mut pulled = Pulled::new(Host::Linear);
    pulled.tickets = tickets;
    pulled.comments = comments;
    pulled
}

/// The reference data: the viewer and the people, then the teams' workflow states (all their
/// pages, a request each).
fn read_reference(net: &Net<'_>) -> Result<HostedAction, Failure> {
    let mut reference = Pulled::new(Host::Linear);
    let mut after: Option<String> = None;
    for page in 0..queries::REFERENCE_PAGES {
        let found = wire::reference(&net.call(&queries::reference(after.as_deref(), net.key))?);
        if page == 0 {
            reference.viewer = found.viewer;
        }
        reference.people.extend(found.users);
        after = found.next_users;
        if after.is_none() {
            break;
        }
    }
    let mut states = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..queries::REFERENCE_PAGES {
        let page = wire::states(&net.call(&queries::states(after.as_deref(), net.key))?);
        states.extend(page.found);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    reference.teams = wire::teams(states);
    let mut after: Option<String> = None;
    for _ in 0..queries::REFERENCE_PAGES {
        let page = wire::project_statuses(&net.call(&queries::project_statuses(after.as_deref(), net.key))?);
        reference.project_statuses.extend(page.found);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    Ok(HostedAction::store(reference))
}

/// Adds a page of issues to `actions`, after the issues it refers to (parents and blockers not
/// stored yet, of the chosen teams), which a ticket can only point at once they're stored. The
/// ids of the issues it referred to are returned.
fn store_page(
    net: &Net<'_>,
    env: &Env<'_>,
    teams: &[String],
    actions: &mut Vec<Box<dyn Action>>,
    tickets: Vec<PulledTicket>,
) -> Result<Vec<String>, Failure> {
    let here: BTreeSet<&str> = tickets.iter().map(|ticket| ticket.id.as_str()).collect();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for ticket in &tickets {
        for id in ticket.parent.iter().chain(&ticket.blocked_by) {
            if !here.contains(id.as_str()) && !(env.stored)(id) {
                missing.insert(id.clone());
            }
        }
    }
    // The projects they're in that aren't stored: asked for by id, and stored first.
    let missing_projects: BTreeSet<String> = tickets
        .iter()
        .filter_map(|ticket| ticket.project.clone())
        .filter(|id| !(env.stored_project)(id))
        .take(queries::IDS_PER_REQUEST)
        .collect();
    if !missing_projects.is_empty() {
        let ids: Vec<String> = missing_projects.into_iter().collect();
        let found = wire::projects(&net.call(&queries::projects_by_id(&ids, net.key))?);
        actions.push(Box::new(HostedAction::store(pulled_projects(found.projects, Vec::new()))));
    }
    let mut referred_ids = Vec::new();
    if !missing.is_empty() {
        let ids: Vec<String> = missing.into_iter().take(queries::IDS_PER_REQUEST).collect();
        let referred = wire::issues(&net.call(&queries::issues_by_id(&ids, Some(teams), net.key))?);
        referred_ids = referred.tickets.iter().map(|ticket| ticket.id.clone()).collect();
        actions.push(Box::new(HostedAction::store(pulled(referred.tickets, Vec::new()))));
    }
    actions.push(Box::new(HostedAction::store(pulled(tickets, Vec::new()))));
    Ok(referred_ids)
}

/// Asks for a batch of the open hosted tickets by id: those returned are stored (their
/// archived flag may have changed), those not returned are gone from Linear, so archived here.
/// The batches go in the order of the ids, each after the last id of the one before.
fn archive_pass(net: &Net<'_>, env: &mut Env<'_>, actions: &mut Vec<Box<dyn Action>>) -> Result<(), Failure> {
    let mut open = (env.open)();
    open.sort();
    let after = env.cursor.archive_after.clone();
    let batch: Vec<String> = open
        .into_iter()
        .filter(|id| after.as_ref().is_none_or(|after| id > after))
        .take(queries::IDS_PER_REQUEST)
        .collect();
    if !batch.is_empty() {
        let found = wire::issues(&net.call(&queries::issues_by_id(&batch, None, net.key))?);
        let returned: BTreeSet<&str> = found.tickets.iter().map(|ticket| ticket.id.as_str()).collect();
        let mut gone = Pulled::new(Host::Linear);
        gone.missing = batch.iter().filter(|id| !returned.contains(id.as_str())).cloned().collect();
        gone.tickets = found.tickets;
        actions.push(Box::new(HostedAction::store(gone)));
    }
    match batch.last() {
        Some(last) if batch.len() == queries::IDS_PER_REQUEST => env.cursor.archive_after = Some(last.clone()),
        _ => {
            env.cursor.archive_at = env.now;
            env.cursor.archive_after = None;
        }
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
    /// Every request to Linear, the pull's and the push's, goes through it.
    pacer: Pacer,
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
            pacer: Pacer::new(MIN_GAP),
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

    /// The issue ids of the Linear tickets among `tasks`, of the teams that are `on`: a ticket of
    /// a team turned off isn't read.
    fn issue_ids(ctx: &Context<'_>, mut tasks: Vec<TaskId>, on: &BTreeSet<String>) -> Vec<String> {
        tasks.sort();
        tasks.dedup();
        let mut ids = Vec::new();
        for task in tasks {
            let found = ctx.read(|read| read.get::<Task>(&task.key())).ok().flatten();
            let remote = found.and_then(|task| task.remote).filter(|remote| remote.host == Host::Linear);
            ids.extend(
                remote.filter(|remote| remote.scope.as_ref().is_some_and(|team| on.contains(team))).and_then(|r| r.id),
            );
        }
        ids
    }

    /// The issue ids of the tickets asked for (not yet answered).
    fn requested(ctx: &Context<'_>, on: &BTreeSet<String>) -> Vec<String> {
        let asked = ctx.read(requests).unwrap_or_default().into_iter().map(|request| request.task).collect();
        Self::issue_ids(ctx, asked, on)
    }

    /// The issue ids of the hosted tickets on screen or asked for.
    fn fresh(&self, ctx: &Context<'_>, on: &BTreeSet<String>) -> Vec<String> {
        let mut tasks: Vec<TaskId> = (self.on_screen)();
        tasks.extend(ctx.read(requests).unwrap_or_default().into_iter().map(|request| request.task));
        Self::issue_ids(ctx, tasks, on)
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
        // Held back by Linear's rate limit: resumes when that ends, from the cursor.
        if let Some(until) = self.pacer.held_until() {
            return Some(until);
        }
        // A request that a pull left unanswered (it asks for a batch of them) is for the next.
        let waiting = !Self::requested(ctx, &wanted).is_empty();
        if self.pull_after_push.get() || waiting || Cursor::of(ctx.cursor()).busy(&wanted) {
            return Some(Instant::now());
        }
        let deadline = (!(self.on_screen)().is_empty())
            .then(|| self.on_screen_due.get().unwrap_or_else(|| Instant::now() + ON_SCREEN_EVERY));
        self.on_screen_due.set(deadline);
        deadline
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let Some(key) = (self.key)() else { return Err(SyncError::NeedsSignIn) };
        if self.pacer.held_until().is_some() {
            return Err(SyncError::Failed(push::LIMITED.into()));
        }
        self.pull_after_push.set(false);
        self.on_screen_due.set(None);
        let host = Host::Linear;
        let linked = ctx.read(|read| connection(read, host))?.unwrap_or_else(|| Connection::new(host));
        let stored = |id: &str| ctx.read(|read| task_by_remote(read, host, id)).ok().flatten().is_some();
        // Only the teams that are on are checked for tickets that have gone.
        let open = || ctx.read(|read| open_remote_ids_in(read, host, &linked.scope.teams)).unwrap_or_default();
        let stored_project = |id: &str| ctx.read(|read| project_by_remote(read, host, id)).ok().flatten().is_some();
        let open_projects = || ctx.read(|read| open_project_ids(read, host)).unwrap_or_default();
        let mut env = Env {
            now: jiff::Timestamp::now().as_second(),
            connection: &linked,
            cursor: Cursor::of(ctx.cursor()),
            stored: &stored,
            fresh: self.fresh(ctx, &linked.scope.teams),
            open: &open,
            stored_project: &stored_project,
            open_projects: &open_projects,
        };
        let net = Net { http: &self.http, pacer: &self.pacer, key: &key };
        match run(&net, &mut env) {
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
        if let Some(delay) = self.pacer.held_until().and_then(|until| until.checked_duration_since(Instant::now())) {
            return Ok(Outcome::RetryAfter { delay, message: push::LIMITED.into() });
        }
        let outcome = push::send(&self.http, &self.pacer, &key, effect, ctx)?;
        if matches!(outcome, Outcome::Done | Outcome::AlreadyApplied) {
            self.pull_after_push.set(true);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
