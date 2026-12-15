//! Linear projects and their updates, the push side: local edits become outbox effects in the
//! same transaction as the edit, and the connector's acknowledgements settle them. A project or
//! update without a Linear `remote` is local and queues nothing.
//!
//! Effects (all to the `linear` connector, all carrying the ids the client chose, so a send twice
//! is a duplicate Linear names):
//!
//! - `project.create`, `project.update` (one field each; archiving a project is its `archived`
//!   field, sent as `projectDelete` or `projectUnarchive`);
//! - `project_update.post`, `project_update.edit` (body or health), `project_update.delete`
//!   (`projectUpdateArchive`) and `project_update.restore` (`projectUpdateUnarchive`).

use ar_data::sync::RemoteField;
use ar_data::{Action, Actor, Effect, Entity, Reader, Refused, Tx};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::connection::{Connection, connection};
use crate::data::invalid;
use crate::model::{Party, Task};
use crate::project_updates::{Health, ProjectUpdate, ProjectUpdateId};
use crate::projects::{Project, ProjectId, ProjectStatus};
use crate::remote::{Host, Remote, RemoteId};
use crate::{NewProject, projects};

use super::PulledProject;
use super::linear_edits::{LINEAR, connected, decode, linear_account, rebase_next, resolve_team};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectField {
    Name,
    Description,
    Status,
    Lead,
    Start,
    Target,
    /// Archived here, deleted (in Linear's trash) there.
    Archived,
}

impl ProjectField {
    const ALL: [Self; 7] =
        [Self::Name, Self::Description, Self::Status, Self::Lead, Self::Start, Self::Target, Self::Archived];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Description => "Description",
            Self::Status => "Status",
            Self::Lead => "Lead",
            Self::Start => "Start date",
            Self::Target => "Target date",
            Self::Archived => "Archive",
        }
    }

    fn target(self, project: ProjectId) -> RemoteField {
        let field = match self {
            Self::Name => "name",
            Self::Description => "description",
            Self::Status => "status",
            Self::Lead => "lead",
            Self::Start => "start",
            Self::Target => "target",
            Self::Archived => "archived",
        };
        RemoteField::new::<Project>(project.key(), field)
    }

    fn local(self, project: &Project) -> Value {
        match self {
            Self::Name => json!(project.name),
            Self::Description => json!(project.description),
            Self::Status => json!(project.status),
            Self::Lead => json!(project.lead),
            Self::Start => json!(project.start.map(|date| date.to_string())),
            Self::Target => json!(project.target.map(|date| date.to_string())),
            Self::Archived => json!(project.archived),
        }
    }

    fn restore(self, project: &mut Project, previous: Value) -> Result<(), Refused> {
        let date = |value: Value| -> Result<Option<Date>, Refused> {
            let text: Option<String> = decode(value)?;
            text.map(|text| text.parse::<Date>().map_err(|error| Refused::Invalid(error.to_string()))).transpose()
        };
        match self {
            Self::Name => project.name = decode(previous)?,
            Self::Description => project.description = decode(previous)?,
            Self::Status => project.status = decode(previous)?,
            Self::Lead => project.lead = decode(previous)?,
            Self::Start => project.start = date(previous)?,
            Self::Target => project.target = date(previous)?,
            Self::Archived => project.archived = decode(previous)?,
        }
        Ok(())
    }

    /// What goes to Linear for the project's value; none when nothing can (a status with no
    /// Linear counterpart yet), and a refusal for a lead who can't be one there.
    fn outgoing(self, read: &Reader<'_>, project: &Project, conn: &Connection) -> Result<Option<Value>, Refused> {
        Ok(Some(match self {
            Self::Status => match conn.project_status_id(project.status) {
                Some(id) => json!(id),
                None => return Ok(None),
            },
            Self::Lead => match lead_account(read, project.lead.as_ref())? {
                Lead::Account(id) => json!(id),
                Lead::None => json!(null),
                Lead::Unknown => return Ok(None),
            },
            _ => self.local(project),
        }))
    }

    /// What Linear had when the edit was made, for the fields whose value isn't the local one.
    fn baseline(
        self,
        read: &Reader<'_>,
        project: &Project,
        baseline: Option<&ProjectBaseline>,
    ) -> Result<Value, Refused> {
        Ok(match self {
            Self::Status => json!(baseline.and_then(|baseline| baseline.status.clone())),
            Self::Lead => match baseline {
                Some(baseline) => json!(baseline.lead),
                None => match lead_account(read, project.lead.as_ref())? {
                    Lead::Account(id) => json!(id),
                    _ => json!(null),
                },
            },
            _ => self.local(project),
        })
    }

    pub(super) fn pulled(self, pulled: &PulledProject) -> Value {
        match self {
            Self::Name => json!(pulled.name),
            Self::Description => json!(pulled.description),
            Self::Status => json!(pulled.status.as_ref().map(|status| &status.id)),
            Self::Lead => json!(pulled.lead),
            Self::Start => json!(pulled.start),
            Self::Target => json!(pulled.target),
            Self::Archived => json!(pulled.archived),
        }
    }
}

