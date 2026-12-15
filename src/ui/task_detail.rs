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
use super::board::{Editing, PageHost, Rail, Scope, idle_mark, status_icon};
use super::copy_button::CopyFeedback;
use super::hover_card::{self, HoverCardExt as _, Target as Link};
use super::mentions::PickerBox;
use super::places;
use super::sidebar::path_name;
use super::task_files::{self, Editor};
use super::task_picker::{Field, Target, mark_slot, priority_label, priority_mark};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::assets::{agent_icon, app_mark, host_icon};
use crate::ui::icons::{IconName, icon};
use crate::ui::resize_handle::{Side, Split, pane_toggle, pane_visible, show_pane, workspace_width};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_store::ui_state::Pane;
use ar_tasks::data::HistoryEntry;
use ar_tasks::history::Change;
use ar_tasks::hosted::linear_edits::{LinearEditAction, can_edit_comment};
use ar_tasks::{
    Actor, Assignee, CodeReview, Edit, FileStore, NewTask, Op, ReviewRef, Role, Status, Task, TaskId, ThreadRef,
};

/// The page's text column, at most this wide.
const TEXT_WIDTH: f32 = 760.;

/// A ticket's id in words, `AH-42` (or `t42`, as before keys).
static TASK_ID: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\b(?:AH-|t)[0-9]+\b").expect("task id regex"));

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
        let has_subtasks = !forever && tasks.children(id).next().is_some();
        // A ticket in Linear is archived there too, and restoring it unarchives it.
        let archived_on = task.remote.as_ref().filter(|_| !forever).map(|remote| remote.host.label());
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
                            body.child(div().text_color(theme.muted_foreground).child(match archived_on {
                                Some(host) => format!(
                                    "It will also be archived in {host}. You can restore it from Tasks › \
                                         Recently deleted, which unarchives it."
                                ),
                                None => "You can restore it from Tasks › Recently deleted.".to_owned(),
                            }))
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
        self.board.page.selected.filter(|id| {
            self.tasks
                .tasks()
                .get_including_deleted(*id)
                .is_some_and(|task| task.deleted == (self.board.scope == Scope::Deleted))
        })
    }

    pub(super) fn clear_task_page(&mut self) {
        self.board.page.select(None);
        self.board.page.editing = None;
        self.board.page.comment = None;
        self.board.page.subtask = None;
        self.board.picker = None;
        self.board.page.mention_picker = None;
        self.board.page.blocking = None;
    }

    /// Opens ticket `id` where the page at `host` is: its own page in the main area, or beside
    /// the chat the page is beside. Done after the click that asked, as it's the page's own handler.
    pub(super) fn open_ticket_at(&mut self, host: PageHost, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let PageHost::Side(chat) = host else {
            self.select_task(id, window, cx);
            return;
        };
        let Some(chat) = self.side_pages.get(&chat).and_then(|side| side.chat.upgrade()) else { return };
        window.defer(cx, move |window, cx| super::chat::ChatView::open_ticket(&chat, id, window, cx));
    }

    /// Opens review `id` where the page at `host` is: its own page, or beside the chat.
    pub(super) fn open_review_at(
        &mut self,
        host: PageHost,
        id: ar_tasks::ReviewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PageHost::Side(chat) = host else {
            self.open_review(id, window, cx);
            return;
        };
        let Some(chat) = self.side_pages.get(&chat).and_then(|side| side.chat.upgrade()) else { return };
        window.defer(cx, move |window, cx| super::chat::ChatView::open_review(&chat, id, window, cx));
    }

    /// Opens ticket `id`'s page beside `chat`: its state, kept apart from the main area's page.
    /// Whether it's there to open.
    pub(super) fn open_side_ticket(
        &mut self,
        chat: &gpui::Entity<super::chat::ChatView>,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(deleted) = self.tasks.tasks().get_including_deleted(id).map(|task| task.deleted) else {
            return false;
        };
        let host = PageHost::Side(chat.entity_id());
        let fresh = self
            .side_pages
            .get(&chat.entity_id())
            .is_none_or(|side| side.page.selected != Some(id) || (!deleted && side.page.comment.is_none()));
        let comment = (fresh && !deleted).then(|| Self::comment_box(host, id, window, cx));
        let side = self.side_pages.entry(chat.entity_id()).or_insert_with(|| super::board::SidePage {
            chat: chat.downgrade(),
            page: super::board::TaskPage::default(),
        });
        if fresh {
            side.page = super::board::TaskPage { comment, ..super::board::TaskPage::default() };
        }
        side.page.select(Some(id));
        self.refresh_hosted(id, cx);
        cx.notify();
        true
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
    pub(super) fn start_editing(&mut self, host: PageHost, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().get(id).cloned() else { return };
        if self.hosted_edit_reason(&task, cx).is_some() {
            return;
        }
        let title = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Task title");
            input.set_value(task.title.clone(), window, cx);
            input
        });
        cx.subscribe_in(&title, window, move |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } | InputEvent::Blur => this.save_title(host, window, cx),
            _ => {}
        })
        .detach();
        title.update(cx, |title, cx| title.focus(window, cx));
        let editing = self.page_mut(host).editing.get_or_insert_with(|| Editing { id, title: None, purpose: None });
        if editing.id != id {
            *editing = Editing { id, title: None, purpose: None };
        }
        editing.title = Some(title);
        cx.notify();
    }

    /// Turns the task's description into a field, in place.
    pub(super) fn start_editing_purpose(
        &mut self,
        host: PageHost,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.tasks.tasks().get(id).cloned() else { return };
        if self.hosted_edit_reason(&task, cx).is_some() {
            return;
        }
        let dirs = Editor::Purpose(id).dirs(&FileStore::app());
        let purpose = cx.new(|cx| {
            let mut input =
                TextareaState::new(window, cx).auto_grow(4, 30).placeholder("What to do and why, and when it's done");
            input.set_value(attachments::editor_content(&task.purpose, &dirs), window, cx);
            attachments::cursor_to_end(&mut input, window, cx);
            input
        });
        cx.subscribe_in(&purpose, window, move |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { secondary: true, .. } | InputEvent::Blur => this.save_purpose(host, window, cx),
            InputEvent::Change => this.update_mention_picker(host, PickerBox::Purpose, input, cx),
            _ => {}
        })
        .detach();
        purpose.update(cx, |purpose, cx| purpose.focus(window, cx));
        let editing = self.page_mut(host).editing.get_or_insert_with(|| Editing { id, title: None, purpose: None });
        if editing.id != id {
            *editing = Editing { id, title: None, purpose: None };
        }
        editing.purpose = Some(purpose);
        cx.notify();
    }

    fn save_title(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.page_mut(host).editing.as_mut() else { return };
        let (id, Some(input)) = (editing.id, editing.title.take()) else { return };
        let title = input.read(cx).value().trim().to_owned();
        let changed = self.tasks.tasks().get(id).is_some_and(|task| task.title != title);
        if !title.is_empty() && changed {
            let edit = Edit { title: Some(title), ..Edit::default() };
            if self.task_op(Op::Edit { id, edit }, cx).is_none() {
                // Keep what was typed when the change was refused.
                if let Some(editing) = self.page_mut(host).editing.as_mut() {
                    editing.title = Some(input);
                }
            }
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    fn save_purpose(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.page_mut(host).editing.as_mut() else { return };
        let (id, Some(input)) = (editing.id, editing.purpose.take()) else { return };
        self.close_mention_picker(host, PickerBox::Purpose, cx);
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
        } else if let Some(editing) = self.page_mut(host).editing.as_mut() {
            editing.purpose = Some(input);
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    /// Drops the title or description being edited, unsaved.
    fn cancel_editing(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editing) = self.page_mut(host).editing.as_mut() {
            editing.title = None;
            if editing.purpose.take().is_some() {
                Editor::Purpose(editing.id).discard(&FileStore::app());
            }
        }
        self.close_mention_picker(host, PickerBox::Purpose, cx);
        self.focus_board(window, cx);
        cx.notify();
    }

    /// The comment box of task `id`, with its unsent draft.
    pub(super) fn comment_box(
        host: PageHost,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<TextareaState> {
        let draft = places::store().read(|state| state.board_drafts.comments.get(&id.0).cloned()).unwrap_or_default();
        let dirs = Editor::Comment(id).dirs(&FileStore::app());
        let comment = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(2, 12).placeholder("Leave a comment…");
            input.set_value(attachments::editor_content(&draft, &dirs), window, cx);
            input
        });
        cx.subscribe_in(&comment, window, move |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { secondary: true, .. } => this.add_comment(host, window, cx),
            InputEvent::Change => {
                super::board::keep_comment(id, &input.read(cx).value());
                this.update_mention_picker(host, PickerBox::Comment, input, cx);
            }
            _ => {}
        })
        .detach();
        comment
    }

    pub(super) fn add_comment(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(input)) = (self.page(host).selected, self.page(host).comment.clone()) else { return };
        if self.tasks.tasks().get(id).is_some_and(|task| self.hosted_edit_reason(task, cx).is_some()) {
            return;
        }
        // Names typed without the picker count as mentions too.
        let text = ar_tasks::mentions::resolve(input.read(cx).value().trim(), &self.mentionable());
        let blocking = self.page(host).blocking == Some(id);
        if text.is_empty() && !blocking {
            return;
        }
        // The files it shows are kept with the ticket as it's posted.
        let (editor, store) = (Editor::Comment(id), FileStore::app());
        let files = editor.staged(&store, &text);
        let posted = if blocking {
            // The comment is what it asks; the files it shows are kept after.
            let blocked = self.task_op(Op::SetStatus { id, status: Status::Blocked, comment: Some(text) }, cx);
            blocked.is_some()
                && (files.is_empty()
                    || self.task_op(Op::AddFiles { id, files: files.clone(), comment: None }, cx).is_some())
        } else if files.is_empty() {
            self.task_op(Op::Comment { id, text }, cx).is_some()
        } else {
            self.task_op(Op::AddFiles { id, files: files.clone(), comment: Some(text) }, cx).is_some()
        };
        if posted {
            self.page_mut(host).blocking = None;
            self.page_mut(host).mention_picker = None;
            editor.adopt(&store, id, &files);
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// Opens the box for a subtask's title under the subtasks.
    fn open_subtask(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        if self.page(host).selected.and_then(|id| self.tasks.tasks().get(id)).is_some_and(|task| task.remote.is_some())
        {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Subtask title"));
        cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.add_subtask(host, window, cx),
            InputEvent::Blur
                if this.page(host).subtask.as_ref().is_some_and(|input| input.read(cx).value().trim().is_empty()) =>
            {
                this.page_mut(host).subtask = None;
                cx.notify();
            }
            _ => {}
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.page_mut(host).subtask = Some(input);
        cx.notify();
    }

    /// Makes the subtask named in its box, and keeps the box for the next.
    fn add_subtask(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(parent), Some(input)) = (self.page(host).selected, self.page(host).subtask.clone()) else { return };
        let title = input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            return;
        }
        let repo = self.tasks.tasks().get(parent).and_then(|task| task.repo.clone());
        let new = NewTask { title, repo, parent: Some(parent), ready: true, ..NewTask::default() };
        if self.task_op(Op::Create(new), cx).is_some() {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    fn open_task_thread(&mut self, thread: &ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        self.show_rail(Rail::Conversations, cx);
        self.open_thread(&thread.repo, &thread.id, window, cx);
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
            "g" => Field::Agent,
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
                                .accessibility_label(if deleted { "Back to Recently deleted" } else { "Back to tasks" })
                                .tooltip("Back to tasks (Esc)")
                                .on_click(cx.listener(move |this, _, window, cx| this.close_task_page(window, cx))),
                        )
                        .child(icon(IconName::ChevronRight, IconSize::Sm))
                        .child(match &task.remote {
                            Some(remote) => crate::ui::host_mark::host_chip("task-host".into(), remote, &task.key())
                                .into_any_element(),
                            None => div()
                                .text_color(theme.foreground)
                                .child(SharedString::from(task.key()))
                                .into_any_element(),
                        })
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

    /// Task `id`'s page: its text and activity, and its properties beside them.
    pub(super) fn render_task_page(
        &mut self,
        host: PageHost,
        id: TaskId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let task = self.tasks.tasks().get_including_deleted(id)?.clone();
        if task.deleted {
            return Some(self.render_deleted_task_page(host, &task, cx));
        }
        let theme = cx.theme().clone();
        let editing = self.page(host).editing.as_ref().filter(|editing| editing.id == id);
        let title_input = editing.and_then(|editing| editing.title.clone());
        let purpose_input = editing.and_then(|editing| editing.purpose.clone());

        let read_only = self.hosted_edit_reason(&task, cx);
        let title = match title_input {
            Some(input) => div().child(Input::new(&input).large()).into_any_element(),
            None => div()
                .id("task-title")
                .role(gpui::Role::Button)
                .aria_label("Edit title")
                .text(Text::Xl, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_text()
                .on_click(cx.listener(move |this, _, window, cx| this.start_editing(host, id, window, cx)))
                .child(SharedString::from(task.title.clone()))
                .when_some(read_only.clone(), |el, why| {
                    el.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(why.clone()).build(window, cx))
                })
                .into_any_element(),
        };
        let purpose = match purpose_input {
            Some(input) => {
                let editor = Editor::Purpose(id);
                let purpose_editor =
                    Self::takes_files(v_flex().id("task-purpose-editor").gap_1().rounded_md().border_1(), editor, cx);
                Self::takes_picker_keys(host, purpose_editor, cx)
                    .border_color(gpui::transparent_black())
                    .child(task_files::textarea(&input))
                    .children(self.render_mention_picker(host, PickerBox::Purpose, cx))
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
                .on_click(cx.listener(move |this, _, window, cx| this.start_editing_purpose(host, id, window, cx)))
                .child("Add description…")
                .when_some(read_only.clone(), |el, why| {
                    el.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(why.clone()).build(window, cx))
                })
                .into_any_element(),
            None => div()
                .id("task-purpose")
                .cursor_text()
                .on_click(cx.listener(move |this, _, window, cx| this.start_editing_purpose(host, id, window, cx)))
                .child(attachments::task_text(
                    "task-purpose-text",
                    &task.purpose,
                    &task_files::ticket_dir(id),
                    &task.files,
                    cx,
                ))
                .when_some(read_only.clone(), |el, why| {
                    el.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(why.clone()).build(window, cx))
                })
                .into_any_element(),
        };

        let parent = task.parent.and_then(|parent| self.tasks.tasks().get(parent).cloned());
        let children: Vec<Task> = self.tasks.tasks().children(id).cloned().collect();
        let (done, total) = self.tasks.tasks().progress(id);
        let subtasks: Vec<AnyElement> =
            children.iter().map(|child| self.task_row(host, child, "sub", None, cx)).collect();
        let subtask_box = self.page(host).subtask.as_ref().map(|input| {
            h_flex()
                .gap_2()
                .px_2()
                .child(icon(IconName::Circle, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().flex_1().child(Input::new(input).small()))
        });
        let threads = self.thread_rows(&task, cx);
        let activity = self.render_activity(host, &task, cx);
        let review = self.review_section(host, &task, cx);
        let files = self.render_attachments(&task, cx);
        // Without files, Attach files sits beside Add subtask.
        let attach = files.is_none().then(|| Self::attach_files_button(task.id, cx));
        let new_plan = self.new_plan_button(task.id, cx);

        let text = v_flex()
            .w_full()
            .max_w(px(TEXT_WIDTH))
            .mx_auto()
            .px_10()
            .pt_8()
            .pb_12()
            .gap_6()
            .text(Text::Base, cx)
            .capture_action(cx.listener(move |this, _: &Escape, window, cx| {
                // An open picker takes it first, in the box it's under.
                if this.page(host).mention_picker.is_some() {
                    return;
                }
                if this
                    .page(host)
                    .editing
                    .as_ref()
                    .is_some_and(|editing| editing.title.is_some() || editing.purpose.is_some())
                {
                    cx.stop_propagation();
                    this.cancel_editing(host, window, cx);
                } else if this.page_mut(host).comment_edit.take().is_some()
                    || this.page_mut(host).subtask.take().is_some()
                {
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
                    .on_click(cx.listener(move |this, _, window, cx| this.open_ticket_at(host, other, window, cx)))
                    .child("Subtask of")
                    .child(SharedString::from(format!("{other} {}", parent.title)))
            }))
            .child(
                v_flex()
                    .gap_3()
                    .child(title)
                    .when(task.idle_for_operator(), |this| this.child(idle_mark(cx)))
                    .children(self.paused_mark(&task, cx))
                    .children(self.limit_offer(&task, cx))
                    .children(self.waiting_mark(&task, cx))
                    .children(review)
                    .child(purpose),
            )
            .children(files)
            .children(self.documents_section(&task, cx))
            .child(
                v_flex()
                    .gap_1()
                    .text(Text::Sm, cx)
                    .when(total > 0, |this| {
                        this.child(section_heading(format!("Subtasks {done}/{total}"), cx)).children(subtasks)
                    })
                    .children(subtask_box)
                    .when(self.page(host).subtask.is_none() || attach.is_some() || new_plan.is_some(), |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .when(self.page(host).subtask.is_none(), |row| {
                                    row.child(
                                        Button::new("add-subtask")
                                            .icon(icon(IconName::Plus, IconSize::Sm))
                                            .label("Add subtask")
                                            .ghost()
                                            .small()
                                            .disabled(task.remote.is_some())
                                            .when(task.remote.is_some(), |button| {
                                                button.tooltip("Create a subtask in Linear")
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_subtask(host, window, cx);
                                            })),
                                    )
                                })
                                .children(new_plan)
                                .children(attach),
                        )
                    }),
            )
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

        if let PageHost::Side(_) = host {
            // Beside a chat there's one column: the properties come under the activity.
            let scroll = self.page(host).page_scroll.clone();
            let properties = self.render_properties(host, &task, cx).w_full().px_10().pb_8();
            return Some(
                div()
                    .id("task-page")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .vertical_scrollbar(&scroll)
                    .child(text.pb_4())
                    .child(properties)
                    .into_any_element(),
            );
        }
        let split = Split::panel(Pane::TaskProperties, px(280.), workspace_width(window, cx), window, cx);
        Some(
            h_flex()
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_start()
                .child(
                    div()
                        .id("task-page")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.page(host).page_scroll)
                        .vertical_scrollbar(&self.page(host).page_scroll)
                        .child(text),
                )
                .when(pane_visible(Pane::TaskProperties), |row| {
                    row.child(
                        self.render_properties(host, &task, cx)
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

    /// While a usage limit pauses `task`'s thread: why its agent is out, as a
    /// status line. Going on with another agent is done in the thread's
    /// message box.
    fn limit_offer(&self, task: &Task, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = task.threads.executing.clone().filter(|_| task.is_open())?;
        let limit = self.limit_pause(&thread, cx)?;
        let why = SharedString::from(format!("{}.", limit.reason));
        Some(
            h_flex()
                .id("limit-offer")
                .gap_2()
                .text(Text::Sm, cx)
                .text_color(cx.theme().muted_foreground)
                .child(
                    div().id("limit-offer-why").role(gpui::Role::Status).aria_label(why.clone()).min_w_0().child(why),
                )
                .into_any_element(),
        )
    }

    fn render_deleted_task_page(&self, host: PageHost, task: &Task, cx: &mut Context<Self>) -> AnyElement {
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
                    .child(self.render_activity(host, task, cx)),
            )
            .into_any_element()
    }

    /// The ticket's review, in one row under its title: where it stands,
    /// its open threads and when something last happened to it. The
    /// separate reviews it had before are folded under "Earlier reviews",
    /// in the same rows. Completed without a review, a word to look at its
    /// outcome and changes.
    fn review_section(&self, host: PageHost, task: &Task, cx: &mut Context<Self>) -> Option<AnyElement> {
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
        let mut section = section.child(Self::review_row(host, review, now, cx));
        let earlier = tasks.earlier_reviews_of(task.id);
        if !earlier.is_empty() {
            let ticket = task.id;
            let shown = self.page(host).earlier_reviews == Some(ticket);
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
                        this.page_mut(host).earlier_reviews = (!shown).then_some(ticket);
                        cx.notify();
                    }))
                    .child(icon(if shown { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                    .child(SharedString::from(format!("Earlier reviews · {}", earlier.len()))),
            );
            if shown {
                section = section.children(earlier.into_iter().map(|review| Self::review_row(host, review, now, cx)));
            }
        }
        Some(section.into_any_element())
    }

    /// A review as a row that opens it, alike whatever its state: its
    /// state shows once, in the colour of its icon and in a few muted words.
    fn review_row(host: PageHost, review: &CodeReview, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = review.id;
        let (glyph, color) = crate::ui::review::state_icon(review, cx);
        let state = crate::ui::review::state_words(review);
        let facts = crate::ui::review::facts(review, now);
        h_flex()
            .id(SharedString::from(format!("review-{id}")))
            .role(gpui::accesskit::Role::Link)
            .aria_label("Open review")
            .aria_description(SharedString::from(format!("{} {} · {state} · {facts}", review.key(), review.title)))
            .hover_card(Link::Review(id.into()))
            .gap_2()
            .px_2()
            .h_8()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary))
            .on_click(cx.listener(move |this, _, window, cx| this.open_review_at(host, id, window, cx)))
            .child(icon(glyph, IconSize::Sm).text_color(color))
            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(review.key())))
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(review.title.clone())))
            .child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .id(SharedString::from(format!("review-state-{id}")))
                            .role(gpui::accesskit::Role::Status)
                            .aria_label(SharedString::from(state.clone()))
                            .child(SharedString::from(state)),
                    )
                    .child("·")
                    .child(SharedString::from(facts)),
            )
            .into_any_element()
    }

    /// A task as a row that opens it, led by its status, or by `relation`
    /// (muted) when the row says how it relates to the open task.
    fn task_row(
        &self,
        host: PageHost,
        task: &Task,
        prefix: &'static str,
        relation: Option<IconName>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let (glyph, color) = status_icon(task.status, cx);
        let (glyph, color) = relation.map_or((glyph, color), |glyph| (glyph, theme.muted_foreground));
        let other = task.id;
        property_row(icon(glyph, IconSize::Md).text_color(color), cx)
            .id(SharedString::from(format!("{prefix}-{other}")))
            .hover_card(Link::Ticket(other))
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary))
            .on_click(cx.listener(move |this, _, window, cx| this.open_ticket_at(host, other, window, cx)))
            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(task.key())))
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(task.title.clone())))
            .child(self.assignee_avatar(&task.assignee, IconSize::Md, cx))
            .into_any_element()
    }

    fn thread_rows(&self, task: &Task, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let threads: Vec<(ThreadRef, &str)> = task
            .threads
            .executing
            .iter()
            .map(|thread| (thread.clone(), "working on it"))
            .chain(task.threads.planner.iter().map(|thread| (thread.clone(), "planning it")))
            .chain(task.threads.attached.iter().map(|thread| (thread.clone(), "attached")))
            .collect();
        threads
            .into_iter()
            .enumerate()
            .map(|(index, (thread, role))| {
                let meta = self.workspace.thread(&thread.repo, &thread.id);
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
                    .role(gpui::Role::Link)
                    .aria_label(SharedString::from(format!("Open thread {title}")))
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
                    .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(role))
                    .into_any_element()
            })
            .collect()
    }

    /// Who did something, as a mark: your avatar, the agent's logo, a bot or the app.
    fn actor_avatar(&self, actor: &Actor, cx: &App) -> AnyElement {
        let theme = cx.theme();
        match actor {
            Actor::Operator => self.operator_face(IconSize::Md, cx),
            Actor::Agent { thread } => self.workspace.thread(&thread.repo, &thread.id).map_or_else(
                || icon(IconName::Bot, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
                |meta| agent_icon(meta.agent).size(IconSize::Md.px()).into_any_element(),
            ),
            Actor::Bot { .. } => {
                icon(IconName::Bot, IconSize::Md).text_color(theme.muted_foreground).into_any_element()
            }
            Actor::App => app_mark().size(IconSize::Md.px()).text_color(theme.muted_foreground).into_any_element(),
            Actor::Person { id } => self.party_face(&ar_tasks::Party::Person { id: id.clone() }, IconSize::Md, cx),
            Actor::Host { host } => {
                host_icon(*host).size(IconSize::Md.px()).text_color(theme.muted_foreground).into_any_element()
            }
        }
    }

    /// Who did something, in words.
    pub(super) fn actor_name(&self, actor: &Actor) -> String {
        match actor {
            Actor::Operator => "You".into(),
            Actor::Bot { id } => self.bot_name(id),
            Actor::Agent { thread } => self
                .workspace
                .thread(&thread.repo, &thread.id)
                .map_or_else(|| "The agent".to_owned(), |meta| meta.agent.name().to_owned()),
            Actor::App => "Agent Hub".into(),
            Actor::Person { id } => self.party_name(&ar_tasks::Party::Person { id: id.clone() }),
            Actor::Host { host } => host.label().into(),
        }
    }

    /// The task's history in words and its comments, oldest first, then the comment box.
    fn render_activity(&self, host: PageHost, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let history = self.tasks.history_rows(task.id);
        let entries: Vec<AnyElement> =
            history.iter().enumerate().map(|(index, row)| self.render_entry(host, task, index, row, cx)).collect();
        let comment = self.page(host).comment.clone();
        let editor = Editor::Comment(task.id);
        let read_only = self.hosted_edit_reason(task, cx);
        v_flex()
            .gap_3()
            .text(Text::Sm, cx)
            .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child("Activity"))
            .child(v_flex().gap_3().children(entries))
            .children(comment.map(|comment| {
                let blocking = self.page(host).blocking == Some(task.id);
                let comment_box = Self::takes_files(v_flex().id("comment-box"), editor, cx);
                Self::takes_picker_keys(host, comment_box, cx)
                    .mt_2()
                    .p_3()
                    .gap_2()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(if blocking { theme.danger.opacity(0.6) } else { theme.border })
                    .bg(theme.secondary.opacity(0.55))
                    .when(blocking, |this| {
                        this.child(
                            h_flex()
                                .gap_1p5()
                                .text(Text::Sm, cx)
                                .text_color(theme.danger)
                                .child(icon(IconName::CircleSlash, IconSize::Sm))
                                .child(div().flex_1().child("Block: ask whom it waits on"))
                                .child(
                                    Button::new("cancel-blocking")
                                        .icon(icon(IconName::X, IconSize::Sm))
                                        .ghost()
                                        .small()
                                        .tooltip("Don't block")
                                        .on_click(cx.listener(move |this, _, _, cx| this.cancel_blocking(host, cx))),
                                ),
                        )
                    })
                    .child(task_files::textarea(&comment).appearance(false).disabled(read_only.is_some()))
                    .children(self.render_mention_picker(host, PickerBox::Comment, cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Self::attach_button(editor, "comment-attach", cx))
                            .child(div().flex_1())
                            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child("Ctrl+Enter"))
                            .child(if blocking {
                                Button::new("send-comment")
                                    .disabled(read_only.is_some())
                                    .icon(icon(IconName::CircleSlash, IconSize::Sm))
                                    .label("Block")
                                    .danger()
                                    .small()
                                    .on_click(
                                        cx.listener(move |this, _, window, cx| this.add_comment(host, window, cx)),
                                    )
                            } else {
                                Button::new("send-comment")
                                    .icon(icon(IconName::ArrowUp, IconSize::Sm))
                                    .primary()
                                    .small()
                                    .disabled(read_only.is_some())
                                    .tooltip(read_only.clone().unwrap_or_else(|| "Comment".into()))
                                    .on_click(
                                        cx.listener(move |this, _, window, cx| this.add_comment(host, window, cx)),
                                    )
                            }),
                    )
            }))
            .into_any_element()
    }

    fn render_entry(
        &self,
        host: PageHost,
        task: &Task,
        index: usize,
        row: &HistoryEntry,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entry = &row.entry;
        let theme = cx.theme();
        let name = self.actor_name(&entry.actor);
        let time = relative_time(now(), entry.at);
        let avatar = self.actor_avatar(&entry.actor, cx);
        match &entry.change {
            Change::Comment { text, for_operator, remote } => {
                let n = row.n;
                let for_you = *for_operator && remote.is_some();
                let editing = self.page(host).comment_edit.as_ref().filter(|(editing, _)| *editing == n);
                let editable = can_edit_comment(task, entry) && self.hosted_edit_reason(task, cx).is_none();
                let body = if let Some((_, input)) = editing {
                    v_flex()
                        .gap_2()
                        .child(task_files::textarea(input))
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(Button::new("cancel-comment-edit").label("Cancel").small().ghost().on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.page_mut(host).comment_edit = None;
                                        cx.notify();
                                    }),
                                ))
                                .child(
                                    Button::new("save-comment-edit").label("Save comment").small().primary().on_click(
                                        cx.listener(move |this, _, _, cx| this.save_linear_comment(host, cx)),
                                    ),
                                ),
                        )
                        .into_any_element()
                } else {
                    attachments::task_text(
                        &format!("task-comment-{index}"),
                        text,
                        &task_files::ticket_dir(task.id),
                        &task.files,
                        cx,
                    )
                    .into_any_element()
                };
                v_flex()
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
                                div()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(time)),
                            )
                            .when(for_you, |header| {
                                header.child(
                                    div()
                                        .id(SharedString::from(format!("comment-posted-{n}")))
                                        .role(gpui::Role::Label)
                                        .aria_value("Posted to Linear for you")
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child("· Posted to Linear for you"),
                                )
                            })
                            .when(editable, |header| {
                                let text = text.clone();
                                header.child(div().flex_1()).child(
                                    Button::new(SharedString::from(format!("edit-comment-{n}")))
                                        .icon(icon(IconName::Pencil, IconSize::Sm))
                                        .tooltip("Edit comment")
                                        .accessibility_label("Edit comment")
                                        .small()
                                        .ghost()
                                        .disabled(editing.is_some())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit_linear_comment(host, n, &text, window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(body)
                    .into_any_element()
            }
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

    fn edit_linear_comment(&mut self, host: PageHost, n: u64, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(2, 12).placeholder("Edit comment");
            input.set_value(text, window, cx);
            input.focus(window, cx);
            input
        });
        cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { secondary: true, .. }) {
                this.save_linear_comment(host, cx);
            }
        })
        .detach();
        self.page_mut(host).comment_edit = Some((n, input));
        cx.notify();
    }

    fn save_linear_comment(&mut self, host: PageHost, cx: &mut Context<Self>) {
        let page = self.page(host);
        let (Some(task), Some((n, input))) = (page.selected, &page.comment_edit) else { return };
        let body = input.read(cx).value().trim().to_owned();
        if body.is_empty() {
            return;
        }
        let action = LinearEditAction::EditComment { task, n: *n, body };
        self.page_mut(host).comment_edit = None;
        super::linear_sync::apply(action, cx);
        cx.notify();
    }

    /// `text` with the ids of the tasks there are made links to them (and
    /// those reviews had when they were tasks, to the reviews).
    fn linked_ids(&self, index: usize, text: String, cx: &App) -> gpui::InteractiveText {
        let tasks = self.tasks.tasks();
        let links = TASK_ID
            .find_iter(&text)
            .filter_map(|found| {
                let id: TaskId = found.as_str().parse().ok()?;
                let target = match tasks.get(id) {
                    Some(_) => Link::Ticket(id),
                    None => Link::Review(tasks.review_named(ReviewRef::Task(id))?.id.into()),
                };
                Some((found.range(), target))
            })
            .collect();
        hover_card::linked_text(("task-history", index), text, links, cx)
    }

    /// A ticket as history keeps it (`t42`, `h42`), as it shows: its key on its host if it's hosted.
    fn shown_key(&self, kept: &str) -> String {
        kept.parse::<TaskId>().map_or_else(|_| kept.to_owned(), |id| self.tasks.tasks().key_of(id))
    }

    /// What a history entry did, in words, naming who it was assigned to.
    fn describe_change(&self, change: &Change, cx: &App) -> String {
        use ar_tasks::history::Cause;
        match change {
            Change::Status { to: Status::Blocked, cause: Some(Cause::WaitingOn { parties }), .. } => {
                return format!(
                    "blocked it: waiting on {}",
                    super::mentions::names(parties, |party| self.party_name(party))
                );
            }
            Change::Status { to, cause: Some(Cause::Responded { .. }), .. } => {
                return format!("responded; back to {}", to.label());
            }
            _ => {}
        }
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
        if let Change::Set { field: ar_tasks::history::Field::Project, to, .. } = change {
            return match to.as_str().and_then(|key| key.parse::<ar_tasks::ProjectId>().ok()) {
                Some(id) => {
                    let name = self.tasks.project(id).map_or_else(|| id.to_string(), |project| project.name.clone());
                    format!("put it in project {name}")
                }
                None => "took it out of its project".into(),
            };
        }
        if let Change::Set { field: ar_tasks::history::Field::Project, to, .. } = change {
            return match to.as_str().and_then(|key| key.parse::<ar_tasks::ProjectId>().ok()) {
                Some(id) => {
                    let name = self.tasks.project(id).map_or_else(|| id.to_string(), |project| project.name.clone());
                    format!("put it in project {name}")
                }
                None => "took it out of its project".into(),
            };
        }
        describe_with(change, &|kept| self.shown_key(kept))
    }

    /// The models and effort the agent reported, and the strongest model setting.
    fn ran_line(&self, task: &Task, cx: &App) -> Option<AnyElement> {
        let ran = task.ran.as_ref().map(|ran| {
            let models: Vec<String> =
                ran.models.iter().map(|model| self.reported_model_name(ran.agent, model, cx)).collect();
            let models = if models.is_empty() { ran.agent.name().to_owned() } else { models.join(", ") };
            let effort = ran.effort.as_deref().map(crate::ui::chat::effort_label);
            std::iter::once(format!("Ran {models}")).chain(effort.map(|effort| effort.to_string())).collect::<Vec<_>>()
        });
        let strongest = task.strongest.then(|| "Strongest model".to_owned());
        let parts: Vec<String> = ran.into_iter().flatten().chain(strongest).collect();
        if parts.is_empty() {
            return None;
        }
        let text = parts.join(" · ");
        Some(
            div()
                .id("ran-line")
                .role(gpui::accesskit::Role::Status)
                .aria_label(text.clone())
                .pl_8() // the labels' edge: the row's inset, the mark slot and the gap
                .pr_3()
                .pb_1()
                .text(Text::Xs, cx)
                .text_color(cx.theme().muted_foreground)
                .child(text)
                .into_any_element(),
        )
    }

    /// The rows of who watches `task`, each opening the watchers' picker,
    /// then the picker's own row.
    fn watcher_rows(&self, task: &Task, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let target = Target::Task(task.id);
        let mut rows: Vec<AnyElement> = task
            .watchers
            .iter()
            .enumerate()
            .map(|(index, party)| {
                property_row(self.party_face(party, IconSize::Md, cx), cx)
                    .id(("task-watcher", index))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.open_picker(Field::Watchers, target, window, cx)),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(self.party_name(party))))
                    .into_any_element()
            })
            .collect();
        let label = if task.watchers.is_empty() { "No watchers" } else { "Add watchers…" };
        let mark = icon(IconName::Eye, IconSize::Md).text_color(theme.muted_foreground).into_any_element();
        let content = Self::chip_content(mark, label, true, cx);
        rows.push(self.property_chip(Field::Watchers, target, content, true, cx));
        rows
    }

    /// The column of the task's properties: sections of rows of one height,
    /// each led by its mark in one slot, so every label starts at one edge.
    fn render_properties(&mut self, host: PageHost, task: &Task, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme().clone();
        let id = task.id;
        let target = Target::Task(id);
        let (status_glyph, status_color) = status_icon(task.status, cx);
        let (priority_glyph, priority_color) = priority_mark(task.priority, cx);
        let chip = |this: &Self, field, mark: AnyElement, label: String, muted: bool, cx: &mut Context<Self>| {
            let content = Self::chip_content(mark, label, muted, cx);
            this.property_chip(field, target, content, true, cx)
        };
        let muted_icon = |glyph| icon(glyph, IconSize::Md).text_color(theme.muted_foreground).into_any_element();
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
            self.assignee_avatar(&task.handler(), IconSize::Md, cx),
            self.assignee_name(&task.handler()),
            task.handler() == Assignee::Unassigned,
            cx,
        );
        let agent = chip(
            self,
            Field::Agent,
            Self::agent_avatar(task.agent.as_ref(), IconSize::Md, cx),
            match &task.agent {
                Some(spec) => self.agent_spec_name(spec, cx),
                None => "Default agent".to_owned(),
            },
            task.agent.is_none(),
            cx,
        );
        let planner = chip(
            self,
            Field::Planner,
            Self::agent_avatar(task.planner.as_ref(), IconSize::Md, cx),
            match &task.planner {
                Some(spec) => self.agent_spec_name(spec, cx),
                None => "Default planner".to_owned(),
            },
            task.planner.is_none(),
            cx,
        );
        let repo = chip(
            self,
            Field::Repo,
            muted_icon(IconName::Folder),
            task.repo.as_deref().map_or_else(|| "No repo".to_owned(), path_name),
            task.repo.is_none(),
            cx,
        );
        let in_project = chip(
            self,
            Field::Project,
            muted_icon(IconName::Boxes),
            task.project
                .and_then(|key| self.tasks.project(key))
                .map_or_else(|| "No project".to_owned(), |project| project.name.clone()),
            task.project.is_none(),
            cx,
        );
        let watchers = self.watcher_rows(task, cx);
        let blockers: Vec<Task> =
            task.blocked_by.iter().filter_map(|by| self.tasks.tasks().get(*by).cloned()).collect();
        let blocking: Vec<Task> =
            self.tasks.tasks().all().filter(|other| other.blocked_by.contains(&id)).cloned().collect();
        // Each related task is led by its relation's icon, and each relation's
        // muted row to add one comes after its tasks.
        let blocker_rows: Vec<AnyElement> = blockers
            .iter()
            .map(|other| self.task_row(host, other, "blocker", Some(IconName::OctagonPause), cx))
            .collect();
        let blocking_rows: Vec<AnyElement> = blocking
            .iter()
            .map(|other| self.task_row(host, other, "blocking", Some(IconName::CircleSlash), cx))
            .collect();
        let add_blocker =
            chip(self, Field::BlockedBy, muted_icon(IconName::OctagonPause), "Blocked by…".to_owned(), true, cx);
        let add_blocking =
            chip(self, Field::Blocking, muted_icon(IconName::CircleSlash), "Blocking…".to_owned(), true, cx);
        let ago = |at: i64| {
            let ago = relative_time(now(), at);
            if ago == "now" { ago } else { format!("{ago} ago") }
        };
        let created = jiff::Timestamp::from_second(task.created).ok().map_or_default(|at| {
            let day = at.to_zoned_datetime(TimeZone::system()).strftime("%b %-d, %Y").to_string();
            format!("Created {day} · {}", ago(task.created))
        });
        // Details read as muted sentences in the same rows, not as a grid of
        // labels and values, so their text starts at the edge every label does.
        let detail = |mark: AnyElement, text: String| {
            property_row(mark, cx)
                .text_color(theme.muted_foreground)
                .child(div().min_w_0().truncate().child(SharedString::from(text)))
        };
        v_flex()
            .px_3()
            .py_6()
            .gap_6()
            .text(Text::Sm, cx)
            .child(
                v_flex()
                    .child(property_heading("Properties", cx))
                    .child(status)
                    .child(priority)
                    .child(assignee)
                    .child(agent)
                    .child(planner)
                    .children(self.ran_line(task, cx))
                    .child(repo)
                    .child(in_project),
            )
            .child(v_flex().child(property_heading("Watching", cx)).children(watchers))
            .child(
                v_flex()
                    .child(property_heading("Relations", cx))
                    .children(blocker_rows)
                    .child(add_blocker)
                    .children(blocking_rows)
                    .child(add_blocking),
            )
            .child(
                v_flex()
                    .child(property_heading("Details", cx))
                    .child(detail(
                        self.actor_avatar(&task.created_by, cx),
                        format!("Created by {}", self.actor_name(&task.created_by)),
                    ))
                    .child(detail(muted_icon(IconName::CalendarPlus), created))
                    .child(detail(muted_icon(IconName::Clock), format!("Updated {}", ago(task.updated))))
                    .child(detail(muted_icon(IconName::Hash), task.key()).child(CopyFeedback::ticket_button(
                        &self.ticket_copy,
                        "task-details-copy",
                        id,
                        task.key(),
                        cx,
                    ))),
            )
            .child(
                v_flex()
                    .mt_auto()
                    // A ticket already on Linear has nowhere to move.
                    .when(task.remote.is_none(), |column| column.child(self.move_to_linear_button(task, cx)))
                    .child(
                        Button::new("delete-task")
                            .small()
                            .w_full()
                            .h_8()
                            .px_2()
                            .accessibility_label("Delete task")
                            .when_some(task.remote.as_ref(), |button, remote| {
                                button.tooltip(format!(
                                    "Delete this ticket here and archive it in {}",
                                    remote.host.label()
                                ))
                            })
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .foreground(theme.muted_foreground)
                                    .hover_foreground(theme.danger)
                                    .hover(theme.secondary)
                                    .active(theme.secondary),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .child(mark_slot(icon(IconName::Trash, IconSize::Md)))
                                    .child(div().font_weight(FontWeight::NORMAL).child("Delete task")),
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
        let repo = self.workspace.active().map(std::path::Path::to_path_buf);
        let agent = self.agents.first().map_or(ar_agents::AgentKind::Claude, |agent| agent.kind);
        let mut make = |this: &mut Self, title: &str, purpose: &str, assignee: Assignee, worker, parent| {
            let new = NewTask {
                title: title.into(),
                purpose: purpose.into(),
                repo: repo.clone(),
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
             the tasks shown, with their status, assignee and repo, as CSV.\n\n- One row per task, \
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

/// A section's heading in the properties sidebar: small, muted and medium
/// weight, one row high, starting where the rows' marks do.
fn property_heading(title: &'static str, cx: &App) -> impl IntoElement + use<> {
    h_flex().h_8().px_2().font_weight(FontWeight::MEDIUM).text_color(cx.theme().muted_foreground).child(title)
}

/// A row of the properties sidebar, and of the task lists that share its
/// shape: one height and inset, its mark in the slot every row has, so its
/// label starts at the edge every other label does.
fn property_row(mark: impl IntoElement, cx: &App) -> gpui::Div {
    h_flex().h_8().px_2().gap_2().rounded(cx.theme().radius).child(mark_slot(mark))
}

/// What a history entry did, in words.
#[cfg(test)]
pub fn describe(change: &Change) -> String {
    describe_with(change, &shown_id)
}

/// What a history entry did, in words, with each ticket it names (as history keeps it) shown by `shown`.
fn describe_with(change: &Change, shown: &dyn Fn(&str) -> String) -> String {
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
            (Field::Repo, Value::String(repo)) => {
                format!("moved it to {}", path_name(std::path::Path::new(repo)))
            }
            (Field::Repo, _) => "removed the repo".into(),
            (Field::Project, Value::String(project)) => format!("put it in project {}", shown_project(project)),
            (Field::Project, _) => "took it out of its project".into(),
            (Field::Priority, Value::String(priority)) => format!("set the priority to {priority}"),
            (Field::Priority, _) => "changed the priority".into(),
            (Field::Parent, Value::String(parent)) => format!("made it a subtask of {}", shown(parent)),
            (Field::Parent, _) => "made it a task of its own".into(),
            (Field::BlockedBy, _) => {
                let ids = |value: &Value| -> Vec<String> {
                    value.as_array().map_or_default(|ids| ids.iter().filter_map(Value::as_str).map(shown).collect())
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
            (Field::Documents, _) => "changed the linked documents".into(),
            (Field::Agent, Value::Null) => "removed the agent".into(),
            (Field::Agent, _) => "changed the agent".into(),
            (Field::Planner, Value::Null) => "removed the planner".into(),
            (Field::Planner, _) => "changed the planner".into(),
            (Field::Review, _) => "changed who it goes to when finished".into(),
            (Field::StartWhenUnblocked, _) => "changed when it starts".into(),
            (Field::Outcome, _) => "recorded the outcome".into(),
            (Field::BlockedReason, _) => "said why it's blocked".into(),
            (Field::AnyAgent, Value::Bool(true)) => "left the agent to Agent Hub".into(),
            (Field::AnyAgent, _) => "stopped leaving the agent to Agent Hub".into(),
            (Field::Strongest, Value::Bool(true)) => "set it to run the strongest model".into(),
            (Field::Strongest, _) => "stopped running the strongest model".into(),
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
            (Field::Delegate, Value::Object(map)) => {
                format!("delegated it to {}", map.get("id").and_then(Value::as_str).unwrap_or("a bot"))
            }
            (Field::Delegate, _) => "took back the delegation".into(),
        },
        Change::Status { to, .. } => format!("moved it to {}", to.label()),
        Change::LegacyBlocked { .. } => "marked it blocked".into(),
        Change::Comment { .. } => "commented".into(),
        Change::Watching { watch: true, party: None } => "started watching it".into(),
        Change::Watching { watch: false, party: None } => "stopped watching it".into(),
        Change::Watching { watch: true, party: Some(_) } => "added a watcher".into(),
        Change::Watching { watch: false, party: Some(_) } => "removed a watcher".into(),
        Change::Linked { executing: true, .. } => "gave it a thread".into(),
        Change::Linked { .. } => "attached a thread".into(),
        Change::Unlinked { .. } => "detached a thread".into(),
        Change::Started { .. } => "started it".into(),
        Change::FileAdded { name, .. } => format!("attached {name}"),
        Change::FileRemoved { name, .. } => format!("removed the attachment {name}"),
        Change::Continued { with, reason: Some(reason) } => format!("continued with {with}: {reason}"),
        Change::Continued { with, reason: None } => format!("continued with {with}"),
        Change::Plan { version, event } => {
            use ar_tasks::history::PlanEvent;
            match event {
                PlanEvent::Proposed => format!("proposed version {version} of the plan"),
                PlanEvent::Written => format!("wrote version {version} of the plan"),
                PlanEvent::Approved => format!("approved version {version} of the plan"),
                PlanEvent::Rejected { note: Some(note) } => format!("sent back version {version} of the plan: {note}"),
                PlanEvent::Rejected { note: None } => format!("sent back version {version} of the plan"),
            }
        }
    }
}

/// A project's key as stored (`p3`) as it's shown (`P-3`).
fn shown_project(kept: &str) -> String {
    kept.parse::<ar_tasks::ProjectId>().map_or_else(|_| kept.to_owned(), |id| id.to_string())
}

/// A ticket's id as history keeps it (`t42`), as it's shown: `AH-42`.
#[cfg(test)]
fn shown_id(kept: &str) -> String {
    kept.parse::<TaskId>().map_or_else(|_| kept.to_owned(), |id| id.to_string())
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
        assert_eq!(describe(&blocked), "marked it blocked by AH-1");
        assert_eq!(describe(&Change::Created), "created the task");
    }
}
