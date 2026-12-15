//! Linear mutations for the durable outbox. The only actor on the wire is the
//! connected account, including when a bot or agent wrote the local comment.

use std::time::Duration;

use ar_data::Effect;
use ar_data::sync::{Context, Outcome, SyncError};
use ar_http::pace::{Paced, Pacer};
use ar_http::{Http, Request, Response};
use ar_tasks::hosted::linear_edits::{
    CommentCreate, CommentEdit, IssueCreate, IssueEdit, IssueField, LinearEditAction, connection_on,
};
use ar_tasks::{RemoteId, Task, TaskId};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::queries::request;

pub(super) const LIMITED: &str = "Linear’s rate limit was reached";
const ISSUE: &str = "mutation IssueUpdate($id: String!, $input: IssueUpdateInput!) {
  issueUpdate(id: $id, input: $input) { success }
}";
const CREATE: &str = "mutation CommentCreate($input: CommentCreateInput!) {
  commentCreate(input: $input) { success comment { id url } }
}";
const UPDATE: &str = "mutation CommentUpdate($id: String!, $input: CommentUpdateInput!) {
  commentUpdate(id: $id, input: $input) { success }
}";
const ISSUE_CREATE: &str = "mutation IssueCreate($input: IssueCreateInput!) {
  issueCreate(input: $input) { success issue { id identifier url team { id } state { id name type color } createdAt updatedAt } }
}";
const ARCHIVE: &str = "mutation IssueArchive($id: String!) { issueArchive(id: $id) { success } }";
const UNARCHIVE: &str = "mutation IssueUnarchive($id: String!) { issueUnarchive(id: $id) { success } }";
const FIND_ISSUE: &str = "query FindIssue($id: String!) { issue(id: $id) { id identifier url team { id } state { id name type color } createdAt updatedAt } }";
const COMMENT: &str = "query FindComment($id: String!) { comment(id: $id) { id url issue { id } } }";

enum Edit {
    Issue(IssueEdit),
    New(IssueCreate),
    Create(CommentCreate),
    Comment(CommentEdit),
}

impl Edit {
    fn decode(effect: &Effect) -> Option<Self> {
        fn payload<T: DeserializeOwned>(effect: &Effect) -> Option<T> {
            serde_json::from_value(effect.payload.clone()).ok()
        }
        match effect.kind.as_str() {
            "issue.update" => payload(effect).map(Self::Issue),
            "issue.create" => payload(effect).map(Self::New),
            "comment.create" => payload(effect).map(Self::Create),
            "comment.update" => payload(effect).map(Self::Comment),
            _ => None,
        }
    }

    fn ticket(&self) -> (TaskId, &str) {
        match self {
            Self::Issue(edit) => (edit.task, &edit.issue),
            Self::New(edit) => (edit.task, &edit.id),
            Self::Create(edit) => (edit.task, &edit.issue),
            Self::Comment(edit) => (edit.task, &edit.issue),
        }
    }
}

pub(crate) fn send_http(http: &Http, pacer: &Pacer, request: &Request, key: &str) -> Result<Response, SyncError> {
    // Paced: it waits out the gap to the last request, on the sync worker (never the UI), and
    // sends nothing while Linear has asked to be left alone.
    pacer.send(http, request).map_err(|stopped| match stopped {
        Paced::Held(_) => SyncError::Failed(LIMITED.into()),
        Paced::Failed(ar_http::Error::Offline(_)) => SyncError::Offline,
        Paced::Failed(ar_http::Error::Failed(reason)) => SyncError::Failed(ar_http::redact(&reason, key)),
    })
}

pub(crate) fn failure(response: &Response, key: &str) -> Result<Outcome, SyncError> {
    if response.status == 429 || crate::error_code(response).as_deref() == Some("RATELIMITED") {
        return Ok(Outcome::RetryAfter {
            delay: Duration::from_secs(response.retry_after.unwrap_or(60)),
            message: LIMITED.into(),
        });
    }
    if response.status == 401 || crate::error_code(response).as_deref() == Some("AUTHENTICATION_ERROR") {
        return Err(SyncError::NeedsSignIn);
    }
    let message = response.reason(key);
    if response.status >= 500
        || matches!(response.status, 408 | 425)
        || crate::error_code(response).as_deref() == Some("INTERNAL_SERVER_ERROR")
    {
        Err(SyncError::Failed(message))
    } else {
        Ok(Outcome::Rejected { message })
    }
}

