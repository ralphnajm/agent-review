//! Where the user left the app: kept in the database as it changes, and
//! put back on start. The workspace notes its places each time it draws
//! (the store writes only when something changed), and restores them when
//! it opens and when a project is shown again.

use std::path::Path;
use std::sync::OnceLock;

use gpui::{App, Context, Entity, Global, Subscription};

use super::board::{Board, Layout, Scope};
use super::task_filters::first_quick_filters;
use super::workspace::WorkspaceView;
use ar_store::ui_state::{self, BoardState, TASKS, TASKS_BOARD, UiState, UiStore};
use ar_tasks::TaskId;

/// The app's UI state.
pub fn store() -> &'static UiStore {
    static STORE: OnceLock<UiStore> = OnceLock::new();
    STORE.get_or_init(|| UiStore::new(crate::data::database().clone(), ui_state::DEBOUNCE))
}

struct PlacesQuery {
    _query: Entity<crate::data::Live<UiState>>,
    _watch: Subscription,
}

impl Global for PlacesQuery {}

pub fn init(cx: &mut App) {
    let query = crate::data::Live::new(&[ui_state::KIND], ui_state::read, cx);
    let watch = cx.observe(&query, |_, _| store().refresh());
    cx.set_global(PlacesQuery { _query: query, _watch: watch });
}

impl WorkspaceView {
    /// Notes where the user is now.
    pub(super) fn note_places(&self, cx: &App) {
        let settings_open = self.project_settings.as_ref().map(|settings| settings.read(cx).project().to_path_buf());
        let opened: Vec<_> = self
            .open
            .iter()
            .map(|(project, id)| (project.clone(), self.chats.get(id).and_then(|chat| chat.read(cx).files_place(cx))))
            .collect();
        // The chat open, in whichever repo; a new one not sent yet isn't kept, its draft is.
        let chat = self.workspace.active().and_then(|project| {
            let id = self.open.get(project)?;
            let started = self.runners.get(id).is_some_and(|runner| runner.read(cx).meta(cx).is_some());
            started.then(|| (project.to_path_buf(), id.clone()))
        });
        let new_task = self.board.new_task.as_ref().and_then(|form| form.draft(cx));
        let mut sidebar = self.sidebar.clone();
        sidebar.bot_worker = self.open_worker.as_ref().map(|thread| (thread.project.clone(), thread.id.clone()));
        self.note_repos(&mut sidebar, cx);
        self.documents.read(cx).note(&mut sidebar, cx);
        store().update_debounced(|state| {
            state.chat = chat;
            for (project, files) in opened {
                let entry = state.projects.entry(project.clone()).or_default();
                entry.thread = None;
                entry.files = files;
                entry.settings_open = settings_open.as_deref() == Some(project.as_path());
            }
            state.projects.retain(|project, entry| {
                self.workspace.has_chats(project) && *entry != ui_state::ProjectState::default()
            });
            state.task = self.board.page.selected.map(|id| id.0);
            state.bot.clone_from(&self.open_bot_id);
            state.bot_settings_open = self.bot_settings.is_some();
            note_board(&self.board, state);
            state.sidebar = sidebar;
            state.board_drafts.new_task = new_task;
        });
        // Where the board and the list are scrolled to; at the start, nothing is kept.
        let board = self.board.board_scroll.offset().x;
        let list = self.board.list_scroll.offset().y;
        for (key, offset) in [(ui_state::BOARD_VIEW, board), (ui_state::TASK_LIST_VIEW, list)] {
            store().scrolled(key.to_owned(), ui_state::Anchor { item: 0, offset: -f32::from(offset) });
        }
        if self.sidebar_visible() {
            let section = self.rail();
            let offset = self.sidebar_scroll[&section].offset().y;
            store().scrolled(section.scroll_key().to_owned(), ui_state::Anchor { item: 0, offset: -f32::from(offset) });
        }
    }

