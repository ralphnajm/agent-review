//! A ticket's Plan on its page, under its description: the version that
//! matters now (the one proposed, else the approved one) as Markdown, where
//! it stands and who wrote it, its earlier versions one click away, and
//! Approve or Send back while it's proposed. The operator writes a plan, or
//! edits it into a new version, in place. See `ar_tasks::plan`.

use std::fmt::Write as _;

use gpui::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState, TextareaState};
use gpui_component::text::TextView;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::board::PageHost;
use super::task_detail::section_heading;
use super::task_files;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_tasks::plan::{Plan, PlanState, PlanVersion};
use ar_tasks::{Op, Task, TaskId};

/// The Plan on the ticket page: which version shows, and what's being written.
#[derive(Default)]
pub struct PlanView {
    /// The version picked to show, of the ticket it's of; the one that matters now otherwise.
    shown: Option<(TaskId, u32)>,
    /// A plan being written, as the ticket's next version.
    editor: Option<(TaskId, Entity<TextareaState>)>,
    /// What to change, being written for a version sent back.
    sending_back: Option<(TaskId, u32, Entity<InputState>)>,
}

impl WorkspaceView {
    /// The Plan section of `task`'s page: its plan, or the one being written.
    /// None without either: Add plan sits beside Add subtask then.
    pub(super) fn plan_section(&self, host: PageHost, task: &Task, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = task.id;
        let editor = self.page(host).plan.editor.as_ref().filter(|(of, _)| *of == id).map(|(_, editor)| editor.clone());
        let section = v_flex().id("task-plan").gap_1().text(Text::Sm, cx);
        if let Some(editor) = editor {
            return Some(
                section
                    .child(section_heading("Plan".into(), cx))
                    .child(Self::plan_editor(host, id, &editor, cx))
                    .into_any_element(),
            );
        }
        let plan = self.tasks.tasks().plan(id)?;
        let shown = self
            .page(host)
            .plan
            .shown
            .filter(|(of, _)| *of == id)
            .and_then(|(_, n)| plan.version(n))
            .or_else(|| plan.current());
        let shown = shown?;
        Some(
            section
                .child(self.plan_heading(host, id, plan, shown, cx))
                .child(div().px_2().text(Text::Base, cx).child(
                    TextView::markdown("task-plan-text", SharedString::from(shown.text.clone())).selectable(true),
                ))
                .children(self.plan_decision(host, id, shown, cx))
                .into_any_element(),
        )
    }

    /// Add plan, beside Add subtask, for a ticket with no plan and none being written.
    pub(super) fn add_plan_button(&self, host: PageHost, id: TaskId, cx: &mut Context<Self>) -> Option<Button> {
        let writing = self.page(host).plan.editor.as_ref().is_some_and(|(of, _)| *of == id);
        (!writing && self.tasks.tasks().plan(id).is_none()).then(|| {
            Button::new("add-plan")
                .icon(icon(IconName::FileText, IconSize::Sm))
                .label("Add plan")
                .ghost()
                .small()
                .on_click(cx.listener(move |this, _, window, cx| this.write_plan(host, id, window, cx)))
        })
    }

