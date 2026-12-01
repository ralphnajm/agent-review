//! Where the user left the app: kept in `ui-state.json` as it changes, and
//! put back on start. The workspace notes its places each time it draws
//! (the store writes only when something changed), and restores them when
//! it opens and when a project is shown again.

use std::path::Path;
use std::sync::OnceLock;

use gpui::Context;

use super::board::{Board, Layout};
use super::bot_panel::BotTab;
use super::workspace::WorkspaceView;
use ar_store::ui_state::{self, BoardState, TASKS, TASKS_BOARD, TASKS_SIDEBAR, UiState, UiStore};
use ar_tasks::TaskId;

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
            note_board(&self.board, state);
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
        apply_board(&mut self.board, &state);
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

/// The task views whose filters the board keeps.
const TASK_VIEWS: [&str; 2] = [TASKS_SIDEBAR, TASKS_BOARD];

/// Notes the board's layout, its views' filters and the quick filters in `state`.
fn note_board(board: &Board, state: &mut UiState) {
    state.board = BoardState { list: board.layout == Layout::List };
    for view in TASK_VIEWS {
        match board.filters.get(view).filter(|set| !set.is_empty()) {
            Some(set) => {
                state.filters.insert(view.to_owned(), set.clone());
            }
            None => {
                state.filters.remove(view);
            }
        }
    }
    if board.quick == ui_state::QuickFilters::default() {
        state.quick_filters.remove(TASKS);
    } else {
        state.quick_filters.insert(TASKS.to_owned(), board.quick.clone());
    }
}

/// Puts the board back as `state` noted it; it opens on the tasks rather than on deleted ones.
fn apply_board(board: &mut Board, state: &UiState) {
    board.layout = if state.board.list { Layout::List } else { Layout::Board };
    board.filters =
        TASK_VIEWS.into_iter().filter_map(|view| Some((view.to_owned(), state.filters.get(view)?.clone()))).collect();
    board.quick = state.quick_filters.get(TASKS).cloned().unwrap_or_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_board_comes_back_as_it_was() {
        use crate::ui::filter::quick::{self, QuickEdit};
        use crate::ui::task_filters::default_quick_filters;
        let mut board = Board::default();
        board.layout = Layout::List;
        let mut sidebar = ui_state::FilterSet::default();
        sidebar.toggle("assignee", "me");
        let mut main = ui_state::FilterSet::default();
        main.set("created", Some("7d"));
        main.toggle("status", "cancelled");
        main.negate("status");
        board.filters.insert(TASKS_SIDEBAR.into(), sidebar.clone());
        board.filters.insert(TASKS_BOARD.into(), main.clone());
        let defaults = default_quick_filters();
        quick::pin(&mut board.quick, &defaults, "Fresh".into(), main.clone());
        quick::edit(&mut board.quick, &defaults, &QuickEdit::Remove("bots".into()));
        quick::edit(&mut board.quick, &defaults, &QuickEdit::Move("pin-1".into(), -1));

        let store = UiStore::in_memory();
        store.update(|state| note_board(&board, state));
        let mut again = Board::default();
        apply_board(&mut again, &store.get());
        assert_eq!(again.layout, Layout::List);
        assert_eq!((again.filters.get(TASKS_SIDEBAR), again.filters.get(TASKS_BOARD)), (Some(&sidebar), Some(&main)));
        assert_eq!(again.quick, board.quick);
        assert_eq!(again.quick.active.as_deref(), Some("pin-1"));

        // Cleared filters and untouched quick filters leave nothing behind.
        store.update(|state| note_board(&Board::default(), state));
        let state = store.get();
        assert!(state.filters.is_empty() && state.quick_filters.is_empty());
        for tab in [BotTab::Workers, BotTab::Automations, BotTab::Memory] {
            assert_eq!(bot_tab_named(bot_tab_name(tab)), Some(tab));
        }
    }
}
