//! The message box, its attachments, and what shows above it: the welcome, the plan, readiness.

use super::mention::render_chip;
use super::{COLUMN, COMPOSER_RADIUS, ChatView, Pending, TOOL_RADIUS};
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    App, ClipboardEntry, Context, ExternalPaths, FontWeight, ImageFormat, ImageSource, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, div, img, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Paste, Textarea};
use gpui_component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};

use crate::agents;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::pasted_paths;
use ar_agents::{Attachment, Image, Readiness, StepStatus};

impl ChatView {
    /// What shows above the message box before the first message.
    pub(super) fn render_welcome(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let agent = self.agents.get(self.active(cx));
        let name = agent.map_or("the agent", |agent| agent.kind.name());
        v_flex()
            .items_center()
            .gap_2()
            .when_some(agent, |this, agent| {
                this.child(
                    div()
                        .size_12()
                        .mb_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(theme.secondary)
                        .child(agent_icon(agent.kind).size(IconSize::Xl.px())),
                )
            })
            .child(
                div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(format!("Start a chat with {name}"))),
            )
            .child(
                div()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child("Ask it to inspect code, explain output or make a change."),
            )
    }

    /// The agent's plan, above the message box: its steps and how far along it is.
    fn render_plan(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let plan = self.transcript(cx).plan.clone();
        if plan.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let done = plan.iter().filter(|step| step.status == StepStatus::Done).count();
        let header = h_flex()
            .id("plan-header")
            .gap_2()
            .cursor_pointer()
            .text(Text::Sm, cx)
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan_folded = !this.plan_folded;
                cx.notify();
            }))
            .child(icon(IconName::ListChecks, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().font_weight(FontWeight::MEDIUM).child("Plan"))
            .child(div().text_color(theme.muted_foreground).child(SharedString::from(format!("{done}/{}", plan.len()))))
            .child(div().flex_1())
            .child(
                icon(if self.plan_folded { IconName::ChevronUp } else { IconName::ChevronDown }, IconSize::Sm)
                    .text_color(theme.muted_foreground),
            );
        let steps = v_flex().gap_1().children(plan.iter().map(|step| {
            let (glyph, color) = match step.status {
                StepStatus::Pending => (IconName::Circle, theme.muted_foreground),
                StepStatus::InProgress => (IconName::CircleDot, theme.primary),
                StepStatus::Done => (IconName::CircleCheck, theme.success),
            };
            h_flex()
                .gap_2()
                .text(Text::Sm, cx)
                .when(step.status == StepStatus::Done, |this| this.text_color(theme.muted_foreground))
                .child(icon(glyph, IconSize::Sm).text_color(color))
                .child(SharedString::from(step.text.clone()))
        }));
        Some(
            v_flex()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.border)
                .child(header)
                .when(!self.plan_folded, |this| this.child(steps)),
        )
    }

    /// Why the thread's agent can't be used, and what to do, if it can't.
    fn render_readiness(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let agent = self.agents.get(self.active(cx))?;
        let name = agent.kind.name();
        if !self.agent_enabled(cx) {
            let theme = cx.theme();
            return Some(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(TOOL_RADIUS))
                    .border_1()
                    .border_color(theme.warning)
                    .text(Text::Sm, cx)
                    .child(icon(IconName::TriangleAlert, IconSize::Md).text_color(theme.warning))
                    .child(div().flex_1().child(SharedString::from(format!("{name} is disabled."))))
                    .child(
                        Button::new("enable-agent")
                            .label("Enable it in Settings")
                            .small()
                            .outline()
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::ui::OpenSettings), cx)),
                    )
                    .into_any_element(),
            );
        }
        let message = match self.catalog.read(cx).readiness.get(&agent.kind)? {
            Readiness::Ready | Readiness::Unknown(_) => return None,
            Readiness::SignedOut { command } => {
                format!("{name} isn't signed in. Run `{command}` in a terminal, then send your message.")
            }
            Readiness::Unsupported { version, minimum } => {
                format!(
                    "{name} {version} is too old for Agent Hub, which needs {minimum} or newer. Update it, then reopen the app."
                )
            }
        };
        let theme = cx.theme();
        Some(
            h_flex()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.warning)
                .text(Text::Sm, cx)
                .child(icon(IconName::TriangleAlert, IconSize::Md).text_color(theme.warning))
                .child(SharedString::from(message))
                .into_any_element(),
        )
    }

    /// The message box: the attachments, the text, and its buttons, with
    /// where the agent works below it.
    pub(super) fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let attachments =
            h_flex().flex_wrap().gap_2().children(self.attachments.iter().enumerate().map(|(index, pending)| {
                let remove = Button::new(("remove-attachment", index))
                    .icon(icon(IconName::X, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Remove")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.attachments.remove(index);
                        this.draft_changed(cx);
                        cx.notify();
                    }));
                let thumbnail = match &pending.preview {
                    Some(preview) => img(preview.clone()).size_8().rounded_sm().into_any_element(),
                    None => icon(IconName::File, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
                };
                h_flex()
                    .gap_1p5()
                    .pl_1p5()
                    .pr_0p5()
                    .py_1()
                    .max_w(px(220.))
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text(Text::Sm, cx)
                    .child(thumbnail)
                    .child(div().min_w_0().truncate().child(SharedString::from(pending.attachment.label())))
                    .child(remove)
            }));

        // Before its first message, a thread can start in a worktree of its own.
        let thread = self.thread(cx);
        let in_worktree = thread.in_worktree;
        let can_branch = thread.transcript.items.is_empty()
            && thread.transcript.session_id.is_none()
            && thread.agent_kind().and_then(agents::adapter).is_some_and(ar_agents::Adapter::worktrees);
        let worktree = can_branch.then(|| {
            Button::new("worktree")
                .icon(icon(IconName::GitBranch, IconSize::Md))
                .label("Worktree")
                .ghost()
                .rounded_full()
                .selected(in_worktree)
                .tooltip(if in_worktree { "Works in a new worktree" } else { "Work in a new worktree" })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.runner.update(cx, |runner, cx| {
                        runner.in_worktree = !runner.in_worktree;
                        cx.notify();
                    });
                }))
        });
        let toolbar = h_flex()
            .justify_between()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("attach")
                            .icon(icon(IconName::Plus, IconSize::Lg))
                            .ghost()
                            .rounded_full()
                            .tooltip("Attach files")
                            .on_click(cx.listener(|_, _, _, cx| Self::pick_files(cx))),
                    )
                    .children(worktree),
            )
            .child(h_flex().gap_1().children(self.render_model_picker(cx)).children(self.render_context(cx)).child(
                // While the agent works, the send button stops it; with a message
                // written, Stop steps aside and Send queues the message.
                {
                    let busy = self.transcript(cx).busy && self.thread(cx).has_session();
                    let can_send = self.can_send(cx);
                    let stop = busy.then(|| {
                        let stop = Button::new("stop")
                            .icon(icon(IconName::Square, IconSize::Md))
                            .rounded_full()
                            .tooltip("Stop")
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)));
                        if can_send { stop.ghost() } else { stop.primary() }
                    });
                    let send = (!busy || can_send).then(|| {
                        Button::new("send")
                            .icon(icon(IconName::ArrowUp, IconSize::Lg))
                            .primary()
                            .rounded_full()
                            .tooltip(if busy { "Send after this turn" } else { "Send" })
                            .disabled(!can_send)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                    });
                    h_flex().gap_1().children(stop).children(send)
                },
            ));

        v_flex()
            .w_full()
            .max_w(px(COLUMN))
            .mx_auto()
            .px_4()
            .pb_3()
            .gap_1p5()
            .children(self.render_readiness(cx))
            .children(self.render_plan(cx))
            .children(self.render_paused(cx))
            .children(self.render_waiting(cx))
            .children(self.render_mention(cx))
            .when(self.thread(cx).is_done(), |composer| {
                composer.child(
                    h_flex()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(theme.muted)
                        .text(Text::Sm, cx)
                        .text_color(theme.muted_foreground)
                        .child(icon(IconName::Archive, IconSize::Sm))
                        .child("Done. Send a message to reopen."),
                )
            })
            .child(
                v_flex()
                    .id("composer")
                    .relative()
                    .gap_1()
                    .p_2()
                    .rounded(px(COMPOSER_RADIUS))
                    .border_1()
                    // A quiet accent edge while the agent works.
                    .border_color(if self.transcript(cx).busy { theme.primary.opacity(0.55) } else { theme.input })
                    .bg(theme.muted)
                    .capture_action(cx.listener(Self::paste))
                    // While the `@` picker is open, it takes the keys that move through it.
                    .capture_action(cx.listener(Self::mention_up))
                    .capture_action(cx.listener(Self::mention_down))
                    .capture_action(cx.listener(Self::mention_enter))
                    .capture_action(cx.listener(Self::mention_tab))
                    .capture_action(cx.listener(Self::mention_escape))
                    .capture_action(cx.listener(Self::history_up))
                    .capture_action(cx.listener(Self::history_down))
                    .capture_action(cx.listener(Self::escape_stops))
                    .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().ring))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.attach_paths(paths.paths().to_vec(), cx);
                    }))
                    .when(!self.attachments.is_empty(), |this| this.child(attachments))
                    .child(Textarea::new(&self.input).appearance(false).large().token(render_chip).on_token_click({
                        let view = cx.entity();
                        move |click, _, cx| {
                            let id = click.token().id().to_string();
                            view.update(cx, |this, cx| this.chip_clicked(&id, cx));
                        }
                    }))
                    .child(toolbar),
            )
    }
}

