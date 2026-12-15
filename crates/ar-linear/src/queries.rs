//! The GraphQL operations the connector sends, each with a name, so a recorded
//! answer (and a log) can tell them apart. Hand-written, as the rest of the
//! app's HTTP is: a few fixed queries need no client crate.

use ar_http::Request;
use serde_json::{Value, json};

use crate::API;

/// Linear refuses a query whose complexity is over 10,000 points (a connection multiplies what
/// it holds by its page size, 50 when it has none). Every query here stays under a quarter of
/// that, so a sync is many small requests, which a test checks with Linear's formula: the nested
/// lists are short, and what would be big (comments, workflow states) is a request of its own.
/// Issues to a page.
pub const ISSUES_PER_PAGE: u32 = 25;
/// Comments to a page.
pub const COMMENTS_PER_PAGE: u32 = 100;
/// Projects (and their updates) to a page.
pub const PROJECTS_PER_PAGE: u32 = 25;
/// Project updates to a page.
pub const PROJECT_UPDATES_PER_PAGE: u32 = 50;
/// The ids one request names.
pub const IDS_PER_REQUEST: usize = 25;
/// How many pages of users or states a reference read follows.
pub const REFERENCE_PAGES: usize = 10;

pub const WORKSPACE: &str =
    "query Workspace { viewer { id name displayName email url } teams(first: 250) { nodes { id key name } } }";

/// The viewer, and the workspace's users (deactivated too, they may still have issues).
pub const REFERENCE: &str = "query Reference($after: String) {
  viewer { id name displayName email url avatarUrl }
  users(first: 100, after: $after, includeDisabled: true) {
    nodes { id name displayName email url avatarUrl active }
    pageInfo { hasNextPage endCursor }
  }
}";

/// The workflow states of every team, a page at a time: asked for apart from the teams, which
/// would multiply them.
pub const STATES: &str = "query States($after: String) {
  workflowStates(first: 100, after: $after) {
    nodes { id name type color position team { id } }
    pageInfo { hasNextPage endCursor }
  }
}";

const ISSUE_FIELDS: &str = "fragment IssueFields on Issue {
  id identifier url title description priority createdAt updatedAt archivedAt trashed
  team { id }
  state { id name type color }
  assignee { id } creator { id } parent { id } project { id }
  subscribers(first: 20) { nodes { id } }
  inverseRelations(first: 20) { nodes { type issue { id } } }
  previousIdentifiers
}";

fn issues_query() -> String {
    format!(
        "query Issues($filter: IssueFilter, $after: String) {{
  issues(first: {ISSUES_PER_PAGE}, after: $after, includeArchived: true, orderBy: updatedAt, filter: $filter) {{
    nodes {{ ...IssueFields }}
    pageInfo {{ hasNextPage endCursor }}
  }}
}}
{ISSUE_FIELDS}"
    )
}

fn issues_by_id_query() -> String {
    format!(
        "query IssuesById($filter: IssueFilter) {{
  issues(first: {IDS_PER_REQUEST}, includeArchived: true, filter: $filter) {{
    nodes {{ ...IssueFields }}
  }}
}}
{ISSUE_FIELDS}"
    )
}

fn comments_query(operation: &str) -> String {
    format!(
        "query {operation}($filter: CommentFilter, $after: String) {{
  comments(first: {COMMENTS_PER_PAGE}, after: $after, filter: $filter, includeArchived: true) {{
    nodes {{ id url body createdAt updatedAt user {{ id }} issue {{ id }} }}
    pageInfo {{ hasNextPage endCursor }}
  }}
}}"
    )
}

pub(crate) const PROJECT_FIELDS: &str = "fragment ProjectFields on Project {
  id name content description url updatedAt createdAt archivedAt trashed startDate targetDate
  status { id type } lead { id } teams(first: 5) { nodes { id } }
}";

fn projects_query(operation: &str) -> String {
    format!(
        "query {operation}($filter: ProjectFilter, $after: String) {{
  projects(first: {PROJECTS_PER_PAGE}, after: $after, includeArchived: true, orderBy: updatedAt, filter: $filter) {{
    nodes {{ ...ProjectFields }}
    pageInfo {{ hasNextPage endCursor }}
  }}
}}
{PROJECT_FIELDS}"
    )
}

fn projects_by_id_query() -> String {
    format!(
        "query ProjectsById($filter: ProjectFilter) {{
  projects(first: {IDS_PER_REQUEST}, includeArchived: true, filter: $filter) {{
    nodes {{ ...ProjectFields }}
  }}
}}
{PROJECT_FIELDS}"
    )
}

fn project_updates_query(operation: &str) -> String {
    format!(
        "query {operation}($filter: ProjectUpdateFilter, $after: String) {{
  projectUpdates(first: {PROJECT_UPDATES_PER_PAGE}, after: $after, filter: $filter, includeArchived: true) {{
    nodes {{ id url body health createdAt updatedAt editedAt archivedAt user {{ id }} project {{ id }} }}
    pageInfo {{ hasNextPage endCursor }}
  }}
}}"
    )
}

/// The workspace's project statuses, a page at a time: asked for apart from the teams.
pub const PROJECT_STATUSES: &str = "query ProjectStatuses($after: String) {
  projectStatuses(first: 100, after: $after) {
    nodes { id name type position }
    pageInfo { hasNextPage endCursor }
  }
}";