    /// The thread to open in `project`: the chat open when the app last
    /// closed, if it's of `project` and still there. Before the open chat
    /// was kept for all repos, each kept its own.
    pub(super) fn saved_thread(&self, project: &Path) -> Option<String> {
        let id = store().read(|state| match &state.chat {
            Some((chat_project, id)) => (chat_project == project).then(|| id.clone()),
            None => state.projects.get(project)?.thread.clone(),
        })?;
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
    /// settings, the task, the bot and its settings, and the board's choices.
    pub(super) fn restore_places(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let state = store().get();
        if let Some(active) = self.workspace.active().map(Path::to_path_buf)
            && state.projects.get(&active).is_some_and(|project| project.settings_open)
        {
            self.toggle_settings(&active, window, cx);
        }
        apply_board(&mut self.board, &state);
        if let Some(id) = state.task.map(TaskId)
            && self.tasks.tasks().get_including_deleted(id).is_some()
        {
            self.open_task_detail(id, window, cx);
        }
        if let Some(bot) = state.bot.filter(|bot| self.bots.iter().any(|known| known.id == *bot)) {
            if state.bot_settings_open {
                let section = self.rail();
                self.open_bot_settings(&bot, window, cx);
                self.show_rail(section, cx);
            } else {
                self.open_bot_id = Some(bot);
            }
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
        cx.notify();
    }
}

/// Notes the board's layout, its views' filters and the quick filters in `state`.
fn note_board(board: &Board, state: &mut UiState) {
    state.board = BoardState { list: board.layout == Layout::List, deleted: board.scope == Scope::Deleted };
    if board.filters.is_empty() {
        state.filters.remove(TASKS_BOARD);
    } else {
        state.filters.insert(TASKS_BOARD.to_owned(), board.filters.clone());
    }
    // Untouched, it's not saved: the board opens on My tasks until the
    // operator picks another view or changes the quick filters.
    if board.quick == first_quick_filters() {
        state.quick_filters.remove(TASKS);
    } else {
        state.quick_filters.insert(TASKS.to_owned(), board.quick.clone());
    }
}

/// Puts the board back as `state` noted it.
fn apply_board(board: &mut Board, state: &UiState) {
    board.layout = if state.board.list { Layout::List } else { Layout::Board };
    board.scope = if state.board.deleted { Scope::Deleted } else { Scope::Tasks };
    board.filters = state.filters.get(TASKS_BOARD).cloned().unwrap_or_default();
    board.quick = state.quick_filters.get(TASKS).cloned().unwrap_or_else(first_quick_filters);
    crate::ui::task_filters::upgrade_saved_filters(&mut board.quick, &mut board.filters);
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
        board.scope = Scope::Deleted;
        let mut main = ui_state::FilterSet::default();
        main.set("created", Some("7d"));
        main.toggle("status", "cancelled");
        main.negate("status");
        board.filters = main.clone();
        let defaults = default_quick_filters();
        quick::pin(&mut board.quick, &defaults, "Fresh".into(), main.clone());
        quick::edit(&mut board.quick, &defaults, &QuickEdit::Remove("waiting".into()));
        quick::edit(&mut board.quick, &defaults, &QuickEdit::Move("pin-1".into(), -1));

        let store = UiStore::in_memory();
        store.update(|state| note_board(&board, state));
        let mut again = Board::default();
        apply_board(&mut again, &store.get());
        assert_eq!(again.layout, Layout::List);
        assert_eq!(again.scope, Scope::Deleted);
        assert_eq!(again.filters, main);
        assert_eq!(again.quick, board.quick);
        assert_eq!(again.quick.active.as_deref(), Some("pin-1"));

        // Cleared filters and untouched quick filters leave nothing behind.
        store.update(|state| note_board(&Board::new(), state));
        let state = store.get();
        assert!(state.filters.is_empty() && state.quick_filters.is_empty());
    }

    #[test]
    fn the_board_opens_on_my_tasks_until_another_view_is_picked() {
        let store = UiStore::in_memory();
        let mut board = Board::default();
        apply_board(&mut board, &store.get());
        assert_eq!(board.quick.active.as_deref(), Some("mine"));
        // All tasks, once picked, is what it opens on.
        board.quick.active = None;
        store.update(|state| note_board(&board, state));
        let mut again = Board::default();
        apply_board(&mut again, &store.get());
        assert_eq!(again.quick.active, None);
    }
}
