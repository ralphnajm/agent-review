//! A task's page, in the main area as in Linear: its title and description
//! (edited in place), subtasks, threads and activity with a comment box, and
//! a column of its properties, each a chip that opens a picker. The title bar
//! holds the breadcrumb and the properties pane toggle.

use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::input::{Escape, Input, InputEvent, InputState, TextareaState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use jiff::tz::TimeZone;

use super::attachments;
use super::board::{Editing, Rail, Scope, idle_mark, status_icon};
use super::copy_button::CopyFeedback;
use super::hover_card::{self, HoverCardExt as _, Target as Link};
use super::places;
use super::sidebar::path_name;
use super::task_files::{self, Editor};
use super::task_picker::{Field, Target, priority_label, priority_mark};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::assets::{agent_icon, app_mark};
use crate::ui::icons::{IconName, icon};
use crate::ui::resize_handle::{Side, Split, pane_toggle, pane_visible, show_pane, workspace_width};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_store::ui_state::Pane;
use ar_tasks::history::{Change, Entry};
use ar_tasks::{Actor, Assignee, Edit, FileStore, NewTask, Op, Role, Status, Task, TaskId, TaskKind, ThreadRef};

/// The page's text column, at most this wide.
const TEXT_WIDTH: f32 = 760.;

/// A task's id in words, `t42`.
static TASK_ID: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\bt[0-9]+\b").expect("task id regex"));

impl WorkspaceView {
    /// Opens the operator's delete confirmation from any task surface.
    pub(super) fn confirm_task_delete(
        &mut self,
        id: TaskId,
        forever: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tasks = self.tasks.tasks();
        let Some(task) = tasks.get_including_deleted(id).filter(|task| task.deleted == forever) else { return };
        let (heading, title, action) = if forever {
            (format!("Delete {id} for good?").into(), "This can't be undone.".into(), "Delete forever")
        } else {
            (SharedString::from("Delete task?"), SharedString::from(task.title.clone()), "Delete")
        };
        let has_subtasks = !forever && tasks.children(id).any(|task| !task.is_review());
        let include_subtasks = Rc::new(Cell::new(false));
        let error = Rc::new(RefCell::new(None::<SharedString>));
        let view = cx.weak_entity();
        let cancel_focus = cx.focus_handle();
        let first_render = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first_render.replace(false) {
                cancel_focus.focus(window, cx);
            }
            let choice = include_subtasks.clone();
            let confirmed_choice = include_subtasks.clone();
            let error = error.clone();
            let shown_error = error.borrow().clone();
            let view = view.clone();
            let theme = cx.theme();
            dialog
                .title(heading.clone())
                .centered()
                .close_button(false)
                .overlay_closable(false)
                .on_ok(move |_, window, cx| {
                    let result = view.update(cx, |this, cx| {
                        if forever {
                            this.tasks.delete_forever(id)?;
                            this.tasks_followed(cx);
                            Ok(())
                        } else {
                            this.apply_task(
                                &Role::Operator,
                                Op::Delete { id, with_subtasks: confirmed_choice.get() },
                                cx,
                            )
                            .map(|_| ())
                        }
                    });
                    if let Ok(Err(err)) = result {
                        *error.borrow_mut() = Some(err.to_string().into());
                        window.refresh();
                        return false;
                    }
                    true
                })
                .child(
                    v_flex()
                        .gap_3()
                        .text(Text::Sm, cx)
                        .child(
                            div()
                                .id("delete-task-message")
                                .role(gpui::Role::Label)
                                .aria_value(title.clone())
                                .text(Text::Base, cx)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title.clone()),
                        )
                        .when(!forever, |body| {
                            body.child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child("You can restore it from Tasks › Recently deleted."),
                            )
                            .child(div().text_color(theme.muted_foreground).child(
                                "Linked threads are kept and unlinked from deleted tasks. Running threads continue.",
                            ))
                        })
                        .when(has_subtasks, |this| {
                            this.child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        Checkbox::new("include-subtasks")
                                            .label("Delete with subtasks")
                                            .checked(choice.get())
                                            .on_change(move |checked, window, _| {
                                                choice.set(*checked);
                                                window.refresh();
                                            }),
                                    )
                                    .child(div().text_color(theme.muted_foreground).child(if include_subtasks.get() {
                                        "All subtasks will also be deleted."
                                    } else {
                                        "Subtasks will stay on the board as separate tasks."
                                    })),
                            )
                        })
                        .when_some(shown_error, |this, message| {
                            this.child(
                                div()
                                    .id("delete-task-error")
                                    .role(gpui::Role::Alert)
                                    .aria_label(message.clone())
                                    .text_color(theme.danger)
                                    .child(message),
                            )
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("cancel-delete-task")
                                .label("Cancel")
                                .track_focus(&cancel_focus)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(Button::new("confirm-delete-task").label(action).danger().on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                        })),
                )
        });
    }

    /// Whether a task's page fills the main area.
    pub(super) fn task_page_open(&self) -> Option<TaskId> {
        self.board.selected.filter(|id| {
            self.tasks
                .tasks()
                .get_including_deleted(*id)
                .is_some_and(|task| task.deleted == (self.board.scope == Scope::Deleted))
        })
    }

    pub(super) fn clear_task_page(&mut self) {
        self.board.selected = None;
        self.board.editing = None;
        self.board.comment = None;
        self.board.subtask = None;
        self.board.picker = None;
    }

    /// Goes back from a task's page to the board.
    pub(super) fn close_task_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_task_page();
        self.save_settings();
        self.focus_board(window, cx);
        cx.notify();
    }

    /// Gives the keyboard to the Tasks side, for its shortcuts.
    pub(super) fn focus_board(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.board.focus_handle(cx).clone().focus(window, cx);
    }

    /// Turns the task's title into a field, in place.
    pub(super) fn start_editing(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().get(id).cloned() else { return };
        let title = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Task title");
            input.set_value(task.title.clone(), window, cx);
            input
        });
        cx.subscribe_in(&title, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } | InputEvent::Blur => this.save_title(window, cx),
            _ => {}
        })
        .detach();
        title.update(cx, |title, cx| title.focus(window, cx));
        let editing = self.board.editing.get_or_insert_with(|| Editing { id, title: None, purpose: None });
        if editing.id != id {
            *editing = Editing { id, title: None, purpose: None };
        }
        editing.title = Some(title);
        cx.notify();
    }

    /// Turns the task's description into a field, in place.
    pub(super) fn start_editing_purpose(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().get(id).cloned() else { return };
        let dirs = Editor::Purpose(id).dirs(&FileStore::app());
        let purpose = cx.new(|cx| {
            let mut input =
                TextareaState::new(window, cx).auto_grow(4, 30).placeholder("What to do and why, and when it's done");
            input.set_value(attachments::editor_content(&task.purpose, &dirs), window, cx);
            attachments::cursor_to_end(&mut input, window, cx);
            input
        });
        cx.subscribe_in(&purpose, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { secondary: true, .. } | InputEvent::Blur => this.save_purpose(window, cx),
            _ => {}
        })
        .detach();
        purpose.update(cx, |purpose, cx| purpose.focus(window, cx));
        let editing = self.board.editing.get_or_insert_with(|| Editing { id, title: None, purpose: None });
        if editing.id != id {
            *editing = Editing { id, title: None, purpose: None };
        }
        editing.purpose = Some(purpose);
        cx.notify();
    }

    fn save_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.board.editing.as_mut() else { return };
        let (id, Some(input)) = (editing.id, editing.title.take()) else { return };
        let title = input.read(cx).value().trim().to_owned();
        let changed = self.tasks.tasks().get(id).is_some_and(|task| task.title != title);
        if !title.is_empty() && changed {
            let edit = Edit { title: Some(title), ..Edit::default() };
            if self.task_op(Op::Edit { id, edit }, cx).is_none() {
                // Keep what was typed when the change was refused.
                if let Some(editing) = self.board.editing.as_mut() {
                    editing.title = Some(input);
                }
            }
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    fn save_purpose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.board.editing.as_mut() else { return };
        let (id, Some(input)) = (editing.id, editing.purpose.take()) else { return };
        let purpose = input.read(cx).value().trim_end().to_owned();
        let (editor, store) = (Editor::Purpose(id), FileStore::app());
        // The files added to it are kept with the ticket as it's saved.
        let files = editor.staged(&store, &purpose);
        let mut saved = true;
        if self.tasks.tasks().get(id).is_some_and(|task| task.purpose != purpose) {
            let edit = Edit { purpose: Some(purpose), ..Edit::default() };
            saved = self.task_op(Op::Edit { id, edit }, cx).is_some();
        }
        if saved && !files.is_empty() {
            saved = self.task_op(Op::AddFiles { id, files: files.clone(), comment: None }, cx).is_some();
        }
        if saved {
            editor.adopt(&store, id, &files);
        } else if let Some(editing) = self.board.editing.as_mut() {
            editing.purpose = Some(input);
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    /// Drops the title or description being edited, unsaved.
    fn cancel_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editing) = self.board.editing.as_mut() {
            editing.title = None;
            if editing.purpose.take().is_some() {
                Editor::Purpose(editing.id).discard(&FileStore::app());
            }
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    /// The comment box of task `id`, with its unsent draft.
    pub(super) fn comment_box(id: TaskId, window: &mut Window, cx: &mut Context<Self>) -> gpui::Entity<TextareaState> {
        let draft = places::store().read(|state| state.board_drafts.comments.get(&id.0).cloned()).unwrap_or_default();
        let dirs = Editor::Comment(id).dirs(&FileStore::app());
        let comment = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(2, 12).placeholder("Leave a comment…");
            input.set_value(attachments::editor_content(&draft, &dirs), window, cx);
            input
        });
        cx.subscribe_in(&comment, window, move |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { secondary: true, .. } => this.add_comment(window, cx),
            InputEvent::Change => super::board::keep_comment(id, &input.read(cx).value()),
            _ => {}
        })
        .detach();
        comment
    }

    pub(super) fn add_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(input)) = (self.board.selected, self.board.comment.clone()) else { return };
        let text = input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        // The files it shows are kept with the ticket as it's posted.
        let (editor, store) = (Editor::Comment(id), FileStore::app());
        let files = editor.staged(&store, &text);
        let op = if files.is_empty() {
            Op::Comment { id, text }
        } else {
            Op::AddFiles { id, files: files.clone(), comment: Some(text) }
        };
        if self.task_op(op, cx).is_some() {
            editor.adopt(&store, id, &files);
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// Opens the box for a subtask's title under the subtasks.
    fn open_subtask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Subtask title"));
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.add_subtask(window, cx),
            InputEvent::Blur
                if this.board.subtask.as_ref().is_some_and(|input| input.read(cx).value().trim().is_empty()) =>
            {
                this.board.subtask = None;
                cx.notify();
            }
            _ => {}
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.board.subtask = Some(input);
        cx.notify();
    }

    /// Makes the subtask named in its box, and keeps the box for the next.
    fn add_subtask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(parent), Some(input)) = (self.board.selected, self.board.subtask.clone()) else { return };
        let title = input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            return;
        }
        let project = self.tasks.tasks().get(parent).and_then(|task| task.project.clone());
        let new = NewTask { title, project, parent: Some(parent), ready: true, ..NewTask::default() };
        if self.task_op(Op::Create(new), cx).is_some() {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    fn open_task_thread(&mut self, thread: &ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        self.show_rail(Rail::Conversations, cx);
        self.open_thread(&thread.project, &thread.id, window, cx);
    }

    /// The task page's keys open its pickers or go back to the board.
    pub(super) fn task_page_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.task_page_open() else { return false };
        let field = match key {
            "escape" if self.board.picker.is_none() => {
                self.close_task_page(window, cx);
                return true;
            }
            _ if self.board.scope == Scope::Deleted => return false,
            "s" => Field::Status,
            "p" => Field::Priority,
            "a" => Field::Assignee,
            "g" if self.tasks.tasks().get(id).is_some_and(|task| task.kind == TaskKind::Work) => Field::Agent,
            _ => return false,
        };
        show_pane(Pane::TaskProperties);
        self.open_picker(field, Target::Task(id), window, cx);
        true
    }

    /// The title bar on a task's page: its breadcrumb and the properties toggle.
    pub(super) fn render_task_page_header(&self, id: TaskId, cx: &mut Context<Self>) -> Option<AnyElement> {
        let task = self.tasks.tasks().get_including_deleted(id)?;
        let deleted = task.deleted;
        let theme = cx.theme().clone();
        let project = task.project.as_deref().map(path_name);
        Some(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .pl_2()
                .pr_2()
                .gap_2()
                .text(Text::Sm, cx)
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .text_color(theme.muted_foreground)
                        .child(
                            Button::new("task-crumb-tasks")
                                .icon(icon(IconName::SquareKanban, IconSize::Sm))
                                .label(if deleted { "Recently deleted" } else { "Tasks" })
                                .link()
                                .text_color(theme.muted_foreground)
                                .small()
                                .min_h_7()
                                .tooltip("Back to tasks (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| this.close_task_page(window, cx))),
                        )
                        .children(project.map(|project| {
                            h_flex()
                                .gap_1p5()
                                .child(icon(IconName::ChevronRight, IconSize::Sm))
                                .child(SharedString::from(project))
                        }))
                        .child(icon(IconName::ChevronRight, IconSize::Sm))
                        .child(div().text_color(theme.foreground).child(SharedString::from(id.to_string())))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(SharedString::from(task.title.clone())),
                        ),
                )
                .when(deleted, |header| {
                    header
                        .child(
                            Button::new("restore-deleted-task")
                                .label("Restore")
                                .icon(icon(IconName::ArchiveRestore, IconSize::Sm))
                                .small()
                                .ghost()
                                .on_click(cx.listener(move |this, _, _, cx| this.restore_task(id, false, cx))),
                        )
                        .child(
                            Button::new("delete-task-forever")
                                .label("Delete forever")
                                .icon(icon(IconName::Trash, IconSize::Sm))
                                .small()
                                .danger()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_task_delete(id, true, window, cx);
                                })),
                        )
                })
                .when(!deleted, |header| {
                    header.child(pane_toggle(Pane::TaskProperties, Side::Right, "task properties"))
                })
                .into_any_element(),
        )
    }

    /// Merge either the open review's branch or the ticket thread's worktree.
    fn sidebar_merge_action(&mut self, task: &Task, cx: &mut Context<Self>) -> Option<Button> {
        let button = Button::new("merge-review")
            .icon(icon(IconName::GitMerge, IconSize::Sm))
            .label("Merge")
            .outline()
            .small()
            .min_h_7()
            .tooltip("Merge without review");
        if let Some(id) = self.open_review_of(task.id) {
            self.tasks.tasks().get(id)?.review_request()?.merges()?;
            return Some(button.on_click(cx.listener(move |this, _, _, cx| {
                use ar_tasks::model::{ReviewAnswer, Verdict};
                let answer = ReviewAnswer { verdict: Verdict::Merge, comment: None, line_comments: Vec::new() };
                this.answer_review(&crate::reviews::ReviewEvent::Answer { id, answer }, cx);
            })));
        }
        let id = task.id;
        let (thread, _) = self.ticket_merge_request(task, cx)?;
        let unavailable = self.runners.get(&thread.id).is_some_and(|runner| {
            let runner = runner.read(cx);
            runner.is_busy() || runner.is_held()
        });
        Some(button.disabled(unavailable).on_click(cx.listener(move |this, _, _, cx| this.merge_ticket(id, cx))))
    }

    fn ticket_merge_request(&mut self, task: &Task, cx: &mut Context<Self>) -> Option<(ThreadRef, String)> {
        if task.is_review() || task.status == Status::Cancelled || self.tasks.tasks().review_of(task.id).is_some() {
            return None;
        }
        let thread = task.threads.executing.as_ref()?;
        let path = self.thread_folder(thread, cx);
        let folder = self.folder(&path, cx);
        let folder = folder.read(cx);
        if !folder.has_work_to_merge {
            return None;
        }
        let (branch, base) = (folder.info.branch.as_deref()?, folder.info.base_branch.as_deref()?);
        Some((thread.clone(), ar_tasks::sync::merge_ticket_instructions(task.id, branch, base)))
    }

    fn merge_ticket(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().get(id).cloned() else { return };
        let Some((thread, text)) = self.ticket_merge_request(&task, cx) else { return };
        let Some(runner) = self.load_runner(&thread.project, &thread.id, cx) else {
            self.board.error = Some("The thread working on this ticket is unavailable".into());
            cx.notify();
            return;
        };
        let card = self.task_card(id, text.clone());
        runner.update(cx, |runner, cx| {
            if !runner.is_busy() && !runner.is_held() {
                runner.deliver_cards(text, ar_agents::delivery::Origin::Task, vec![card], cx);
            }
        });
    }

    /// Task `id`'s page: its text and activity, and its properties beside them.
    pub(super) fn render_task_page(
        &mut self,
        id: TaskId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let task = self.tasks.tasks().get_including_deleted(id)?.clone();
        if task.deleted {
            return Some(self.render_deleted_task_page(&task, cx));
        }
        let theme = cx.theme().clone();
        let editing = self.board.editing.as_ref().filter(|editing| editing.id == id);
        let title_input = editing.and_then(|editing| editing.title.clone());
        let purpose_input = editing.and_then(|editing| editing.purpose.clone());

        let title = match title_input {
            Some(input) => div().child(Input::new(&input).large()).into_any_element(),
            None => div()
                .id("task-title")
                .text(Text::Xl, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_text()
                .on_click(cx.listener(move |this, _, window, cx| this.start_editing(id, window, cx)))
                .child(SharedString::from(task.title.clone()))
                .into_any_element(),
        };
        let purpose = match purpose_input {
            Some(input) => {
                let editor = Editor::Purpose(id);
                Self::takes_files(v_flex().id("task-purpose-editor").gap_1().rounded_md().border_1(), editor, cx)
                    .border_color(gpui::transparent_black())
                    .child(task_files::textarea(&input))
                    .child(
                        h_flex().gap_2().child(Self::attach_button(editor, "task-purpose-attach", cx)).child(
                            div()
                                .text(Text::Xs, cx)
                                .text_color(theme.muted_foreground)
                                .child("Ctrl+Enter to save, Esc to cancel"),
                        ),
                    )
                    .into_any_element()
            }
            None if task.purpose.trim().is_empty() => div()
                .id("task-purpose")
                .cursor_text()
                .text_color(theme.muted_foreground)
                .on_click(cx.listener(move |this, _, window, cx| this.start_editing_purpose(id, window, cx)))
                .child("Add description…")
                .into_any_element(),
            None => div()
                .id("task-purpose")
                .cursor_text()
                .on_click(cx.listener(move |this, _, window, cx| this.start_editing_purpose(id, window, cx)))
                .child(attachments::task_text(
                    "task-purpose-text",
                    &task.purpose,
                    &task_files::ticket_dir(id),
                    &task.files,
                    cx,
                ))
                .into_any_element(),
        };

        let parent = task.parent.and_then(|parent| self.tasks.tasks().get(parent).cloned());
        let children: Vec<Task> = self.tasks.tasks().children(id).filter(|child| !child.is_review()).cloned().collect();
        let (done, total) = self.tasks.tasks().progress(id);
        let subtasks: Vec<AnyElement> = children.iter().map(|child| self.task_row(child, "sub", cx)).collect();
        let subtask_box = self.board.subtask.as_ref().map(|input| {
            h_flex()
                .gap_2()
                .px_2()
                .child(icon(IconName::Circle, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().flex_1().child(Input::new(input).small()))
        });
        let threads = self.thread_rows(&task, cx);
        let activity = self.render_activity(&task, cx);
        let review = self.review_section(&task, cx);
        let files = self.render_attachments(&task, cx);
        // Without files, Attach files sits beside Add subtask.
        let attach = files.is_none().then(|| Self::attach_files_button(task.id, cx));

        let text = v_flex()
            .w_full()
            .max_w(px(TEXT_WIDTH))
            .mx_auto()
            .px_10()
            .pt_8()
            .pb_12()
            .gap_6()
            .text(Text::Base, cx)
            .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                if this
                    .board
                    .editing
                    .as_ref()
                    .is_some_and(|editing| editing.title.is_some() || editing.purpose.is_some())
                {
                    cx.stop_propagation();
                    this.cancel_editing(window, cx);
                } else if this.board.subtask.take().is_some() {
                    cx.stop_propagation();
                    this.focus_board(window, cx);
                    cx.notify();
                }
            }))
            .children(parent.map(|parent| {
                let other = parent.id;
                h_flex()
                    .id("task-parent")
                    .hover_card(Link::Ticket(other))
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.foreground))
                    .on_click(cx.listener(move |this, _, window, cx| this.select_task(other, window, cx)))
                    .child("Subtask of")
                    .child(SharedString::from(format!("{other} {}", parent.title)))
            }))
            .child(v_flex().gap_3().child(title).when(task.idle, |this| this.child(idle_mark(cx))).child(purpose))
            .children(files)
            .children(review)
            .child(
                v_flex()
                    .gap_1()
                    .text(Text::Sm, cx)
                    .when(total > 0, |this| {
                        this.child(section_heading(format!("Subtasks {done}/{total}"), cx)).children(subtasks)
                    })
                    .children(subtask_box)
                    .when(self.board.subtask.is_none() || attach.is_some(), |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .when(self.board.subtask.is_none(), |row| {
                                    row.child(
                                        Button::new("add-subtask")
                                            .icon(icon(IconName::Plus, IconSize::Sm))
                                            .label("Add subtask")
                                            .ghost()
                                            .small()
                                            .on_click(cx.listener(|this, _, window, cx| this.open_subtask(window, cx))),
                                    )
                                })
                                .children(attach),
                        )
                    }),
            )
            .when_some(task.blocked_reason.clone(), |this, reason| {
                this.child(
                    v_flex()
                        .gap_1()
                        .text(Text::Sm, cx)
                        .child(section_heading("Blocked because".into(), cx))
                        .child(SharedString::from(reason)),
                )
            })
            .when_some(task.outcome.clone().filter(|outcome| !outcome.trim().is_empty()), |this, outcome| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(section_heading("Outcome".into(), cx))
                        .child(TextView::markdown("task-outcome", SharedString::from(outcome))),
                )
            })
            .when(!threads.is_empty(), |this| {
                this.child(
                    v_flex().gap_1().text(Text::Sm, cx).child(section_heading("Threads".into(), cx)).children(threads),
                )
            })
            .child(div().h(px(1.)).bg(theme.border))
            .child(activity);

        let split = Split::panel(Pane::TaskProperties, px(280.), workspace_width(window, cx), window, cx);
        Some(
            h_flex()
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_start()
                .child(div().id("task-page").flex_1().min_w_0().h_full().overflow_y_scrollbar().child(text))
                .when(pane_visible(Pane::TaskProperties), |row| {
                    row.child(
                        self.render_properties(&task, cx)
                            .id("task-properties")
                            .w(split.width)
                            .flex_none()
                            .h_full()
                            .border_l_1()
                            .border_color(theme.border)
                            .overflow_y_scrollbar(),
                    )
                    .child(split.handle(window, cx, None))
                })
                .into_any_element(),
        )
    }

    fn render_deleted_task_page(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("deleted-task-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(TEXT_WIDTH))
                    .mx_auto()
                    .px_10()
                    .pt_8()
                    .pb_12()
                    .gap_6()
                    .text(Text::Base, cx)
                    .child(
                        div()
                            .text(Text::Xl, cx)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(task.title.clone())),
                    )
                    .when(!task.purpose.trim().is_empty(), |page| {
                        page.child(attachments::task_text(
                            "deleted-task-purpose",
                            &task.purpose,
                            &task_files::ticket_dir(task.id),
                            &task.files,
                            cx,
                        ))
                    })
                    .children(self.render_attachments(task, cx))
                    .child(self.render_activity(task, cx)),
            )
            .into_any_element()
    }

    /// The ticket's review, in one row: where it stands, its open threads
    /// and when something last happened to it. The separate reviews it had
    /// before are folded under "Earlier reviews". Completed without a
    /// review, a word to look at its outcome and changes.
    fn review_section(&self, task: &Task, cx: &mut Context<Self>) -> Option<AnyElement> {
        if task.is_review() {
            return None;
        }
        let theme = cx.theme().clone();
        let tasks = self.tasks.tasks();
        let section = v_flex().gap_1().text(Text::Sm, cx);
        let Some(review) = tasks.review_of(task.id) else {
            return (task.status == Status::InReview).then(|| {
                section
                    .child(section_heading("Completed".into(), cx))
                    .child(div().text_color(theme.muted_foreground).child("Review the outcome and changes"))
                    .into_any_element()
            });
        };
        let now = now();
        let mut section = section.child(section_heading("Review".into(), cx)).child(Self::review_row(review, now, cx));
        let earlier = tasks.earlier_reviews_of(task.id);
        if !earlier.is_empty() {
            let ticket = task.id;
            let shown = self.board.earlier_reviews == Some(ticket);
            section = section.child(
                h_flex()
                    .id("earlier-reviews")
                    .gap_1p5()
                    .px_2()
                    .h_8()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(theme.muted_foreground)
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.board.earlier_reviews = (!shown).then_some(ticket);
                        cx.notify();
                    }))
                    .child(icon(if shown { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                    .child(SharedString::from(format!("Earlier reviews · {}", earlier.len()))),
            );
            if shown {
                section = section.children(earlier.into_iter().map(|review| Self::review_row(review, now, cx)));
            }
        }
        Some(section.into_any_element())
    }

    /// A review as a row that opens it. Only one that waits on the operator stands out.
    fn review_row(review: &Task, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = review.id;
        let prominent = review.awaits_reviewer() && review.assignee.is_operator();
        h_flex()
            .id(SharedString::from(format!("review-{id}")))
            .role(gpui::accesskit::Role::Link)
            .aria_label(if prominent { "Open review" } else { "Review" })
            .aria_description(SharedString::from(format!("{id} {}", review.title)))
            .hover_card(Link::Review(id))
            .gap_2()
            .px_2()
            .rounded_md()
            .cursor_pointer()
            .when(prominent, |this| {
                this.py_2()
                    .border_1()
                    .border_color(theme.primary.opacity(0.5))
                    .bg(theme.primary.opacity(0.08))
                    .hover(|style| style.bg(theme.primary.opacity(0.14)))
            })
            .when(!prominent, |this| this.h_8().hover(|style| style.bg(theme.secondary)))
            .on_click(cx.listener(move |this, _, window, cx| this.open_review(id, window, cx)))
            .child(icon(IconName::Eye, IconSize::Sm).text_color(if prominent {
                theme.primary
            } else {
                theme.muted_foreground
            }))
            .child(
                div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(id.to_string())),
            )
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(review.title.clone())))
            .child(
                div()
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(crate::ui::review::facts(review, now))),
            )
            .child(crate::ui::review::status_chip(review, cx))
            .when(prominent, |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .text_color(theme.primary)
                        .child("Open review")
                        .child(icon(IconName::ArrowRight, IconSize::Sm)),
                )
            })
            .into_any_element()
    }

    /// A task as a row that opens it.
    fn task_row(&self, task: &Task, prefix: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (glyph, color) = status_icon(task.status, cx);
        let other = task.id;
        h_flex()
            .id(SharedString::from(format!("{prefix}-{other}")))
            .hover_card(if task.is_review() { Link::Review(other) } else { Link::Ticket(other) })
            .gap_2()
            .px_2()
            .h_8()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary))
            .on_click(cx.listener(move |this, _, window, cx| this.select_task(other, window, cx)))
            .child(icon(glyph, IconSize::Sm).text_color(color))
            .child(
                div()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(other.to_string())),
            )
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(task.title.clone())))
            .child(self.assignee_avatar(&task.assignee, IconSize::Md, cx))
            .into_any_element()
    }

    fn thread_rows(&self, task: &Task, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let threads: Vec<(ThreadRef, bool)> = task
            .threads
            .executing
            .iter()
            .map(|thread| (thread.clone(), true))
            .chain(task.threads.attached.iter().map(|thread| (thread.clone(), false)))
            .collect();
        threads
            .into_iter()
            .enumerate()
            .map(|(index, (thread, executing))| {
                let meta = self.workspace.thread(&thread.project, &thread.id);
                let title = meta.map_or_else(|| "New thread".to_owned(), |meta| meta.title.clone());
                let mark = meta.map_or_else(
                    || {
                        icon(IconName::MessagesSquare, IconSize::Sm)
                            .text_color(theme.muted_foreground)
                            .into_any_element()
                    },
                    |meta| agent_icon(meta.agent).size(IconSize::Sm.px()).into_any_element(),
                );
                let opened = thread.clone();
                h_flex()
                    .id(("task-thread", index))
                    .hover_card(Link::Thread(thread.clone()))
                    .gap_2()
                    .px_2()
                    .h_8()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(cx.listener(move |this, _, window, cx| this.open_task_thread(&opened, window, cx)))
                    .child(mark)
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(title)))
                    .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(if executing {
                        "working on it"
                    } else {
                        "attached"
                    }))
                    .into_any_element()
            })
            .collect()
    }

    /// Who did something, as a mark: your avatar, the agent's logo, a bot or the app.
    fn actor_avatar(&self, actor: &Actor, cx: &App) -> AnyElement {
        let theme = cx.theme();
        match actor {
            Actor::Operator => self.operator_face(IconSize::Md, cx),
            Actor::Agent { thread } => self.workspace.thread(&thread.project, &thread.id).map_or_else(
                || icon(IconName::Bot, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
                |meta| agent_icon(meta.agent).size(IconSize::Md.px()).into_any_element(),
            ),
            Actor::Bot { .. } => {
                icon(IconName::Bot, IconSize::Md).text_color(theme.muted_foreground).into_any_element()
            }
            Actor::App => app_mark().size(IconSize::Md.px()).text_color(theme.muted_foreground).into_any_element(),
        }
    }

    /// Who did something, in words.
    pub(super) fn actor_name(&self, actor: &Actor) -> String {
        match actor {
            Actor::Operator => "You".into(),
            Actor::Bot { id } => self.bot_name(id),
            Actor::Agent { thread } => self
                .workspace
                .thread(&thread.project, &thread.id)
                .map_or_else(|| "The agent".to_owned(), |meta| meta.agent.name().to_owned()),
            Actor::App => "Agent Hub".into(),
        }
    }

    /// The task's history in words and its comments, oldest first, then the comment box.
    fn render_activity(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let history = self.tasks.history(task.id);
        let entries: Vec<AnyElement> =
            history.iter().enumerate().map(|(index, entry)| self.render_entry(task, index, entry, cx)).collect();
        let comment = self.board.comment.clone();
        let editor = Editor::Comment(task.id);
        v_flex()
            .gap_3()
            .text(Text::Sm, cx)
            .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child("Activity"))
            .child(v_flex().gap_3().children(entries))
            .children(comment.map(|comment| {
                Self::takes_files(v_flex().id("comment-box"), editor, cx)
                    .mt_2()
                    .p_3()
                    .gap_2()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.55))
                    .child(task_files::textarea(&comment).appearance(false))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Self::attach_button(editor, "comment-attach", cx))
                            .child(div().flex_1())
                            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child("Ctrl+Enter"))
                            .child(
                                Button::new("send-comment")
                                    .icon(icon(IconName::ArrowUp, IconSize::Sm))
                                    .primary()
                                    .small()
                                    .tooltip("Comment")
                                    .on_click(cx.listener(|this, _, window, cx| this.add_comment(window, cx))),
                            ),
                    )
            }))
            .into_any_element()
    }

    fn render_entry(&self, task: &Task, index: usize, entry: &Entry, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let name = self.actor_name(&entry.actor);
        let time = relative_time(now(), entry.at);
        let avatar = self.actor_avatar(&entry.actor, cx);
        match &entry.change {
            Change::Comment { text } => v_flex()
                .gap_2()
                .p_3()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.55))
                .child(
                    h_flex()
                        .gap_2()
                        .child(avatar)
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
                        .child(
                            div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(time)),
                        ),
                )
                .child(attachments::task_text(
                    &format!("task-comment-{index}"),
                    text,
                    &task_files::ticket_dir(task.id),
                    &task.files,
                    cx,
                ))
                .into_any_element(),
            change => h_flex()
                .gap_2()
                .px_3()
                .text_color(theme.muted_foreground)
                .child(avatar)
                .child(div().text_color(theme.foreground).child(SharedString::from(name)))
                .child(div().min_w_0().truncate().child(self.linked_ids(index, self.describe_change(change, cx), cx)))
                .child(div().text(Text::Xs, cx).child(SharedString::from(format!("· {time}"))))
                .into_any_element(),
        }
    }

    /// `text` with the ids of the tasks there are made links to them.
    fn linked_ids(&self, index: usize, text: String, cx: &App) -> gpui::InteractiveText {
        let tasks = self.tasks.tasks();
        let links = TASK_ID
            .find_iter(&text)
            .filter_map(|found| {
                let task = tasks.get(found.as_str().parse().ok()?)?;
                let target = if task.is_review() { Link::Review(task.id) } else { Link::Ticket(task.id) };
                Some((found.range(), target))
            })
            .collect();
        hover_card::linked_text(("task-history", index), text, links, cx)
    }

    /// What a history entry did, in words, naming who it was assigned to.
    fn describe_change(&self, change: &Change, cx: &App) -> String {
        if let Change::Set { field: ar_tasks::history::Field::Agent, to, .. } = change
            && let Ok(spec) = serde_json::from_value::<ar_tasks::AgentSpec>(to.clone())
        {
            return format!("set the agent to {}", self.agent_spec_name(&spec, cx));
        }
        if let Change::Set { field: ar_tasks::history::Field::Assignee, to, .. } = change
            && let Ok(assignee) = serde_json::from_value::<Assignee>(to.clone())
        {
            return match assignee {
                Assignee::Unassigned => "removed the assignee".into(),
                Assignee::Person { .. } if assignee.is_operator() => "assigned it to you".into(),
                assignee => format!("assigned it to {}", self.assignee_name(&assignee)),
            };
        }
        if let Change::Watching { watch, party: Some(party) } = change {
            let name = if party.is_operator() { "you".to_owned() } else { self.party_name(party) };
            return if *watch { format!("added {name} as a watcher") } else { format!("removed {name} as a watcher") };
        }
        describe(change)
    }

    /// A quiet line under the agent of a task with a kind of work, saying
    /// what runs it: `Sol · medium (small fix)`, or that it's picked at start.
    fn routing_line(&self, task: &Task, cx: &App) -> Option<AnyElement> {
        let kind = task.work.filter(|_| task.kind == TaskKind::Work)?;
        let picked = task.agent.as_ref().map(|spec| {
            let model = spec.model.as_deref().map(|id| {
                let models = self.catalog_models(spec.kind, cx);
                ar_routing::short_name(ar_routing::runs(id, &models))
                    .map_or_else(|| self.model_name(spec.kind, id, cx), str::to_owned)
            });
            let model = model.unwrap_or_else(|| spec.kind.name().to_owned());
            std::iter::once(model).chain(spec.effort.clone()).collect::<Vec<_>>().join(" · ")
        });
        let text = format!("{} ({})", picked.as_deref().unwrap_or("Picked when it starts"), kind.label());
        Some(
            div()
                .id("routing-line")
                .role(gpui::accesskit::Role::Status)
                .aria_label(text.clone())
                .pl_8()
                .pr_3()
                .pb_1()
                .truncate()
                .text(Text::Xs, cx)
                .text_color(cx.theme().muted_foreground)
                .child(text)
                .into_any_element(),
        )
    }

    /// Who watches `task`, as a row of overlapping faces (the first four).
    fn watcher_stack(&self, task: &Task, cx: &App) -> AnyElement {
        let ring = cx.theme().background;
        h_flex()
            .flex_none()
            .children(task.watchers.iter().take(4).enumerate().map(|(at, party)| {
                div()
                    .when(at > 0, |face| face.ml(px(-3.)))
                    .rounded_full()
                    .border_1()
                    .border_color(ring)
                    .child(self.party_face(party, IconSize::Md, cx))
            }))
            .into_any_element()
    }

    /// The column of the task's properties.
    fn render_properties(&mut self, task: &Task, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme().clone();
        let id = task.id;
        let target = Target::Task(id);
        let (status_glyph, status_color) = status_icon(task.status, cx);
        let (priority_glyph, priority_color) = priority_mark(task.priority, cx);
        let chip = |this: &Self, field, mark: AnyElement, label: String, muted: bool, cx: &mut Context<Self>| {
            let content = Self::chip_content(mark, label, muted, cx);
            this.property_chip(field, target, content, true, cx)
        };
        let status = chip(
            self,
            Field::Status,
            icon(status_glyph, IconSize::Md).text_color(status_color).into_any_element(),
            task.status.label().to_owned(),
            false,
            cx,
        );
        let priority = chip(
            self,
            Field::Priority,
            icon(priority_glyph, IconSize::Md).text_color(priority_color).into_any_element(),
            priority_label(task.priority).to_owned(),
            false,
            cx,
        );
        let assignee = chip(
            self,
            Field::Assignee,
            self.assignee_avatar(&task.assignee, IconSize::Md, cx),
            self.assignee_name(&task.assignee),
            task.assignee == Assignee::Unassigned,
            cx,
        );
        let agent = chip(
            self,
            Field::Agent,
            Self::agent_avatar(task.agent.as_ref(), IconSize::Md, cx),
            task.agent.as_ref().map_or_else(|| "No agent".to_owned(), |spec| self.agent_spec_name(spec, cx)),
            task.agent.is_none(),
            cx,
        );
        let watching = (task.kind == TaskKind::Work).then(|| {
            let (mark, label) = if task.watchers.is_empty() {
                let mark = icon(IconName::Eye, IconSize::Md).text_color(theme.muted_foreground).into_any_element();
                (mark, "No watchers".to_owned())
            } else {
                let names: Vec<String> = task.watchers.iter().map(|party| self.party_name(party)).collect();
                (self.watcher_stack(task, cx), names.join(", "))
            };
            chip(self, Field::Watchers, mark, label, task.watchers.is_empty(), cx)
        });
        let project = chip(
            self,
            Field::Project,
            icon(IconName::Folder, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
            task.project.as_deref().map_or_else(|| "No project".to_owned(), path_name),
            task.project.is_none(),
            cx,
        );
        let blockers: Vec<Task> =
            task.blocked_by.iter().filter_map(|by| self.tasks.tasks().get(*by).cloned()).collect();
        let blocking: Vec<Task> =
            self.tasks.tasks().all().filter(|other| other.blocked_by.contains(&id)).cloned().collect();
        let blocker_rows: Vec<AnyElement> = blockers.iter().map(|other| self.task_row(other, "blocker", cx)).collect();
        let blocking_rows: Vec<AnyElement> =
            blocking.iter().map(|other| self.task_row(other, "blocking", cx)).collect();
        let add_blocker = chip(
            self,
            Field::BlockedBy,
            icon(IconName::OctagonPause, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
            "Blocked by…".to_owned(),
            true,
            cx,
        );
        let add_blocking = chip(
            self,
            Field::Blocking,
            icon(IconName::CircleSlash, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
            "Blocking…".to_owned(),
            true,
            cx,
        );
        let zone = TimeZone::system();
        let date = |at: i64| {
            jiff::Timestamp::from_second(at).ok().map_or_default(|at| {
                let ago = relative_time(now(), at.as_second());
                let ago = if ago == "now" { ago } else { format!("{ago} ago") };
                format!("{} · {ago}", at.to_zoned_datetime(zone.clone()).strftime("%b %-d, %Y"))
            })
        };
        let detail = |label: &'static str, value: AnyElement| {
            h_flex()
                .gap_2()
                .min_h_8()
                .px_3()
                .child(div().w(px(76.)).flex_none().text_color(theme.muted_foreground).child(label))
                .child(div().flex_1().min_w_0().child(value))
        };
        v_flex()
            .px_3()
            .py_6()
            .gap_6()
            .text(Text::Sm, cx)
            .child(
                v_flex()
                    .gap_0p5()
                    .child(property_heading("Properties", cx))
                    .child(status)
                    .child(priority)
                    .child(assignee)
                    .when(task.kind == TaskKind::Work, |this| this.child(agent))
                    .children(self.routing_line(task, cx))
                    .child(project)
                    .children(
                        watching.map(|watching| {
                            v_flex().gap_0p5().child(property_subheading("Watching", cx)).child(watching)
                        }),
                    ),
            )
            .child(
                v_flex()
                    .gap_0p5()
                    .child(property_heading("Relations", cx))
                    .when(!blocker_rows.is_empty(), |this| {
                        this.child(property_subheading("Blocked by", cx)).children(blocker_rows)
                    })
                    .child(add_blocker)
                    .when(!blocking_rows.is_empty(), |this| {
                        this.child(property_subheading("Blocking", cx)).children(blocking_rows)
                    })
                    .child(add_blocking),
            )
            .children(self.sidebar_merge_action(task, cx).map(|merge| {
                v_flex().gap_0p5().child(property_heading("Code", cx)).child(h_flex().px_3().child(merge))
            }))
            .child(
                v_flex()
                    .gap_0p5()
                    .child(property_heading("Details", cx))
                    .child(detail(
                        "Created by",
                        h_flex()
                            .gap_2()
                            .child(self.actor_avatar(&task.created_by, cx))
                            .child(div().truncate().child(SharedString::from(self.actor_name(&task.created_by))))
                            .into_any_element(),
                    ))
                    .child(detail("Created", div().child(SharedString::from(date(task.created))).into_any_element()))
                    .child(detail("Updated", div().child(SharedString::from(date(task.updated))).into_any_element()))
                    .child(detail(
                        "Id",
                        h_flex()
                            .gap_1p5()
                            .child(SharedString::from(id.to_string()))
                            .child(CopyFeedback::ticket_button(&self.ticket_copy, "task-details-copy", id, cx))
                            .into_any_element(),
                    )),
            )
            .child(
                h_flex().mt_auto().px_1().child(
                    Button::new("delete-task")
                        .label("Delete task")
                        .small()
                        .min_h_7()
                        .custom(
                            ButtonCustomVariant::new(cx)
                                .foreground(theme.muted_foreground)
                                .hover_foreground(theme.danger),
                        )
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.confirm_task_delete(id, false, window, cx)),
                        ),
                ),
            )
    }
}

