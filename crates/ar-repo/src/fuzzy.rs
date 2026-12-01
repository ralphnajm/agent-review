//! Finding paths by a few typed letters, as a file picker does: `chrs` finds
//! `src/ui/chat.rs`. The letters must appear in order; matches at the start of
//! a name or word, in a row, and in the file name rank higher, and shorter
//! paths win ties.
//!
//! Matching ignores case unless the query has a capital letter. Words in the
//! query separated by spaces each have to match, in any order.

/// Where a query matched a path, and how well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Higher is better.
    pub score: i32,
    /// The matched characters, as char indices into the path, ascending.
    pub positions: Vec<usize>,
}

/// A candidate that matched, by its index among the candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
    pub index: usize,
    pub score: i32,
    pub positions: Vec<usize>,
}

const MATCH: i32 = 16;
/// The first letter of a path segment.
const SEGMENT_START: i32 = 32;
/// The first letter of a word: after `_`, `-`, `.` or a space, or a capital after a small letter.
const WORD_START: i32 = 20;
/// A letter right after the previous match.
const CONSECUTIVE: i32 = 24;
/// A letter in the file name, the last segment.
const IN_NAME: i32 = 8;
/// Leaving a run of matched letters, so finishing a run beats jumping to a word start.
const GAP_START: i32 = 12;
/// Each letter skipped between two matches.
const GAP: i32 = 2;
/// Each letter of the path, so shorter paths win ties.
const LENGTH: i32 = 1;

/// How well `query` matches `path`; `None` when it doesn't. An empty query
/// matches everything with a score of zero.
pub fn score(query: &str, path: &str) -> Option<Match> {
    let path: Vec<char> = path.chars().collect();
    let case_sensitive = query.chars().any(char::is_uppercase);
    let mut total = 0;
    let mut positions = Vec::new();
    for word in query.split_whitespace() {
        let word: Vec<char> = word.chars().collect();
        let found = score_word(&word, &path, case_sensitive)?;
        total += found.score;
        positions.extend(found.positions);
    }
    if positions.is_empty() {
        return Some(Match { score: 0, positions });
    }
    positions.sort_unstable();
    positions.dedup();
    Some(Match { score: total - LENGTH * len(path.len()), positions })
}

/// The candidates `query` matches, best first, at most `limit`. With an empty
/// query, the first `limit` candidates in their order.
pub fn rank<S: AsRef<str>>(query: &str, candidates: &[S], limit: usize) -> Vec<Ranked> {
    if query.trim().is_empty() {
        return (0..candidates.len().min(limit))
            .map(|index| Ranked { index, score: 0, positions: Vec::new() })
            .collect();
    }
    let mut ranked: Vec<Ranked> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let found = score(query, candidate.as_ref())?;
            Some(Ranked { index, score: found.score, positions: found.positions })
        })
        .collect();
    // Stable, so equal scores keep the candidates' order.
    ranked.sort_by_key(|ranked| std::cmp::Reverse(ranked.score));
    ranked.truncate(limit);
    ranked
}

