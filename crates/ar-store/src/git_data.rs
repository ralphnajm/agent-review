//! Git state in the data layer: each workspace folder's branch, changes and
//! commits since its base, as the git connector last read them. The app asks
//! for a folder to be read ([`GitAction::Ask`], such as when a project opens
//! or its files change) and the connector, on the sync engine, answers with
//! what git says ([`GitAction::Read`]); the views follow the `git_state`
//! entities and never run git themselves.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};
use ar_repo::files::{Changes, WorkspaceInfo};
use ar_repo::worktree::Removal;

/// The connector's name.
pub const CONNECTOR: &str = "git";

/// A workspace folder as git last said.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitState {
    pub folder: PathBuf,
    pub info: WorkspaceInfo,
    pub changes: Changes,
    /// The repository's git folder, for watching it; none outside a repository.
    #[serde(default)]
    pub git_dir: Option<PathBuf>,
    /// Whether a linked worktree can be removed without losing anything, and
    /// where its work landed; none for a main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<Removal>,
    /// The worktree has a committed change to merge into its base branch.
    #[serde(default)]
    pub has_work_to_merge: bool,
    /// When it was read (Unix seconds).
    pub at: i64,
}

/// What became of a thread's request to remove its worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemovalStatus {
    /// Queued for the git connector.
    Pending,
    /// Removed: the thread works in its project's folder again.
    Done,
    /// Git refused, or the work wasn't landed after all.
    Failed { message: String },
}

/// A thread's request to remove its worktree, and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRemoval {
    pub thread: String,
    pub folder: PathBuf,
    #[serde(flatten)]
    pub status: RemovalStatus,
    /// When it was asked (Unix seconds).
    pub at: i64,
}

impl Entity for WorktreeRemoval {
    const KIND: &'static str = "worktree_removal";
    fn id(&self) -> String {
        self.thread.clone()
    }
}

/// What became of thread `thread`'s last request to remove its worktree.
pub fn removal(read: &Reader<'_>, thread: &str) -> Result<Option<WorktreeRemoval>, Error> {
    read.get::<WorktreeRemoval>(thread)
}

/// The kind of the effect that removes a worktree.
pub const REMOVE_WORKTREE: &str = "remove_worktree";

/// What the remove-worktree effect carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveWorktree {
    pub thread: String,
    pub folder: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted_chat: bool,
}

/// Queues a deleted chat's worktree removal in the same action as the deletion.
pub(crate) fn remove_deleted_chat_worktree(tx: &mut Tx<'_>, thread: &str, folder: &Path) -> Result<(), Refused> {
    queue_removal(tx, thread, folder, true)
}

fn queue_removal(tx: &mut Tx<'_>, thread: &str, folder: &Path, deleted_chat: bool) -> Result<(), Refused> {
    let effect = RemoveWorktree { thread: thread.to_owned(), folder: folder.to_path_buf(), deleted_chat };
    let payload = serde_json::to_value(effect).map_err(|err| Refused::Invalid(err.to_string()))?;
    tx.effect(CONNECTOR, REMOVE_WORKTREE, payload);
    Ok(())
}

impl Entity for GitState {
    const KIND: &'static str = "git_state";
    fn id(&self) -> String {
        folder_id(&self.folder)
    }
}

/// A folder to read again, until the connector has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRequest {
    pub folder: PathBuf,
    /// When it was asked (Unix seconds); a read started before it doesn't count.
    pub at: i64,
}

impl Entity for GitRequest {
    const KIND: &'static str = "git_request";
    fn id(&self) -> String {
        folder_id(&self.folder)
    }
}

fn folder_id(folder: &Path) -> String {
    folder.display().to_string()
}

/// What git last said of `folder`, if it was read.
pub fn state(read: &Reader<'_>, folder: &Path) -> Result<Option<GitState>, Error> {
    read.get::<GitState>(&folder_id(folder))
}

/// The folders waiting to be read.
pub fn requests(read: &Reader<'_>) -> Result<Vec<GitRequest>, Error> {
    read.all::<GitRequest>()
}

/// The changes to git state.
#[derive(Debug, Clone)]
pub enum GitAction {
    /// Asks the connector to read `folder` again.
    Ask { folder: PathBuf },
    /// What the connector read of a folder, for a read started at `asked_at`.
    Read { state: Box<GitState>, asked_at: i64 },
    /// Removes the worktree `folder` that thread `thread` works in, once the
    /// git connector does (an effect): checked again there first.
    RemoveWorktree { thread: String, folder: PathBuf },
    /// What the connector did with a removal: done, with the project's folder
    /// as git reads it now, or failed.
    /// What came of removing `folder`: its main checkout as git reads it after, or
    /// `None` when it was gone already (a removal carried out again after the app
    /// stopped before recording it); or why it couldn't be.
    Removed { thread: String, folder: PathBuf, result: Result<Option<Box<GitState>>, String> },
}

