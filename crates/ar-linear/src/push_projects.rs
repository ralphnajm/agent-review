//! Linear mutations for projects and their updates, from the durable outbox (see `push` for the
//! rest). The only actor on the wire is the connected account, whoever wrote the update here.
//!
//! Every create carries the id the client chose, so a send twice is a duplicate Linear names
//! and a send whose answer was lost finds the row by that id.

use ar_data::Effect;
use ar_data::sync::{Context, Outcome, SyncError};
use ar_http::Http;
use ar_http::pace::Pacer;
use ar_tasks::ProjectId;
use ar_tasks::hosted::linear_projects::{
    LinearProjectAction, ProjectCreate, ProjectField, ProjectFieldEdit, UpdateEdit, UpdateField, UpdatePost,
    UpdateToggle, allow_send,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::push::{failure, send_http};
use crate::queries::{PROJECT_FIELDS, request};
use crate::wire;

const PROJECT_CREATE: &str = "mutation ProjectCreate($input: ProjectCreateInput!) {
  projectCreate(input: $input) { success project { ...ProjectFields } }
}";
const PROJECT_EDIT: &str = "mutation ProjectEdit($id: String!, $input: ProjectUpdateInput!) {
  projectUpdate(id: $id, input: $input) { success }
}";
const PROJECT_DELETE: &str = "mutation ProjectDelete($id: String!) { projectDelete(id: $id) { success } }";
const PROJECT_UNARCHIVE: &str = "mutation ProjectUnarchive($id: String!) { projectUnarchive(id: $id) { success } }";
const FIND_PROJECT: &str = "query FindProject($id: String!) { project(id: $id) { ...ProjectFields } }";
const UPDATE_POST: &str = "mutation ProjectUpdatePost($input: ProjectUpdateCreateInput!) {
  projectUpdateCreate(input: $input) { success projectUpdate { id url } }
}";
const UPDATE_EDIT: &str = "mutation ProjectUpdateEdit($id: String!, $input: ProjectUpdateUpdateInput!) {
  projectUpdateUpdate(id: $id, input: $input) { success }
}";
const UPDATE_ARCHIVE: &str =
    "mutation ProjectUpdateArchive($id: String!) { projectUpdateArchive(id: $id) { success } }";
const UPDATE_UNARCHIVE: &str =
    "mutation ProjectUpdateUnarchive($id: String!) { projectUpdateUnarchive(id: $id) { success } }";
const FIND_UPDATE: &str = "query FindProjectUpdate($id: String!) { projectUpdate(id: $id) { id url project { id } } }";

const GONE: &str = "This project no longer syncs through this Linear connection";

fn payload<T: DeserializeOwned>(effect: &Effect) -> Result<T, SyncError> {
    serde_json::from_value(effect.payload.clone())
        .map_err(|error| SyncError::Failed(format!("Unrecognized Linear project change: {error}")))
}

/// What Linear answered to a mutation: its result, or why it isn't one.
enum Answer {
    Done(Value),
    Not(Outcome),
}

fn call(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    (operation, query, variables, result): (&str, &str, &Value, &str),
) -> Result<Answer, SyncError> {
    let response = send_http(http, pacer, &request(operation, query, variables, key), key)?;
    let data = match response.json() {
        Ok(data) => data,
        Err(error) if response.ok() => return Err(SyncError::Failed(error.to_string())),
        Err(_) => Value::Null,
    };
    let result = &data["data"][result];
    if !response.ok() || result["success"] != true {
        return Ok(Answer::Not(failure(&response, key)?));
    }
    Ok(Answer::Done(result.clone()))
}

fn allowed(ctx: &Context<'_>, project: ProjectId, remote: &str) -> Result<bool, SyncError> {
    Ok(ctx.read(|read| allow_send(read, project, remote))?)
}

