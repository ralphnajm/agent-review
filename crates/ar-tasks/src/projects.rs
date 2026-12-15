//! Projects, as in Linear: a named group of tickets with a lead, a status and dates. A ticket is
//! in one project at most ([`crate::Task::project`]). Local for now; hosted ones come with the
//! integrations.

use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use ar_data::{Action, Entity, Error, Reader, Refused, Tx};
use jiff::civil::Date;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::data::acts_as;
use crate::model::{Party, number, strip_key};
use crate::remote::{Host, Remote};
use crate::{NewHost, Role, Task};

/// A project's id: `P-3` as people and agents write it, stored as [`Self::key`], `p3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectId(pub u64);

impl ProjectId {
    /// What comes before the number where it's shown: `P-3`.
    pub const PREFIX: &str = "P-";

    /// How the store keys it, and what tickets say of it: `p3`.
    pub fn key(self) -> String {
        format!("p{}", self.0)
    }

    /// The project a word of text names: `P-3` in any case, or `p3`; not a bare number.
    pub fn named(word: &str) -> Option<Self> {
        let word = word.trim();
        let digits = strip_key(word, Self::PREFIX).or_else(|| word.strip_prefix(['p', 'P']))?;
        number(digits).filter(|number| *number > 0).map(Self)
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::PREFIX, self.0)
    }
}

impl FromStr for ProjectId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        Self::named(text).ok_or_else(|| format!("{text} isn't a project id, such as P-3"))
    }
}

impl Serialize for ProjectId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.key())
    }
}

impl<'de> Deserialize<'de> for ProjectId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// Where a project stands: Linear's states.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    #[default]
    Backlog,
    Planned,
    Started,
    Paused,
    Completed,
    Cancelled,
}

impl ProjectStatus {
    pub const ALL: [Self; 6] =
        [Self::Backlog, Self::Planned, Self::Started, Self::Paused, Self::Completed, Self::Cancelled];

    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::Planned => "Planned",
            Self::Started => "In progress",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
        }
    }

    /// The name the tools and the store use: `started`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Planned => "planned",
            Self::Started => "started",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether it's over: completed or cancelled.
    pub fn is_closed(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }

    /// The status a word names: `started`, or what the app shows (`In progress`), in any case.
    pub fn parse(word: &str) -> Option<Self> {
        let word = word.trim();
        Self::ALL.into_iter().find(|status| {
            status.name().eq_ignore_ascii_case(word)
                || status.label().eq_ignore_ascii_case(word)
                || word.eq_ignore_ascii_case(&status.name().replace('_', " "))
        })
    }
}

/// An optional calendar date, stored as `2027-01-15`.
mod dates {
    use super::{Date, Deserialize, Deserializer, Serializer};

    #[allow(clippy::ref_option, clippy::trivially_copy_pass_by_ref)]
    pub fn serialize<S: Serializer>(date: &Option<Date>, serializer: S) -> Result<S::Ok, S::Error> {
        match date {
            Some(date) => serializer.collect_str(date),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Date>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| text.parse().map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    /// What it's for (markdown).
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<Party>,
    #[serde(default)]
    pub status: ProjectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "dates")]
    pub start: Option<Date>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "dates")]
    pub target: Option<Date>,
    /// Unix seconds.
    pub created: i64,
    pub updated: i64,
    /// Hidden from the lists and pickers; its tickets keep it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// Where it lives when it isn't only here (Linear's project); none for a local one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Remote>,
}

impl Project {
    /// Whether it's on `host` through connection `connection`.
    pub fn is_on(&self, host: Host, connection: &str) -> bool {
        self.remote.as_ref().is_some_and(|remote| remote.host == host && remote.connection == connection)
    }
}

impl Entity for Project {
    const KIND: &'static str = "project";

    fn id(&self) -> String {
        self.id.key()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Counter {
    next: u64,
}

impl Default for Counter {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl Entity for Counter {
    const KIND: &'static str = "project_counter";

    fn id(&self) -> String {
        "next".into()
    }
}

/// A new project, as its creator describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewProject {
    pub name: String,
    pub description: String,
    pub lead: Option<Party>,
    pub status: ProjectStatus,
    pub start: Option<Date>,
    pub target: Option<Date>,
    /// The host it's created on, instead of here (the data layer resolves it).
    pub host: Option<Box<NewHost>>,
}

/// Changes to a project's fields; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectEdit {
    pub name: Option<String>,
    pub description: Option<String>,
    pub lead: Option<Option<Party>>,
    pub status: Option<ProjectStatus>,
    pub start: Option<Option<Date>>,
    pub target: Option<Option<Date>>,
}

#[derive(Debug)]
pub enum Op {
    Create(NewProject),
    Update {
        id: ProjectId,
        edit: ProjectEdit,
    },
    Archive(ProjectId),
    Restore(ProjectId),
    /// Moves a local project to Linear, to `team` (an id, key or name).
    MoveToLinear {
        id: ProjectId,
        team: String,
    },
}

/// A change to the projects, for `role`, which the action's actor must be.
#[derive(Debug)]
pub struct ProjectAction {
    role: Role,
    op: Op,
    done: Mutex<Option<ProjectId>>,
}

impl ProjectAction {
    pub fn new(role: Role, op: Op) -> Self {
        Self { role, op, done: Mutex::new(None) }
    }

