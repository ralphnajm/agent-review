//! A turn's work: the thoughts and tool calls before the agent's reply, with
//! what it said between them, fold into one row ("Worked for 1m 12s · 8
//! tools") that opens to them in order. The reply shows below it. While the
//! turn runs, the row says so and shows the latest step under it.

use std::ops::Range;
use std::path::Path;

use gpui::{
    App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use super::marks::{duration, render_thinking};
use super::tool::{Place, place, render_tool};
use super::{COLUMN, ChatView};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::Item;

/// The space between the steps of an open turn.
const STEP_GAP: f32 = 12.;

/// What an item is to the turn's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Thought,
    Call,
    /// A call that shows nowhere, such as setting the plan.
    Hidden,
    /// What the agent said between its steps; the last of it, after them, is its reply.
    Said,
}

/// What `item` is to the turn's work; `None` for what shows on its own,
/// which ends the work before it.
fn step(item: &Item) -> Option<Step> {
    match item {
        Item::Thinking { .. } => Some(Step::Thought),
        Item::Agent { .. } => Some(Step::Said),
        Item::Tool(tool) => match place(tool) {
            Place::Work => Some(Step::Call),
            Place::Hidden => Some(Step::Hidden),
            Place::Own => None,
        },
        _ => None,
    }
}

/// A turn's work, folded into one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Worked {
    /// Its items: from the first after the user's message to its last step.
    pub range: Range<usize>,
    /// How many tools it called.
    pub tools: usize,
    /// Whether the turn still runs: its latest step shows under the row.
    pub live: bool,
    /// The step shown while it runs.
    pub latest: usize,
    /// How long the agent worked before it replied, when known.
    pub seconds: Option<u64>,
}

impl Worked {
    /// The row's words: "Worked for 1m 12s · 8 tools", "Working… · 3 tools".
    pub fn label(&self) -> String {
        let tools = match self.tools {
            1 => "1 tool".to_owned(),
            n => format!("{n} tools"),
        };
        match self.seconds {
            _ if self.live => format!("Working… · {tools}"),
            None => format!("Worked · {tools}"),
            Some(0) => format!("Worked briefly · {tools}"),
            Some(seconds) => format!("Worked for {} · {tools}", duration(seconds)),
        }
    }
}

/// The turn's work the item at `index` is in, if it folds: one with at
/// least a tool call. `busy`: whether the agent is working on a turn.
pub(super) fn worked_at(items: &[Item], index: usize, busy: bool) -> Option<Worked> {
    step(items.get(index)?)?;
    let start = items[..index].iter().rposition(|item| step(item).is_none()).map_or(0, |at| at + 1);
    let end = items[index..].iter().position(|item| step(item).is_none()).map_or(items.len(), |at| index + at);
    let last = (start..end).rev().find(|&at| step(&items[at]) != Some(Step::Said))?;
    let range = start..last + 1;
    if !range.contains(&index) {
        return None;
    }
    let tools = items[range.clone()].iter().filter(|item| step(item) == Some(Step::Call)).count();
    if tools == 0 {
        return None;
    }
    let latest =
        range.clone().rev().find(|&at| matches!(step(&items[at]), Some(Step::Call | Step::Thought))).unwrap_or(last);
    // From the user's message to the reply's first words.
    let sent = match start.checked_sub(1).map(|at| &items[at]) {
        Some(Item::User { at, .. }) => *at,
        _ => None,
    };
    let replied = match items.get(range.end) {
        Some(Item::Agent { at, .. }) if range.end < end => *at,
        _ => None,
    };
    let seconds = sent.zip(replied).and_then(|(sent, replied)| u64::try_from(replied - sent).ok());
    Some(Worked { range, tools, live: busy && end == items.len(), latest, seconds })
}

impl ChatView {
    /// Whether the user opened the turn's work, or find shows a match in it.
    pub(super) fn worked_is_open(&self, worked: &Worked, cx: &App) -> bool {
        let start = self.transcript(cx).offset + worked.range.start;
        self.worked_open.contains(&start) || self.find_item().is_some_and(|item| worked.range.contains(&item))
    }

