//! Where the user left the app: kept in the database as it changes, and
//! put back on start. The workspace notes its places each time it draws
//! (the store writes only when something changed), and restores them when
//! it opens and when a repo is shown again.

use std::path::Path;
use std::sync::OnceLock;

use gpui::{App, Context, Entity, Global, Subscription};

use super::board::{Board, Scope};
use super::task_filters::first_quick_filters;
use super::workspace::WorkspaceView;
use ar_store::ui_state::{self, BoardState, TASKS, UiState, UiStore};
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
        let settings_open = self.repo_settings.as_ref().map(|settings| settings.read(cx).repo().to_path_buf());
        let opened: Vec<_> = self
            .open
            .iter()
            .map(|(repo, id)| (repo.clone(), self.chats.get(id).and_then(|chat| chat.read(cx).files_place(cx))))
            .collect();
        // The chat open, in whichever repo; a new one not sent yet isn't kept, its draft is.
        let chat = self.workspace.active().and_then(|repo| {
            let id = self.open.get(repo)?;
            let started = self.runners.get(id).is_some_and(|runner| runner.read(cx).meta(cx).is_some());
            started.then(|| (repo.to_path_buf(), id.clone()))
        });
        let new_task = self.board.new_task.as_ref().and_then(|form| form.draft(cx));
        let mut sidebar = self.sidebar.clone();
        sidebar.bot_worker = self.open_worker.as_ref().map(|thread| (thread.repo.clone(), thread.id.clone()));
        self.note_repos(&mut sidebar, cx);
        self.documents.read(cx).note(&mut sidebar, cx);
        store().update_debounced(|state| {
            state.chat = chat;
            for (repo, files) in opened {
                let entry = state.repos.entry(repo.clone()).or_default();
                entry.thread = None;
                entry.files = files;
                entry.settings_open = settings_open.as_deref() == Some(repo.as_path());
            }
            state
                .repos
                .retain(|repo, entry| self.workspace.has_chats(repo) && *entry != ui_state::RepoState::default());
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

    /// The thread to open in `repo`: the chat open when the app last
    /// closed, if it's of `repo` and still there. Before the open chat
    /// was kept for all repos, each kept its own.
    pub(super) fn saved_thread(&self, repo: &Path) -> Option<String> {
        let id = store().read(|state| match &state.chat {
            Some((chat_repo, id)) => (chat_repo == repo).then(|| id.clone()),
            None => state.repos.get(repo)?.thread.clone(),
        })?;
        self.workspace.thread(repo, &id).map(|thread| thread.id.clone())
    }

    /// Test hooks for screenshots of a restart, which can't type or click
    /// (debug builds): `AR_TEST_DRAFT=text` writes text in the open thread's
    /// message box, `AR_TEST_FILE=path` opens a file in its viewer.
    #[cfg(debug_assertions)]
    pub(super) fn test_places(&mut self, repo: &Path, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let Some(chat) = self.open_chat(repo).cloned() else { return };
        if let Ok(path) = std::env::var("AR_TEST_FILE") {
            chat.update(cx, |chat, cx| chat.reveal(path, None, cx));
        }
        if let Ok(text) = std::env::var("AR_TEST_DRAFT") {
            chat.update(cx, |chat, cx| chat.test_draft(&text, window, cx));
        }
    }

    /// Opens `repo`'s file viewer where it was when the app last closed.
    pub(super) fn restore_files(&mut self, repo: &Path, cx: &mut Context<Self>) {
        let Some(place) = store().read(|state| state.repos.get(repo)?.files.clone()) else { return };
        if let Some(chat) = self.open_chat(repo).cloned() {
            chat.update(cx, |chat, cx| chat.show_files_at(&place, cx));
        }
    }

    /// Puts back what was open when the app last closed: the repo's
    /// settings, the task, the bot and its settings, and the board's choices.
    pub(super) fn restore_places(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let state = store().get();
        if let Some(active) = self.workspace.active().map(Path::to_path_buf)
            && state.repos.get(&active).is_some_and(|repo| repo.settings_open)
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

/// The prefix of the keys the views' unsaved filters are kept under.
fn edits_prefix() -> String {
    ui_state::task_view_filters("")
}

/// Notes the board's scope, the views (with their layouts) and each view's unsaved filters in `state`.
fn note_board(board: &Board, state: &mut UiState) {
    state.board = BoardState { list: false, deleted: board.scope == Scope::Deleted };
    let prefix = edits_prefix();
    state.filters.retain(|key, _| !key.starts_with(&prefix));
    for (view, edits) in board.edits.iter().filter(|(_, edits)| !edits.is_empty()) {
        state.filters.insert(ui_state::task_view_filters(view), edits.clone());
    }
    // Untouched, it's not saved: the board opens on Kanban until the
    // operator picks another view or changes the views.
    if board.quick == first_quick_filters() {
        state.quick_filters.remove(TASKS);
    } else {
        state.quick_filters.insert(TASKS.to_owned(), board.quick.clone());
    }
}

/// Puts the board back as `state` noted it.
fn apply_board(board: &mut Board, state: &UiState) {
    board.scope = if state.board.deleted { Scope::Deleted } else { Scope::Tasks };
    let prefix = edits_prefix();
    board.edits = state
        .filters
        .iter()
        .filter_map(|(key, set)| Some((key.strip_prefix(&prefix)?.to_owned(), set.clone())))
        .collect();
    board.quick = state.quick_filters.get(TASKS).cloned().unwrap_or_else(first_quick_filters);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::board::Layout;

    #[test]
    fn the_board_comes_back_as_it_was() {
        use crate::ui::filter::quick::{self, QuickEdit};
        use crate::ui::task_filters::{KANBAN, default_views};
        let mut board = Board::default();
        board.scope = Scope::Deleted;
        let mut main = ui_state::FilterSet::default();
        main.set("created", Some("7d"));
        main.toggle("status", "cancelled");
        main.negate("status");
        let defaults = default_views();
        quick::pin(&mut board.quick, &defaults, "Fresh".into(), main.clone(), Layout::List);
        quick::edit(&mut board.quick, &defaults, KANBAN, &QuickEdit::SetLayout("backlog".into(), Layout::Board));
        board.edits.insert("pin-1".into(), main.clone());
        board.edits.insert("review".into(), ui_state::FilterSet::default());

        let store = UiStore::in_memory();
        store.update(|state| note_board(&board, state));
        let mut again = Board::default();
        apply_board(&mut again, &store.get());
        assert_eq!(again.scope, Scope::Deleted);
        // Views changed in no way leave nothing of their own.
        assert_eq!(again.edits, std::collections::BTreeMap::from([("pin-1".to_owned(), main)]));
        assert_eq!(again.quick, board.quick);
        assert_eq!(again.quick.active.as_deref(), Some("pin-1"));
        let saved = quick::merged(&again.quick, &defaults);
        assert_eq!(saved.iter().find(|view| view.id == "backlog").map(|view| view.layout), Some(Layout::Board));

        // Untouched views and no changes to filters leave nothing behind.
        store.update(|state| note_board(&Board::new(), state));
        let state = store.get();
        assert!(state.filters.is_empty() && state.quick_filters.is_empty());
    }

    #[test]
    fn the_board_opens_on_kanban_until_another_view_is_picked() {
        let store = UiStore::in_memory();
        let mut board = Board::default();
        apply_board(&mut board, &store.get());
        assert_eq!(board.quick.active.as_deref(), Some("kanban"));
        board.quick.active = Some("all".into());
        store.update(|state| note_board(&board, state));
        let mut again = Board::default();
        apply_board(&mut again, &store.get());
        assert_eq!(again.quick.active.as_deref(), Some("all"));
    }
}
