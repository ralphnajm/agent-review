//! MCP tools for projects: named groups of tickets with a lead, a status and dates.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ar_data::Hub;
use ar_tasks::projects::{self, NewProject, Op, Project, ProjectAction, ProjectEdit, ProjectId, ProjectStatus};
use ar_tasks::{Party, Role, Status, Task};
use jiff::civil::Date;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[allow(clippy::enum_variant_names, clippy::option_option)]
#[serde(tag = "tool", content = "arguments", rename_all = "snake_case")]
pub enum Call {
    ProjectList {
        #[serde(default)]
        include_archived: bool,
        #[serde(default)]
        search: String,
    },
    ProjectGet {
        project: String,
    },
    ProjectCreate {
        name: String,
        #[serde(default)]
        description: String,
        lead: Option<String>,
        status: Option<String>,
        start: Option<String>,
        target: Option<String>,
    },
    ProjectUpdate {
        project: String,
        name: Option<String>,
        description: Option<String>,
        #[serde(default, deserialize_with = "present")]
        lead: Option<Option<String>>,
        status: Option<String>,
        #[serde(default, deserialize_with = "present")]
        start: Option<Option<String>>,
        #[serde(default, deserialize_with = "present")]
        target: Option<Option<String>>,
        archived: Option<bool>,
    },
}

/// A field that is there (`Some`), `null` included (`Some(None)`), apart from one left out.
#[allow(clippy::option_option)]
fn present<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Option<String>>, D::Error> {
    Ok(Some(Option::<String>::deserialize(input)?))
}

pub const NAMES: &[&str] = &["project_list", "project_get", "project_create", "project_update"];

pub fn parse(tool: &str, arguments: &Value) -> serde_json::Result<Call> {
    serde_json::from_value(json!({"tool": tool, "arguments": arguments}))
}

/// The project a name or id says, in `hub`'s store.
pub fn named(hub: &Hub, text: &str) -> Result<ProjectId, String> {
    hub.read(|read| Ok(projects::resolve(read, text))).map_err(|err| err.to_string())?
}

/// What a project tool answers for `call` by `role`.
pub fn answer(hub: &Hub, role: &Role, call: Call) -> Result<String, String> {
    let (op, made) = match call {
        Call::ProjectList { include_archived, search } => return list(hub, include_archived, &search),
        Call::ProjectGet { project } => return get(hub, named(hub, &project)?),
        Call::ProjectCreate { name, description, lead, status, start, target } => {
            let new = NewProject {
                name,
                description,
                lead: lead.as_deref().map(party).transpose()?,
                status: status.as_deref().map(status_named).transpose()?.unwrap_or_default(),
                start: start.as_deref().map(date).transpose()?,
                target: target.as_deref().map(date).transpose()?,
            };
            (Op::Create(new), true)
        }
        Call::ProjectUpdate { project, name, description, lead, status, start, target, archived } => {
            let id = named(hub, &project)?;
            let edit = ProjectEdit {
                name,
                description,
                lead: lead.map(|lead| lead.as_deref().map(party).transpose()).transpose()?,
                status: status.as_deref().map(status_named).transpose()?,
                start: start.map(|start| start.as_deref().map(date).transpose()).transpose()?,
                target: target.map(|target| target.as_deref().map(date).transpose()).transpose()?,
            };
            if edit == ProjectEdit::default() && archived.is_none() {
                return Err("Nothing to change: give a field to set".into());
            }
            // Archiving goes after the fields, so a rename and an archive together read in order.
            let ops = [
                (edit != ProjectEdit::default()).then_some(Op::Update { id, edit }),
                archived.map(|archived| if archived { Op::Archive(id) } else { Op::Restore(id) }),
            ];
            for op in ops.into_iter().flatten() {
                apply(hub, role, op)?;
            }
            return get(hub, id);
        }
    };
    let id = apply(hub, role, op)?;
    Ok(if made { format!("Made {}", summary(hub, id)?) } else { summary(hub, id)? })
}

fn apply(hub: &Hub, role: &Role, op: Op) -> Result<ProjectId, String> {
    let action = ProjectAction::new(role.clone(), op);
    hub.apply(&ar_tasks::data::actor(role), &action).map_err(|err| err.to_string())?;
    action.take().ok_or_else(|| "The project change wasn't made".to_owned())
}

fn party(text: &str) -> Result<Party, String> {
    let text = text.trim();
    let named = |prefix: &str| text.strip_prefix(prefix).filter(|id| !id.is_empty()).map(str::to_owned);
    if text == "operator" {
        Ok(Party::operator())
    } else if let Some(id) = named("bot:") {
        Ok(Party::Bot { id })
    } else if let Some(id) = named("person:") {
        Ok(Party::Person { id })
    } else {
        Err(format!("lead is operator or bot:<name>, not {text:?}"))
    }
}

fn status_named(text: &str) -> Result<ProjectStatus, String> {
    ProjectStatus::parse(text).ok_or_else(|| {
        let all: Vec<_> = ProjectStatus::ALL.iter().map(|status| status.name()).collect();
        format!("status is {}, not {text:?}", all.join(", "))
    })
}

fn date(text: &str) -> Result<Date, String> {
    text.trim().parse().map_err(|_| format!("A date is written 2027-01-15, not {text:?}"))
}

fn lead_name(lead: &Party) -> String {
    match lead {
        Party::Person { .. } if lead.is_operator() => "operator".into(),
        Party::Person { id } => format!("person:{id}"),
        Party::Bot { id } => format!("bot:{id}"),
    }
}

