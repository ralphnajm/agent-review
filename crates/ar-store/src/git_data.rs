//! Git state in the data layer: each workspace folder's branch, changes and
//! commits since its base, as the git connector last read them. The app asks
//! for a folder to be read ([`GitAction::Ask`], such as when a repo opens
//! or its files change) and the connector, on the sync engine, answers with
//! what git says ([`GitAction::Read`]); the views follow the `git_state`
//! entities and never run git themselves.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};
use ar_repo::files::{Changes, WorkspaceInfo};
use ar_repo::worktree::{Kept, NotRemoved, Removal, Rule};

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
    /// The repository's local branches, its default first: what a review can
    /// merge into.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    /// Whether a linked worktree can be removed without losing anything, and
    /// where its work landed; none for a main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<Removal>,
    /// When it was read (Unix seconds).
    pub at: i64,
}

/// What became of a thread's request to remove its worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemovalStatus {
    /// Queued for the git connector.
    Pending,
    /// Removed: the thread works in its repo's folder again.
    Done,
    /// Git refused, or the work wasn't landed after all.
    Failed { message: String },
    /// Kept: removing it would lose work, until that's committed and landed
    /// or the user removes it anyway.
    Kept { kept: Kept },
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
    /// The worktree's branch, which stays unless its ticket is done and its work
    /// landed: the worktree is made again from it (or from the base, once it's
    /// gone) when the thread's agent runs again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Asked by the app, as the thread was done or in a sweep, rather than
    /// by the user: what keeps it is no error in the thread.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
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

/// Every thread's last request to remove its worktree.
pub fn removals(read: &Reader<'_>) -> Result<Vec<WorktreeRemoval>, Error> {
    read.all::<WorktreeRemoval>()
}

/// The kind of the effect that removes a worktree.
pub const REMOVE_WORKTREE: &str = "remove_worktree";

/// What the remove-worktree effect carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveWorktree {
    /// The thread that worked in it; empty for a worktree no thread owns.
    pub thread: String,
    pub folder: PathBuf,
    /// Its thread was deleted: its commits staying on its branch is enough.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted_chat: bool,
    /// Its ticket is done or cancelled: its commits staying on its branch is enough.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settled: bool,
    /// The user confirmed removing it whatever it keeps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// Asked by the app: only while its thread is still done, and no other
    /// thread works in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// Its ticket is done: its work must have landed (not just be kept on its
    /// branch), and the branch goes with the worktree once it has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ticket_done: bool,
    /// Commits its ticket's merged reviews recorded as where its work became
    /// part of the base: one in a base counts as landed without comparing
    /// content (a pick with a resolved conflict differs from the branch).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_landed_in: Vec<String>,
}

impl RemoveWorktree {
    /// A removal of `folder` for `thread` with nothing else asked.
    pub fn new(thread: &str, folder: &Path) -> Self {
        Self {
            thread: thread.to_owned(),
            folder: folder.to_path_buf(),
            deleted_chat: false,
            settled: false,
            force: false,
            auto: false,
            ticket_done: false,
            also_landed_in: Vec::new(),
        }
    }

    /// What its commits must be for it to go.
    pub fn rule(&self) -> Rule {
        if self.deleted_chat || self.settled && !self.ticket_done { Rule::Settled } else { Rule::Landed }
    }
}

/// How a worktree's removal was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// By the user, from the thread's menu: its work must have landed.
    Asked,
    /// By the user, confirming that what it keeps goes with it.
    Forced,
    /// By the app, as its thread is done: its work must have landed, or be
    /// settled (its ticket done or cancelled) and on a branch.
    Done { settled: bool },
}

/// Queues a deleted chat's worktree removal in the same action as the deletion.
pub(crate) fn remove_deleted_chat_worktree(tx: &mut Tx<'_>, thread: &str, folder: &Path) -> Result<(), Refused> {
    queue_removal(tx, &RemoveWorktree { deleted_chat: true, ..RemoveWorktree::new(thread, folder) })
}

