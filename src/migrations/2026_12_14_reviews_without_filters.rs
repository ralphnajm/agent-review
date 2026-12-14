//! Drops what the Reviews sidebar no longer has from the saved sidebar: its repo and host
//! filters, its search, and the open "Done" group (the done reviews are in a history page now).
//! The saved UI state would no longer load with the group still in it.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCRIPT: Script = Script { name: "2026_12_14_reviews_without_filters", run };

#[derive(Deserialize, Serialize)]
struct SidebarRow {
    key: String,
    value: Value,
}

impl Entity for SidebarRow {
    const KIND: &'static str = ar_data::ui_state::KIND;

    fn id(&self) -> String {
        self.key.clone()
    }
}

/// Removes the retired parts of a saved sidebar; whether anything was there.
fn drop_filters(sidebar: &mut Value) -> bool {
    let Some(fields) = sidebar.as_object_mut() else { return false };
    let mut changed = fields.remove("review_repo").is_some();
    changed |= fields.remove("review_host").is_some();
    if let Some(searches) = fields.get_mut("searches").and_then(Value::as_object_mut) {
        changed |= searches.remove("reviews").is_some();
    }
    if let Some(open) = fields.get_mut("expanded").and_then(Value::as_array_mut) {
        let before = open.len();
        open.retain(|group| group != "reviews_done");
        changed |= open.len() != before;
    }
    changed
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let Some(mut row) = run.read(|read| read.get::<SidebarRow>("sidebar"))? else { return Ok(0) };
    if !drop_filters(&mut row.value) {
        return Ok(0);
    }
    run.apply(&Rewrite(row))?;
    Ok(1)
}

struct Rewrite(SidebarRow);

impl Action for Rewrite {
    fn name(&self) -> &'static str {
        "ui_state.reviews_without_filters"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        tx.put(&self.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use serde_json::json;

    use super::*;

    #[test]
    fn drops_the_filters_search_and_done_group_once() {
        let hub = Hub::in_memory().unwrap();
        let old = json!({
            "section": "reviews",
            "searches": {"reviews": "fix", "tasks": "bug"},
            "expanded": ["reviews_done", "docs_archived"],
            "review_repo": "/work/demo",
            "review_host": "github",
            "review": 3,
        });
        hub.apply(&Actor::App, &Rewrite(SidebarRow { key: "sidebar".into(), value: old })).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let state = hub.read(ar_data::ui_state::read).unwrap();
        assert_eq!(state.sidebar.review, Some(3));
        assert_eq!(state.sidebar.searches.len(), 1);
        assert_eq!(state.sidebar.expanded.len(), 1);
    }
}
