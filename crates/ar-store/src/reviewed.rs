//! Which versions of a project's files the operator reviewed.
//!
//! A mark is keyed by the project, the file's path and the git blob id of
//! the version reviewed (`ar_repo::hash::git_blob`), so the same version
//! shows as reviewed wherever it turns up again: in a later review, in
//! another worktree of the project. Marks are kept for good, with who made
//! them, when and in which review; unmarking adds a mark that says so.
//!
//! ```text
//! reviewed/
//!   <project>.jsonl   { version }, then one mark a line, the latest for a version wins
//!   blobs/<id>        the contents of each version reviewed or asked to be reviewed,
//!                     to show what changed since
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_repo::hash;

use crate::durable::{self, Migration};

/// The current version of a project's marks.
const VERSION: u64 = 1;
/// Migrations of a mark's line from older versions (see [`durable::read_versioned`]);
/// version 0 never existed, so the first is the identity.
const MIGRATIONS: &[Migration] = &[identity];

fn identity(value: Value) -> Value {
    value
}

/// The operator's mark on one version of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    /// The file's path in the project.
    pub path: String,
    /// The git blob id of the version marked.
    pub blob: String,
    /// Reviewed, or the mark taken back.
    pub reviewed: bool,
    /// Who marked it: the repository's git user name, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Unix seconds.
    pub at: i64,
    /// The review it was marked in, such as `t12`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
}

/// One line of a project's marks.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<Mark>,
}

/// A project's marks, as they stand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    /// Every mark, oldest first.
    all: Vec<Mark>,
    /// The latest mark of each version, by path and blob.
    latest: HashMap<(String, String), usize>,
}

impl Marks {
    /// How many files have a mark.
    pub fn files(&self) -> usize {
        self.latest.keys().map(|(path, _)| path).collect::<std::collections::HashSet<_>>().len()
    }

    fn push(&mut self, mark: Mark) {
        self.latest.insert((mark.path.clone(), mark.blob.clone()), self.all.len());
        self.all.push(mark);
    }

    /// The mark standing for this version of `path`, if it's reviewed.
    pub fn reviewed(&self, path: &str, blob: &str) -> Option<&Mark> {
        let index = *self.latest.get(&(path.to_owned(), blob.to_owned()))?;
        Some(&self.all[index]).filter(|mark| mark.reviewed)
    }

    /// The version of `path` reviewed most recently, still marked.
    pub fn last_reviewed(&self, path: &str) -> Option<&Mark> {
        self.all.iter().rev().find(|mark| mark.path == path && self.reviewed(path, &mark.blob) == Some(*mark))
    }

    /// Every mark made on `path`, oldest first.
    pub fn history(&self, path: &str) -> impl Iterator<Item = &Mark> {
        self.all.iter().filter(move |mark| mark.path == path)
    }
}

/// Where the marks are kept, for every project.
const DRAFT_VERSION: u64 = 1;

/// A review's unsent comments, in the app's own form.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ReviewDraft {
    version: u64,
    draft: Value,
}

#[derive(Debug, Clone)]
pub struct ReviewedStore {
    dir: PathBuf,
}

