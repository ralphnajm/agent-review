//! Data migrations: small named scripts that convert data kept in an older
//! shape into the current one, so the rest of the code only knows the
//! current shape. The app's scripts are listed in order in its `migrations`
//! module; [`run`] runs every one of them at every start, after the schema
//! migrations ([`crate::migrate`]) and before anything reads the data.
//!
//! A script is idempotent and cheap when there's nothing to do: it looks for
//! rows (or files) still in the old shape, with one indexed query or a cheap
//! scan, and converts only those, in a transaction ([`Run::apply`]). Nothing
//! records that a script ran; once its rows are converted, it finds none.
//! Before the first write of a start, the database is backed up beside itself
//! ([`Hub::backup`]); a start that changes nothing writes no backup. A script
//! that fails is logged and the next one runs.

use std::path::PathBuf;
use std::time::Instant;

use crate::{Action, Actor, Applied, Error, Hub, Reader};

/// One data migration.
#[derive(Clone, Copy)]
pub struct Script {
    /// When it was added and what it does, such as `2026_12_08_reviews_as_branch_pairs`.
    pub name: &'static str,
    /// Converts the data still in the old shape, writing only through
    /// [`Run::apply`]; how many rows (or files) it converted.
    pub run: fn(&mut Run<'_>) -> Result<usize, Error>,
}

/// What a script reads and writes through.
pub struct Run<'a> {
    hub: &'a Hub,
    backup: &'a mut Backup,
}

/// Whether this start backed the database up yet.
#[derive(Default)]
struct Backup {
    done: bool,
    /// Where it went (nowhere for a database in memory).
    path: Option<PathBuf>,
}

impl Run<'_> {
    /// Reads the data as it is now.
    pub fn read<R>(&self, read: impl FnOnce(&Reader<'_>) -> Result<R, Error>) -> Result<R, Error> {
        self.hub.read(read)
    }

    /// Applies `action` as the app, in one transaction, after backing the
    /// database up if nothing else did this start.
    pub fn apply(&mut self, action: &dyn Action) -> Result<Applied, Error> {
        if !self.backup.done {
            self.backup.path = self.hub.backup()?;
            self.backup.done = true;
            if let Some(path) = &self.backup.path {
                tracing::info!("Backed up the data layer as {} before migrating data", path.display());
            }
        }
        self.hub.apply(&Actor::App, action)
    }
}

/// An entity read by its stored key, without interpreting the old domain shape.
#[derive(Debug)]
pub struct EntityRow {
    pub id: String,
    pub body: serde_json::Value,
}

impl EntityRow {
    /// Reads the rows of `kind` matching SQL over `id` and `body`.
    pub fn matching(
        read: &Reader<'_>,
        kind: &str,
        condition: &str,
        values: &[&dyn crate::ToSql],
    ) -> Result<Vec<Self>, Error> {
        let sql = format!("SELECT id, body FROM entities WHERE kind = ?1 AND ({condition}) ORDER BY id");
        let mut statement = read.conn.prepare(&sql)?;
        let params = std::iter::once(&kind as &dyn crate::ToSql).chain(values.iter().copied());
        let rows = statement.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (id, body) = row?;
            let body = serde_json::from_str(&body).map_err(|err| Error::Corrupt(format!("{kind} {id}: {err}")))?;
            Ok(Self { id, body })
        })
        .collect()
    }

    /// Writes the row through the action, keeping the stored key.
    pub fn put(&self, tx: &mut crate::Tx<'_>, kind: &'static str) {
        tx.put_entity(kind, self.id.clone(), &self.body);
    }

    /// Removes the old row through the action.
    pub fn delete(&self, tx: &mut crate::Tx<'_>, kind: &'static str) {
        tx.delete_entity(kind, &self.id);
    }
}
/// An ordered item without interpreting its old domain shape.
#[derive(Debug)]
pub struct SequenceRow<T> {
    pub owner: String,
    pub index: usize,
    pub body: serde_json::Value,
    item: std::marker::PhantomData<T>,
}

impl<T: crate::SeqItem> SequenceRow<T> {
    /// Reads only the items of this kind matching SQL over their bodies.
    pub fn matching(read: &Reader<'_>, condition: &str) -> Result<Vec<Self>, Error> {
        let sql = format!("SELECT owner, idx, body FROM sequences WHERE kind = ?1 AND ({condition})");
        let mut statement = read.conn.prepare(&sql)?;
        let rows = statement.query_map([T::KIND], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
        })?;
        rows.map(|row| {
            let (owner, index, body) = row?;
            let body = serde_json::from_str(&body)
                .map_err(|err| Error::Corrupt(format!("{} {owner}.{index}: {err}", T::KIND)))?;
            Ok(Self { owner, index: usize::try_from(index).unwrap_or_default(), body, item: std::marker::PhantomData })
        })
        .collect()
    }

    /// Replaces the item at its original position.
    pub fn put(&self, tx: &mut crate::Tx<'_>) {
        tx.put_sequence_item(T::KIND, &self.owner, self.index, &self.body);
    }
}

/// The payload of an existing outbox effect. Its id, state and retry schedule stay as they were.
#[derive(Debug)]
pub struct EffectPayload {
    pub id: String,
    pub body: serde_json::Value,
}

