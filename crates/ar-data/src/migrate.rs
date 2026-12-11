//! The database's schema versions. Opening a file brings it to the latest
//! version, one step at a time, in a transaction each, after backing the
//! file up when it's older than this build. A file newer than this build
//! isn't opened for writing: an older app can't know what a newer one wrote.
//!
//! Adding a version is appending a step to [`STEPS`]; never change a step
//! that shipped.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::hub::Error;

/// Each version's step from the one before, the one at index `n` making
/// version `n + 1`.
pub const STEPS: &[&str] = &[
    // 1: entities, the action log with its changes, the outbox, and connectors' state.
    "CREATE TABLE entities (
        kind TEXT NOT NULL,
        id TEXT NOT NULL,
        body TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (kind, id)
    ) WITHOUT ROWID;
    CREATE TABLE actions (
        seq INTEGER PRIMARY KEY,
        at INTEGER NOT NULL,
        actor TEXT NOT NULL,
        name TEXT NOT NULL
    );
    CREATE TABLE changes (
        seq INTEGER NOT NULL REFERENCES actions (seq),
        kind TEXT NOT NULL,
        id TEXT NOT NULL,
        op TEXT NOT NULL
    );
    CREATE INDEX changes_by_seq ON changes (seq);
    CREATE TABLE outbox (
        id TEXT PRIMARY KEY,
        connector TEXT NOT NULL,
        kind TEXT NOT NULL,
        payload TEXT NOT NULL,
        state TEXT NOT NULL DEFAULT 'pending',
        attempts INTEGER NOT NULL DEFAULT 0,
        next_at INTEGER NOT NULL,
        error TEXT
    );
    CREATE INDEX outbox_due ON outbox (state, next_at);
    CREATE TABLE connectors (
        name TEXT PRIMARY KEY,
        state TEXT NOT NULL
    );",
    // 2: millisecond retry deadlines and the intent behind remote-owned field effects.
    "UPDATE outbox SET next_at = next_at * 1000;
    CREATE INDEX outbox_by_connector ON outbox (connector, state);
    CREATE TABLE outbox_fields (
        effect_id TEXT PRIMARY KEY REFERENCES outbox (id),
        entity_kind TEXT NOT NULL,
        entity_id TEXT NOT NULL,
        field TEXT NOT NULL,
        value TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE INDEX outbox_fields_by_target ON outbox_fields (entity_kind, entity_id, field);",
    // 3: tasks and reviews: the board's queries (status, assignee, project, parent, last
    // change), a task's history, and a project's reviewed marks. Each starts with the kind,
    // so a query names it as `kind = ?1` and SQLite picks the index.
    "CREATE INDEX tasks_by_status ON entities (kind, json_extract(body, '$.status'));
    CREATE INDEX tasks_by_assignee ON entities (kind, json_extract(body, '$.assignee.type'));
    CREATE INDEX tasks_by_project ON entities (kind, json_extract(body, '$.project'));
    CREATE INDEX tasks_by_parent ON entities (kind, json_extract(body, '$.parent'));
    CREATE INDEX tasks_by_updated ON entities (kind, json_extract(body, '$.updated'));
    CREATE INDEX entries_by_task ON entities (kind, json_extract(body, '$.task'));
    CREATE INDEX marks_by_project ON entities (kind, json_extract(body, '$.project_key'));",
    // 4: sequences: long ordered lists of one owner, such as a thread's transcript, a row per
    // item by its place, so a window of them reads without the rest.
    "CREATE TABLE sequences (
        kind TEXT NOT NULL,
        owner TEXT NOT NULL,
        idx INTEGER NOT NULL,
        body TEXT NOT NULL,
        PRIMARY KEY (kind, owner, idx)
    ) WITHOUT ROWID;",
    // 5: pages freed by pruning the action log go back to the system bit by bit
    // (`PRAGMA incremental_vacuum`), which needs the file rewritten once.
    "-- outside a transaction
    PRAGMA auto_vacuum = INCREMENTAL;
    VACUUM;",
    // 6: keep existing bot creators subscribed as new tasks move to opt-in watching.
    "UPDATE entities
     SET body = json_set(body, '$.watchers', json_array(json_extract(body, '$.created_by')))
     WHERE kind = 'task'
       AND json_extract(body, '$.created_by.type') = 'bot'
       AND json_type(body, '$.watchers') IS NULL;",
    // 7: keep command overrides and discard the retired session defaults.
    "UPDATE entities
     SET body = json_remove(body,
         '$.value.claude.model', '$.value.claude.effort', '$.value.claude.instructions',
         '$.value.codex.model', '$.value.codex.effort', '$.value.codex.instructions')
     WHERE kind = 'settings' AND id = 'agent_defaults';",
    // 8: index the user and agent messages in transcripts. Keep their rowids
    // and transcript positions; the text itself stays in sequences.
    "CREATE TABLE history_messages (
        rowid INTEGER PRIMARY KEY,
        owner TEXT NOT NULL,
        idx INTEGER NOT NULL,
        UNIQUE (owner, idx)
    );
    CREATE VIRTUAL TABLE history_text USING fts5(
        text, content='', contentless_delete=1,
        tokenize='unicode61 remove_diacritics 0', prefix='1 2 3', detail=none
    );
    CREATE TRIGGER history_message_added AFTER INSERT ON history_messages BEGIN
        INSERT INTO history_text(rowid, text)
        SELECT new.rowid, json_extract(body, '$.text') FROM sequences
        WHERE kind = 'transcript_item' AND owner = new.owner AND idx = new.idx;
    END;
    CREATE TRIGGER history_message_removed AFTER DELETE ON history_messages BEGIN
        DELETE FROM history_text WHERE rowid = old.rowid;
    END;
    INSERT INTO history_messages(owner, idx)
        SELECT owner, idx FROM sequences
        WHERE kind = 'transcript_item' AND json_extract(body, '$.type') IN ('user', 'agent')
            AND json_extract(body, '$.text') <> '';
    CREATE TRIGGER history_sequence_added AFTER INSERT ON sequences
    WHEN new.kind = 'transcript_item' BEGIN
        INSERT INTO history_messages(owner, idx)
        SELECT new.owner, new.idx
        WHERE json_extract(new.body, '$.type') IN ('user', 'agent') AND json_extract(new.body, '$.text') <> '';
    END;
    CREATE TRIGGER history_sequence_updated AFTER UPDATE OF body ON sequences
    WHEN new.kind = 'transcript_item' BEGIN
        DELETE FROM history_messages WHERE owner = old.owner AND idx = old.idx;
        INSERT INTO history_messages(owner, idx)
        SELECT new.owner, new.idx
        WHERE json_extract(new.body, '$.type') IN ('user', 'agent') AND json_extract(new.body, '$.text') <> '';
    END;
    CREATE TRIGGER history_sequence_removed AFTER DELETE ON sequences
    WHEN old.kind = 'transcript_item' BEGIN
        DELETE FROM history_messages WHERE owner = old.owner AND idx = old.idx;
    END;",
    // 9: a repo's folder is `repo` where it was `project`, so the name is free for projects.
    "DROP INDEX tasks_by_project;
    DROP INDEX marks_by_project;
    CREATE INDEX tasks_by_repo ON entities (kind, json_extract(body, '$.repo'));
    CREATE INDEX marks_by_repo ON entities (kind, json_extract(body, '$.repo_key'));",
    // 10: items on a host are found by the host and its id for them, and by the key people call them.
    "CREATE INDEX entities_by_remote ON entities
      (kind, json_extract(body, '$.remote.host'), json_extract(body, '$.remote.id'));
    CREATE INDEX entities_by_remote_key ON entities (kind, json_extract(body, '$.remote.key'));",
    // 11: tickets by their project.
    "CREATE INDEX tasks_by_project ON entities (kind, json_extract(body, '$.project'));",
    // 12: find conversation cards without scanning every transcript item on startup.
    "CREATE INDEX transcript_with_cards ON sequences (kind, owner, idx)
      WHERE json_type(body, '$.cards') = 'array';",
];