enum Lead {
    Account(String),
    None,
    /// The operator before their account is known.
    Unknown,
}

fn lead_account(read: &Reader<'_>, lead: Option<&Party>) -> Result<Lead, Refused> {
    let operator = || match linear_account(read, crate::model::OPERATOR).map_err(invalid)? {
        Some(account) => Ok(Lead::Account(account)),
        None => Ok(Lead::Unknown),
    };
    match lead {
        None => Ok(Lead::None),
        // A bot is the operator on Linear, as a delegate is: the connection's account is sent.
        Some(Party::Bot { .. }) => operator(),
        Some(Party::Person { id }) if id == crate::model::OPERATOR => operator(),
        Some(Party::Person { id }) => match linear_account(read, id).map_err(invalid)? {
            Some(account) => Ok(Lead::Account(account)),
            None => Err(Refused::Invalid("Choose a teammate with a Linear account".into())),
        },
    }
}

/// Values of a project that can't be recovered from its fields: its status and lead as Linear
/// has them (ids), as last pulled or sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProjectBaseline {
    project: ProjectId,
    pub(super) status: Option<String>,
    pub(super) lead: Option<String>,
}

impl Entity for ProjectBaseline {
    const KIND: &'static str = "linear_project_baseline";

    fn id(&self) -> String {
        self.project.key()
    }
}

impl ProjectBaseline {
    pub(super) fn store(tx: &mut Tx<'_>, project: ProjectId, pulled: &PulledProject) -> Result<(), Refused> {
        let value =
            Self { project, status: pulled.status.as_ref().map(|status| status.id.clone()), lead: pulled.lead.clone() };
        if tx.read().get::<Self>(&project.key()).map_err(invalid)?.as_ref() != Some(&value) {
            tx.put(&value);
        }
        Ok(())
    }
}

/// A change to one field of a Linear project, as queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFieldEdit {
    pub project: ProjectId,
    /// Its id in Linear.
    pub remote: String,
    pub field: ProjectField,
    pub value: Value,
    pub was: Value,
    previous: Value,
    local: Value,
}

/// A project made here for Linear, sent with the id it already has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCreate {
    pub project: ProjectId,
    pub id: String,
    pub team: String,
    pub name: String,
    pub description: String,
    /// A status id.
    pub status: Option<String>,
    /// An account id.
    pub lead: Option<String>,
    pub start: Option<String>,
    pub target: Option<String>,
}

/// A written update posted here for Linear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePost {
    pub update: ProjectUpdateId,
    pub project: ProjectId,
    /// The project's id in Linear.
    pub project_remote: String,
    /// The update's id there, chosen here.
    pub id: String,
    pub body: String,
    pub health: Health,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateField {
    Body,
    Health,
}

impl UpdateField {
    fn name(self) -> &'static str {
        match self {
            Self::Body => "body",
            Self::Health => "health",
        }
    }

    fn target(self, update: ProjectUpdateId) -> RemoteField {
        RemoteField::new::<ProjectUpdate>(update.key(), self.name())
    }

    fn local(self, update: &ProjectUpdate) -> Value {
        match self {
            Self::Body => json!(update.body),
            Self::Health => json!(update.health),
        }
    }

    pub(super) fn pulled(self, body: &str, health: Health) -> Value {
        match self {
            Self::Body => json!(body),
            Self::Health => json!(health),
        }
    }
}

