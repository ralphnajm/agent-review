//! The message box, its attachments, and what shows above it: the welcome, the plan, readiness.

use super::mention::{path_chip, render_chip};
use super::workspace_picker::{checkout_label, no_repo_picked};
use super::{COLUMN, COMPOSER_RADIUS, ChatView, TOOL_RADIUS, attached, save_image};
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Context, ExternalPaths, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    ease_out_quint, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::input::{Paste, Textarea};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::runner::ThreadRunner;
use crate::ui::assets::agent_icon;
use crate::ui::attachments::{self, Clipped};
use crate::ui::icons::{IconName, icon};
use crate::ui::sidebar::path_name;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::{Readiness, StepStatus};
use ar_repo::worktree::{Kept, Landed};

impl ChatView {
    /// Keep a new chat's box centered until its first message. Animate only
    /// if the centered box was already visible in this chat.
    pub(super) fn composer_space(
        started: bool,
        recording: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = cx.entity_id();
        let centered = window.use_keyed_state(("composer-centered", id), cx, |_, _| !started);
        let space = div().flex_basis(px(0.)).flex_grow(1.);
        if !started {
            if !*centered.read(cx) {
                centered.update(cx, |centered, _| *centered = true);
            }
            // The recording strip takes room above the box; as much below it keeps the box where it was.
            return space.when(recording, |space| space.pb(px(super::voice::STRIP_HEIGHT))).into_any_element();
        }
        if *centered.read(cx) {
            if window.is_window_active() && crate::ui::settings::prefs(cx).animations {
                return space
                    .with_animation(
                        ("composer-moves-down", id),
                        Animation::new(Duration::from_millis(450)).with_easing(ease_out_quint()),
                        |space, delta| space.flex_grow(1. - delta),
                    )
                    .into_any_element();
            }
            centered.update(cx, |centered, _| *centered = false);
        }
        div().into_any_element()
    }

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

