//! Turns the Tasks sidebar's quick filters into the views shown as tabs above the board: the
//! app's five (Kanban, To review, Waiting on me, Backlog, All tickets), each with its own layout,
//! then the operator's saved filters as views of their own. My tasks becomes Kanban; All tasks,
//! the sidebar view with no quick filter, becomes All tickets. The board's one layout and its
//! unsaved filters move to the view that was shown.
//!
//! Also takes over the renamed In development status's old name in saved filters, and the sidebar's
//! retired defaults (In development, Bots, Agents, Blocked) the operator renamed and kept: those
//! stay as saved views. A saved sidebar lists every default, so one naming none of them and with
//! the board's old fields gone is the new shape, and nothing is left to do the second time.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const SCRIPT: Script = Script { name: "2026_12_14_ticket_views_as_tabs", run };

/// A row of the saved UI state, as stored.
#[derive(Deserialize, Serialize)]
struct UiRow {
    key: String,
    value: Value,
}

impl Entity for UiRow {
    const KIND: &'static str = ar_data::ui_state::KIND;

    fn id(&self) -> String {
        self.key.clone()
    }
}

/// The defaults the sidebar dropped, as they were: id, name, and the field and value they filtered on.
const DROPPED: [(&str, &str, &str, &str); 4] = [
    ("in_development", "In development", "status", "in_development"),
    ("bots", "Bots", "assignee", "bots"),
    ("agents", "Agents", "agent", "any"),
    ("blocked", "Blocked", "relations", "blocked"),
];

const OLD_BOARD_FILTERS: &str = "tasks.board";

/// Converts the Tasks section's views in `quick` (the `quick_filters` row), `board` and `filters`;
/// whether any was in the old shape.
fn convert(quick: Option<&mut Value>, board: Option<&mut Value>, filters: Option<&mut Value>) -> bool {
    let old_list = board.as_deref().and_then(|board| board.get("list")).and_then(Value::as_bool);
    let old_edits = filters.as_deref().and_then(|filters| filters.get(OLD_BOARD_FILTERS)).cloned();
    let tasks = quick.as_deref().and_then(|quick| quick.get("tasks")).cloned();
    let old_views = tasks.as_ref().is_some_and(|tasks| {
        let items = tasks.get("items").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let id = |item: &Value| item.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
        tasks.get("active").is_none_or(Value::is_null)
            || items.iter().any(|item| {
                let id = id(item);
                id == "mine"
                    || id == "in_progress"
                    || DROPPED.iter().any(|(old, ..)| *old == id)
                    || item.get("hidden").is_some()
            })
    });
    if old_list.is_none() && old_edits.is_none() && !old_views {
        return false;
    }
    let list = old_list.unwrap_or(false);
    let layout = |list: bool| if list { "list" } else { "board" };

    let mut active = None;
    if let Some(tasks) = &tasks {
        let mut items = tasks.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        for item in &mut items {
            rename_in_progress(item.get_mut("filters"));
            if item.get("id").and_then(Value::as_str) == Some("in_progress") {
                item["id"] = "in_development".into();
                if item.get("name").and_then(Value::as_str) == Some("In progress") {
                    item["name"] = "In development".into();
                }
            }
        }
        let id_of = |item: &Value| item.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let was = tasks
            .get("active")
            .and_then(Value::as_str)
            .map(|id| if id == "in_progress" { "in_development" } else { id }.to_owned());
        let mut saved: Vec<Value> = Vec::new();
        let mut taken: Vec<String> = items.iter().map(id_of).filter(|id| id.starts_with("pin-")).collect();
        let mut renamed_to = Vec::new();
        for item in &items {
            let id = id_of(item);
            if id.starts_with("pin-") {
                let mut item = item.clone();
                if let Some(fields) = item.as_object_mut() {
                    fields.remove("hidden");
                    fields.insert("layout".into(), layout(list).into());
                }
                saved.push(item);
            } else if let Some((old, name, field, value)) = DROPPED.iter().find(|(old, ..)| *old == id) {
                let name_of = item.get("name").and_then(Value::as_str).unwrap_or_default();
                let hidden = item.get("hidden").and_then(Value::as_bool).unwrap_or(false);
                if name_of != *name && !hidden {
                    let number = (1..=taken.len() + 1).find(|n| !taken.contains(&format!("pin-{n}"))).unwrap_or(1);
                    let pin = format!("pin-{number}");
                    taken.push(pin.clone());
                    saved.push(json!({
                        "id": pin,
                        "name": name_of,
                        "filters": {"clauses": [{"field": field, "values": [value]}]},
                        "layout": layout(list),
                    }));
                    renamed_to.push((*old, pin));
                }
            }
        }
        let mut new = vec![
            json!({"id": "kanban", "layout": "board"}),
            json!({"id": "review", "layout": layout(list)}),
            json!({"id": "waiting", "layout": layout(list)}),
        ];
        new.extend(saved.iter().cloned());
        active = Some(match was.as_deref() {
            None => "all".to_owned(),
            Some("mine" | "kanban") => "kanban".to_owned(),
            Some(id @ ("review" | "waiting")) => id.to_owned(),
            Some(id) if saved.iter().any(|item| id_of(item) == id) => id.to_owned(),
            Some(id) => renamed_to
                .iter()
                .find(|(old, _)| *old == id)
                .map_or_else(|| "kanban".to_owned(), |(_, pin)| pin.clone()),
        });
        if let Some(quick) = quick {
            quick["tasks"] = json!({"items": new, "active": active});
        }
    }
    if let Some(board) = board.filter(|board| board.get("list").is_some())
        && let Some(fields) = board.as_object_mut()
    {
        fields.remove("list");
    }
    if let Some(sets) = filters.and_then(|filters| filters.as_object_mut()) {
        sets.remove(OLD_BOARD_FILTERS);
        for set in sets.values_mut() {
            rename_in_progress(Some(set));
        }
        let empty =
            old_edits.as_ref().is_none_or(|set| set.get("clauses").and_then(Value::as_array).is_none_or(Vec::is_empty));
        if !empty && let Some(mut edits) = old_edits {
            rename_in_progress(Some(&mut edits));
            let view = active.unwrap_or_else(|| "kanban".to_owned());
            sets.insert(format!("tasks.view.{view}"), edits);
        }
    }
    true
}

