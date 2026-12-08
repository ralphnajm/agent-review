//! A done thread's worktree goes by itself: once a thread is done (marked
//! done, or its ticket done or cancelled), the app asks for the worktree its
//! agent made to be removed, and the git connector removes it if nothing in
//! it would be lost (`ar_store::git_data`). What keeps it is recorded for the
//! thread, which says so; a worktree the user picked stays theirs.

use std::path::Path;

use ar_data::Actor;
use ar_repo::worktree::{AGENT_FOLDERS, Kept};
use ar_store::git_data::{self, GitAction, How, RemovalStatus};
use ar_store::threads::ThreadState;

use super::workspace::WorkspaceView;

impl WorkspaceView {
    /// Asks for the worktree of each thread done since its last removal was
    /// asked for to go, or again once its ticket is settled if it was kept
    /// for commits not merged.
    pub(super) fn remove_done_worktrees(&self) {
        let settled = |id: &str| {
            self.tasks.tasks().all().any(|task| {
                !task.status.is_open() && task.threads.executing.as_ref().is_some_and(|executing| executing.id == id)
            })
        };
        // Done, or idle with its ticket done or cancelled.
        let done: Vec<_> = self
            .workspace
            .all_threads()
            .filter(|meta| matches!(meta.state, ThreadState::Done | ThreadState::Idle))
            .filter_map(|meta| Some((meta, meta.workspace.as_deref().filter(|folder| made_by_agent(folder))?)))
            .map(|(meta, folder)| (meta, folder, settled(&meta.id)))
            .filter(|(meta, _, settled)| git_data::done_with(meta.state, *settled))
            .collect();
        if done.is_empty() {
            return;
        }
        let hub = crate::data::database();
        let removals = match hub.read(git_data::removals) {
            Ok(removals) => removals,
            Err(err) => {
                tracing::error!("Could not read the worktrees' removals: {err}");
                return;
            }
        };
        for (thread, folder, settled) in done {
            let id = &thread.id;
            let asked =
                removals.iter().find(|removal| removal.thread == *id && git_data::same_path(&removal.folder, folder));
            let again = asked.is_none_or(|asked| {
                asked.at < thread.finished_at()
                    || settled && matches!(asked.status, RemovalStatus::Kept { kept: Kept::NotLanded(_) })
            });
            // Gone already, such as removed by hand.
            if !again || !folder.exists() {
                continue;
            }
            let action = GitAction::RemoveWorktree {
                thread: id.clone(),
                folder: folder.to_path_buf(),
                branch: thread.branch.clone(),
                how: How::Done { settled },
            };
            if let Err(err) = hub.apply(&Actor::App, &action) {
                tracing::error!(thread = %id, "Could not ask for the done thread's worktree to go: {err}");
            }
        }
    }
}

/// Whether `folder` is a worktree an agent made, in one of a repo's agent folders.
fn made_by_agent(folder: &Path) -> bool {
    folder.parent().is_some_and(|parent| AGENT_FOLDERS.iter().any(|agents| parent.ends_with(agents)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_worktrees_agents_made_go_by_themselves() {
        assert!(made_by_agent(Path::new("/work/demo/.claude/worktrees/fix-it")));
        assert!(made_by_agent(Path::new("/work/demo/.codex/worktrees/notes")));
        // One the user picked, elsewhere, is theirs.
        assert!(!made_by_agent(Path::new("/work/worktrees/app-fix")));
        assert!(!made_by_agent(Path::new("/work/demo/.claude/worktrees")));
    }
}
