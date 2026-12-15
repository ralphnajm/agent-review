//! The Tasks side of the app: the rail's switch between threads and tasks,
//! the views' tabs above the board (or list) of tasks, with the
//! selected task's detail beside it (`task_detail.rs`).

use std::path::Path;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::scroll::{ScrollableElement as _, Scrollbar};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use super::filter::chips::{OnEdit, chips};
use super::filter::menu::{FilterMenu, MenuData, Source, filter_button};
use super::filter::quick::{self, OnQuick, QuickEdit};
use super::filter::{self, Clock, Edit, FilterSet, QuickFilter, QuickFilters};
use super::sidebar::{matches_query, path_name};
use super::task_filters::{self, FIELDS, Facts, KANBAN, Known, ThreadFacts, default_views, shows_cancelled};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::assets::agent_icon;
use crate::ui::host_mark::ticket_key;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::places;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_orbs::{OrbSize, OrbState};
use ar_store::threads::ThreadState;
use ar_store::ui_state::TASKS_BOARD;
use ar_tasks::query::Filter;
use ar_tasks::{Assignee, CodeReview, NewTask, Op, Priority, ReviewRef, Role, Status, Task, TaskId, ThreadRef};

/// The board's columns and the list's groups, in order; Cancelled shows only when asked for.
/// To do comes before Backlog, as in Linear's lists: what's ready first.
const COLUMNS: [Status; 8] = [
    Status::ToDo,
    Status::Backlog,
    Status::Planning,
    Status::InDevelopment,
    Status::Blocked,
    Status::InReview,
    Status::Done,
    Status::Cancelled,
];
const COLUMN_WIDTH: f32 = 272.;
/// Cards are raised surfaces (DESIGN.md).
const CARD_RADIUS: f32 = 10.;

pub use ar_store::ui_state::SidebarSection as Rail;

/// Which tasks the main area shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Scope {
    /// The tasks, as filtered.
    #[default]
    Tasks,
    /// Deleted tasks, to restore.
    Deleted,
}

/// How a view lays out tickets.
pub use ar_store::ui_state::ViewLayout as Layout;

/// The Tasks side's state.
#[derive(Default)]
pub struct Board {
    pub scope: Scope,
    /// What was changed in each view's filters and not saved, by view id.
    pub edits: std::collections::BTreeMap<String, FilterSet>,
    /// The Tasks section's views, and the one shown.
    pub quick: QuickFilters,
    pub filter_menu: Option<Entity<FilterMenu>>,
    /// The task page open in the main area.
    pub page: TaskPage,
    /// Focus follows the selection so card and page shortcuts work after a click.
    focus: Option<FocusHandle>,
    /// Where the board and the list are scrolled to.
    pub board_scroll: gpui::ScrollHandle,
    pub list_scroll: gpui::ScrollHandle,
    /// The property picker open, on the task page or in the new task dialog.
    pub picker: Option<super::task_picker::Picker>,
    /// The new task dialog.
    pub new_task: Option<super::new_task::NewTaskForm>,
}

impl Board {
    /// A board as it first opens, on Kanban.
    pub fn new() -> Self {
        Self { quick: task_filters::first_quick_filters(), ..Self::default() }
    }

    /// The handle the Tasks side's shortcuts listen on.
    pub fn focus_handle(&mut self, cx: &mut App) -> &FocusHandle {
        self.focus.get_or_insert_with(|| cx.focus_handle())
    }
}

/// One ticket page's state: the one in the main area, or one beside a chat.
#[derive(Default)]
pub struct TaskPage {
    /// The task whose detail is open: change it with [`TaskPage::select`].
    pub selected: Option<TaskId>,
    /// Keeps the selected ticket followed on its host while it's open.
    pub on_screen: Option<crate::connectors::OnScreenTask>,
    /// The task page's comment box, for the selected task.
    pub comment: Option<Entity<gpui_component::input::TextareaState>>,
    pub comment_edit: Option<(u64, Entity<gpui_component::input::TextareaState>)>,
    /// The selected task's title or description, while being edited.
    pub editing: Option<Editing>,
    /// Where the task page is scrolled to.
    pub page_scroll: gpui::ScrollHandle,
    /// The box for a new subtask's title, on the task page.
    pub subtask: Option<Entity<InputState>>,
    /// The ticket whose earlier reviews are unfolded, on its page.
    pub earlier_reviews: Option<TaskId>,
    /// The picker of the comment box or the description, while a name (`@`)
    /// or a ticket or review (`#`) is typed.
    pub mention_picker: Option<super::mentions::MentionPicker>,
    /// The ticket whose comment box blocks it on whoever it mentions.
    pub blocking: Option<TaskId>,
}

/// Where a ticket page is: the main area's, or the side view of the chat with this id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageHost {
    Board,
    Side(gpui::EntityId),
}

/// A ticket page beside a chat.
pub struct SidePage {
    pub chat: gpui::WeakEntity<super::chat::ChatView>,
    pub page: TaskPage,
}

impl TaskPage {
    /// Opens ticket `id`, or none: a hosted ticket on a page is read again from its host every
    /// 15 seconds.
    pub fn select(&mut self, id: Option<TaskId>) {
        if self.selected != id {
            self.comment_edit = None;
        }
        self.selected = id;
        self.on_screen = id.map(crate::connectors::OnScreenTask::new);
    }
}

impl WorkspaceView {
    /// Asks for hosted ticket `id` to be read again from its host now; a local one has no host.
    pub(super) fn refresh_hosted(&self, id: TaskId, cx: &mut App) {
        let hosted = self.tasks.tasks().get_including_deleted(id).is_some_and(|task| task.remote.is_some());
        if hosted {
            crate::data::apply(ar_data::Actor::App, ar_tasks::HostedAction::Refresh { task: id }, cx);
        }
    }

    /// The state of the ticket page at `host`.
    pub(super) fn page(&self, host: PageHost) -> &TaskPage {
        match host {
            PageHost::Board => &self.board.page,
            PageHost::Side(chat) => self.side_pages.get(&chat).map_or(&self.no_page, |side| &side.page),
        }
    }

    /// The state of the ticket page at `host`, to change.
    pub(super) fn page_mut(&mut self, host: PageHost) -> &mut TaskPage {
        match host {
            PageHost::Side(chat) if self.side_pages.contains_key(&chat) => {
                self.side_pages.get_mut(&chat).map(|side| &mut side.page).unwrap_or(&mut self.no_page)
            }
            PageHost::Board => &mut self.board.page,
            PageHost::Side(_) => &mut self.no_page,
        }
    }

    /// Every ticket page there is: the main area's and those beside chats.
    pub(super) fn pages(&self) -> impl Iterator<Item = &TaskPage> {
        std::iter::once(&self.board.page).chain(self.side_pages.values().map(|side| &side.page))
    }
}

/// A task's title or description being edited in place.
pub struct Editing {
    pub id: TaskId,
    pub title: Option<Entity<InputState>>,
    pub purpose: Option<Entity<gpui_component::input::TextareaState>>,
}