/// A change to an update's body or health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateEdit {
    pub update: ProjectUpdateId,
    pub project: ProjectId,
    /// The update's id in Linear.
    pub remote: String,
    pub field: UpdateField,
    pub value: Value,
    pub was: Value,
}

/// Archiving an update, or bringing it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateToggle {
    pub update: ProjectUpdateId,
    pub project: ProjectId,
    pub remote: String,
}

fn remote_of(project: &Project) -> Option<&Remote> {
    project.remote.as_ref().filter(|remote| remote.host == Host::Linear && remote.id.is_some())
}

/// The connection a Linear project syncs through, if it's on.
fn linked(read: &Reader<'_>, project: &Project) -> Result<Option<Connection>, ar_data::Error> {
    let Some(remote) = remote_of(project) else { return Ok(None) };
    Ok(connection(read, Host::Linear)?.filter(|conn| conn.on && conn.id == remote.connection))
}

/// Whether the connector may send what's about `project`, of remote id `remote`.
pub fn allow_send(read: &Reader<'_>, project: ProjectId, remote: &str) -> Result<bool, ar_data::Error> {
    let Some(found) = read.get::<Project>(&project.key())? else { return Ok(false) };
    if remote_of(&found).and_then(|r| r.id.as_deref()) != Some(remote) {
        return Ok(false);
    }
    Ok(linked(read, &found)?.is_some())
}

fn require_connection(read: &Reader<'_>, project: &Project) -> Result<Connection, Refused> {
    linked(read, project)
        .map_err(invalid)?
        .ok_or_else(|| Refused::NotAllowed("Turn Linear on in Settings → Integrations to change this project".into()))
}

/// The id a ticket's project has in Linear, if it's a Linear project of the ticket's connection.
pub(super) fn remote_project_id(read: &Reader<'_>, task: &Task, project: ProjectId) -> Result<Option<String>, Refused> {
    let Some(connection) = task.remote.as_ref().filter(|r| r.host == Host::Linear).map(|r| &r.connection) else {
        return Ok(None);
    };
    Ok(read
        .get::<Project>(&project.key())
        .map_err(invalid)?
        .and_then(|project| project.remote)
        .filter(|remote| remote.host == Host::Linear && &remote.connection == connection)
        .and_then(|remote| remote.id))
}

/// Queues what changed from `before` to `after` of a Linear project, one effect a field.
pub(crate) fn queue_project(tx: &mut Tx<'_>, before: &Project, after: &Project) -> Result<(), Refused> {
    let Some(remote) = remote_of(after) else { return Ok(()) };
    let archiving = before.archived != after.archived;
    let mut changed = ProjectField::ALL
        .into_iter()
        .filter(|field| (*field == ProjectField::Archived) == archiving)
        .filter(|field| field.local(before) != field.local(after))
        .peekable();
    if changed.peek().is_none() {
        return Ok(());
    }
    let conn = require_connection(&tx.read(), after)?;
    for field in changed {
        let Some(value) = field.outgoing(&tx.read(), after, &conn)? else { continue };
        let target = field.target(after.id);
        let edits = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?;
        let was = if let Some(last) = edits.last() {
            last.value.clone()
        } else {
            let baseline = tx.read().get::<ProjectBaseline>(&after.id.key()).map_err(invalid)?;
            field.baseline(&tx.read(), before, baseline.as_ref())?
        };
        if value == was {
            continue;
        }
        let edit = ProjectFieldEdit {
            project: after.id,
            remote: remote.id.clone().unwrap_or_default(),
            field,
            value: value.clone(),
            was,
            previous: field.local(before),
            local: field.local(after),
        };
        tx.sync_field_effect(LINEAR, "project.update", json!(edit), target, value);
    }
    Ok(())
}

