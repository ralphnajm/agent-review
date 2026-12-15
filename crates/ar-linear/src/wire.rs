//! Linear's answers, read into what `ar_tasks::hosted` stores. Anything the
//! answer lacks is left out rather than guessed: an issue without an id isn't one.

use std::collections::BTreeMap;

use ar_tasks::Health;
use ar_tasks::connection::ProjectStatusDef;
use ar_tasks::connection::WorkflowState;
use ar_tasks::hosted::{
    PulledComment, PulledPerson, PulledProject, PulledProjectStatus, PulledProjectUpdate, PulledTeam, PulledTicket,
};
use serde_json::Value;

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// An ISO time as Unix seconds.
pub fn seconds(value: &Value) -> Option<i64> {
    value.as_str()?.parse::<jiff::Timestamp>().ok().map(jiff::Timestamp::as_second)
}

/// Unix seconds as the ISO time Linear's filters take.
pub fn iso(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds).map_or_else(|_| "1970-01-01T00:00:00Z".to_owned(), |at| at.to_string())
}

fn nodes(value: &Value) -> impl Iterator<Item = &Value> {
    value["nodes"].as_array().into_iter().flatten()
}

pub fn person(user: &Value) -> Option<PulledPerson> {
    let id = text(&user["id"])?;
    let login = text(&user["displayName"]).filter(|name| !name.is_empty());
    let name = text(&user["name"]).filter(|name| !name.is_empty()).or_else(|| login.clone())?;
    Some(PulledPerson {
        id,
        name,
        login,
        email: text(&user["email"]).filter(|email| !email.is_empty()),
        avatar: text(&user["avatarUrl"]),
        url: text(&user["url"]),
    })
}

fn state(value: &Value) -> Option<WorkflowState> {
    Some(WorkflowState {
        id: text(&value["id"])?,
        name: text(&value["name"])?,
        kind: text(&value["type"]).unwrap_or_default(),
        color: text(&value["color"]),
    })
}

/// What a reference read found: the viewer and a page of users.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reference {
    pub viewer: Option<PulledPerson>,
    pub users: Vec<PulledPerson>,
    pub next_users: Option<String>,
}

/// Where the next page starts, when there is one.
fn next(info: &Value) -> Option<String> {
    if info["hasNextPage"].as_bool() == Some(true) { text(&info["endCursor"]) } else { None }
}

pub fn reference(data: &Value) -> Reference {
    Reference {
        viewer: person(&data["viewer"]),
        users: nodes(&data["users"]).filter_map(person).collect(),
        next_users: next(&data["users"]["pageInfo"]),
    }
}

/// A workflow state, the team it's of, and where it is in the team's order.
#[derive(Debug, PartialEq)]
pub struct Positioned {
    pub team: String,
    pub position: f64,
    pub state: WorkflowState,
}

/// A page of workflow states.
#[derive(Debug, Default, PartialEq)]
pub struct States {
    pub found: Vec<Positioned>,
    pub next: Option<String>,
}

pub fn states(data: &Value) -> States {
    let connection = &data["workflowStates"];
    let found = nodes(connection)
        .filter_map(|node| {
            Some(Positioned {
                team: text(&node["team"]["id"])?,
                position: node["position"].as_f64().unwrap_or(0.0),
                state: state(node)?,
            })
        })
        .collect();
    States { found, next: next(&connection["pageInfo"]) }
}

/// The teams' states, gathered from all the pages, each team's in Linear's order (its positions).
pub fn teams(found: Vec<Positioned>) -> Vec<PulledTeam> {
    let mut by_team: BTreeMap<String, Vec<(f64, WorkflowState)>> = BTreeMap::new();
    for Positioned { team, position, state } in found {
        by_team.entry(team).or_default().push((position, state));
    }
    by_team
        .into_iter()
        .map(|(id, mut states)| {
            states.sort_by(|a, b| a.0.total_cmp(&b.0));
            PulledTeam { id, states: states.into_iter().map(|(_, state)| state).collect() }
        })
        .collect()
}

/// A page of issues. Their comments are asked for apart.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Issues {
    pub tickets: Vec<PulledTicket>,
    /// Where the next page starts, when there is one.
    pub next: Option<String>,
}

fn comment(node: &Value) -> Option<PulledComment> {
    Some(PulledComment {
        id: text(&node["id"])?,
        issue: text(&node["issue"]["id"])?,
        url: text(&node["url"]),
        author: text(&node["user"]["id"]),
        body: text(&node["body"]).unwrap_or_default(),
        created: seconds(&node["createdAt"]).unwrap_or_default(),
    })
}

fn ticket(node: &Value) -> Option<PulledTicket> {
    let created = seconds(&node["createdAt"])?;
    Some(PulledTicket {
        id: text(&node["id"])?,
        key: text(&node["identifier"])?,
        url: text(&node["url"]),
        team: text(&node["team"]["id"])?,
        title: text(&node["title"]).unwrap_or_default(),
        description: text(&node["description"]).unwrap_or_default(),
        state: state(&node["state"]),
        assignee: text(&node["assignee"]["id"]),
        creator: text(&node["creator"]["id"]),
        subscribers: nodes(&node["subscribers"]).filter_map(|user| text(&user["id"])).collect(),
        priority: node["priority"].as_u64().and_then(|priority| u8::try_from(priority).ok()).unwrap_or(0),
        parent: text(&node["parent"]["id"]),
        // The relations pointing at it: those of type `blocks` come from an issue that blocks it.
        blocked_by: nodes(&node["inverseRelations"])
            .filter(|relation| relation["type"].as_str() == Some("blocks"))
            .filter_map(|relation| text(&relation["issue"]["id"]))
            .collect(),
        project: text(&node["project"]["id"]),
        previous_keys: node["previousIdentifiers"].as_array().into_iter().flatten().filter_map(text).collect(),
        created,
        updated: seconds(&node["updatedAt"]).unwrap_or(created),
        archived: node["archivedAt"].is_string() || node["trashed"].as_bool() == Some(true),
    })
}