fn input(field: IssueField) -> &'static str {
    match field {
        IssueField::Title => "title",
        IssueField::Description => "description",
        IssueField::State => "stateId",
        IssueField::Priority => "priority",
        IssueField::Assignee => "assigneeId",
        IssueField::Parent => "parentId",
        IssueField::Project => "projectId",
        // Archiving is its own mutation, not a field of the update.
        IssueField::Archived => "archived",
    }
}

fn allow_send(ctx: &Context<'_>, edit: &Edit) -> Result<bool, SyncError> {
    let (id, issue) = edit.ticket();
    Ok(ctx.read(|read| {
        let Some(task) = read.get::<Task>(&id.key())? else { return Ok(false) };
        // Deleting is what an archive sends, and a ticket deleted before its creation went out still is.
        let archiving = matches!(edit, Edit::New(_) | Edit::Issue(IssueEdit { field: IssueField::Archived, .. }));
        if (task.deleted && !archiving) || task.remote.as_ref().and_then(|remote| remote.id.as_deref()) != Some(issue) {
            return Ok(false);
        }
        connection_on(read, &task)
    })?)
}

pub(super) fn send(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    effect: &Effect,
    ctx: &Context<'_>,
) -> Result<Outcome, SyncError> {
    if let Some(outcome) = crate::push_projects::send(http, pacer, key, effect, ctx)? {
        return Ok(outcome);
    }
    let Some(edit) = Edit::decode(effect) else {
        return Ok(Outcome::Rejected { message: "Unrecognized Linear edit".into() });
    };
    if !allow_send(ctx, &edit)? {
        return Ok(Outcome::Rejected { message: "This ticket no longer syncs through this Linear connection".into() });
    }
    let (operation, query, variables, result) = match &edit {
        Edit::Issue(edit) if edit.field == IssueField::Archived => {
            if edit.value.as_bool() == Some(true) {
                ("IssueArchive", ARCHIVE, json!({"id": edit.issue}), "issueArchive")
            } else {
                ("IssueUnarchive", UNARCHIVE, json!({"id": edit.issue}), "issueUnarchive")
            }
        }
        Edit::New(create) => ("IssueCreate", ISSUE_CREATE, json!({"input": create_input(create)}), "issueCreate"),
        Edit::Issue(edit) => {
            ("IssueUpdate", ISSUE, json!({"id": edit.issue, "input": {input(edit.field): edit.value}}), "issueUpdate")
        }
        Edit::Create(edit) => (
            "CommentCreate",
            CREATE,
            json!({"input": {
                "id": edit.remote_id(effect), "issueId": edit.issue, "body": edit.body,
            }}),
            "commentCreate",
        ),
        Edit::Comment(edit) => {
            ("CommentUpdate", UPDATE, json!({"id": edit.comment, "input": {"body": edit.value}}), "commentUpdate")
        }
    };
    let response = send_http(http, pacer, &request(operation, query, &variables, key), key)?;
    let data = match response.json() {
        Ok(data) => data,
        Err(error) if response.ok() => return Err(SyncError::Failed(error.to_string())),
        Err(_) => Value::Null,
    };
    let result = &data["data"][result];
    if !response.ok() || result["success"] != true {
        let outcome = failure(&response, key)?;
        if let (Edit::New(create), Outcome::Rejected { .. }) = (&edit, &outcome) {
            // The same for an issue: look for the id we gave it.
            return verify_issue(http, pacer, key, ctx, effect, create, outcome);
        }
        if let (Edit::Create(create), Outcome::Rejected { .. }) = (&edit, &outcome) {
            // A create can have committed before its response was lost. Look up
            // our UUID even if the provider did not name the duplicate error.
            return verify_create(http, pacer, key, ctx, effect, create, outcome);
        }
        return Ok(outcome);
    }
    let action = match edit {
        Edit::New(create) => {
            let Some(issue) = crate::wire::issue(&result["issue"]) else {
                return Err(SyncError::Failed("Linear's answer to the new issue was not understood".into()));
            };
            LinearEditAction::IssueCreated { create, issue }
        }
        Edit::Issue(edit) => LinearEditAction::IssueSent { id: effect.id.clone(), edit },
        Edit::Comment(edit) => LinearEditAction::CommentSent { id: effect.id.clone(), edit },
        Edit::Create(create) => {
            let id = create.remote_id(effect).to_string();
            let remote = identity(id, &result["comment"]);
            LinearEditAction::CommentCreated { create, remote }
        }
    };
    ctx.apply_effect(effect, &action)?;
    Ok(Outcome::Done)
}

