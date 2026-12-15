//! Project updates, as in Linear: a written update on a project with a health. The project's
//! current health is its latest update's. Local for now; a hosted project's updates come with
//! the integrations (`projectUpdateCreate`, `projectUpdateUpdate` and `projectUpdateDelete`).

use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use ar_data::{Action, Entity, Error, Reader, Refused, Tx};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::Role;
use crate::data::acts_as;
use crate::model::{Party, number, strip_key};
use crate::projects::{self, ProjectId};
use crate::remote::RemoteId;

/// An update's id: `PU-3` as people and agents write it, stored as [`Self::key`], `pu3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectUpdateId(pub u64);

impl ProjectUpdateId {
    /// What comes before the number where it's shown: `PU-3`.
    pub const PREFIX: &str = "PU-";

    /// How the store keys it: `pu3`.
    pub fn key(self) -> String {
        format!("pu{}", self.0)
    }

    /// The update a word of text names: `PU-3` in any case, or `pu3`; not a bare number.
    pub fn named(word: &str) -> Option<Self> {
        let word = word.trim();
        let digits = strip_key(word, Self::PREFIX)
            .or_else(|| word.strip_prefix(['p', 'P']).and_then(|rest| rest.strip_prefix(['u', 'U'])))?;
        number(digits).filter(|number| *number > 0).map(Self)
    }
}

impl fmt::Display for ProjectUpdateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::PREFIX, self.0)
    }
}

impl FromStr for ProjectUpdateId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        Self::named(text).ok_or_else(|| format!("{text} isn't a project update id, such as PU-3"))
    }
}

impl Serialize for ProjectUpdateId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.key())
    }
}

impl<'de> Deserialize<'de> for ProjectUpdateId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// How a project is doing: Linear's `onTrack`, `atRisk` and `offTrack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    OnTrack,
    AtRisk,
    OffTrack,
}

impl Health {
    pub const ALL: [Self; 3] = [Self::OnTrack, Self::AtRisk, Self::OffTrack];

