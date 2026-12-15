//! What a host's connector pulled, and how it's stored: the neutral side of
//! Linear (and later GitHub), written once. A provider crate turns its JSON
//! into [`Pulled`] and returns [`HostedAction::Store`]; the rules that matter
//! (how a state maps to a status, who an assignee is, which row an id is) live
//! here and are tested without a network.
//!
//! Storing is an upsert by the item's `remote.id`, so a page pulled twice
//! changes nothing. It writes the rows directly, never through [`TaskAction`]:
//! a pulled change must not route work, start an agent or tell anyone. History
//! entries are the host's (`Actor::Host`), or its person's.
//!
//! [`TaskAction`]: crate::TaskAction

pub mod github_edits;
pub mod linear_edits;
pub mod linear_projects;
mod projects;
pub use projects::{open_project_ids, project_by_remote};
pub mod reviews;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use ar_data::{Action, Actor as DataActor, Entity, Error, Reader, Refused, Tx};

use crate::connection::{Connection, ProjectStatusDef, WorkflowState, connection};
use crate::data::{HistoryEntry, append_history, invalid};
use crate::history::{Change, Entry, Field};
use crate::keys::next_hosted_task;
use crate::model::{Actor, Assignee, Party, Priority, RemoteState, Status, Task, TaskId, TaskThreads};
use crate::people::Person;
use crate::remote::{Account, Host, Remote, RemoteId};

use linear_edits::{IssueBaseline, IssueField, apply_comment_body, apply_issue_field, pending_comment_entries};

/// A workspace's team and its workflow states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledTeam {
    pub id: String,
    /// In Linear's order.
    pub states: Vec<WorkflowState>,
}

/// A person of the host, as a pull saw them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledPerson {
    /// Their account id there.
    pub id: String,
    pub name: String,
    /// Their handle: Linear's display name.
    pub login: Option<String>,
    pub email: Option<String>,
    pub avatar: Option<String>,
    pub url: Option<String>,
}

/// An issue, as a pull saw it. Others are named by their remote ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledTicket {
    pub id: String,
    /// `WW-9514`.
    pub key: String,
    pub url: Option<String>,
    /// The team's id.
    pub team: String,
    pub title: String,
    pub description: String,
    pub state: Option<WorkflowState>,
    /// Account ids.
    pub assignee: Option<String>,
    pub creator: Option<String>,
    pub subscribers: Vec<String>,
    /// Linear's: 1 urgent, 2 high, 3 normal, 4 low, 0 none.
    pub priority: u8,
    pub parent: Option<String>,
    /// The issues that block it.
    pub blocked_by: Vec<String>,
    /// The identifiers it had before it moved teams.
    pub previous_keys: Vec<String>,
    /// The project it's in (its remote id).
    pub project: Option<String>,
    /// Unix seconds.
    pub created: i64,
    pub updated: i64,
    /// Archived or trashed there.
    pub archived: bool,
}

/// A project's status, as a pull saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledProjectStatus {
    pub id: String,
    /// Linear's type: `started`.
    pub kind: String,
}

/// A project, as a pull saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledProject {
    pub id: String,
    pub name: String,
    /// Its Markdown content, or the short summary when it has none.
    pub description: String,
    pub url: Option<String>,
    pub status: Option<PulledProjectStatus>,
    /// An account id.
    pub lead: Option<String>,
    /// `2027-01-15`.
    pub start: Option<String>,
    pub target: Option<String>,
    /// A team it's in, for the scope it's stored with.
    pub team: Option<String>,
    /// Unix seconds.
    pub created: i64,
    pub updated: i64,
    /// Archived or in the trash there.
    pub archived: bool,
}

/// A project's written update, as a pull saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledProjectUpdate {
    pub id: String,
    /// The project's remote id.
    pub project: String,
    pub url: Option<String>,
    /// An account id.
    pub author: Option<String>,
    pub body: String,
    pub health: crate::Health,
    pub created: i64,
    /// When it was edited, if it has been.
    pub edited: Option<i64>,
    pub updated: i64,
    pub archived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledComment {
    pub id: String,
    /// The issue's remote id.
    pub issue: String,
    pub url: Option<String>,
    /// An account id.
    pub author: Option<String>,
    pub body: String,
    pub created: i64,
}

