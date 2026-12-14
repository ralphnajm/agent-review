//! Finishes moving repo-folder names to `repo`. The catalog changes kinds,
//! settings and UI state change section keys, and thread records, profiles,
//! rules, MCP sign-ins, watches and queued cards change JSON fields.
//! Row ids derived from paths and hashes stay the same.

use ar_agents::transcript::Item;
use ar_data::data_migrations::{EffectPayload, EntityRow, Run, Script, SequenceRow};
use ar_data::{Action, Error, Reader, Refused, Tx};
use serde_json::Value;

use super::project_as_repo::{OLD_FOLDERS, move_folders};

pub const SCRIPT: Script = Script { name: "2026_12_11_repo_storage_names", run };

const REPO_FIELD: &str = "json_type(body, '$.project') IS NOT NULL";
const REPO_KEY: &str = "json_type(body, '$.project_key') IS NOT NULL";

fn rename(object: &mut Value, old: &str, new: &str) {
    if let Some(fields) = object.as_object_mut()
        && let Some(value) = fields.remove(old)
    {
        fields.entry(new).or_insert(value);
    }
}

fn rename_cards(message: &mut Value) {
    if let Some(cards) = message.get_mut("cards").and_then(Value::as_array_mut) {
        cards.iter_mut().for_each(rename_card_source);
    }
}

fn rename_card_source(card: &mut Value) {
    if let Some(source) = card.get_mut("source") {
        rename(source, "project", "repo");
    }
}

/// A queued message or next-turn notice can bring cards from another conversation.
fn rename_queue(body: &mut Value) {
    rename(body, "project_key", "repo_key");
    if let Some(items) = body.get_mut("items").and_then(Value::as_array_mut) {
        items.iter_mut().for_each(rename_cards);
    }
    if let Some(entries) = body.pointer_mut("/notices/entries").and_then(Value::as_array_mut) {
        for entry in entries {
            if let Some(card) = entry.get_mut("card") {
                rename_card_source(card);
            }
        }
    }
}

