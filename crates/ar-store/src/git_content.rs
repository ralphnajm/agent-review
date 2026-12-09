//! The git content the views show but `hub.db` doesn't keep: a comparison's
//! diff, what one commit changed, and file versions. Each is named by commit
//! or blob ids, so it never changes once read: the git connector reads it
//! (read-only) into a cache folder, one file each, and the views read that
//! file. A view that finds it missing asks for it ([`GitContentAction::Ask`],
//! a `git_content_request`) and reads it once the connector has answered (the
//! request is gone, or says why it failed). What the views list and count (a
//! review's files, commits and branches) is in `hub.db` instead
//! (`ar_tasks::review_git`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};
use ar_repo::changes::ChangedFile;
use ar_repo::files::FileChange;
use ar_repo::git::Repo;

/// How long a cached file nobody wrote again is kept.
pub const KEEP: Duration = Duration::from_hours(24 * 30);

/// Something git has that the views show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    /// What the commits from `base` to `head` changed, each file whole.
    Range { base: String, head: String },
    /// What commit `commit` changed on its own, against its parent.
    Commit { commit: String },
    /// A version of a file, by its blob id.
    Blob { blob: String },
}

impl Content {
    /// Its name in the cache, and as a request's id; none for ids that
    /// aren't commit or blob ids.
    pub fn key(&self) -> Option<String> {
        let ids = match self {
            Self::Range { base, head } => vec![base, head],
            Self::Commit { commit } => vec![commit],
            Self::Blob { blob } => vec![blob],
        };
        if !ids.iter().all(|id| is_id(id)) {
            return None;
        }
        Some(match self {
            Self::Range { base, head } => format!("range-{base}-{head}"),
            Self::Commit { commit } => format!("commit-{commit}"),
            Self::Blob { blob } => format!("blob-{blob}"),
        })
    }
}