/// One page of what a host said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pulled {
    pub host: Host,
    pub teams: Vec<PulledTeam>,
    pub people: Vec<PulledPerson>,
    /// The account the token is: the operator's.
    pub viewer: Option<PulledPerson>,
    pub tickets: Vec<PulledTicket>,
    pub comments: Vec<PulledComment>,
    pub projects: Vec<PulledProject>,
    pub project_updates: Vec<PulledProjectUpdate>,
    /// The workspace's project statuses, when the page read them.
    pub project_statuses: Vec<ProjectStatusDef>,
    /// Remote ids of projects the host no longer returns: archived here, never deleted.
    pub missing_projects: Vec<String>,
    /// Remote ids of issues the host no longer returns: archived here, never deleted.
    pub missing: Vec<String>,
    /// When the read that found it started (Unix seconds): refresh requests asked before it are answered.
    pub asked_at: Option<i64>,
    /// The remote ids that read asked for: only the refresh requests for these are answered by it.
    pub asked: Vec<String>,
}

impl Pulled {
    /// A page that says nothing yet.
    pub fn new(host: Host) -> Self {
        Self {
            host,
            teams: Vec::new(),
            people: Vec::new(),
            viewer: None,
            tickets: Vec::new(),
            comments: Vec::new(),
            projects: Vec::new(),
            project_updates: Vec::new(),
            project_statuses: Vec::new(),
            missing_projects: Vec::new(),
            missing: Vec::new(),
            asked_at: None,
            asked: Vec::new(),
        }
    }
}

/// A hosted ticket to read again, until a pull has (opened on screen, or asked for).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRefreshRequest {
    pub task: TaskId,
    /// Unix seconds; a read that started before it doesn't answer it.
    pub at: i64,
}

impl Entity for HostRefreshRequest {
    const KIND: &'static str = "host_refresh_request";
    fn id(&self) -> String {
        self.task.key()
    }
}

/// The refresh requests not answered yet.
pub fn requests(read: &Reader<'_>) -> Result<Vec<HostRefreshRequest>, Error> {
    read.all()
}

/// The ticket that is issue `id` of `host`, by the index on remote ids.
pub fn task_by_remote(read: &Reader<'_>, host: Host, id: &str) -> Result<Option<Task>, Error> {
    let found = read.filter::<Task>(
        "json_extract(body, '$.remote.host') = ?2 AND json_extract(body, '$.remote.id') = ?3",
        &[&host.key(), &id],
    )?;
    Ok(found.into_iter().next())
}

/// The open hosted tickets of `host`, as `(row, remote id)`.
pub fn open_remote_ids(read: &Reader<'_>, host: Host) -> Result<Vec<(TaskId, String)>, Error> {
    let found = read.filter::<Task>(
        "json_extract(body, '$.remote.host') = ?2 AND json_extract(body, '$.deleted') IS NOT 1",
        &[&host.key()],
    )?;
    // A ticket made here that Linear hasn't answered yet has no key: it isn't missing there.
    Ok(found
        .into_iter()
        .filter_map(|task| {
            task.remote.filter(|remote| remote.key.is_some()).and_then(|remote| Some((task.id, remote.id?)))
        })
        .collect())
}

/// The ids of the open hosted tickets of `host` whose scope (a Linear team) is in `scopes`.
pub fn open_remote_ids_in(read: &Reader<'_>, host: Host, scopes: &BTreeSet<String>) -> Result<Vec<String>, Error> {
    let found = read.filter::<Task>(
        "json_extract(body, '$.remote.host') = ?2 AND json_extract(body, '$.deleted') IS NOT 1",
        &[&host.key()],
    )?;
    let in_scope = |remote: &Remote| remote.scope.as_ref().is_some_and(|scope| scopes.contains(scope));
    Ok(found
        .into_iter()
        .filter_map(|task| task.remote.filter(in_scope).filter(|remote| remote.key.is_some())?.id)
        .collect())
}

/// Changes a connector makes from what its host said, and the asks to read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedAction {
    /// Upsert one page (its connector alone); made with [`HostedAction::store`].
    Store(Box<Pulled>),
    /// Upsert pull requests as reviews.
    StoreReviews(Box<reviews::PulledReviews>),
    /// Ask for hosted ticket `task` to be read again now (the user, or the app).
    Refresh { task: TaskId },
}