/// Queues the effect that removes a worktree, for the git connector.
pub(crate) fn queue_removal(tx: &mut Tx<'_>, request: &RemoveWorktree) -> Result<(), Refused> {
    let payload = serde_json::to_value(request).map_err(|err| Refused::Invalid(err.to_string()))?;
    tx.effect(CONNECTOR, REMOVE_WORKTREE, payload);
    Ok(())
}

/// Whether a thread other than `thread` works in `folder` and isn't done:
/// then the folder isn't the app's to remove.
pub fn in_use_by_others(read: &Reader<'_>, thread: &str, folder: &Path) -> Result<bool, Error> {
    let threads = crate::thread_data::all(read)?;
    Ok(threads.iter().any(|other| {
        other.meta.id != thread
            && other.meta.state != crate::threads::ThreadState::Done
            && [&other.meta.workspace, &other.meta.session_folder]
                .into_iter()
                .flatten()
                .any(|path| same_path(path, folder))
    }))
}

/// Whether `a` and `b` are the same folder, as written or once resolved.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b || a.canonicalize().is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b))
}

/// Whether a thread in `state` is done with its worktree: marked done, or
/// not running once its ticket is done or cancelled (`settled`), whether it
/// waits, failed, was interrupted or is paused for a usage limit.
pub fn done_with(state: crate::threads::ThreadState, settled: bool) -> bool {
    use crate::threads::ThreadState;
    state == ThreadState::Done || settled && state != ThreadState::Running
}

/// Whether the app's removal `request` is still wanted as the connector
/// comes to it: its thread, if it's still there, still done with it, and no
/// other thread working in the folder nor a process running there. The
/// user's are always.
pub fn still_wanted(read: &Reader<'_>, request: &RemoveWorktree) -> Result<bool, Error> {
    if !request.auto {
        return Ok(true);
    }
    if !crate::processes::live_in(read, &request.folder)?.is_empty() {
        return Ok(false);
    }
    let thread = read.get::<crate::thread_data::StoredThread>(&request.thread)?;
    if thread.is_some_and(|thread| !done_with(thread.meta.state, request.settled)) {
        return Ok(false);
    }
    Ok(!in_use_by_others(read, &request.thread, &request.folder)?)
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
    /// git connector does (an effect): checked again there first. `branch`
    /// is its branch, to make it again from when the thread runs again.
    RemoveWorktree { thread: String, folder: PathBuf, branch: Option<String>, how: How },
    /// What came of removing `folder`: its main checkout as git reads it after, or
    /// `None` when it was gone already (a removal carried out again after the app
    /// stopped before recording it); or why it wasn't removed.
    Removed { thread: String, folder: PathBuf, result: Result<Option<Box<GitState>>, NotRemoved> },
    /// Thread `thread`'s worktree was made again from its branch, as it runs again.
    Restored { thread: String },
}