    /// The Plan's heading: where the version shown stands, who wrote it and
    /// when; its versions to pick from, and Edit.
    fn plan_heading(
        &self,
        host: PageHost,
        id: TaskId,
        plan: &Plan,
        shown: &PlanVersion,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let color = match shown.state {
            PlanState::Proposed => theme.warning,
            PlanState::Approved => theme.success,
            PlanState::Rejected => theme.danger,
            PlanState::Superseded => theme.muted_foreground,
        };
        let mut facts = format!("by {} · {}", self.actor_name(&shown.author), relative_time(shown.written, now()));
        if let Some(decided) = shown.decided.as_ref().filter(|decided| decided.by != shown.author) {
            let how = if decided.approved { "approved" } else { "sent back" };
            let _ = write!(facts, " · {how} by {}", self.actor_name(&decided.by));
        }
        let versions = (plan.versions.len() > 1).then(|| {
            h_flex().gap_0p5().children(plan.versions.iter().map(|version| {
                let n = version.n;
                let picked = n == shown.n;
                Button::new(("plan-version", n as usize))
                    .label(format!("v{n}"))
                    .accessibility_label(format!("Plan version {n}"))
                    .tooltip(format!("Version {n}, {}", version.state.label().to_lowercase()))
                    .small()
                    .when(picked, ButtonVariants::primary)
                    .when(!picked, ButtonVariants::ghost)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.page_mut(host).plan.shown = Some((id, n));
                        cx.notify();
                    }))
            }))
        });
        h_flex()
            .gap_2()
            .min_w_0()
            .child(section_heading("Plan".into(), cx))
            .child(
                h_flex()
                    .id("task-plan-state")
                    .role(gpui::Role::Status)
                    .aria_label(SharedString::from(format!("Plan v{} {}", shown.n, shown.state.label())))
                    .gap_1()
                    .pb_1()
                    .text_color(color)
                    .child(icon(state_icon(shown.state), IconSize::Sm))
                    .child(SharedString::from(format!("v{} {}", shown.n, shown.state.label()))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pb_1()
                    .truncate()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(facts)),
            )
            .children(versions)
            .children(plan.document.map(|key| {
                // The plan is this document: its key, which opens it in Documents.
                let theme = cx.theme();
                div()
                    .id(("plan-document", usize::try_from(id.0).unwrap_or_default()))
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!("Open {key}")))
                    .flex_none()
                    .px_1p5()
                    .py_0p5()
                    .rounded(theme.radius)
                    .bg(theme.secondary)
                    .text_color(theme.secondary_foreground)
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Xs, cx)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary_hover))
                    .tooltip(move |window, cx| Tooltip::new(format!("Open {key} in Documents")).build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.show_document(key, cx)))
                    .child(SharedString::from(key.to_string()))
            }))
            .child(
                Button::new("edit-plan")
                    .icon(icon(IconName::Pencil, IconSize::Sm))
                    .accessibility_label("Edit plan")
                    .tooltip("Write a new version")
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| this.write_plan(host, id, window, cx))),
            )
            .into_any_element()
    }

    /// Under a version: Approve and Send back while it's proposed (with what
    /// to change, as it's sent back), or what was said as it was sent back.
    fn plan_decision(
        &self,
        host: PageHost,
        id: TaskId,
        shown: &PlanVersion,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let n = shown.n;
        if shown.state == PlanState::Rejected {
            let note = shown.decided.as_ref().and_then(|decided| decided.note.clone())?;
            return Some(
                div()
                    .px_2()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!("Sent back: {note}")))
                    .into_any_element(),
            );
        }
        if !shown.is_proposed() {
            return None;
        }
        let note = self.page(host).plan.sending_back.as_ref().filter(|(of, version, _)| *of == id && *version == n);
        if let Some((_, _, input)) = note {
            return Some(
                h_flex()
                    .gap_2()
                    .px_2()
                    .child(div().flex_1().child(Input::new(input).small()))
                    .child(
                        Button::new("send-back-plan")
                            .label("Send back")
                            .accessibility_label("Send the plan back")
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| this.send_back_plan(host, window, cx))),
                    )
                    .into_any_element(),
            );
        }
        Some(
            h_flex()
                .gap_2()
                .px_2()
                .child(
                    Button::new("approve-plan")
                        .label("Approve")
                        .accessibility_label("Approve the plan")
                        .primary()
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let op = Op::DecidePlan { id, version: Some(n), approve: true, note: None, by: None };
                            this.task_op(op, cx);
                        })),
                )
                .child(
                    Button::new("start-send-back-plan")
                        .label("Send back")
                        .accessibility_label("Send back the plan")
                        .ghost()
                        .small()
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.start_sending_back(host, id, n, window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }

    fn plan_editor(host: PageHost, id: TaskId, editor: &Entity<TextareaState>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        v_flex()
            .gap_1()
            .child(task_files::textarea(editor))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("save-plan")
                            .label("Save version")
                            .primary()
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| this.save_plan(host, window, cx))),
                    )
                    .child(
                        Button::new("cancel-plan")
                            .label("Cancel")
                            .ghost()
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| this.cancel_plan(host, id, window, cx))),
                    )
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child("Ctrl+Enter to save, Esc to cancel"),
                    ),
            )
            .into_any_element()
    }

    /// Opens the plan of ticket `id` for writing its next version, from the version shown.
    pub(super) fn write_plan(&mut self, host: PageHost, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let plan = self.tasks.tasks().plan(id);
        let shown = self.page(host).plan.shown.filter(|(of, _)| *of == id).and_then(|(_, n)| plan?.version(n));
        let text = shown.or_else(|| plan?.current()).map_or_default(|version| version.text.clone());
        let editor = cx.new(|cx| {
            let mut input =
                TextareaState::new(window, cx).auto_grow(6, 30).placeholder("How the work goes, step by step");
            input.set_value(text, window, cx);
            input
        });
        cx.subscribe_in(&editor, window, move |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: true, .. } = event {
                this.save_plan(host, window, cx);
            }
        })
        .detach();
        editor.update(cx, |editor, cx| editor.focus(window, cx));
        self.page_mut(host).plan.editor = Some((id, editor));
        cx.notify();
    }

    /// Saves the plan being written as its ticket's next version; kept open when it's refused.
    fn save_plan(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, editor)) = self.page_mut(host).plan.editor.take() else { return };
        let text = editor.read(cx).value().trim().to_owned();
        let unchanged = self.tasks.tasks().plan(id).and_then(Plan::current).is_some_and(|current| {
            current.text.trim() == text
                && current.state != PlanState::Rejected
                && current.state != PlanState::Superseded
        });
        if !text.is_empty() && !unchanged {
            if self.task_op(Op::WritePlan { id, text, request: None, note: None }, cx).is_none() {
                self.page_mut(host).plan.editor = Some((id, editor));
                return;
            }
            // The new version shows.
            self.page_mut(host).plan.shown = None;
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    /// Drops the plan being written, unsaved.
    pub(super) fn cancel_plan(&mut self, host: PageHost, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        if self.page(host).plan.editor.as_ref().is_some_and(|(of, _)| *of == id) {
            self.page_mut(host).plan.editor = None;
            self.focus_board(window, cx);
            cx.notify();
        }
    }

    /// Whether a plan is being written or sent back on ticket `id`'s page, for Escape.
    pub(super) fn plan_open(&self, host: PageHost, id: TaskId) -> bool {
        self.page(host).plan.editor.as_ref().is_some_and(|(of, _)| *of == id)
            || self.page(host).plan.sending_back.as_ref().is_some_and(|(of, ..)| *of == id)
    }

    /// Closes what's being written on ticket `id`'s Plan.
    pub(super) fn close_plan(&mut self, host: PageHost, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_plan(host, id, window, cx);
        if self.page_mut(host).plan.sending_back.take_if(|(of, ..)| *of == id).is_some() {
            self.focus_board(window, cx);
            cx.notify();
        }
    }

    fn start_sending_back(&mut self, host: PageHost, id: TaskId, n: u32, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("What to change"));
        cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.send_back_plan(host, window, cx);
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.page_mut(host).plan.sending_back = Some((id, n, input));
        cx.notify();
    }

    /// Sends the version back with what was written to change.
    fn send_back_plan(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, n, input)) = self.page_mut(host).plan.sending_back.take() else { return };
        let note = Some(input.read(cx).value().trim().to_owned()).filter(|note| !note.is_empty());
        if self.task_op(Op::DecidePlan { id, version: Some(n), approve: false, note, by: None }, cx).is_none() {
            self.page_mut(host).plan.sending_back = Some((id, n, input));
            return;
        }
        self.focus_board(window, cx);
        cx.notify();
    }
}

fn state_icon(state: PlanState) -> IconName {
    match state {
        PlanState::Proposed => IconName::CircleDot,
        PlanState::Approved => IconName::CircleCheck,
        PlanState::Rejected => IconName::CircleX,
        PlanState::Superseded => IconName::CircleDashed,
    }
}
