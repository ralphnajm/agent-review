//! The GraphQL operations the connector sends, each with a name, so a recorded
//! answer (and a log) can tell them apart. Hand-written, as the rest of the
//! app's HTTP is: a few fixed queries need no client crate.

use ar_http::Request;
use serde_json::{Value, json};

use crate::API;

/// Issues to a page. Each carries its comments, subscribers and blockers, so keep the
/// nested lists short: Linear refuses a query that's too complex.
pub const ISSUES_PER_PAGE: u32 = 50;
const COMMENTS_PER_PAGE: u32 = 100;
/// The ids one request names.
pub const IDS_PER_REQUEST: usize = 100;
/// How many users a reference read follows through its pages.
pub const USER_PAGES: usize = 10;

pub const WORKSPACE: &str =
    "query Workspace { viewer { id name displayName email url } teams(first: 250) { nodes { id key name } } }";

/// The viewer, every team with its workflow states, and the workspace's users (deactivated too,
/// they may still have issues).
pub const REFERENCE: &str = "query Reference($after: String) {
  viewer { id name displayName email url avatarUrl }
  teams(first: 250) { nodes { id key name states(first: 100) { nodes { id name type color position } } } }
  users(first: 100, after: $after, includeDisabled: true) {
    nodes { id name displayName email url avatarUrl active }
    pageInfo { hasNextPage endCursor }
  }
}";

const ISSUE_FIELDS: &str = "fragment IssueFields on Issue {
  id identifier url title description priority createdAt updatedAt archivedAt trashed
  team { id }
  state { id name type color }
  assignee { id } creator { id } parent { id }
  subscribers(first: 20) { nodes { id } }
  inverseRelations(first: 20) { nodes { type issue { id } } }
  previousIdentifiers
  comments(first: 30) { nodes { id url body createdAt user { id } } }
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

fn comments_query() -> String {
    format!(
        "query Comments($filter: CommentFilter, $after: String) {{
  comments(first: {COMMENTS_PER_PAGE}, after: $after, filter: $filter, includeArchived: true) {{
    nodes {{ id url body createdAt updatedAt user {{ id }} issue {{ id }} }}
    pageInfo {{ hasNextPage endCursor }}
  }}
}}"
    )
}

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
    request("Comments", &comments_query(), &json!({ "filter": filter, "after": after }), key)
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
