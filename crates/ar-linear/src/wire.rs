//! Linear's answers, read into what `ar_tasks::hosted` stores. Anything the
//! answer lacks is left out rather than guessed: an issue without an id isn't one.

use ar_tasks::connection::WorkflowState;
use ar_tasks::hosted::{PulledComment, PulledPerson, PulledTeam, PulledTicket};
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

/// What a reference read found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reference {
    pub viewer: Option<PulledPerson>,
    pub teams: Vec<PulledTeam>,
    pub users: Vec<PulledPerson>,
    pub next_users: Option<String>,
}

pub fn reference(data: &Value) -> Reference {
    let teams = nodes(&data["teams"]).filter_map(|team| {
        let id = text(&team["id"])?;
        // In Linear's order, which its positions give.
        let mut states: Vec<(f64, WorkflowState)> = nodes(&team["states"])
            .filter_map(|node| Some((node["position"].as_f64().unwrap_or(0.0), state(node)?)))
            .collect();
        states.sort_by(|a, b| a.0.total_cmp(&b.0));
        Some(PulledTeam { id, states: states.into_iter().map(|(_, state)| state).collect() })
    });
    let info = &data["users"]["pageInfo"];
    Reference {
        viewer: person(&data["viewer"]),
        teams: teams.collect(),
        users: nodes(&data["users"]).filter_map(person).collect(),
        next_users: if info["hasNextPage"].as_bool() == Some(true) { text(&info["endCursor"]) } else { None },
    }
}

/// A page of issues with their comments.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Issues {
    pub tickets: Vec<PulledTicket>,
    pub comments: Vec<PulledComment>,
    /// Where the next page starts, when there is one.
    pub next: Option<String>,
}

fn comment(node: &Value, issue: Option<&str>) -> Option<PulledComment> {
    Some(PulledComment {
        id: text(&node["id"])?,
        issue: issue.map(str::to_owned).or_else(|| text(&node["issue"]["id"]))?,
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
        previous_keys: node["previousIdentifiers"].as_array().into_iter().flatten().filter_map(text).collect(),
        created,
        updated: seconds(&node["updatedAt"]).unwrap_or(created),
        archived: node["archivedAt"].is_string() || node["trashed"].as_bool() == Some(true),
    })
}

pub fn issues(data: &Value) -> Issues {
    let connection = &data["issues"];
    let mut page = Issues::default();
    for node in nodes(connection) {
        let Some(found) = ticket(node) else { continue };
        page.comments.extend(nodes(&node["comments"]).filter_map(|node| comment(node, Some(&found.id))));
        page.tickets.push(found);
    }
    let info = &connection["pageInfo"];
    page.next = if info["hasNextPage"].as_bool() == Some(true) { text(&info["endCursor"]) } else { None };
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
    let info = &connection["pageInfo"];
    Comments {
        comments: nodes(connection).filter_map(|node| comment(node, None)).collect(),
        next: if info["hasNextPage"].as_bool() == Some(true) { text(&info["endCursor"]) } else { None },
        newest: nodes(connection).filter_map(|node| seconds(&node["updatedAt"])).max(),
    }
}
