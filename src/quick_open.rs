//! What the global search (Ctrl+P) finds: a source per tab turns its local
//! data into [`Row`]s, and [`Index::search`] ranks them for what's typed, with
//! the matched letters for marking. No GPUI here: the palette in
//! `ui::quick_open` draws the hits and opens the [`Target`] of the one chosen.
//!
//! GitHub and Linear items (a pull request, an issue) can come in as rows of
//! their own through the same sources: `host` says where one lives.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ar_repo::files::Entry;
use ar_repo::fuzzy;
use ar_tasks::documents::DocId;
use ar_tasks::{ReviewId, Status, TaskId, ThreadRef};

/// The most results shown.
pub const LIMIT: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tab {
    Files,
    Tickets,
    Documents,
    Reviews,
    Conversations,
}

impl Tab {
    pub const ALL: [Self; 5] = [Self::Files, Self::Tickets, Self::Documents, Self::Reviews, Self::Conversations];

    pub fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Tickets => "Tickets",
            Self::Documents => "Documents",
            Self::Reviews => "Reviews",
            Self::Conversations => "Conversations",
        }
    }

    fn position(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or_default()
    }

    /// The tab after this one, the first after the last.
    pub fn next(self) -> Self {
        Self::ALL[(self.position() + 1) % Self::ALL.len()]
    }

    /// The tab before this one, the last before the first.
    pub fn previous(self) -> Self {
        Self::ALL[(self.position() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// What Enter on a row opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `path`, relative to `folder`.
    File {
        folder: Arc<Path>,
        path: String,
    },
    Ticket(TaskId),
    Document(DocId),
    Review(ReviewId),
    Conversation(ThreadRef),
    /// Not an item: the repo the files are searched in, picked from the repo chip.
    Repo(PathBuf),
}

/// One thing the search can find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub target: Target,
    /// Its key, such as `AH-237` or `CR-12`.
    pub key: Option<String>,
    /// A file's name, or the title of anything else.
    pub title: String,
    /// What's muted beside the title: a file's folder, a review's repo and state.
    pub detail: String,
    /// Its assignee or who it waits on, for the row's end.
    pub badge: Option<String>,
    /// A ticket's status, drawn as its icon.
    pub status: Option<Status>,
    /// Where it lives when not here (`github.com`, `linear.app`).
    pub host: Option<String>,
    /// More words a ticket is found by, after the title and key.
    pub purpose: String,
}

impl Row {
    pub fn new(target: Target, title: impl Into<String>) -> Self {
        Self {
            target,
            key: None,
            title: title.into(),
            detail: String::new(),
            badge: None,
            status: None,
            host: None,
            purpose: String::new(),
        }
    }

    #[must_use]
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    #[must_use]
    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = Some(badge.into());
        self
    }

    #[must_use]
    pub fn status(mut self, status: Status) -> Self {
        self.status = Some(status);
        self
    }

    #[must_use]
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }

    #[must_use]
    pub fn purpose(mut self, purpose: impl Into<String>) -> Self {
        self.purpose = purpose.into();
        self
    }
}

/// A row that matched, and which of its letters to mark (char indices).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hit {
    /// Its place among the index's rows.
    pub index: usize,
    pub key_marks: Vec<usize>,
    pub title_marks: Vec<usize>,
    pub detail_marks: Vec<usize>,
}

/// A tab's rows with the text each is matched against, made once so every
/// keystroke only ranks.
#[derive(Debug, Clone, Default)]
pub struct Index {
    files: bool,
    rows: Vec<Row>,
    texts: Vec<String>,
}

impl Index {
    pub fn new(tab: Tab, rows: Vec<Row>) -> Self {
        let files = tab == Tab::Files;
        let texts = rows.iter().map(|row| text_of(row, files)).collect();
        Self { files, rows, texts }
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows `query` matches, best first, at most `limit`. Without a query,
    /// the first rows in the order they were given. Tickets are also found by
    /// the words of their purpose, after those found by key and title.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Hit> {
        let mut hits: Vec<Hit> = fuzzy::rank(query, &self.texts, limit)
            .into_iter()
            .map(|found| self.split(found.index, &found.positions))
            .collect();
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        if hits.len() < limit && !words.is_empty() {
            let found: HashSet<usize> = hits.iter().map(|hit| hit.index).collect();
            let by_purpose = self.rows.iter().enumerate().filter(|(index, row)| {
                !found.contains(index) && {
                    let purpose = row.purpose.to_lowercase();
                    !purpose.is_empty() && words.iter().all(|word| purpose.contains(word))
                }
            });
            hits.extend(by_purpose.take(limit - hits.len()).map(|(index, _)| Hit { index, ..Hit::default() }));
        }
        hits
    }