impl ReviewedStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// What the operator wrote on review `review` and hasn't sent yet, as the
    /// app keeps it; none when there's nothing or it can't be read.
    pub fn draft(&self, review: u64) -> Option<Value> {
        let file: ReviewDraft = durable::read_versioned(&self.draft_file(review), &[]).or_default();
        (!file.draft.is_null()).then_some(file.draft)
    }

    /// Keeps what the operator wrote on review `review`; `None` forgets it.
    pub fn save_draft(&self, review: u64, draft: Option<&Value>) -> std::io::Result<()> {
        let path = self.draft_file(review);
        let Some(draft) = draft else {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        };
        let file = ReviewDraft { version: DRAFT_VERSION, draft: draft.clone() };
        let json = serde_json::to_vec(&file).map_err(std::io::Error::other)?;
        durable::write_atomic(&path, &json)
    }

    fn draft_file(&self, review: u64) -> PathBuf {
        self.dir.join("drafts").join(format!("t{review}.json"))
    }

    /// How many files of `project` have a reviewed mark.
    pub fn count(&self, project: &Path) -> usize {
        self.load(project).files()
    }

    /// The marks of `project`; none when it has none yet or they can't be read.
    pub fn load(&self, project: &Path) -> Marks {
        let mut marks = Marks::default();
        let Ok(text) = std::fs::read_to_string(self.marks_file(project)) else { return marks };
        let mut version = 0;
        for (index, line) in text.lines().enumerate() {
            let Ok(mut value) = serde_json::from_str::<Value>(line) else {
                // A line cut off by a crash; the rest still counts.
                tracing::warn!("Skipped an unreadable reviewed mark of {}", project.display());
                continue;
            };
            if index == 0 {
                version = durable::version_of(&value);
                // A newer version's log is only read here, never added to.
                durable::keep_if_newer(&self.marks_file(project), version, VERSION);
                continue;
            }
            for migration in MIGRATIONS.iter().skip(usize::try_from(version).unwrap_or(usize::MAX)) {
                value = migration(value);
            }
            if let Ok(Line { mark: Some(mark), .. }) = serde_json::from_value::<Line>(value) {
                marks.push(mark);
            }
        }
        marks
    }

    /// Adds `mark` to `project`'s marks, and to `marks` as loaded.
    pub fn record(&self, project: &Path, marks: &mut Marks, mark: Mark) -> std::io::Result<()> {
        let path = self.marks_file(project);
        let mut lines = Vec::new();
        if !path.exists() {
            lines.push(serde_json::to_string(&Line { version: Some(VERSION), mark: None })?);
        }
        lines.push(serde_json::to_string(&Line { version: None, mark: Some(mark.clone()) })?);
        durable::append_lines(&path, &lines)?;
        marks.push(mark);
        Ok(())
    }

    /// Keeps `content` as the version it is; returns its blob id.
    pub fn keep(&self, content: &[u8]) -> std::io::Result<String> {
        let blob = hash::git_blob(content);
        let path = self.blob_file(&blob);
        if !path.exists() {
            durable::write_atomic(&path, content)?;
        }
        Ok(blob)
    }

    /// The contents of version `blob`, if it was kept.
    pub fn contents(&self, blob: &str) -> Option<Vec<u8>> {
        if blob.len() < 3 || !blob.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        std::fs::read(self.blob_file(blob)).ok()
    }

    /// Forgets every reviewed mark of `project`. The kept file versions stay,
    /// since other projects' marks may share them.
    pub fn clear(&self, project: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(self.marks_file(project)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }

    fn marks_file(&self, project: &Path) -> PathBuf {
        self.dir.join(format!("{}.jsonl", hash::hex(project.as_os_str().as_encoded_bytes())))
    }

    fn blob_file(&self, blob: &str) -> PathBuf {
        self.dir.join("blobs").join(&blob[..2]).join(&blob[2..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(path: &str, blob: &str, reviewed: bool, at: i64) -> Mark {
        Mark { path: path.into(), blob: blob.into(), reviewed, by: Some("Ada".into()), at, review: Some("t3".into()) }
    }

    #[test]
    fn marks_a_version_reviewed_and_takes_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReviewedStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let mut marks = store.load(project);
        store.record(project, &mut marks, mark("a.rs", "b1", true, 1)).unwrap();
        store.record(project, &mut marks, mark("a.rs", "b2", true, 2)).unwrap();
        store.record(project, &mut marks, mark("a.rs", "b2", false, 3)).unwrap();
        for marks in [marks, store.load(project)] {
            assert!(marks.reviewed("a.rs", "b1").is_some());
            assert!(marks.reviewed("a.rs", "b2").is_none());
            assert_eq!(marks.last_reviewed("a.rs").map(|m| m.blob.as_str()), Some("b1"));
            assert_eq!(marks.history("a.rs").count(), 3);
            assert!(marks.reviewed("b.rs", "b1").is_none());
        }
        // Each project has its own.
        assert!(store.load(Path::new("/q")).reviewed("a.rs", "b1").is_none());
    }

    #[test]
    fn a_cut_off_line_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReviewedStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let mut marks = store.load(project);
        store.record(project, &mut marks, mark("a.rs", "b1", true, 1)).unwrap();
        durable::append_lines(&store.marks_file(project), &["{\"mark\":{\"pa".into()]).unwrap();
        assert!(store.load(project).reviewed("a.rs", "b1").is_some());
    }

    #[test]
    fn keeps_versions_by_their_blob_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReviewedStore::new(dir.path().to_path_buf());
        let blob = store.keep(b"hello\n").unwrap();
        assert_eq!(blob, "ce013625030ba8dba906f756967f9e9ca394464a");
        assert_eq!(store.contents(&blob).unwrap(), b"hello\n");
        assert!(store.contents("../../etc").is_none());
    }

    #[test]
    fn review_drafts_are_kept_until_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReviewedStore::new(dir.path().to_path_buf());
        let draft = serde_json::json!({"comments": [{"path": "src/lib.rs", "text": "why?"}], "resolved": [0]});
        store.save_draft(7, Some(&draft)).unwrap();
        assert_eq!(store.draft(7), Some(draft));
        assert_eq!(store.draft(8), None);
        store.save_draft(7, None).unwrap();
        assert_eq!(store.draft(7), None);
    }
}