impl ChatView {
    pub(super) fn attach_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            if self.attachments.iter().any(|pending| pending.attachment == Attachment::Path(path.clone())) {
                continue;
            }
            let is_image = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.to_ascii_lowercase().as_str()));
            let preview = is_image.then(|| ImageSource::from(path.clone()));
            self.attachments.push(Pending { attachment: Attachment::Path(path), preview });
        }
        self.draft_changed(cx);
        cx.notify();
    }

    fn pick_files(cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
        })
        .detach();
    }

    /// Attaches the images and files on the clipboard; leaves other pastes to the message box.
    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        let mut images = Vec::new();
        let mut paths = Vec::new();
        for entry in &item.entries {
            match entry {
                ClipboardEntry::Image(image) => {
                    if let Some(media_type) = media_type(image.format) {
                        images.push((Image { media_type, data: image.bytes.clone() }, Arc::new(image.clone())));
                    }
                }
                ClipboardEntry::ExternalPaths(external) => paths.extend(external.paths().iter().cloned()),
                ClipboardEntry::String(text) => paths.extend(pasted_paths(text.text()).unwrap_or_default()),
            }
        }
        if images.is_empty() && paths.is_empty() {
            return;
        }
        cx.stop_propagation();
        for (image, preview) in images {
            self.attachments.push(Pending { attachment: Attachment::Image(image), preview: Some(preview.into()) });
        }
        self.attach_paths(paths, cx);
    }
}

/// The media type agents know an image of `format` by, if they accept it.
pub(super) fn media_type(format: ImageFormat) -> Option<&'static str> {
    let media_type = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::Webp => "image/webp",
        _ => return None,
    };
    debug_assert!(Image::MEDIA_TYPES.contains(&media_type));
    Some(media_type)
}
