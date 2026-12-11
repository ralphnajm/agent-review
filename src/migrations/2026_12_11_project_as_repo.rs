//! A repo's folder is kept as `repo` now, where it was `project`: a project is
//! its own thing (as in Linear), so the name is free for it.
//!
//! - tasks and reviews: `project` → `repo`, and in every thread reference
//!   (`{project, id}` → `{repo, id}`) those rows, the history, deliveries,
//!   merge claims and automations hold;
//! - reviewed marks: `project_key` → `repo_key`;
//! - settings: the `projects` row → `repos`;
//! - saved filters: the field `project` → `repo`.
//!
//! Raw rows only, so it can run before every script that reads tasks typed.
//!
//! A `project` is only moved when its value is an absolute path: once projects
//! exist, a task's `project` is a project's id (`p3`), which never is, so a
//! converted row isn't matched again and this stays safe to run at every start.
//! Nothing here is needed to read what it doesn't visit: the old `projects` tab
//! and a thread reference's `project` still read (as aliases), such as in the
//! routing records or the effects waiting in the outbox.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};

pub const SCRIPT: Script = Script { name: "2026_12_11_project_as_repo", run };

/// Rows with a `project` that's an absolute path, at any depth.
pub(super) const OLD_FOLDERS: &str = r"EXISTS (SELECT 1 FROM json_tree(body)
     WHERE key = 'project' AND type = 'text'
       AND (atom GLOB '/*' OR atom GLOB '[A-Za-z]:[/\]*' OR substr(atom, 1, 2) = '\\'))";
const OLD_MARKS: &str = "json_type(body, '$.project_key') IS NOT NULL";

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// A row as it is, read in full so every field survives, by the id its kind gives it.
macro_rules! row {
    ($name:ident, $kind:expr, |$row:ident| $id:expr) => {
        #[derive(Deserialize, Serialize)]
        #[serde(transparent)]
        struct $name(Value);

        impl Entity for $name {
            const KIND: &'static str = $kind;

            fn id(&self) -> String {
                let $row = &self.0;
                $id
            }
        }
    };
}

row!(TaskRow, "task", |row| text(&row["id"]).to_owned());
row!(EntryRow, "task_entry", |row| format!("{}.{:08}", text(&row["task"]), row["n"].as_u64().unwrap_or_default()));
row!(ReviewRow, "review", |row| text(&row["id"]).to_owned());
row!(DeliveryRow, "review_delivery", |row| text(&row["id"]).to_owned());
row!(ClaimRow, "merge_claim", |row| text(&row["id"]).to_owned());
row!(AutomationRow, "automation", |row| format!("{}/{}", text(&row["bot"]), text(&row["id"])));
row!(MarkRow, "reviewed_mark", |row| format!(
    "{}.{:08}",
    row["repo_key"].as_str().or_else(|| row["project_key"].as_str()).unwrap_or_default(),
    row["n"].as_u64().unwrap_or_default()
));

/// A snapshot's row (settings and UI state), by its key.
#[derive(Deserialize, Serialize)]
struct Section {
    key: String,
    value: Value,
}

macro_rules! section {
    ($name:ident, $kind:expr) => {
        #[derive(Deserialize, Serialize)]
        #[serde(transparent)]
        struct $name(Section);

        impl Entity for $name {
            const KIND: &'static str = $kind;

            fn id(&self) -> String {
                self.0.key.clone()
            }
        }
    };
}

section!(SettingsRow, "settings");
section!(UiRow, "ui_state");