/// A card being dragged to another column.
#[derive(Clone)]
pub struct DraggedTask {
    pub id: TaskId,
    title: SharedString,
}

impl Render for DraggedTask {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .w(px(COLUMN_WIDTH - 24.))
            .px_3()
            .py_2p5()
            .rounded(px(CARD_RADIUS))
            .border_1()
            .border_color(theme.ring)
            .bg(theme.popover)
            .shadow_lg()
            .text(Text::Sm, cx)
            .child(self.title.clone())
    }
}

/// A status's icon and color.
pub fn status_icon(status: Status, cx: &App) -> (IconName, gpui::Hsla) {
    let theme = cx.theme();
    match status {
        Status::Backlog => (IconName::CircleDashed, theme.muted_foreground),
        Status::ToDo => (IconName::Circle, theme.muted_foreground),
        Status::Planning => (IconName::ListChecks, theme.primary),
        Status::InDevelopment => (IconName::CircleDot, theme.primary),
        Status::Blocked => (IconName::CircleSlash, theme.danger),
        Status::InReview => (IconName::Eye, theme.warning),
        Status::Done => (IconName::CircleCheck, theme.success),
        Status::Cancelled => (IconName::CircleX, theme.muted_foreground),
    }
}

/// A priority's icon, when it isn't normal.
fn priority_icon(priority: Priority, cx: &App) -> Option<(IconName, gpui::Hsla)> {
    let theme = cx.theme();
    match priority {
        Priority::Urgent => Some((IconName::TriangleAlert, theme.danger)),
        Priority::High => Some((IconName::SignalHigh, theme.warning)),
        Priority::Normal => None,
        Priority::Low => Some((IconName::SignalLow, theme.muted_foreground)),
    }
}

/// Who a task is for, as a mark: the agent's logo, a bot, or the user.
pub fn assignee_mark(assignee: &Assignee, repo: Option<&Path>, cx: &App) -> Option<AnyElement> {
    match assignee {
        Assignee::Unassigned => None,
        Assignee::Person { .. } if assignee.is_operator() => {
            Some(crate::ui::avatar::avatar(crate::ui::avatar::operator(repo, cx).as_ref(), IconSize::Md, cx))
        }
        Assignee::Person { .. } => Some(crate::ui::avatar::avatar(None, IconSize::Md, cx)),
        Assignee::Bot { .. } => Some(icon(IconName::Bot, IconSize::Sm).into_any_element()),
    }
}

impl WorkspaceView {
    /// Whether the thread asks the user or has stopped and needs attention.
    fn thread_needs_user(&self, thread: &ThreadRef, cx: &App) -> bool {
        let state = match self.runners.get(&thread.id) {
            Some(runner) => Some(runner.read(cx).state()),
            None => self.workspace.thread(&thread.repo, &thread.id).map(|meta| self.thread_state(meta, cx)),
        };
        matches!(state, Some(ThreadState::Failed | ThreadState::Interrupted))
            || self.runners.get(&thread.id).is_some_and(|runner| runner.read(cx).asks_operator())
    }

    /// The tasks waiting on the user, for the rail's badge and its view.
    pub(super) fn waiting_on_me(&self, cx: &App) -> Vec<TaskId> {
        self.tasks
            .tasks()
            .waiting_on_operator(|thread| self.thread_needs_user(thread, cx))
            .iter()
            .map(|t| t.id)
            .collect()
    }