/// Queues `project.create` for a project that carries the remote it gives it.
pub(crate) fn queue_create(tx: &mut Tx<'_>, project: &Project) -> Result<(), Refused> {
    let Some(remote) = remote_of(project) else { return Ok(()) };
    let conn = require_connection(&tx.read(), project)?;
    let lead = match lead_account(&tx.read(), project.lead.as_ref())? {
        Lead::Account(id) => Some(id),
        Lead::None | Lead::Unknown => None,
    };
    let create = ProjectCreate {
        project: project.id,
        id: remote.id.clone().unwrap_or_default(),
        team: remote.scope.clone().unwrap_or_default(),
        name: project.name.clone(),
        description: project.description.clone(),
        status: conn.project_status_id(project.status).map(str::to_owned),
        lead,
        start: project.start.map(|date| date.to_string()),
        target: project.target.map(|date| date.to_string()),
    };
    tx.effect(LINEAR, "project.create", json!(create));
    Ok(())
}

/// Checks a new project made for a host against its connection and gives it its id there.
pub(crate) fn resolve_new_host(read: &Reader<'_>, new: &mut NewProject) -> Result<Option<Remote>, Refused> {
    let Some(target) = new.host.as_deref() else { return Ok(None) };
    if target.host != Some(Host::Linear) {
        return Err(Refused::Invalid("Only Linear projects can be created on a host so far".into()));
    }
    let conn = connected(read)?;
    let team = resolve_team(&conn, &target.team)?;
    lead_account(read, new.lead.as_ref())?;
    Ok(Some(Remote {
        id: Some(uuid::Uuid::new_v4().to_string()),
        scope: Some(team.id.clone()),
        ..Remote::new(Host::Linear, &conn.id)
    }))
}

/// Moves a local project to Linear, into `team`, with the tickets of it that already are there.
pub(crate) fn move_to_linear(tx: &mut Tx<'_>, id: ProjectId, team: &str) -> Result<(), Refused> {
    let mut project = projects::require(&tx.read(), id)?;
    if let Some(remote) = &project.remote {
        return Err(Refused::NotAllowed(format!("{id} is already on {}", remote.host)));
    }
    if project.archived {
        return Err(Refused::NotAllowed(format!("{id} is archived: restore it first")));
    }
    let conn = connected(&tx.read())?;
    let team = resolve_team(&conn, team)?.id.clone();
    lead_account(&tx.read(), project.lead.as_ref())?;
    project.remote = Some(Remote {
        id: Some(uuid::Uuid::new_v4().to_string()),
        scope: Some(team),
        ..Remote::new(Host::Linear, &conn.id)
    });
    project.updated = tx.now();
    tx.put(&project);
    queue_create(tx, &project)?;
    // Its tickets that are in Linear already join it there; the others stay as they are.
    for task in projects::tickets(&tx.read(), id).map_err(invalid)? {
        super::linear_edits::queue_task_project(tx, &task)?;
    }
    // What was said here comes with it, oldest first.
    let mut updates = crate::project_updates::updates(&tx.read(), id).map_err(invalid)?;
    updates.reverse();
    for update in updates.iter().filter(|update| update.remote.is_none()) {
        queue_update(tx, None, update)?;
    }
    Ok(())
}

/// Queues what changed from `before` (none for a new one) to `after` of an update.
pub(crate) fn queue_update(
    tx: &mut Tx<'_>,
    before: Option<&ProjectUpdate>,
    after: &ProjectUpdate,
) -> Result<(), Refused> {
    let Some(project) = tx.read().get::<Project>(&after.project.key()).map_err(invalid)? else { return Ok(()) };
    let Some(remote) = remote_of(&project) else { return Ok(()) };
    let project_remote = remote.id.clone().unwrap_or_default();
    require_connection(&tx.read(), &project)?;
    let Some(before) = before else {
        let id = uuid::Uuid::new_v4().to_string();
        let mut update = after.clone();
        update.remote = Some(RemoteId { id: Some(id.clone()), url: None });
        tx.put(&update);
        let post = UpdatePost {
            update: after.id,
            project: project.id,
            project_remote,
            id,
            body: after.body.clone(),
            health: after.health,
        };
        tx.effect(LINEAR, "project_update.post", json!(post));
        return Ok(());
    };
    let Some(update_remote) = after.remote.as_ref().and_then(|remote| remote.id.clone()) else { return Ok(()) };
    if before.deleted != after.deleted {
        let toggle = UpdateToggle { update: after.id, project: project.id, remote: update_remote };
        if after.deleted.is_some() {
            tx.effect(LINEAR, "project_update.delete", json!(toggle));
        } else if !cancel_unsent_delete(tx, after.id)? {
            tx.effect(LINEAR, "project_update.restore", json!(toggle));
        }
        return Ok(());
    }
    for field in [UpdateField::Body, UpdateField::Health] {
        if field.local(before) == field.local(after) {
            continue;
        }
        let target = field.target(after.id);
        let edits = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?;
        let was = edits.last().map_or_else(|| field.local(before), |last| last.value.clone());
        let value = field.local(after);
        if value == was {
            continue;
        }
        let edit = UpdateEdit {
            update: after.id,
            project: project.id,
            remote: update_remote.clone(),
            field,
            value: value.clone(),
            was,
        };
        tx.sync_field_effect(LINEAR, "project_update.edit", json!(edit), target, value);
    }
    Ok(())
}

