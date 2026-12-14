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

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Refused> {
    serde_json::from_value(value).map_err(|error| Refused::Invalid(error.to_string()))
}

const LINEAR: &str = "linear";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueField {
    Title,
    Description,
    State,
    Priority,
    Assignee,
    Parent,
}

impl IssueField {
    const ALL: [Self; 6] = [Self::Title, Self::Description, Self::State, Self::Priority, Self::Assignee, Self::Parent];

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Description => "Description",
            Self::State => "Status",
            Self::Priority => "Priority",
            Self::Assignee => "Assignee",
            Self::Parent => "Parent",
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
            Self::Assignee => json!(assignee(read, &task.assignee)?),
            Self::Parent => {
                let parent = remote_parent(read, task).map_err(invalid)?;
                if task.parent.is_some() && parent.is_none() {
                    return Err(Refused::Invalid("Choose a parent from the same Linear connection".into()));
                }
                json!(parent)
            }
            Self::Title | Self::Description => self.local(task),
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
            Self::Title | Self::Description => self.local(task),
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
}

impl Entity for IssueBaseline {
    const KIND: &'static str = "linear_issue_baseline";

    fn id(&self) -> String {
        self.task.key()
    }
}

impl IssueBaseline {
    pub(super) fn store(tx: &mut Tx<'_>, task: TaskId, ticket: &PulledTicket) -> Result<(), Refused> {
        let value =
            Self { task, priority: ticket.priority, assignee: ticket.assignee.clone(), parent: ticket.parent.clone() };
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

fn linear_account(read: &Reader<'_>, id: &str) -> Result<Option<String>, Error> {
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
    let mut changed = IssueField::ALL.into_iter().filter(|field| field.local(before) != field.local(task)).peekable();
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

pub(crate) fn queue_comment(tx: &mut Tx<'_>, task: &Task, entry: &HistoryEntry) -> Result<(), Refused> {
    let (Some(remote), Change::Comment { text, .. }) = (remote(task), &entry.entry.change) else { return Ok(()) };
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
#[derive(Debug)]
pub enum LinearEditAction {
    EditComment { task: TaskId, n: u64, body: String },
    Retry { id: String },
    Discard { id: String },
    IssueSent { id: String, edit: IssueEdit },
    CommentCreated { create: CommentCreate, remote: RemoteId },
    CommentSent { id: String, edit: CommentEdit },
}

impl Action for LinearEditAction {
    fn name(&self) -> &'static str {
        match self {
            Self::EditComment { .. } => "linear.comment_edit",
            Self::Retry { .. } => "linear.retry",
            Self::Discard { .. } => "linear.discard",
            Self::IssueSent { .. } | Self::CommentCreated { .. } | Self::CommentSent { .. } => "linear.sent",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let is_ack = matches!(self, Self::IssueSent { .. } | Self::CommentCreated { .. } | Self::CommentSent { .. });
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
    let Change::Comment { text, remote: Some(comment) } = &mut entry.entry.change else { return Ok(()) };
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
            _ => return Ok(()),
        }
        tx.put(&baseline);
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
fn rebase_next(tx: &mut Tx<'_>, target: &RemoteField, id: &str, payload: &Value) -> Result<bool, Refused> {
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
        _ => return Err(Refused::Invalid("Unknown Linear change".into())),
    }
    tx.discard_unsent(LINEAR, id)
}