    /// Opens or closes the turn's work in `range`, as the thread keeps it.
    fn toggle_worked(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let start = self.transcript(cx).offset + range.start;
        if !self.worked_open.remove(&start) {
            self.worked_open.insert(start);
        }
        self.save_worked_open();
        self.scroller.update(cx, |scroller, cx| scroller.remeasure_items(range, cx));
        cx.notify();
    }

    /// Keeps which turns are open with the app's UI state.
    pub(super) fn save_worked_open(&self) {
        let (id, open) = (self.id.clone(), self.worked_open.clone());
        crate::ui::places::store().update_debounced(|state| {
            if open.is_empty() {
                state.worked_open.remove(&id);
            } else {
                state.worked_open.insert(id, open);
            }
        });
    }
}

/// The row the turn's work folds into; the whole row opens or closes it.
fn render_header(worked: &Worked, open: bool, view: &Entity<ChatView>, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (view, range) = (view.clone(), worked.range.clone());
    h_flex()
        .id(("worked", worked.range.start))
        .gap_1p5()
        .min_h(px(28.))
        .cursor_pointer()
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
        .hover(|style| style.text_color(theme.foreground))
        .child(icon(IconName::ListTree, IconSize::Sm))
        .child(SharedString::from(worked.label()))
        .child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.toggle_worked(range.clone(), cx)))
}