    /// The done thread's worktree, kept because removing it would lose work:
    /// why, with the folder to open and Remove (asking first).
    fn render_kept_worktree(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (folder, kept) = self.thread(cx).kept_worktree(cx)?;
        let theme = cx.theme();
        let text = format!("Worktree kept: {}", kept.describe());
        let runner = self.runner.clone();
        Some(
            h_flex()
                .id("kept-worktree")
                .gap_2()
                .pl_3()
                .pr_1()
                .py_0p5()
                .rounded_md()
                .bg(theme.muted)
                .text(Text::Sm, cx)
                .text_color(theme.muted_foreground)
                .child(icon(IconName::FolderTree, IconSize::Sm).flex_none())
                .child(
                    div()
                        .id("kept-worktree-why")
                        .role(gpui::Role::Label)
                        .aria_value(text.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(text)),
                )
                .child(
                    Button::new("open-kept-worktree")
                        .label("Open folder")
                        .ghost()
                        .small()
                        .on_click(move |_, _, cx| cx.open_with_system(&folder)),
                )
                .child(
                    Button::new("remove-kept-worktree")
                        .label("Remove")
                        .ghost()
                        .small()
                        .on_click(move |_, window, cx| confirm_remove_worktree(runner.clone(), kept, window, cx)),
                ),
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

    /// One chip names the repo and checkout, or says the chat has no repo
    /// (or none picked yet, which is the same). It opens the picker before
    /// the first message and the Files panel once the conversation starts.
    fn render_workspace_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let unsent = self.thread(cx).meta(cx).is_none();
        let info = &self.folder.read(cx).info;
        let folder_path = info.folder.display().to_string();
        let no_repo = ar_store::settings::is_no_repo(&self.cwd);
        let label = if unsent && info.root.is_some() && self.offers_worktrees(cx) && self.thread(cx).in_worktree {
            "New worktree".to_owned()
        } else {
            checkout_label(info, &self.cwd)
        };
        let repo = path_name(&self.cwd);
        let action = if unsent { "Choose workspace" } else { "Show files" };
        let (accessible, tooltip) = if no_repo {
            // Before any pick, the chip asks for one; sending without one is the same as no repo.
            let label = if unsent && !no_repo_picked() { "Choose repo" } else { "No repo" };
            (format!("{action}: {label}"), label.to_owned())
        } else {
            (format!("{action}: {repo} · {label}"), folder_path)
        };
        let place = if no_repo {
            let shown = if unsent && !no_repo_picked() { "Choose repo" } else { "No repo" };
            h_flex()
                .min_w_0()
                .gap_1p5()
                .text(Text::Sm, cx)
                .child(icon(IconName::FolderX, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                .child(div().min_w_0().truncate().child(shown))
        } else {
            h_flex()
                .min_w_0()
                .gap_1p5()
                .text(Text::Sm, cx)
                .child(icon(IconName::Folder, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                .child(div().min_w_0().max_w(px(120.)).truncate().child(SharedString::from(repo)))
                .child(div().flex_none().text_color(theme.muted_foreground).child("·"))
                .child(icon(IconName::GitBranch, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .child(SharedString::from(label)),
                )
        };
        let chip = Button::new("workspace-chip")
            .secondary()
            .h_7()
            .min_w_0()
            .max_w(px(280.))
            .px_2()
            .flex_shrink_1()
            .accessibility_label(accessible)
            .tooltip(tooltip)
            .child(place.when(unsent, |row| {
                row.child(icon(IconName::ChevronDown, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
            }));
        if unsent {
            return self.render_workspace_picker(chip, cx);
        }
        let view = cx.weak_entity();
        div()
            .id("workspace-menu")
            .min_w_0()
            .flex_shrink_1()
            .child(chip.on_click(cx.listener(|this, _, _, cx| this.show_files(cx))))
            .context_menu(move |menu, _, _| {
                let view = view.clone();
                menu.item(PopupMenuItem::new("Show files").icon(icon(IconName::Folder, IconSize::Sm)).on_click(
                    move |_, _, cx| {
                        let _ = view.update(cx, ChatView::show_files);
                    },
                ))
            })
            .into_any_element()
    }

    /// Opens the panel on the workspace's files.
    pub(super) fn show_files(&mut self, cx: &mut Context<Self>) {
        self.set_panel_open(true, cx);
        self.panel.update(cx, |panel, cx| {
            let mut place = panel.place(false);
            "files".clone_into(&mut place.tab);
            panel.go_to(&place, cx);
        });
    }

    /// The message box: the attachments, the text, and its toolbar.
    pub(super) fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let thread = self.thread(cx);
        let landed = thread.removable_worktree().map(|landed| match landed {
            Landed::Merged(base) => format!("Remove worktree (merged into {base})"),
            Landed::Pushed => "Remove worktree (pushed)".to_owned(),
        });
        let remove_worktree = landed.map(|tooltip| {
            Button::new("remove-worktree")
                .icon(icon(IconName::FolderX, IconSize::Md))
                .ghost()
                .accessibility_label(tooltip.clone())
                .tooltip(tooltip)
                .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::remove_worktree)))
        });
        if thread.is_done() {
            return v_flex()
                .w_full()
                .max_w(px(COLUMN))
                .mx_auto()
                .px_4()
                .pb_3()
                .gap_2()
                .children(self.render_kept_worktree(cx))
                .child(
                    h_flex()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(theme.muted)
                        .text(Text::Sm, cx)
                        .text_color(theme.muted_foreground)
                        .child(icon(IconName::Archive, IconSize::Sm))
                        .child(div().flex_1().child("Done"))
                        .children(remove_worktree)
                        .child(Button::new("reopen-conversation").ghost().small().label("Reopen").on_click(
                            cx.listener(|this, _, window, cx| {
                                this.runner.update(cx, ThreadRunner::reopen);
                                this.focus_input(window, cx);
                            }),
                        )),
                )
                .into_any_element();
        }
        // The agent's questions take the message box's place while they wait,
        // and what shows above it steps aside; both come back as they were.
        let questionnaire = self.render_questionnaire(window, cx);
        let answering = questionnaire.is_some();
        let thread = self.thread(cx);
        let can_mark_done = thread.can_mark_done() && !thread.transcript.items.is_empty();
        let mark_done = can_mark_done.then(|| {
            Button::new("mark-done")
                .icon(icon(IconName::CircleCheck, IconSize::Md))
                .ghost()
                .accessibility_label("Mark done")
                .tooltip("Mark done")
                .on_click(cx.listener(|this, _, _, cx| this.mark_done(cx)))
        });
        let toolbar = h_flex()
            .flex_wrap()
            .gap_1()
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1()
                    .child(
                        Button::new("attach")
                            .icon(icon(IconName::Plus, IconSize::Lg))
                            .ghost()
                            .rounded_full()
                            .tooltip("Attach files")
                            .on_click(cx.listener(|_, _, window, cx| {
                                attachments::pick(window, cx, |this: &mut Self, paths, window, cx| {
                                    this.attach_paths(paths, window, cx);
                                });
                            })),
                    )
                    // A bot's home isn't a project: no project or branch there.
                    .when(self.thread(cx).bot.is_none(), |row| row.child(self.render_workspace_chip(cx)))
                    // The thread's task: its status and title, opening it.
                    .children(self.workspace.as_ref().and_then(gpui::WeakEntity::upgrade).and_then(|workspace| {
                        let runner = self.runner.clone();
                        workspace.update(cx, |workspace, cx| workspace.render_task_chip(&runner, cx))
                    }))
                    .children(mark_done)
                    .children(remove_worktree),
            )
            .child(
                h_flex()
                    .ml_auto()
                    .gap_1()
                    .children(self.render_model_picker(cx))
                    .children(self.render_context(cx))
                    .child(self.render_mic(cx))
                    .child(
                        // One button in one place: while the agent works and the box is empty
                        // it stops the agent; with a message written it sends (or queues) it.
                        // To stop instead, clear the box.
                        {
                            let busy = self.transcript(cx).busy && self.thread(cx).has_session();
                            let can_send = self.can_send(cx);
                            let stop = (busy && !can_send).then(|| {
                                Button::new("stop")
                                    .icon(icon(IconName::Square, IconSize::Md))
                                    .primary()
                                    .rounded_full()
                                    .tooltip("Stop")
                                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                            });
                            let send = (!busy || can_send).then(|| {
                                Button::new("send")
                                    .icon(icon(IconName::ArrowUp, IconSize::Lg))
                                    .primary()
                                    .rounded_full()
                                    .tooltip(if busy && !self.thread(cx).steers() {
                                        "Send after this turn"
                                    } else {
                                        "Send"
                                    })
                                    .disabled(!can_send)
                                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                            });
                            h_flex().gap_1().children(stop).children(send)
                        },
                    ),
            );

        // A bot's tasks running, floating over the conversation's end.
        let running = if answering { None } else { self.render_running_tasks(cx) };
        v_flex()
            .relative()
            .w_full()
            .max_w(px(COLUMN))
            .mx_auto()
            .px_4()
            .pb_3()
            .gap_1p5()
            // Centered over the column; the wrapper takes no clicks, so the
            // conversation on either side of the pill still does.
            .children(running.map(|pill| {
                div().absolute().bottom_full().left_0().right_0().pb_2().flex().justify_center().child(pill)
            }))
            .children(self.render_readiness(cx))
            .children(self.render_plan(cx))
            .children(self.render_paused(cx))
            .when(!answering, |composer| composer.children(self.render_waiting(cx)).children(self.render_mention(cx)))
            .children(questionnaire)
            .when(!answering, |composer| {
                let recording = self.is_recording();
                composer.child(
                    v_flex().children(self.render_voice_strip(cx)).child(
                        v_flex()
                            .id("composer")
                            .relative()
                            .gap_1()
                            .p_2()
                            .rounded(px(COMPOSER_RADIUS))
                            // Its top joins the recording strip.
                            .when(recording, |composer| composer.rounded_t_none().shadow(Self::recording_glow(cx)))
                            .border_1()
                            // A quiet accent edge while the agent works, the full accent while recording.
                            .border_color(if recording {
                                theme.primary
                            } else if self.transcript(cx).busy {
                                theme.primary.opacity(0.55)
                            } else {
                                theme.input
                            })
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
                            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                                this.attach_paths(paths.paths().to_vec(), window, cx);
                            }))
                            .child(
                                Textarea::new(&self.input)
                                    .appearance(false)
                                    .large()
                                    .token({
                                        let view = cx.entity().downgrade();
                                        move |token, _, cx| render_chip(token, view.clone(), cx)
                                    })
                                    .on_token_click({
                                        let view = cx.entity();
                                        move |click, window, cx| {
                                            let id = click.token().id().to_string();
                                            view.update(cx, |this, cx| this.chip_clicked(&id, window, cx));
                                        }
                                    }),
                            )
                            .child(toolbar),
                    ),
                )
            })
            .into_any_element()
    }
}