    /// The project it made or changed, once committed.
    pub fn take(&self) -> Option<ProjectId> {
        self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }
}

impl Action for ProjectAction {
    fn name(&self) -> &'static str {
        match self.op {
            Op::Create(_) => "project.create",
            Op::Update { .. } => "project.update",
            Op::Archive(_) => "project.archive",
            Op::Restore(_) => "project.restore",
            Op::MoveToLinear { .. } => "project.move",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !acts_as(tx.actor(), &self.role) {
            return Err(Refused::NotAllowed("The project action must use the caller's role".into()));
        }
        let id = run(tx, &self.op)?;
        *self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        Ok(())
    }
}

fn run(tx: &mut Tx<'_>, op: &Op) -> Result<ProjectId, Refused> {
    let id = match op {
        Op::Create(new) => return create(tx, new),
        Op::Update { id, .. } | Op::Archive(id) | Op::Restore(id) | Op::MoveToLinear { id, .. } => *id,
    };
    let before = require(&tx.read(), id)?;
    match op {
        Op::Update { edit, .. } => update(tx, id, edit)?,
        Op::Archive(_) => set_archived(tx, id, true)?,
        Op::Restore(_) => set_archived(tx, id, false)?,
        Op::MoveToLinear { team, .. } => return linear::move_to_linear(tx, id, team).map(|()| id),
        Op::Create(_) => unreachable!(),
    };
    // What changed goes to its host, in the same transaction.
    let after = require(&tx.read(), id)?;
    linear::queue_project(tx, &before, &after)?;
    Ok(id)
}

/// The next project's number.
pub(crate) fn next_id(tx: &mut Tx<'_>) -> Result<ProjectId, Refused> {
    let mut counter: Counter = tx.read().get("next").map_err(invalid)?.unwrap_or_default();
    let id = ProjectId(counter.next);
    counter.next = counter.next.checked_add(1).ok_or_else(|| Refused::Invalid("Number limit reached".into()))?;
    tx.put(&counter);
    Ok(id)
}

fn create(tx: &mut Tx<'_>, new: &NewProject) -> Result<ProjectId, Refused> {
    let mut new = new.clone();
    let remote = linear::resolve_new_host(&tx.read(), &mut new)?;
    let name = checked_name(&tx.read(), &new.name, None, remote.as_ref())?;
    check_dates(new.start, new.target)?;
    let id = next_id(tx)?;
    let now = tx.now();
    let project = Project {
        id,
        name,
        description: new.description.clone(),
        lead: new.lead.clone(),
        status: new.status,
        start: new.start,
        target: new.target,
        created: now,
        updated: now,
        archived: false,
        remote,
    };
    tx.put(&project);
    linear::queue_create(tx, &project)?;
    Ok(id)
}

fn update(tx: &mut Tx<'_>, id: ProjectId, edit: &ProjectEdit) -> Result<ProjectId, Refused> {
    let mut project = require(&tx.read(), id)?;
    let before = project.clone();
    if let Some(name) = &edit.name {
        project.name = checked_name(&tx.read(), name, Some(id), project.remote.as_ref())?;
    }
    if let Some(description) = &edit.description {
        project.description.clone_from(description);
    }
    if let Some(lead) = &edit.lead {
        project.lead.clone_from(lead);
    }
    if let Some(status) = edit.status {
        project.status = status;
    }
    if let Some(start) = edit.start {
        project.start = start;
    }
    if let Some(target) = edit.target {
        project.target = target;
    }
    check_dates(project.start, project.target)?;
    if project != before {
        project.updated = tx.now();
        tx.put(&project);
    }
    Ok(id)
}

fn set_archived(tx: &mut Tx<'_>, id: ProjectId, archived: bool) -> Result<ProjectId, Refused> {
    let mut project = require(&tx.read(), id)?;
    if project.archived != archived {
        if !archived {
            // Back in the lists, its name must be free again.
            checked_name(&tx.read(), &project.name, Some(id), project.remote.as_ref())?;
        }
        project.archived = archived;
        project.updated = tx.now();
        tx.put(&project);
    }
    Ok(id)
}

/// `name` trimmed, if it's given and no other project of the same host and connection in the
/// lists has it (any case): a local project and a Linear one may share a name.
fn checked_name(
    read: &Reader<'_>,
    name: &str,
    own: Option<ProjectId>,
    remote: Option<&Remote>,
) -> Result<String, Refused> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Refused::Invalid("A project needs a name".into()));
    }
    let taken = read.all::<Project>().map_err(invalid)?.into_iter().any(|other| {
        let same_host =
            other.remote.as_ref().map(|r| (r.host, &r.connection)) == remote.map(|r| (r.host, &r.connection));
        same_host && !other.archived && Some(other.id) != own && other.name.to_lowercase() == name.to_lowercase()
    });
    if taken {
        return Err(Refused::Invalid(format!("There's already a project named {name}")));
    }
    Ok(name.to_owned())
}

