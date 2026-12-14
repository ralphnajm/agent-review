//! Opens Settings on its first tab where it was left on Repos: a repo's settings are a tab of
//! Repos now, so Settings has no Repos tab, and the saved UI state would no longer load.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCRIPT: Script = Script { name: "2026_12_14_settings_tab_without_repos", run };

#[derive(Deserialize, Serialize)]
struct TabRow {
    key: String,
    value: Value,
}

impl Entity for TabRow {
    const KIND: &'static str = ar_data::ui_state::KIND;

    fn id(&self) -> String {
        self.key.clone()
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let Some(row) = run.read(|read| read.get::<TabRow>("settings_tab"))? else { return Ok(0) };
    if row.value != "repos" {
        return Ok(0);
    }
    run.apply(&OpenFirstTab(TabRow { value: "general".into(), ..row }))?;
    Ok(1)
}

struct OpenFirstTab(TabRow);

impl Action for OpenFirstTab {
    fn name(&self) -> &'static str {
        "ui_state.settings_tab_without_repos"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        tx.put(&self.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::settings::schema::Tab;
    use ar_data::{Actor, Hub};
    use serde_json::json;

    use super::*;

    #[test]
    fn opens_general_once_and_leaves_other_tabs() {
        let hub = Hub::in_memory().unwrap();
        let saved = |value: &str| TabRow { key: "settings_tab".into(), value: json!(value) };
        hub.apply(&Actor::App, &OpenFirstTab(saved("repos"))).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        assert_eq!(hub.read(ar_data::ui_state::read).unwrap().settings_tab, Tab::General);
        hub.apply(&Actor::App, &OpenFirstTab(saved("storage"))).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        assert_eq!(hub.read(ar_data::ui_state::read).unwrap().settings_tab, Tab::Storage);
    }
}
