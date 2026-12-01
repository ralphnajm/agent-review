//! Where the user left the app: kept in `ui-state.json` as it changes, and
//! put back on start. The workspace notes its places each time it draws
//! (the store writes only when something changed), and restores them when
//! it opens and when a project is shown again.

use std::path::Path;
use std::sync::OnceLock;

use gpui::Context;

use super::board::{Creator, Layout, Scope, Who};
use super::bot_panel::BotTab;
use super::workspace::WorkspaceView;
use ar_store::ui_state::{self, BoardScope, BoardState, UiStore};
use ar_tasks::{Priority, TaskId};

/// The app's UI state.
pub fn store() -> &'static UiStore {
    static STORE: OnceLock<UiStore> = OnceLock::new();
    STORE.get_or_init(|| UiStore::open(ui_state::path(), ui_state::DEBOUNCE))
}

impl WorkspaceView {
    /// Notes where the user is now.
    pub(super) fn note_places(&self, cx: &gpui::App) {
        let settings_open = self.project_settings.as_ref().map(|settings| settings.read(cx).project().to_path_buf());
        let opened: Vec<_> = self
            .open
            .iter()
            .map(|(project, id)| {
                // A new thread not sent yet isn't kept; its draft is.
                let started = self.runners.get(id).is_some_and(|runner| runner.read(cx).meta(cx).is_some());
                let files = self.chats.get(id).and_then(|chat| chat.read(cx).files_place(cx));
                (project.clone(), started.then(|| id.clone()), files)
            })
            .collect();
        let mut sidebar = self.sidebar.clone();
        sidebar.bot_worker = self.open_worker.as_ref().map(|thread| (thread.project.clone(), thread.id.clone()));
        store().update(|state| {
            for (project, thread, files) in opened {
                let entry = state.projects.entry(project.clone()).or_default();
                entry.thread = thread;
                entry.files = files;
                entry.settings_open = settings_open.as_deref() == Some(project.as_path());
            }
            state.projects.retain(|project, entry| {
                self.workspace.projects().contains(project) && *entry != ui_state::ProjectState::default()
            });
            state.task = self.board.selected.map(|id| id.0);
            state.bot.clone_from(&self.open_bot_id);
            state.bot_tab = Some(bot_tab_name(self.bot_tab).to_owned());
            state.board = board_state(&self.board);
            state.sidebar = sidebar;
        });
        // Where the board and the list are scrolled to; at the start, nothing is kept.
        let board = self.board.board_scroll.offset().x;
        let list = self.board.list_scroll.offset().y;
        for (key, offset) in [(ui_state::BOARD_VIEW, board), (ui_state::TASK_LIST_VIEW, list)] {
            store().scrolled(key.to_owned(), ui_state::Anchor { item: 0, offset: -f32::from(offset) });
        }
    }

    /// The thread to open in `project`: the one open when the app last closed, if it's still there.
    pub(super) fn saved_thread(&self, project: &Path) -> Option<String> {
        let id = store().read(|state| state.projects.get(project)?.thread.clone())?;
        self.workspace.thread(project, &id).map(|thread| thread.id.clone())
    }

    /// Test hooks for screenshots of a restart, which can't type or click
    /// (debug builds): `AR_TEST_DRAFT=text` writes text in the open thread's
    /// message box, `AR_TEST_FILE=path` opens a file in its viewer.
    #[cfg(debug_assertions)]
    pub(super) fn test_places(&mut self, project: &Path, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let Some(chat) = self.open_chat(project).cloned() else { return };
        if let Ok(path) = std::env::var("AR_TEST_FILE") {
            chat.update(cx, |chat, cx| chat.reveal(path, None, cx));
        }
        if let Ok(text) = std::env::var("AR_TEST_DRAFT") {
            chat.update(cx, |chat, cx| chat.test_draft(&text, window, cx));
        }
    }

    /// Opens `project`'s file viewer where it was when the app last closed.
    pub(super) fn restore_files(&mut self, project: &Path, cx: &mut Context<Self>) {
        let Some(place) = store().read(|state| state.projects.get(project)?.files.clone()) else { return };
        if let Some(chat) = self.open_chat(project).cloned() {
            chat.update(cx, |chat, cx| chat.show_files_at(&place, cx));
        }
    }