impl HostedAction {
    pub fn store(pulled: Pulled) -> Self {
        Self::Store(Box::new(pulled))
    }
}

impl Action for HostedAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Store(_) => "hosted.store",
            Self::StoreReviews(_) => "hosted.store_reviews",
            Self::Refresh { .. } => "hosted.refresh",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        match self {
            Self::StoreReviews(pulled) => reviews::store(tx, pulled),
            Self::Store(pulled) => {
                let host = pulled.host;
                let connector = matches!(tx.actor(), DataActor::Connector { name } if name == host.key());
                if !connector {
                    return Err(Refused::NotAllowed(format!("Only the {host} connector stores what {host} said")));
                }
                store(tx, host, pulled)
            }
            Self::Refresh { task } => {
                if !matches!(tx.actor(), DataActor::Operator | DataActor::App) {
                    return Err(Refused::NotAllowed("Only the app asks for a ticket to be read again".into()));
                }
                let found = tx.read().get::<Task>(&task.key()).map_err(invalid)?;
                let Some(remote) = found.and_then(|task| task.remote) else { return Ok(()) };
                // A ticket of a team that's turned off isn't read any more.
                if !synced_scope(&tx.read(), remote.host, remote.scope.as_deref()).map_err(invalid)? {
                    return Ok(());
                }
                tx.put(&HostRefreshRequest { task: *task, at: tx.now() });
                Ok(())
            }
        }
    }
}

/// Whether what `host` has in `scope` (a Linear team's id) is synced: Linear's teams are
/// chosen, one turned off stops being pulled, by its running import or by id.
fn synced_scope(read: &Reader<'_>, host: Host, scope: Option<&str>) -> Result<bool, Error> {
    if host != Host::Linear {
        return Ok(true);
    }
    let Some(conn) = connection(read, host)?.filter(|conn| conn.on) else { return Ok(false) };
    Ok(scope.is_some_and(|team| conn.scope.teams.contains(team)))
}

fn store(tx: &mut Tx<'_>, host: Host, pulled: &Pulled) -> Result<(), Refused> {
    // Disconnected (or never connected): what a late read found isn't wanted.
    let Some(mut conn) = connection(&tx.read(), host).map_err(invalid)?.filter(|conn| conn.on) else {
        return Ok(());
    };
    let before = conn.clone();
    learn_states(&mut conn, pulled);
    if !pulled.project_statuses.is_empty() {
        conn.project_statuses.clone_from(&pulled.project_statuses);
    }
    if conn != before {
        tx.put(&conn);
    }
    let people = store_people(tx, host, &pulled.people, pulled.viewer.as_ref())?;
    // What a page asked before its team was turned off is not stored.
    let tickets: Vec<&PulledTicket> = pulled
        .tickets
        .iter()
        .filter(|ticket| host != Host::Linear || conn.scope.teams.contains(&ticket.team))
        .collect();
    // Projects first: a ticket can only be put in one that's stored.
    let projects = projects::store(tx, host, &conn, &people, pulled)?;
    let mut ids = BTreeMap::new();
    for ticket in &tickets {
        let id = match task_by_remote(&tx.read(), host, &ticket.id).map_err(invalid)? {
            Some(task) => task.id,
            None => next_hosted_task(tx).map_err(invalid)?,
        };
        ids.insert(ticket.id.clone(), id);
    }
    for ticket in &tickets {
        store_ticket(tx, host, &conn, &people, &ids, &projects, ticket)?;
    }
    store_comments(tx, host, &conn, &people, &ids, pulled)?;
    projects::store_updates(tx, host, &people, &projects, pulled)?;
    for id in &pulled.missing {
        archive(tx, host, id)?;
    }
    if let Some(asked_at) = pulled.asked_at {
        for request in requests(&tx.read()).map_err(invalid)? {
            if request.at <= asked_at && answered(tx, host, pulled, &request)? {
                tx.delete::<HostRefreshRequest>(&request.task.key());
            }
        }
    }
    Ok(())
}