impl Action for GitAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "git.ask",
            Self::Read { .. } => "git.read",
            Self::RemoveWorktree { .. } => "git.remove_worktree",
            Self::Removed { .. } => "git.removed",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        match self {
            Self::Ask { folder } => {
                if !matches!(tx.actor(), Actor::Operator | Actor::App) {
                    return Err(Refused::NotAllowed("Only the app asks for git to be read".into()));
                }
                tx.put(&GitRequest { folder: folder.clone(), at: tx.now() });
            }
            Self::Read { state, asked_at } => {
                if !matches!(tx.actor(), Actor::Connector { name } if name == CONNECTOR) {
                    return Err(Refused::NotAllowed("Only the git connector says what git read".into()));
                }
                let id = folder_id(&state.folder);
                // A read that found what's kept already writes nothing: no row, no change for the
                // views to read again, as with every file saved that git doesn't see differently.
                let kept = tx.read().get::<GitState>(&id).map_err(|err| Refused::Invalid(err.to_string()))?;
                if !kept.is_some_and(|kept| same(&kept, state)) {
                    tx.put(state.as_ref());
                }
                let request = tx.read().get::<GitRequest>(&id).map_err(|err| Refused::Invalid(err.to_string()))?;
                // Asked again while it read: it reads again.
                if request.is_some_and(|request| request.at <= *asked_at) {
                    tx.delete::<GitRequest>(&id);
                }
            }
            Self::RemoveWorktree { thread, folder } => {
                if !matches!(tx.actor(), Actor::Operator | Actor::App) {
                    return Err(Refused::NotAllowed("Only the user removes worktrees".into()));
                }
                let status = RemovalStatus::Pending;
                tx.put(&WorktreeRemoval { thread: thread.clone(), folder: folder.clone(), status, at: tx.now() });
                queue_removal(tx, thread, folder, false)?;
            }
            Self::Removed { thread, folder, result } => {
                if !matches!(tx.actor(), Actor::Connector { name } if name == CONNECTOR) {
                    return Err(Refused::NotAllowed("Only the git connector says what it removed".into()));
                }
                let at = tx.now();
                let status = match result {
                    Ok(main) => {
                        tx.delete::<GitState>(&folder_id(folder));
                        if let Some(main) = main {
                            tx.put(main.as_ref());
                        }
                        RemovalStatus::Done
                    }
                    Err(message) => RemovalStatus::Failed { message: message.clone() },
                };
                let requested =
                    tx.read().get::<WorktreeRemoval>(thread).map_err(|err| Refused::Invalid(err.to_string()))?;
                if requested.is_some() {
                    tx.put(&WorktreeRemoval { thread: thread.clone(), folder: folder.clone(), status, at });
                }
            }
        }
        Ok(())
    }
}

/// Whether `a` and `b` say the same of their folder, whenever they were read.
fn same(a: &GitState, b: &GitState) -> bool {
    let without_time = |state: &GitState| {
        let mut value = serde_json::to_value(state).unwrap_or_default();
        if let Some(fields) = value.as_object_mut() {
            fields.remove("at");
        }
        value
    };
    without_time(a) == without_time(b)
}

/// Reads `folder` with git, as the connector does: its branch, its changes
/// since its base and the commits made since.
pub fn read_folder(folder: &Path, now: i64) -> GitState {
    let info = WorkspaceInfo::of(folder);
    let changes = ar_repo::files::changes(&info).unwrap_or_default();
    let git_dir =
        info.root.as_deref().and_then(|root| ar_repo::git::Repo::discover(root).ok()).map(|repo| repo.git_dir);
    // A linked worktree: whether it could go, for a done thread's Remove worktree.
    let removal = info.worktree_of.is_some().then(|| ar_repo::worktree::removal(folder));
    let has_work_to_merge = !changes.commits.is_empty() && ar_repo::worktree::has_work_to_merge(&info);
    GitState { folder: folder.to_path_buf(), info, changes, git_dir, removal, has_work_to_merge, at: now }
}