/// Renames the status In progress to In development in a filter set.
fn rename_in_progress(set: Option<&mut Value>) {
    let Some(clauses) = set.and_then(|set| set.get_mut("clauses")).and_then(Value::as_array_mut) else { return };
    for clause in clauses.iter_mut().filter(|clause| clause.get("field").and_then(Value::as_str) == Some("status")) {
        if let Some(values) = clause.get_mut("values").and_then(Value::as_array_mut) {
            for value in values.iter_mut().filter(|value| *value == "in_progress") {
                *value = "in_development".into();
            }
        }
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let mut rows = Map::new();
    for key in ["quick_filters", "board", "filters"] {
        if let Some(row) = run.read(|read| read.get::<UiRow>(key))? {
            rows.insert(key.to_owned(), row.value);
        }
    }
    let before = rows.clone();
    let [mut quick, mut board, mut filters] = ["quick_filters", "board", "filters"].map(|key| rows.remove(key));
    if !convert(quick.as_mut(), board.as_mut(), filters.as_mut()) {
        return Ok(0);
    }
    let mut changed = Vec::new();
    for (key, value) in [("quick_filters", quick), ("board", board), ("filters", filters)] {
        if let Some(value) = value.filter(|value| before.get(key) != Some(value)) {
            changed.push(UiRow { key: key.to_owned(), value });
        }
    }
    run.apply(&Rewrite(changed))?;
    Ok(1)
}

struct Rewrite(Vec<UiRow>);

impl Action for Rewrite {
    fn name(&self) -> &'static str {
        "ui_state.ticket_views_as_tabs"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for row in &self.0 {
            tx.put(row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::ui_state::ViewLayout::{Board, List};
    use ar_data::{Actor, Hub};

    use super::*;

    fn store(hub: &Hub, rows: [(&str, Value); 3]) {
        for (key, value) in rows {
            hub.apply(&Actor::App, &Rewrite(vec![UiRow { key: key.into(), value }])).unwrap();
        }
    }

    fn read(hub: &Hub) -> ar_data::ui_state::UiState {
        hub.read(ar_data::ui_state::read).unwrap()
    }

    #[test]
    fn an_untouched_sidebar_opens_on_kanban_and_a_second_run_does_nothing() {
        let hub = Hub::in_memory().unwrap();
        store(
            &hub,
            [("board", json!({"list": true, "deleted": false})), ("filters", json!({})), ("sidebar", json!({}))],
        );
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let state = read(&hub);
        assert!(!state.board.list && state.quick_filters.is_empty());
    }

    #[test]
    fn my_tasks_become_kanban_and_the_operators_filters_stay_as_views() {
        let hub = Hub::in_memory().unwrap();
        let clause = |field: &str, value: &str| json!({"field": field, "values": [value]});
        let tasks = json!({
            "items": [
                {"id": "waiting", "name": "Waiting on me", "filters": {}},
                {"id": "mine", "name": "My tasks", "filters": {}},
                {"id": "in_progress", "name": "Doing", "filters": {"clauses": [clause("status", "in_progress")]}},
                {"id": "bots", "name": "Bots", "filters": {}},
                {"id": "agents", "name": "Agent work", "hidden": true, "filters": {}},
                {"id": "pin-1", "name": "Urgent", "filters": {"clauses": [clause("priority", "urgent")]}},
            ],
            "active": "in_progress",
        });
        store(
            &hub,
            [
                ("quick_filters", json!({"tasks": tasks})),
                ("board", json!({"list": true})),
                ("filters", json!({"tasks.board": {"clauses": [clause("status", "in_progress")]}})),
            ],
        );
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let state = read(&hub);
        let views = &state.quick_filters["tasks"];
        let saved: Vec<(&str, &str, ar_data::ui_state::ViewLayout)> =
            views.items.iter().map(|item| (item.id.as_str(), item.name.as_str(), item.layout)).collect();
        assert_eq!(
            saved,
            [
                ("kanban", "", Board),
                ("review", "", List),
                ("waiting", "", List),
                ("pin-2", "Doing", List),
                ("pin-1", "Urgent", List)
            ]
        );
        // The sidebar's Doing, renamed from In development, is a view of its own now, shown.
        assert_eq!(views.active.as_deref(), Some("pin-2"));
        assert!(views.items[3].filters.has("status", "in_development"));
        // What was changed on the board, and not saved, is on the view shown.
        assert!(!state.filters.contains_key("tasks.board"));
        assert!(state.filters["tasks.view.pin-2"].has("status", "in_development"));
    }

    #[test]
    fn all_tasks_become_all_tickets() {
        let hub = Hub::in_memory().unwrap();
        store(
            &hub,
            [
                ("quick_filters", json!({"tasks": {"items": [{"id": "review", "name": "To review"}], "active": null}})),
                ("board", json!({"list": false})),
                ("filters", json!({})),
            ],
        );
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        let state = read(&hub);
        assert_eq!(state.quick_filters["tasks"].active.as_deref(), Some("all"));
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
    }
}