/// Sends `effect` when it's about a project or an update; none for any other kind.
pub(crate) fn send(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    effect: &Effect,
    ctx: &Context<'_>,
) -> Result<Option<Outcome>, SyncError> {
    let rejected = || Ok(Some(Outcome::Rejected { message: GONE.into() }));
    Ok(Some(match effect.kind.as_str() {
        "project.create" => {
            let create: ProjectCreate = payload(effect)?;
            if !allowed(ctx, create.project, &create.id)? {
                return rejected();
            }
            create_project(http, pacer, key, ctx, effect, &create)?
        }
        "project.update" => {
            let edit: ProjectFieldEdit = payload(effect)?;
            if !allowed(ctx, edit.project, &edit.remote)? {
                return rejected();
            }
            let sent = match (edit.field, edit.value.as_bool()) {
                (ProjectField::Archived, Some(true)) => call(
                    http,
                    pacer,
                    key,
                    ("ProjectDelete", PROJECT_DELETE, &json!({"id": edit.remote}), "projectDelete"),
                )?,
                (ProjectField::Archived, _) => call(
                    http,
                    pacer,
                    key,
                    ("ProjectUnarchive", PROJECT_UNARCHIVE, &json!({"id": edit.remote}), "projectUnarchive"),
                )?,
                (field, _) => {
                    let variables = json!({"id": edit.remote, "input": {input(field): edit.value}});
                    call(http, pacer, key, ("ProjectEdit", PROJECT_EDIT, &variables, "projectUpdate"))?
                }
            };
            match sent {
                Answer::Done(_) => {
                    done(ctx, effect, &LinearProjectAction::ProjectSent { id: effect.id.clone(), edit })?
                }
                Answer::Not(outcome) => outcome,
            }
        }
        "project_update.post" => {
            let post: UpdatePost = payload(effect)?;
            if !allowed(ctx, post.project, &post.project_remote)? {
                return rejected();
            }
            post_update(http, pacer, key, ctx, effect, &post)?
        }
        "project_update.edit" => {
            let edit: UpdateEdit = payload(effect)?;
            if !allowed(ctx, edit.project, &project_remote(ctx, edit.project)?)? {
                return rejected();
            }
            let field = match edit.field {
                UpdateField::Body => json!({"body": edit.value}),
                UpdateField::Health => json!({"health": edit.value.as_str().and_then(health)}),
            };
            let variables = json!({"id": edit.remote, "input": field});
            match call(http, pacer, key, ("ProjectUpdateEdit", UPDATE_EDIT, &variables, "projectUpdateUpdate"))? {
                Answer::Done(_) => done(ctx, effect, &LinearProjectAction::UpdateSent { id: effect.id.clone(), edit })?,
                Answer::Not(outcome) => outcome,
            }
        }
        kind @ ("project_update.delete" | "project_update.restore") => {
            let toggle: UpdateToggle = payload(effect)?;
            if !allowed(ctx, toggle.project, &project_remote(ctx, toggle.project)?)? {
                return rejected();
            }
            let (operation, query, result) = if kind == "project_update.delete" {
                ("ProjectUpdateArchive", UPDATE_ARCHIVE, "projectUpdateArchive")
            } else {
                ("ProjectUpdateUnarchive", UPDATE_UNARCHIVE, "projectUpdateUnarchive")
            };
            match call(http, pacer, key, (operation, query, &json!({"id": toggle.remote}), result))? {
                Answer::Done(_) => done(ctx, effect, &LinearProjectAction::UpdateToggled)?,
                Answer::Not(outcome) => outcome,
            }
        }
        _ => return Ok(None),
    }))
}

/// The project's id in Linear, read from the store (an update's effects don't carry it).
fn project_remote(ctx: &Context<'_>, project: ProjectId) -> Result<String, SyncError> {
    Ok(ctx
        .read(|read| read.get::<ar_tasks::Project>(&project.key()))?
        .and_then(|project| project.remote?.id)
        .unwrap_or_default())
}

fn done(ctx: &Context<'_>, effect: &Effect, action: &LinearProjectAction) -> Result<Outcome, SyncError> {
    ctx.apply_effect(effect, action)?;
    Ok(Outcome::Done)
}