/// The item at `index`, in the turn's work `worked`: the row on its first
/// item; the steps under it, with a line beside them, while it's open; and
/// only the latest step while it's closed and the turn runs.
pub(super) fn render(
    item: &Item,
    index: usize,
    worked: &Worked,
    cwd: &Path,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let open = view.read(cx).worked_is_open(worked, cx);
    let first = index == worked.range.start;
    let shows_latest = !open && worked.live && index == worked.latest;
    if !open && !first && !shows_latest {
        return div().into_any_element();
    }
    // What the item shows, under the row: open, as it would on its own (with
    // runs of reads folded); the latest step in full.
    let content = if open {
        match item {
            // A call that shows nowhere takes no space among the steps, unless find shows it.
            Item::Tool(tool) if place(tool) == Place::Hidden && view.read(cx).find_item() != Some(index) => None,
            Item::Tool(tool) => super::items::render_call(tool, index, cwd, cx, view),
            Item::Thinking { text, seconds } => Some(render_thinking(text, *seconds, index, cx, view)),
            Item::Agent { text, .. } => Some(super::items::render_agent(text, index, view, cx)),
            _ => None,
        }
    } else if shows_latest {
        match item {
            Item::Tool(tool) => Some(render_tool(tool, index, cwd, cx, view)),
            Item::Thinking { text, seconds } => Some(render_thinking(text, *seconds, index, cx, view)),
            _ => None,
        }
    } else {
        None
    };
    let last = if open { index + 1 == worked.range.end } else { !worked.live || index == worked.latest };
    if content.is_none() && !first && !last {
        return div().into_any_element();
    }
    let theme = cx.theme();
    let after = if crate::ui::settings::prefs(cx).compact() { 20. } else { 38. };
    // The steps hang off a line under the row's icon, unbroken from one to the next.
    let steps = content.map(|content| {
        div()
            .ml(IconSize::Sm.px() / 2.)
            .pl_4()
            .border_l_1()
            .border_color(theme.border)
            .when(first, gpui::Styled::mt_1)
            .when(!last, |this| this.pb(px(STEP_GAP)))
            .child(content)
    });
    v_flex()
        .w_full()
        .max_w(px(COLUMN))
        .mx_auto()
        .px_4()
        .when(first, |this| this.pt_1p5().child(render_header(worked, open, view, cx)))
        .children(steps)
        .when(last, |this| this.pb(px(after)))
        .text(Text::Base, cx)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::ToolKind;
    use ar_agents::transcript::{Tool, ToolStatus};

    fn tool(kind: ToolKind) -> Item {
        Item::Tool(Box::new(Tool {
            id: String::new(),
            name: "Bash".into(),
            kind,
            summary: String::new(),
            status: ToolStatus::Done,
            output: None,
            label: String::new(),
            server: None,
            input: String::new(),
            subagent: None,
            asked: None,
        }))
    }

    fn user(at: i64) -> Item {
        Item::User {
            text: "Fix it".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            rewind: None,
            origin: ar_agents::delivery::Origin::User,
            cards: Vec::new(),
            at: Some(at),
        }
    }

    fn said(text: &str, at: i64) -> Item {
        Item::Agent { text: text.into(), at: Some(at) }
    }

    fn thought() -> Item {
        Item::Thinking { text: "Hmm".into(), seconds: Some(3) }
    }

    #[test]
    fn a_turns_steps_fold_before_its_reply() {
        let items = vec![
            user(100),
            said("Looking", 101),
            thought(),
            tool(ToolKind::Read),
            said("Now the fix", 120),
            tool(ToolKind::Edit),
            said("Fixed it.", 172),
            user(200),
            said("Sure.", 201),
        ];
        let worked = worked_at(&items, 3, false).unwrap();
        assert_eq!(worked.range, 1..6);
        assert_eq!((worked.tools, worked.latest, worked.live), (2, 5, false));
        assert_eq!(worked.label(), "Worked for 1m 12s · 2 tools");
        // What the agent said between its steps folds with them; its reply doesn't.
        assert_eq!(worked_at(&items, 1, false), Some(worked.clone()));
        assert_eq!(worked_at(&items, 4, false), Some(worked));
        assert_eq!(worked_at(&items, 6, false), None);
        // A turn without tools shows as it is.
        assert_eq!(worked_at(&items, 8, false), None);
        assert_eq!(worked_at(&items, 0, false), None);
    }

    #[test]
    fn a_running_turn_shows_it_works() {
        let mut items = vec![user(100), thought(), tool(ToolKind::Search), tool(ToolKind::Read)];
        let worked = worked_at(&items, 1, true).unwrap();
        assert_eq!((worked.range.clone(), worked.latest, worked.live), (1..4, 3, true));
        assert_eq!(worked.label(), "Working… · 2 tools");
        // A reply coming in still runs until the turn ends, without a time.
        items.push(said("Done", 130));
        assert!(worked_at(&items, 1, true).unwrap().live);
        let done = worked_at(&items, 1, false).unwrap();
        assert_eq!(done.label(), "Worked for 30s · 2 tools");
        // An older turn doesn't run.
        items.extend([user(140), tool(ToolKind::Run)]);
        assert!(!worked_at(&items, 1, true).unwrap().live);
        assert!(worked_at(&items, 6, true).unwrap().live);
        // Without the times, as in older threads, it just says it worked.
        items[4] = Item::Agent { text: "Done".into(), at: None };
        assert_eq!(worked_at(&items, 1, false).unwrap().label(), "Worked · 2 tools");
    }

    #[test]
    fn what_waits_on_the_user_shows_on_its_own() {
        let mut asking = tool(ToolKind::Run);
        if let Item::Tool(tool) = &mut asking {
            tool.status = ToolStatus::Asking(ar_agents::PermissionRequest {
                id: "p".into(),
                tool: "Bash".into(),
                kind: ToolKind::Run,
                summary: String::new(),
                input: String::new(),
                tool_call_id: None,
                always: None,
                prompt: None,
            });
        }
        let items = vec![user(100), tool(ToolKind::Read), asking, tool(ToolKind::Edit)];
        assert_eq!(worked_at(&items, 1, true).unwrap().range, 1..2);
        assert_eq!(worked_at(&items, 2, true), None);
        assert_eq!(worked_at(&items, 3, true).unwrap().range, 3..4);
        // Without the user's message just before it, how long isn't known.
        assert_eq!(worked_at(&items, 3, false).unwrap().seconds, None);
    }
}
