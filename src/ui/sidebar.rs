//! The sidebar: the projects, and under the open one, its threads.

use std::path::{Path, PathBuf};

use gpui::{
    App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use crate::clock::now;
use crate::ui::board::Rail;
use crate::ui::chat::activity_orb;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::WorkspaceView;
use ar_agents::StepStatus;
use ar_orbs::OrbSize;
use ar_store::threads::{ThreadMeta, ThreadState, relative_time};

pub(super) const WIDTH: f32 = 248.;

impl WorkspaceView {
    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let active = self.workspace.active().map(Path::to_path_buf);
        let projects = self
            .workspace
            .projects()
            .iter()
            .enumerate()
            .map(|(index, project)| {
                let is_active = active.as_deref() == Some(project.as_path());
                let name =
                    project.file_name().map_or_else(|| project.display().to_string(), |n| n.to_string_lossy().into());
                let (open_project, new_project, remove_project) = (project.clone(), project.clone(), project.clone());
                let settings_project = project.clone();
                let settings_open = self
                    .project_settings
                    .as_ref()
                    .is_some_and(|settings| settings.read(cx).project() == project.as_path());
                let row = h_flex()
                    .id(("project", index))
                    .mx_1()
                    .pl_2()
                    .pr_1()
                    .h_8()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .on_click(cx.listener(move |this, _, window, cx| this.show_project(&open_project, window, cx)))
                    .child(
                        icon(if is_active { IconName::FolderOpen } else { IconName::Folder }, IconSize::Md)
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(is_active, |this| this.font_weight(FontWeight::SEMIBOLD))
                            .child(SharedString::from(name)),
                    )
                    .child(
                        Button::new(("project-settings", index))
                            .icon(icon(IconName::Settings, IconSize::Sm))
                            .ghost()
                            .small()
                            .selected(settings_open)
                            .tooltip("Settings")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_settings(&settings_project, cx);
                            })),
                    )
                    .child(
                        Button::new(("new-thread", index))
                            .icon(icon(IconName::SquarePen, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("New thread")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.new_thread(&new_project, window, cx);
                            })),
                    )
                    .child(
                        Button::new(("remove-project", index))
                            .icon(icon(IconName::X, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Remove from the list")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.remove_project(&remove_project, window, cx);
                            })),
                    );
                v_flex().child(row).when(is_active, |this| this.child(self.render_threads(project, cx)))
            })
            .collect::<Vec<_>>();

        let rail = self.render_rail(cx).into_any_element();
        let body = if self.board.rail == Rail::Tasks {
            v_flex()
                .id("task-views")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.render_task_views(cx))
                .into_any_element()
        } else if self.board.rail == Rail::Bots {
            v_flex()
                .id("bot-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.render_bot_list(cx))
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .min_h_0()
                .gap_1()
                .child(
                    h_flex()
                        .pl_3()
                        .pr_2()
                        .justify_between()
                        .child(div().text(Text::Sm, cx).text_color(theme.muted_foreground).child("Projects"))
                        .child(
                            Button::new("add-project")
                                .icon(icon(IconName::FolderPlus, IconSize::Sm))
                                .ghost()
                                .small()
                                .tooltip("Add project")
                                .on_click(cx.listener(|_, _, window, cx| Self::add_project(window, cx))),
                        ),
                )
                .child(v_flex().id("projects").flex_1().min_h_0().overflow_y_scroll().gap_0p5().children(projects))
                .into_any_element()
        };
        v_flex()
            .w(px(WIDTH))
            .flex_none()
            .h_full()
            .py_2()
            .gap_1()
            .text(Text::Sm, cx)
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(rail)
            .child(div().h_1())
            .child(body)
    }

    /// The threads of `project`, newest first, with the open one marked.
    fn render_threads(&self, project: &PathBuf, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        // An open thread's state is its chat's; the others', as saved.
        let state_of = |thread: &ThreadMeta, cx: &App| {
            self.runners.get(&thread.id).map_or(thread.state, |runner| runner.read(cx).state())
        };
        let (active, archived): (Vec<_>, Vec<_>) =
            self.workspace.threads(project).iter().partition(|thread| state_of(thread, cx) != ThreadState::Done);
        let mut rows = Vec::new();
        for (index, thread) in active.iter().enumerate() {
            rows.push(self.render_thread(project, thread, index, cx));
        }
        // A new thread has no row until its first message; show where it is.
        let draft = self.open_chat(project).is_some_and(|chat| chat.read(cx).runner().read(cx).meta(cx).is_none());
        let archive_open = self.archive_open.contains(project);
        let mut done_rows = Vec::new();
        if archive_open {
            for (index, thread) in archived.iter().enumerate() {
                done_rows.push(self.render_thread(project, thread, 1000 + index, cx));
            }
        }
        let archive = (!archived.is_empty()).then(|| {
            let toggle = project.clone();
            let header = h_flex()
                .id("archive")
                .mx_1()
                .pl_8()
                .pr_2()
                .h_7()
                .gap_1p5()
                .rounded_md()
                .cursor_pointer()
                .text_color(theme.muted_foreground)
                .hover(|style| style.bg(theme.sidebar_accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.archive_open.remove(&toggle) {
                        this.archive_open.insert(toggle.clone());
                    }
                    cx.notify();
                }))
                .child(icon(IconName::Archive, IconSize::Sm))
                .child("Done")
                .child(div().text(Text::Xs, cx).child(SharedString::from(archived.len().to_string())))
                .child(div().flex_1())
                .child(icon(if archive_open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm));
            v_flex().gap_0p5().child(header).children(done_rows)
        });
        v_flex()
            .gap_0p5()
            .when(draft, |this| {
                this.child(
                    h_flex()
                        .mx_1()
                        .pl_8()
                        .pr_2()
                        .h_7()
                        .rounded_md()
                        .bg(theme.sidebar_accent)
                        .text_color(theme.muted_foreground)
                        .child("New thread"),
                )
            })
            .children(rows)
            .children(archive)
    }

    /// One thread's row: its title, branch, state and age, and a button to mark it done.
    fn render_thread(
        &self,
        project: &PathBuf,
        thread: &ThreadMeta,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let is_open = self.open.get(project).map(String::as_str) == Some(thread.id.as_str());
        let runner = self.runners.get(&thread.id);
        let state = runner.map_or(thread.state, |runner| runner.read(cx).state());
        let activity = runner.and_then(|runner| runner.read(cx).activity());
        let plan = runner.map_or_else(|| thread.plan.clone(), |runner| runner.read(cx).plan().to_vec());
        // A thread on another branch than the project's shows it.
        let project_branch = self.folders.get(project).and_then(|folder| folder.read(cx).info.branch.clone());
        let branch = runner
            .map_or_else(|| thread.branch.clone(), |runner| runner.read(cx).folder().read(cx).info.branch.clone());
        let branch = branch.filter(|branch| Some(branch) != project_branch.as_ref());
        let group: SharedString = format!("thread-{index}").into();
        let (open_project, open_id) = (project.clone(), thread.id.clone());
        let (done_project, done_id) = (project.clone(), thread.id.clone());
        let marker = match state {
            ThreadState::Interrupted => Some(icon(IconName::CircleAlert, IconSize::Sm).text_color(theme.warning)),
            ThreadState::Failed => Some(icon(IconName::CircleX, IconSize::Sm).text_color(theme.danger)),
            ThreadState::NeedsReview => Some(icon(IconName::Eye, IconSize::Sm).text_color(theme.primary)),
            _ => None,
        };
        let task_icon =
            self.thread_task_icon(&ar_tasks::ThreadRef { project: project.clone(), id: thread.id.clone() }, cx);
        let progress = (!plan.is_empty() && state != ThreadState::Done).then(|| {
            let done = plan.iter().filter(|step| step.status == StepStatus::Done).count();
            format!("{done}/{}", plan.len())
        });
        h_flex()
            .id(("thread", index))
            .group(group.clone())
            .mx_1()
            .pl_8()
            .pr_2()
            .h_7()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .when(state == ThreadState::Done, |this| this.text_color(theme.muted_foreground))
            .when(is_open, |this| this.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| this.open_thread(&open_project, &open_id, window, cx)))
            .children(marker)
            .children(task_icon)
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(thread.title.clone())))
            .when_some(branch, |this, branch| {
                this.child(
                    h_flex()
                        .flex_none()
                        .max_w(px(80.))
                        .gap_0p5()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(icon(IconName::GitBranch, IconSize::Sm))
                        .child(div().truncate().child(SharedString::from(branch))),
                )
            })
            .when_some(progress, |this, progress| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_0p5()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(icon(IconName::ListChecks, IconSize::Sm))
                        .child(SharedString::from(progress)),
                )
            })
            .child(match activity {
                // A thread whose agent is working shows its orb instead of its age.
                Some(activity) => orb(("thread-orb", index), activity_orb(activity).0, OrbSize::Small)
                    .tint(theme.primary)
                    .into_any_element(),
                None => div()
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(relative_time(now(), thread.updated)))
                    .into_any_element(),
            })
            .when(state != ThreadState::Done && activity.is_none(), |this| {
                this.child(
                    div().flex_none().opacity(0.).group_hover(group, |style| style.opacity(1.)).child(
                        Button::new(("mark-done", index))
                            .icon(icon(IconName::CircleCheck, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Mark done")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.mark_done(&done_project, &done_id, window, cx);
                            })),
                    ),
                )
            })
            .into_any_element()
    }
}
