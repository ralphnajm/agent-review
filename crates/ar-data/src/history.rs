//! Local search over conversation titles and the text of user and agent messages.

use std::{collections::HashMap, ops::Range};

use rusqlite::{OptionalExtension as _, params};

use crate::{Error, Reader};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Excerpt {
    pub text: String,
    /// Byte ranges in the original text, for highlighting the matching prefixes.
    pub matches: Vec<Range<usize>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Hit {
    pub id: String,
    pub title_matches: Vec<Range<usize>>,
    pub excerpt: Excerpt,
}

/// Checks each query word across the title and all messages in the same thread.
/// The caller supplies eligible threads in display order. With no message hit,
/// show the latest message.
pub fn search(read: &Reader<'_>, threads: &[(String, String)], query: &str) -> Result<Vec<Hit>, Error> {
    let words = words(query);
    if threads.is_empty() || (words.is_empty() && !query.trim().is_empty()) {
        return Ok(Vec::new());
    }
    let mut matching_message = read.conn.prepare_cached(
        "SELECT owner, max(idx) FROM history_text
         JOIN history_messages AS m ON m.rowid = history_text.rowid
         WHERE history_text MATCH ?1 GROUP BY owner",
    )?;
    let message_hits = words
        .iter()
        .map(|word| {
            let rows = matching_message
                .query_map([format!("\"{word}\"*")], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
            rows.collect::<Result<HashMap<_, _>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut latest = read.conn.prepare_cached("SELECT max(idx) FROM history_messages WHERE owner = ?1")?;
    let mut at = read.conn.prepare_cached(
        "SELECT json_extract(body, '$.text') FROM sequences
         WHERE kind = 'transcript_item' AND owner = ?1 AND idx = ?2",
    )?;
    let mut hits = Vec::new();
    for (id, title) in threads {
        let mut index = None;
        let matched = words.iter().zip(&message_hits).all(|(word, messages)| {
            if let Some(&next) = messages.get(id) {
                index = index.max(Some(next));
                true
            } else {
                !prefixes(title, word).is_empty()
            }
        });
        if !matched {
            continue;
        }
        let index = match index {
            Some(index) => Some(index),
            None => latest.query_row([id], |row| row.get::<_, Option<i64>>(0))?,
        };
        let text = at.query_row(params![id, index], |row| row.get::<_, String>(0)).optional()?;
        hits.push(Hit {
            id: id.clone(),
            title_matches: highlights(title, &words),
            excerpt: text.map_or_else(Excerpt::default, |text| excerpt(&text, &words)),
        });
    }
    Ok(hits)
}

fn words(text: &str) -> Vec<String> {
    let mut words: Vec<_> =
        text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).map(str::to_lowercase).collect();
    words.sort_unstable();
    words.dedup();
    words
}

fn prefixes(text: &str, word: &str) -> Vec<Range<usize>> {
    let mut start = 0;
    text.match_indices(|c: char| !c.is_alphanumeric())
        .chain(std::iter::once((text.len(), "")))
        .filter_map(|(end, separator)| {
            let at = start;
            start = end + separator.len();
            let prefix: String = text[at..end].chars().take(word.chars().count()).collect();
            (prefix.to_lowercase() == word).then_some(at..at + prefix.len())
        })
        .collect()
}

fn highlights(text: &str, words: &[String]) -> Vec<Range<usize>> {
    let mut ranges: Vec<_> = words.iter().flat_map(|word| prefixes(text, word)).collect();
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut().filter(|last| range.start < last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

fn excerpt(message: &str, words: &[String]) -> Excerpt {
    const LENGTH: usize = 160;
    const LEAD: usize = 36;
    let flat = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = highlights(&flat, words).first().map_or(0, |range| range.start);
    let start = flat[..first].char_indices().rev().nth(LEAD).map_or(0, |(at, _)| at);
    let end = flat[start..].char_indices().nth(LENGTH).map_or(flat.len(), |(at, _)| start + at);
    let mut text = String::new();
    if start > 0 {
        text.push('…');
    }
    text.push_str(&flat[start..end]);
    if end < flat.len() {
        text.push('…');
    }
    let matches = highlights(&text, words);
    Excerpt { text, matches }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Action, Actor, Hub, Refused, SeqItem, Tx, migrate};

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(transparent)]
    struct Message(serde_json::Value);

    impl SeqItem for Message {
        const KIND: &'static str = "transcript_item";
    }

    struct Edit {
        index: usize,
        item: Option<Message>,
    }

    impl Action for Edit {
        fn name(&self) -> &'static str {
            "test.history_edit"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            if let Some(item) = &self.item {
                tx.put_at("one", self.index, item);
            } else {
                tx.truncate::<Message>("one", self.index);
            }
            Ok(())
        }
    }

    #[test]
    fn search_index_tracks_saved_messages_and_matches_words_across_the_thread() {
        let hub = Hub::in_memory().unwrap();
        let write = |index, kind, text| {
            let item = Some(Message(json!({"type": kind, "text": text})));
            hub.apply(&Actor::App, &Edit { index, item }).unwrap();
        };
        write(0, "user", "Check the Zirconium.");
        write(1, "thinking", "The secret thought.");
        write(2, "agent", "The Café passed.");
        let threads = [("one".into(), "Build report".into()), ("two".into(), "Zircon".into())];
        let find = |query| hub.read(|read| search(read, &threads, query)).unwrap();

        let hits = find("BUILD zircon CAFÉ");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "one");
        assert_eq!(hits[0].title_matches, vec![0..5]);
        assert_eq!(hits[0].excerpt.text, "The Café passed.");
        assert_eq!(hits[0].excerpt.matches, vec![4..9]);
        assert_eq!(find("zircon")[0].excerpt.text, "Check the Zirconium.");
        assert_eq!(find("")[0].excerpt.text, "The Café passed.");
        assert_eq!(find("thought"), []);
        assert_eq!(find("zircon absent"), []);

        write(0, "user", "Check the platinum.");
        assert_eq!(find("zircon").iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(), ["two"]);
        assert_eq!(find("platinum").len(), 1);
        hub.apply(&Actor::App, &Edit { index: 0, item: None }).unwrap();
        assert_eq!(find("platinum"), []);
        assert_eq!(find("café"), []);
        assert_eq!(find("build")[0].excerpt.text, "");
    }

    #[test]
    fn schema_upgrade_indexes_existing_messages() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        migrate::migrate_with(&mut conn, None, &migrate::STEPS[..7]).unwrap();
        conn.execute(
            "INSERT INTO sequences VALUES ('transcript_item', 'one', 0, ?1)",
            [json!({"type": "agent", "text": "Backfill this message."}).to_string()],
        )
        .unwrap();
        migrate::migrate(&mut conn, None).unwrap();
        let hits = search(&Reader { conn: &conn }, &[("one".into(), "Old chat".into())], "backfill").unwrap();
        assert_eq!(hits[0].excerpt.text, "Backfill this message.");
    }
}
