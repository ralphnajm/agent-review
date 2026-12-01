//! The thread's header in the title bar.

use super::ChatView;
use super::items::activity_orb;

use gpui::{
    Context, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex};

use crate::runner::ThreadRunner;
use crate::ui::NewThread;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_orbs::OrbSize;
use ar_repo::worktree::Landed;

impl ChatView {
    /// The thread's workspace and branch, and the file viewer's toggle.
    /// The thread's part of the window's top bar: its title, where it works,
    /// its agent and model, and its actions.
    /// `task` is the chip of the thread's task, if it has one.
    pub fn render_header(&self, task: Option<gpui::AnyElement>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let folder = self.folder.read(cx);
        let info = folder.info.clone();
        let changed = folder.changes.files.len();
        let worktree_of =
            info.worktree_of.as_ref().and_then(|main| main.file_name()).map(|name| name.to_string_lossy().into_owned());
        let thread = self.thread(cx);
        let (done, started, busy) = (thread.is_done(), !thread.transcript.items.is_empty(), thread.transcript.busy);
        // A done thread's worktree goes once nothing in it would be lost.
        let landed = thread.removable_worktree().map(|landed| match landed {
            Landed::Merged(base) => format!("Remove worktree (merged into {base})"),
            Landed::Pushed => "Remove worktree (pushed)".to_owned(),
        });
        let title: SharedString = thread.meta(cx).map_or_else(|| "New thread".into(), |meta| meta.title.into());
        // The agent, or its orb while it works, and the model.
        let agent = thread.agent_kind().map(|kind| {
            let mark = match thread.activity() {
                Some(activity) => {
                    orb("header-orb", activity_orb(activity).0, OrbSize::Small).tint(theme.primary).into_any_element()
                }
                None => agent_icon(kind).size(IconSize::Md.px()).into_any_element(),
            };
            let model =
                self.current_model(cx).map_or_else(|| SharedString::from(kind.name()), |model| model.name.into());
            h_flex().flex_none().gap_1p5().child(mark).child(model)
        });
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .pr_2()
            .gap_3()
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .child(
                div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(theme.foreground).child(title),
            )
            .children(task)
            .child(
                // Where it works gives way before the actions on the right.
                h_flex()
                    .min_w_0()
                    .gap_1p5()
                    .child(icon(IconName::Folder, IconSize::Sm).flex_none())
                    .child(div().min_w_0().truncate().child(SharedString::from(info.name())))
                    .when_some(worktree_of, |this, main| {
                        this.child(div().flex_none().child(SharedString::from(format!("worktree of {main}"))))
                    }),
            )
            .when_some(info.branch.clone(), |this, branch| {
                this.child(
                    h_flex()
                        .min_w_0()
                        .gap_1p5()
                        .child(icon(IconName::GitBranch, IconSize::Sm).flex_none())
                        .child(div().min_w_0().truncate().child(SharedString::from(branch))),
                )
            })
            .child(div().flex_1())
            .children(agent)
            .when(done, |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .child(icon(IconName::Archive, IconSize::Sm))
                        .child("Done. A new message reopens it."),
                )
            })
            .when_some(landed, |this, tooltip| {
                this.child(
                    Button::new("remove-worktree")
                        .icon(icon(IconName::FolderX, IconSize::Md))
                        .ghost()
                        .small()
                        .tooltip(tooltip)
                        .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::remove_worktree))),
                )
            })
            .when(!done && started && !busy, |this| {
                this.child(
                    Button::new("mark-done")
                        .icon(icon(IconName::CircleCheck, IconSize::Md))
                        .ghost()
                        .small()
                        .tooltip("Mark done")
                        .on_click(cx.listener(|this, _, _, cx| this.mark_done(cx))),
                )
            })
            .child(
                Button::new("new-thread")
                    .icon(icon(IconName::SquarePen, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip_with_action("New thread", &NewThread, None)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(NewThread))),
            )
            .child(
                Button::new("toggle-files")
                    .icon(icon(IconName::PanelRight, IconSize::Md))
                    .when(changed > 0, |this| this.label(SharedString::from(changed.to_string())))
                    .ghost()
                    .small()
                    .selected(self.show_panel)
                    .tooltip(if self.show_panel { "Hide files" } else { "Show files and changes" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_panel = !this.show_panel;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}