impl ChatView {
    /// In a bot's own thread, the pill of the tasks it has running, while it has any.
    fn render_running_tasks(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bot = self.thread(cx).bot.as_ref()?.id.clone();
        let workspace = self.workspace.as_ref()?.upgrade()?;
        workspace.update(cx, |workspace, cx| workspace.render_running_tasks(&bot, cx))
    }

    /// Whether the pill of a bot's tasks shows above the message box.
    pub(super) fn has_running_tasks(&self, cx: &App) -> bool {
        let Some(bot) = self.thread(cx).bot.as_ref() else { return false };
        self.workspace
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
            .is_some_and(|workspace| !workspace.read(cx).bot_running_tasks(&bot.id).is_empty())
    }

    /// Attaches the files at `paths` to the message: each a chip at the
    /// cursor, which refers to it in the text (see [`attached`]).
    pub(super) fn attach_paths(
        &mut self,
        paths: impl IntoIterator<Item = PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder = self.folder.read(cx).path().to_path_buf();
        self.input.update(cx, |input, cx| {
            for path in paths {
                let token = if attachments::is_image(&path) {
                    attached::image_token(&path, attached::number_for(&path, input.tokens()))
                } else {
                    path_chip(&folder, &path)
                };
                // A space apart from the words around it.
                let value = input.value();
                if value[..input.cursor()].ends_with(|c: char| !c.is_whitespace()) {
                    input.insert(" ", window, cx);
                }
                if let Err(err) = input.replace_with_token(token, window, cx) {
                    tracing::warn!("Could not add {} to the message: {err:?}", path.display());
                    continue;
                }
                let value = input.value();
                if !value[input.cursor()..].starts_with(char::is_whitespace) {
                    input.insert(" ", window, cx);
                }
            }
            input.focus(window, cx);
        });
        self.draft_changed(cx);
        cx.notify();
    }