    /// What filters need beyond the tasks: what waits on the user, and the
    /// threads tasks are linked to.
    pub(super) fn task_facts(&self, cx: &App) -> Facts<'_> {
        let tasks = self.tasks.tasks();
        let waiting = self.waiting_on_me(cx).into_iter().collect();
        let mut threads = std::collections::HashMap::new();
        for task in tasks.all() {
            for thread in task.threads.executing.iter().chain(&task.threads.planner).chain(&task.threads.attached) {
                if threads.contains_key(thread) {
                    continue;
                }
                let meta = self.workspace.thread(&thread.repo, &thread.id);
                let place =
                    meta.and_then(|meta| meta.branch.clone().or_else(|| meta.workspace.as_deref().map(path_name)));
                let title = meta.map_or_default(|meta| meta.title.clone());
                threads.insert(thread.clone(), ThreadFacts { title, place });
            }
        }
        Facts::new(tasks, waiting, threads)
    }

    /// The Tasks section's views, in the order of the tabs.
    pub(super) fn quick_items(&self) -> Vec<QuickFilter> {
        quick::merged(&self.board.quick, &default_views())
    }

    /// The view shown: Kanban when none is, or the one shown is gone.
    fn active_view(&self) -> QuickFilter {
        let items = self.quick_items();
        quick::active(&self.board.quick, &items).unwrap_or(&items[0]).clone()
    }

    /// How the view shown lays tickets out.
    pub(super) fn view_layout(&self) -> Layout {
        self.active_view().layout
    }

    /// What was changed in the view shown's filters and not saved.
    pub(super) fn view_edits(&self) -> FilterSet {
        self.board.edits.get(&self.active_view().id).cloned().unwrap_or_default()
    }

    fn view_edits_mut(&mut self) -> &mut FilterSet {
        let id = self.active_view().id;
        self.board.edits.entry(id).or_default()
    }

    /// The filters of the Tasks view: the view's own and what was changed in them.
    pub(super) fn task_filters(&self) -> FilterSet {
        self.active_view().filters.and(&self.view_edits())
    }

    fn set_view_layout(&mut self, layout: Layout) {
        let id = self.active_view().id;
        quick::edit(&mut self.board.quick, &default_views(), KANBAN, &QuickEdit::SetLayout(id, layout));
    }

    fn assignment_label(&self, task: &Task, cx: &App) -> String {
        let party = self.assignee_name(&task.handler());
        task.agent
            .as_ref()
            .map_or_else(|| party.clone(), |spec| format!("{party} · {}", self.agent_spec_name(spec, cx)))
    }

    fn task_matches_search(task: &Task, query: &str) -> bool {
        matches_query(
            query,
            &[
                &task.title,
                &task.purpose,
                &task.key(),
                &task.aliases.join(" "),
                // As it was written before keys.
                &task.id.key(),
                task.status.label(),
                match &task.assignee {
                    Assignee::Person { .. } if task.assignee.is_operator() => "You",
                    Assignee::Person { id } | Assignee::Bot { id } => id,
                    Assignee::Unassigned => "No assignee",
                },
                task.agent.as_ref().map_or("", |spec| spec.kind.name()),
                task.agent.as_ref().and_then(|spec| spec.model.as_deref()).unwrap_or_default(),
                &task.repo.as_deref().map_or_else(String::new, path_name),
            ],
        )
    }

    /// The tasks on the board that match `set`; cancelled ones only when it asks for them.
    fn filtered<'a>(&'a self, set: &FilterSet, facts: &Facts, clock: &Clock) -> Vec<&'a Task> {
        let cancelled = shows_cancelled(set);
        let tasks = self.tasks.tasks();
        let all = Filter::default();
        let shown =
            if task_filters::asks_for_blocked(set) { tasks.list(&all) } else { tasks.on_board(&all, clock.now) };
        shown
            .into_iter()
            .filter(|task| cancelled || task.status != Status::Cancelled)
            .filter(|task| filter::matches(set, &FIELDS, &facts.item(task), clock))
            .collect()
    }

    /// The tasks matching the current filters and search.
    fn shown_tasks(&self, cx: &App) -> Vec<Task> {
        let facts = self.task_facts(cx);
        let query = self.section_query(Rail::Tasks);
        self.filtered(&self.task_filters(), &facts, &Clock::system())
            .into_iter()
            .filter(|task| query.is_empty() || Self::task_matches_search(task, &query))
            .cloned()
            .collect()
    }

    fn filter_menu_data(&self, cx: &App) -> MenuData {
        let facts = self.task_facts(cx);
        let all = Filter::default();
        let candidates = self.tasks.tasks().on_board(&all, now());
        let items: Vec<_> = candidates.iter().map(|task| facts.item(task)).collect();
        let known = Known {
            bots: self.bots.iter().map(|bot| (bot.id.as_str(), bot.name.as_str())).collect(),
            agents: self.agents.iter().map(|agent| agent.kind).collect(),
            repos: self.workspace.repos(),
            named_projects: self.tasks.projects(),
        };
        MenuData {
            fields: FIELDS.to_vec(),
            choices: task_filters::choices(&known, &facts, &items),
            set: self.view_edits(),
            pin: true,
        }
    }

    /// Changes the filters; saving them as a view makes a new tab of the view's filters and what
    /// was changed in them, and shows it.
    fn edit_filters(&mut self, edit: &Edit, cx: &mut Context<Self>) {
        if *edit == Edit::Pin {
            let edits = self.view_edits();
            if edits.is_empty() {
                return;
            }
            let view = self.active_view();
            let name = task_filters::pin_name(&edits, &self.filter_menu_data(cx).choices);
            let name = if name.is_empty() { "New view".to_owned() } else { name };
            self.board.edits.remove(&view.id);
            quick::pin(&mut self.board.quick, &default_views(), name.clone(), view.filters.and(&edits), view.layout);
            self.set_scope(Scope::Tasks);
            super::notifications::toast(
                gpui_component::notification::Notification::success(format!("Saved the view {name}")),
                cx,
            );
        } else {
            edit.apply(self.view_edits_mut());
        }
        cx.notify();
    }

    /// Changes the views; choosing one shows it.
    pub(super) fn edit_quick(&mut self, edit: &QuickEdit, cx: &mut Context<Self>) {
        match edit {
            QuickEdit::Apply(_) => self.set_scope(Scope::Tasks),
            QuickEdit::Remove(id) => {
                if self.quick_items().iter().any(|view| view.id == *id && quick::is_pinned(&view.id)) {
                    self.board.edits.remove(id);
                    super::notifications::toast(
                        gpui_component::notification::Notification::success("Deleted the view"),
                        cx,
                    );
                }
            }
            QuickEdit::SetLayout(..) | QuickEdit::Rename(..) => {}
        }
        quick::edit(&mut self.board.quick, &default_views(), KANBAN, edit);
        self.save_settings();
        cx.notify();
    }

    pub(super) fn task_filter_menu(window: &mut Window, cx: &mut Context<Self>) -> Entity<FilterMenu> {
        let source = cx.weak_entity();
        let editor = cx.weak_entity();
        let source: Source = Rc::new(move |cx: &App| source.upgrade().map(|this| this.read(cx).filter_menu_data(cx)));
        let on_edit: OnEdit = Rc::new(move |edit, _, cx| {
            let _ = editor.update(cx, |this, cx| this.edit_filters(&edit, cx));
        });
        cx.new(|cx| FilterMenu::new(TASKS_BOARD, source, on_edit, window, cx))
    }

    /// Opens the board's filter menu, for the F key.
    pub(super) fn open_task_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.scope != Scope::Deleted
            && let Some(menu) = &self.board.filter_menu
        {
            menu.update(cx, |menu, cx| menu.show(window, cx));
        }
    }

    pub(super) fn focus_task_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_page_open().is_some() {
            self.close_task_page(window, cx);
        }
        let search = &self.sidebar_search[&Rail::Tasks];
        search.update(cx, |search, cx| search.focus(window, cx));
    }

    fn render_filter_chips(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let edits = self.view_edits();
        if edits.is_empty() {
            return None;
        }
        let data = self.filter_menu_data(cx);
        let editor = cx.weak_entity();
        let on_edit: OnEdit = Rc::new(move |edit, _, cx| {
            let _ = editor.update(cx, |this, cx| this.edit_filters(&edit, cx));
        });
        chips(TASKS_BOARD, &FIELDS, &edits, &data.choices, &on_edit, cx)
    }

    /// Applies `op` for the user, keeping what went wrong to show.
    pub(super) fn task_op(&mut self, op: Op, cx: &mut Context<Self>) -> Option<ar_tasks::Applied> {
        match self.apply_task(&Role::Operator, op, cx) {
            Ok(applied) => Some(applied),
            Err(err) => {
                super::notifications::toast(gpui_component::notification::Notification::error(err.to_string()), cx);
                None
            }
        }
    }

    /// Opens task `id`'s page; a review opens on its own screen, over its ticket's page.
    pub(super) fn select_task(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        self.close_review(window, cx);
        // A review that was a task is named by the id it had.
        let tasks = self.tasks.tasks();
        if tasks.get_including_deleted(id).is_none()
            && let Some(review) = tasks.review_named(ReviewRef::Task(id)).map(|review| review.id)
        {
            self.show_review(review, window, cx);
            return;
        }
        self.show_rail(Rail::Tasks, cx);
        self.open_task_detail(id, window, cx);
    }

    /// Opens review `name` on its own screen, over its ticket's page (or, for
    /// a review on no ticket, over what's shown).
    pub(super) fn show_review(&mut self, name: impl Into<ReviewRef>, window: &mut Window, cx: &mut Context<Self>) {
        self.close_review(window, cx);
        let Some(review) = self.tasks.tasks().review_named(name.into()) else { return };
        let (id, ticket) = (review.id, review.ticket());
        if let Some(ticket) = ticket {
            self.show_rail(Rail::Tasks, cx);
            self.open_task_detail(ticket, window, cx);
        }
        self.open_review(id, window, cx);
    }

    /// Opens task `id`'s page in the main area.
    pub(super) fn open_task_detail(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().get_including_deleted(id) else { return };
        let deleted = task.deleted;
        let scope = if deleted { Scope::Deleted } else { Scope::Tasks };
        if self.board.scope != scope {
            self.set_scope(scope);
        }
        if self.board.page.selected != Some(id) || (!deleted && self.board.page.comment.is_none()) {
            self.board.page.editing = None;
            self.board.page.subtask = None;
            self.board.picker = None;
            self.board.page.comment = (!deleted).then(|| Self::comment_box(PageHost::Board, id, window, cx));
        }
        self.board.page.select(Some(id));
        self.refresh_hosted(id, cx);
        self.focus_board(window, cx);
        self.save_settings();
        cx.notify();
    }

    fn task_context_menu(
        id: TaskId,
        deleted: bool,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + use<> {
        let view = cx.weak_entity();
        move |menu: PopupMenu, _: &mut Window, cx: &mut Context<PopupMenu>| {
            let view = view.clone();
            let label = if deleted { "Delete forever" } else { "Delete" };
            // Moving to Linear: one entry for the team that's on, or one for each.
            let moves = view
                .read_with(cx, |this, cx| {
                    let task = this.tasks.tasks().get(id).filter(|_| !deleted)?;
                    Some((this.move_to_linear_reason(task, cx), this.linear_teams(cx)))
                })
                .ok()
                .flatten();
            let mut menu = menu;
            if let Some((None, teams)) = moves {
                let several = teams.len() > 1;
                for team in teams {
                    let (view, team_id) = (view.clone(), team.id.clone());
                    let label = if several {
                        format!("Move to Linear · {}…", team.key)
                    } else {
                        "Move to Linear…".to_owned()
                    };
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .icon(crate::ui::assets::host_icon(ar_tasks::Host::Linear).size(IconSize::Sm.px()))
                            .on_click(move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| this.move_to_linear(id, &team_id, cx));
                            }),
                    );
                }
            }
            menu.item(PopupMenuItem::new(label).icon(icon(IconName::Trash, IconSize::Sm)).danger().on_click(
                move |_, window, cx| {
                    // Let the menu dismiss and restore focus before opening the dialog.
                    let view = view.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = view.update(cx, |this, cx| this.confirm_task_delete(id, deleted, window, cx));
                    });
                },
            ))
        }
    }

    /// Fixtures for the headless screenshot script, using the real keyboard paths.
    #[cfg(debug_assertions)]
    pub(super) fn test_task_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(scene) = std::env::var("AR_TEST_TASK_DELETE") else { return };
        let keys = match scene.as_str() {
            "menu" | "list-menu" => "shift-f10",
            "dialog" => "delete",
            "deleted" => {
                self.test_deleted_tasks(cx);
                return;
            }
            _ => return,
        };
        let repo = self.workspace.active().map(Path::to_path_buf);
        let new = |title: &str, parent| NewTask {
            title: title.into(),
            repo: repo.clone(),
            assignee: Assignee::operator(),
            parent,
            ready: true,
            ..NewTask::default()
        };
        let Some(id) =
            self.task_op(Op::Create(new("Review the release checklist", None)), cx).and_then(|op| op.created)
        else {
            return;
        };
        self.task_op(Op::Create(new("Check the migration notes", Some(id))), cx);
        if let Some(repo) = repo {
            let thread = ThreadRef { repo, id: "screenshot-task-thread".into() };
            self.task_op(Op::Attach { id, thread, executing: false }, cx);
        }
        self.board.scope = Scope::Tasks;
        quick::edit(&mut self.board.quick, &default_views(), KANBAN, &QuickEdit::Apply("all".into()));
        if scene == "list-menu" {
            self.set_view_layout(Layout::List);
        }
        self.select_task(id, window, cx);
        let timer = cx.background_executor().timer(std::time::Duration::from_millis(500));
        cx.spawn_in(window, async move |this, cx| {
            timer.await;
            let _ = this.update_in(cx, |_, window, cx| {
                window.defer(cx, move |window, cx| {
                    window.dispatch_keystroke(gpui::Keystroke::parse(keys).expect("screenshot shortcut"), cx);
                });
            });
        })
        .detach();
    }

    /// Fixtures for the filter screenshots (`AR_TEST_TASK_FILTERS`): `menu`
    /// opens the board's filter menu, `submenu` its Assignee submenu searched
    /// for "n", `chips` sets filters on both lists with a quick filter applied.
    #[cfg(debug_assertions)]
    pub(super) fn test_task_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(scene) = std::env::var("AR_TEST_TASK_FILTERS") else { return };
        let repo = self.workspace.active().map(Path::to_path_buf);
        let claude =
            ar_tasks::AgentSpec { kind: ar_agents::AgentKind::Claude, model: Some("opus".into()), effort: None };
        let codex = ar_tasks::AgentSpec { kind: ar_agents::AgentKind::Codex, model: None, effort: None };
        let bot = Assignee::Bot { id: "nightly".into() };
        let fixtures = [
            ("Write the export guide", Assignee::operator(), None, Priority::High, Status::ToDo),
            ("Review the sync rewrite", Assignee::operator(), None, Priority::Urgent, Status::ToDo),
            ("Fix the flaky watcher test", bot.clone(), Some(claude.clone()), Priority::Urgent, Status::InDevelopment),
            ("Port the theme loader", bot.clone(), Some(claude), Priority::Normal, Status::InReview),
            ("Speed up the diff view", bot.clone(), Some(codex), Priority::High, Status::ToDo),
            ("Nightly dependency report", bot.clone(), None, Priority::Low, Status::Done),
            ("Triage new issues", bot, None, Priority::Normal, Status::Backlog),
            ("Plan the 2.0 release", Assignee::Unassigned, None, Priority::Normal, Status::Backlog),
        ];
        for (title, assignee, agent, priority, status) in fixtures {
            let new = NewTask {
                title: title.into(),
                repo: repo.clone(),
                assignee,
                agent,
                priority,
                ready: true,
                ..NewTask::default()
            };
            if let Some(id) = self.task_op(Op::Create(new), cx).and_then(|applied| applied.created) {
                self.task_op(Op::SetStatus { id, status, comment: None }, cx);
            }
        }
        self.show_rail(Rail::Tasks, cx);
        quick::edit(&mut self.board.quick, &default_views(), KANBAN, &QuickEdit::Apply("all".into()));
        self.set_view_layout(Layout::List);
        self.board.page.select(None);
        let mut board = FilterSet::default();
        board.toggle("assignee", "me");
        board.toggle("assignee", "agents");
        board.set("created", Some("7d"));
        board.toggle("status", "done");
        board.negate("status");
        *self.view_edits_mut() = board;
        if scene == "chips" {
            let mut urgent = FilterSet::default();
            urgent.toggle("priority", "urgent");
            // Pinned once: the fixture runs again on each start.
            let pinned = quick::merged(&self.board.quick, &default_views())
                .iter()
                .any(|item| item.name == "Urgent" && item.filters == urgent);
            if !pinned {
                quick::pin(&mut self.board.quick, &default_views(), "Urgent".into(), urgent, Layout::List);
            }
            quick::edit(&mut self.board.quick, &default_views(), KANBAN, &QuickEdit::Apply("waiting".into()));
            return;
        }
        let Some(menu) = self.board.filter_menu.clone() else { return };
        let submenu = scene == "submenu";
        window.defer(cx, move |window, cx| {
            menu.update(cx, |menu, cx| menu.show(window, cx));
            if submenu {
                window.defer(cx, move |window, cx| {
                    menu.update(cx, |menu, cx| menu.open_field("assignee", "n", window, cx));
                });
            }
        });
    }

    /// The Recently deleted view, with a task deleted with its subtasks and
    /// two deleted alone.
    #[cfg(debug_assertions)]
    fn test_deleted_tasks(&mut self, cx: &mut Context<Self>) {
        let repo = self.workspace.active().map(Path::to_path_buf);
        let mut make = |this: &mut Self, title: &str, parent| {
            let new = NewTask { title: title.into(), repo: repo.clone(), parent, ready: true, ..NewTask::default() };
            this.task_op(Op::Create(new), cx).and_then(|applied| applied.created)
        };
        let Some(release) = make(self, "Prepare the 2.0 release", None) else { return };
        let notes = make(self, "Write the release notes", Some(release));
        make(self, "Check the migration guide", notes);
        make(self, "Tag the release", Some(release));
        let duplicate = make(self, "Fix the flaky sync test", None);
        let spike = make(self, "Try a second theme", None);
        for (id, with_subtasks) in [(spike, false), (duplicate, false), (Some(release), true)] {
            if let Some(id) = id {
                self.task_op(Op::Delete { id, with_subtasks }, cx);
            }
        }
        self.show_rail(Rail::Tasks, cx);
        self.show_scope(Scope::Deleted, cx);
    }

    /// Moves a card to another column. Blocking it asks someone first: its
    /// comment box opens with `@` ready.
    pub(super) fn move_task(&mut self, id: TaskId, status: Status, window: &mut Window, cx: &mut Context<Self>) {
        if self.tasks.tasks().get(id).is_some_and(|task| task.status == status) {
            return;
        }
        if status == Status::Blocked {
            self.start_blocking(id, window, cx);
            return;
        }
        self.task_op(Op::SetStatus { id, status, comment: None }, cx);
    }

    fn scope_label(&self) -> &'static str {
        match self.board.scope {
            Scope::Deleted => "Recently deleted",
            Scope::Tasks => "Tickets",
        }
    }

    /// The row above the tickets: a tab for each view, and on the right the filter (marked while
    /// the view's filters were changed), how the view is laid out, and more options.
    fn render_view_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let editor = cx.weak_entity();
        let on: OnQuick = Rc::new(move |edit, _, cx| {
            let _ = editor.update(cx, |this, cx| this.edit_quick(&edit, cx));
        });
        let deleted = self.board.scope == Scope::Deleted;
        let active = self.active_view();
        let tabs: Vec<_> = self
            .quick_items()
            .iter()
            .map(|view| quick::tab("tasks", view, !deleted && view.id == active.id, &on, cx))
            .collect();
        let layout = |id: &'static str, glyph, tip: &'static str, layout, cx: &mut Context<Self>| {
            let view = active.id.clone();
            Button::new(id)
                .icon(icon(glyph, IconSize::Md))
                .ghost()
                .small()
                .tooltip(tip)
                .accessibility_label(tip)
                .selected(active.layout == layout)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.edit_quick(&QuickEdit::SetLayout(view.clone(), layout), cx);
                }))
        };
        let view = cx.weak_entity();
        let edited = !self.view_edits().is_empty();
        h_flex()
            .flex_none()
            .h_11()
            .px_4()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(h_flex().id("view-tabs").flex_1().min_w_0().gap_1p5().overflow_x_scroll().children(tabs))
            .when(!deleted, |row| {
                row.children(self.board.filter_menu.as_ref().map(|menu| {
                    // Linear's mark for a view whose filters were changed.
                    div()
                        .relative()
                        .child(filter_button("filter-tasks", menu, edited, gpui::Anchor::TopRight, cx))
                        .when(edited, |button| {
                            button.child(
                                div()
                                    .id("filter-modified")
                                    .absolute()
                                    .top(px(3.))
                                    .right(px(3.))
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(theme.primary),
                            )
                        })
                }))
                .child(layout("layout-board", IconName::SquareKanban, "Board", Layout::Board, cx))
                .child(layout("layout-list", IconName::List, "List", Layout::List, cx))
            })
            .child(
                Button::new("tasks-more")
                    .icon(icon(IconName::Ellipsis, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip("More options")
                    .accessibility_label("More options")
                    .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
                        let view = view.clone();
                        menu.item(
                            PopupMenuItem::new("Recently deleted").icon(icon(IconName::Trash, IconSize::Sm)).on_click(
                                move |_, _, cx| {
                                    let _ = view.update(cx, |this, cx| this.show_scope(Scope::Deleted, cx));
                                },
                            ),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Search and new task, for the current Tasks view.
    pub(super) fn render_tasks_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .pr_2()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::SquareKanban, IconSize::Md).text_color(theme.muted_foreground))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(SharedString::from(self.scope_label())),
            )
            .child(
                div().w(px(240.)).flex_none().child(
                    Input::new(&self.sidebar_search[&Rail::Tasks])
                        .small()
                        .cleanable(true)
                        .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                ),
            )
            .child(
                Button::new("new-task")
                    .icon(icon(IconName::Plus, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip("New task (N)")
                    .accessibility_label("New task")
                    .on_click(cx.listener(|this, _, window, cx| this.open_new_task(None, window, cx))),
            )
            .into_any_element()
    }

    /// Shows the tasks of `scope`.
    pub(super) fn show_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.set_scope(scope);
        if let Some(menu) = &self.board.filter_menu {
            menu.update(cx, FilterMenu::close);
        }
        cx.notify();
    }

    fn set_scope(&mut self, scope: Scope) {
        self.clear_task_page();
        self.board.scope = scope;
    }

    /// Restores a deleted task, with the subtasks deleted together with it when asked.
    pub(super) fn restore_task(&mut self, id: TaskId, with_subtasks: bool, cx: &mut Context<Self>) {
        self.task_op(Op::Restore { id, with_subtasks }, cx);
        cx.notify();
    }

    /// The deleted tasks, most recent first, each with the subtasks deleted
    /// together with it below it.
    fn render_deleted(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tasks = self.tasks.tasks();
        let deleted = tasks.deleted();
        let query = self.section_query(Rail::Tasks);
        let together: std::collections::BTreeSet<TaskId> =
            deleted.iter().flat_map(|task| tasks.deleted_subtasks(task.id)).collect();
        let mut rows = Vec::new();
        for task in deleted.iter().filter(|task| !together.contains(&task.id)) {
            // Each subtask under its parent, in order.
            let mut stack = vec![(*task, 0)];
            while let Some((task, depth)) = stack.pop() {
                let subtasks = tasks.deleted_subtasks(task.id);
                if query.is_empty() || Self::task_matches_search(task, &query) {
                    let depth = if query.is_empty() { depth } else { 0 };
                    rows.push(Self::render_deleted_row(task, depth, subtasks.len(), cx));
                }
                let mut children: Vec<_> = subtasks
                    .iter()
                    .filter_map(|id| tasks.get_including_deleted(*id))
                    .filter(|child| child.parent == Some(task.id))
                    .collect();
                children.sort_by_key(|child| std::cmp::Reverse(child.id));
                stack.extend(children.into_iter().map(|child| (child, depth + 1)));
            }
        }
        let empty = rows.is_empty();
        div()
            .id("deleted-tasks")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .p_4()
                    .gap_0p5()
                    .text(Text::Sm, cx)
                    .when(empty, |this| {
                        this.child(div().p_3().text_color(theme.muted_foreground).child(if query.is_empty() {
                            "No deleted tasks"
                        } else {
                            "No matching tasks"
                        }))
                    })
                    .children(rows),
            )
            .into_any_element()
    }

    /// A deleted task's row: `depth` under the task it was deleted with, and
    /// how many subtasks were deleted with it.
    fn render_deleted_row(task: &Task, depth: usize, subtasks: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let (glyph, color) = status_icon(task.status, cx);
        #[allow(clippy::cast_precision_loss, reason = "a handful of levels")]
        let indent = px(20. * depth as f32);
        h_flex()
            .id(SharedString::from(format!("deleted-{id}")))
            .px_3()
            .h_9()
            .gap_3()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary.opacity(0.6)))
            .on_click(cx.listener(move |this, _, window, cx| this.open_task_detail(id, window, cx)))
            .child(
                div()
                    .w(px(KEY_WIDTH))
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(ticket_key(task, cx)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .pl(indent)
                    .child(icon(glyph, IconSize::Sm).text_color(color).flex_none())
                    .child(div().min_w_0().truncate().child(SharedString::from(task.title.clone())))
                    .when(task.idle_for_operator(), |this| this.child(idle_mark(cx))),
            )
            .child(
                div()
                    .w(px(120.))
                    .flex_none()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(task.repo.as_deref().map_or_default(path_name))),
            )
            .child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(ar_store::threads::relative_time(now(), task.updated))),
            )
            .child(
                h_flex()
                    .w(px(260.))
                    .flex_none()
                    .justify_end()
                    .gap_1()
                    .when(subtasks > 0, |this| {
                        let label = if subtasks == 1 {
                            "Restore with subtask".to_owned()
                        } else {
                            format!("Restore with {subtasks} subtasks")
                        };
                        this.child(
                            Button::new(SharedString::from(format!("restore-all-{id}")))
                                .label(SharedString::from(label))
                                .ghost()
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.restore_task(id, true, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("restore-{id}")))
                            .label("Restore")
                            .icon(icon(IconName::ArchiveRestore, IconSize::Sm))
                            .ghost()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.restore_task(id, false, cx);
                            })),
                    ),
            )
            .context_menu(Self::task_context_menu(id, true, cx))
            .into_any_element()
    }

    /// The board or the list, with the selected task's detail beside it.
    pub(super) fn render_tasks_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let deleted = self.board.scope == Scope::Deleted;
        let tasks = if deleted { Vec::new() } else { self.shown_tasks(cx) };
        // A task's page, or the new task dialog expanded, takes the board's place.
        let page = self
            .render_new_task_page(cx)
            .or_else(|| self.task_page_open().and_then(|id| self.render_task_page(PageHost::Board, id, window, cx)));
        let chips = if deleted || page.is_some() { None } else { self.render_filter_chips(cx) };
        let tabs = page.is_none().then(|| self.render_view_tabs(cx));
        let selected_is_shown = page.is_none() && tasks.iter().any(|task| self.board.page.selected == Some(task.id));
        let body = match (page, self.view_layout()) {
            // The tasks from before aren't in: say why rather than show none.
            _ if self.tasks.import_problem().is_some() => self.render_tasks_unimported(cx),
            (Some(page), _) => page,
            _ if deleted => self.render_deleted(cx),
            (None, Layout::Board) => self.render_board(&tasks, cx),
            (None, Layout::List) => self.render_list(&tasks, cx),
        };
        h_flex()
            .when_some(self.board.focus.as_ref().filter(|_| !selected_is_shown), gpui::InteractiveElement::track_focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.modifiers != gpui::Modifiers::default()
                    || event.is_held
                    || window.has_focused_input(cx)
                    || window.has_active_dialog(cx)
                    || this.board.new_task.as_ref().is_some_and(|form| form.open)
                {
                    return;
                }
                let key = event.keystroke.key.as_str();
                let handled = match key {
                    "delete" if this.board.scope != Scope::Deleted => this.board.page.selected.is_some_and(|id| {
                        this.confirm_task_delete(id, false, window, cx);
                        true
                    }),
                    "n" if this.board.scope != Scope::Deleted => {
                        this.open_new_task(None, window, cx);
                        true
                    }
                    _ => this.task_page_key(key, window, cx),
                };
                if handled {
                    cx.stop_propagation();
                }
            }))
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .children(tabs)
                    .children(chips.map(|chips| div().px_4().pt_3().child(chips)))
                    .child(body),
            )
            .into_any_element()
    }

    /// Why the tasks from before the data layer aren't shown, and what to do.
    fn render_tasks_unimported(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let reason = self.tasks.import_problem().unwrap_or_default().to_owned();
        let newer = reason.contains("newer");
        let message = if newer {
            format!(
                "Your tasks were written by a newer Agent Hub build ({reason}). Open the newer build, or roll \
                 back with ~/Applications/AgentHub.previous.AppImage only if you know it's older. Tasks can't \
                 change here until then, so nothing collides with them."
            )
        } else {
            format!(
                "Agent Hub couldn't bring in your tasks ({reason}). They're left as they were; tasks can't \
                 change until they're in. Agent Hub tries again when it starts."
            )
        };
        let path = ar_store::settings::tasks_dir().display().to_string();
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .max_w(px(560.))
                    .gap_3()
                    .p_6()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(icon(IconName::TriangleAlert, IconSize::Lg).text_color(theme.warning))
                            .child(div().text(Text::Lg, cx).text_color(theme.foreground).child(if newer {
                                "Your tasks are from a newer Agent Hub"
                            } else {
                                "Your tasks aren't in"
                            })),
                    )
                    .child(div().text(Text::Sm, cx).text_color(theme.foreground).child(SharedString::from(message)))
                    .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(path))),
            )
            .into_any_element()
    }

    fn render_board(&self, tasks: &[Task], cx: &mut Context<Self>) -> AnyElement {
        // Every column; Cancelled follows the board's filters.
        let cancelled = shows_cancelled(&self.task_filters());
        let columns: Vec<AnyElement> = COLUMNS
            .into_iter()
            .filter(|status| *status != Status::Cancelled || cancelled)
            .map(|status| {
                let cards: Vec<&Task> = tasks.iter().filter(|task| task.status == status).collect();
                self.render_column(status, &cards, cx)
            })
            .collect();
        // A row, so the columns' row takes their width rather than the board's
        // (the board scrolls as far as its children reach, not theirs).
        let board = h_flex()
            .id("board")
            .size_full()
            .items_stretch()
            .overflow_x_scroll()
            .track_scroll(&self.board.board_scroll)
            // No bottom padding: the columns run down to the status bar, and
            // their cards keep the space at the end of their scroll instead.
            .child(h_flex().flex_none().items_start().px_4().pt_4().gap_3().children(columns));
        // The scrollbar beside the board rather than in it, where it would scroll away.
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(board)
            .child(
                div().absolute().inset_0().child(Scrollbar::horizontal(&self.board.board_scroll).id("board-scrollbar")),
            )
            .into_any_element()
    }

    fn render_column(&self, status: Status, cards: &[&Task], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (glyph, color) = status_icon(status, cx);
        v_flex()
            .id(SharedString::from(format!("column-{}", status.label())))
            .w(px(COLUMN_WIDTH))
            .flex_none()
            .h_full()
            .gap_2()
            .px_1p5()
            .pt_1p5()
            .rounded(px(CARD_RADIUS + 2.))
            .drag_over::<DraggedTask>(|style, _, _, cx| style.bg(cx.theme().secondary.opacity(0.6)))
            .on_drop(cx.listener(move |this, dragged: &DraggedTask, window, cx| {
                this.move_task(dragged.id, status, window, cx);
            }))
            .child(
                h_flex()
                    .px_1p5()
                    .h_8()
                    .gap_2()
                    .text(Text::Sm, cx)
                    .child(icon(glyph, IconSize::Sm).text_color(color))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(status.label()))
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(cards.len().to_string())),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("add-{}", status.label())))
                            .icon(icon(IconName::Plus, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("New task")
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.open_new_task(Some(status), window, cx)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id(SharedString::from(format!("cards-{}", status.label())))
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    // Scrolls with the cards, so the last one comes fully into view.
                    .pb_4()
                    .overflow_y_scrollbar()
                    .children(cards.iter().map(|task| self.render_card(task, cx))),
            )
            .into_any_element()
    }

    /// Marks an open task whose work is paused, quietly: "Paused" (until
    /// when, if it says), who paused it and why in its tooltip. A usage
    /// limit's pause shows the same way.
    pub(super) fn paused_mark(&self, task: &Task, cx: &App) -> Option<AnyElement> {
        let thread = task.threads.executing.as_ref().filter(|_| task.is_open())?;
        let meta = self.workspace.thread(&thread.repo, &thread.id);
        let pause = self.thread_pause(meta, &thread.id, cx)?;
        let now = now();
        let until = pause.until.filter(|until| *until > now);
        let word = until.map_or_else(
            || SharedString::from("Paused"),
            |until| format!("Paused until {}", crate::usage::clock_time(until, now)).into(),
        );
        let tip = SharedString::from(pause.label());
        Some(
            h_flex()
                .id(SharedString::from(format!("paused-{}", task.id)))
                .flex_none()
                .gap_1()
                .text(Text::Xs, cx)
                .text_color(cx.theme().muted_foreground)
                .child(icon(IconName::CirclePause, IconSize::Sm))
                .child(word)
                .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                .into_any_element(),
        )
    }

    fn blockers_mark(&self, id: TaskId, cx: &App) -> Option<AnyElement> {
        let tasks = self.tasks.tasks();
        let blockers = tasks.open_blockers(id);
        if blockers.is_empty() {
            return None;
        }
        let names: Vec<_> = blockers
            .into_iter()
            .filter_map(|by| tasks.get(by))
            .map(|task| format!("{} · {}", task.id, task.title))
            .collect();
        let tip = SharedString::from(format!("Waits for: {}", names.join(", ")));
        Some(
            div()
                .id("open-blockers")
                .flex_none()
                .child(icon(IconName::OctagonPause, IconSize::Sm).text_color(cx.theme().danger))
                .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                .into_any_element(),
        )
    }

    fn render_card(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let selected = self.board.page.selected == Some(id);
        let (done, total) = self.tasks.tasks().progress(id);
        let running = task
            .threads
            .executing
            .as_ref()
            .and_then(|thread| self.runners.get(&thread.id))
            .is_some_and(|runner| runner.read(cx).is_busy());
        let review = self.tasks.tasks().open_review_of(id).cloned();
        let dragged = DraggedTask { id, title: SharedString::from(task.title.clone()) };
        v_flex()
            .id(SharedString::from(format!("card-{id}")))
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!("{} {}", task.key(), task.title)))
            .when_some(self.board.focus.as_ref().filter(|_| selected), gpui::InteractiveElement::track_focus)
            .gap_1p5()
            .px_3()
            .py_2p5()
            .rounded(px(CARD_RADIUS))
            .border_1()
            .border_color(if selected { theme.ring } else { theme.border })
            .bg(theme.secondary.opacity(0.55))
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary))
            .when(self.hosted_edit_reason(task, cx).is_none(), |card| {
                card.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.select_task(id, window, cx)))
            .text(Text::Sm, cx)
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(SharedString::from(task.title.clone())))
                    .when(running, |this| {
                        this.child(
                            orb(SharedString::from(format!("card-orb-{id}")), OrbState::Working, OrbSize::Small)
                                .tint(theme.primary),
                        )
                    })
                    .when_some(task.agent.as_ref(), |this, spec| {
                        this.child(agent_icon(spec.kind).size(IconSize::Sm.px()))
                    })
                    .children(
                        assignee_mark(&task.handler(), task.repo.as_deref(), cx)
                            .map(|mark| div().flex_none().text_color(theme.muted_foreground).child(mark)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(ticket_key(task, cx))
                    .when_some(review, |this, review| this.child(review_mark(&review, cx)))
                    .when(task.idle_for_operator(), |this| this.child(idle_mark(cx)))
                    .children(self.paused_mark(task, cx))
                    .children(
                        priority_icon(task.priority, cx)
                            .map(|(glyph, color)| icon(glyph, IconSize::Sm).text_color(color)),
                    )
                    .children(self.blockers_mark(id, cx))
                    .children(self.waiting_mark(task, cx))
                    .when(total > 0, |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .child(icon(IconName::ListChecks, IconSize::Sm))
                                .child(SharedString::from(format!("{done}/{total}"))),
                        )
                    })
                    .when(task.handler() != Assignee::Unassigned, |this| {
                        this.child(div().min_w_0().truncate().child(self.assignment_label(task, cx)))
                    })
                    .child(div().flex_1())
                    .children(
                        task.repo.as_deref().map(|repo| div().truncate().child(SharedString::from(path_name(repo)))),
                    ),
            )
            .context_menu(Self::task_context_menu(id, false, cx))
            .into_any_element()
    }

    fn render_list(&self, tasks: &[Task], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let cancelled = shows_cancelled(&self.task_filters());
        let groups: Vec<AnyElement> = COLUMNS
            .into_iter()
            .filter(|status| *status != Status::Cancelled || cancelled)
            .filter_map(|status| {
                let rows: Vec<&Task> = tasks.iter().filter(|task| task.status == status).collect();
                if rows.is_empty() {
                    return None;
                }
                let (glyph, color) = status_icon(status, cx);
                Some(
                    v_flex()
                        .child(
                            h_flex()
                                .px_3()
                                .h_8()
                                .gap_2()
                                .child(icon(glyph, IconSize::Sm).text_color(color))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(status.label()))
                                .child(
                                    div()
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(rows.len().to_string())),
                                ),
                        )
                        .children(rows.into_iter().map(|task| self.render_list_row(task, cx)))
                        .into_any_element(),
                )
            })
            .collect();
        let empty = groups.is_empty();
        div()
            .id("task-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.board.list_scroll)
            .vertical_scrollbar(&self.board.list_scroll)
            .child(
                v_flex()
                    .p_4()
                    .gap_4()
                    .text(Text::Sm, cx)
                    .when(empty, |this| this.child(div().p_3().text_color(theme.muted_foreground).child("No tasks")))
                    .children(groups),
            )
            .into_any_element()
    }

    fn render_list_row(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let selected = self.board.page.selected == Some(id);
        let review = self.tasks.tasks().open_review_of(id).cloned();
        h_flex()
            .id(SharedString::from(format!("row-{id}")))
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!("{} {}", task.key(), task.title)))
            .when_some(self.board.focus.as_ref().filter(|_| selected), gpui::InteractiveElement::track_focus)
            .px_3()
            .h_9()
            .gap_3()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.secondary))
            .hover(|style| style.bg(theme.secondary.opacity(0.6)))
            .on_click(cx.listener(move |this, _, window, cx| this.select_task(id, window, cx)))
            .child(
                div()
                    .w(px(KEY_WIDTH))
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(ticket_key(task, cx)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(div().min_w_0().truncate().child(SharedString::from(task.title.clone())))
                    .when_some(review, |this, review| this.child(review_mark(&review, cx)))
                    .when(task.idle_for_operator(), |this| this.child(idle_mark(cx)))
                    .children(self.paused_mark(task, cx))
                    .children(self.blockers_mark(id, cx))
                    .children(self.waiting_mark(task, cx)),
            )
            .child(
                h_flex()
                    .w(px(180.))
                    .flex_none()
                    .gap_1p5()
                    .text_color(theme.muted_foreground)
                    .children(assignee_mark(&task.handler(), task.repo.as_deref(), cx))
                    .child(div().min_w_0().truncate().child(self.assignment_label(task, cx))),
            )
            .child(
                div()
                    .w(px(120.))
                    .flex_none()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(task.repo.as_deref().map_or_default(path_name))),
            )
            .child(div().w(px(20.)).flex_none().children(
                priority_icon(task.priority, cx).map(|(glyph, color)| icon(glyph, IconSize::Sm).text_color(color)),
            ))
            .child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(ar_store::threads::relative_time(now(), task.updated))),
            )
            .context_menu(Self::task_context_menu(id, false, cx))
            .into_any_element()
    }
}

