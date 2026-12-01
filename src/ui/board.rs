//! The Tasks side of the app: the rail's switch between threads and tasks,
//! the task views in the sidebar, and the board (or list) of tasks, with the
//! selected task's detail beside it (`task_detail.rs`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use super::filter::chips::{OnEdit, chips};
use super::filter::menu::{FilterMenu, MenuData, Side, Source, filter_button};
use super::filter::quick::{self, OnQuick, QuickEdit, QuickRow};
use super::filter::{self, Clock, Edit, FilterSet, QuickFilter, QuickFilters};
use super::sidebar::{chevron, matches_query, path_name};
use super::task_filters::{
    self, FIELDS, Facts, Known, ThreadFacts, default_quick_filters, quick_icon, shows_cancelled,
};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::places;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_orbs::{OrbSize, OrbState};
use ar_store::threads::ThreadState;
use ar_store::ui_state::{SidebarGroup, TASKS_BOARD, TASKS_SIDEBAR};
use ar_tasks::query::Filter;
use ar_tasks::{Assignee, NewTask, Op, Priority, Role, Status, Task, TaskId, TaskKind, ThreadRef};
use serde::{Deserialize, Serialize};

/// The board's columns, in order; Cancelled shows only when asked for.
const COLUMNS: [Status; 7] = [
    Status::Backlog,
    Status::ToDo,
    Status::InProgress,
    Status::InReview,
    Status::Blocked,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    #[default]
    Board,
    List,
}

/// The Tasks side's state.
#[derive(Default)]
pub struct Board {
    pub scope: Scope,
    pub layout: Layout,
    /// The filters of the sidebar's task list and of the board, by view
    /// ([`TASKS_SIDEBAR`], [`TASKS_BOARD`]).
    pub filters: BTreeMap<String, FilterSet>,
    /// The Tasks section's quick filters.
    pub quick: QuickFilters,
    /// Each view's filter menu.
    pub menus: HashMap<&'static str, Entity<FilterMenu>>,
    /// The task whose detail is open.
    pub selected: Option<TaskId>,
    /// Focus follows the selection so card and detail shortcuts work after a click.
    focus: Option<FocusHandle>,
    /// A new task being named, in a column.
    pub adding: Option<(Status, Entity<InputState>)>,
    /// The detail's comment box, for the selected task.
    pub comment: Option<Entity<InputState>>,
    /// What went wrong with the last change.
    pub error: Option<String>,
    /// The selected task's title and purpose, while being edited.
    pub editing: Option<Editing>,
    /// Where the board and the list are scrolled to.
    pub board_scroll: gpui::ScrollHandle,
    pub list_scroll: gpui::ScrollHandle,
}

/// A task's title and purpose being edited.
pub struct Editing {
    pub id: TaskId,
    pub title: Entity<InputState>,
    pub purpose: Entity<gpui_component::input::TextareaState>,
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
        Status::InProgress => (IconName::CircleDot, theme.primary),
        Status::InReview => (IconName::Eye, theme.warning),
        Status::Blocked => (IconName::OctagonPause, theme.danger),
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
pub fn assignee_mark(assignee: &Assignee, project: Option<&Path>, cx: &App) -> Option<AnyElement> {
    match assignee {
        Assignee::Unassigned => None,
        Assignee::Operator => {
            Some(crate::ui::avatar::avatar(crate::ui::avatar::operator(project, cx).as_ref(), IconSize::Md, cx))
        }
        Assignee::Bot { .. } => Some(icon(IconName::Bot, IconSize::Sm).into_any_element()),
        Assignee::Agent { kind, .. } => Some(agent_icon(*kind).size(IconSize::Sm.px()).into_any_element()),
    }
}

/// Who a task is for, in words.
pub fn assignee_label(assignee: &Assignee) -> String {
    match assignee {
        Assignee::Unassigned => "Nobody".into(),
        Assignee::Operator => "Me".into(),
        Assignee::Bot { id } => id.clone(),
        Assignee::Agent { kind, model, .. } => {
            model.as_ref().map_or_else(|| kind.name().to_owned(), |model| format!("{} · {model}", kind.name()))
        }
    }
}

impl WorkspaceView {
    /// Whether `thread` needs the user: its agent failed or was cut off.
    fn thread_needs_user(&self, thread: &ThreadRef, cx: &App) -> bool {
        let state = self.runners.get(&thread.id).map_or_else(
            || self.workspace.thread(&thread.project, &thread.id).map(|meta| meta.state),
            |runner| Some(runner.read(cx).state()),
        );
        matches!(state, Some(ThreadState::Failed | ThreadState::Interrupted))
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
        let mut threads = HashMap::new();
        for task in tasks.all() {
            for thread in task.threads.executing.iter().chain(&task.threads.attached) {
                if threads.contains_key(thread) {
                    continue;
                }
                let meta = self.workspace.thread(&thread.project, &thread.id);
                let place =
                    meta.and_then(|meta| meta.branch.clone().or_else(|| meta.workspace.as_deref().map(path_name)));
                let title = meta.map_or_default(|meta| meta.title.clone());
                threads.insert(thread.clone(), ThreadFacts { title, place });
            }
        }
        Facts::new(tasks, waiting, threads)
    }

