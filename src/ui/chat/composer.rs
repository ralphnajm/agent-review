//! The message box, its attachments, and what shows above it: the welcome, the plan, readiness.

use super::mention::render_chip;
use super::{COLUMN, COMPOSER_RADIUS, ChatView, Pending, TOOL_RADIUS};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, ClipboardEntry, Context, ExternalPaths, FontWeight,
    ImageFormat, ImageSource, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, ease_out_quint, img,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Paste, Textarea};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Disableable as _, Side, Sizable as _, h_flex, v_flex};

use crate::agents;
use crate::runner::ThreadRunner;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sidebar::path_name;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::WorkspaceView;
use ar_agents::transcript::pasted_paths;
use ar_agents::{Attachment, Image, Readiness, StepStatus};
use ar_repo::worktree::Landed;

impl ChatView {
    /// Keep a new chat's box centered until its first message. Animate only
    /// if the centered box was already visible in this chat.
    pub(super) fn composer_space(started: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let id = cx.entity_id();
        let centered = window.use_keyed_state(("composer-centered", id), cx, |_, _| !started);
        let space = div().flex_basis(px(0.)).flex_grow(1.);
        if !started {
            if !*centered.read(cx) {
                centered.update(cx, |centered, _| *centered = true);
            }
            return space.into_any_element();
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

    /// The repo's own items in its chip's menu: its settings, and taking it off the list.
    fn repo_items(menu: PopupMenu, workspace: Option<gpui::WeakEntity<WorkspaceView>>, project: PathBuf) -> PopupMenu {
        let (settings, remove) = ((workspace.clone(), project.clone()), (workspace, project));
        menu.item(PopupMenuItem::new("Repo settings").icon(icon(IconName::Settings, IconSize::Sm)).on_click(
            move |_, window, cx| {
                if let Some(workspace) = settings.0.as_ref().and_then(gpui::WeakEntity::upgrade) {
                    workspace.update(cx, |this, cx| this.toggle_settings(&settings.1, window, cx));
                }
            },
        ))
        .item(PopupMenuItem::new("Remove repo").icon(icon(IconName::X, IconSize::Sm)).on_click(
            move |_, window, cx| {
                if let Some(workspace) = remove.0.as_ref().and_then(gpui::WeakEntity::upgrade) {
                    workspace.update(cx, |this, cx| this.remove_project(&remove.1, window, cx));
                }
            },
        ))
    }

    /// Before the first message, the chip that picks the chat's repo among
    /// those open, or adds one.
    fn render_repo_picker(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let name = path_name(&self.cwd);
        let (workspace, project) = (self.workspace.clone(), self.cwd.clone());
        Button::new("workspace-project")
            .secondary()
            .h_7()
            .min_w_0()
            .max_w(px(160.))
            .px_2()
            .flex_shrink_1()
            .accessibility_label(format!("Choose repo: {name}"))
            .tooltip(self.cwd.display().to_string())
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .child(icon(IconName::Folder, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                    .child(div().min_w_0().truncate().child(SharedString::from(name)))
                    .child(icon(IconName::ChevronDown, IconSize::Sm).flex_none().text_color(theme.muted_foreground)),
            )
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let Some(view) = workspace.as_ref().and_then(gpui::WeakEntity::upgrade) else { return menu };
                let repos = view.read(cx).workspace.projects().to_vec();
                let mut menu = menu.check_side(Side::Right);
                for repo in repos {
                    let (view, chosen) = (view.clone(), repo == project);
                    menu = menu.item(
                        PopupMenuItem::new(SharedString::from(path_name(&repo)))
                            .icon(icon(IconName::Folder, IconSize::Sm))
                            .checked(chosen)
                            .on_click(move |_, window, cx| {
                                view.update(cx, |this, cx| this.move_new_chat(&repo, window, cx));
                            }),
                    );
                }
                let add = view.clone();
                let menu = menu.separator().item(
                    PopupMenuItem::new("Add repo…").icon(icon(IconName::FolderPlus, IconSize::Sm)).on_click(
                        move |_, window, cx| {
                            add.update(cx, |_, cx| WorkspaceView::add_repo_to_new_chat(window, cx));
                        },
                    ),
                );
                Self::repo_items(menu, Some(view.downgrade()), project.clone())
            })
    }

    /// The repo and checkout controls beside the attachment button. Before
    /// the first message, the repo and then the branch or a new worktree are
    /// picked; after it, one chip names both and opens the folder in Files.
    fn render_workspace_chips(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let unsent = self.thread(cx).meta(cx).is_none();
        let repo_picker = unsent.then(|| self.render_repo_picker(cx));
        let info = &self.folder.read(cx).info;
        let thread = self.thread(cx);
        let folder_path = info.folder.display().to_string();
        let current_branch = info.branch.clone().unwrap_or_else(|| {
            if info.root.is_some() { "Detached HEAD".to_owned() } else { "Local folder".to_owned() }
        });
        let can_pick = info.root.is_some()
            && thread.transcript.items.is_empty()
            && thread.transcript.session_id.is_none()
            && thread.agent_kind().and_then(agents::adapter).is_some_and(ar_agents::Adapter::worktrees);
        let new_worktree = can_pick && thread.in_worktree;
        let label = if new_worktree {
            "New worktree".to_owned()
        } else if info.worktree_of.is_some() && info.folder != self.cwd {
            info.name()
        } else {
            current_branch.clone()
        };
        // Once sent, the repo is fixed: it shows with the checkout.
        let repo_name = (!unsent).then(|| path_name(&self.cwd));
        let accessible = match &repo_name {
            Some(repo) => format!("Show files: {repo} · {label}"),
            None => format!("{}: {label}", if can_pick { "Choose workspace" } else { "Show files" }),
        };
        let branch = Button::new("workspace-branch")
            .secondary()
            .h_7()
            .min_w_0()
            .max_w(px(if repo_name.is_some() { 280. } else { 184. }))
            .px_2()
            .flex_shrink_1()
            .accessibility_label(accessible)
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .when_some(repo_name, |row, repo| {
                        row.child(icon(IconName::Folder, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                            .child(div().flex_none().max_w(px(120.)).truncate().child(SharedString::from(repo)))
                            .child(div().flex_none().text_color(theme.muted_foreground).child("·"))
                    })
                    .child(icon(IconName::GitBranch, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .child(SharedString::from(label)),
                    )
                    .when(can_pick, |row| {
                        row.child(
                            icon(IconName::ChevronDown, IconSize::Sm).flex_none().text_color(theme.muted_foreground),
                        )
                    }),
            );
        let branch = if can_pick {
            let runner = self.runner.downgrade();
            branch
                .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, _| {
                    let option = |label: SharedString, worktree| {
                        let runner = runner.clone();
                        PopupMenuItem::new(label).checked(new_worktree == worktree).on_click(move |_, _, cx| {
                            let _ = runner.update(cx, |runner, cx| {
                                if runner.transcript.items.is_empty() && runner.transcript.session_id.is_none() {
                                    runner.in_worktree = worktree;
                                    cx.notify();
                                }
                            });
                        })
                    };
                    menu.check_side(Side::Right)
                        .item(
                            option(current_branch.clone().into(), false).icon(icon(IconName::GitBranch, IconSize::Sm)),
                        )
                        .item(option("New worktree".into(), true).icon(icon(IconName::FolderPlus, IconSize::Sm)))
                })
                .into_any_element()
        } else {
            let (workspace, project, view) = (self.workspace.clone(), self.cwd.clone(), cx.weak_entity());
            div()
                .id("workspace-menu")
                .min_w_0()
                .flex_shrink_1()
                .child(branch.tooltip(folder_path).on_click(cx.listener(|this, _, _, cx| this.show_files(cx))))
                // Its menu: the repo's settings, beside showing the files.
                .context_menu(move |menu, _, _| {
                    let view = view.clone();
                    let menu = menu.item(
                        PopupMenuItem::new("Show files").icon(icon(IconName::Folder, IconSize::Sm)).on_click(
                            move |_, _, cx| {
                                let _ = view.update(cx, ChatView::show_files);
                            },
                        ),
                    );
                    Self::repo_items(menu.separator(), workspace.clone(), project.clone())
                })
                .into_any_element()
        };
        h_flex().min_w_0().gap_1().children(repo_picker).child(branch)
    }

    /// Opens the panel on the workspace's files.
    fn show_files(&mut self, cx: &mut Context<Self>) {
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
        // The agent's questions take the message box's place while they wait,
        // and what shows above it steps aside; both come back as they were.
        let questionnaire = self.render_questionnaire(window, cx);
        let answering = questionnaire.is_some();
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

        let thread = self.thread(cx);
        let can_mark_done = !thread.is_done() && !thread.transcript.items.is_empty() && !thread.transcript.busy;
        let landed = thread.removable_worktree().map(|landed| match landed {
            Landed::Merged(base) => format!("Remove worktree (merged into {base})"),
            Landed::Pushed => "Remove worktree (pushed)".to_owned(),
        });
        let mark_done = can_mark_done.then(|| {
            Button::new("mark-done")
                .icon(icon(IconName::CircleCheck, IconSize::Md))
                .ghost()
                .tooltip("Mark done")
                .on_click(cx.listener(|this, _, _, cx| this.mark_done(cx)))
        });
        let remove_worktree = landed.map(|tooltip| {
            Button::new("remove-worktree")
                .icon(icon(IconName::FolderX, IconSize::Md))
                .ghost()
                .tooltip(tooltip)
                .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::remove_worktree)))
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
                            .on_click(cx.listener(|_, _, _, cx| Self::pick_files(cx))),
                    )
                    // A bot's home isn't a project: no project or branch there.
                    .when(self.thread(cx).bot.is_none(), |row| row.child(self.render_workspace_chips(cx)))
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
                    .child(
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
            .children(running.map(|pill| div().absolute().bottom_full().left_4().pb_2().child(pill)))
            .children(self.render_readiness(cx))
            .children(self.render_plan(cx))
            .children(self.render_paused(cx))
            .when(!answering, |composer| composer.children(self.render_waiting(cx)).children(self.render_mention(cx)))
            .when(!answering && self.thread(cx).is_done(), |composer| {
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
            .children(questionnaire)
            .when(!answering, |composer| {
                composer.child(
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
                        .child(Textarea::new(&self.input).appearance(false).large().token(render_chip).on_token_click(
                            {
                                let view = cx.entity();
                                move |click, _, cx| {
                                    let id = click.token().id().to_string();
                                    view.update(cx, |this, cx| this.chip_clicked(&id, cx));
                                }
                            },
                        ))
                        .child(toolbar),
                )
            })
    }
}

impl ChatView {
    /// In a bot's own thread, the pill of the tasks it has running, while it has any.
    fn render_running_tasks(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bot = self.thread(cx).bot.as_ref()?.id.clone();
        let workspace = self.workspace.as_ref()?.upgrade()?;
        workspace.update(cx, |workspace, cx| workspace.render_running_tasks(&bot, cx))
    }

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
