//! A task in full, beside the board: its fields, purpose, subtasks,
//! blockers, threads, outcome and activity, with the one action that moves
//! it on (Start, Done or Approve).

use std::path::Path;

use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::text::TextView;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use super::board::{Rail, assignee_mark, status_icon};
use super::tasks::StartTask;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_tasks::history::{Change, Entry};
use ar_tasks::{Actor, Assignee, Edit, Op, Priority, Role, Status, Task, TaskId, TaskKind, ThreadRef};

/// The panel's width, like the file panel's.
const WIDTH: f32 = 400.;

impl WorkspaceView {
    /// Opens the operator's delete confirmation from any task surface.
    pub(super) fn confirm_task_delete(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        let Some(task) = tasks.get(id) else { return };
        if !self.tasks.is_writable() {
            return;
        }
        let title = SharedString::from(task.title.clone());
        let has_subtasks = tasks.children(id).next().is_some();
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
                .title("Delete task?")
                .centered()
                .close_button(false)
                .overlay_closable(false)
                .on_ok(move |_, window, cx| {
                    let result = view.update(cx, |this, cx| {
                        this.apply_task(&Role::Operator, Op::Delete { id, with_subtasks: confirmed_choice.get() }, cx)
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
                        .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child(title.clone()))
                        .child(div().text_color(theme.muted_foreground).child(
                            "Linked threads are kept and unlinked from deleted tasks. Running threads continue.",
                        ))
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
                            this.child(div().text_color(theme.danger).child(message))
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
                        .child(Button::new("confirm-delete-task").label("Delete").danger().on_click(
                            |_, window, cx| {
                                window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                            },
                        )),
                )
        });
    }

    /// Starts task `id` in a thread of its own, and shows it.
    fn start_from_board(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        match self.start_task(&Role::Operator, id, &StartTask::default(), cx) {
            Ok(Some(thread)) => {
                self.board.error = None;
                self.show_rail(Rail::Threads, cx);
                self.open_thread(&thread.project, &thread.id, window, cx);
            }
            Ok(None) => self.board.error = None,
            Err(err) => self.board.error = Some(err),
        }
        cx.notify();
    }

    /// Turns the task's title and purpose into fields.
    pub(super) fn start_editing(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().get(id).cloned() else { return };
        let title = cx.new(|cx| {
            let mut input = gpui_component::input::InputState::new(window, cx).placeholder("Title");
            input.set_value(task.title.clone(), window, cx);
            input
        });
        let purpose = cx.new(|cx| {
            let mut input = gpui_component::input::TextareaState::new(window, cx)
                .auto_grow(4, 16)
                .placeholder("What to do and why, and when it's done");
            input.set_value(task.purpose.clone(), window, cx);
            input
        });
        title.update(cx, |title, cx| title.focus(window, cx));
        self.board.editing = Some(super::board::Editing { id, title, purpose });
        cx.notify();
    }

    fn save_editing(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.board.editing.take() else { return };
        let title = editing.title.read(cx).value().trim().to_owned();
        let purpose = editing.purpose.read(cx).value().trim_end().to_owned();
        let task = self.tasks.tasks().get(editing.id).cloned();
        let edit = Edit {
            title: (!title.is_empty() && task.as_ref().is_some_and(|task| task.title != title)).then_some(title),
            purpose: task.as_ref().is_some_and(|task| task.purpose != purpose).then_some(purpose),
            ..Edit::default()
        };
        if edit != Edit::default() && self.task_op(Op::Edit { id: editing.id, edit }, cx).is_none() {
            // Keep what was typed when the change was refused.
            self.board.editing = Some(editing);
        }
        cx.notify();
    }