    /// The Tasks section's quick filters, in order, hidden ones included.
    pub(super) fn quick_items(&self) -> Vec<QuickFilter> {
        quick::merged(&self.board.quick, &default_quick_filters())
    }

    fn active_quick(&self) -> Option<QuickFilter> {
        quick::active(&self.board.quick, &self.quick_items()).cloned()
    }

    /// The filters of `view`, and the quick filter applied.
    pub(super) fn view_filters(&self, view: &str) -> FilterSet {
        let own = self.board.filters.get(view).cloned().unwrap_or_default();
        match self.active_quick() {
            Some(quick) => quick.filters.and(&own),
            None => own,
        }
    }

    /// The tasks on the board that match `set`; cancelled ones only when it asks for them.
    fn filtered<'a>(&'a self, set: &FilterSet, facts: &Facts, clock: &Clock) -> Vec<&'a Task> {
        let cancelled = shows_cancelled(set);
        let tasks = self.tasks.tasks();
        let all = Filter::default();
        let on_board: Vec<TaskId> = tasks.on_board(&all, clock.now).iter().map(|task| task.id).collect();
        on_board
            .into_iter()
            .filter_map(|id| tasks.get(id))
            .filter(|task| cancelled || task.status != Status::Cancelled)
            .filter(|task| filter::matches(set, &FIELDS, &facts.item(task), clock))
            .collect()
    }

    /// The tasks `view` shows.
    fn shown_tasks(&self, view: &str, cx: &App) -> Vec<Task> {
        if self.board.scope == Scope::Deleted {
            return Vec::new();
        }
        let facts = self.task_facts(cx);
        self.filtered(&self.view_filters(view), &facts, &Clock::system()).into_iter().cloned().collect()
    }

    /// What `view`'s filter menu and chips show.
    pub(super) fn filter_menu_data(&self, view: &str, cx: &App) -> MenuData {
        let facts = self.task_facts(cx);
        let all = Filter::default();
        let candidates = self.tasks.tasks().on_board(&all, now());
        let items: Vec<_> = candidates.iter().map(|task| facts.item(task)).collect();
        let known = Known {
            bots: self.bots.iter().map(|bot| (bot.id.as_str(), bot.name.as_str())).collect(),
            agents: self.agents.iter().map(|agent| agent.kind).collect(),
            projects: self.workspace.projects(),
        };
        MenuData {
            fields: FIELDS.to_vec(),
            choices: task_filters::choices(&known, &facts, &items),
            set: self.board.filters.get(view).cloned().unwrap_or_default(),
            pin: true,
        }
    }

    /// Changes `view`'s filters; pinning moves them into a new quick filter.
    pub(super) fn edit_filters(&mut self, view: &str, edit: &Edit, cx: &mut Context<Self>) {
        let set = self.board.filters.get(view).cloned().unwrap_or_default();
        if *edit == Edit::Pin {
            if set.is_empty() {
                return;
            }
            let name = task_filters::pin_name(&set, &self.filter_menu_data(view, cx).choices);
            quick::pin(&mut self.board.quick, &default_quick_filters(), name, set);
            self.board.filters.remove(view);
            self.set_scope(Scope::Tasks);
        } else {
            let mut set = set;
            edit.apply(&mut set);
            if set.is_empty() {
                self.board.filters.remove(view);
            } else {
                self.board.filters.insert(view.to_owned(), set);
            }
        }
        cx.notify();
    }

    /// Changes the quick filters; applying one leaves Recently deleted.
    pub(super) fn edit_quick(&mut self, edit: &QuickEdit, cx: &mut Context<Self>) {
        if matches!(edit, QuickEdit::Apply(_)) && self.board.scope == Scope::Deleted {
            self.set_scope(Scope::Tasks);
            self.board.quick.active = None;
        }
        quick::edit(&mut self.board.quick, &default_quick_filters(), edit);
        cx.notify();
    }

    /// The filter menus of the sidebar's task list and of the board.
    pub(super) fn filter_menus(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> HashMap<&'static str, Entity<FilterMenu>> {
        [(TASKS_SIDEBAR, Side::Right), (TASKS_BOARD, Side::Left)]
            .into_iter()
            .map(|(view, side)| {
                let source = cx.weak_entity();
                let editor = cx.weak_entity();
                let source: Source =
                    Rc::new(move |cx: &App| source.upgrade().map(|this| this.read(cx).filter_menu_data(view, cx)));
                let on_edit: OnEdit = Rc::new(move |edit, _, cx| {
                    let _ = editor.update(cx, |this, cx| this.edit_filters(view, &edit, cx));
                });
                (view, cx.new(|cx| FilterMenu::new(view, side, source, on_edit, window, cx)))
            })
            .collect()
    }

    /// Opens the board's filter menu, for the F key.
    pub(super) fn open_task_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.scope == Scope::Deleted {
            return;
        }
        if let Some(menu) = self.board.menus.get(TASKS_BOARD).cloned() {
            menu.update(cx, |menu, cx| menu.show(window, cx));
        }
    }

    /// `view`'s filter button, which opens its menu.
    pub(super) fn render_filter_button(&self, view: &str, anchor: gpui::Anchor, cx: &App) -> Option<AnyElement> {
        let menu = self.board.menus.get(view)?;
        let filtered = self.board.filters.get(view).is_some_and(|set| !set.is_empty());
        Some(filter_button(&format!("filter-{view}"), menu, filtered, anchor, cx).into_any_element())
    }

    /// `view`'s filters as chips, when it has any.
    fn render_filter_chips(&self, view: &'static str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let set = self.board.filters.get(view).filter(|set| !set.is_empty())?;
        let data = self.filter_menu_data(view, cx);
        let editor = cx.weak_entity();
        let on_edit: OnEdit = Rc::new(move |edit, _, cx| {
            let _ = editor.update(cx, |this, cx| this.edit_filters(view, &edit, cx));
        });
        chips(view, &FIELDS, set, &data.choices, &on_edit, cx)
    }

    /// Applies `op` for the user, keeping what went wrong to show.
    pub(super) fn task_op(&mut self, op: Op, cx: &mut Context<Self>) -> Option<ar_tasks::Applied> {
        match self.apply_task(&Role::Operator, op, cx) {
            Ok(applied) => {
                self.board.error = None;
                Some(applied)
            }
            Err(err) => {
                self.board.error = Some(err.to_string());
                cx.notify();
                None
            }
        }
    }

    /// Opens task `id`'s detail beside the board; a review opens in its
    /// thread instead, on its first item.
    pub(super) fn select_task(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        if self.tasks.tasks().get(id).is_some_and(|task| matches!(task.kind, TaskKind::Review(_))) {
            self.show_rail(Rail::Threads, cx);
            self.open_review(id, crate::ui::settings::open_reviews_on_first_file(), window, cx);
            return;
        }
        self.show_rail(Rail::Tasks, cx);
        self.open_task_detail(id, window, cx);
    }

    pub(super) fn open_task_detail(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        self.board.selected = Some(id);
        self.board.focus.get_or_insert_with(|| cx.focus_handle()).focus(window, cx);
        let comment = cx.new(|cx| InputState::new(window, cx).placeholder("Comment"));
        // The comment being written on the task last time.
        let draft = places::store().read(|state| state.board_drafts.comments.get(&id.0).cloned());
        if let Some(draft) = draft {
            comment.update(cx, |comment, cx| comment.set_value(draft, window, cx));
        }
        cx.subscribe_in(&comment, window, move |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => {
                this.add_comment(window, cx);
                keep_comment(id, "");
            }
            InputEvent::Change => keep_comment(id, &input.read(cx).value()),
            _ => {}
        })
        .detach();
        self.board.comment = Some(comment);
        self.save_settings();
        cx.notify();
    }

    fn task_context_menu(
        &self,
        id: TaskId,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + use<> {
        let view = cx.weak_entity();
        let writable = self.tasks.is_writable();
        move |menu, _, _| {
            let view = view.clone();
            menu.item(
                PopupMenuItem::new("Delete")
                    .icon(icon(IconName::Trash, IconSize::Sm))
                    .danger()
                    .disabled(!writable)
                    .on_click(move |_, window, cx| {
                        // Let the menu dismiss and restore focus before opening the dialog.
                        let view = view.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = view.update(cx, |this, cx| this.confirm_task_delete(id, window, cx));
                        });
                    }),
            )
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
        let project = self.workspace.active().map(Path::to_path_buf);
        let new = |title: &str, parent| NewTask {
            title: title.into(),
            project: project.clone(),
            assignee: Assignee::Operator,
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
        if let Some(project) = project {
            let thread = ThreadRef { project, id: "screenshot-task-thread".into() };
            self.task_op(Op::Attach { id, thread, executing: false }, cx);
        }
        self.board.scope = Scope::Tasks;
        self.board.quick.active = None;
        if scene == "list-menu" {
            self.board.layout = Layout::List;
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
        let project = self.workspace.active().map(Path::to_path_buf);
        let claude = Assignee::Agent { kind: ar_agents::AgentKind::Claude, model: Some("opus".into()), effort: None };
        let codex = Assignee::Agent { kind: ar_agents::AgentKind::Codex, model: None, effort: None };
        let bot = Assignee::Bot { id: "nightly".into() };
        let fixtures = [
            ("Write the export guide", Assignee::Operator, Priority::High, Status::InProgress),
            ("Review the sync rewrite", Assignee::Operator, Priority::Urgent, Status::ToDo),
            ("Fix the flaky watcher test", claude.clone(), Priority::Urgent, Status::InProgress),
            ("Port the theme loader", claude, Priority::Normal, Status::InReview),
            ("Speed up the diff view", codex, Priority::High, Status::ToDo),
            ("Nightly dependency report", bot.clone(), Priority::Low, Status::Done),
            ("Triage new issues", bot, Priority::Normal, Status::Backlog),
            ("Plan the 2.0 release", Assignee::Unassigned, Priority::Normal, Status::Backlog),
        ];
        for (title, assignee, priority, status) in fixtures {
            let new = NewTask {
                title: title.into(),
                project: project.clone(),
                assignee,
                priority,
                ready: true,
                ..NewTask::default()
            };
            if let Some(id) = self.task_op(Op::Create(new), cx).and_then(|applied| applied.created) {
                let comment = (status == Status::Blocked).then(|| "Waiting".to_owned());
                self.task_op(Op::SetStatus { id, status, comment }, cx);
            }
        }
        self.show_rail(Rail::Tasks, cx);
        self.board.layout = Layout::List;
        self.board.selected = None;
        let mut sidebar = FilterSet::default();
        sidebar.toggle("priority", "urgent");
        sidebar.toggle("priority", "high");
        self.board.filters.insert(TASKS_SIDEBAR.to_owned(), sidebar);
        let mut board = FilterSet::default();
        board.toggle("assignee", "me");
        board.toggle("assignee", "agents");
        board.set("created", Some("7d"));
        board.toggle("status", "done");
        board.negate("status");
        self.board.filters.insert(TASKS_BOARD.to_owned(), board);
        if scene == "chips" {
            let mut urgent = FilterSet::default();
            urgent.toggle("priority", "urgent");
            quick::pin(&mut self.board.quick, &default_quick_filters(), "Urgent".into(), urgent);
            quick::edit(&mut self.board.quick, &default_quick_filters(), &QuickEdit::Apply("in_progress".into()));
            return;
        }
        let Some(menu) = self.board.menus.get(TASKS_BOARD).cloned() else { return };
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
        let project = self.workspace.active().map(Path::to_path_buf);
        let mut make = |this: &mut Self, title: &str, parent| {
            let new =
                NewTask { title: title.into(), project: project.clone(), parent, ready: true, ..NewTask::default() };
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

    /// Moves a card to another column.
    fn move_task(&mut self, id: TaskId, status: Status, cx: &mut Context<Self>) {
        if self.tasks.tasks().get(id).is_some_and(|task| task.status == status) {
            return;
        }
        // A task blocked by hand needs its reason; the board gives one.
        let comment = (status == Status::Blocked).then(|| "Blocked from the board".to_owned());
        self.task_op(Op::SetStatus { id, status, comment }, cx);
    }

    /// Opens the box for a new task's title atop `status`'s column.
    pub(super) fn open_adding(&mut self, status: Status, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Title"));
        cx.subscribe_in(&input, window, move |this, typed, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => {
                this.add_task(window, cx);
                keep_new_task(status, "");
            }
            InputEvent::Change => keep_new_task(status, &typed.read(cx).value()),
            InputEvent::Blur
                if this.board.adding.as_ref().is_some_and(|(_, input)| input.read(cx).value().trim().is_empty()) =>
            {
                this.board.adding = None;
                cx.notify();
            }
            _ => {}
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.board.adding = Some((status, input));
        cx.notify();
    }

    /// Makes the task named in the adding box, in its column, and opens it.
    fn add_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((status, input)) = self.board.adding.take() else { return };
        let title = input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            cx.notify();
            return;
        }
        // In the project and for the person the board is filtered on.
        let filters = self.view_filters(TASKS_BOARD);
        let only = |field: &str| {
            filters
                .clause(field)
                .filter(|clause| !clause.negate && clause.values.len() == 1)
                .map(|c| c.values[0].clone())
        };
        let project = only("project")
            .filter(|project| project != "none")
            .map(PathBuf::from)
            .or_else(|| self.workspace.active().map(Path::to_path_buf));
        let mine = only("assignee").as_deref() == Some("me");
        let assignee = if mine { Assignee::Operator } else { Assignee::Unassigned };
        let new = NewTask { title, project, assignee, ready: status != Status::Backlog, ..NewTask::default() };
        let Some(id) = self.task_op(Op::Create(new), cx).and_then(|applied| applied.created) else { return };
        if !matches!(status, Status::Backlog | Status::ToDo) {
            self.move_task(id, status, cx);
        }
        self.select_task(id, window, cx);
    }

    pub(super) fn render_task_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let deleted = self.board.scope == Scope::Deleted;
        let query = self.sidebar_query();
        let mut tasks = self.shown_tasks(TASKS_SIDEBAR, cx);
        tasks.retain(|task| {
            matches_query(
                &query,
                &[
                    &task.title,
                    &task.purpose,
                    &task.id.to_string(),
                    task.status.label(),
                    &assignee_label(&task.assignee),
                    &task.project.as_deref().map_or_else(String::new, path_name),
                ],
            )
        });
        let groups: Vec<_> = COLUMNS
            .into_iter()
            .filter_map(|status| {
                let cards: Vec<_> = tasks.iter().filter(|task| task.status == status).collect();
                if cards.is_empty() {
                    return None;
                }
                let group = SidebarGroup::TaskStatus(status.label().to_owned());
                let open = self.group_open(&group);
                let (glyph, color) = status_icon(status, cx);
                Some(
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .id(status.label())
                                .mx_1()
                                .px_2()
                                .h_8()
                                .gap_2()
                                .rounded_md()
                                .tab_index(0)
                                .cursor_pointer()
                                .hover(|style| style.bg(theme.sidebar_accent))
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&group, cx)))
                                .child(icon(chevron(open), IconSize::Sm).text_color(theme.muted_foreground))
                                .child(icon(glyph, IconSize::Sm).text_color(color))
                                .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(status.label()))
                                .child(
                                    div()
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(cards.len().to_string())),
                                ),
                        )
                        .when(open, |panel| {
                            panel.children(cards.into_iter().map(|task| self.render_sidebar_task(task, cx)))
                        }),
                )
            })
            .collect();
        v_flex()
            .gap_2()
            .children(self.render_filter_chips(TASKS_SIDEBAR, cx).map(|chips| div().px_2().child(chips)))
            .child(self.render_quick_filters(cx))
            .when(groups.is_empty(), |panel| {
                panel.child(div().px_3().py_2().text_color(theme.muted_foreground).child(if deleted {
                    "Restore deleted tasks from the list"
                } else if query.is_empty() {
                    "No tasks in this view"
                } else {
                    "No matching tasks"
                }))
            })
            .children(groups)
            .into_any_element()
    }

    fn render_sidebar_task(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let selected = self.board.selected == Some(id);
        h_flex()
            .id(SharedString::from(format!("sidebar-task-{id}")))
            .mx_1()
            .pl_7()
            .pr_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| this.select_task(id, window, cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(SharedString::from(task.title.clone())))
                    .child(
                        h_flex()
                            .gap_1()
                            .min_w_0()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(div().flex_none().child(SharedString::from(id.to_string())))
                            .children(task.project.as_deref().map(|project| {
                                div().min_w_0().truncate().child(SharedString::from(path_name(project)))
                            })),
                    ),
            )
            .children(assignee_mark(&task.assignee, task.project.as_deref(), cx))
            .context_menu(self.task_context_menu(id, cx))
            .into_any_element()
    }

    fn scope_label(&self) -> String {
        match self.board.scope {
            Scope::Deleted => "Recently deleted".to_owned(),
            Scope::Tasks => self.active_quick().map_or_else(|| "All tasks".to_owned(), |quick| quick.name),
        }
    }

    /// The quick filters above the sidebar's tasks, with Recently deleted last.
    fn render_quick_filters(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let group = SidebarGroup::QuickFilters(Rail::Tasks);
        let open = self.group_open(&group);
        let items = self.quick_items();
        let hidden: Vec<(String, String)> =
            items.iter().filter(|item| item.hidden).map(|item| (item.id.clone(), item.name.clone())).collect();
        let shown: Vec<&QuickFilter> = items.iter().filter(|item| !item.hidden).collect();
        let editor = cx.weak_entity();
        let on: OnQuick = Rc::new(move |edit, _, cx| {
            let _ = editor.update(cx, |this, cx| this.edit_quick(&edit, cx));
        });
        let rows: Vec<AnyElement> = if open {
            let facts = self.task_facts(cx);
            let clock = Clock::system();
            let last = shown.len().saturating_sub(1);
            shown
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let row = QuickRow {
                        id: item.id.clone(),
                        name: item.name.clone(),
                        icon: quick_icon(&item.id),
                        count: self.filtered(&item.filters, &facts, &clock).len(),
                        active: self.board.scope == Scope::Tasks
                            && self.board.quick.active.as_deref() == Some(item.id.as_str()),
                        first: index == 0,
                        last: index == last,
                    };
                    quick::row("tasks", row, &on, cx)
                })
                .collect()
        } else {
            Vec::new()
        };
        let deleted = self.board.scope == Scope::Deleted;
        let deleted_count = self.tasks.tasks().deleted().len();
        let show = on.clone();
        let header = h_flex()
            .id("quick-filters")
            .mx_1()
            .px_2()
            .h_8()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&group, cx)))
            .child(icon(chevron(open), IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child("Quick filters"));
        // Hidden defaults come back from the header's menu.
        let header = if hidden.is_empty() {
            header.into_any_element()
        } else {
            header
                .context_menu(move |menu, _, _| {
                    hidden.iter().fold(menu, |menu, (id, name)| {
                        let (show, id) = (show.clone(), id.clone());
                        menu.item(
                            PopupMenuItem::new(SharedString::from(format!("Show {name}")))
                                .icon(icon(IconName::Eye, IconSize::Sm))
                                .on_click(move |_, window, cx| show(QuickEdit::Show(id.clone()), window, cx)),
                        )
                    })
                })
                .into_any_element()
        };
        v_flex()
            .gap_0p5()
            .child(header)
            .when(open, |panel| {
                panel.children(rows).child(
                    h_flex()
                        .id("quick-deleted")
                        .mx_1()
                        .px_2()
                        .h_7()
                        .gap_2()
                        .rounded_md()
                        .tab_index(0)
                        .cursor_pointer()
                        .when(deleted, |row| row.bg(theme.sidebar_accent))
                        .hover(|style| style.bg(theme.sidebar_accent))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.show_scope(if deleted { Scope::Tasks } else { Scope::Deleted }, cx);
                        }))
                        .child(icon(IconName::Trash, IconSize::Md).text_color(if deleted {
                            theme.primary
                        } else {
                            theme.muted_foreground
                        }))
                        .child(div().flex_1().min_w_0().truncate().child("Recently deleted"))
                        .child(
                            div()
                                .text(Text::Xs, cx)
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(deleted_count.to_string())),
                        ),
                )
            })
            .into_any_element()
    }

    /// The task board and list switch.
    pub(super) fn render_tasks_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let layout = |id, glyph, tip, layout, cx: &mut Context<Self>| {
            Button::new(id)
                .icon(icon(glyph, IconSize::Md))
                .ghost()
                .small()
                .tooltip(tip)
                .selected(self.board.layout == layout)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.board.layout = layout;
                    this.save_settings();
                    cx.notify();
                }))
        };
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
            .when(self.board.scope != Scope::Deleted, |header| {
                header.children(self.render_filter_button(TASKS_BOARD, gpui::Anchor::TopRight, cx))
            })
            .child(layout("layout-board", IconName::SquareKanban, "Board", Layout::Board, cx))
            .child(layout("layout-list", IconName::List, "List", Layout::List, cx))
            .into_any_element()
    }

    /// Shows the tasks of `scope`.
    pub(super) fn show_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.set_scope(scope);
        for menu in self.board.menus.values() {
            menu.update(cx, FilterMenu::hide);
        }
        cx.notify();
    }

    fn set_scope(&mut self, scope: Scope) {
        if scope == Scope::Deleted {
            self.board.selected = None;
            self.board.editing = None;
            self.board.comment = None;
        }
        self.board.scope = scope;
        self.board.error = None;
    }

    /// Restores a deleted task, with the subtasks deleted together with it when asked.
    fn restore_task(&mut self, id: TaskId, with_subtasks: bool, cx: &mut Context<Self>) {
        if self.task_op(Op::Restore { id, with_subtasks }, cx).is_some() {
            self.board.error = None;
        }
        cx.notify();
    }

    /// The deleted tasks, most recent first, each with the subtasks deleted
    /// together with it below it.
    fn render_deleted(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tasks = self.tasks.tasks();
        let deleted = tasks.deleted();
        let together: std::collections::BTreeSet<TaskId> =
            deleted.iter().flat_map(|task| tasks.deleted_subtasks(task.id)).collect();
        let mut rows = Vec::new();
        for task in deleted.iter().filter(|task| !together.contains(&task.id)) {
            // Each subtask under its parent, in order.
            let mut stack = vec![(*task, 0)];
            while let Some((task, depth)) = stack.pop() {
                let subtasks = tasks.deleted_subtasks(task.id);
                rows.push(self.render_deleted_row(task, depth, subtasks.len(), cx));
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
                        this.child(div().p_3().text_color(theme.muted_foreground).child("No deleted tasks"))
                    })
                    .children(rows),
            )
            .into_any_element()
    }

    /// A deleted task's row: `depth` under the task it was deleted with, and
    /// how many subtasks were deleted with it.
    fn render_deleted_row(&self, task: &Task, depth: usize, subtasks: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let writable = self.tasks.is_writable();
        let (glyph, color) = status_icon(task.status, cx);
        #[allow(clippy::cast_precision_loss, reason = "a handful of levels")]
        let indent = px(20. * depth as f32);
        h_flex()
            .id(SharedString::from(format!("deleted-{id}")))
            .px_3()
            .h_9()
            .gap_3()
            .rounded_md()
            .hover(|style| style.bg(theme.secondary.opacity(0.6)))
            .child(
                div()
                    .w(px(44.))
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(id.to_string())),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .pl(indent)
                    .child(icon(glyph, IconSize::Sm).text_color(color).flex_none())
                    .when(matches!(task.kind, TaskKind::Review(_)), |this| this.child(review_mark(cx)))
                    .child(div().min_w_0().truncate().child(SharedString::from(task.title.clone()))),
            )
            .child(
                div()
                    .w(px(120.))
                    .flex_none()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(task.project.as_deref().map_or_default(path_name))),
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
                                .disabled(!writable)
                                .on_click(cx.listener(move |this, _, _, cx| this.restore_task(id, true, cx))),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("restore-{id}")))
                            .label("Restore")
                            .icon(icon(IconName::ArchiveRestore, IconSize::Sm))
                            .ghost()
                            .small()
                            .disabled(!writable)
                            .on_click(cx.listener(move |this, _, _, cx| this.restore_task(id, false, cx))),
                    ),
            )
            .into_any_element()
    }

    /// The board or the list, with the selected task's detail beside it.
    pub(super) fn render_tasks_main(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let deleted = self.board.scope == Scope::Deleted;
        let tasks = if deleted { Vec::new() } else { self.shown_tasks(TASKS_BOARD, cx) };
        let chips = if deleted { None } else { self.render_filter_chips(TASKS_BOARD, cx) };
        let body = match self.board.layout {
            _ if deleted => self.render_deleted(cx),
            Layout::Board => self.render_board(&tasks, cx),
            Layout::List => self.render_list(&tasks, cx),
        };
        let detail = self.board.selected.filter(|_| !deleted).and_then(|id| self.render_task_detail(id, window, cx));
        let selected_is_shown = tasks.iter().any(|task| self.board.selected == Some(task.id));
        h_flex()
            .when_some(self.board.focus.as_ref().filter(|_| !selected_is_shown), gpui::InteractiveElement::track_focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "delete"
                    && event.keystroke.modifiers == gpui::Modifiers::default()
                    && !event.is_held
                    && !window.has_focused_input(cx)
                    && !window.has_active_dialog(cx)
                    && let Some(id) = this.board.selected
                {
                    cx.stop_propagation();
                    this.confirm_task_delete(id, window, cx);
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
                    .when_some(self.board.error.clone(), |this, error| {
                        this.child(
                            div()
                                .px_4()
                                .pt_3()
                                .text(Text::Sm, cx)
                                .text_color(theme.danger)
                                .child(SharedString::from(error)),
                        )
                    })
                    .when(!self.tasks.is_writable(), |this| {
                        this.child(
                            div()
                                .px_4()
                                .pt_3()
                                .text(Text::Sm, cx)
                                .text_color(theme.muted_foreground)
                                .child("Read only: another Agent Hub has the tasks open"),
                        )
                    })
                    .children(chips.map(|chips| div().px_4().pt_3().child(chips)))
                    .child(body),
            )
            .children(detail)
            .into_any_element()
    }

    fn render_board(&self, tasks: &[Task], cx: &mut Context<Self>) -> AnyElement {
        // The columns the settings show; Cancelled follows the board's filters.
        let cancelled = shows_cancelled(&self.view_filters(TASKS_BOARD));
        let shown = crate::ui::settings::store().read(|settings| settings.tasks.columns.clone());
        let column_shown = |status: Status| match status {
            Status::Backlog => shown.backlog,
            Status::ToDo => shown.to_do,
            Status::InProgress => shown.in_progress,
            Status::InReview => shown.in_review,
            Status::Blocked => shown.blocked,
            Status::Done => shown.done,
            Status::Cancelled => cancelled,
        };
        let columns: Vec<AnyElement> = COLUMNS
            .into_iter()
            .filter(|status| column_shown(*status))
            .map(|status| {
                let cards: Vec<&Task> = tasks.iter().filter(|task| task.status == status).collect();
                self.render_column(status, &cards, cx)
            })
            .collect();
        div()
            .id("board")
            .flex_1()
            .min_h_0()
            .overflow_x_scroll()
            .track_scroll(&self.board.board_scroll)
            .horizontal_scrollbar(&self.board.board_scroll)
            .child(h_flex().items_start().h_full().p_4().gap_3().children(columns))
            .into_any_element()
    }

    fn render_column(&self, status: Status, cards: &[&Task], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (glyph, color) = status_icon(status, cx);
        let adding = self.board.adding.as_ref().filter(|(at, _)| *at == status).map(|(_, input)| input.clone());
        v_flex()
            .id(SharedString::from(format!("column-{}", status.label())))
            .w(px(COLUMN_WIDTH))
            .flex_none()
            .h_full()
            .gap_2()
            .p_1p5()
            .rounded(px(CARD_RADIUS + 2.))
            .drag_over::<DraggedTask>(|style, _, _, cx| style.bg(cx.theme().secondary.opacity(0.6)))
            .on_drop(cx.listener(move |this, dragged: &DraggedTask, _, cx| this.move_task(dragged.id, status, cx)))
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
                            .on_click(cx.listener(move |this, _, window, cx| this.open_adding(status, window, cx))),
                    ),
            )
            .children(adding.map(|input| div().child(Input::new(&input))))
            .child(
                v_flex()
                    .id(SharedString::from(format!("cards-{}", status.label())))
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .overflow_y_scrollbar()
                    .children(cards.iter().map(|task| self.render_card(task, cx))),
            )
            .into_any_element()
    }

    fn render_card(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let selected = self.board.selected == Some(id);
        let (done, total) = self.tasks.tasks().progress(id);
        let running = task
            .threads
            .executing
            .as_ref()
            .and_then(|thread| self.runners.get(&thread.id))
            .is_some_and(|runner| runner.read(cx).is_busy());
        let is_review = matches!(task.kind, TaskKind::Review(_));
        let dragged = DraggedTask { id, title: SharedString::from(task.title.clone()) };
        v_flex()
            .id(SharedString::from(format!("card-{id}")))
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
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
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
                    .children(
                        assignee_mark(&task.assignee, task.project.as_deref(), cx)
                            .map(|mark| div().flex_none().text_color(theme.muted_foreground).child(mark)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(id.to_string()))
                    .when(is_review, |this| this.child(review_mark(cx)))
                    .children(
                        priority_icon(task.priority, cx)
                            .map(|(glyph, color)| icon(glyph, IconSize::Sm).text_color(color)),
                    )
                    .when(!task.blocked_by.is_empty(), |this| {
                        this.child(icon(IconName::OctagonPause, IconSize::Sm).text_color(theme.danger))
                    })
                    .when(total > 0, |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .child(icon(IconName::ListChecks, IconSize::Sm))
                                .child(SharedString::from(format!("{done}/{total}"))),
                        )
                    })
                    .child(div().flex_1())
                    .children(
                        task.project
                            .as_deref()
                            .map(|project| div().truncate().child(SharedString::from(path_name(project)))),
                    ),
            )
            .context_menu(self.task_context_menu(id, cx))
            .into_any_element()
    }

    fn render_list(&self, tasks: &[Task], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let cancelled = shows_cancelled(&self.view_filters(TASKS_BOARD));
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
        let selected = self.board.selected == Some(id);
        h_flex()
            .id(SharedString::from(format!("row-{id}")))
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
                    .w(px(44.))
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(id.to_string())),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .when(matches!(task.kind, TaskKind::Review(_)), |this| this.child(review_mark(cx)))
                    .child(div().min_w_0().truncate().child(SharedString::from(task.title.clone()))),
            )
            .child(
                h_flex()
                    .w(px(180.))
                    .flex_none()
                    .gap_1p5()
                    .text_color(theme.muted_foreground)
                    .children(assignee_mark(&task.assignee, task.project.as_deref(), cx))
                    .child(div().truncate().child(SharedString::from(assignee_label(&task.assignee)))),
            )
            .child(
                div()
                    .w(px(120.))
                    .flex_none()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(task.project.as_deref().map_or_default(path_name))),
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
            .context_menu(self.task_context_menu(id, cx))
            .into_any_element()
    }
}