/// `operation` of `query` with `variables`, authorised with the API key as it is (no "Bearer").
pub(super) fn request(operation: &str, query: &str, variables: &Value, key: &str) -> Request {
    let body = json!({ "operationName": operation, "query": query, "variables": variables });
    Request::post_json(API, &body).authorization(key)
}

pub fn workspace(key: &str) -> Request {
    request("Workspace", WORKSPACE, &json!({}), key)
}

pub fn reference(after: Option<&str>, key: &str) -> Request {
    request("Reference", REFERENCE, &json!({ "after": after }), key)
}

pub fn states(after: Option<&str>, key: &str) -> Request {
    request("States", STATES, &json!({ "after": after }), key)
}

/// The issues of `teams` to import: every open one, and those closed since `closed_since` (an
/// ISO time), a page at a time.
pub fn import_page(teams: &[String], closed_since: &str, after: Option<&str>, key: &str) -> Request {
    let filter = json!({
        "team": { "id": { "in": teams } },
        "or": [
            { "state": { "type": { "nin": ["completed", "canceled"] } } },
            { "completedAt": { "gt": closed_since } },
            { "canceledAt": { "gt": closed_since } },
        ],
    });
    request("Issues", &issues_query(), &json!({ "filter": filter, "after": after }), key)
}

/// The issues of `teams` changed after `since` (an ISO time), a page at a time.
pub fn changed_issues(teams: &[String], since: &str, after: Option<&str>, key: &str) -> Request {
    let filter = json!({ "team": { "id": { "in": teams } }, "updatedAt": { "gt": since } });
    request("Issues", &issues_query(), &json!({ "filter": filter, "after": after }), key)
}

/// The comments of `teams`' issues changed after `since`, a page at a time.
pub fn changed_comments(teams: &[String], since: &str, after: Option<&str>, key: &str) -> Request {
    let filter = json!({ "issue": { "team": { "id": { "in": teams } } }, "updatedAt": { "gt": since } });
    request("Comments", &comments_query("Comments"), &json!({ "filter": filter, "after": after }), key)
}

/// The comments of the issues `issues` (their ids), a page at a time: each import page's
/// comments are asked for apart from its issues, so an issue with many has them all.
pub fn issue_comments(issues: &[String], after: Option<&str>, key: &str) -> Request {
    let filter = json!({ "issue": { "id": { "in": issues } } });
    request("IssueComments", &comments_query("IssueComments"), &json!({ "filter": filter, "after": after }), key)
}

/// These issues, by id, archived ones too. Only those of `teams` when it names some (an issue
/// something refers to is fetched when it's one the user chose to sync).
pub fn issues_by_id(ids: &[String], teams: Option<&[String]>, key: &str) -> Request {
    let mut filter = json!({ "id": { "in": ids } });
    if let Some(teams) = teams {
        filter["team"] = json!({ "id": { "in": teams } });
    }
    request("IssuesById", &issues_by_id_query(), &json!({ "filter": filter }), key)
}

pub fn project_statuses(after: Option<&str>, key: &str) -> Request {
    request("ProjectStatuses", PROJECT_STATUSES, &json!({ "after": after }), key)
}

/// The projects of `teams` to import, a page at a time.
pub fn import_projects(teams: &[String], after: Option<&str>, key: &str) -> Request {
    let filter = json!({ "accessibleTeams": { "some": { "id": { "in": teams } } } });
    request("Projects", &projects_query("Projects"), &json!({ "filter": filter, "after": after }), key)
}

/// The projects of `teams` changed after `since` (an ISO time), a page at a time.
pub fn changed_projects(teams: &[String], since: &str, after: Option<&str>, key: &str) -> Request {
    let filter = json!({ "accessibleTeams": { "some": { "id": { "in": teams } } }, "updatedAt": { "gt": since } });
    request("ChangedProjects", &projects_query("ChangedProjects"), &json!({ "filter": filter, "after": after }), key)
}

/// These projects, by id, archived ones too.
pub fn projects_by_id(ids: &[String], key: &str) -> Request {
    let filter = json!({ "id": { "in": ids } });
    request("ProjectsById", &projects_by_id_query(), &json!({ "filter": filter }), key)
}

/// The updates of the projects `projects` (their ids), a page at a time.
pub fn project_updates(projects: &[String], after: Option<&str>, key: &str) -> Request {
    let filter = json!({ "project": { "id": { "in": projects } } });
    request(
        "ProjectUpdates",
        &project_updates_query("ProjectUpdates"),
        &json!({ "filter": filter, "after": after }),
        key,
    )
}

/// The updates of `teams`' projects changed after `since`, a page at a time.
pub fn changed_project_updates(teams: &[String], since: &str, after: Option<&str>, key: &str) -> Request {
    let filter = json!({
        "project": { "accessibleTeams": { "some": { "id": { "in": teams } } } },
        "updatedAt": { "gt": since },
    });
    request(
        "ChangedProjectUpdates",
        &project_updates_query("ChangedProjectUpdates"),
        &json!({ "filter": filter, "after": after }),
        key,
    )
}