/// Marks a step that can't run in a transaction, such as one that vacuums.
const OUTSIDE_A_TRANSACTION: &str = "-- outside a transaction";

/// The latest version.
pub fn latest() -> i64 {
    i64::try_from(STEPS.len()).unwrap_or(i64::MAX)
}

/// The file's version (0 for a new one).
pub fn version(conn: &Connection) -> Result<i64, Error> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// Brings the database at `path` (open as `conn`) to the latest version,
/// backing it up first if it has data of an older one. The backup's path,
/// when there was one.
pub fn migrate(conn: &mut Connection, path: Option<&Path>) -> Result<Option<PathBuf>, Error> {
    migrate_with(conn, path, STEPS)
}

/// [`migrate`] with `steps`, for tests of what a later version does.
pub(crate) fn migrate_with(
    conn: &mut Connection,
    path: Option<&Path>,
    steps: &[&str],
) -> Result<Option<PathBuf>, Error> {
    let latest = i64::try_from(steps.len()).unwrap_or(i64::MAX);
    let found = version(conn)?;
    if found > latest {
        return Err(Error::Newer { found, supported: latest });
    }
    if found == latest {
        return Ok(None);
    }
    let backup = match path {
        Some(path) if found > 0 => Some(backup(conn, path, found)?),
        _ => None,
    };
    for (index, step) in steps.iter().enumerate().skip(usize::try_from(found).unwrap_or(0)) {
        let version = i64::try_from(index + 1).unwrap_or(i64::MAX);
        if step.trim_start().starts_with(OUTSIDE_A_TRANSACTION) {
            // Not undone if the app stops halfway, so it must be safe to run again.
            conn.execute_batch(step)?;
            conn.pragma_update(None, "user_version", version)?;
        } else {
            let tx = conn.transaction()?;
            tx.execute_batch(step)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
        }
        tracing::info!(version = index + 1, "Migrated the data layer");
    }
    Ok(backup)
}

/// Copies the database beside itself, as `hub.db.v<version>-<time>.bak`.
pub(crate) fn backup(conn: &Connection, path: &Path, version: i64) -> Result<PathBuf, Error> {
    let seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".v{version}-{seconds}.bak"));
    let target = path.with_file_name(name);
    conn.execute("VACUUM INTO ?1", [target.to_string_lossy()])?;
    Ok(target)
}