    /// Makes a task for the user from `thread`, which it keeps attached, and
    /// opens it to be named.
    pub(super) fn new_task_from_thread(
        &mut self,
        thread: ThreadRef,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new = ar_tasks::NewTask {
            title,
            project: Some(thread.project.clone()),
            assignee: Assignee::Operator,
            ready: true,
            ..ar_tasks::NewTask::default()
        };
        let Some(id) = self.task_op(Op::Create(new), cx).and_then(|applied| applied.created) else { return };
        self.task_op(Op::Attach { id, thread, executing: false }, cx);
        self.select_task(id, window, cx);
        self.start_editing(id, window, cx);
    }

    pub(super) fn add_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(input)) = (self.board.selected, self.board.comment.clone()) else { return };
        let text = input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        if self.task_op(Op::Comment { id, text }, cx).is_some() {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    fn open_task_thread(&mut self, thread: &ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        self.show_rail(Rail::Threads, cx);
        self.open_thread(&thread.project, &thread.id, window, cx);
    }

    pub(super) fn render_task_detail(
        &self,
        id: TaskId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let task = self.tasks.tasks().get(id)?.clone();
        let theme = cx.theme().clone();
        let (glyph, color) = status_icon(task.status, cx);
        let history = self.tasks.history(id);
        let children: Vec<Task> = self.tasks.tasks().children(id).cloned().collect();
        let blockers: Vec<Task> =
            task.blocked_by.iter().filter_map(|by| self.tasks.tasks().get(*by).cloned()).collect();
        let threads: Vec<(ThreadRef, bool)> = task
            .threads
            .executing
            .iter()
            .map(|thread| (thread.clone(), true))
            .chain(task.threads.attached.iter().map(|thread| (thread.clone(), false)))
            .collect();

        let editing = self.board.editing.as_ref().is_some_and(|editing| editing.id == id);
        let edit_fields = self.board.editing.as_ref().filter(|editing| editing.id == id).map(|editing| {
            v_flex()
                .gap_2()
                .child(Input::new(&editing.title))
                .child(gpui_component::input::Textarea::new(&editing.purpose))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("save-task")
                                .label("Save")
                                .primary()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.save_editing(cx))),
                        )
                        .child(Button::new("cancel-edit").label("Cancel").ghost().small().on_click(cx.listener(
                            |this, _, _, cx| {
                                this.board.editing = None;
                                cx.notify();
                            },
                        ))),
                )
                .into_any_element()
        });
        let header = h_flex()
            .gap_2()
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .child(icon(glyph, IconSize::Md).text_color(color))
            .child(task.status.label())
            .child(div().text(Text::Xs, cx).child(SharedString::from(id.to_string())))
            .child(div().flex_1())
            .when(!editing, |this| {
                this.child(
                    Button::new("edit-task")
                        .icon(icon(IconName::SquarePen, IconSize::Sm))
                        .ghost()
                        .small()
                        .tooltip("Edit")
                        .on_click(cx.listener(move |this, _, window, cx| this.start_editing(id, window, cx))),
                )
            })
            .child(
                Button::new("delete-task")
                    .icon(icon(IconName::Trash, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Delete")
                    .disabled(!self.tasks.is_writable())
                    .on_click(cx.listener(move |this, _, window, cx| this.confirm_task_delete(id, window, cx))),
            )
            .child(
                Button::new("close-task")
                    .icon(icon(IconName::X, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Close")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.board.selected = None;
                        this.save_settings();
                        this.board.comment = None;
                        cx.notify();
                    })),
            );

        let assignees: Vec<(String, Assignee)> = std::iter::once(("Me".to_owned(), Assignee::Operator))
            .chain(self.agents.iter().map(|agent| {
                (agent.kind.name().to_owned(), Assignee::Agent { kind: agent.kind, model: None, effort: None })
            }))
            .chain(std::iter::once(("Nobody".to_owned(), Assignee::Unassigned)))
            .collect();
        let assignee_buttons = assignees
            .into_iter()
            .enumerate()
            .map(|(index, (label, assignee))| {
                let current = match (&task.assignee, &assignee) {
                    (Assignee::Agent { kind: a, .. }, Assignee::Agent { kind: b, .. }) => a == b,
                    (a, b) => a == b,
                };
                Button::new(("assign", index))
                    .label(SharedString::from(label))
                    .ghost()
                    .small()
                    .selected(current)
                    .when_some(assignee_mark(&assignee, task.project.as_deref(), cx), |this, _| this)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !current {
                            this.task_op(Op::Assign { id, assignee: assignee.clone() }, cx);
                        }
                    }))
            })
            .collect::<Vec<_>>();
        let priorities = [
            (Priority::Urgent, "Urgent"),
            (Priority::High, "High"),
            (Priority::Normal, "Normal"),
            (Priority::Low, "Low"),
        ]
        .into_iter()
        .map(|(priority, label)| {
            Button::new(label).label(label).ghost().small().selected(task.priority == priority).on_click(cx.listener(
                move |this, _, _, cx| {
                    let edit = Edit { priority: Some(priority), ..Edit::default() };
                    this.task_op(Op::Edit { id, edit }, cx);
                },
            ))
        })
        .collect::<Vec<_>>();

        // The one action that moves the task on.
        let action: Option<Button> = match (&task.assignee, task.status) {
            // A review is answered where its files are: in its thread's file viewer.
            _ if matches!(task.kind, TaskKind::Review(_)) => Some(
                Button::new("open-review")
                    .icon(icon(IconName::Eye, IconSize::Sm))
                    .label("Open review")
                    .primary()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_rail(Rail::Threads, cx);
                        this.open_review(id, crate::ui::settings::open_reviews_on_first_file(), window, cx);
                    })),
            ),
            (_, Status::InReview) => Some(Button::new("approve").label("Approve").primary().small().on_click(
                cx.listener(move |this, _, _, cx| {
                    let op = Op::SetStatus { id, status: Status::Done, comment: Some("Approved".into()) };
                    this.task_op(op, cx);
                }),
            )),
            (Assignee::Agent { .. }, Status::Backlog | Status::ToDo) => Some(
                Button::new("start")
                    .icon(icon(IconName::Play, IconSize::Sm))
                    .label("Start")
                    .primary()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| this.start_from_board(id, window, cx))),
            ),
            (Assignee::Operator, status) if status.is_open() && status != Status::Blocked => Some(
                Button::new("done").icon(icon(IconName::Check, IconSize::Sm)).label("Done").primary().small().on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.task_op(Op::Complete { id, outcome: String::new() }, cx);
                    }),
                ),
            ),
            _ => None,
        };
        let cancel = task.is_open().then(|| {
            Button::new("cancel-task").label("Cancel task").ghost().small().on_click(cx.listener(
                move |this, _, _, cx| {
                    this.task_op(Op::SetStatus { id, status: Status::Cancelled, comment: None }, cx);
                },
            ))
        });

        let task_row = |task: &Task, prefix: &'static str, cx: &mut Context<Self>| {
            let (glyph, color) = status_icon(task.status, cx);
            let other = task.id;
            h_flex()
                .id(SharedString::from(format!("{prefix}-{other}")))
                .gap_2()
                .py_1()
                .cursor_pointer()
                .hover(|style| style.text_color(theme.foreground))
                .on_click(cx.listener(move |this, _, window, cx| this.select_task(other, window, cx)))
                .child(icon(glyph, IconSize::Sm).text_color(color))
                .child(
                    div()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(other.to_string())),
                )
                .child(div().min_w_0().truncate().child(SharedString::from(task.title.clone())))
                .into_any_element()
        };
        let subtasks: Vec<AnyElement> = children.iter().map(|child| task_row(child, "sub", cx)).collect();
        let blocked: Vec<AnyElement> = blockers.iter().map(|blocker| task_row(blocker, "blocker", cx)).collect();
        let thread_rows: Vec<AnyElement> = threads
            .into_iter()
            .enumerate()
            .map(|(index, (thread, executing))| {
                let title = self
                    .workspace
                    .thread(&thread.project, &thread.id)
                    .map_or_else(|| "New thread".to_owned(), |meta| meta.title.clone());
                let opened = thread.clone();
                h_flex()
                    .id(("task-thread", index))
                    .gap_2()
                    .py_1()
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.foreground))
                    .on_click(cx.listener(move |this, _, window, cx| this.open_task_thread(&opened, window, cx)))
                    .child(icon(IconName::MessagesSquare, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(div().min_w_0().truncate().child(SharedString::from(title)))
                    .when(!executing, |this| {
                        this.child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child("attached"))
                    })
                    .into_any_element()
            })
            .collect();
        let project = task.project.clone();
        let activity: Vec<AnyElement> =
            history.iter().rev().map(|entry| render_entry(entry, project.as_deref(), cx)).collect();

        let field = |label: &'static str, value: AnyElement| {
            h_flex()
                .gap_3()
                .min_h_8()
                .child(div().w(px(76.)).flex_none().text_color(theme.muted_foreground).child(label))
                .child(div().flex_1().min_w_0().child(value))
        };
        Some(
            v_flex()
                .w(px(WIDTH))
                .flex_none()
                .h_full()
                .border_l_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .child(div().px_4().pt_3().child(header))
                .child(
                    div().id("task-detail").flex_1().min_h_0().overflow_y_scrollbar().child(
                        v_flex()
                            .px_4()
                            .pb_4()
                            .gap_4()
                            .text(Text::Sm, cx)
                            .children(edit_fields)
                            .when(!editing, |this| {
                                this.child(
                                    div()
                                        .pt_1()
                                        .text(Text::Lg, cx)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(SharedString::from(task.title.clone())),
                                )
                            })
                            .child(h_flex().gap_2().children(action).children(cancel))
                            .child(
                                v_flex()
                                    .child(field(
                                        "Assignee",
                                        h_flex().flex_wrap().gap_0p5().children(assignee_buttons).into_any_element(),
                                    ))
                                    .child(field(
                                        "Priority",
                                        h_flex().flex_wrap().gap_0p5().children(priorities).into_any_element(),
                                    ))
                                    .child(field(
                                        "Project",
                                        div()
                                            .truncate()
                                            .child(SharedString::from(
                                                task.project
                                                    .as_deref()
                                                    .map_or_else(|| "None".into(), |p| p.display().to_string()),
                                            ))
                                            .into_any_element(),
                                    ))
                                    .child(field(
                                        "Review",
                                        div()
                                            .child(match &task.review {
                                                ar_tasks::Review::None => "None".to_owned(),
                                                ar_tasks::Review::Operator => "Me".to_owned(),
                                                ar_tasks::Review::Bot { id } => id.clone(),
                                            })
                                            .into_any_element(),
                                    )),
                            )
                            .when(!editing && !task.purpose.trim().is_empty(), |this| {
                                this.child(section(
                                    "Purpose",
                                    vec![
                                        TextView::markdown("task-purpose", SharedString::from(task.purpose.clone()))
                                            .into_any_element(),
                                    ],
                                    cx,
                                ))
                            })
                            .when(!subtasks.is_empty(), |this| {
                                let (done, total) = self.tasks.tasks().progress(id);
                                this.child(section_titled(format!("Subtasks {done}/{total}"), subtasks, cx))
                            })
                            .when(!blocked.is_empty(), |this| this.child(section("Blocked by", blocked, cx)))
                            .when_some(task.blocked_reason.clone(), |this, reason| {
                                this.child(section(
                                    "Blocked because",
                                    vec![div().child(SharedString::from(reason)).into_any_element()],
                                    cx,
                                ))
                            })
                            .when(!thread_rows.is_empty(), |this| this.child(section("Threads", thread_rows, cx)))
                            .when_some(
                                task.outcome.clone().filter(|outcome| !outcome.trim().is_empty()),
                                |this, outcome| {
                                    this.child(section(
                                        "Outcome",
                                        vec![
                                            TextView::markdown("task-outcome", SharedString::from(outcome))
                                                .into_any_element(),
                                        ],
                                        cx,
                                    ))
                                },
                            )
                            .child(
                                v_flex()
                                    .gap_2()
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Activity"))
                                    .children(self.board.comment.as_ref().map(Input::new))
                                    .children(activity),
                            ),
                    ),
                )
                .into_any_element(),
        )
    }
}