impl WorkspaceView {
    /// A test hook for screenshots (debug builds): `AR_TEST_TASK_PAGE=page`
    /// opens a task's page with subtasks, blockers and comments; `assignee`
    /// opens its assignee picker too; `new` opens the new task dialog.
    #[cfg(debug_assertions)]
    pub(super) fn test_task_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(scene) = std::env::var("AR_TEST_TASK_PAGE") else { return };
        let project = self.workspace.active().map(std::path::Path::to_path_buf);
        let agent = self.agents.first().map_or(ar_agents::AgentKind::Claude, |agent| agent.kind);
        let mut make = |this: &mut Self, title: &str, purpose: &str, assignee: Assignee, worker, parent| {
            let new = NewTask {
                title: title.into(),
                purpose: purpose.into(),
                project: project.clone(),
                assignee,
                agent: worker,
                parent,
                ready: true,
                ..NewTask::default()
            };
            this.task_op(Op::Create(new), cx).and_then(|applied| applied.created)
        };
        let Some(schema) = make(self, "Agree on the export schema", "", Assignee::operator(), None, None) else {
            return;
        };
        let Some(id) = make(
            self,
            "Export the board as CSV",
            "Teams paste the board into spreadsheets by hand. Add **Export** to the board's menu that writes \
             the tasks shown, with their status, assignee and project, as CSV.\n\n- One row per task, \
             subtasks after their parent\n- Dates in ISO 8601\n\nDone when the file opens in a spreadsheet \
             with the same tasks as the board.",
            Assignee::operator(),
            Some(ar_tasks::AgentSpec { kind: agent, model: None, effort: Some("high".into()) }),
            None,
        ) else {
            return;
        };
        make(
            self,
            "Write the CSV writer",
            "",
            Assignee::operator(),
            Some(ar_tasks::AgentSpec { kind: agent, model: None, effort: None }),
            Some(id),
        );
        make(self, "Add Export to the board's menu", "", Assignee::operator(), None, Some(id));
        let docs = make(self, "Document the export", "", Assignee::Unassigned, None, None);
        self.task_op(Op::Block { id, by: schema }, cx);
        if let Some(docs) = docs {
            self.task_op(Op::Block { id: docs, by: id }, cx);
        }
        let edit = Edit { priority: Some(ar_tasks::Priority::High), ..Edit::default() };
        self.task_op(Op::Edit { id, edit }, cx);
        self.task_op(Op::Comment { id, text: "Keep the columns in the board's order.".into() }, cx);
        self.show_rail(Rail::Tasks, cx);
        if scene == "new" {
            self.open_new_task(None, window, cx);
            if let Some(form) = &mut self.board.new_task {
                form.title.update(cx, |input, cx| input.set_value("Import tasks from a CSV file", window, cx));
                form.props.assignee = Assignee::operator();
            }
            return;
        }
        self.select_task(id, window, cx);
        if scene == "assignee" {
            let timer = cx.background_executor().timer(std::time::Duration::from_millis(500));
            cx.spawn_in(window, async move |this, cx| {
                timer.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.open_picker(Field::Assignee, Target::Task(id), window, cx);
                });
            })
            .detach();
        }
    }
}