    /// Where the matched letters of row `index`'s text (`positions`) fall in its parts.
    fn split(&self, index: usize, positions: &[usize]) -> Hit {
        let row = &self.rows[index];
        let mut hit = Hit { index, ..Hit::default() };
        if self.files {
            // `folder/name`: the folder's letters, a slash, then the name's.
            let folder = row.detail.chars().count();
            for &at in positions {
                if at < folder {
                    hit.detail_marks.push(at);
                } else if at > folder {
                    hit.title_marks.push(at - folder - 1);
                }
            }
            if row.detail.is_empty() {
                hit.title_marks = positions.to_vec();
            }
        } else {
            // `KEY title`, or just the title.
            let key = row.key.as_ref().map(|key| key.chars().count());
            for &at in positions {
                match key {
                    Some(key) if at < key => hit.key_marks.push(at),
                    Some(key) if at > key => hit.title_marks.push(at - key - 1),
                    Some(_) => {}
                    None => hit.title_marks.push(at),
                }
            }
        }
        hit
    }
}

/// What a row is matched against: a file's whole path, or its key and title.
fn text_of(row: &Row, file: bool) -> String {
    if file {
        if row.detail.is_empty() { row.title.clone() } else { format!("{}/{}", row.detail, row.title) }
    } else {
        match &row.key {
            Some(key) => format!("{key} {}", row.title),
            None => row.title.clone(),
        }
    }
}

/// A row for each file of `entries`, those in `changed` first: with nothing
/// typed, the files being worked on are what's offered.
pub fn file_rows(folder: &Arc<Path>, entries: &[Entry], changed: &[String]) -> Vec<Row> {
    let files: HashSet<&str> = entries.iter().filter(|entry| !entry.is_dir).map(|entry| entry.path.as_str()).collect();
    let first = changed.iter().map(String::as_str).filter(|path| files.contains(path));
    let first: Vec<&str> = {
        let mut seen = HashSet::new();
        first.filter(|path| seen.insert(*path)).collect()
    };
    let already: HashSet<&str> = first.iter().copied().collect();
    let rest = entries
        .iter()
        .filter(|entry| !entry.is_dir && !already.contains(entry.path.as_str()))
        .map(|entry| entry.path.as_str());
    first.iter().copied().chain(rest).map(|path| file_row(folder, path)).collect()
}