/// Whether the read `pulled` answers `request`: it asked for that ticket, or nothing will (the
/// ticket is gone, another host's, or of a team that's turned off). The rest of the queue waits.
fn answered(tx: &Tx<'_>, host: Host, pulled: &Pulled, request: &HostRefreshRequest) -> Result<bool, Refused> {
    let found = tx.read().get::<Task>(&request.task.key()).map_err(invalid)?;
    let Some(remote) = found.and_then(|task| task.remote) else { return Ok(true) };
    if remote.host != host {
        return Ok(false);
    }
    if remote.id.as_ref().is_some_and(|id| pulled.asked.contains(id)) {
        return Ok(true);
    }
    Ok(!synced_scope(&tx.read(), host, remote.scope.as_deref()).map_err(invalid)?)
}

/// The teams' states, from the reference data and from the states issues were in.
fn learn_states(conn: &mut Connection, pulled: &Pulled) {
    for team in &pulled.teams {
        conn.states.entry(team.id.clone()).or_default().merge(team.states.clone());
    }
    // A state an issue is in that the team's list doesn't have yet (new since the last
    // reference pull): it joins the list, after the others.
    for ticket in &pulled.tickets {
        let Some(state) = &ticket.state else { continue };
        let map = conn.states.entry(ticket.team.clone()).or_default();
        if map.state(&state.id).is_none() {
            let mut states = map.states.clone();
            states.push(state.clone());
            map.merge(states);
        }
    }
}

/// Our people by the ids of their accounts on `host`.
type People = BTreeMap<String, String>;

fn store_people(
    tx: &mut Tx<'_>,
    host: Host,
    people: &[PulledPerson],
    viewer: Option<&PulledPerson>,
) -> Result<People, Refused> {
    let mut stored = tx.read().all::<Person>().map_err(invalid)?;
    let mut taken: BTreeSet<String> = stored.iter().map(|person| person.id.clone()).collect();
    taken.insert(crate::model::OPERATOR.to_owned());

    // The viewer is the operator.
    if let Some(viewer) = viewer {
        let at = stored.iter().position(Person::is_operator);
        let mut operator = at.map_or_else(Person::operator, |at| stored[at].clone());
        let account = account_of(viewer);
        if operator.accounts.get(&host) != Some(&account) {
            operator.accounts.insert(host, account);
            tx.put(&operator);
        }
        match at {
            Some(at) => stored[at] = operator,
            None => stored.push(operator),
        }
        // An account is one person's: a teammate imported earlier who is the viewer now (the
        // key was switched to theirs) is the operator, not them as well.
        for person in stored.iter_mut().filter(|person| !person.is_operator()) {
            if person.accounts.get(&host).is_some_and(|account| account.id == viewer.id) {
                person.accounts.remove(&host);
                tx.put(&*person);
            }
        }
    }
    let viewer_id = viewer.map(|viewer| viewer.id.as_str());

    for found in people {
        if Some(found.id.as_str()) == viewer_id {
            continue;
        }
        let by_account = stored.iter().position(|person| person.accounts.get(&host).is_some_and(|a| a.id == found.id));
        let by_email = || {
            let email = found.email.as_deref().filter(|email| !email.is_empty())?;
            stored.iter().position(|person| {
                !person.is_operator() && person.email.as_deref().is_some_and(|mine| mine.eq_ignore_ascii_case(email))
            })
        };
        let account = account_of(found);
        let known = by_account.map(|at| (at, true)).or_else(|| by_email().map(|at| (at, false)));
        if let Some((at, theirs)) = known {
            {
                let mut person = stored[at].clone();
                // An id is never reused or renamed; a local person keeps their own name.
                if !person.is_operator() && theirs {
                    person.name.clone_from(&found.name);
                    if found.email.is_some() {
                        person.email.clone_from(&found.email);
                    }
                }
                if !person.is_operator() && person.avatar.is_none() {
                    person.avatar.clone_from(&found.avatar);
                }
                person.accounts.insert(host, account);
                if person != stored[at] {
                    tx.put(&person);
                    stored[at] = person;
                }
            }
        } else {
            {
                let id = unique_id(&found.name, &mut taken);
                let person = Person {
                    id,
                    name: found.name.clone(),
                    email: found.email.clone(),
                    avatar: found.avatar.clone(),
                    accounts: BTreeMap::from([(host, account)]),
                };
                tx.put(&person);
                stored.push(person);
            }
        }
    }
    // The operator last, so an account that two people carry (stored before this was kept
    // unique) is the operator's.
    let mut people = People::new();
    for person in stored.iter().filter(|person| !person.is_operator()).chain(stored.iter().filter(|p| p.is_operator()))
    {
        if let Some(account) = person.accounts.get(&host) {
            people.insert(account.id.clone(), person.id.clone());
        }
    }
    Ok(people)
}