impl WorkspaceView {
    /// The task `thread` works on: the one it executes, else the first it's attached to;
    /// and how many more it's attached to.
    pub(super) fn thread_task(&self, thread: &ThreadRef) -> Option<(Task, usize)> {
        let tasks = self.tasks.tasks();
        let attached: Vec<Task> = tasks.attached_to(thread).cloned().collect();
        match tasks.executed_by(thread) {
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
            ThreadRef { project: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
        };
        let theme = cx.theme().clone();
        let Some((task, more)) = self.thread_task(&thread) else {
            // A thread with no task can start one, with the thread attached.
            let title = self.workspace.thread(&thread.project, &thread.id).map(|meta| meta.title.clone());
            return title.map(|title| {
                Button::new("new-task-from-thread")
                    .icon(icon(IconName::ListPlus, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip("New task")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.new_task_from_thread(thread.clone(), title.clone(), window, cx);
                    }))
                    .into_any_element()
            });
        };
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
                .child(div().text(Text::Xs, cx).child(SharedString::from(id.to_string())))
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

/// Marks a review task: an eye and the word.
fn review_mark(cx: &App) -> impl IntoElement + use<> {
    h_flex()
        .flex_none()
        .gap_1()
        .text(Text::Xs, cx)
        .text_color(cx.theme().primary)
        .child(icon(IconName::Eye, IconSize::Sm))
        .child("Review")
}

/// Keeps the comment being written on task `id`, until it's sent or emptied.
fn keep_comment(id: TaskId, text: &str) {
    places::store().update(|state| {
        if text.trim().is_empty() {
            state.board_drafts.comments.remove(&id.0);
        } else {
            state.board_drafts.comments.insert(id.0, text.to_owned());
        }
    });
}

/// Keeps the title of the task being added to `status`'s column.
fn keep_new_task(status: Status, text: &str) {
    let column = serde_json::to_value(status).ok().and_then(|value| value.as_str().map(str::to_owned));
    places::store().update(|state| {
        state.board_drafts.new_task =
            column.filter(|_| !text.trim().is_empty()).map(|column| (column, text.to_owned()));
    });
}
