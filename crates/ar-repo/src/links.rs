//! File references in text an agent or the user wrote: `src/main.rs`,
//! `src/main.rs:12`, `src/main.rs:12:5`, `src/main.rs#L12`, `@src/main.rs`,
//! so they can be shown as links to the file.
//!
//! What looks like a path isn't always one; callers keep the references that
//! name a file in the workspace.

use std::ops::Range;

/// Something in a text that looks like a reference to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// The whole reference in the text, in bytes, with its line and any `@`.
    pub range: Range<usize>,
    /// The path as written, without the line.
    pub path: String,
    /// The line it points at, counting from 1.
    pub line: Option<u32>,
}

/// The references to files in `text`, in order.
pub fn find(text: &str) -> Vec<FileRef> {
    let mut found = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        if is_separator(c) {
            if let Some(from) = start.take() {
                found.extend(parse(text, from..at));
            }
        } else if start.is_none() {
            start = Some(at);
        }
    }
    found
}

fn is_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | '|')
}

/// The reference in the word at `range` of `text`, if it is one.
fn parse(text: &str, range: Range<usize>) -> Option<FileRef> {
    let mut word = &text[range.clone()];
    // Punctuation that ends a sentence isn't part of the path.
    let trimmed = word.trim_end_matches(['.', ':', '!', '?']);
    let end = range.start + trimmed.len();
    word = trimmed;
    let word = word.strip_prefix('@').unwrap_or(word);
    if word.contains("://") || word.starts_with('-') {
        return None;
    }
    let (path, line) = split_line(word);
    let path = path.strip_prefix("./").unwrap_or(path);
    if !looks_like_path(path) {
        return None;
    }
    Some(FileRef { range: range.start..end, path: path.to_owned(), line })
}

/// `path:12`, `path:12:5`, `path:12-20` and `path#L12` into the path and its line.
fn split_line(word: &str) -> (&str, Option<u32>) {
    if let Some((path, anchor)) = word.split_once("#L") {
        let digits: String = anchor.chars().take_while(char::is_ascii_digit).collect();
        return (path, digits.parse().ok());
    }
    let mut parts = word.splitn(3, ':');
    let path = parts.next().unwrap_or_default();
    match parts.next() {
        Some(line) => {
            let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
            match digits.parse() {
                Ok(line) if !digits.is_empty() => (path, Some(line)),
                _ => (word, None),
            }
        }
        None => (path, None),
    }
}

/// A file name with an extension, or a path with a folder in it: `main.rs`,
/// `src/main`, `docs/`; not `3.5` or `e.g.`.
fn looks_like_path(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    if path.is_empty() || path.contains(':') {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let has_extension = name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !ext.is_empty()
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
            && (stem.len() > 1 || ext.len() > 1)
    });
    has_extension || path.contains('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(text: &str) -> Vec<(&str, String, Option<u32>)> {
        find(text).into_iter().map(|r| (&text[r.range.clone()], r.path, r.line)).collect()
    }

    #[test]
    fn finds_paths_with_and_without_lines() {
        assert_eq!(
            refs("See src/ui/chat.rs:42 and Cargo.toml."),
            [("src/ui/chat.rs:42", "src/ui/chat.rs".into(), Some(42)), ("Cargo.toml", "Cargo.toml".into(), None)]
        );
        assert_eq!(refs("(src/main.rs:12:5)"), [("src/main.rs:12:5", "src/main.rs".into(), Some(12))]);
        assert_eq!(refs("`lib.rs#L7`"), [("lib.rs#L7", "lib.rs".into(), Some(7))]);
        assert_eq!(
            refs("@src/ui/ and ./README.md:3-9"),
            [("@src/ui/", "src/ui/".into(), None), ("./README.md:3-9", "README.md".into(), Some(3))]
        );
    }

    #[test]
    fn leaves_prose_and_urls_alone() {
        assert_eq!(refs("Version 3.5 is out, e.g. today: https://example.com/a.html"), []);
        assert_eq!(refs("Run cargo test -p ar-repo --lib"), []);
        assert_eq!(refs("a me@example.com"), [("me@example.com", "me@example.com".into(), None)]);
    }

    #[test]
    fn ranges_cover_the_reference_in_the_text() {
        let text = "é src/a.rs: done";
        let found = find(text);
        assert_eq!(&text[found[0].range.clone()], "src/a.rs");
    }
}