fn account_of(person: &PulledPerson) -> Account {
    Account { id: person.id.clone(), login: person.login.clone(), url: person.url.clone() }
}

/// An id for a new person from their name (`ada-lovelace`), not one in use.
fn unique_id(name: &str, taken: &mut BTreeSet<String>) -> String {
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    let base = if slug.is_empty() { "user" } else { slug };
    let mut id = base.to_owned();
    let mut n = 1;
    while !taken.insert(id.clone()) {
        n += 1;
        id = format!("{base}-{n}");
    }
    id
}

fn priority_of(linear: u8) -> Priority {
    match linear {
        1 => Priority::Urgent,
        2 => Priority::High,
        4 => Priority::Low,
        _ => Priority::Normal,
    }
}

fn person_actor(people: &People, account: Option<&String>) -> Option<Actor> {
    let id = people.get(account?)?;
    Some(if id == crate::model::OPERATOR { Actor::Operator } else { Actor::Person { id: id.clone() } })
}

fn host_entry(host: Host, at: i64, change: Change) -> Entry {
    Entry { at, actor: Actor::Host { host }, change }
}

fn store_ticket(
    tx: &mut Tx<'_>,
    host: Host,
    conn: &Connection,
    people: &People,
    ids: &BTreeMap<String, TaskId>,
    projects: &projects::Stored,
    ticket: &PulledTicket,
) -> Result<(), Refused> {
    let id = ids[&ticket.id];
    let existing = tx.read().get::<Task>(&id.key()).map_err(invalid)?;
    // A read older than what's stored (pages pulled out of order, a lookup that was slow) is stale.
    let had = existing.as_ref().and_then(|task| task.remote.as_ref()).and_then(|remote| remote.remote_updated);
    if had.is_some_and(|had| had > ticket.updated) {
        return Ok(());
    }
    let resolve = |remote: &str| -> Result<Option<TaskId>, Refused> {
        if let Some(id) = ids.get(remote) {
            return Ok(Some(*id));
        }
        Ok(task_by_remote(&tx.read(), host, remote).map_err(invalid)?.map(|task| task.id))
    };

    // The state as the team's map has it; a state it doesn't know leaves the status where it is.
    let map = conn.states.get(&ticket.team);
    let mapped = ticket.state.as_ref().and_then(|state| map?.into.get(&state.id).copied());
    let remote_state = ticket.state.as_ref().map(|state| RemoteState {
        id: state.id.clone(),
        name: state.name.clone(),
        color: state.color.clone(),
    });
    let moved_there = existing.as_ref().is_none_or(|task| {
        task.remote_state.as_ref().map(|state| &state.id) != remote_state.as_ref().map(|state| &state.id)
    });
    let status = match (&existing, mapped) {
        // Still in the state it was in: what was set here since (Blocked, In review) stands.
        (Some(task), _) if !moved_there => task.status,
        (_, Some(status)) => status,
        (Some(task), None) => task.status,
        (None, None) => Status::Backlog,
    };

    let assignee = match person_actor(people, ticket.assignee.as_ref()) {
        Some(Actor::Operator) => Assignee::operator(),
        Some(Actor::Person { id }) => Assignee::Person { id },
        _ => Assignee::Unassigned,
    };
    let subscribers: Vec<Party> = ticket
        .subscribers
        .iter()
        .filter_map(|account| people.get(account))
        .map(|id| Party::Person { id: id.clone() })
        .collect();
    let parent = ticket.parent.as_deref().map(&resolve).transpose()?.flatten();
    let mut blocked_by = Vec::new();
    for blocker in &ticket.blocked_by {
        if let Some(blocker) = resolve(blocker)?
            && !blocked_by.contains(&blocker)
        {
            blocked_by.push(blocker);
        }
    }
    let creator = person_actor(people, ticket.creator.as_ref()).unwrap_or(Actor::Host { host });
    // The project, if it's one stored here; one that isn't synced is no project.
    let project = match &ticket.project {
        Some(remote) => projects::find(&tx.read(), host, projects, remote)?,
        None => None,
    };
    // Linear's word on it only counts when it changed: a ticket put in a project of another host
    // (or a local one) keeps it, as that isn't sent.
    let project_changed = match IssueBaseline::project_of(&tx.read(), id)? {
        Some(last) if existing.is_some() && host == Host::Linear => last != ticket.project,
        _ => true,
    };

    let mut task = existing.clone().unwrap_or_else(|| new_task(id, creator, ticket));
    let mut accepts = |field| {
        if host == Host::Linear && existing.is_some() { apply_issue_field(tx, id, ticket, field) } else { Ok(true) }
    };
    if accepts(IssueField::Title)? {
        task.title.clone_from(&ticket.title);
    }
    if accepts(IssueField::Description)? {
        task.purpose.clone_from(&ticket.description);
    }
    if accepts(IssueField::State)? {
        let before = task.status;
        task.status = status;
        if status != before && (before == Status::Blocked || !status.is_open()) {
            task.asked.clear();
            task.answered.clear();
            task.unblocks_to = None;
        }
    }
    task.remote_state = remote_state;
    if accepts(IssueField::Priority)? {
        task.priority = priority_of(ticket.priority);
    }
    if accepts(IssueField::Assignee)? {
        task.assignee = assignee;
    }
    if accepts(IssueField::Parent)? {
        task.parent = parent;
    }
    if project_changed && accepts(IssueField::Project)? {
        task.project = project;
    }
    if accepts(IssueField::Archived)? {
        task.deleted = ticket.archived;
    }
    if host == Host::Linear {
        IssueBaseline::store(tx, id, ticket)?;
    }
    // The people who watch there; the bots that watch here stay.
    task.watchers.retain(|party| !matches!(party, Party::Person { .. }));
    task.watchers.extend(subscribers);
    task.blocked_by = blocked_by;
    for key in &ticket.previous_keys {
        if *key != ticket.key && !task.aliases.contains(key) {
            task.aliases.push(key.clone());
        }
    }
    task.updated = task.updated.max(ticket.updated);
    let synced = existing.as_ref().and_then(|task| task.remote.as_ref()).and_then(|remote| remote.synced);
    task.remote = Some(Remote {
        host,
        connection: conn.id.clone(),
        id: Some(ticket.id.clone()),
        key: Some(ticket.key.clone()),
        url: ticket.url.clone(),
        scope: Some(ticket.team.clone()),
        remote_updated: Some(ticket.updated),
        synced,
    });
    // Nothing is written when nothing changed, so a page pulled again wakes no one.
    if existing.as_ref() == Some(&task) {
        return Ok(());
    }
    if let Some(remote) = task.remote.as_mut() {
        remote.synced = Some(tx.now());
    }

    let entries = match &existing {
        None => vec![Entry { at: ticket.created, actor: task.created_by.clone(), change: Change::Created }],
        Some(old) => changes(host, old, &task),
    };
    tx.put(&task);
    append_history(tx, id, &entries)
}