fn file_row(folder: &Arc<Path>, path: &str) -> Row {
    let (detail, name) = path.rsplit_once('/').unwrap_or(("", path));
    Row::new(Target::File { folder: folder.clone(), path: path.to_owned() }, name).detail(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> Entry {
        Entry { name: path.rsplit('/').next().unwrap().to_owned(), path: path.to_owned(), is_dir: false }
    }

    fn folder() -> Arc<Path> {
        Arc::from(Path::new("/repo"))
    }

    fn files(paths: &[&str], changed: &[&str]) -> Index {
        let entries: Vec<Entry> = paths.iter().map(|path| entry(path)).collect();
        let changed: Vec<String> = changed.iter().map(|path| (*path).to_owned()).collect();
        Index::new(Tab::Files, file_rows(&folder(), &entries, &changed))
    }

    fn ticket(id: u64, title: &str, purpose: &str) -> Row {
        Row::new(Target::Ticket(TaskId(id)), title).key(TaskId(id).to_string()).purpose(purpose)
    }

    #[test]
    fn a_file_is_its_name_with_its_folder() {
        let index = files(&["src/ui/chat.rs", "README.md"], &[]);
        let rows = index.rows();
        assert_eq!((rows[0].title.as_str(), rows[0].detail.as_str()), ("chat.rs", "src/ui"));
        assert_eq!((rows[1].title.as_str(), rows[1].detail.as_str()), ("README.md", ""));
        assert_eq!(rows[0].target, Target::File { folder: folder(), path: "src/ui/chat.rs".into() });
    }

    #[test]
    fn matched_letters_fall_in_the_name_and_the_folder() {
        let index = files(&["src/ui/chat.rs"], &[]);
        let hits = index.search("uichat", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].detail_marks, vec![4, 5]);
        assert_eq!(hits[0].title_marks, vec![0, 1, 2, 3]);
        let top = files(&["README.md"], &[]).search("read", 10);
        assert_eq!(top[0].title_marks, vec![0, 1, 2, 3]);
        assert_eq!(top[0].detail_marks, Vec::<usize>::new());
    }

    #[test]
    fn the_name_beats_a_folder_match() {
        let index = files(&["chat/other.rs", "src/chat.rs"], &[]);
        let hits = index.search("chat", 10);
        assert_eq!(index.rows()[hits[0].index].title, "chat.rs");
    }

    #[test]
    fn no_query_keeps_the_order_with_changed_files_first() {
        let index = files(&["a.rs", "b.rs", "c/d.rs"], &["c/d.rs", "gone.rs", "c/d.rs"]);
        let order: Vec<&str> = index.search("", 10).iter().map(|hit| index.rows()[hit.index].title.as_str()).collect();
        assert_eq!(order, ["d.rs", "a.rs", "b.rs"]);
    }

    #[test]
    fn folders_are_not_files() {
        let entries = vec![Entry { name: "src".into(), path: "src".into(), is_dir: true }, entry("src/main.rs")];
        let rows = file_rows(&folder(), &entries, &[]);
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn only_the_limit_is_returned() {
        let paths: Vec<String> = (0..300).map(|n| format!("dir/file{n}.rs")).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let index = files(&paths, &[]);
        assert_eq!(index.search("", LIMIT).len(), LIMIT);
        assert_eq!(index.search("file", LIMIT).len(), LIMIT);
    }

    #[test]
    fn a_ticket_is_found_by_number_key_or_title() {
        let index = Index::new(Tab::Tickets, vec![ticket(236, "Reviews inbox", ""), ticket(237, "Global search", "")]);
        for query in ["237", "ah237", "AH-237", "glob", "ah-237 search"] {
            let hits = index.search(query, 10);
            assert_eq!(hits.first().map(|hit| hit.index), Some(1), "{query}");
        }
        let hit = &index.search("ah237", 10)[0];
        assert_eq!(hit.key_marks, vec![0, 1, 3, 4, 5]);
        assert_eq!(hit.title_marks, Vec::<usize>::new());
        let by_title = &index.search("glob", 10)[0];
        assert_eq!(by_title.title_marks, vec![0, 1, 2, 3]);
        assert_eq!(by_title.key_marks, Vec::<usize>::new());
    }

    #[test]
    fn the_purpose_finds_a_ticket_after_the_titles() {
        let index = Index::new(
            Tab::Tickets,
            vec![ticket(1, "Palette", "a quick way to jump to files"), ticket(2, "Jump to files", "")],
        );
        let hits = index.search("jump files", 10);
        assert_eq!(hits.iter().map(|hit| hit.index).collect::<Vec<_>>(), vec![1, 0]);
        assert!(hits[1].title_marks.is_empty(), "found by purpose, nothing to mark");
        assert_eq!(index.search("jump nothing", 10), Vec::<Hit>::new());
    }

    #[test]
    fn a_row_without_a_key_matches_its_title() {
        let rows = vec![Row::new(Target::Document(DocId(1)), "Release guide").detail("Guides")];
        let index = Index::new(Tab::Documents, rows);
        let hits = index.search("guide", 10);
        assert_eq!(hits[0].title_marks, vec![8, 9, 10, 11, 12]);
    }

    #[test]
    fn a_host_stays_with_its_row() {
        let rows = vec![Row::new(Target::Review(ReviewId(3)), "Fix it").key("CR-3").host("github.com")];
        let index = Index::new(Tab::Reviews, rows);
        let hit = &index.search("fix", 10)[0];
        assert_eq!(index.rows()[hit.index].host.as_deref(), Some("github.com"));
    }

    #[test]
    fn tabs_wrap_around() {
        assert_eq!(Tab::Files.next(), Tab::Tickets);
        assert_eq!(Tab::Conversations.next(), Tab::Files);
        assert_eq!(Tab::Files.previous(), Tab::Conversations);
        assert_eq!(Tab::Reviews.previous(), Tab::Documents);
    }
}