/// Takes back a delete that wasn't sent yet: then Restore sends nothing.
fn cancel_unsent_delete(tx: &mut Tx<'_>, update: ProjectUpdateId) -> Result<bool, Refused> {
    let rows = tx.read().unsent(LINEAR).map_err(invalid)?;
    let waiting = rows.iter().rev().find(|row| {
        row.effect.kind.starts_with("project_update.")
            && serde_json::from_value::<ProjectUpdateId>(row.effect.payload["update"].clone()).ok() == Some(update)
            && matches!(row.effect.kind.as_str(), "project_update.delete" | "project_update.restore")
    });
    match waiting {
        Some(row) if row.effect.kind == "project_update.delete" && !row.running => {
            Ok(tx.cancel_unsent(LINEAR, &row.effect.id))
        }
        _ => Ok(false),
    }
}

/// Whether the pulled value may replace the local one of a project's field.
pub(super) fn apply_project_field(
    tx: &mut Tx<'_>,
    project: ProjectId,
    pulled: &PulledProject,
    field: ProjectField,
) -> Result<bool, Refused> {
    let target = field.target(project);
    let Some(first) = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?.into_iter().next() else {
        return Ok(true);
    };
    let edit: ProjectFieldEdit = decode(first.payload)?;
    let value = field.pulled(pulled);
    // The edit went out already (the answer came back first), or Linear never changed it.
    if value == edit.was || value == edit.value {
        return Ok(false);
    }
    tx.reconcile_remote_field(&target, &value)?;
    Ok(true)
}

/// Whether the pulled value may replace the local one of an update's body or health.
pub(super) fn apply_update_field(
    tx: &mut Tx<'_>,
    update: ProjectUpdateId,
    field: UpdateField,
    value: &Value,
) -> Result<bool, Refused> {
    let target = field.target(update);
    let Some(first) = tx.unsent_field_edits(LINEAR, &target).map_err(invalid)?.into_iter().next() else {
        return Ok(true);
    };
    let edit: UpdateEdit = decode(first.payload)?;
    if *value == edit.was || *value == edit.value {
        return Ok(false);
    }
    tx.reconcile_remote_field(&target, value)?;
    Ok(true)
}

/// Whether a delete or restore of `update` waits to be sent: Linear's word on `archivedAt` doesn't
/// override it.
pub(super) fn archive_unsent(read: &Reader<'_>, update: ProjectUpdateId) -> Result<bool, Refused> {
    Ok(read.unsent(LINEAR).map_err(invalid)?.iter().any(|row| {
        matches!(row.effect.kind.as_str(), "project_update.delete" | "project_update.restore")
            && serde_json::from_value::<ProjectUpdateId>(row.effect.payload["update"].clone()).ok() == Some(update)
    }))
}

/// What the connector tells the app once Linear has taken a project or update change.
#[derive(Debug)]
pub enum LinearProjectAction {
    ProjectCreated {
        create: ProjectCreate,
        project: PulledProject,
    },
    ProjectSent {
        id: String,
        edit: ProjectFieldEdit,
    },
    UpdatePosted {
        post: UpdatePost,
        url: Option<String>,
    },
    UpdateSent {
        id: String,
        edit: UpdateEdit,
    },
    /// An update archived or brought back: nothing more to record.
    UpdateToggled,
}

