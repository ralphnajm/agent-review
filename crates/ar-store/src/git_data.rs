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
    /// When it was read (Unix seconds).
    pub at: i64,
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
}

impl Action for GitAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "git.ask",
            Self::Read { .. } => "git.read",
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
    GitState { folder: folder.to_path_buf(), info, changes, git_dir, at: now }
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
}
