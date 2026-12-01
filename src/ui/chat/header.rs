//! The thread's header in the title bar.

use super::ChatView;

use gpui::{
    Context, ElementId, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex};

use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, TITLE_BAR_CONTROL_SIZE, Text};
use ar_repo::worktree::Landed;

fn header_button(id: impl Into<ElementId>, glyph: IconName, tip: impl Into<SharedString>) -> Button {
    let tip = tip.into();
    Button::new(id)
        .ghost()
        .with_size(TITLE_BAR_CONTROL_SIZE)
        .size(TITLE_BAR_CONTROL_SIZE)
        .p_0()
        .child(icon(glyph, IconSize::Md))
        .accessibility_label(tip.clone())
        .tooltip(tip)
}

impl ChatView {
    /// The thread's title, workspace and actions, plus the file panel toggle.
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
        let files_tip = if self.show_panel {
            "Hide files".to_owned()
        } else if changed > 0 {
            format!("Show files and changes ({changed})")
        } else {
            "Show files and changes".to_owned()
        };
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .pr_1()
            .gap_2()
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
                    .child(icon(IconName::Folder, IconSize::Md).flex_none())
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
                        .child(icon(IconName::GitBranch, IconSize::Md).flex_none())
                        .child(div().min_w_0().truncate().child(SharedString::from(branch))),
                )
            })
            .when_some(landed, |this, tooltip| {
                this.child(
                    header_button("remove-worktree", IconName::FolderX, tooltip)
                        .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::remove_worktree))),
                )
            })
            .when(!done && started && !busy, |this| {
                this.child(
                    header_button("mark-done", IconName::CircleCheck, "Mark done")
                        .on_click(cx.listener(|this, _, _, cx| this.mark_done(cx))),
                )
            })
            .child(div().flex_1())
            .child(
                header_button("toggle-files", IconName::PanelRight, files_tip)
                    .selected(self.show_panel)
                    .toggled(self.show_panel)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_panel = !this.show_panel;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}