fn new_task(id: TaskId, created_by: Actor, ticket: &PulledTicket) -> Task {
    Task {
        id,
        title: String::new(),
        purpose: String::new(),
        repo: None,
        project: None,
        assignee: Assignee::Unassigned,
        delegate: None,
        agent: None,
        planner: None,
        strongest: false,
        ran: None,
        status: Status::Backlog,
        priority: Priority::Normal,
        created_by,
        watchers: Vec::new(),
        watching_threads: Vec::new(),
        parent: None,
        blocked_by: Vec::new(),
        asked: Vec::new(),
        unblocks_to: None,
        answered: Vec::new(),
        threads: TaskThreads::default(),
        remote: None,
        aliases: Vec::new(),
        remote_state: None,
        files: Vec::new(),
        documents: Vec::new(),
        outcome: None,
        idle: false,
        created: ticket.created,
        updated: ticket.updated,
        deleted: false,
        deletion_batch: None,
    }
}

/// What the host changed of `old`, as history entries by the host.
fn changes(host: Host, old: &Task, new: &Task) -> Vec<Entry> {
    let at = new.remote.as_ref().and_then(|remote| remote.remote_updated).unwrap_or(new.updated);
    let mut entries = Vec::new();
    let mut set = |field: Field, from: Value, to: Value| {
        if from != to {
            entries.push(host_entry(host, at, Change::Set { field, from, to }));
        }
    };
    set(Field::Title, json!(old.title), json!(new.title));
    set(Field::Purpose, json!(old.purpose), json!(new.purpose));
    set(Field::Priority, json!(old.priority), json!(new.priority));
    set(Field::Assignee, json!(old.assignee), json!(new.assignee));
    set(Field::Parent, json!(old.parent), json!(new.parent));
    set(Field::Project, json!(old.project), json!(new.project));
    set(Field::BlockedBy, json!(old.blocked_by), json!(new.blocked_by));
    if old.status != new.status {
        entries.push(host_entry(host, at, Change::Status { from: old.status, to: new.status, cause: None }));
    }
    if old.deleted != new.deleted {
        entries.push(host_entry(host, at, if new.deleted { Change::Deleted } else { Change::Restored }));
    }
    entries
}