    /// Puts back what was open when the app last closed: the project's
    /// settings, the task, the bot and its tab, and the board's choices.
    pub(super) fn restore_places(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let state = store().get();
        if let Some(active) = self.workspace.active().map(Path::to_path_buf)
            && state.projects.get(&active).is_some_and(|project| project.settings_open)
        {
            self.toggle_settings(&active, window, cx);
        }
        apply_board(&mut self.board, &state.board);
        if let Some(id) = state.task.map(TaskId)
            && self.tasks.tasks().get(id).is_some()
        {
            self.board.selected = Some(id);
        }
        if let Some(bot) = state.bot.filter(|bot| self.bots.iter().any(|known| known.id == *bot)) {
            self.open_bot_id = Some(bot);
        }
        if let Some(tab) = state.bot_tab.as_deref().and_then(bot_tab_named) {
            self.bot_tab = tab;
        }
        // Where the board and the list were scrolled to.
        for (key, handle, horizontal) in [
            (ui_state::BOARD_VIEW, self.board.board_scroll.clone(), true),
            (ui_state::TASK_LIST_VIEW, self.board.list_scroll.clone(), false),
        ] {
            if let Some(anchor) = state.scroll.get(key) {
                let offset = gpui::px(-anchor.offset);
                handle.set_offset(if horizontal {
                    gpui::point(offset, gpui::px(0.))
                } else {
                    gpui::point(gpui::px(0.), offset)
                });
            }
        }
        // The task that was being added, with its title so far.
        if let Some((column, title)) = state.board_drafts.new_task
            && let Ok(status) = serde_json::from_value::<ar_tasks::Status>(column.into())
        {
            self.open_adding(status, window, cx);
            if let Some((_, input)) = &self.board.adding {
                input.update(cx, |input, cx| input.set_value(title, window, cx));
            }
        }
        cx.notify();
    }
}

fn bot_tab_name(tab: BotTab) -> &'static str {
    match tab {
        BotTab::Workers => "workers",
        BotTab::Automations => "automations",
        BotTab::Memory => "memory",
    }
}

fn bot_tab_named(name: &str) -> Option<BotTab> {
    [BotTab::Workers, BotTab::Automations, BotTab::Memory].into_iter().find(|tab| bot_tab_name(*tab) == name)
}

fn who_name(who: Who) -> &'static str {
    match who {
        Who::Anyone => "anyone",
        Who::Me => "me",
        Who::Agents => "agents",
        Who::Bots => "bots",
        Who::Nobody => "nobody",
    }
}

fn creator_name(creator: Creator) -> &'static str {
    match creator {
        Creator::Anyone => "anyone",
        Creator::Me => "me",
        Creator::Agents => "agents",
        Creator::Bots => "bots",
    }
}

fn board_state(board: &super::board::Board) -> BoardState {
    BoardState {
        scope: match &board.scope {
            // The board opens on what waits rather than on deleted tasks.
            Scope::Waiting | Scope::Deleted => BoardScope::Waiting,
            Scope::All => BoardScope::All,
            Scope::Project(project) => BoardScope::Project(project.clone()),
        },
        list: board.layout == Layout::List,
        who: who_name(board.who).to_owned(),
        creator: creator_name(board.creator).to_owned(),
        priority: board.priority.and_then(|priority| {
            serde_json::to_value(priority).ok().and_then(|value| value.as_str().map(str::to_owned))
        }),
        show_cancelled: board.show_cancelled,
    }
}

fn apply_board(board: &mut super::board::Board, saved: &BoardState) {
    board.scope = match &saved.scope {
        BoardScope::Waiting => Scope::Waiting,
        BoardScope::All => Scope::All,
        BoardScope::Project(project) => Scope::Project(project.clone()),
    };
    board.layout = if saved.list { Layout::List } else { Layout::Board };
    board.who = [Who::Anyone, Who::Me, Who::Agents, Who::Bots, Who::Nobody]
        .into_iter()
        .find(|who| who_name(*who) == saved.who)
        .unwrap_or_default();
    board.creator = [Creator::Anyone, Creator::Me, Creator::Agents, Creator::Bots]
        .into_iter()
        .find(|creator| creator_name(*creator) == saved.creator)
        .unwrap_or_default();
    board.priority = saved.priority.as_deref().and_then(|name| serde_json::from_value::<Priority>(name.into()).ok());
    board.show_cancelled = saved.show_cancelled;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::board::Board;

    #[test]
    fn the_board_comes_back_as_it_was() {
        let mut board = Board::default();
        board.scope = Scope::Project("/work/demo".into());
        board.layout = Layout::List;
        board.who = Who::Agents;
        board.creator = Creator::Bots;
        board.priority = Some(Priority::High);
        board.show_cancelled = true;
        let saved = board_state(&board);
        let mut again = Board::default();
        apply_board(&mut again, &saved);
        assert_eq!(board_state(&again), saved);
        board.priority = None;
        apply_board(&mut again, &board_state(&board));
        assert_eq!(again.priority, None);
        for tab in [BotTab::Workers, BotTab::Automations, BotTab::Memory] {
            assert_eq!(bot_tab_named(bot_tab_name(tab)), Some(tab));
        }
    }
}