/// Removes the worktree `folder`, as the connector does for the effect:
/// checked again first ([`ar_repo::worktree::remove`]); what git reads of the
/// project's folder after, or why it couldn't.
/// Removes the worktree `folder` if git still says it's safe to: its main
/// checkout as read after. One already gone counts as removed (`None`), so a
/// removal carried out again, after the app stopped midway, isn't a failure.
pub fn remove_worktree(request: &RemoveWorktree, now: i64) -> Result<Option<GitState>, String> {
    if !request.folder.exists() {
        return Ok(None);
    }
    let removed = if request.deleted_chat {
        ar_repo::worktree::remove_for_deleted_chat(&request.folder)
    } else {
        ar_repo::worktree::remove(&request.folder)
    };
    removed.map(|main| Some(read_folder(&main, now))).map_err(|err| format!("{err:#}"))
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;

    #[test]
    fn a_folder_asked_for_is_read_by_the_connector_and_the_request_retired() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_path_buf();
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &GitAction::Ask { folder: folder.clone() }).unwrap();
        let asked = hub.read(requests).unwrap();
        assert_eq!(asked.len(), 1);
        // Outside a repository: no branch, nothing changed.
        let read = read_folder(&folder, 5);
        assert_eq!((read.info.root.clone(), read.changes.files.len()), (None, 0));
        let connector = Actor::Connector { name: CONNECTOR.into() };
        // Only the connector says what git read.
        let action = GitAction::Read { state: Box::new(read.clone()), asked_at: asked[0].at };
        assert!(hub.apply(&Actor::App, &action).is_err());
        hub.apply(&connector, &action).unwrap();
        assert_eq!(hub.read(requests).unwrap(), []);
        assert_eq!(hub.read(|read| state(read, &folder)).unwrap().unwrap().at, 5);
        // Asked again after the read started: the request stays for another.
        hub.apply(&Actor::App, &GitAction::Ask { folder: folder.clone() }).unwrap();
        let earlier = GitAction::Read { state: Box::new(read), asked_at: asked[0].at - 10 };
        hub.apply(&connector, &earlier).unwrap();
        assert_eq!(hub.read(requests).unwrap().len(), 1);
    }

    #[test]
    fn a_read_that_found_nothing_new_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_path_buf();
        let hub = Hub::in_memory().unwrap();
        let connector = Actor::Connector { name: CONNECTOR.into() };
        let read = |at| GitAction::Read { state: Box::new(read_folder(&folder, at)), asked_at: at };
        assert_eq!(hub.apply(&connector, &read(5)).unwrap().changes.changes.len(), 1);
        // The same again, read later: no change for the views.
        assert_eq!(hub.apply(&connector, &read(9)).unwrap().changes.changes.len(), 0);
        assert_eq!(hub.read(|read| state(read, &folder)).unwrap().unwrap().at, 5);
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn a_worktree_removal_is_queued_carried_out_by_the_connector_and_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("a.txt"), "a").unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-qm", "Start"]);
        let worktree = dir.path().join("wt");
        git(&main, &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "wt"]);
        // Its work is merged (it's main's commit): it can go.
        let read = read_folder(&worktree, 1);
        assert!(matches!(read.removal, Some(Removal::Safe(ar_repo::worktree::Landed::Merged(_)))));

        let hub = Hub::in_memory().unwrap();
        let remove = GitAction::RemoveWorktree { thread: "t".into(), folder: worktree.clone() };
        assert!(hub.apply(&Actor::Agent { thread: "t".into() }, &remove).is_err());
        let applied = hub.apply(&Actor::Operator, &remove).unwrap();
        let effect: RemoveWorktree = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
        assert_eq!((applied.effects[0].kind.as_str(), effect.folder.clone()), (REMOVE_WORKTREE, worktree.clone()));
        assert_eq!(hub.read(|read| removal(read, "t")).unwrap().unwrap().status, RemovalStatus::Pending);
        // What the connector does for the effect.
        let connector = Actor::Connector { name: CONNECTOR.into() };
        let result = remove_worktree(&effect, 2).map(|main| main.map(Box::new));
        hub.apply(&connector, &GitAction::Removed { thread: "t".into(), folder: worktree.clone(), result }).unwrap();
        assert_eq!(hub.read(|read| removal(read, "t")).unwrap().unwrap().status, RemovalStatus::Done);
        assert!(!worktree.exists());
        assert_eq!(hub.read(|read| state(read, &main)).unwrap().unwrap().info.branch.as_deref(), Some("main"));
        // Carried out again (the app stopped before it recorded the removal): already gone is done.
        assert!(matches!(remove_worktree(&effect, 4), Ok(None)));
        hub.apply(&connector, &GitAction::Removed { thread: "t".into(), folder: worktree.clone(), result: Ok(None) })
            .unwrap();
        assert_eq!(hub.read(|read| removal(read, "t")).unwrap().unwrap().status, RemovalStatus::Done);

        // Work not committed: the connector refuses, and says why.
        let other = dir.path().join("other");
        git(&main, &["worktree", "add", "-q", other.to_str().unwrap(), "-b", "other"]);
        std::fs::write(other.join("b.txt"), "b").unwrap();
        let result =
            remove_worktree(&RemoveWorktree { folder: other.clone(), ..effect }, 3).map(|main| main.map(Box::new));
        assert!(result.is_err() && other.exists());
        hub.apply(&connector, &GitAction::Removed { thread: "t".into(), folder: other, result }).unwrap();
        assert!(matches!(hub.read(|read| removal(read, "t")).unwrap().unwrap().status, RemovalStatus::Failed { .. }));
    }
}
