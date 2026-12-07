//! Which versions of a project's files the operator reviewed.
//!
//! A mark is keyed by the project, the file's path and the git blob id of
//! the version reviewed (`ar_repo::hash::git_blob`), so the same version
//! shows as reviewed wherever it turns up again: in a later review, in
//! another worktree of the project. Marks are kept for good, with who made
//! them, when and in which review; unmarking adds a mark that says so.
//!
//! The marks and the review drafts live in the data layer (`ar_tasks::reviews`);
//! this keeps the contents of the versions, and reads the files the marks and
//! drafts were kept in before, for their one-time import:
//!
//! ```text
//! reviewed/
//!   <project>.jsonl     { version }, then one mark a line, the latest for a version wins
//!   drafts/t<id>.json   { version, draft }: a review's unsent comments
//!   blobs/<id>          the contents of each version reviewed or asked to be reviewed,
//!                       to show what changed since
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
    /// The git blob id of the version marked, or "deleted" for a file deletion.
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

impl FromIterator<Mark> for Marks {
    /// The marks in the order they were made.
    fn from_iter<I: IntoIterator<Item = Mark>>(marks: I) -> Self {
        let mut all = Self::default();
        for mark in marks {
            all.push(mark);
        }
        all
    }
}

impl Marks {
    /// How many files have a mark.
    pub fn files(&self) -> usize {
        self.latest.keys().map(|(path, _)| path).collect::<std::collections::HashSet<_>>().len()
    }

    /// Adds `mark`, the latest.
    pub fn push(&mut self, mark: Mark) {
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
    pub fn history(&self, path: &str) -> impl DoubleEndedIterator<Item = &Mark> {
        self.all.iter().filter(move |mark| mark.path == path)
    }
}

/// The version of the files that kept the drafts.
const DRAFT_VERSION: u64 = 1;

/// A review's unsent comments, as their file kept them.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ReviewDraft {
    version: u64,
    draft: Value,
}

/// The key a project's marks are kept under: its path, hashed.
pub fn project_key(project: &Path) -> String {
    hash::hex(project.as_os_str().as_encoded_bytes())
}

/// The reviewed folder: the versions' contents, and the files marks and
/// drafts were kept in before the data layer.
#[derive(Debug, Clone)]
pub struct ReviewedStore {
    dir: PathBuf,
}

impl ReviewedStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every project's marks as their files keep them, by [`project_key`],
    /// oldest first; refused when one is from a newer version.
    pub fn legacy_marks(&self) -> std::io::Result<Vec<(String, Vec<Mark>)>> {
        let mut projects = Vec::new();
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Some(key) = path.file_name().and_then(|name| name.to_str()?.strip_suffix(".jsonl")) else { continue };
            projects.push((key.to_owned(), read_marks(&path)?));
        }
        projects.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(projects)
    }

    /// Every review's unsent comments as their files keep them, by review
    /// number; refused when one is from a newer version.
    pub fn legacy_drafts(&self) -> std::io::Result<Vec<(u64, Value)>> {
        let mut drafts = Vec::new();
        for entry in std::fs::read_dir(self.dir.join("drafts")).into_iter().flatten().flatten() {
            let path = entry.path();
            let Some(review) = path
                .file_name()
                .and_then(|name| name.to_str()?.strip_prefix('t')?.strip_suffix(".json")?.parse::<u64>().ok())
            else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&std::fs::read(&path)?) else {
                tracing::warn!("Skipped the unreadable review draft {}", path.display());
                continue;
            };
            let found = durable::version_of(&value);
            if durable::keep_if_newer(&path, found, DRAFT_VERSION) {
                return Err(newer(&path, found, DRAFT_VERSION));
            }
            let file: ReviewDraft = serde_json::from_value(value).unwrap_or_default();
            if !file.draft.is_null() {
                drafts.push((review, file.draft));
            }
        }
        drafts.sort_by_key(|(review, _)| *review);
        Ok(drafts)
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

    fn blob_file(&self, blob: &str) -> PathBuf {
        self.dir.join("blobs").join(&blob[..2]).join(&blob[2..])
    }
}

fn newer(path: &Path, found: u64, supported: u64) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("{} is from a newer Agent Hub (version {found}; this one reads up to {supported})", path.display()),
    )
}

/// The marks in the file `path`, oldest first: each line migrated from the
/// file's version, lines cut off by a crash skipped.
fn read_marks(path: &Path) -> std::io::Result<Vec<Mark>> {
    let text = std::fs::read_to_string(path)?;
    let mut marks = Vec::new();
    let mut version = 0;
    for (index, line) in text.lines().enumerate() {
        let Ok(mut value) = serde_json::from_str::<Value>(line) else {
            tracing::warn!("Skipped an unreadable reviewed mark in {}", path.display());
            continue;
        };
        if index == 0 {
            version = durable::version_of(&value);
            if durable::keep_if_newer(path, version, VERSION) {
                return Err(newer(path, version, VERSION));
            }
            continue;
        }
        for migration in MIGRATIONS.iter().skip(usize::try_from(version).unwrap_or(usize::MAX)) {
            value = migration(value);
        }
        if let Ok(Line { mark: Some(mark), .. }) = serde_json::from_value::<Line>(value) {
            marks.push(mark);
        }
    }
    Ok(marks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(path: &str, blob: &str, reviewed: bool, at: i64) -> Mark {
        Mark { path: path.into(), blob: blob.into(), reviewed, by: Some("Ada".into()), at, review: Some("t3".into()) }
    }

    #[test]
    fn marks_stand_for_the_latest_of_each_version() {
        let marks: Marks = [mark("a.rs", "b1", true, 1), mark("a.rs", "b2", true, 2), mark("a.rs", "b2", false, 3)]
            .into_iter()
            .collect();
        assert!(marks.reviewed("a.rs", "b1").is_some());
        assert!(marks.reviewed("a.rs", "b2").is_none());
        assert_eq!(marks.last_reviewed("a.rs").map(|m| m.blob.as_str()), Some("b1"));
        assert_eq!(marks.history("a.rs").count(), 3);
        assert!(marks.reviewed("b.rs", "b1").is_none());
        assert_eq!(marks.files(), 1);
    }

    #[test]
    fn the_old_files_read_skipping_cut_off_lines_and_refuse_newer_ones() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReviewedStore::new(dir.path().to_path_buf());
        let key = project_key(Path::new("/p"));
        let line = serde_json::to_string(&Line { version: None, mark: Some(mark("a.rs", "b1", true, 1)) }).unwrap();
        std::fs::write(
            dir.path().join(format!("{key}.jsonl")),
            format!("{{\"version\":1}}\n{line}\n{{\"mark\":{{\"pa\n"),
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("drafts")).unwrap();
        std::fs::write(dir.path().join("drafts/t7.json"), r#"{"version":1,"draft":{"comments":[]}}"#).unwrap();
        let marks = store.legacy_marks().unwrap();
        assert_eq!(marks, vec![(key.clone(), vec![mark("a.rs", "b1", true, 1)])]);
        assert_eq!(store.legacy_drafts().unwrap(), vec![(7, serde_json::json!({"comments": []}))]);
        std::fs::write(dir.path().join("drafts/t8.json"), r#"{"version":9,"draft":{}}"#).unwrap();
        assert!(store.legacy_drafts().is_err());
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
}