impl EffectPayload {
    /// Reads the payloads of this effect kind matching SQL over `payload`.
    pub fn matching(read: &Reader<'_>, kind: &str, condition: &str) -> Result<Vec<Self>, Error> {
        let sql = format!("SELECT id, payload FROM outbox WHERE kind = ?1 AND ({condition})");
        let mut statement = read.conn.prepare(&sql)?;
        let rows = statement.query_map([kind], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, body) = row?;
            let body = serde_json::from_str(&body).map_err(|err| Error::Corrupt(format!("{kind} {id}: {err}")))?;
            Ok(Self { id, body })
        })
        .collect()
    }

    /// Rewrites the payload in place, keeping the effect's retry state.
    pub fn put(&self, tx: &mut crate::Tx<'_>) {
        if let Err(err) = tx
            .tx
            .execute("UPDATE outbox SET payload = ?1 WHERE id = ?2", rusqlite::params![self.body.to_string(), self.id])
        {
            tx.fail(err.into());
        }
    }
}

/// What a start's scripts did.
#[derive(Debug, Default)]
pub struct Report {
    /// The backup written before the first change, when there was one.
    pub backup: Option<PathBuf>,
    /// Each script's name, with how many rows it converted or why it failed.
    pub outcomes: Vec<(&'static str, Result<usize, Error>)>,
}

/// Runs `scripts` in order on `hub`; a failing one doesn't stop the others.
pub fn run(hub: &Hub, scripts: &[Script]) -> Report {
    let started = Instant::now();
    let mut backup = Backup::default();
    let mut outcomes = Vec::with_capacity(scripts.len());
    for script in scripts {
        let result = (script.run)(&mut Run { hub, backup: &mut backup });
        match &result {
            Ok(0) => {}
            Ok(converted) => tracing::info!(script = script.name, converted, "Migrated data"),
            Err(err) => tracing::error!(script = script.name, "Could not migrate data: {err}"),
        }
        outcomes.push((script.name, result));
    }
    tracing::debug!(elapsed = ?started.elapsed(), "Ran the data migrations");
    Report { backup: backup.path, outcomes }
}

// Reads in tests read best as closures.
#[cfg(test)]
#[allow(clippy::redundant_closure_for_method_calls)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::{Entity, Refused, Tx};

    /// A row that once kept its text in `old` and now keeps it in `text`.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Note {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old: Option<String>,
        #[serde(default)]
        text: String,
    }

    impl Entity for Note {
        const KIND: &'static str = "note";
        fn id(&self) -> String {
            self.id.clone()
        }
    }

    const OLD: &str = "json_type(body, '$.old') IS NOT NULL";

    struct Put(Vec<Note>);

    impl Action for Put {
        fn name(&self) -> &'static str {
            "note.put"
        }
        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            self.0.iter().for_each(|note| tx.put(note));
            Ok(())
        }
    }

    struct MoveText;

    impl Action for MoveText {
        fn name(&self) -> &'static str {
            "note.move_text"
        }
        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for mut note in tx.read().filter::<Note>(OLD, &[]).map_err(|err| Refused::Invalid(err.to_string()))? {
                note.text = note.old.take().unwrap_or_default();
                tx.put(&note);
            }
            Ok(())
        }
    }

    fn move_text(run: &mut Run<'_>) -> Result<usize, Error> {
        let old = run.read(|read| read.count_where::<Note>(OLD, &[]))?;
        if old > 0 {
            run.apply(&MoveText)?;
        }
        Ok(old)
    }

    fn fail(_: &mut Run<'_>) -> Result<usize, Error> {
        Err(Error::Corrupt("a row that doesn't read".into()))
    }

    const SCRIPTS: &[Script] =
        &[Script { name: "2026_12_01_fails", run: fail }, Script { name: "2026_12_08_note_text", run: move_text }];

    fn backups(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|e| e == "bak"))
            .count()
    }

    fn converted(report: &Report) -> Vec<Option<usize>> {
        report.outcomes.iter().map(|(_, result)| result.as_ref().ok().copied()).collect()
    }

    #[test]
    fn a_script_converts_old_rows_once_after_one_backup_and_a_failing_one_stops_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
        let old = |id: &str| Note { id: id.into(), old: Some(format!("{id}!")), text: String::new() };
        let new = Note { id: "c".into(), old: None, text: "c!".into() };
        hub.apply(&Actor::App, &Put(vec![old("a"), old("b"), new.clone()])).unwrap();

        let report = run(&hub, SCRIPTS);
        assert_eq!(converted(&report), [None, Some(2)], "the failure doesn't stop the next script");
        let backup = report.backup.expect("a backup before the change");
        assert!(backup.file_name().unwrap().to_string_lossy().starts_with("hub.db.v"));
        // The backup is the data as it was.
        let kept = Hub::read_file(&backup, |read| read.get::<Note>("a")).unwrap();
        assert_eq!(kept, Some(old("a")));
        let notes = hub.read(|read| read.all::<Note>()).unwrap();
        assert!(notes.iter().all(|note| note.old.is_none() && note.text == format!("{}!", note.id)));
        assert!(notes.contains(&new));

        // Nothing left to convert: nothing written, no backup.
        let seq = hub.changes_since(0).unwrap().len();
        let report = run(&hub, SCRIPTS);
        assert_eq!(converted(&report), [None, Some(0)]);
        assert!(report.backup.is_none());
        assert_eq!(hub.changes_since(0).unwrap().len(), seq);
        assert_eq!(backups(dir.path()), 1);
    }

    #[test]
    fn a_start_with_nothing_to_convert_writes_no_backup() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
        hub.apply(&Actor::App, &Put(vec![Note { id: "a".into(), old: None, text: "a".into() }])).unwrap();
        let report = run(&hub, SCRIPTS);
        assert_eq!(converted(&report), [None, Some(0)]);
        assert!(report.backup.is_none());
        assert_eq!(backups(dir.path()), 0);
    }
}