    /// Puts a message back in the box, as kept or sent: `text` with its
    /// references to `images` and files as chips. `files` the text doesn't
    /// name, attached before references were written, go at its end.
    pub(super) fn set_message(
        &mut self,
        mut text: String,
        files: &[PathBuf],
        images: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for file in files {
            let shown = file.display().to_string();
            if !text.contains(&shown) {
                if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                    text.push(' ');
                }
                text.push('@');
                text.push_str(&shown);
            }
        }
        let content = attached::with_images(&text, images);
        self.input.update(cx, |input, cx| {
            input.set_value(content, window, cx);
            attachments::cursor_to_end(input, window, cx);
        });
        self.chip_paths(window, cx);
    }

    /// Attaches the images and files on the clipboard, where the cursor is;
    /// leaves other pastes to the message box. A pasted image is kept in the
    /// thread's scratch pad.
    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let clipped = attachments::clipboard(cx);
        if clipped.is_empty() {
            return;
        }
        cx.stop_propagation();
        let folder = self.thread(cx).scratch().join("attachments");
        let mut paths = Vec::new();
        for item in clipped {
            match item {
                Clipped::Image(image) => match save_image(&folder, &image) {
                    Ok(path) => paths.push(path),
                    Err(err) => {
                        let error = format!("Could not keep the image with the thread: {err}");
                        self.runner.update(cx, |runner, cx| runner.show_error(error, cx));
                    }
                },
                Clipped::Path(path) => paths.push(path),
            }
        }
        self.attach_paths(paths, window, cx);
    }
}

/// Asks before removing a done thread's kept worktree, saying what goes with it.
fn confirm_remove_worktree(runner: gpui::Entity<ThreadRunner>, kept: Kept, window: &mut Window, cx: &mut App) {
    let message = match kept {
        Kept::Uncommitted(_) => {
            format!("Its {} will be lost. Its branch and commits stay.", kept.describe())
        }
        Kept::NotLanded(_) => format!("Its {} stay on its branch.", kept.describe()),
        Kept::Detached => "Its commits on no branch will be lost.".to_owned(),
    };
    window.open_dialog(cx, move |dialog, _, cx| {
        let runner = runner.clone();
        dialog
            .title("Remove this worktree?")
            .centered()
            .close_button(false)
            .on_ok(move |_, _, cx| {
                runner.update(cx, ThreadRunner::force_remove_worktree);
                true
            })
            .child(
                div()
                    .id("remove-worktree-message")
                    .role(gpui::Role::Label)
                    .aria_value(message.clone())
                    .text(Text::Sm, cx)
                    .child(SharedString::from(message.clone())),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel-remove-worktree")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("confirm-remove-worktree").label("Remove").danger().on_click(
                        |_, window, cx| {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                        },
                    )),
            )
    });
}