fn section(title: &'static str, rows: Vec<AnyElement>, cx: &App) -> AnyElement {
    section_titled(title.to_owned(), rows, cx)
}

fn section_titled(title: String, rows: Vec<AnyElement>, _cx: &App) -> AnyElement {
    v_flex()
        .gap_1()
        .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title)))
        .children(rows)
        .into_any_element()
}

/// Who did something, in words.
fn actor_label(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "You".into(),
        Actor::Bot { id } => id.clone(),
        Actor::Agent { .. } => "The agent".into(),
        Actor::App => "Agent Hub".into(),
    }
}

/// What a history entry did, in words.
pub fn describe(change: &Change) -> String {
    match change {
        Change::Created => "created it".into(),
        Change::Deleted => "deleted it".into(),
        Change::Restored => "restored it".into(),
        Change::Set { field, to, .. } => {
            let field = format!("{field:?}").to_lowercase();
            match to {
                serde_json::Value::String(value) if value.len() < 60 => format!("set the {field} to {value}"),
                serde_json::Value::Object(map) => match map.get("type").and_then(serde_json::Value::as_str) {
                    Some("operator") => format!("set the {field} to you"),
                    Some("agent") => format!(
                        "set the {field} to {}",
                        map.get("kind").and_then(serde_json::Value::as_str).unwrap_or("an agent")
                    ),
                    Some(kind) => format!("set the {field} to {kind}"),
                    None => format!("changed the {field}"),
                },
                _ => format!("changed the {field}"),
            }
        }
        Change::Status { to, .. } => format!("moved it to {}", to.label()),
        Change::Comment { .. } => "commented".into(),
        Change::Linked { executing: true, .. } => "gave it a thread".into(),
        Change::Linked { .. } => "attached a thread".into(),
        Change::Unlinked { .. } => "detached a thread".into(),
        Change::Started { .. } => "started it".into(),
        Change::Answered { .. } => "answered the review".into(),
    }
}

fn render_entry(entry: &Entry, project: Option<&Path>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let line = h_flex()
        .gap_1p5()
        .text_color(theme.muted_foreground)
        .child(crate::ui::avatar::actor_mark(&entry.actor, project, IconSize::Md, cx))
        .child(div().text_color(theme.foreground).child(SharedString::from(actor_label(&entry.actor))))
        .child(SharedString::from(describe(&entry.change)))
        .child(div().flex_1())
        .child(div().text(Text::Xs, cx).child(SharedString::from(relative_time(now(), entry.at))));
    match &entry.change {
        Change::Comment { text } => v_flex()
            .gap_1()
            .child(line)
            .child(div().px_3().py_2().rounded_md().bg(theme.secondary).child(SharedString::from(text.clone())))
            .into_any_element(),
        _ => line.into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_reads_as_words() {
        assert_eq!(
            describe(&Change::Status { from: Status::ToDo, to: Status::InProgress, cause: None }),
            "moved it to In progress"
        );
        let assigned = Change::Set {
            field: ar_tasks::history::Field::Assignee,
            from: serde_json::Value::Null,
            to: serde_json::json!({"type": "agent", "kind": "claude"}),
        };
        assert_eq!(describe(&assigned), "set the assignee to claude");
    }
}