impl Action for LinearProjectAction {
    fn name(&self) -> &'static str {
        "linear.sent"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Connector { name } if name == LINEAR) {
            return Err(Refused::NotAllowed("Only the Linear connector acknowledges what it sent".into()));
        }
        match self {
            Self::ProjectCreated { create, project } => project_created(tx, create, project),
            Self::ProjectSent { id, edit } => project_sent(tx, id, edit),
            Self::UpdatePosted { post, url } => update_posted(tx, post, url.as_deref()),
            Self::UpdateSent { id, edit } => tx.supersede_field_edits(&edit.field.target(edit.update), id),
            Self::UpdateToggled => Ok(()),
        }
    }
}

fn project_created(tx: &mut Tx<'_>, create: &ProjectCreate, pulled: &PulledProject) -> Result<(), Refused> {
    let Some(mut project) = tx.read().get::<Project>(&create.project.key()).map_err(invalid)? else { return Ok(()) };
    let Some(remote) = project.remote.as_mut().filter(|remote| remote.id.as_deref() == Some(&create.id)) else {
        return Ok(());
    };
    remote.url.clone_from(&pulled.url);
    remote.remote_updated = Some(pulled.updated);
    remote.synced = Some(tx.now());
    tx.put(&project);
    tx.put(&ProjectBaseline { project: project.id, status: create.status.clone(), lead: create.lead.clone() });
    Ok(())
}

fn project_sent(tx: &mut Tx<'_>, id: &str, edit: &ProjectFieldEdit) -> Result<(), Refused> {
    tx.supersede_field_edits(&edit.field.target(edit.project), id)?;
    if let Some(mut baseline) = tx.read().get::<ProjectBaseline>(&edit.project.key()).map_err(invalid)? {
        match edit.field {
            ProjectField::Status => baseline.status = decode(edit.value.clone())?,
            ProjectField::Lead => baseline.lead = decode(edit.value.clone())?,
            _ => return Ok(()),
        }
        tx.put(&baseline);
    }
    Ok(())
}

fn update_posted(tx: &mut Tx<'_>, post: &UpdatePost, url: Option<&str>) -> Result<(), Refused> {
    let Some(mut update) = tx.read().get::<ProjectUpdate>(&post.update.key()).map_err(invalid)? else { return Ok(()) };
    if let Some(remote) = update.remote.as_mut().filter(|remote| remote.id.as_deref() == Some(&post.id)) {
        remote.url = url.map(str::to_owned);
        tx.put(&update);
    }
    Ok(())
}

/// The effects of Linear still waiting that are about project `project`.
fn unsent_of(read: &Reader<'_>, project: ProjectId) -> Result<Vec<ar_data::sync::Unsent>, Refused> {
    Ok(read
        .unsent(LINEAR)
        .map_err(invalid)?
        .into_iter()
        .filter(|row| {
            row.effect.kind.starts_with("project")
                && serde_json::from_value::<ProjectId>(row.effect.payload["project"].clone()).ok() == Some(project)
        })
        .collect())
}

/// Gives up on creating the project in Linear: it stays here, local, and what waited behind its
/// creation is dropped (a ticket's change of project, a new issue's project, its updates' sends).
pub(super) fn keep_local(tx: &mut Tx<'_>, id: &str, payload: &Value) -> Result<(), Refused> {
    let create: ProjectCreate = decode(payload.clone())?;
    let rows = unsent_of(&tx.read(), create.project)?;
    if rows.iter().any(|row| row.running && row.effect.id != id) {
        return Err(Refused::NotAllowed("A change to this project is being sent. Try again once it finishes".into()));
    }
    for row in rows {
        tx.discard_unsent(LINEAR, &row.effect.id)?;
    }
    // Tickets waiting to say they're in it stop doing so.
    for row in tx.read().unsent(LINEAR).map_err(invalid)? {
        let mut payload = row.effect.payload.clone();
        match row.effect.kind.as_str() {
            "issue.update" if payload["field"] == "project" && payload["value"] == create.id.as_str() => {
                tx.discard_unsent(LINEAR, &row.effect.id)?;
            }
            "issue.create" if payload["project"] == create.id.as_str() => {
                payload["project"] = Value::Null;
                tx.rebase_field_edit(LINEAR, &row.effect.id, &payload)?;
            }
            _ => {}
        }
    }
    let mut project = projects::require(&tx.read(), create.project)?;
    project.remote = None;
    project.updated = tx.now();
    tx.put(&project);
    tx.delete::<ProjectBaseline>(&project.id.key());
    for mut update in crate::project_updates::updates(&tx.read(), create.project).map_err(invalid)? {
        if update.remote.take().is_some() {
            tx.put(&update);
        }
    }
    Ok(())
}