#[derive(Default)]
struct Convert {
    write: Vec<(&'static str, EntityRow)>,
    remove: Vec<(&'static str, EntityRow)>,
    transcript: Vec<SequenceRow<Item>>,
    effects: Vec<EffectPayload>,
    entities: usize,
}

impl Convert {
    fn fields(
        &mut self,
        read: &Reader<'_>,
        kind: &'static str,
        condition: &str,
        change: impl Fn(&mut Value),
    ) -> Result<(), Error> {
        for mut row in EntityRow::matching(read, kind, condition, &[])? {
            change(&mut row.body);
            self.write.push((kind, row));
            self.entities += 1;
        }
        Ok(())
    }

    fn key(&mut self, read: &Reader<'_>, kind: &'static str, old: &str, new: &str) -> Result<(), Error> {
        if let Some(row) = EntityRow::matching(read, kind, "id = ?2", &[&old])?.pop() {
            if EntityRow::matching(read, kind, "id = ?2", &[&new])?.is_empty() {
                let mut body = row.body.clone();
                body["key"] = new.into();
                self.write.push((kind, EntityRow { id: new.into(), body }));
            }
            self.remove.push((kind, row));
            self.entities += 1;
        }
        Ok(())
    }

    fn kind(&mut self, read: &Reader<'_>, old: &'static str, new: &'static str) -> Result<(), Error> {
        for mut row in EntityRow::matching(read, old, "1", &[])? {
            if EntityRow::matching(read, new, "id = ?2", &[&row.id])?.is_empty() {
                let mut body = std::mem::take(&mut row.body);
                rename(&mut body, "project", "repo");
                self.write.push((new, EntityRow { id: row.id.clone(), body }));
            }
            self.remove.push((old, row));
            self.entities += 1;
        }
        Ok(())
    }
}

impl Action for Convert {
    fn name(&self) -> &'static str {
        "repos.rename_storage"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for (kind, row) in &self.write {
            row.put(tx, kind);
        }
        for (kind, row) in &self.remove {
            row.delete(tx, kind);
        }
        for row in &self.transcript {
            row.put(tx);
        }
        for effect in &self.effects {
            effect.put(tx);
        }
        Ok(())
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let converted = run.read(|read| {
        let mut rows = Convert::default();
        for kind in ["thread", "thread_draft"] {
            rows.fields(read, kind, REPO_KEY, |body| rename(body, "project_key", "repo_key"))?;
        }
        rows.fields(
            read,
            "thread_queue",
            "json_type(body, '$.project_key') IS NOT NULL OR EXISTS (
                SELECT 1 FROM json_tree(body) WHERE key = 'project' AND path LIKE '%.source'
            )",
            rename_queue,
        )?;
        for kind in ["operator_profile", "author_profile", "profile_request", "catalog_request", "mcp_sign_in"] {
            rows.fields(read, kind, REPO_FIELD, |body| rename(body, "project", "repo"))?;
        }
        rows.fields(read, "policy", "json_type(body, '$.project_key') IS NOT NULL OR json_type(body, '$.project') IS NOT NULL", |body| {
            rename(body, "project_key", "repo_key");
            rename(body, "project", "repo");
        })?;
        rows.fields(read, "thread_watch", "json_type(body, '$.watched.project') IS NOT NULL OR json_type(body, '$.watcher.project') IS NOT NULL", |body| {
            for field in ["watcher", "watched"] {
                if let Some(thread) = body.get_mut(field) {
                    rename(thread, "project", "repo");
                }
            }
        })?;
        rows.fields(read, "task_purge_cleanup", "json_type(body, '$.review_project') IS NOT NULL", |body| {
            rename(body, "review_project", "review_repo");
        })?;
        for kind in ["routing_work", "task_plan", "document", "doc_version"] {
            rows.fields(read, kind, OLD_FOLDERS, |body| {
                move_folders(body);
            })?;
        }
        rows.kind(read, "project_offer", "repo_offer")?;
        rows.kind(read, "project_setup", "repo_setup")?;
        rows.key(read, "settings", "last_project", "last_repo")?;
        rows.key(read, "settings", "project_defaults", "repo_defaults")?;
        rows.key(read, "ui_state", "projects", "repos")?;
        rows.fields(read, "settings", "id = 'general' AND (json_type(body, '$.value.default_project') IS NOT NULL OR json_extract(body, '$.value.on_start') IN ('last_project', 'default_project'))", |body| {
            let general = &mut body["value"];
            rename(general, "default_project", "default_repo");
            match general["on_start"].as_str() {
                Some("last_project") => general["on_start"] = "last_repo".into(),
                Some("default_project") => general["on_start"] = "default_repo".into(),
                _ => {}
            }
        })?;
        rows.fields(read, "ui_state", "id = 'settings_tab' AND json_extract(body, '$.value') = 'projects'", |body| {
            body["value"] = "repos".into();
        })?;
        rows.fields(read, "ui_state", "id = 'board_drafts' AND json_type(body, '$.value.new_task.properties.project') IS NOT NULL", |body| {
            rename(&mut body["value"]["new_task"]["properties"], "project", "repo");
        })?;
        rows.transcript = SequenceRow::matching(
            read,
            r#"json_type(body, '$.cards') = 'array' AND instr(body, '"project"') > 0 AND EXISTS (
                SELECT 1 FROM json_each(body, '$.cards') WHERE json_type(value, '$.source.project') IS NOT NULL
            )"#,
        )?;
        for row in &mut rows.transcript {
            rename_cards(&mut row.body);
        }
        rows.effects = EffectPayload::matching(
            read, "mcp_sign_in", "json_type(payload, '$.project') IS NOT NULL",
        )?;
        for effect in &mut rows.effects {
            rename(&mut effect.body, "project", "repo");
        }
        for mut effect in EffectPayload::matching(read, "review.feedback", "json_type(payload, '$.thread.project') IS NOT NULL")? {
            rename(&mut effect.body["thread"], "project", "repo");
            rows.effects.push(effect);
        }
        Ok(rows)
    })?;
    let count = converted.entities + converted.transcript.len() + converted.effects.len();
    if count > 0 {
        run.apply(&converted)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub, SeqItem};
    use serde::Serialize;
    use serde_json::json;

