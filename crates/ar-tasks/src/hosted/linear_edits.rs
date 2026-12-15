//! Translate local ticket edits to Linear values and keep the outbox and the
//! optimistic ticket in the same transaction.

use ar_data::sync::RemoteField;
use ar_data::{Action, Actor, Effect, Entity, Error, Reader, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::connection::{Connection, StateMap, connection};
use crate::data::{HistoryEntry, append_history, invalid};
use crate::history::Change;
use crate::model::{Assignee, Party, Priority, RemoteState, Status, Task, TaskId};
use crate::people::Person;
use crate::remote::{Host, Remote, RemoteId};

use super::PulledTicket;

pub(super) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Refused> {
    serde_json::from_value(value).map_err(|error| Refused::Invalid(error.to_string()))
}

pub(super) const LINEAR: &str = "linear";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueField {
    Title,
    Description,
    State,
    Priority,
    Assignee,
    Parent,
    /// The project it's in. Only a project of the same Linear connection is sent.
    Project,
    /// Deleted here, archived there.
    Archived,
}

impl IssueField {
    const ALL: [Self; 8] = [
        Self::Title,
        Self::Description,
        Self::State,
        Self::Priority,
        Self::Assignee,
        Self::Parent,
        Self::Project,
        Self::Archived,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Description => "Description",
            Self::State => "Status",
            Self::Priority => "Priority",
            Self::Assignee => "Assignee",
            Self::Parent => "Parent",
            Self::Project => "Project",
            Self::Archived => "Archive",
        }
    }

    fn target(self, task: TaskId) -> RemoteField {
        let field = match self {
            Self::Title => "title",
            Self::Description => "description",
            Self::State => "status",
            Self::Priority => "priority",
            Self::Assignee => "assignee",
            Self::Parent => "parent",
            Self::Project => "project",
            Self::Archived => "deleted",
        };
        RemoteField::new::<Task>(task.key(), field)
    }

    fn local(self, task: &Task) -> Value {
        match self {
            Self::Title => json!(task.title),
            Self::Description => json!(task.purpose),
            Self::State => json!(task.status),
            Self::Priority => json!(task.priority),
            Self::Assignee => json!(task.assignee),
            Self::Parent => json!(task.parent),
            Self::Project => json!(task.project),
            Self::Archived => json!(task.deleted),
        }
    }

    fn previous(self, task: &Task) -> Value {
        if self == Self::State {
            json!(PreviousStatus {
                status: task.status,
                asked: task.asked.clone(),
                answered: task.answered.clone(),
                unblocks_to: task.unblocks_to,
            })
        } else {
            self.local(task)
        }
    }

    fn restore(self, task: &mut Task, previous: Value) -> Result<(), Refused> {
        match self {
            Self::Title => task.title = decode(previous)?,
            Self::Description => task.purpose = decode(previous)?,
            Self::State => {
                let previous: PreviousStatus = decode(previous)?;
                if previous.status == Status::Blocked {
                    task.asked = previous.asked;
                    task.answered = previous.answered;
                    task.unblocks_to = previous.unblocks_to;
                } else if task.status == Status::Blocked || !previous.status.is_open() {
                    task.asked.clear();
                    task.answered.clear();
                    task.unblocks_to = None;
                }
                task.status = previous.status;
            }
            Self::Priority => task.priority = decode(previous)?,
            Self::Assignee => task.assignee = decode(previous)?,
            Self::Parent => task.parent = decode(previous)?,
            Self::Project => task.project = decode(previous)?,
            Self::Archived => task.deleted = decode(previous)?,
        }
        Ok(())
    }

    fn outgoing(self, read: &Reader<'_>, task: &Task, map: Option<&StateMap>) -> Result<Option<Value>, Refused> {
        Ok(Some(match self {
            Self::State => {
                let Some(state) = map.and_then(|map| map.outgoing(task.status)) else { return Ok(None) };
                json!(state)
            }
            Self::Priority => json!(priority(task.priority)),
            Self::Assignee => {
                // The operator before their account is known: what a bot is delegated stays here.
                let unknown = matches!(&task.assignee, Assignee::Person { id } if task.delegate.is_some()
                    && linear_account(read, id).map_err(invalid)?.is_none());
                if unknown {
                    return Ok(None);
                }
                json!(assignee(read, &task.assignee)?)
            }
            Self::Parent => {
                let parent = remote_parent(read, task).map_err(invalid)?;
                if task.parent.is_some() && parent.is_none() {
                    return Err(Refused::Invalid("Choose a parent from the same Linear connection".into()));
                }
                json!(parent)
            }
            // A project of another host, or a local one, isn't sent (it stays here).
            Self::Project => match task.project {
                None => json!(null),
                Some(project) => match super::linear_projects::remote_project_id(read, task, project)? {
                    Some(id) => json!(id),
                    None => return Ok(None),
                },
            },
            Self::Title | Self::Description | Self::Archived => self.local(task),
        }))
    }

    fn baseline(self, read: &Reader<'_>, task: &Task, baseline: Option<&IssueBaseline>) -> Result<Value, Refused> {
        Ok(match self {
            Self::State => json!(task.remote_state.as_ref().map(|state| &state.id)),
            Self::Priority => json!(baseline.map_or_else(|| priority(task.priority), |baseline| baseline.priority)),
            Self::Assignee => {
                if let Some(baseline) = baseline {
                    json!(baseline.assignee)
                } else {
                    let account = if let Assignee::Person { id } = &task.assignee {
                        linear_account(read, id).map_err(invalid)?
                    } else {
                        None
                    };
                    json!(account)
                }
            }
            Self::Parent => match baseline {
                Some(baseline) => json!(baseline.parent),
                None => json!(remote_parent(read, task).map_err(invalid)?),
            },
            Self::Project => match baseline {
                Some(baseline) => json!(baseline.project),
                None => match task.project {
                    Some(project) => json!(super::linear_projects::remote_project_id(read, task, project)?),
                    None => json!(null),
                },
            },
            Self::Title | Self::Description | Self::Archived => self.local(task),
        })
    }

    pub(super) fn pulled(self, ticket: &PulledTicket) -> Value {
        match self {
            Self::Title => json!(ticket.title),
            Self::Description => json!(ticket.description),
            Self::State => json!(ticket.state.as_ref().map(|state| &state.id)),
            Self::Priority => json!(ticket.priority),
            Self::Assignee => json!(ticket.assignee),
            Self::Parent => json!(ticket.parent),
            Self::Project => json!(ticket.project),
            Self::Archived => json!(ticket.archived),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PreviousStatus {
    status: Status,
    asked: Vec<Party>,
    answered: Vec<Party>,
    unblocks_to: Option<Status>,
}

/// Values that can't be recovered from the ticket's fields. An issue without
/// priority looks Normal here, and a person or parent can be outside the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct IssueBaseline {
    task: TaskId,
    priority: u8,
    assignee: Option<String>,
    parent: Option<String>,
    /// The project's id in Linear.
    #[serde(default)]
    project: Option<String>,
}

impl Entity for IssueBaseline {
    const KIND: &'static str = "linear_issue_baseline";

    fn id(&self) -> String {
        self.task.key()
    }
}

impl IssueBaseline {
    /// The project Linear last said the ticket is in (outer none: no baseline yet).
    #[allow(clippy::option_option)]
    pub(super) fn project_of(read: &Reader<'_>, task: TaskId) -> Result<Option<Option<String>>, Refused> {
        Ok(read.get::<Self>(&task.key()).map_err(invalid)?.map(|baseline| baseline.project))
    }

    pub(super) fn store(tx: &mut Tx<'_>, task: TaskId, ticket: &PulledTicket) -> Result<(), Refused> {
        let value = Self {
            task,
            priority: ticket.priority,
            assignee: ticket.assignee.clone(),
            parent: ticket.parent.clone(),
            project: ticket.project.clone(),
        };
        if tx.read().get::<Self>(&task.key()).map_err(invalid)?.as_ref() != Some(&value) {
            tx.put(&value);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueEdit {
    pub task: TaskId,
    pub issue: String,
    pub field: IssueField,
    pub value: Value,
    pub was: Value,
    /// Local values for restoring the edit without another pull.
    previous: Value,
    local: Value,
    /// On older tickets the first pull may be the first time we learn the raw priority.
    #[serde(default)]
    unknown_priority: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentCreate {
    pub task: TaskId,
    pub issue: String,
    pub entry: String,
    pub body: String,
    /// A unique namespace avoids ID collisions between devices with the same outbox sequence.
    pub namespace: uuid::Uuid,
}

impl CommentCreate {
    /// Linear requires v4 format. Hash the effect ID in the queued namespace
    /// and set the format bits without introducing new randomness.
    pub fn remote_id(&self, effect: &Effect) -> uuid::Uuid {
        let hash = uuid::Uuid::new_v5(&self.namespace, effect.id.as_bytes());
        uuid::Builder::from_random_bytes(*hash.as_bytes()).into_uuid()
    }
}

/// A ticket made here for Linear: sent with the id it already has, so a second send is a
/// duplicate Linear names and a pull that finds it first lands on the same row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCreate {
    pub task: TaskId,
    /// Its id there: the client's UUID, also in the ticket's `remote.id`.
    pub id: String,
    pub team: String,
    pub title: String,
    pub description: String,
    /// None for a status Linear has no state for (Planning, Blocked): the team's first state.
    pub state: Option<String>,
    pub priority: u8,
    /// An account id.
    pub assignee: Option<String>,
    /// The parent's id there, when it's in Linear too.
    pub parent: Option<String>,
    /// The project's id there, when it's a Linear project of the same connection.
    #[serde(default)]
    pub project: Option<String>,
}

/// Matches a create that reached Linear but whose acknowledgement was interrupted.
pub(super) fn pending_comment_entries(tx: &Tx<'_>) -> Result<BTreeMap<String, String>, Refused> {
    tx.read()
        .unsent(LINEAR)
        .map_err(invalid)?
        .into_iter()
        .filter(|row| row.effect.kind == "comment.create")
        .map(|row| {
            let create: CommentCreate = decode(row.effect.payload.clone())?;
            Ok((create.remote_id(&row.effect).to_string(), create.entry))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentEdit {
    pub task: TaskId,
    pub issue: String,
    pub entry: String,
    pub comment: String,
    pub value: String,
    pub was: String,
}

fn remote(task: &Task) -> Option<&Remote> {
    task.remote.as_ref().filter(|remote| remote.host == Host::Linear)
}

fn linked(read: &Reader<'_>, task: &Task) -> Result<Option<Connection>, Error> {
    let Some(remote) = remote(task).filter(|remote| remote.id.is_some()) else { return Ok(None) };
    Ok(connection(read, Host::Linear)?.filter(|conn| {
        conn.on
            && conn.id == remote.connection
            && remote.scope.as_ref().is_some_and(|team| conn.scope.teams.contains(team))
    }))
}

pub fn connection_on(read: &Reader<'_>, task: &Task) -> Result<bool, Error> {
    Ok(linked(read, task)?.is_some())
}

fn require_connection(read: &Reader<'_>, task: &Task) -> Result<Connection, Refused> {
    linked(read, task).map_err(invalid)?.ok_or_else(|| {
        Refused::NotAllowed("Enable this ticket’s Linear team in Settings → Integrations to edit it".into())
    })
}

pub(super) fn linear_account(read: &Reader<'_>, id: &str) -> Result<Option<String>, Error> {
    Ok(read.get::<Person>(id)?.and_then(|mut person| person.accounts.remove(&Host::Linear)).map(|account| account.id))
}

fn assignee(read: &Reader<'_>, assignee: &Assignee) -> Result<Option<String>, Refused> {
    let invalid_account = || Refused::Invalid("Choose a teammate with a Linear account".into());
    match assignee {
        Assignee::Unassigned => Ok(None),
        Assignee::Person { id } => linear_account(read, id).map_err(invalid)?.map(Some).ok_or_else(invalid_account),
        Assignee::Bot { .. } => Err(invalid_account()),
    }
}

fn remote_parent(read: &Reader<'_>, task: &Task) -> Result<Option<String>, Error> {
    let Some(parent) = task.parent else { return Ok(None) };
    let connection = remote(task).map(|remote| &remote.connection);
    Ok(read
        .get::<Task>(&parent.key())?
        .and_then(|parent| parent.remote)
        .filter(|remote| remote.host == Host::Linear && Some(&remote.connection) == connection)
        .and_then(|remote| remote.id))
}

fn priority(priority: Priority) -> u8 {
    match priority {
        Priority::Urgent => 1,
        Priority::High => 2,
        Priority::Normal => 3,
        Priority::Low => 4,
    }
}

pub(crate) fn queue_issue(tx: &mut Tx<'_>, before: &Task, task: &Task) -> Result<(), Refused> {
    let Some(remote) = remote(task) else { return Ok(()) };
    // Deleting or restoring sends only that; what else changed with it (subtasks let go of their parent)
    // goes with the archived ticket.
    let archiving = before.deleted != task.deleted;
    let mut changed = IssueField::ALL
        .into_iter()
        .filter(|field| (*field == IssueField::Archived) == archiving)
        .filter(|field| field.local(before) != field.local(task))
        .peekable();
    if changed.peek().is_none() {
        return Ok(());
    }
    let conn = require_connection(&tx.read(), task)?;
    let map = remote.scope.as_ref().and_then(|team| conn.states.get(team));
    for field in changed {
        let Some(value) = field.outgoing(&tx.read(), task, map)? else { continue };
        let target = field.target(task.id);
        let edits = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?;
        let baseline = tx.read().get::<IssueBaseline>(&task.id.key()).map_err(invalid)?;
        let (was, unknown_priority) = match edits.last() {
            Some(last) => (last.value.clone(), false),
            None => (
                field.baseline(&tx.read(), before, baseline.as_ref())?,
                field == IssueField::Priority && baseline.is_none() && before.priority == Priority::Normal,
            ),
        };
        if value == was {
            continue;
        }
        let edit = IssueEdit {
            task: task.id,
            issue: remote.id.clone().unwrap_or_default(),
            field,
            value: value.clone(),
            was,
            previous: field.previous(before),
            local: field.local(task),
            unknown_priority,
        };
        tx.sync_field_effect(LINEAR, "issue.update", json!(edit), target, value);
    }
    Ok(())
}

/// Queues the ticket's project to Linear, as when its project moves there after it.
pub(crate) fn queue_task_project(tx: &mut Tx<'_>, task: &Task) -> Result<(), Refused> {
    if remote(task).is_none_or(|remote| remote.id.is_none()) {
        return Ok(());
    }
    let field = IssueField::Project;
    require_connection(&tx.read(), task)?;
    let Some(value) = field.outgoing(&tx.read(), task, None)? else { return Ok(()) };
    let target = field.target(task.id);
    let edits = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?;
    let baseline = tx.read().get::<IssueBaseline>(&task.id.key()).map_err(invalid)?;
    let was = match edits.last() {
        Some(last) => last.value.clone(),
        None => json!(baseline.and_then(|baseline| baseline.project)),
    };
    if value == was {
        return Ok(());
    }
    let edit = IssueEdit {
        task: task.id,
        issue: remote(task).and_then(|remote| remote.id.clone()).unwrap_or_default(),
        field,
        value: value.clone(),
        was,
        previous: field.local(task),
        local: field.local(task),
        unknown_priority: false,
    };
    tx.sync_field_effect(LINEAR, "issue.update", json!(edit), target, value);
    Ok(())
}

/// Queues `issue.create` for `task`, which carries the remote the create gives it.
pub(crate) fn queue_create(tx: &mut Tx<'_>, task: &Task) -> Result<(), Refused> {
    let Some(remote) = remote(task) else { return Ok(()) };
    let conn = require_connection(&tx.read(), task)?;
    let team = remote.scope.clone().unwrap_or_default();
    let state = conn.states.get(&team).and_then(|map| map.outgoing(task.status)).map(str::to_owned);
    let read = tx.read();
    let account = match &task.assignee {
        // The operator before their account is known: nothing to send, as when a bot is delegated.
        Assignee::Person { id }
            if task.assignee.is_operator() && linear_account(&read, id).map_err(invalid)?.is_none() =>
        {
            None
        }
        other => assignee(&read, other)?,
    };
    let create = IssueCreate {
        task: task.id,
        id: remote.id.clone().unwrap_or_default(),
        team,
        title: task.title.clone(),
        description: task.purpose.clone(),
        state,
        priority: priority(task.priority),
        assignee: account,
        parent: remote_parent(&read, task).map_err(invalid)?,
        project: match task.project {
            Some(project) => super::linear_projects::remote_project_id(&read, task, project)?,
            None => None,
        },
    };
    if task.parent.is_some() && create.parent.is_none() {
        return Err(Refused::Invalid("Its parent must be in Linear too".into()));
    }
    tx.effect(LINEAR, "issue.create", json!(create));
    Ok(())
}

/// A team's id, key or name (any case) among those the connection has on.
pub(super) fn resolve_team<'a>(conn: &'a Connection, text: &str) -> Result<&'a crate::connection::Team, Refused> {
    let on = || conn.teams.iter().filter(|team| conn.scope.teams.contains(&team.id));
    let text = text.trim();
    if text.is_empty() {
        let mut teams = on();
        return match (teams.next(), teams.next()) {
            (Some(only), None) => Ok(only),
            (None, _) => Err(Refused::NotAllowed("Turn on a Linear team in Settings → Integrations".into())),
            _ => Err(Refused::Invalid(format!(
                "Name the Linear team: {}",
                on().map(|team| team.key.as_str()).collect::<Vec<_>>().join(", ")
            ))),
        };
    }
    on().find(|team| team.id == text || team.key.eq_ignore_ascii_case(text) || team.name.eq_ignore_ascii_case(text))
        .ok_or_else(|| {
            let names: Vec<&str> = on().map(|team| team.key.as_str()).collect();
            if names.is_empty() {
                Refused::NotAllowed("Turn on a Linear team in Settings → Integrations".into())
            } else {
                Refused::Invalid(format!("{text} isn't a Linear team that's on: {}", names.join(", ")))
            }
        })
}

pub(super) fn connected(read: &Reader<'_>) -> Result<Connection, Refused> {
    connection(read, Host::Linear)
        .map_err(invalid)?
        .filter(|conn| conn.on)
        .ok_or_else(|| Refused::NotAllowed("Connect Linear in Settings → Integrations".into()))
}

/// The people a ticket on Linear can be assigned: a teammate needs an account there.
fn assignable(read: &Reader<'_>, assignee: &Assignee) -> Result<(), Refused> {
    match assignee {
        Assignee::Person { id } if id != crate::model::OPERATOR => linear_account(read, id)
            .map_err(invalid)?
            .map(|_| ())
            .ok_or_else(|| Refused::Invalid("Choose a teammate with a Linear account".into())),
        _ => Ok(()),
    }
}

/// Fills in where a new ticket made for a host goes (its connection, team and the id it has
/// there), or refuses with what to do about it.
pub(crate) fn resolve_new_host(
    read: &Reader<'_>,
    tasks: &crate::Tasks,
    new: &mut crate::NewTask,
) -> Result<(), crate::tasks::Refused> {
    use crate::tasks::Refused as Rejected;
    let Some(target) = new.host.as_mut() else { return Ok(()) };
    let refuse = |refused: Refused| match refused {
        Refused::NotAllowed(why) => Rejected::NotAllowed(why),
        other => Rejected::Invalid(other.to_string()),
    };
    if target.host != Some(Host::Linear) {
        return Err(Rejected::Invalid("Only Linear tickets can be created on a host so far".into()));
    }
    let conn = connected(read).map_err(refuse)?;
    let team = resolve_team(&conn, &target.team).map_err(refuse)?;
    assignable(read, &new.assignee).map_err(refuse)?;
    if let Some(parent) = new.parent {
        let same = tasks
            .get(parent)
            .and_then(|task| task.remote.as_ref())
            .is_some_and(|remote| remote.host == Host::Linear && remote.connection == conn.id && remote.id.is_some());
        if !same {
            return Err(Rejected::Invalid("Its parent must be in Linear too".into()));
        }
    }
    target.team.clone_from(&team.id);
    target.connection.clone_from(&conn.id);
    target.id = uuid::Uuid::new_v4().to_string();
    Ok(())
}

/// Whether a comment goes to Linear: the operator's own do, and so do a bot's or
/// agent's that the operator asked to have posted. The rest stay local.
fn sent_to_host(actor: &crate::Actor, for_operator: bool) -> bool {
    for_operator || matches!(actor, crate::Actor::Operator)
}

pub(crate) fn queue_comment(tx: &mut Tx<'_>, task: &Task, entry: &HistoryEntry) -> Result<(), Refused> {
    let (Some(remote), Change::Comment { text, for_operator, .. }) = (remote(task), &entry.entry.change) else {
        return Ok(());
    };
    if !sent_to_host(&entry.entry.actor, *for_operator) {
        return Ok(());
    }
    require_connection(&tx.read(), task)?;
    let effect = CommentCreate {
        task: task.id,
        issue: remote.id.clone().unwrap_or_default(),
        entry: entry.id(),
        body: text.clone(),
        namespace: uuid::Uuid::new_v4(),
    };
    tx.effect(LINEAR, "comment.create", json!(effect));
    Ok(())
}

/// Whether the pulled field may replace the local value.
pub(super) fn apply_issue_field(
    tx: &mut Tx<'_>,
    task: TaskId,
    ticket: &PulledTicket,
    field: IssueField,
) -> Result<bool, Refused> {
    let target = field.target(task);
    let Some(first) = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?.into_iter().next() else {
        return Ok(true);
    };
    let edit: IssueEdit = decode(first.payload)?;
    let value = field.pulled(ticket);
    let unchanged = if edit.unknown_priority {
        tx.read()
            .get::<IssueBaseline>(&task.key())
            .map_err(invalid)?
            .map_or_else(|| value == edit.was || value == 0, |baseline| value == baseline.priority)
    } else {
        value == edit.was
    };
    // Linear already has the state this edit sends (it went out before the answer came back): the
    // ticket keeps its status, which may be one Linear has no state of its own for (Planning).
    let sent_already = field == IssueField::State && value == edit.value;
    if unchanged || sent_already {
        return Ok(false);
    }
    tx.reconcile_remote_field(&target, &value)?;
    Ok(true)
}

pub(crate) fn remap_status(
    tx: &mut Tx<'_>,
    team: &str,
    state: &str,
    previous: Status,
    status: Status,
) -> Result<(), Refused> {
    let tasks = tx
        .read()
        .filter::<Task>(
            "json_extract(body, '$.remote.host') = 'linear'
         AND json_extract(body, '$.remote.scope') = ?2 AND json_extract(body, '$.remote_state.id') = ?3",
            &[&team, &state],
        )
        .map_err(invalid)?;
    for mut task in tasks {
        if task.status == previous
            && tx.unsent_field_edits(LINEAR, &IssueField::State.target(task.id)).map_err(invalid)?.is_empty()
        {
            task.status = status;
            tx.put(&task);
        }
    }
    Ok(())
}

fn comment_target(entry: &str) -> RemoteField {
    RemoteField::new::<HistoryEntry>(entry, "body")
}

pub(super) fn apply_comment_body(tx: &mut Tx<'_>, entry: &HistoryEntry, body: &str) -> Result<bool, Refused> {
    let target = comment_target(&entry.id());
    if let Some(first) = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?.first() {
        let value = json!(body);
        if value == first.payload["was"] {
            return Ok(false);
        }
        tx.reconcile_remote_field(&target, &value)?;
    }
    Ok(true)
}

pub fn can_edit_comment(task: &Task, entry: &crate::history::Entry) -> bool {
    remote(task).is_some()
        && matches!(entry.change, Change::Comment { remote: Some(ref remote), .. } if remote.id.is_some())
        && matches!(entry.actor, crate::Actor::Operator | crate::Actor::Agent { .. } | crate::Actor::Bot { .. })
}

/// Actions for local edits and acknowledgements outside the ticket operation itself.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum LinearEditAction {
    EditComment {
        task: TaskId,
        n: u64,
        body: String,
    },
    Retry {
        id: String,
    },
    Discard {
        id: String,
    },
    IssueSent {
        id: String,
        edit: IssueEdit,
    },
    CommentCreated {
        create: CommentCreate,
        remote: RemoteId,
    },
    CommentSent {
        id: String,
        edit: CommentEdit,
    },
    /// Linear made the ticket: the connector's answer to `issue.create`.
    IssueCreated {
        create: IssueCreate,
        issue: PulledTicket,
    },
    /// Gives up on creating the ticket in Linear: it stays here, local, and what waited
    /// behind its creation is dropped.
    KeepLocal {
        id: String,
    },
    /// Moves a local ticket to Linear, to `team` (an id, key or name).
    MoveToLinear {
        task: TaskId,
        team: String,
    },
}

impl Action for LinearEditAction {
    fn name(&self) -> &'static str {
        match self {
            Self::EditComment { .. } => "linear.comment_edit",
            Self::Retry { .. } => "linear.retry",
            Self::Discard { .. } => "linear.discard",
            Self::IssueSent { .. }
            | Self::CommentCreated { .. }
            | Self::CommentSent { .. }
            | Self::IssueCreated { .. } => "linear.sent",
            Self::KeepLocal { .. } => "linear.keep_local",
            Self::MoveToLinear { .. } => "linear.move",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let is_ack = matches!(
            self,
            Self::IssueSent { .. } | Self::CommentCreated { .. } | Self::CommentSent { .. } | Self::IssueCreated { .. }
        );
        let allowed = if is_ack {
            matches!(tx.actor(), Actor::Connector { name } if name == LINEAR)
        } else {
            matches!(tx.actor(), Actor::Operator | Actor::App)
        };
        if !allowed {
            return Err(Refused::NotAllowed("This Linear action isn't available to this actor".into()));
        }
        match self {
            Self::EditComment { task, n, body } => edit_comment(tx, *task, *n, body),
            Self::Retry { id } => tx.retry_unsent(LINEAR, id),
            Self::Discard { id } => discard(tx, id),
            Self::IssueSent { id, edit } => issue_sent(tx, id, edit),
            Self::CommentCreated { create, remote } => comment_created(tx, create, remote),
            Self::CommentSent { id, edit } => tx.supersede_field_edits(&comment_target(&edit.entry), id),
            Self::IssueCreated { create, issue } => issue_created(tx, create, issue),
            Self::KeepLocal { id } => keep_local(tx, id),
            Self::MoveToLinear { task, team } => move_to_linear(tx, *task, team),
        }
    }
}

fn ticket(read: &Reader<'_>, id: TaskId) -> Result<Task, Refused> {
    read.get::<Task>(&id.key()).map_err(invalid)?.ok_or_else(|| Refused::NotFound("This ticket is gone".into()))
}

fn edit_comment(tx: &mut Tx<'_>, id: TaskId, n: u64, body: &str) -> Result<(), Refused> {
    let task = ticket(&tx.read(), id)?;
    require_connection(&tx.read(), &task)?;
    let key = format!("{}.{n:08}", id.key());
    let mut entry = tx
        .read()
        .get::<HistoryEntry>(&key)
        .map_err(invalid)?
        .filter(|entry| can_edit_comment(&task, &entry.entry))
        .ok_or_else(|| Refused::NotAllowed("Only comments posted by this account can be edited".into()))?;
    let Change::Comment { text, remote: Some(comment), .. } = &mut entry.entry.change else { return Ok(()) };
    let value = body.trim().to_owned();
    if value.is_empty() {
        return Err(Refused::Invalid("A comment needs text".into()));
    }
    if value == *text {
        return Ok(());
    }
    let edit = CommentEdit {
        task: id,
        issue: remote(&task).and_then(|remote| remote.id.clone()).unwrap_or_default(),
        entry: key.clone(),
        comment: comment.id.clone().unwrap_or_default(),
        value,
        was: text.clone(),
    };
    text.clone_from(&edit.value);
    tx.put(&entry);
    tx.sync_field_effect(LINEAR, "comment.update", json!(edit), comment_target(&key), json!(edit.value));
    Ok(())
}

fn issue_sent(tx: &mut Tx<'_>, id: &str, edit: &IssueEdit) -> Result<(), Refused> {
    tx.supersede_field_edits(&edit.field.target(edit.task), id)?;
    let Some(mut task) = tx.read().get::<Task>(&edit.task.key()).map_err(invalid)? else { return Ok(()) };
    let Some(remote) = remote(&task).filter(|remote| remote.id.as_deref() == Some(&edit.issue)) else { return Ok(()) };
    if edit.field == IssueField::State {
        let conn = connection(&tx.read(), Host::Linear).map_err(invalid)?;
        let state = conn
            .as_ref()
            .and_then(|conn| conn.states.get(remote.scope.as_ref()?))
            .and_then(|map| map.state(edit.value.as_str()?));
        task.remote_state = state.map(|state| RemoteState {
            id: state.id.clone(),
            name: state.name.clone(),
            color: state.color.clone(),
        });
        tx.put(&task);
    }
    if let Some(mut baseline) = tx.read().get::<IssueBaseline>(&edit.task.key()).map_err(invalid)? {
        match edit.field {
            IssueField::Priority => baseline.priority = decode(edit.value.clone())?,
            IssueField::Assignee => baseline.assignee = decode(edit.value.clone())?,
            IssueField::Parent => baseline.parent = decode(edit.value.clone())?,
            IssueField::Project => baseline.project = decode(edit.value.clone())?,
            _ => return Ok(()),
        }
        tx.put(&baseline);
    }
    Ok(())
}

fn issue_created(tx: &mut Tx<'_>, create: &IssueCreate, issue: &PulledTicket) -> Result<(), Refused> {
    let Some(mut task) = tx.read().get::<Task>(&create.task.key()).map_err(invalid)? else { return Ok(()) };
    let Some(remote) = task.remote.as_mut().filter(|remote| remote.id.as_deref() == Some(&create.id)) else {
        return Ok(());
    };
    remote.key = Some(issue.key.clone());
    remote.url.clone_from(&issue.url);
    remote.remote_updated = Some(issue.updated);
    remote.synced = Some(tx.now());
    // The state it was made in; its status stays what it is here (Planning and Blocked have no state).
    task.remote_state = issue.state.as_ref().map(|state| RemoteState {
        id: state.id.clone(),
        name: state.name.clone(),
        color: state.color.clone(),
    });
    tx.put(&task);
    tx.put(&IssueBaseline {
        task: task.id,
        priority: create.priority,
        assignee: create.assignee.clone(),
        parent: create.parent.clone(),
        project: create.project.clone(),
    });
    Ok(())
}

/// Every unsent effect of Linear that is about `task`.
fn unsent_of(read: &Reader<'_>, task: TaskId) -> Result<Vec<ar_data::sync::Unsent>, Refused> {
    Ok(read
        .unsent(LINEAR)
        .map_err(invalid)?
        .into_iter()
        .filter(|row| serde_json::from_value::<TaskId>(row.effect.payload["task"].clone()).ok() == Some(task))
        .collect())
}

fn keep_local(tx: &mut Tx<'_>, id: &str) -> Result<(), Refused> {
    let unsent = tx
        .read()
        .unsent_effect(LINEAR, id)
        .map_err(invalid)?
        .filter(|row| row.effect.kind == "issue.create")
        .ok_or_else(|| Refused::NotFound("This ticket is no longer waiting to be created".into()))?;
    let create: IssueCreate = decode(unsent.effect.payload)?;
    let rows = unsent_of(&tx.read(), create.task)?;
    if rows.iter().any(|row| row.running) {
        return Err(Refused::NotAllowed("A change to this ticket is being sent. Try again once it finishes".into()));
    }
    for row in rows {
        tx.discard_unsent(LINEAR, &row.effect.id)?;
    }
    let mut task = ticket(&tx.read(), create.task)?;
    task.remote = None;
    task.remote_state = None;
    let own = task.id.to_string();
    task.aliases.retain(|alias| *alias != own);
    // A bot's delegate is its assignee again where nothing is shared with a host.
    if let Some(Party::Bot { id }) = task.delegate.take() {
        task.assignee = Assignee::Bot { id };
    }
    task.updated = tx.now();
    tx.put(&task);
    tx.delete::<IssueBaseline>(&task.id.key());
    Ok(())
}

fn move_to_linear(tx: &mut Tx<'_>, id: TaskId, team: &str) -> Result<(), Refused> {
    let mut task = ticket(&tx.read(), id)?;
    if let Some(remote) = &task.remote {
        return Err(Refused::NotAllowed(format!("{} is already on {}", task.key(), remote.host)));
    }
    if task.deleted {
        return Err(Refused::NotAllowed(format!("{} is deleted: restore it first", task.id)));
    }
    let conn = connected(&tx.read())?;
    let team = resolve_team(&conn, team)?.id.clone();
    assignable(&tx.read(), &task.assignee)?;
    task.aliases.push(task.id.to_string());
    task.remote = Some(Remote {
        id: Some(uuid::Uuid::new_v4().to_string()),
        scope: Some(team),
        ..Remote::new(Host::Linear, &conn.id)
    });
    // A bot is handed the ticket here and Linear shows the operator, as for a ticket made there.
    if let Assignee::Bot { id } = task.assignee.clone() {
        task.assignee = Assignee::operator();
        task.delegate = Some(Party::Bot { id });
    }
    task.updated = tx.now();
    tx.put(&task);
    queue_create(tx, &task)?;
    // What was said here comes with it, in order.
    let rows: Vec<HistoryEntry> =
        tx.read().filter("json_extract(body, '$.task') = ?2", &[&task.id.key()]).map_err(invalid)?;
    let mut comments: Vec<&HistoryEntry> =
        rows.iter().filter(|row| matches!(row.entry.change, Change::Comment { remote: None, .. })).collect();
    comments.sort_by_key(|row| row.n);
    for row in comments {
        queue_comment(tx, &task, row)?;
    }
    Ok(())
}

fn comment_created(tx: &mut Tx<'_>, create: &CommentCreate, remote: &RemoteId) -> Result<(), Refused> {
    if let Some(mut entry) = tx.read().get::<HistoryEntry>(&create.entry).map_err(invalid)?
        && let Change::Comment { remote: saved, .. } = &mut entry.entry.change
    {
        *saved = Some(remote.clone());
        tx.put(&entry);
    }
    Ok(())
}

/// A following edit relied on this change. Preserve its optimistic value and
/// make its baseline and undo value skip the discarded change.
pub(super) fn rebase_next(tx: &mut Tx<'_>, target: &RemoteField, id: &str, payload: &Value) -> Result<bool, Refused> {
    let edits = tx.unsent_field_edits(LINEAR, target).map_err(invalid)?;
    if edits.iter().any(|edit| edit.running) {
        return Err(Refused::NotAllowed("A change to this field is being sent. Try again once it finishes".into()));
    }
    let Some(next) = edits.iter().skip_while(|edit| edit.id != id).nth(1) else { return Ok(false) };
    let mut changed = next.payload.clone();
    changed["was"] = payload["was"].clone();
    if let Some(previous) = payload.get("previous") {
        changed["previous"] = previous.clone();
        changed["unknown_priority"] = payload["unknown_priority"].clone();
    }
    tx.rebase_field_edit(LINEAR, &next.id, &changed)?;
    Ok(true)
}

fn discard(tx: &mut Tx<'_>, id: &str) -> Result<(), Refused> {
    let unsent = tx
        .read()
        .unsent_effect(LINEAR, id)
        .map_err(invalid)?
        .ok_or_else(|| Refused::NotFound("This change is no longer waiting".into()))?;
    let payload = unsent.effect.payload;
    match unsent.effect.kind.as_str() {
        "issue.update" => {
            let edit: IssueEdit = decode(payload.clone())?;
            if !rebase_next(tx, &edit.field.target(edit.task), id, &payload)? {
                let mut task = ticket(&tx.read(), edit.task)?;
                if edit.field.local(&task) == edit.local {
                    let before = task.clone();
                    edit.field.restore(&mut task, edit.previous)?;
                    task.updated = tx.now();
                    tx.put(&task);
                    let mut history = super::changes(Host::Linear, &before, &task);
                    for entry in &mut history {
                        entry.actor = crate::Actor::Operator;
                        entry.at = tx.now();
                    }
                    append_history(tx, task.id, &history)?;
                }
            }
        }
        "comment.update" => {
            let edit: CommentEdit = decode(payload.clone())?;
            if !rebase_next(tx, &comment_target(&edit.entry), id, &payload)?
                && let Some(mut entry) = tx.read().get::<HistoryEntry>(&edit.entry).map_err(invalid)?
                && let Change::Comment { text, .. } = &mut entry.entry.change
            {
                *text = edit.was;
                tx.put(&entry);
            }
        }
        // Preserve the comment in local history when the user gives up sending it.
        "comment.create" => {}
        // Giving up on creating it is keeping it here.
        "issue.create" => return keep_local(tx, id),
        "project.create" => return super::linear_projects::keep_local(tx, id, &payload),
        kind if kind.starts_with("project") => super::linear_projects::undo(tx, id, kind, &payload)?,
        _ => return Err(Refused::Invalid("Unknown Linear change".into())),
    }
    tx.discard_unsent(LINEAR, id)
}
