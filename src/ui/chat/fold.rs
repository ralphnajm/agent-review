//! Runs of finished reads and searches fold into one row, such as "Read 5
//! files, searched 2 times", which opens to the calls.

use std::ops::Range;

use gpui::{
    App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div,
};
use gpui_component::{ActiveTheme as _, h_flex};

use super::ChatView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::ToolKind;
use ar_agents::transcript::{Item, ToolStatus};

/// The fewest calls that fold.
const FOLDS_FROM: usize = 2;

/// Whether the item folds with its neighbours: a finished read or search.
fn folds(item: &Item) -> bool {
    matches!(item, Item::Tool(tool)
        if matches!(tool.kind, ToolKind::Read | ToolKind::Search)
            && tool.status == ToolStatus::Done
            && tool.subagent.is_none())
}

/// The run of folding calls the item at `index` is in, if it is in one.
pub(super) fn run_at(items: &[Item], index: usize) -> Option<Range<usize>> {
    if !items.get(index).is_some_and(folds) {
        return None;
    }
    let start = items[..index].iter().rposition(|item| !folds(item)).map_or(0, |at| at + 1);
    let end = items[index..].iter().position(|item| !folds(item)).map_or(items.len(), |at| index + at);
    (end - start >= FOLDS_FROM).then_some(start..end)
}

/// What a run of calls did, in a few words: "Read 3 files, searched 2 times".
pub(super) fn label(items: &[Item]) -> String {
    let count = |kind| items.iter().filter(|item| matches!(item, Item::Tool(tool) if tool.kind == kind)).count();
    let (files, lookups) = (count(ToolKind::Read), count(ToolKind::Search));
    let read = match files {
        0 => None,
        1 => Some("read 1 file".to_owned()),
        n => Some(format!("read {n} files")),
    };
    let searched = match lookups {
        0 => None,
        1 => Some("searched once".to_owned()),
        n => Some(format!("searched {n} times")),
    };
    let text = [read, searched].into_iter().flatten().collect::<Vec<_>>().join(", ");
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

impl ChatView {
    /// Opens or closes the run of calls starting at `start`.
    fn unfold(&mut self, run: Range<usize>, cx: &mut Context<Self>) {
        if !self.unfolded.remove(&run.start) {
            self.unfolded.insert(run.start);
        }
        self.scroller.update(cx, |scroller, cx| scroller.remeasure_items(run, cx));
        cx.notify();
    }
}

/// The row a run of calls folds into; the whole row opens or closes it.
pub(super) fn render_header(
    run: Range<usize>,
    items: &[Item],
    open: bool,
    view: &Entity<ChatView>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let view = view.clone();
    h_flex()
        .id(("fold", run.start))
        .gap_2()
        .min_h(gpui::px(28.))
        .cursor_pointer()
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
        .hover(|style| style.text_color(theme.foreground))
        .child(icon(IconName::Search, IconSize::Sm))
        .child(SharedString::from(label(&items[run.clone()])))
        .child(div().flex_1())
        .child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.unfold(run.clone(), cx)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::transcript::Tool;

    fn tool(kind: ToolKind, status: ToolStatus) -> Item {
        Item::Tool(Box::new(Tool {
            id: String::new(),
            name: "Read".into(),
            kind,
            summary: String::new(),
            status,
            output: None,
            label: String::new(),
            server: None,
            input: String::new(),
            subagent: None,
            asked: None,
        }))
    }

    #[test]
    fn folds_runs_of_finished_reads_and_searches() {
        let items = vec![
            Item::Agent { text: "Looking".into(), at: None },
            tool(ToolKind::Read, ToolStatus::Done),
            tool(ToolKind::Search, ToolStatus::Done),
            tool(ToolKind::Read, ToolStatus::Done),
            tool(ToolKind::Edit, ToolStatus::Done),
            tool(ToolKind::Read, ToolStatus::Done),
            tool(ToolKind::Read, ToolStatus::Running),
        ];
        assert_eq!(run_at(&items, 2), Some(1..4));
        assert_eq!(run_at(&items, 1), Some(1..4));
        assert_eq!(run_at(&items, 4), None);
        // One alone, or with one still running, stays as it is.
        assert_eq!(run_at(&items, 5), None);
        assert_eq!(label(&items[1..4]), "Read 2 files, searched once");
        assert_eq!(label(&items[2..3]), "Searched once");
    }
}
