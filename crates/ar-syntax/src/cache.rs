//! Highlights kept by content, so a version of a file, a hunk or a code
//! block is parsed once; and checkpoints for texts that grow.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::{Arc, Mutex, PoisonError};

use crate::Language;
use crate::highlight::{Highlights, State};

/// The most text, in bytes, whose highlights are kept.
const MAX_CACHED_BYTES: usize = 32 << 20;
/// The most texts whose highlights are kept.
const MAX_ENTRIES: usize = 2048;
/// The most growing texts followed at once.
const MAX_CHECKPOINTS: usize = 8;
/// Growing texts larger than this aren't followed.
const MAX_CHECKPOINT_BYTES: usize = 512 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    language: Language,
    hash: u64,
    len: usize,
}

impl Key {
    fn of(language: Language, text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self { language, hash: hasher.finish(), len: text.len() }
    }
}

struct Entry {
    highlights: Arc<Highlights>,
    used: u64,
}

/// Where parsing a growing text got to: its whole lines so far, and the
/// parser's state after them.
pub(crate) struct Checkpoint {
    pub(crate) language: Language,
    pub(crate) text: String,
    pub(crate) state: State,
    /// The latest version's highlights in the cache, which the next one
    /// replaces: a text streaming in keeps one entry, not one per token.
    pub(crate) latest: Option<Key>,
}

impl Checkpoint {
    pub(crate) fn new(language: Language) -> Self {
        Self { language, text: String::new(), state: State::new(language), latest: None }
    }
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    bytes: usize,
    clock: u64,
    /// Most recently used last.
    checkpoints: Vec<Checkpoint>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Cache) -> R) -> R {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    f(cache.get_or_insert_with(Cache::default))
}

pub(crate) fn find(language: Language, text: &str) -> Option<Arc<Highlights>> {
    let key = Key::of(language, text);
    with(|cache| {
        cache.clock += 1;
        let clock = cache.clock;
        cache.entries.get_mut(&key).map(|entry| {
            entry.used = clock;
            entry.highlights.clone()
        })
    })
}

pub(crate) fn store(language: Language, text: &str, highlights: Arc<Highlights>) -> Key {
    let key = Key::of(language, text);
    with(|cache| cache.insert(key, highlights, MAX_CACHED_BYTES, MAX_ENTRIES));
    key
}

/// Drops what `key` keeps.
pub(crate) fn forget(key: Key) {
    with(|cache| {
        if cache.entries.remove(&key).is_some() {
            cache.bytes -= key.len;
        }
    });
}

impl Cache {
    /// Keeps `highlights`, then lets the least recently used go until at
    /// most `max_bytes` of text and `max_entries` texts are kept.
    fn insert(&mut self, key: Key, highlights: Arc<Highlights>, max_bytes: usize, max_entries: usize) {
        self.clock += 1;
        if self.entries.insert(key, Entry { highlights, used: self.clock }).is_none() {
            self.bytes += key.len;
        }
        while self.bytes > max_bytes || self.entries.len() > max_entries {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, entry)| entry.used).map(|(key, _)| *key) else {
                break;
            };
            self.entries.remove(&oldest);
            self.bytes -= oldest.len;
        }
    }
}

/// The checkpoint of the longest earlier version of `text`, taken out
/// while it's carried on with.
pub(crate) fn take_checkpoint(language: Language, text: &str) -> Option<Checkpoint> {
    with(|cache| {
        let at = cache
            .checkpoints
            .iter()
            .enumerate()
            .filter(|(_, checkpoint)| checkpoint.language == language && text.starts_with(&checkpoint.text))
            .max_by_key(|(_, checkpoint)| checkpoint.text.len())
            .map(|(at, _)| at)?;
        Some(cache.checkpoints.remove(at))
    })
}

pub(crate) fn put_checkpoint(checkpoint: Checkpoint) {
    // Without a whole line yet it's no better than starting over, and any
    // text would take it for its own.
    if checkpoint.text.is_empty() || checkpoint.text.len() > MAX_CHECKPOINT_BYTES {
        return;
    }
    with(|cache| {
        if cache.checkpoints.len() >= MAX_CHECKPOINTS {
            cache.checkpoints.remove(0);
        }
        cache.checkpoints.push(checkpoint);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cached, highlight, highlight_growing};

    #[test]
    fn a_version_is_highlighted_once() {
        let language = Language::for_fence("rust").unwrap();
        let text = "fn cached_once() {}\n";
        assert!(cached(language, text).is_none());
        let first = highlight(language, text);
        let again = highlight(language, text);
        assert!(Arc::ptr_eq(&first, &again), "the same text comes from the cache");
        assert!(Arc::ptr_eq(&first, &cached(language, text).unwrap()));
        // Another version, or the same text in another language, is its own.
        assert!(cached(language, "fn cached_once() { 1 }\n").is_none());
        assert!(cached(Language::for_fence("go").unwrap(), text).is_none());
    }

    #[test]
    fn a_growing_text_carries_on_from_its_checkpoint() {
        let language = Language::for_fence("python").unwrap();
        let start = "def grows():\n    return 1\n";
        highlight_growing(language, start);
        let checkpoint =
            take_checkpoint(language, &format!("{start}x = 2")).expect("a checkpoint for the earlier text");
        assert_eq!(checkpoint.text, start);
        put_checkpoint(checkpoint);
        // A text that isn't a continuation starts over.
        assert!(take_checkpoint(language, "something else\n").is_none());
    }

    #[test]
    fn a_growing_text_keeps_only_its_latest_version() {
        let language = Language::for_fence("ruby").unwrap();
        let first = "def keeps_latest\n  1";
        let second = "def keeps_latest\n  1 + 2";
        highlight_growing(language, first);
        highlight_growing(language, second);
        assert!(cached(language, first).is_none(), "the earlier version made way");
        assert!(cached(language, second).is_some());
    }

    #[test]
    fn the_least_recently_used_go_first() {
        let mut cache = Cache::default();
        let language = Language::for_fence("rust").unwrap();
        let key = |text: &str| Key::of(language, text);
        cache.insert(key("aa"), Arc::default(), 6, 10);
        cache.insert(key("bb"), Arc::default(), 6, 10);
        cache.insert(key("cc"), Arc::default(), 6, 10);
        // Using the first keeps it; the next one in goes past the size and the second goes.
        cache.clock += 1;
        cache.entries.get_mut(&key("aa")).unwrap().used = cache.clock;
        cache.insert(key("dd"), Arc::default(), 6, 10);
        assert!(cache.entries.contains_key(&key("aa")));
        assert!(!cache.entries.contains_key(&key("bb")));
        assert_eq!(cache.bytes, 6);
        cache.insert(key("ee"), Arc::default(), 100, 2);
        assert_eq!(cache.entries.len(), 2);
    }
}