fn len(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn same(a: char, b: char, case_sensitive: bool) -> bool {
    if case_sensitive { a == b } else { a == b || a.to_lowercase().eq(b.to_lowercase()) }
}

/// What a match of `path[at]` earns besides [`MATCH`].
fn bonus(path: &[char], at: usize, name_start: usize) -> i32 {
    let start = match at.checked_sub(1).map(|before| (path[before], path[at])) {
        None | Some(('/' | '\\', _)) => SEGMENT_START,
        Some(('_' | '-' | '.' | ' ', _)) => WORD_START,
        Some((before, current)) if before.is_lowercase() && current.is_uppercase() => WORD_START,
        _ => 0,
    };
    start + if at >= name_start { IN_NAME } else { 0 }
}

/// The best alignment of `word` in `path`: for each letter of the word and
/// each place in the path, the best score with that letter matched there.
fn score_word(word: &[char], path: &[char], case_sensitive: bool) -> Option<Match> {
    let (n, m) = (word.len(), path.len());
    if n == 0 || n > m {
        return (n == 0).then(|| Match { score: 0, positions: Vec::new() });
    }
    // Quick check that the letters appear in order before the full search.
    let mut letters = word.iter().peekable();
    for c in path {
        if letters.peek().is_some_and(|w| same(**w, *c, case_sensitive)) {
            letters.next();
        }
    }
    if letters.peek().is_some() {
        return None;
    }
    let name_start = path.iter().rposition(|c| matches!(c, '/' | '\\')).map_or(0, |slash| slash + 1);
    // `best[i][j]`: the best score with word[i] matched at path[j]; `from` the
    // place word[i - 1] matched for it.
    let mut best = vec![vec![None::<i32>; m]; n];
    let mut from = vec![vec![0usize; m]; n];
    for i in 0..n {
        // The best match of word[i - 1] at least two places back, with the
        // letters skipped since taken off.
        let mut gapped: Option<(i32, usize)> = None;
        for j in i..m {
            if i > 0 && j >= 2 {
                let skipped_one = best[i - 1][j - 2].map(|score| (score - GAP_START - GAP, j - 2));
                let further = gapped.map(|(score, at)| (score - GAP, at));
                gapped = match (further, skipped_one) {
                    (Some(a), Some(b)) => Some(if a.0 > b.0 { a } else { b }),
                    (a, b) => a.or(b),
                };
            }
            if !same(word[i], path[j], case_sensitive) {
                continue;
            }
            let here = MATCH + bonus(path, j, name_start);
            if i == 0 {
                best[i][j] = Some(here);
                continue;
            }
            let consecutive =
                j.checked_sub(1).and_then(|before| best[i - 1][before].map(|s| (s + CONSECUTIVE, before)));
            let chosen = match (consecutive, gapped) {
                (Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
                (a, b) => a.or(b),
            };
            if let Some((score, at)) = chosen {
                best[i][j] = Some(score + here);
                from[i][j] = at;
            }
        }
    }
    let (end, score) = best[n - 1]
        .iter()
        .enumerate()
        .filter_map(|(j, score)| score.map(|s| (j, s)))
        .max_by_key(|(j, s)| (*s, std::cmp::Reverse(*j)))?;
    let mut positions = vec![end; n];
    for i in (1..n).rev() {
        positions[i - 1] = from[i][positions[i]];
    }
    Some(Match { score, positions })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best<'a>(query: &str, paths: &[&'a str]) -> Vec<&'a str> {
        rank(query, paths, 10).into_iter().map(|ranked| paths[ranked.index]).collect()
    }

    #[test]
    fn letters_must_appear_in_order() {
        assert!(score("chrs", "src/ui/chat.rs").is_some());
        assert!(score("srhc", "src/ui/chat.rs").is_none());
        assert!(score("chatx", "src/ui/chat.rs").is_none());
        assert_eq!(score("", "anything").unwrap().score, 0);
    }

    #[test]
    fn positions_point_at_the_best_letters() {
        assert_eq!(score("chat", "src/ui/chat.rs").unwrap().positions, [7, 8, 9, 10]);
        // The `c` of the name, not the one in `src`.
        assert_eq!(score("crs", "src/ui/chat.rs").unwrap().positions, [7, 12, 13]);
        // A run in a folder's name, not its start and the next name's first letter.
        assert_eq!(score("chat", "src/ui/chat/tool.rs").unwrap().positions, [7, 8, 9, 10]);
    }

    #[test]
    fn ranks_names_and_word_starts_first() {
        let paths = ["docs/chapter.md", "src/ui/chat.rs", "crates/ar-agents/src/transcript.rs", "src/ui/check.rs"];
        assert_eq!(best("chat", &paths)[0], "src/ui/chat.rs");
        assert_eq!(best("chat.rs", &paths)[0], "src/ui/chat.rs");
        assert_eq!(best("transcript", &paths), ["crates/ar-agents/src/transcript.rs"]);
        assert_eq!(best("aa", &paths)[0], "crates/ar-agents/src/transcript.rs");
    }

    #[test]
    fn shorter_paths_win_ties() {
        assert_eq!(best("main", &["a/b/c/main.rs", "src/main.rs"]), ["src/main.rs", "a/b/c/main.rs"]);
    }

    #[test]
    fn capitals_make_it_case_sensitive() {
        assert!(score("readme", "README.md").is_some());
        assert!(score("README", "readme.md").is_none());
        assert_eq!(best("cv", &["src/chat_view.rs", "src/ChatView.rs", "src/cover.rs"]).len(), 3);
        assert!(score("CV", "src/ChatView.rs").is_some());
    }

    #[test]
    fn every_word_must_match() {
        let paths = ["src/ui/chat.rs", "crates/ar-agents/src/lib.rs", "src/ui/mod.rs"];
        assert_eq!(best("ui chat", &paths), ["src/ui/chat.rs"]);
        assert_eq!(best("lib agents", &paths), ["crates/ar-agents/src/lib.rs"]);
    }

    #[test]
    fn an_empty_query_keeps_the_order() {
        let ranked = rank("  ", &["b", "a", "c"], 2);
        assert_eq!(ranked.iter().map(|r| r.index).collect::<Vec<_>>(), [0, 1]);
    }
}