fn is_absolute_folder(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with(r"\\")
        || matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

/// Moves every absolute `project` in `value` to `repo`; whether any moved.
pub(super) fn move_folders(value: &mut Value) -> bool {
    match value {
        Value::Object(fields) => {
            let mut moved = false;
            let old = fields.get("project").and_then(Value::as_str).is_some_and(is_absolute_folder);
            if old {
                let folder = fields.remove("project").unwrap_or_default();
                fields.entry("repo").or_insert(folder);
                moved = true;
            }
            for value in fields.values_mut() {
                moved |= move_folders(value);
            }
            moved
        }
        Value::Array(items) => items.iter_mut().fold(false, |moved, item| move_folders(item) | moved),
        _ => false,
    }
}

/// Renames the filter field `project` to `repo` wherever a clause names it; whether any did.
fn rename_filter_fields(value: &mut Value, before_projects: bool) -> bool {
    match value {
        Value::Object(fields) => {
            let mut renamed = false;
            if fields.get("field").and_then(Value::as_str) == Some("project")
                && (before_projects
                    || fields
                        .get("values")
                        .and_then(Value::as_array)
                        .is_some_and(|values| values.iter().filter_map(Value::as_str).any(is_absolute_folder)))
            {
                fields.insert("field".into(), "repo".into());
                renamed = true;
            }
            for value in fields.values_mut() {
                renamed |= rename_filter_fields(value, before_projects);
            }
            renamed
        }
        Value::Array(items) => {
            items.iter_mut().fold(false, |renamed, item| rename_filter_fields(item, before_projects) | renamed)
        }
        _ => false,
    }
}

/// The rows of `T` with an old folder, converted.
fn folders<T: Entity + AsMut<Value>>(read: &ar_data::Reader<'_>) -> Result<Vec<T>, Error> {
    let mut rows = read.filter::<T>(OLD_FOLDERS, &[])?;
    rows.retain_mut(|row| move_folders(row.as_mut()));
    Ok(rows)
}

macro_rules! as_value {
    ($($name:ident),*) => {$(
        impl AsMut<Value> for $name {
            fn as_mut(&mut self) -> &mut Value {
                &mut self.0
            }
        }
    )*};
}

as_value!(TaskRow, EntryRow, ReviewRow, DeliveryRow, ClaimRow, AutomationRow);

/// What to write.
#[derive(Default)]
struct Converted {
    tasks: Vec<TaskRow>,
    entries: Vec<EntryRow>,
    reviews: Vec<ReviewRow>,
    deliveries: Vec<DeliveryRow>,
    claims: Vec<ClaimRow>,
    automations: Vec<AutomationRow>,
    marks: Vec<MarkRow>,
    /// The settings' `projects` row, to be the `repos` row unless that's there.
    settings: Option<(SettingsRow, bool)>,
    filters: Vec<UiRow>,
}

impl Converted {
    fn len(&self) -> usize {
        self.tasks.len()
            + self.entries.len()
            + self.reviews.len()
            + self.deliveries.len()
            + self.claims.len()
            + self.automations.len()
            + self.marks.len()
            + usize::from(self.settings.is_some())
            + self.filters.len()
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let converted = run.read(|read| {
        let mut converted = Converted {
            tasks: folders(read)?,
            entries: folders(read)?,
            reviews: folders(read)?,
            deliveries: folders(read)?,
            claims: folders(read)?,
            automations: folders(read)?,
            ..Converted::default()
        };
        for mut mark in read.filter::<MarkRow>(OLD_MARKS, &[])? {
            if let Some(key) = mark.0.as_object_mut().and_then(|fields| fields.remove("project_key")) {
                mark.0["repo_key"] = key;
            }
            converted.marks.push(mark);
        }
        if let Some(old) = read.get::<SettingsRow>("projects")? {
            let has_new = read.get::<SettingsRow>("repos")?.is_some();
            converted.settings = Some((old, has_new));
        }
        for key in ["filters", "quick_filters"] {
            if let Some(mut row) = read.get::<UiRow>(key)?
                && rename_filter_fields(
                    &mut row.0.value,
                    converted.settings.as_ref().is_some_and(|(_, has_new)| !has_new),
                )
            {
                converted.filters.push(row);
            }
        }
        Ok(converted)
    })?;
    let count = converted.len();
    if count > 0 {
        run.apply(&ProjectAsRepo(converted))?;
    }
    Ok(count)
}

struct ProjectAsRepo(Converted);

impl Action for ProjectAsRepo {
    fn name(&self) -> &'static str {
        "tasks.project_as_repo"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let rows = &self.0;
        rows.tasks.iter().for_each(|row| tx.put(row));
        rows.entries.iter().for_each(|row| tx.put(row));
        rows.reviews.iter().for_each(|row| tx.put(row));
        rows.deliveries.iter().for_each(|row| tx.put(row));
        rows.claims.iter().for_each(|row| tx.put(row));
        rows.automations.iter().for_each(|row| tx.put(row));
        // A mark's id has its key in it, and the key is the same: the row is replaced in place.
        rows.marks.iter().for_each(|row| tx.put(row));
        if let Some((old, has_new)) = &rows.settings {
            if !has_new {
                tx.put(&SettingsRow(Section { key: "repos".into(), value: old.0.value.clone() }));
            }
            tx.delete::<SettingsRow>("projects");
        }
        rows.filters.iter().for_each(|row| tx.put(row));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use serde_json::json;

    use super::*;

    enum Old {
        Task(Value),
        Entry(Value),
        Review(Value),
        Delivery(Value),
        Claim(Value),
        Automation(Value),
        Mark(Value),
        Setting(&'static str, Value),
        Ui(&'static str, Value),
    }

    struct Put(Vec<Old>);

    impl Action for Put {
        fn name(&self) -> &'static str {
            "test.put"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for old in &self.0 {
                match old {
                    Old::Task(row) => tx.put(&TaskRow(row.clone())),
                    Old::Entry(row) => tx.put(&EntryRow(row.clone())),
                    Old::Review(row) => tx.put(&ReviewRow(row.clone())),
                    Old::Delivery(row) => tx.put(&DeliveryRow(row.clone())),
                    Old::Claim(row) => tx.put(&ClaimRow(row.clone())),
                    Old::Automation(row) => tx.put(&AutomationRow(row.clone())),
                    Old::Mark(row) => tx.put(&MarkRow(row.clone())),
                    Old::Setting(key, value) => {
                        tx.put(&SettingsRow(Section { key: (*key).into(), value: value.clone() }));
                    }
                    Old::Ui(key, value) => tx.put(&UiRow(Section { key: (*key).into(), value: value.clone() })),
                }
            }
            Ok(())
        }
    }

    fn thread(project: &str, id: &str) -> Value {
        json!({"project": project, "id": id})
    }

    #[test]
    fn moves_folders_marks_settings_and_filters_once() {
        let hub = Hub::in_memory().unwrap();
        let rows = vec![
            Old::Task(json!({
                "id": "t1", "title": "Fix", "project": "/work/app", "created_by": {"type": "operator"},
                "threads": {"executing": thread("/work/app", "w"), "attached": [thread("/work/app", "x")]},
                "created": 1, "updated": 2,
            })),
            // A project's id isn't a folder: left as it is.
            Old::Task(json!({"id": "t2", "title": "Plan", "project": "p3", "created": 1, "updated": 2})),
            Old::Task(json!({"id": "t3", "title": "Nowhere", "project": null, "created": 1, "updated": 2})),
            Old::Entry(json!({"task": "t1", "n": 1, "actor": {"type": "agent", "thread": thread("/work/app", "w")}})),
            Old::Review(json!({
                "id": "r1", "project": "/work/app", "requester": thread("/work/app", "w"), "request": {}
            })),
            Old::Delivery(json!({"id": "d1", "thread": thread("/work/app", "w")})),
            Old::Claim(json!({"id": "c1", "thread": thread("/work/app", "w"), "folder": "/work/app/wt"})),
            Old::Automation(json!({
                "bot": "hubie", "id": "a1", "action": {"type": "create_task", "title": "Nightly", "project": "/work/app"}
            })),
            Old::Mark(json!({"project_key": "abc", "n": 1, "path": "a.rs", "blob": "b", "reviewed": true, "at": 1})),
            Old::Setting("projects", json!(["/work/app", "/work/wg"])),
            Old::Ui(
                "filters",
                json!({"tasks_board": {"clauses": [
                    {"field": "project", "values": ["/work/app"]}, {"field": "status", "values": ["to_do"]}
                ]}}),
            ),
            Old::Ui(
                "quick_filters",
                json!({"tasks": {"items": [
                    {"id": "pin-1", "name": "App", "filters": {"clauses": [{"field": "project", "values": ["none"]}]}}
                ]}}),
            ),
        ];
        hub.apply(&Actor::App, &Put(rows)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 10);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");

        let task = |id: &str| hub.read(|read| read.get::<TaskRow>(id)).unwrap().unwrap().0;
        let one = task("t1");
        assert_eq!(one["repo"], "/work/app");
        assert!(one.get("project").is_none());
        assert_eq!(one["threads"]["executing"], json!({"repo": "/work/app", "id": "w"}));
        assert_eq!(one["threads"]["attached"][0], json!({"repo": "/work/app", "id": "x"}));
        assert_eq!(task("t2")["project"], "p3");
        assert!(task("t2").get("repo").is_none());
        assert_eq!(task("t3")["project"], Value::Null);
        let entry = hub.read(|read| read.get::<EntryRow>("t1.00000001")).unwrap().unwrap().0;
        assert_eq!(entry["actor"]["thread"]["repo"], "/work/app");
        let review = hub.read(|read| read.get::<ReviewRow>("r1")).unwrap().unwrap().0;
        assert_eq!((&review["repo"], &review["requester"]["repo"]), (&json!("/work/app"), &json!("/work/app")));
        let delivery = hub.read(|read| read.get::<DeliveryRow>("d1")).unwrap().unwrap().0;
        assert_eq!(delivery["thread"]["repo"], "/work/app");
        let claim = hub.read(|read| read.get::<ClaimRow>("c1")).unwrap().unwrap().0;
        assert_eq!((&claim["thread"]["repo"], &claim["folder"]), (&json!("/work/app"), &json!("/work/app/wt")));
        let automation = hub.read(|read| read.get::<AutomationRow>("hubie/a1")).unwrap().unwrap().0;
        assert_eq!(automation["action"]["repo"], "/work/app");
        let mark = hub.read(|read| read.get::<MarkRow>("abc.00000001")).unwrap().unwrap().0;
        assert_eq!((&mark["repo_key"], mark.get("project_key")), (&json!("abc"), None));
        assert!(hub.read(|read| read.get::<SettingsRow>("projects")).unwrap().is_none());
        let repos = hub.read(|read| read.get::<SettingsRow>("repos")).unwrap().unwrap();
        assert_eq!(repos.0.value, json!(["/work/app", "/work/wg"]));
        let filters = hub.read(|read| read.get::<UiRow>("filters")).unwrap().unwrap().0.value;
        let clauses = &filters["tasks_board"]["clauses"];
        assert_eq!((&clauses[0]["field"], &clauses[1]["field"]), (&json!("repo"), &json!("status")));
        let quick = hub.read(|read| read.get::<UiRow>("quick_filters")).unwrap().unwrap().0.value;
        assert_eq!(quick["tasks"]["items"][0]["filters"]["clauses"][0]["field"], "repo");
    }

    #[test]
    fn keeps_repos_already_there_when_the_old_row_is_too() {
        let hub = Hub::in_memory().unwrap();
        let rows = vec![Old::Setting("projects", json!(["/old"])), Old::Setting("repos", json!(["/new"]))];
        hub.apply(&Actor::App, &Put(rows)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        let kept = hub.read(|read| read.get::<SettingsRow>("repos")).unwrap().unwrap();
        assert_eq!(kept.0.value, json!(["/new"]));
        assert!(hub.read(|read| read.get::<SettingsRow>("projects")).unwrap().is_none());
    }

    /// Old rows through the whole chain: the scripts after this one, which convert the review
    /// tasks and read tasks typed, find folders as `repo`, and nothing is left as `project`.
    #[test]
    fn runs_before_the_scripts_that_read_old_tasks_and_review_tasks() {
        let hub = Hub::in_memory().unwrap();
        let agent = json!({"type": "agent", "thread": thread("/work/app", "a")});
        let rows = vec![
            Old::Task(json!({
                "id": "t1", "title": "Fix login", "project": "/work/app", "status": "in_review",
                "assignee": {"type": "person", "id": "operator"},
                "created_by": {"type": "operator"}, "created": 1, "updated": 2
            })),
            Old::Task(json!({
                "id": "t2", "title": "Review 2", "project": "/work/app", "parent": "t1",
                "kind": {"type": "review", "summary": "Look"},
                "assignee": {"type": "person", "id": "operator"}, "status": "to_do",
                "created_by": agent, "created": 20, "updated": 25
            })),
            Old::Mark(json!({"project_key": "abc", "n": 1, "path": "a.rs", "blob": "b", "reviewed": true, "at": 1})),
            Old::Setting("projects", json!(["/work/app"])),
        ];
        hub.apply(&Actor::App, &Put(rows)).unwrap();
        let report = ar_data::data_migrations::run(&hub, super::super::SCRIPTS);
        for (name, outcome) in &report.outcomes {
            assert!(outcome.is_ok(), "{name} failed: {outcome:?}");
        }
        let tasks = hub.read(ar_tasks::data::load).unwrap();
        let ticket = tasks.get(ar_tasks::TaskId(1)).unwrap();
        assert_eq!(ticket.repo.as_deref(), Some(std::path::Path::new("/work/app")));
        let reviews: Vec<_> = tasks.review_records().collect();
        assert_eq!(reviews.len(), 1, "the review task became a review");
        assert_eq!(reviews[0].repo.as_deref(), Some(std::path::Path::new("/work/app")));
        let settings = hub.read(ar_data::settings::read).unwrap();
        assert_eq!(settings.repos, [std::path::PathBuf::from("/work/app")]);
        let raw = |sql: &str| hub.read(|read| read.count_where::<TaskRow>(sql, &[])).unwrap();
        assert_eq!(raw(OLD_FOLDERS), 0, "no task keeps a folder as project");
        let again = ar_data::data_migrations::run(&hub, super::super::SCRIPTS);
        assert!(again.outcomes.iter().all(|(_, outcome)| outcome.as_ref().ok() == Some(&0)), "once");
    }
}