/// Takes back a change that won't be sent: puts the local value back.
pub(super) fn undo(tx: &mut Tx<'_>, id: &str, kind: &str, payload: &Value) -> Result<(), Refused> {
    match kind {
        "project.update" => {
            let edit: ProjectFieldEdit = decode(payload.clone())?;
            if !rebase_next(tx, &edit.field.target(edit.project), id, payload)? {
                let mut project = projects::require(&tx.read(), edit.project)?;
                if edit.field.local(&project) == edit.local {
                    edit.field.restore(&mut project, edit.previous)?;
                    project.updated = tx.now();
                    tx.put(&project);
                }
            }
        }
        "project_update.edit" => {
            let edit: UpdateEdit = decode(payload.clone())?;
            if !rebase_next(tx, &edit.field.target(edit.update), id, payload)?
                && let Some(mut update) = tx.read().get::<ProjectUpdate>(&edit.update.key()).map_err(invalid)?
            {
                match edit.field {
                    UpdateField::Body => update.body = decode(edit.was)?,
                    UpdateField::Health => update.health = decode(edit.was)?,
                }
                tx.put(&update);
            }
        }
        "project_update.delete" | "project_update.restore" => {
            let toggle: UpdateToggle = decode(payload.clone())?;
            if let Some(mut update) = tx.read().get::<ProjectUpdate>(&toggle.update.key()).map_err(invalid)? {
                update.deleted = (kind == "project_update.restore").then(|| tx.now());
                tx.put(&update);
            }
        }
        // Giving up on posting it is keeping it here: what waited behind it is dropped.
        "project_update.post" => {
            let post: UpdatePost = decode(payload.clone())?;
            for row in tx.read().unsent(LINEAR).map_err(invalid)? {
                if row.effect.id != id
                    && row.effect.kind.starts_with("project_update.")
                    && serde_json::from_value::<ProjectUpdateId>(row.effect.payload["update"].clone()).ok()
                        == Some(post.update)
                {
                    tx.discard_unsent(LINEAR, &row.effect.id)?;
                }
            }
            if let Some(mut update) = tx.read().get::<ProjectUpdate>(&post.update.key()).map_err(invalid)? {
                update.remote = None;
                tx.put(&update);
            }
        }
        _ => return Err(Refused::Invalid("Unknown Linear change".into())),
    }
    Ok(())
}

/// How a failed project or update effect is named: `P-3 · Status`.
pub fn change_label(read: &Reader<'_>, effect: &Effect) -> Result<Option<String>, ar_data::Error> {
    let project = serde_json::from_value::<ProjectId>(effect.payload["project"].clone()).ok();
    let Some(project) = project.filter(|_| effect.kind.starts_with("project")) else { return Ok(None) };
    let name = read.get::<Project>(&project.key())?.map_or_else(|| project.to_string(), |found| found.name);
    let what = match effect.kind.as_str() {
        "project.update" => serde_json::from_value::<ProjectFieldEdit>(effect.payload.clone())
            .ok()
            .map_or("Edit", |edit| edit.field.label()),
        "project.create" => "New project",
        "project_update.post" => "New update",
        "project_update.edit" => "Update edit",
        "project_update.delete" => "Update deleted",
        "project_update.restore" => "Update restored",
        _ => "Edit",
    };
    Ok(Some(format!("{name} · {what}")))
}

/// The status a pulled project's status type is.
pub(super) fn status_of_kind(kind: &str) -> Option<ProjectStatus> {
    crate::connection::ProjectStatusDef { id: String::new(), name: String::new(), kind: kind.to_owned(), position: 0 }
        .status()
}