/// An issue as a mutation or a lookup answers with it.
pub fn issue(node: &Value) -> Option<PulledTicket> {
    ticket(node)
}

pub fn issues(data: &Value) -> Issues {
    let connection = &data["issues"];
    let mut page = Issues::default();
    for node in nodes(connection) {
        let Some(found) = ticket(node) else { continue };
        page.tickets.push(found);
    }
    page.next = next(&connection["pageInfo"]);
    page
}

/// A page of comments, changed since a time.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Comments {
    pub comments: Vec<PulledComment>,
    pub next: Option<String>,
    /// The newest change seen, in Unix seconds.
    pub newest: Option<i64>,
}

pub fn comments(data: &Value) -> Comments {
    let connection = &data["comments"];
    Comments {
        comments: nodes(connection).filter_map(comment).collect(),
        next: next(&connection["pageInfo"]),
        newest: nodes(connection).filter_map(|node| seconds(&node["updatedAt"])).max(),
    }
}

/// A page of project statuses.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProjectStatuses {
    pub found: Vec<ProjectStatusDef>,
    pub next: Option<String>,
}

// A position is a small number Linear keeps as a float: it only orders the statuses.
#[allow(clippy::cast_possible_truncation)]
pub fn project_statuses(data: &Value) -> ProjectStatuses {
    let connection = &data["projectStatuses"];
    let found = nodes(connection)
        .filter_map(|node| {
            Some(ProjectStatusDef {
                id: text(&node["id"])?,
                name: text(&node["name"]).unwrap_or_default(),
                kind: text(&node["type"])?,
                position: node["position"].as_f64().map_or(0, |position| position.round() as i64),
            })
        })
        .collect();
    ProjectStatuses { found, next: next(&connection["pageInfo"]) }
}

/// A project as a query or a mutation answers with it. Its summary stands in for an empty
/// content (Linear's short `description`).
pub fn project(node: &Value) -> Option<PulledProject> {
    let created = seconds(&node["createdAt"])?;
    let content = text(&node["content"]).filter(|content| !content.is_empty());
    Some(PulledProject {
        id: text(&node["id"])?,
        name: text(&node["name"]).unwrap_or_default(),
        description: content.or_else(|| text(&node["description"])).unwrap_or_default(),
        url: text(&node["url"]),
        status: text(&node["status"]["id"])
            .map(|id| PulledProjectStatus { id, kind: text(&node["status"]["type"]).unwrap_or_default() }),
        lead: text(&node["lead"]["id"]),
        start: text(&node["startDate"]),
        target: text(&node["targetDate"]),
        team: nodes(&node["teams"]).find_map(|team| text(&team["id"])),
        created,
        updated: seconds(&node["updatedAt"]).unwrap_or(created),
        archived: node["archivedAt"].is_string() || node["trashed"].as_bool() == Some(true),
    })
}

/// A page of projects, changed since a time.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Projects {
    pub projects: Vec<PulledProject>,
    pub next: Option<String>,
    /// The newest change seen, in Unix seconds.
    pub newest: Option<i64>,
}

pub fn projects(data: &Value) -> Projects {
    let connection = &data["projects"];
    Projects {
        projects: nodes(connection).filter_map(project).collect(),
        next: next(&connection["pageInfo"]),
        newest: nodes(connection).filter_map(|node| seconds(&node["updatedAt"])).max(),
    }
}

fn health(value: &Value) -> Option<Health> {
    match value.as_str()? {
        "onTrack" => Some(Health::OnTrack),
        "atRisk" => Some(Health::AtRisk),
        "offTrack" => Some(Health::OffTrack),
        _ => None,
    }
}

pub fn project_update(node: &Value) -> Option<PulledProjectUpdate> {
    let created = seconds(&node["createdAt"])?;
    Some(PulledProjectUpdate {
        id: text(&node["id"])?,
        project: text(&node["project"]["id"])?,
        url: text(&node["url"]),
        author: text(&node["user"]["id"]),
        body: text(&node["body"]).unwrap_or_default(),
        // An update without a health Linear sets is on track, as its default.
        health: health(&node["health"]).unwrap_or(Health::OnTrack),
        created,
        edited: seconds(&node["editedAt"]),
        updated: seconds(&node["updatedAt"]).unwrap_or(created),
        archived: node["archivedAt"].is_string(),
    })
}

/// A page of project updates, changed since a time.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProjectUpdates {
    pub updates: Vec<PulledProjectUpdate>,
    pub next: Option<String>,
    pub newest: Option<i64>,
}

pub fn project_updates(data: &Value) -> ProjectUpdates {
    let connection = &data["projectUpdates"];
    ProjectUpdates {
        updates: nodes(connection).filter_map(project_update).collect(),
        next: next(&connection["pageInfo"]),
        newest: nodes(connection).filter_map(|node| seconds(&node["updatedAt"])).max(),
    }
}