    pub fn label(self) -> &'static str {
        match self {
            Self::OnTrack => "On track",
            Self::AtRisk => "At risk",
            Self::OffTrack => "Off track",
        }
    }

    /// The name the tools and the store use: `at_risk`.
    pub fn name(self) -> &'static str {
        match self {
            Self::OnTrack => "on_track",
            Self::AtRisk => "at_risk",
            Self::OffTrack => "off_track",
        }
    }

    /// The health a word names: `at_risk`, or what the app shows (`At risk`), in any case.
    pub fn parse(word: &str) -> Option<Self> {
        let word = word.trim();
        Self::ALL.into_iter().find(|health| {
            health.name().eq_ignore_ascii_case(word)
                || health.label().eq_ignore_ascii_case(word)
                || word.eq_ignore_ascii_case(&health.name().replace('_', "-"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectUpdate {
    pub id: ProjectUpdateId,
    pub project: ProjectId,
    pub author: Party,
    /// What's written (markdown).
    pub body: String,
    pub health: Health,
    /// Unix seconds.
    pub created: i64,
    /// When it was last changed, unset until it first is (Linear's `editedAt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited: Option<i64>,
    /// When it was deleted, unset while it's there. A deleted update stays stored (a host's is
    /// removed from there by the sync) and every reader leaves it out; restoring clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<i64>,
    /// Its identity on its project's host; none for an update of a local project. The host is
    /// the project's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteId>,
}

impl Entity for ProjectUpdate {
    const KIND: &'static str = "project_update";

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
    const KIND: &'static str = "project_update_counter";

    fn id(&self) -> String {
        "next".into()
    }
}

/// The kinds a view of the updates follows.
pub const KINDS: &[&str] = &[ProjectUpdate::KIND, Counter::KIND];

#[derive(Debug)]
pub enum Op {
    Post {
        project: ProjectId,
        body: String,
        health: Health,
    },
    /// `None` leaves a field as it is.
    Edit {
        id: ProjectUpdateId,
        body: Option<String>,
        health: Option<Health>,
    },
    /// Hides it, as deleted.
    Delete(ProjectUpdateId),
    /// Brings a deleted one back.
    Restore(ProjectUpdateId),
}

/// A change to the updates, for `role`, which the action's actor must be. Anyone may edit or
/// delete any update.
#[derive(Debug)]
pub struct ProjectUpdateAction {
    role: Role,
    op: Op,
    done: Mutex<Option<ProjectUpdateId>>,
}

impl ProjectUpdateAction {
    pub fn new(role: Role, op: Op) -> Self {
        Self { role, op, done: Mutex::new(None) }
    }

    /// The update it made, changed or deleted, once committed.
    pub fn take(&self) -> Option<ProjectUpdateId> {
        self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }
}

impl Action for ProjectUpdateAction {
    fn name(&self) -> &'static str {
        match self.op {
            Op::Post { .. } => "project_update.post",
            Op::Edit { .. } => "project_update.edit",
            Op::Delete(_) => "project_update.delete",
            Op::Restore(_) => "project_update.restore",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !acts_as(tx.actor(), &self.role) {
            return Err(Refused::NotAllowed("The project update action must use the caller's role".into()));
        }
        let before = match &self.op {
            Op::Edit { id, .. } | Op::Delete(id) | Op::Restore(id) => {
                tx.read().get::<ProjectUpdate>(&id.key()).map_err(invalid)?
            }
            Op::Post { .. } => None,
        };
        let id = match &self.op {
            Op::Post { project, body, health } => post(tx, &self.role, *project, body, *health)?,
            Op::Edit { id, body, health } => edit(tx, *id, body.as_deref(), *health)?,
            Op::Delete(id) => delete(tx, *id)?,
            Op::Restore(id) => restore(tx, *id)?,
        };
        // What changed goes to its project's host, in the same transaction.
        if let Some(after) = tx.read().get::<ProjectUpdate>(&id.key()).map_err(invalid)? {
            linear::queue_update(tx, before.as_ref(), &after)?;
        }
        *self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        Ok(())
    }
}

/// Who writes as `role`: a bot as itself; the operator, and an agent or the app for them.
fn author(role: &Role) -> Party {
    match role {
        Role::Bot { id } => Party::Bot { id: id.clone() },
        Role::Operator | Role::App | Role::Agent { .. } => Party::operator(),
    }
}

fn checked_body(body: &str) -> Result<String, Refused> {
    let body = body.trim();
    if body.is_empty() {
        return Err(Refused::Invalid("An update needs something written".into()));
    }
    Ok(body.to_owned())
}

fn post(
    tx: &mut Tx<'_>,
    role: &Role,
    project: ProjectId,
    body: &str,
    health: Health,
) -> Result<ProjectUpdateId, Refused> {
    projects::require(&tx.read(), project)?;
    let body = checked_body(body)?;
    let id = next_id(tx)?;
    tx.put(&ProjectUpdate {
        id,
        project,
        author: author(role),
        body,
        health,
        created: tx.now(),
        edited: None,
        deleted: None,
        remote: None,
    });
    Ok(id)
}

/// The next update's number.
pub(crate) fn next_id(tx: &mut Tx<'_>) -> Result<ProjectUpdateId, Refused> {
    let mut counter: Counter = tx.read().get("next").map_err(invalid)?.unwrap_or_default();
    let id = ProjectUpdateId(counter.next);
    counter.next = counter.next.checked_add(1).ok_or_else(|| Refused::Invalid("Number limit reached".into()))?;
    tx.put(&counter);
    Ok(id)
}

fn edit(
    tx: &mut Tx<'_>,
    id: ProjectUpdateId,
    body: Option<&str>,
    health: Option<Health>,
) -> Result<ProjectUpdateId, Refused> {
    let mut update = require(&tx.read(), id)?;
    let before = update.clone();
    if let Some(body) = body {
        update.body = checked_body(body)?;
    }
    if let Some(health) = health {
        update.health = health;
    }
    if update != before {
        update.edited = Some(tx.now());
        tx.put(&update);
    }
    Ok(id)
}

fn delete(tx: &mut Tx<'_>, id: ProjectUpdateId) -> Result<ProjectUpdateId, Refused> {
    let mut update = require(&tx.read(), id)?;
    update.deleted = Some(tx.now());
    tx.put(&update);
    Ok(id)
}

fn restore(tx: &mut Tx<'_>, id: ProjectUpdateId) -> Result<ProjectUpdateId, Refused> {
    let mut update = tx
        .read()
        .get::<ProjectUpdate>(&id.key())
        .map_err(invalid)?
        .ok_or_else(|| Refused::NotFound(format!("No project update {id}")))?;
    if update.deleted.take().is_some() {
        tx.put(&update);
    }
    Ok(id)
}

/// Update `id`, a deleted one counting as not there.
fn require(read: &Reader<'_>, id: ProjectUpdateId) -> Result<ProjectUpdate, Refused> {
    update(read, id).map_err(invalid)?.ok_or_else(|| Refused::NotFound(format!("No project update {id}")))
}

fn invalid(err: impl fmt::Display) -> Refused {
    Refused::Invalid(err.to_string())
}

/// Update `id`, if it's kept and not deleted.
pub fn update(read: &Reader<'_>, id: ProjectUpdateId) -> Result<Option<ProjectUpdate>, Error> {
    Ok(read.get::<ProjectUpdate>(&id.key())?.filter(|update| update.deleted.is_none()))
}

/// Every update not deleted, newest first.
pub fn all(read: &Reader<'_>) -> Result<Vec<ProjectUpdate>, Error> {
    let mut updates = read.filter::<ProjectUpdate>("json_extract(body, '$.deleted') IS NULL", &[])?;
    sort(&mut updates);
    Ok(updates)
}

/// The updates of `project` not deleted, newest first.
pub fn updates(read: &Reader<'_>, project: ProjectId) -> Result<Vec<ProjectUpdate>, Error> {
    let mut updates = read.filter::<ProjectUpdate>(
        "json_extract(body, '$.project') = ?2 AND json_extract(body, '$.deleted') IS NULL",
        &[&project.key()],
    )?;
    sort(&mut updates);
    Ok(updates)
}

/// Newest first: by when it was posted, then by number.
pub fn sort(updates: &mut [ProjectUpdate]) {
    updates.sort_by_key(|update| std::cmp::Reverse((update.created, update.id)));
}

/// The latest update of `project`.
pub fn latest(read: &Reader<'_>, project: ProjectId) -> Result<Option<ProjectUpdate>, Error> {
    Ok(updates(read, project)?.into_iter().next())
}

/// How `project` is doing: its latest update's health, if it has one.
pub fn health(read: &Reader<'_>, project: ProjectId) -> Result<Option<Health>, Error> {
    Ok(latest(read, project)?.map(|update| update.health))
}

/// The update a tool's argument names: `PU-3` or `pu3`.
pub fn resolve(read: &Reader<'_>, text: &str) -> Result<ProjectUpdateId, String> {
    let id = text.parse::<ProjectUpdateId>()?;
    match update(read, id) {
        Ok(Some(_)) => Ok(id),
        Ok(None) => Err(format!("No project update {id} (project_update_list shows a project's)")),
        Err(err) => Err(err.to_string()),
    }
}

use crate::hosted::linear_projects as linear;

#[cfg(test)]
mod tests;