fn store_comments(
    tx: &mut Tx<'_>,
    host: Host,
    conn: &Connection,
    people: &People,
    ids: &BTreeMap<String, TaskId>,
    pulled: &Pulled,
) -> Result<(), Refused> {
    if pulled.comments.is_empty() {
        return Ok(());
    }
    let pending = if host == Host::Linear { pending_comment_entries(tx)? } else { BTreeMap::new() };
    let mut by_issue: BTreeMap<&str, Vec<&PulledComment>> = BTreeMap::new();
    for comment in &pulled.comments {
        by_issue.entry(comment.issue.as_str()).or_default().push(comment);
    }
    for (issue, comments) in by_issue {
        let task = match ids.get(issue) {
            Some(id) => Some(*id),
            None => task_by_remote(&tx.read(), host, issue).map_err(invalid)?.map(|task| task.id),
        };
        let Some(task) = task else { continue };
        if host == Host::Linear {
            let scope = tx.read().get::<Task>(&task.key()).map_err(invalid)?.and_then(|task| task.remote?.scope);
            if !scope.is_some_and(|team| conn.scope.teams.contains(&team)) {
                continue;
            }
        }
        let key = task.key();
        let kept: Vec<HistoryEntry> =
            tx.read().filter("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)?;
        let mut fresh = Vec::new();
        for comment in comments {
            let known = kept.iter().find(|entry| {
                matches!(&entry.entry.change, Change::Comment { remote: Some(remote), .. }
                    if remote.id.as_deref() == Some(comment.id.as_str()))
                    || pending.get(&comment.id).is_some_and(|id| *id == entry.id())
            });
            if let Some(entry) = known {
                let accept = host != Host::Linear || apply_comment_body(tx, entry, &comment.body)?;
                let mut edited = entry.clone();
                if let Change::Comment { text, remote, .. } = &mut edited.entry.change {
                    if accept {
                        text.clone_from(&comment.body);
                    }
                    *remote = Some(RemoteId { id: Some(comment.id.clone()), url: comment.url.clone() });
                }
                if edited != *entry {
                    tx.put(&edited);
                }
                continue;
            }
            let actor = person_actor(people, comment.author.as_ref()).unwrap_or(Actor::Host { host });
            fresh.push(Entry {
                at: comment.created,
                actor,
                change: Change::Comment {
                    text: comment.body.clone(),
                    remote: Some(RemoteId { id: Some(comment.id.clone()), url: comment.url.clone() }),
                    for_operator: false,
                },
            });
        }
        append_history(tx, task, &fresh)?;
    }
    Ok(())
}

/// A ticket the host no longer returns: archived here, with a history entry.
fn archive(tx: &mut Tx<'_>, host: Host, remote_id: &str) -> Result<(), Refused> {
    let Some(mut task) = task_by_remote(&tx.read(), host, remote_id).map_err(invalid)?.filter(|task| !task.deleted)
    else {
        return Ok(());
    };
    task.deleted = true;
    let entry = host_entry(host, tx.now(), Change::Deleted);
    tx.put(&task);
    append_history(tx, task.id, &[entry])
}

#[cfg(test)]
mod tests;