/// A project in a line: id, what it's at, name.
fn line(project: &Project) -> String {
    let mut facts = vec![project.status.name().to_owned()];
    if let Some(lead) = &project.lead {
        facts.push(format!("lead {}", lead_name(lead)));
    }
    if let Some(target) = project.target {
        facts.push(format!("target {target}"));
    }
    if project.archived {
        facts.push("archived".into());
    }
    format!("{} [{}] {}", project.id, facts.join(", "), project.name)
}

fn summary(hub: &Hub, id: ProjectId) -> Result<String, String> {
    let project = hub.read(|read| projects::project(read, id)).map_err(|err| err.to_string())?;
    project.map(|project| line(&project)).ok_or_else(|| format!("There's no project {id}"))
}

fn list(hub: &Hub, include_archived: bool, search: &str) -> Result<String, String> {
    let search = search.trim().to_lowercase();
    let (found, tasks) = hub
        .read(|read| {
            let found = projects::list(read, include_archived)?;
            let tasks = read.filter::<Task>(
                "json_extract(body, '$.project') IS NOT NULL AND json_extract(body, '$.deleted') IS NOT 1",
                &[],
            )?;
            Ok((found, tasks))
        })
        .map_err(|err| err.to_string())?;
    let mut counts: BTreeMap<ProjectId, (usize, usize)> = BTreeMap::new();
    for task in &tasks {
        if let Some(project) = task.project {
            let (all, done) = counts.entry(project).or_default();
            *all += 1;
            *done += usize::from(task.status == Status::Done);
        }
    }
    let lines: Vec<String> = found
        .iter()
        .filter(|project| search.is_empty() || project.name.to_lowercase().contains(&search))
        .map(|project| {
            let (all, done) = counts.get(&project.id).copied().unwrap_or_default();
            format!("{} ({all} tickets, {done} done)", line(project))
        })
        .collect();
    Ok(if lines.is_empty() { "No projects.".to_owned() } else { lines.join("\n") })
}

fn get(hub: &Hub, id: ProjectId) -> Result<String, String> {
    let (project, tasks) = hub
        .read(|read| Ok((projects::project(read, id)?, projects::tickets(read, id)?)))
        .map_err(|err| err.to_string())?;
    let project = project.ok_or_else(|| format!("There's no project {id}"))?;
    let mut text = line(&project);
    let _ = write!(text, "\nStatus: {}", project.status.label());
    let _ = write!(text, "\nLead: {}", project.lead.as_ref().map_or_else(|| "none".to_owned(), lead_name));
    let day = |date: Option<Date>| date.map_or_else(|| "none".to_owned(), |date| date.to_string());
    let _ = write!(text, "\nStart: {}\nTarget: {}", day(project.start), day(project.target));
    if !project.description.trim().is_empty() {
        let _ = write!(text, "\n\n{}", project.description.trim());
    }
    if tasks.is_empty() {
        text.push_str("\n\nNo tickets.");
    } else {
        text.push_str("\n\nTickets:");
        for task in &tasks {
            let _ = write!(text, "\n{}", crate::tasks::line(task));
        }
    }
    Ok(text)
}

pub fn definitions() -> Vec<Value> {
    let text = |description: &str| json!({"type": "string", "description": description});
    let nullable = |description: &str| json!({"type": ["string", "null"], "description": description});
    let project = text("The project's name or id, such as P-3 (project_list shows both).");
    let lead = "operator or bot:<name>.";
    let statuses: Vec<_> = ProjectStatus::ALL.iter().map(|status| status.name()).collect();
    let status =
        json!({"type": "string", "enum": statuses, "description": "Where the project stands; backlog by default."});
    let date = |what: &str| format!("{what} as 2027-01-15.");
    [
        (
            "project_list",
            "Lists the projects, a line each: id, status, lead, target date, name and how many tickets they hold. Archived projects are hidden by default. A project groups tickets, as in Linear; it is not a repo (a repo is a folder, the `repo` of a ticket).",
            json!({
                "include_archived": {"type": "boolean", "description": "Include archived projects."},
                "search": text("Case-insensitive text to find in names."),
            }),
            &[][..],
            true,
        ),
        (
            "project_get",
            "Reads a project in full: status, lead, dates, description and its tickets.",
            json!({"project": project}),
            &["project"],
            true,
        ),
        (
            "project_create",
            "Makes a project and returns it. Put tickets in it with the `project` of task_create or task_update.",
            json!({
                "name": text("The project's name, which no other project in the lists has."),
                "description": text("What it's for (markdown)."),
                "lead": text(&format!("Who leads it: {lead}")),
                "status": status,
                "start": text(&date("When it starts,")),
                "target": text(&date("When it should be done,")),
            }),
            &["name"],
            false,
        ),
        (
            "project_update",
            "Changes a project's fields, or archives or restores it. Give only what changes; null clears the lead, start or target.",
            json!({
                "project": project,
                "name": text("A new name."),
                "description": text("A new description (markdown)."),
                "lead": nullable(&format!("Who leads it: {lead}")),
                "status": status,
                "start": nullable(&date("When it starts,")),
                "target": nullable(&date("When it should be done,")),
                "archived": {"type": "boolean", "description": "Archive it (true), hiding it from the lists, or restore it (false). Its tickets keep it."},
            }),
            &["project"],
            false,
        ),
    ]
    .into_iter()
    .map(|(name, description, properties, required, read_only)| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required},
            "annotations": {"readOnlyHint": read_only},
        })
    })
    .collect()
}
