//! A ticket's plan is a document like any other: it's listed with the ticket's
//! documents and opens on the document page, whose header has Approve and
//! Send back while the plan's newest version is proposed. The operator writes
//! a ticket's plan with New plan. See `ar_tasks::plan`.

use gpui::{
    AnyElement, AppContext as _, Context, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::task_detail::section_heading;
use super::workspace::WorkspaceView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::documents::DocId;
use ar_tasks::{Op, Task, TaskId};

/// What to change, being written for a plan version sent back from its document page.
pub struct SendingBack {
    task: TaskId,
    version: u32,
    input: Entity<InputState>,
}

/// The plan a document is, while its newest version waits on a decision: the ticket and the version.
struct Proposed {
    task: TaskId,
    version: u32,
}

impl WorkspaceView {
    /// The documents `task` links, plan included, each opening its document page.
    pub(super) fn documents_section(&self, task: &Task, cx: &mut Context<Self>) -> Option<AnyElement> {
        if task.documents.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let rows: Vec<AnyElement> = task
            .documents
            .iter()
            .map(|link| {
                let key = link.key;
                let title = self.documents.read(cx).summary(key).map_or_else(String::new, |(title, ..)| title);
                h_flex()
                    .id(ElementId::from(("task-document", usize::try_from(key.0).unwrap_or_default())))
                    .role(gpui::Role::Link)
                    .aria_label(SharedString::from(format!("{key} {title}")))
                    .min_h_8()
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(cx.listener(move |this, _, _, cx| this.show_document(key, cx)))
                    .child(icon(IconName::FileText, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(
                        div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(key.to_string())),
                    )
                    .child(div().min_w_0().truncate().child(SharedString::from(title)))
                    .children(link.label.clone().map(|label| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(label))
                    }))
                    .into_any_element()
            })
            .collect();
        Some(
            v_flex()
                .gap_1()
                .text(Text::Sm, cx)
                .child(section_heading("Documents".into(), cx))
                .children(rows)
                .into_any_element(),
        )
    }

    /// New plan, beside Add subtask, for a ticket with no plan.
    pub(super) fn new_plan_button(&self, id: TaskId, cx: &mut Context<Self>) -> Option<Button> {
        self.tasks.tasks().plan(id).is_none().then(|| {
            Button::new("new-plan")
                .icon(icon(IconName::FileText, IconSize::Sm))
                .label("New plan")
                .ghost()
                .small()
                .on_click(cx.listener(move |this, _, _, cx| this.new_plan(id, cx)))
        })
    }

    /// Makes ticket `id`'s plan document, from a heading to write under, and opens it.
    fn new_plan(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let op = Op::WritePlan { id, text: "# Plan\n".into(), request: None, note: None };
        if self.task_op(op, cx).is_none() {
            return;
        }
        if let Some(key) = self.tasks.tasks().plan(id).and_then(|plan| plan.document) {
            self.show_document(key, cx);
        }
    }

    /// The plan the document `key` is, if its newest version waits on a decision.
    fn proposed_plan(&self, key: DocId) -> Option<Proposed> {
        let plan = self.tasks.tasks().plan_records().find(|plan| plan.document == Some(key))?;
        self.tasks.tasks().get(plan.task)?;
        let latest = plan.latest().filter(|version| version.is_proposed())?;
        Some(Proposed { task: plan.task, version: latest.n })
    }

    /// The document page's header, with the plan's decision when the document is a proposed plan.
    pub(super) fn render_documents_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let header = self.documents.read(cx).render_header(cx);
        match self.plan_decision_controls(cx) {
            Some(controls) => h_flex().flex_1().min_w_0().h_full().child(header).child(controls).into_any_element(),
            None => header,
        }
    }

    /// Approve and Send back for the document page's header: only on the document of a
    /// plan whose newest version is proposed.
    pub(super) fn plan_decision_controls(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let key = self.documents.read(cx).open(cx)?;
        let Proposed { task: id, version: n } = self.proposed_plan(key)?;
        let note = self.sending_back.as_ref().filter(|sending| sending.task == id && sending.version == n);
        if let Some(sending) = note {
            return Some(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .pr_3()
                    .child(div().w(px(240.)).child(Input::new(&sending.input).small()))
                    .child(
                        Button::new("send-back-plan")
                            .label("Send back")
                            .accessibility_label("Send the plan back")
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.send_back_plan(cx))),
                    )
                    .child(Button::new("cancel-send-back-plan").label("Cancel").ghost().small().on_click(cx.listener(
                        |this, _, _, cx| {
                            this.sending_back = None;
                            cx.notify();
                        },
                    )))
                    .into_any_element(),
            );
        }
        Some(
            h_flex()
                .flex_none()
                .gap_2()
                .pr_3()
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
                        .on_click(cx.listener(move |this, _, window, cx| this.start_sending_back(id, n, window, cx))),
                )
                .into_any_element(),
        )
    }

    fn start_sending_back(&mut self, task: TaskId, version: u32, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("What to change"));
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.send_back_plan(cx);
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.sending_back = Some(SendingBack { task, version, input });
        cx.notify();
    }

    /// Sends the version back with what was written to change.
    fn send_back_plan(&mut self, cx: &mut Context<Self>) {
        let Some(SendingBack { task: id, version, input }) = self.sending_back.take() else { return };
        let note = Some(input.read(cx).value().trim().to_owned()).filter(|note| !note.is_empty());
        let op = Op::DecidePlan { id, version: Some(version), approve: false, note, by: None };
        if self.task_op(op, cx).is_none() {
            self.sending_back = Some(SendingBack { task: id, version, input });
            return;
        }
        cx.notify();
    }
}
