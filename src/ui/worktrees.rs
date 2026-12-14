//! A done thread's worktree goes by itself: once a thread is done (marked
//! done, or its ticket done or cancelled), once no turn runs the app ends its
//! session and asks for the worktree its agent made to be removed (a running
//! turn is waited for, never cut off), and the git connector removes it if nothing in it would be
//! lost (`ar_store::git_data`), its branch with it once a done ticket's work
//! has landed. What keeps it is recorded for the thread, which says so, and
//! for a done ticket as a comment on it; a worktree the user picked stays
//! theirs.

use std::path::Path;

use gpui::Context;

use ar_data::Actor;
use ar_repo::worktree::{AGENT_FOLDERS, Kept};
use ar_store::git_data::{self, GitAction, How, RemovalStatus};
use ar_store::threads::ThreadState;
use ar_tasks::{Op, Role, Status, TaskId};

use super::workspace::WorkspaceView;
use crate::runner::ThreadRunner;

impl WorkspaceView {
    /// Asks for the worktree of each thread done since its last removal was
    /// asked for to go, or again once its ticket is settled if it was kept
    /// for commits not merged. A thread still running for a ticket that's
    /// closed is waited for, and a done ticket whose thread's worktree was
    /// kept says why.
    pub(super) fn remove_done_worktrees(&mut self, cx: &mut Context<Self>) {
        self.let_paused_threads_of_closed_tickets_go(cx);
        let settled = |id: &str| self.ticket_closed_for(id).is_some();
        // Done, or not running with its ticket done or cancelled.
        let done: Vec<_> = self
            .workspace
            .all_threads()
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
        let mut kept = Vec::new();
        for (thread, folder, settled) in done {
            let id = &thread.id;
            let asked =
                removals.iter().find(|removal| removal.thread == *id && git_data::same_path(&removal.folder, folder));
            if let Some(asked) = asked
                && let RemovalStatus::Kept { kept: why } = asked.status
                && let Some((task, Status::Done)) = self.ticket_closed_for(id)
            {
                kept.push((task, why, folder.to_path_buf()));
            }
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
        for (task, why, folder) in kept {
            self.say_worktree_kept(task, why, &folder, cx);
        }
    }

    /// The ticket thread `id` executes, if it's done or cancelled, and how it closed.
    fn ticket_closed_for(&self, id: &str) -> Option<(TaskId, Status)> {
        self.tasks
            .tasks()
            .all()
            .find(|task| {
                !task.status.is_open() && task.threads.executing.as_ref().is_some_and(|executing| executing.id == id)
            })
            .map(|task| (task.id, task.status))
    }

    /// Lets each loaded thread whose ticket is done or cancelled and that waits for its
    /// usage limit go: it isn't a running turn, and nothing more is to be done in its
    /// folder. A running turn is never cut off (an agent finishes its own ticket, then
    /// says so): its worktree is asked for once the turn has ended.
    fn let_paused_threads_of_closed_tickets_go(&mut self, cx: &mut Context<Self>) {
        let paused: Vec<_> = self
            .workspace
            .all_threads()
            .filter(|meta| meta.state == ThreadState::Paused)
            .filter(|meta| self.ticket_closed_for(&meta.id).is_some())
            .filter_map(|meta| self.runners.get(&meta.id).cloned())
            .collect();
        for runner in paused {
            runner.update(cx, ThreadRunner::mark_done);
        }
    }

    /// Says on a done ticket why its worktree was kept, once.
    fn say_worktree_kept(&mut self, task: TaskId, why: Kept, folder: &Path, cx: &mut Context<Self>) {
        let text = format!("Worktree kept: {} in {}", why.describe(), folder.display());
        let said = crate::data::database().read(|read| ar_tasks::data::history(read, task)).is_ok_and(|history| {
            history.iter().any(|entry| {
                entry.actor == ar_tasks::Actor::App
                    && matches!(&entry.change, ar_tasks::history::Change::Comment { text: said, .. } if *said == text)
            })
        });
        if said {
            return;
        }
        if let Err(err) = self.apply_task(&Role::App, Op::Comment { id: task, text }, cx) {
            tracing::warn!(%task, "Could not say on the ticket why its worktree was kept: {err}");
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