/// The fields of a new issue, those it has none of left out. Its id is ours.
fn create_input(create: &IssueCreate) -> Value {
    let mut input = json!({
        "id": create.id, "teamId": create.team, "title": create.title,
        "description": create.description, "priority": create.priority,
    });
    for (name, value) in [
        ("stateId", &create.state),
        ("assigneeId", &create.assignee),
        ("parentId", &create.parent),
        ("projectId", &create.project),
    ] {
        if let Some(value) = value {
            input[name] = json!(value);
        }
    }
    input
}

/// A create can have committed before its response was lost, or be sent twice: the issue we
/// named is there then, and the ticket takes its answer.
fn verify_issue(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    ctx: &Context<'_>,
    effect: &Effect,
    create: &IssueCreate,
    rejected: Outcome,
) -> Result<Outcome, SyncError> {
    let answer = send_http(http, pacer, &request("FindIssue", FIND_ISSUE, &json!({"id": create.id}), key), key)?;
    let data = answer.json().unwrap_or_default();
    if answer.ok()
        && data["data"]["issue"]["id"] == create.id
        && let Some(issue) = crate::wire::issue(&data["data"]["issue"])
    {
        ctx.apply_effect(effect, &LinearEditAction::IssueCreated { create: create.clone(), issue })?;
        Ok(Outcome::AlreadyApplied)
    } else if answer.ok() {
        Ok(rejected)
    } else {
        match failure(&answer, key)? {
            Outcome::Rejected { .. } => Ok(rejected),
            retry => Ok(retry),
        }
    }
}

fn identity(id: String, comment: &Value) -> RemoteId {
    RemoteId { id: Some(id), url: comment["url"].as_str().map(str::to_owned) }
}

fn verify_create(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    ctx: &Context<'_>,
    effect: &Effect,
    create: &CommentCreate,
    rejected: Outcome,
) -> Result<Outcome, SyncError> {
    let id = create.remote_id(effect).to_string();
    let answer = send_http(http, pacer, &request("FindComment", COMMENT, &json!({"id": id}), key), key)?;
    let data = answer.json().unwrap_or_default();
    let comment = &data["data"]["comment"];
    if answer.ok() && comment["id"] == id && comment["issue"]["id"] == create.issue {
        let remote = identity(id, comment);
        ctx.apply_effect(effect, &LinearEditAction::CommentCreated { create: create.clone(), remote })?;
        Ok(Outcome::AlreadyApplied)
    } else if answer.ok() {
        Ok(rejected)
    } else {
        match failure(&answer, key)? {
            Outcome::Rejected { .. } => Ok(rejected),
            retry => Ok(retry),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_use_the_provider_delay_and_permanent_refusals_do_not_retry() {
        let mut response = Response::new(429, include_str!("../tests/fixtures/ratelimited.json"));
        response.retry_after = Some(17);
        assert_eq!(
            failure(&response, "key"),
            Ok(Outcome::RetryAfter { delay: Duration::from_secs(17), message: LIMITED.into() })
        );
        response.status = 400;
        response.retry_after = None;
        assert_eq!(
            failure(&response, "key"),
            Ok(Outcome::RetryAfter { delay: Duration::from_secs(60), message: LIMITED.into() })
        );
        response.status = 403;
        response.body = include_str!("../tests/fixtures/mutation_rejected.json").into();
        assert!(matches!(failure(&response, "key"), Ok(Outcome::Rejected { .. })));
        response.status = 503;
        assert!(matches!(failure(&response, "key"), Err(SyncError::Failed(_))));
    }

    #[test]
    fn a_duplicate_create_is_a_refusal_the_verify_lookup_settles() {
        let response = Response::new(400, include_str!("../tests/fixtures/issue_create_duplicate.json"));
        assert!(matches!(failure(&response, "key"), Ok(Outcome::Rejected { .. })));
    }

    #[test]
    fn what_linear_answers_to_a_create_or_a_lookup_is_the_ticket() {
        for fixture in
            [include_str!("../tests/fixtures/issue_create.json"), include_str!("../tests/fixtures/issue_by_id.json")]
        {
            let data: Value = serde_json::from_str(fixture).unwrap();
            let node = data["data"].as_object().and_then(|data| data.values().next()).unwrap();
            let node = if node.get("issue").is_some() { &node["issue"] } else { &data["data"]["issue"] };
            let ticket = crate::wire::issue(node).unwrap();
            assert!(ticket.key.starts_with("WW-"));
        }
    }
}