    use super::*;

    #[derive(Serialize, serde::Deserialize)]
    #[serde(transparent)]
    struct OldMessage(Value);

    impl SeqItem for OldMessage {
        const KIND: &'static str = Item::KIND;
    }

    fn put(tx: &mut Tx<'_>, kind: &'static str, id: &str, body: Value) {
        EntityRow { id: id.into(), body }.put(tx, kind);
    }

    struct OldRows;

    impl Action for OldRows {
        fn name(&self) -> &'static str {
            "test.old_repo_rows"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            let card = json!({"title": "Update", "text": "Hi", "source": {"project": "/repo", "thread": "t1", "agent": "claude"}});
            put(
                tx,
                "thread_draft",
                "new.hash",
                json!({"project_key": "hash", "thread": null, "draft": {"text": "Draft"}}),
            );
            put(
                tx,
                "thread_queue",
                "t1",
                json!({
                    "project_key": "hash", "thread": "t1", "items": [{"cards": [card.clone()]}],
                    "notices": {"entries": [{"card": card.clone()}]},
                }),
            );
            put(
                tx,
                "thread_watch",
                "t1>t2",
                json!({
                    "watcher": {"project": "/repo", "id": "t1"},
                    "watched": {"project": "/repo", "id": "t2"},
                }),
            );
            let kept = json!({"project": "/repo", "project_key": "hash", "other_field": 42});
            put(tx, "policy", "hash", kept);
            put(tx, "task_purge_cleanup", "r1", json!({"task": "r1", "review_project": "/repo"}));
            for kind in ["catalog_request", "operator_profile", "author_profile", "profile_request", "mcp_sign_in"] {
                put(tx, kind, "existing-id", json!({"project": "/repo", "other_field": 42}));
            }
            put(tx, "project_offer", "claude:/repo", json!({"project": "/repo", "capabilities": {}}));
            put(tx, "project_setup", "claude:/repo", json!({"project": "/old", "config": {}}));
            put(tx, "repo_setup", "claude:/repo", json!({"repo": "/repo", "config": {}}));
            put(tx, "settings", "last_project", json!({"key": "last_project", "value": "/repo"}));
            put(
                tx,
                "settings",
                "project_defaults",
                json!({"key": "project_defaults", "value": {"/repo": {"worktree": true}}}),
            );
            put(
                tx,
                "settings",
                "general",
                json!({
                    "key": "general", "value": {"on_start": "default_project", "default_project": "/repo", "desktop_notifications": false},
                }),
            );
            put(tx, "ui_state", "projects", json!({"key": "projects", "value": {"/repo": {"thread": "t1"}}}));
            put(tx, "ui_state", "settings_tab", json!({"key": "settings_tab", "value": "projects"}));
            put(
                tx,
                "ui_state",
                "board_drafts",
                json!({"key": "board_drafts", "value": {
                    "new_task": {"title": "Unsent", "properties": {"project": "/repo", "in_project": "p1"}},
                }}),
            );
            put(
                tx,
                "ui_state",
                "sidebar",
                json!({"key": "sidebar", "value": {
                    "section": "projects", "project": "p1",
                }}),
            );
            put(
                tx,
                "ui_state",
                "filters",
                json!({"key": "filters", "value": {
                    "tasks.board": {"clauses": [
                        {"field": "project", "values": ["p1"]},
                        {"field": "project", "values": ["none"]},
                    ]},
                }}),
            );
            tx.put_at("t1", 4, &OldMessage(json!({"type": "user", "text": "Hi", "attachments": [], "cards": [card]})));
            tx.effect("claude", "mcp_sign_in", json!({"project": "/repo", "server": "notes"}));
            Ok(())
        }
    }

    #[test]
    fn converts_repo_rows_and_transcript_once_through_the_migration_chain() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &OldRows).unwrap();
        let migrate = || ar_data::data_migrations::run(&hub, super::super::SCRIPTS);
        let report = migrate();
        let (_, outcome) = report.outcomes.iter().find(|(name, _)| *name == SCRIPT.name).unwrap();
        assert_eq!(outcome.as_ref().ok(), Some(&20), "{outcome:?}");
        let all = |kind| hub.read(|read| EntityRow::matching(read, kind, "1", &[])).unwrap();
        let body = |kind, id: &str| all(kind).into_iter().find(|row| row.id == id).unwrap().body;
        assert!(all("project_offer").is_empty() && all("project_setup").is_empty());
        assert_eq!(body("repo_offer", "claude:/repo")["repo"], "/repo");
        assert_eq!(body("repo_setup", "claude:/repo")["repo"], "/repo");
        assert_eq!(body("thread_draft", "new.hash")["repo_key"], "hash");
        let queue = body("thread_queue", "t1");
        assert_eq!(queue["repo_key"], "hash");
        assert_eq!(queue["items"][0]["cards"][0]["source"]["repo"], "/repo");
        assert_eq!(queue["notices"]["entries"][0]["card"]["source"]["repo"], "/repo");
        let watch = body("thread_watch", "t1>t2");
        assert_eq!(watch["watcher"]["repo"], "/repo");
        assert_eq!(watch["watched"]["repo"], "/repo");
        assert_eq!(body("task_purge_cleanup", "r1")["review_repo"], "/repo");
        assert_eq!(body("policy", "hash"), json!({"repo": "/repo", "repo_key": "hash", "other_field": 42}));
        for kind in ["catalog_request", "operator_profile", "author_profile", "profile_request"] {
            assert_eq!(body(kind, "existing-id"), json!({"repo": "/repo", "other_field": 42}));
        }
        // Renamed with the rest, then dropped by the last script (the app signs in itself now).
        assert!(all("mcp_sign_in").is_empty());
        let settings = hub.read(ar_data::settings::read).unwrap();
        assert_eq!(settings.last_repo.as_deref(), Some(std::path::Path::new("/repo")));
        assert_eq!(settings.general.on_start, ar_data::settings::OnStart::DefaultRepo);
        assert_eq!(settings.general.default_repo, settings.last_repo);
        assert!(!settings.general.desktop_notifications);
        assert_eq!(body("settings", "repo_defaults")["value"]["/repo"]["worktree"], true);
        let state = hub.read(ar_data::ui_state::read).unwrap();
        // `projects` became `repos`, which Settings no longer has: it opens on its first tab.
        assert_eq!(state.settings_tab, ar_data::settings::schema::Tab::General);
        assert_eq!(state.repos[std::path::Path::new("/repo")].thread.as_deref(), Some("t1"));
        assert_eq!(state.sidebar.project.as_deref(), Some("p1"));
        assert_eq!(state.board_drafts.new_task.unwrap().properties, json!({"repo": "/repo", "in_project": "p1"}));
        let filters = body("ui_state", "filters");
        assert_eq!(filters["value"]["tasks.view.kanban"]["clauses"][0]["field"], "project");
        assert_eq!(filters["value"]["tasks.view.kanban"]["clauses"][1]["field"], "project");
        let transcript = hub.read(|read| read.seq_range::<OldMessage>("t1", 4..5)).unwrap();
        assert_eq!(transcript[0].0, 4);
        assert_eq!(transcript[0].1.0["cards"][0]["source"]["repo"], "/repo");
        let effects = hub.pending_effects("claude").unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].payload, json!({"repo": "/repo", "server": "notes"}));
        let again = migrate();
        assert!(again.outcomes.iter().all(|(_, result)| result.as_ref().ok() == Some(&0)), "{:?}", again.outcomes);
    }
}
