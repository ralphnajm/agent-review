//! Bots from before they could work in every project kept `access`: all
//! projects, or the ones the user chose. A bot isn't tied to projects any
//! more (it keeps the ones it looks after in its memory), so the field goes.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_store::bots::Bot;

pub const SCRIPT: Script = Script { name: "2026_12_08_bots_without_access", run };

/// A bot row read in full, so its other fields survive.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct BotRow(serde_json::Value);

impl Entity for BotRow {
    const KIND: &'static str = Bot::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

/// The bot rows in the old shape: a scan of the few bots.
const WITH_ACCESS: &str = "json_type(body, '$.access') IS NOT NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| read.count_where::<BotRow>(WITH_ACCESS, &[]))?;
    if old > 0 {
        run.apply(&DropAccess)?;
    }
    Ok(old)
}

#[derive(Debug)]
struct DropAccess;

impl Action for DropAccess {
    fn name(&self) -> &'static str {
        "bot.drop_access"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let rows = tx.read().filter::<BotRow>(WITH_ACCESS, &[]).map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut row in rows {
            if let Some(bot) = row.0.as_object_mut() {
                bot.remove("access");
            }
            tx.put(&row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_data::{Actor, Hub};

    use super::*;

    #[test]
    fn bots_lose_their_access_once_and_keep_the_rest() {
        #[derive(Debug)]
        struct BeforeAccessWent;

        impl Action for BeforeAccessWent {
            fn name(&self) -> &'static str {
                "test.before_access_went"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                for (id, access) in [("hubie", json!("all")), ("docs", json!({"chosen": ["/work/a"]}))] {
                    tx.put(&BotRow(json!({
                        "version": 3, "id": id, "name": id, "purpose": "Plans", "agent": "claude",
                        "access": access, "thread": format!("t-{id}"), "created": 5
                    })));
                }
                // A bot written since stays as it is.
                tx.put(&BotRow(json!({
                    "version": 3, "id": "new", "name": "new", "agent": "codex", "thread": "t-new", "created": 6
                })));
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &BeforeAccessWent).unwrap();
        // They load as they are, before the script runs too.
        assert_eq!(hub.read(ar_store::bots::all).unwrap().len(), 3);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 2);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        assert_eq!(hub.read(|read| read.count_where::<BotRow>(WITH_ACCESS, &[])).unwrap(), 0);
        let bots = hub.read(ar_store::bots::all).unwrap();
        let hubie = bots.iter().find(|bot| bot.id == "hubie").unwrap();
        assert_eq!((hubie.purpose.as_str(), hubie.thread.as_str(), hubie.created), ("Plans", "t-hubie", 5));
    }
}
