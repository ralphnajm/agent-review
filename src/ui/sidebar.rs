//! The sidebar: the projects, and under the open one, its threads.

use std::path::{Path, PathBuf};

use gpui::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit_assets::IconName as Lucide;

use crate::core::now;
use crate::core::orbs::OrbSize;
use crate::core::workspace::relative_time;
use crate::ui::chat::activity_orb;
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::WorkspaceView;

const WIDTH: f32 = 248.;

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
                        Icon::new(if is_active { IconName::FolderOpen } else { IconName::Folder })
                            .size(IconSize::Md.px())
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
                        Button::new(("new-thread", index))
                            .icon(Lucide::SquarePen)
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
                            .icon(IconName::Close)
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
            .child(
                h_flex()
                    .pl_3()
                    .pr_2()
                    .justify_between()
                    .child(div().text(Text::Sm, cx).text_color(theme.muted_foreground).child("Projects"))
                    .child(
                        Button::new("add-project")
                            .icon(Lucide::FolderPlus)
                            .ghost()
                            .small()
                            .tooltip("Add project")
                            .on_click(cx.listener(|_, _, window, cx| Self::add_project(window, cx))),
                    ),
            )
            .child(v_flex().id("projects").flex_1().min_h_0().overflow_y_scroll().gap_0p5().children(projects))
    }

    /// The threads of `project`, newest first, with the open one marked.
    fn render_threads(&self, project: &PathBuf, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let open = self.open.get(project).cloned();
        let project_branch = self.folders.get(project).and_then(|folder| folder.read(cx).info.branch.clone());
        let now = now();
        let threads = self.workspace.threads(project).iter().enumerate().map(|(index, thread)| {
            let is_open = open.as_deref() == Some(thread.id.as_str());
            let activity = self.chats.get(&thread.id).and_then(|chat| chat.read(cx).activity());
            // A thread on another branch than the project's shows it.
            let branch =
                self.chats.get(&thread.id).map_or_else(|| thread.branch.clone(), |chat| chat.read(cx).branch(cx));
            let branch = branch.filter(|branch| Some(branch) != project_branch.as_ref());
            let (project, id) = (project.clone(), thread.id.clone());
            h_flex()
                .id(("thread", index))
                .mx_1()
                .pl_8()
                .pr_2()
                .h_7()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .when(is_open, |this| this.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
                .hover(|style| style.bg(theme.sidebar_accent))
                .on_click(cx.listener(move |this, _, window, cx| this.open_thread(&project, &id, window, cx)))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(thread.title.clone())))
                .when_some(branch, |this, branch| {
                    this.child(
                        h_flex()
                            .flex_none()
                            .max_w(px(80.))
                            .gap_0p5()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(Lucide::GitBranch).size(IconSize::Sm.px()))
                            .child(div().truncate().child(SharedString::from(branch))),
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
                        .child(SharedString::from(relative_time(now, thread.updated)))
                        .into_any_element(),
                })
        });
        // A new thread has no row until its first message; show where it is.
        let draft = self.open_chat(project).is_some_and(|chat| chat.read(cx).meta(cx).is_none());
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
            .children(threads)
    }
}
