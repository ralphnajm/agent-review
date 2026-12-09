//! Drops the Conversations sidebar's saved Done fold. History opens as a page
//! with its own selection and search, independent of the old fold.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCRIPT: Script = Script { name: "2026_12_09_drop_done_fold", run };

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

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let Some(mut sidebar) = run.read(|read| read.get::<SidebarRow>("sidebar"))? else { return Ok(0) };
    if sidebar.value.as_object_mut().and_then(|value| value.remove("done_open")).is_none() {
        return Ok(0);
    }
    run.apply(&DropDoneFold(sidebar))?;
    Ok(1)
}

struct DropDoneFold(SidebarRow);

impl Action for DropDoneFold {
    fn name(&self) -> &'static str {
        "ui_state.drop_done_fold"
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
    fn drops_the_fold_once_and_keeps_other_sidebar_state() {
        let hub = Hub::in_memory().unwrap();
        let sidebar = SidebarRow { key: "sidebar".into(), value: json!({"visible": false, "done_open": true}) };
        hub.apply(&Actor::App, &DropDoneFold(sidebar)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let row = hub.read(|read| read.get::<SidebarRow>("sidebar")).unwrap().unwrap();
        assert_eq!(row.value, json!({"visible": false}));
    }
}