/// Whether `id` reads as a full commit or blob id.
fn is_id(id: &str) -> bool {
    (40..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A diff as the cache keeps it: from commit `base` to commit `head`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedDiff {
    pub base: String,
    pub head: String,
    /// The patch, each file whole as context.
    pub patch: String,
    /// The files that differ, with their blob ids at `head` (`DELETED` for
    /// deleted ones; see `ar_repo::pinned`), by path.
    pub blobs: Vec<(String, String)>,
    /// Those that were at `base`, with their blob ids there, by path.
    #[serde(default)]
    pub old_blobs: Vec<(String, String)>,
}

impl CachedDiff {
    /// The files it changes and how much, by path.
    pub fn files(&self) -> Vec<FileChange> {
        files_of(&self.patch)
    }
}

/// The files `patch` changes and how much, by path.
pub fn files_of(patch: &str) -> Vec<FileChange> {
    let mut diffs = ar_repo::diff::parse(patch);
    diffs.sort_by(|a, b| a.path().cmp(b.path()));
    diffs
        .iter()
        .map(|diff| FileChange {
            path: diff.path().to_owned(),
            kind: ChangedFile::of(diff).kind,
            additions: diff.additions,
            deletions: diff.deletions,
        })
        .collect()
}

/// The app's cache of git content.
pub fn cache_dir() -> PathBuf {
    crate::settings::cache_dir().join("git")
}

/// The diff `content` (a range or a commit) names, if `dir` has it.
pub fn diff(dir: &Path, content: &Content) -> Option<CachedDiff> {
    let bytes = std::fs::read(dir.join(content.key()?)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The file version `blob`, if `dir` has it.
pub fn blob(dir: &Path, blob: &str) -> Option<Vec<u8>> {
    std::fs::read(dir.join(Content::Blob { blob: blob.to_owned() }.key()?)).ok()
}

/// Reads `content` from the repository at `root` into `dir`, unless it's
/// there already: the git connector's alone.
pub fn fetch(dir: &Path, root: &Path, content: &Content) -> Result<()> {
    let key = content.key().context("Not a commit or blob id")?;
    if dir.join(&key).is_file() {
        return Ok(());
    }
    let repo = Repo::discover(root)?;
    let bytes = match content {
        Content::Range { base, head } => serde_json::to_vec(&read_diff(&repo, base, head)?)?,
        Content::Commit { commit } => serde_json::to_vec(&read_diff(&repo, &repo.parent_or_empty(commit), commit)?)?,
        Content::Blob { blob } => repo.blob(blob)?,
    };
    write(dir, &key, &bytes)
}

/// The diff from `base` to `head` in the repository at `root`, from `dir`
/// or read into it: the git connector's alone.
pub fn range(dir: &Path, root: &Path, base: &str, head: &str) -> Result<CachedDiff> {
    let content = Content::Range { base: base.to_owned(), head: head.to_owned() };
    if let Some(cached) = diff(dir, &content) {
        return Ok(cached);
    }
    let read = read_diff(&Repo::discover(root)?, base, head)?;
    if let Some(key) = content.key() {
        write(dir, &key, &serde_json::to_vec(&read)?)?;
    }
    Ok(read)
}

fn read_diff(repo: &Repo, base: &str, head: &str) -> Result<CachedDiff> {
    Ok(CachedDiff {
        base: base.to_owned(),
        head: head.to_owned(),
        patch: repo.patch_between(base, head)?,
        blobs: repo.blobs_between(base, head)?,
        old_blobs: repo.old_blobs_between(base, head)?,
    })
}

/// Writes `bytes` as `key` in `dir`, whole or not at all.
fn write(dir: &Path, key: &str, bytes: &[u8]) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("Couldn't make {}", dir.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, bytes)?;
    file.persist(dir.join(key))?;
    Ok(())
}

/// Removes what `dir` has kept longer than `keep` since it was written.
pub fn prune(dir: &Path, keep: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age > keep));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Content a view asked for, until the git connector has read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentRequest {
    /// The repository to read it from.
    pub root: PathBuf,
    pub content: Content,
    /// When it was asked (Unix seconds).
    pub at: i64,
    /// Why the connector couldn't read it, when it couldn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

impl Entity for ContentRequest {
    const KIND: &'static str = "git_content_request";
    fn id(&self) -> String {
        self.content.key().unwrap_or_default()
    }
}

/// The content waiting to be read.
pub fn requests(read: &Reader<'_>) -> Result<Vec<ContentRequest>, Error> {
    Ok(read.all::<ContentRequest>()?.into_iter().filter(|request| request.failed.is_none()).collect())
}

/// Every request, those that failed too.
pub fn all_requests(read: &Reader<'_>) -> Result<Vec<ContentRequest>, Error> {
    read.all::<ContentRequest>()
}

/// The request for `content`, if it's waiting or failed.
pub fn request(read: &Reader<'_>, content: &Content) -> Result<Option<ContentRequest>, Error> {
    let Some(key) = content.key() else { return Ok(None) };
    read.get::<ContentRequest>(&key)
}

/// The changes to the requests for git content.
#[derive(Debug, Clone)]
pub enum GitContentAction {
    /// Asks the git connector for `content`, from the repository at `root`.
    Ask { root: PathBuf, content: Content },
    /// The connector read `content` into the cache, or couldn't (`failed`).
    Fetched { content: Content, failed: Option<String> },
}

impl Action for GitContentAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "git.ask_content",
            Self::Fetched { .. } => "git.fetched_content",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        match self {
            Self::Ask { root, content } => {
                if !matches!(tx.actor(), Actor::Operator | Actor::App) {
                    return Err(Refused::NotAllowed("Only the app asks for git content".into()));
                }
                if content.key().is_none() {
                    return Err(Refused::Invalid("Not a commit or blob id".into()));
                }
                tx.put(&ContentRequest { root: root.clone(), content: content.clone(), at: tx.now(), failed: None });
            }
            Self::Fetched { content, failed } => {
                if !matches!(tx.actor(), Actor::Connector { name } if name == crate::git_data::CONNECTOR) {
                    return Err(Refused::NotAllowed("Only the git connector says what it read".into()));
                }
                let Some(key) = content.key() else { return Ok(()) };
                let asked = tx.read().get::<ContentRequest>(&key).map_err(|err| Refused::Invalid(err.to_string()))?;
                match (asked, failed) {
                    (Some(asked), Some(failed)) => tx.put(&ContentRequest { failed: Some(failed.clone()), ..asked }),
                    (Some(_), None) => tx.delete::<ContentRequest>(&key),
                    (None, _) => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn content_asked_for_is_read_once_into_the_cache_by_its_ids() {
        let repo = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "One"]);
        let base = git(root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        git(root, &["commit", "-qam", "Two"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        let blob = git(root, &["rev-parse", "HEAD:a.txt"]);

        let hub = Hub::in_memory().unwrap();
        let range = Content::Range { base: base.clone(), head: head.clone() };
        // Not a commit id: nothing to ask, nothing to name a file by.
        let bad = Content::Blob { blob: "../../etc".into() };
        assert!(hub.apply(&Actor::App, &GitContentAction::Ask { root: root.into(), content: bad }).is_err());
        hub.apply(&Actor::App, &GitContentAction::Ask { root: root.into(), content: range.clone() }).unwrap();
        assert_eq!(hub.read(requests).unwrap().len(), 1);
        assert_eq!(diff(cache.path(), &range), None);

        // What the connector does.
        fetch(cache.path(), root, &range).unwrap();
        let connector = Actor::Connector { name: crate::git_data::CONNECTOR.into() };
        let fetched = GitContentAction::Fetched { content: range.clone(), failed: None };
        assert!(hub.apply(&Actor::App, &fetched).is_err());
        hub.apply(&connector, &fetched).unwrap();
        assert_eq!(hub.read(requests).unwrap(), []);
        let read = diff(cache.path(), &range).unwrap();
        assert!(read.patch.contains("+two"), "{}", read.patch);
        assert_eq!(read.blobs, [("a.txt".to_owned(), blob.clone())]);
        assert_eq!(read.files()[0].additions, 1);
        // A commit's own changes, and a file version.
        let commit = Content::Commit { commit: head.clone() };
        fetch(cache.path(), root, &commit).unwrap();
        assert_eq!(diff(cache.path(), &commit).unwrap().base, base);
        fetch(cache.path(), root, &Content::Blob { blob: blob.clone() }).unwrap();
        assert_eq!(super::blob(cache.path(), &blob).unwrap(), b"one\ntwo\n");
        // Once read, it's never read again: the cache has it.
        let started = ar_repo::git::started_here();
        fetch(cache.path(), root, &range).unwrap();
        assert_eq!(range_of(cache.path(), root, &base, &head), read);
        assert_eq!(ar_repo::git::started_here(), started);

        // A failure stays with its request, for the view to say.
        let missing = Content::Commit { commit: "0".repeat(40) };
        hub.apply(&Actor::App, &GitContentAction::Ask { root: root.into(), content: missing.clone() }).unwrap();
        assert!(fetch(cache.path(), root, &missing).is_err());
        let failed = GitContentAction::Fetched { content: missing.clone(), failed: Some("gone".into()) };
        hub.apply(&connector, &failed).unwrap();
        assert_eq!(hub.read(requests).unwrap(), []);
        assert_eq!(hub.read(|read| request(read, &missing)).unwrap().unwrap().failed.as_deref(), Some("gone"));
    }

    fn range_of(dir: &Path, root: &Path, base: &str, head: &str) -> CachedDiff {
        range(dir, root, base, head).unwrap()
    }
}
