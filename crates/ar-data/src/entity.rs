//! Typed entities, kept as JSON by kind and id, and reading them.

use rusqlite::types::ToSql;
use rusqlite::{Connection, OptionalExtension as _, params, params_from_iter};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::hub::Error;

/// Something the data layer keeps: a kind (its table, in effect) and an id
/// within it, with its body as JSON.
pub trait Entity: Serialize + DeserializeOwned {
    /// Such as `usage`; stable, since it's what the rows are filed under.
    const KIND: &'static str;
    fn id(&self) -> String;
}

/// An item of an ordered sequence an owner has, such as a thread's
/// transcript: kept a row per item by its place (in the `sequences` table),
/// so a window of a long one reads without the rest.
pub trait SeqItem: Serialize + DeserializeOwned {
    /// Such as `transcript_item`; stable, since it's what the rows are filed under.
    const KIND: &'static str;
}

/// Reads entities over one connection: a read connection, or the write
/// transaction an action runs in.
#[derive(Debug)]
pub struct Reader<'a> {
    pub(crate) conn: &'a Connection,
}

impl Reader<'_> {
    /// The latest commit touching the requested kinds, including from other processes.
    pub fn revision(&self, kinds: &[&str]) -> Result<i64, Error> {
        let placeholders = vec!["?"; kinds.len()].join(", ");
        let query = format!("SELECT coalesce(max(seq), 0) FROM changes WHERE kind IN ({placeholders})");
        Ok(self.conn.query_row(&query, params_from_iter(kinds), |row| row.get(0))?)
    }

    /// The entity `id` of kind `T`, if there is one.
    pub fn get<T: Entity>(&self, id: &str) -> Result<Option<T>, Error> {
        let body: Option<String> = self
            .conn
            .query_row("SELECT body FROM entities WHERE kind = ?1 AND id = ?2", params![T::KIND, id], |row| row.get(0))
            .optional()?;
        body.map(|body| parse::<T>(&body, id)).transpose()
    }

    /// When the entity `id` of kind `T` was last written (Unix seconds), if there is one.
    pub fn updated_at<T: Entity>(&self, id: &str) -> Result<Option<i64>, Error> {
        Ok(self
            .conn
            .query_row("SELECT updated_at FROM entities WHERE kind = ?1 AND id = ?2", params![T::KIND, id], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// Every entity of kind `T`, by id.
    pub fn all<T: Entity>(&self) -> Result<Vec<T>, Error> {
        self.filter::<T>("", &[])
    }

    /// The entities of kind `T` that `condition` holds for, by id: SQL over
    /// `body`, the entity's JSON, with `?2`, `?3`… for `values` (`?1` is the
    /// kind), such as `json_extract(body, '$.agent') = ?2`.
    pub fn filter<T: Entity>(&self, condition: &str, values: &[&dyn ToSql]) -> Result<Vec<T>, Error> {
        let condition = if condition.is_empty() { String::new() } else { format!(" AND ({condition})") };
        let sql = format!("SELECT id, body FROM entities WHERE kind = ?1{condition} ORDER BY id");
        let mut statement = self.conn.prepare(&sql)?;
        let kind: &dyn ToSql = &T::KIND;
        let all = std::iter::once(kind).chain(values.iter().copied());
        let rows = statement.query_map(params_from_iter(all), |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
        let mut entities = Vec::new();
        for row in rows {
            let (id, body): (String, String) = row?;
            entities.push(parse::<T>(&body, &id)?);
        }
        Ok(entities)
    }

    /// How many entities of kind `T` `condition` holds for (as in [`Self::filter`]).
    pub fn count_where<T: Entity>(&self, condition: &str, values: &[&dyn ToSql]) -> Result<usize, Error> {
        let sql = format!("SELECT count(*) FROM entities WHERE kind = ?1 AND ({condition})");
        let kind: &dyn ToSql = &T::KIND;
        let all = std::iter::once(kind).chain(values.iter().copied());
        let count: i64 = self.conn.query_row(&sql, params_from_iter(all), |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or_default())
    }

    /// How many items `owner`'s sequence of `T` has (the place after its last).
    pub fn seq_len<T: SeqItem>(&self, owner: &str) -> Result<usize, Error> {
        let next: i64 = self.conn.query_row(
            "SELECT coalesce(max(idx) + 1, 0) FROM sequences WHERE kind = ?1 AND owner = ?2",
            params![T::KIND, owner],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(next).unwrap_or_default())
    }

    /// The items of `owner`'s sequence of `T` in `range`, in order, with their places.
    pub fn seq_range<T: SeqItem>(&self, owner: &str, range: std::ops::Range<usize>) -> Result<Vec<(usize, T)>, Error> {
        let mut statement = self.conn.prepare_cached(
            "SELECT idx, body FROM sequences WHERE kind = ?1 AND owner = ?2 AND idx >= ?3 AND idx < ?4 ORDER BY idx",
        )?;
        let (start, end) =
            (i64::try_from(range.start).unwrap_or(i64::MAX), i64::try_from(range.end).unwrap_or(i64::MAX));
        let rows = statement.query_map(params![T::KIND, owner, start, end], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (index, body) = row?;
            let item = serde_json::from_str(&body)
                .map_err(|err| Error::Corrupt(format!("{} {owner}.{index}: {err}", T::KIND)))?;
            items.push((usize::try_from(index).unwrap_or_default(), item));
        }
        Ok(items)
    }

    /// How many entities of kind `T` there are.
    pub fn count<T: Entity>(&self) -> Result<usize, Error> {
        let count: i64 =
            self.conn.query_row("SELECT count(*) FROM entities WHERE kind = ?1", params![T::KIND], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or_default())
    }
}

fn parse<T: Entity>(body: &str, id: &str) -> Result<T, Error> {
    serde_json::from_str(body).map_err(|err| Error::Corrupt(format!("{} {id}: {err}", T::KIND)))
}

/// A thread's transcript, item by item (`ar_store::thread_data` writes and reads it).
impl SeqItem for ar_agents::transcript::Item {
    const KIND: &'static str = "transcript_item";
}