impl WorkspaceView {
    /// The task `thread` works on: the one it executes, else the first it's attached to;
    /// and how many more it's attached to.
    pub(super) fn thread_task(&self, thread: &ThreadRef) -> Option<(Task, usize)> {
        let tasks = self.tasks.tasks();
        let attached: Vec<Task> = tasks.attached_to(thread).cloned().collect();
        match tasks.executed_by(thread).or_else(|| tasks.planned_by(thread)) {
            Some(task) => Some((task.clone(), attached.iter().filter(|other| other.id != task.id).count())),
            None => attached.first().map(|task| (task.clone(), attached.len() - 1)),
        }
    }

    /// The chip of the task the thread of `runner` works on, for its header:
    /// the task's status and "t42 Title"; a click opens the task.
    pub(super) fn render_task_chip(
        &self,
        runner: &Entity<crate::runner::ThreadRunner>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { repo: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
        };
        let theme = cx.theme().clone();
        let (task, more) = self.thread_task(&thread)?;
        let (glyph, color) = status_icon(task.status, cx);
        let id = task.id;
        Some(
            h_flex()
                .id("task-chip")
                .flex_none()
                .max_w(px(240.))
                .gap_1p5()
                .px_2()
                .h_7()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .cursor_pointer()
                .hover(|style| style.bg(theme.secondary))
                .on_click(cx.listener(move |this, _, window, cx| this.select_task(id, window, cx)))
                .child(icon(glyph, IconSize::Sm).text_color(color))
                .child(div().text(Text::Xs, cx).child(ticket_key(&task, cx)))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.foreground)
                        .child(SharedString::from(task.title.clone())),
                )
                .when(more > 0, |this| {
                    this.child(div().text(Text::Xs, cx).child(SharedString::from(format!("+{more}"))))
                })
                .into_any_element(),
        )
    }
}