fn check_dates(start: Option<Date>, target: Option<Date>) -> Result<(), Refused> {
    match (start, target) {
        (Some(start), Some(target)) if start > target => {
            Err(Refused::Invalid(format!("The start ({start}) is after the target ({target})")))
        }
        _ => Ok(()),
    }
}

pub(crate) fn require(read: &Reader<'_>, id: ProjectId) -> Result<Project, Refused> {
    read.get(&id.key()).map_err(invalid)?.ok_or_else(|| Refused::NotFound(format!("No project {id}")))
}

fn invalid(err: impl fmt::Display) -> Refused {
    Refused::Invalid(err.to_string())
}

/// Project `id`, including an archived one.
pub fn project(read: &Reader<'_>, id: ProjectId) -> Result<Option<Project>, Error> {
    read.get(&id.key())
}

/// The projects, those still in use first by status (started on top), then by name.
pub fn list(read: &Reader<'_>, include_archived: bool) -> Result<Vec<Project>, Error> {
    let mut projects = read.all::<Project>()?;
    projects.retain(|project| include_archived || !project.archived);
    sort(&mut projects);
    Ok(projects)
}

/// In the order the lists show: open ones before closed, started first, then by name.
pub fn sort(projects: &mut [Project]) {
    projects.sort_by_cached_key(|project| {
        let rank = match project.status {
            ProjectStatus::Started => 0,
            ProjectStatus::Paused => 1,
            ProjectStatus::Planned => 2,
            ProjectStatus::Backlog => 3,
            ProjectStatus::Completed => 4,
            ProjectStatus::Cancelled => 5,
        };
        (project.archived, rank, project.name.to_lowercase(), project.id)
    });
}

/// The project a tool's argument names: its id (`P-3`, `p3`) or its name, in any case. A name of
/// a project in the lists wins over an archived one's.
pub fn resolve(read: &Reader<'_>, text: &str) -> Result<ProjectId, String> {
    let text = text.trim();
    let projects = read.all::<Project>().map_err(|err| err.to_string())?;
    if let Some(id) = ProjectId::named(text)
        && projects.iter().any(|project| project.id == id)
    {
        return Ok(id);
    }
    let lower = text.to_lowercase();
    let by_name = |archived: bool| -> Vec<ProjectId> {
        projects
            .iter()
            .filter(|project| project.archived == archived && project.name.to_lowercase() == lower)
            .map(|project| project.id)
            .collect()
    };
    for found in [by_name(false), by_name(true)] {
        match found.as_slice() {
            [] => {}
            [only] => return Ok(*only),
            several => {
                let ids: Vec<String> = several.iter().map(ToString::to_string).collect();
                return Err(format!("Several projects are named {text:?}: use an id, {}", ids.join(", ")));
            }
        }
    }
    Err(format!("No project {text:?}: use a project's name or id, such as P-3 (project_list shows them)"))
}

/// The tickets in project `id`, deleted ones left out.
pub fn tickets(read: &Reader<'_>, id: ProjectId) -> Result<Vec<Task>, Error> {
    let found = read.filter::<Task>(
        "json_extract(body, '$.project') = ?2 AND json_extract(body, '$.deleted') IS NOT 1",
        &[&id.key()],
    )?;
    let mut refs: Vec<&Task> = found.iter().collect();
    crate::query::sort(&mut refs);
    Ok(refs.into_iter().cloned().collect())
}

use crate::hosted::linear_projects as linear;

#[cfg(test)]
mod tests;