pub(super) fn section_heading(title: String, cx: &App) -> impl IntoElement + use<> {
    div()
        .px_2()
        .pb_1()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().foreground)
        .child(SharedString::from(title))
}

fn property_heading(title: &'static str, cx: &App) -> impl IntoElement + use<> {
    div().px_3().pb_1().text_color(cx.theme().muted_foreground).child(title)
}

fn property_subheading(title: &'static str, cx: &App) -> impl IntoElement + use<> {
    div().px_3().pt_1().text(Text::Xs, cx).text_color(cx.theme().muted_foreground).child(title)
}

/// What a history entry did, in words.
pub fn describe(change: &Change) -> String {
    use ar_tasks::history::Field;
    use serde_json::Value;
    match change {
        Change::Created => "created the task".into(),
        Change::Deleted => "deleted it".into(),
        Change::Restored => "restored it".into(),
        Change::Set { field, from, to } => match (field, to) {
            (Field::Title, Value::String(title)) if title.len() < 60 => format!("renamed it to {title}"),
            (Field::Title, _) => "renamed it".into(),
            (Field::Purpose, _) => "changed the description".into(),
            (Field::Project, Value::String(project)) => {
                format!("moved it to {}", path_name(std::path::Path::new(project)))
            }
            (Field::Project, _) => "removed the project".into(),
            (Field::Priority, Value::String(priority)) => format!("set the priority to {priority}"),
            (Field::Priority, _) => "changed the priority".into(),
            (Field::Parent, Value::String(parent)) => format!("made it a subtask of {parent}"),
            (Field::Parent, _) => "made it a task of its own".into(),
            (Field::BlockedBy, _) => {
                let ids = |value: &Value| -> Vec<String> {
                    value
                        .as_array()
                        .map_or_default(|ids| ids.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                };
                let (before, after) = (ids(from), ids(to));
                let added: Vec<_> = after.iter().filter(|id| !before.contains(id)).cloned().collect();
                let removed: Vec<_> = before.iter().filter(|id| !after.contains(id)).cloned().collect();
                match (added.is_empty(), removed.is_empty()) {
                    (false, true) => format!("marked it blocked by {}", added.join(", ")),
                    (true, false) => format!("removed the blocker {}", removed.join(", ")),
                    _ => "changed its blockers".into(),
                }
            }
            (Field::Agent, Value::Null) => "removed the agent".into(),
            (Field::Agent, _) => "changed the agent".into(),
            (Field::Review, _) => "changed who it goes to when finished".into(),
            (Field::StartWhenUnblocked, _) => "changed when it starts".into(),
            (Field::Outcome, _) => "recorded the outcome".into(),
            (Field::BlockedReason, _) => "said why it's blocked".into(),
            (Field::WorkKind, Value::String(kind)) => match ar_routing::WorkKind::parse(kind) {
                Some(kind) => format!("set the kind to {}", kind.label()),
                None => "changed the kind".into(),
            },
            (Field::WorkKind, _) => "removed the kind".into(),
            (Field::Assignee, Value::Object(map)) => match map.get("type").and_then(Value::as_str) {
                Some("operator") => "assigned it to you".into(),
                Some("person") if map.get("id").and_then(Value::as_str) == Some(ar_tasks::OPERATOR) => {
                    "assigned it to you".into()
                }
                Some("person") => {
                    format!("assigned it to {}", map.get("id").and_then(Value::as_str).unwrap_or("someone"))
                }
                Some("agent") => {
                    format!("assigned it to {}", map.get("kind").and_then(Value::as_str).unwrap_or("an agent"))
                }
                Some("bot") => format!("assigned it to {}", map.get("id").and_then(Value::as_str).unwrap_or("a bot")),
                _ => "removed the assignee".into(),
            },
            (Field::Assignee, _) => "changed the assignee".into(),
        },
        Change::Status { to, .. } => format!("moved it to {}", to.label()),
        Change::Comment { .. } => "commented".into(),
        Change::Watching { watch: true, party: None } => "started watching it".into(),
        Change::Watching { watch: false, party: None } => "stopped watching it".into(),
        Change::Watching { watch: true, party: Some(_) } => "added a watcher".into(),
        Change::Watching { watch: false, party: Some(_) } => "removed a watcher".into(),
        Change::Linked { executing: true, .. } => "gave it a thread".into(),
        Change::Linked { .. } => "attached a thread".into(),
        Change::Unlinked { .. } => "detached a thread".into(),
        Change::Started { .. } => "started it".into(),
        Change::Answered { .. } => "answered the review".into(),
        Change::ReviewUpdated => "updated the review".into(),
        Change::ThreadComment { new: true, .. } => "started a thread".into(),
        Change::ThreadComment { .. } => "replied in a thread".into(),
        Change::ThreadResolved { resolved: true, .. } => "resolved a thread".into(),
        Change::ThreadResolved { .. } => "reopened a thread".into(),
        Change::ReviewMerged { commit } => format!("merged it as {}", commit.get(..7).unwrap_or(commit)),
        Change::FileAdded { name, .. } => format!("attached {name}"),
        Change::FileRemoved { name, .. } => format!("removed the attachment {name}"),
        Change::Continued { with, reason: Some(reason) } => format!("continued with {with}: {reason}"),
        Change::Continued { with, reason: None } => format!("continued with {with}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_reads_as_words() {
        assert_eq!(
            describe(&Change::Status { from: Status::ToDo, to: Status::InDevelopment, cause: None }),
            "moved it to In development"
        );
        let assigned = Change::Set {
            field: ar_tasks::history::Field::Assignee,
            from: serde_json::Value::Null,
            to: serde_json::json!({"type": "agent", "kind": "claude"}),
        };
        assert_eq!(describe(&assigned), "assigned it to claude");
        let blocked = Change::Set {
            field: ar_tasks::history::Field::BlockedBy,
            from: serde_json::json!([]),
            to: serde_json::json!(["t1"]),
        };
        assert_eq!(describe(&blocked), "marked it blocked by t1");
        assert_eq!(describe(&Change::Created), "created the task");
        assert_eq!(describe(&Change::ThreadComment { thread: 2, new: false }), "replied in a thread");
        assert_eq!(describe(&Change::ReviewMerged { commit: "6072c50aa11".into() }), "merged it as 6072c50");
    }
}