/// The width of the key column of a list row: a hosted ticket's mark and key (`WW-9514`) fit.
const KEY_WIDTH: f32 = 76.;

/// Marks a ticket with its open review `review`: the review's state as its
/// icon and its id, which open the review. Only one that waits on the
/// operator stands out; one whose author is at work on requested changes is
/// quiet. The state's words are in the tooltip.
fn review_mark(review: &CodeReview, cx: &mut Context<WorkspaceView>) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let color = if review.awaits_operator() { theme.primary } else { theme.muted_foreground };
    let (glyph, glyph_color) = crate::ui::review::state_icon(review, cx);
    let words = crate::ui::review::state_words(review);
    let key = review.key();
    let review = review.id;
    let label = SharedString::from(format!("Review {key} · {words} · Open the review"));
    h_flex()
        .id(SharedString::from(format!("review-mark-{review}")))
        .role(gpui::Role::Link)
        .aria_label(label.clone())
        .flex_none()
        .gap_1()
        .px_1()
        .rounded_sm()
        .text(Text::Xs, cx)
        .text_color(color)
        .hover(|style| style.bg(color.opacity(0.14)))
        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(label.clone()).build(window, cx))
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.open_review(review, window, cx);
        }))
        .child(icon(glyph, IconSize::Sm).text_color(glyph_color))
        .child(SharedString::from(key))
}

/// Marks a task whose agent stopped without completing it.
pub(super) fn idle_mark(cx: &App) -> impl IntoElement + use<> {
    h_flex()
        .flex_none()
        .gap_1()
        .text(Text::Xs, cx)
        .text_color(cx.theme().warning)
        .child(icon(IconName::CirclePause, IconSize::Sm))
        .child("Agent idle")
}

/// Keeps the comment being written on task `id`, until it's sent or emptied.
pub(super) fn keep_comment(id: TaskId, text: &str) {
    places::store().update(|state| {
        if text.trim().is_empty() {
            state.board_drafts.comments.remove(&id.0);
        } else {
            state.board_drafts.comments.insert(id.0, text.to_owned());
        }
    });
}

impl WorkspaceView {
    /// The host of the page showing ticket `id`: the main area's, else the first beside a chat.
    pub(super) fn host_showing(&self, id: TaskId) -> PageHost {
        if self.board.page.selected == Some(id) {
            return PageHost::Board;
        }
        self.side_pages
            .iter()
            .find(|(_, side)| side.page.selected == Some(id))
            .map_or(PageHost::Board, |(chat, _)| PageHost::Side(*chat))
    }
}