fn input(field: ProjectField) -> &'static str {
    match field {
        ProjectField::Name => "name",
        // Linear's long Markdown `content`: its short `description` is left as it is.
        ProjectField::Description => "content",
        ProjectField::Status => "statusId",
        ProjectField::Lead => "leadId",
        ProjectField::Start => "startDate",
        ProjectField::Target => "targetDate",
        ProjectField::Archived => "archived",
    }
}

fn health(name: &str) -> Option<&'static str> {
    Some(match name {
        "on_track" => "onTrack",
        "at_risk" => "atRisk",
        "off_track" => "offTrack",
        _ => return None,
    })
}

fn create_input(create: &ProjectCreate) -> Value {
    let mut input = json!({
        "id": create.id, "name": create.name, "content": create.description, "teamIds": [create.team],
    });
    for (name, value) in [
        ("statusId", &create.status),
        ("leadId", &create.lead),
        ("startDate", &create.start),
        ("targetDate", &create.target),
    ] {
        if let Some(value) = value {
            input[name] = json!(value);
        }
    }
    input
}

fn create_project(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    ctx: &Context<'_>,
    effect: &Effect,
    create: &ProjectCreate,
) -> Result<Outcome, SyncError> {
    let query = format!("{PROJECT_CREATE}\n{PROJECT_FIELDS}");
    let variables = json!({"input": create_input(create)});
    match call(http, pacer, key, ("ProjectCreate", &query, &variables, "projectCreate"))? {
        Answer::Done(result) => {
            let Some(project) = wire::project(&result["project"]) else {
                return Err(SyncError::Failed("Linear's answer to the new project was not understood".into()));
            };
            done(ctx, effect, &LinearProjectAction::ProjectCreated { create: create.clone(), project })
        }
        // It can have committed before its answer was lost: look for the id we gave it.
        Answer::Not(rejected @ Outcome::Rejected { .. }) => {
            let query = format!("{FIND_PROJECT}\n{PROJECT_FIELDS}");
            let answer = send_http(http, pacer, &request("FindProject", &query, &json!({"id": create.id}), key), key)?;
            let data = answer.json().unwrap_or_default();
            if answer.ok()
                && data["data"]["project"]["id"] == create.id
                && let Some(project) = wire::project(&data["data"]["project"])
            {
                ctx.apply_effect(effect, &LinearProjectAction::ProjectCreated { create: create.clone(), project })?;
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
        Answer::Not(outcome) => Ok(outcome),
    }
}

fn post_update(
    http: &Http,
    pacer: &Pacer,
    key: &str,
    ctx: &Context<'_>,
    effect: &Effect,
    post: &UpdatePost,
) -> Result<Outcome, SyncError> {
    let input = json!({
        "id": post.id, "projectId": post.project_remote, "body": post.body,
        "health": health(post.health.name()),
    });
    match call(http, pacer, key, ("ProjectUpdatePost", UPDATE_POST, &json!({"input": input}), "projectUpdateCreate"))? {
        Answer::Done(result) => {
            let url = result["projectUpdate"]["url"].as_str().map(str::to_owned);
            done(ctx, effect, &LinearProjectAction::UpdatePosted { post: post.clone(), url })
        }
        Answer::Not(rejected @ Outcome::Rejected { .. }) => {
            let answer =
                send_http(http, pacer, &request("FindProjectUpdate", FIND_UPDATE, &json!({"id": post.id}), key), key)?;
            let data = answer.json().unwrap_or_default();
            let found = &data["data"]["projectUpdate"];
            if answer.ok() && found["id"] == post.id && found["project"]["id"] == post.project_remote {
                let url = found["url"].as_str().map(str::to_owned);
                ctx.apply_effect(effect, &LinearProjectAction::UpdatePosted { post: post.clone(), url })?;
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
        Answer::Not(outcome) => Ok(outcome),
    }
}