impl Action for GitAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "git.ask",
            Self::Read { .. } => "git.read",
            Self::RemoveWorktree { .. } => "git.remove_worktree",
            Self::Removed { .. } => "git.removed",
            Self::Restored { .. } => "git.restored",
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
            Self::RemoveWorktree { thread, folder, branch, how } => {
                let by_app = matches!(how, How::Done { .. });
                let allowed = match tx.actor() {
                    Actor::Operator => !by_app,
                    Actor::App => true,
                    _ => false,
                };
                if !allowed {
                    return Err(Refused::NotAllowed("Only the user removes worktrees".into()));
                }
                let request = RemoveWorktree {
                    settled: matches!(how, How::Done { settled: true }),
                    force: matches!(how, How::Forced),
                    auto: by_app,
                    ..RemoveWorktree::new(thread, folder)
                };
                let status = RemovalStatus::Pending;
                let (thread, folder, branch, at) = (thread.clone(), folder.clone(), branch.clone(), tx.now());
                tx.put(&WorktreeRemoval { thread, folder, status, at, branch, auto: by_app });
                queue_removal(tx, &request)?;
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
                        removed(tx, folder)?;
                        RemovalStatus::Done
                    }
                    Err(NotRemoved::Kept(kept)) => RemovalStatus::Kept { kept: *kept },
                    Err(NotRemoved::Failed(message)) => RemovalStatus::Failed { message: message.clone() },
                    Err(held @ NotRemoved::Held) => RemovalStatus::Failed { message: held.to_string() },
                };
                let requested =
                    tx.read().get::<WorktreeRemoval>(thread).map_err(|err| Refused::Invalid(err.to_string()))?;
                if let Some(requested) = requested.filter(|requested| requested.folder == *folder) {
                    tx.put(&WorktreeRemoval { status, at, ..requested });
                }
            }
            Self::Restored { thread } => {
                if !matches!(tx.actor(), Actor::Operator | Actor::App) {
                    return Err(Refused::NotAllowed("Only the app makes worktrees again".into()));
                }
                tx.delete::<WorktreeRemoval>(thread);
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
    let repo = info.root.as_deref().and_then(|root| ar_repo::git::Repo::discover(root).ok());
    let branches = repo.as_ref().and_then(|repo| repo.review_targets().ok()).unwrap_or_default();
    let git_dir = repo.map(|repo| repo.git_dir);
    // A linked worktree: whether it could go, for a done thread's Remove worktree.
    let removal = info.worktree_of.is_some().then(|| ar_repo::worktree::removal(folder));
    GitState { folder: folder.to_path_buf(), info, changes, git_dir, branches, removal, at: now }
}

/// What follows a worktree's removal in the data layer: the threads that
/// worked in it work in their repo's folder again, and the sweeps'
/// summaries no longer count it.
fn removed(tx: &mut Tx<'_>, folder: &Path) -> Result<(), Refused> {
    let threads = crate::thread_data::all(&tx.read()).map_err(|err| Refused::Invalid(err.to_string()))?;
    for mut stored in threads {
        if stored.meta.workspace.as_deref().is_some_and(|workspace| same_path(workspace, folder)) {
            stored.meta.workspace = None;
            tx.put(&stored);
        }
    }
    crate::worktree_sweep::forget(tx, folder)
}

/// Removes the worktree `folder` if git still says it's safe to (or the
/// user confirmed): its main checkout as read after. One already gone
/// counts as removed (`None`), so a removal carried out again, after the app
/// stopped midway, isn't a failure.
pub fn remove_worktree(request: &RemoveWorktree, now: i64) -> Result<Option<GitState>, NotRemoved> {
    if !request.folder.exists() {
        return Ok(None);
    }
    let removed = if request.force {
        ar_repo::worktree::force_remove(&request.folder).map_err(|err| NotRemoved::Failed(format!("{err:#}")))
    } else if request.ticket_done {
        // The branch goes too, once its work is in a base.
        let rule = request.rule();
        ar_repo::worktree::clean_up(&request.folder, None, rule, &request.also_landed_in).map(|cleaned| cleaned.main)
    } else {
        ar_repo::worktree::remove(&request.folder, request.rule())
    };
    removed.map(|main| Some(read_folder(&main, now)))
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

    fn git_ok(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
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

    /// A repository on `main` with one commit, and a worktree of it at `wt` on branch `wt`.
    fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("a.txt"), "a").unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-qm", "Start"]);
        let worktree = dir.path().join("wt");
        git(&main, &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "wt"]);
        (dir, main, worktree)
    }

    fn commit(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", file]);
    }

    /// Thread `id`, done, working in `folder`.
    fn done_thread(hub: &Hub, id: &str, folder: &Path) {
        let meta = serde_json::from_value(serde_json::json!({
            "id": id, "agent": "claude", "title": id, "created": 1, "updated": 1,
            "state": "done", "workspace": folder,
        }))
        .unwrap();
        let save = crate::thread_data::ThreadAction::Save { repo: "/p".into(), meta };
        hub.apply(&Actor::App, &save).unwrap();
    }

    fn workspace_of(hub: &Hub, id: &str) -> Option<PathBuf> {
        hub.read(|read| read.get::<crate::thread_data::StoredThread>(id)).unwrap().unwrap().meta.workspace
    }

    /// Asks for `thread`'s worktree to go as the app does when it's done, and
    /// carries the effect out as the git connector does: what became of it.
    fn remove_as_done(hub: &Hub, thread: &str, folder: &Path, settled: bool) -> RemovalStatus {
        let how = How::Done { settled };
        let action = GitAction::RemoveWorktree { thread: thread.into(), folder: folder.into(), branch: None, how };
        // Only the app removes a worktree by itself.
        assert!(hub.apply(&Actor::Operator, &action).is_err());
        let applied = hub.apply(&Actor::App, &action).unwrap();
        let effect: RemoveWorktree = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
        assert!(effect.auto && effect.settled == settled);
        assert!(hub.read(|read| still_wanted(read, &effect)).unwrap());
        let result = remove_worktree(&effect, 2).map(|main| main.map(Box::new));
        let connector = Actor::Connector { name: CONNECTOR.into() };
        hub.apply(&connector, &GitAction::Removed { thread: thread.into(), folder: folder.into(), result }).unwrap();
        hub.read(|read| removal(read, thread)).unwrap().unwrap().status
    }

    #[test]
    fn a_worktree_removal_is_queued_carried_out_by_the_connector_and_recorded() {
        let (dir, main, worktree) = repo();
        // Its work is merged (it's main's commit): it can go.
        let read = read_folder(&worktree, 1);
        assert!(matches!(read.removal, Some(Removal::Safe(ar_repo::worktree::Landed::Merged(_)))));

        let hub = Hub::in_memory().unwrap();
        let branch = Some("wt".to_owned());
        let remove =
            GitAction::RemoveWorktree { thread: "t".into(), folder: worktree.clone(), branch, how: How::Asked };
        assert!(hub.apply(&Actor::Agent { thread: "t".into() }, &remove).is_err());
        let applied = hub.apply(&Actor::Operator, &remove).unwrap();
        let effect: RemoveWorktree = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
        assert_eq!((applied.effects[0].kind.as_str(), effect.folder.clone()), (REMOVE_WORKTREE, worktree.clone()));
        let asked = hub.read(|read| removal(read, "t")).unwrap().unwrap();
        assert_eq!((asked.status, asked.branch.as_deref(), asked.auto), (RemovalStatus::Pending, Some("wt"), false));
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
        let remove =
            GitAction::RemoveWorktree { thread: "u".into(), folder: other.clone(), branch: None, how: How::Asked };
        hub.apply(&Actor::Operator, &remove).unwrap();
        let result = remove_worktree(&RemoveWorktree::new("u", &other), 3).map(|main| main.map(Box::new));
        assert!(result.is_err() && other.exists());
        hub.apply(&connector, &GitAction::Removed { thread: "u".into(), folder: other.clone(), result }).unwrap();
        let kept = RemovalStatus::Kept { kept: Kept::Uncommitted(1) };
        assert_eq!(hub.read(|read| removal(read, "u")).unwrap().unwrap().status, kept);
        // The user confirms: it goes all the same, its branch staying.
        let remove =
            GitAction::RemoveWorktree { thread: "u".into(), folder: other.clone(), branch: None, how: How::Forced };
        let applied = hub.apply(&Actor::Operator, &remove).unwrap();
        let effect: RemoveWorktree = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
        assert!(effect.force);
        assert!(remove_worktree(&effect, 5).is_ok() && !other.exists());
    }

    #[test]
    fn a_done_tickets_worktree_goes_once_its_commit_was_cherry_picked() {
        let (_dir, main, worktree) = repo();
        commit(&worktree, "b.txt");
        commit(&main, "c.txt");
        let hub = Hub::in_memory().unwrap();
        done_thread(&hub, "t", &worktree);
        // Not landed, and its ticket still open: kept.
        assert_eq!(remove_as_done(&hub, "t", &worktree, false), RemovalStatus::Kept { kept: Kept::NotLanded(1) });
        assert!(worktree.exists());
        assert_eq!(workspace_of(&hub, "t").as_deref(), Some(worktree.as_path()));
        // The work lands with a cherry-pick, and the ticket is done: it goes,
        // and the thread is back in its repo's folder.
        git(&main, &["cherry-pick", "wt"]);
        assert_eq!(remove_as_done(&hub, "t", &worktree, true), RemovalStatus::Done);
        assert!(!worktree.exists());
        assert_eq!(workspace_of(&hub, "t"), None);
        git(&main, &["rev-parse", "--verify", "-q", "refs/heads/wt"]);
    }

    #[test]
    fn a_dirty_worktree_is_kept_even_once_its_ticket_is_done() {
        let (_dir, _main, worktree) = repo();
        std::fs::write(worktree.join("a.txt"), "changed").unwrap();
        std::fs::write(worktree.join("new.txt"), "new").unwrap();
        let hub = Hub::in_memory().unwrap();
        done_thread(&hub, "t", &worktree);
        assert_eq!(remove_as_done(&hub, "t", &worktree, true), RemovalStatus::Kept { kept: Kept::Uncommitted(2) });
        assert!(worktree.join("new.txt").exists());
        assert_eq!(workspace_of(&hub, "t").as_deref(), Some(worktree.as_path()));
    }

    #[test]
    fn an_unlanded_worktree_is_kept_and_settled_work_on_its_branch_goes() {
        let (_dir, _main, worktree) = repo();
        commit(&worktree, "b.txt");
        commit(&worktree, "c.txt");
        let hub = Hub::in_memory().unwrap();
        done_thread(&hub, "t", &worktree);
        assert_eq!(remove_as_done(&hub, "t", &worktree, false), RemovalStatus::Kept { kept: Kept::NotLanded(2) });
        assert!(worktree.exists());
        // Its ticket done or cancelled, the work is settled: its branch keeps it.
        assert_eq!(remove_as_done(&hub, "t", &worktree, true), RemovalStatus::Done);
        assert!(!worktree.exists());
    }

    /// What the git connector does with the app's removal of `thread`'s worktree once
    /// its ticket is done: the work must have landed, and the branch goes with it.
    fn remove_for_done_ticket(hub: &Hub, thread: &str, folder: &Path, landed_in: &[String]) -> RemovalStatus {
        let how = How::Done { settled: true };
        let action = GitAction::RemoveWorktree { thread: thread.into(), folder: folder.into(), branch: None, how };
        let applied = hub.apply(&Actor::App, &action).unwrap();
        let mut effect: RemoveWorktree = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
        effect.ticket_done = true;
        effect.also_landed_in = landed_in.to_vec();
        assert_eq!(effect.rule(), Rule::Landed);
        let result = remove_worktree(&effect, 2).map(|main| main.map(Box::new));
        let connector = Actor::Connector { name: CONNECTOR.into() };
        hub.apply(&connector, &GitAction::Removed { thread: thread.into(), folder: folder.into(), result }).unwrap();
        hub.read(|read| removal(read, thread)).unwrap().unwrap().status
    }

    #[test]
    fn a_done_tickets_landed_work_goes_with_its_locked_worktree_and_its_branch() {
        let (_dir, main, worktree) = repo();
        commit(&worktree, "b.txt");
        git(&main, &["merge", "-q", "--squash", "wt"]);
        git(&main, &["commit", "-qm", "Squashed"]);
        // Its agent has ended, leaving its lock.
        git(
            &main,
            &["worktree", "lock", "--reason", "claude agent x (pid 4194304 start 1)", worktree.to_str().unwrap()],
        );
        let hub = Hub::in_memory().unwrap();
        done_thread(&hub, "t", &worktree);
        assert_eq!(remove_for_done_ticket(&hub, "t", &worktree, &[]), RemovalStatus::Done);
        assert!(!worktree.exists());
        assert!(!git_ok(&main, &["rev-parse", "--verify", "-q", "refs/heads/wt"]));
        let listed =
            std::process::Command::new("git").arg("-C").arg(&main).args(["worktree", "list"]).output().unwrap();
        assert!(!String::from_utf8_lossy(&listed.stdout).contains("wt"));
    }

    #[test]
    fn a_done_tickets_unlanded_work_and_local_changes_keep_its_worktree() {
        let (_dir, main, worktree) = repo();
        commit(&worktree, "b.txt");
        let hub = Hub::in_memory().unwrap();
        done_thread(&hub, "t", &worktree);
        assert_eq!(remove_for_done_ticket(&hub, "t", &worktree, &[]), RemovalStatus::Kept { kept: Kept::NotLanded(1) });
        assert!(worktree.exists());
        assert!(git_ok(&main, &["rev-parse", "--verify", "-q", "refs/heads/wt"]));
        git(&main, &["merge", "-q", "wt"]);
        std::fs::write(worktree.join("scratch.txt"), "x").unwrap();
        assert_eq!(
            remove_for_done_ticket(&hub, "t", &worktree, &[]),
            RemovalStatus::Kept { kept: Kept::Uncommitted(1) }
        );
        assert!(worktree.join("scratch.txt").exists());
    }

    #[test]
    fn a_done_thread_is_one_that_isnt_running_once_its_ticket_is_settled() {
        use crate::threads::ThreadState::{Done, Failed, Idle, Interrupted, Paused, Running};
        for state in [Idle, Failed, Interrupted, Paused, Done] {
            assert!(done_with(state, true), "{state:?}");
        }
        assert!(!done_with(Running, true));
        assert!(done_with(Done, false));
        for state in [Idle, Failed, Interrupted, Paused, Running] {
            assert!(!done_with(state, false), "{state:?}");
        }
    }

    #[test]
    fn a_request_queued_before_a_ticket_was_done_still_reads() {
        let old = serde_json::json!({"thread": "t", "folder": "/f", "settled": true, "auto": true});
        let request: RemoveWorktree = serde_json::from_value(old).unwrap();
        assert!(!request.ticket_done && request.also_landed_in.is_empty());
        assert_eq!(request.rule(), Rule::Settled);
    }

    #[test]
    fn the_apps_removal_waits_for_no_thread_working_in_the_folder() {
        let (_dir, _main, worktree) = repo();
        let hub = Hub::in_memory().unwrap();
        done_thread(&hub, "t", &worktree);
        let request = RemoveWorktree { auto: true, ..RemoveWorktree::new("t", &worktree) };
        assert!(hub.read(|read| still_wanted(read, &request)).unwrap());
        // Another thread carries the work on there.
        let meta = serde_json::from_value(serde_json::json!({
            "id": "u", "agent": "codex", "title": "u", "created": 1, "updated": 1, "state": "running",
            "session_folder": worktree,
        }))
        .unwrap();
        hub.apply(&Actor::App, &crate::thread_data::ThreadAction::Save { repo: "/p".into(), meta }).unwrap();
        assert!(!hub.read(|read| still_wanted(read, &request)).unwrap());
        // The user's own removal isn't the app's to hold back.
        assert!(hub.read(|read| still_wanted(read, &RemoveWorktree::new("t", &worktree))).unwrap());
        // Its own thread reopened: not wanted either.
        hub.apply(
            &Actor::App,
            &crate::thread_data::ThreadAction::Delete { repo: "/p".into(), id: "u".into(), worktree: None },
        )
        .unwrap();
        let reopen = crate::thread_data::ThreadAction::SetState {
            id: "t".into(),
            state: crate::threads::ThreadState::Idle,
            at: 3,
        };
        hub.apply(&Actor::App, &reopen).unwrap();
        assert!(!hub.read(|read| still_wanted(read, &request)).unwrap());
    }
}
