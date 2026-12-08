//! A turn's work: each run of thoughts and tool calls folds into its own row
//! ("Worked for 40s · 3 tools") that opens to them in order. What the agent
//! says shows between those rows, as it would on its own, and its reply after
//! the last. While the turn runs, its last row says so and shows the latest
//! step under it.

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

/// The space between the steps of an open row.
const STEP_GAP: f32 = 12.;

/// What an item is to the turn's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Thought,
    Call,
    /// A call that shows nowhere, such as setting the plan.
    Hidden,
}

/// What `item` is to the turn's work; `None` for what shows on its own, the
/// agent's words among them, which ends the run of steps before it.
fn step(item: &Item) -> Option<Step> {
    match item {
        Item::Thinking { .. } => Some(Step::Thought),
        Item::Tool(tool) => match place(tool) {
            Place::Work => Some(Step::Call),
            Place::Hidden => Some(Step::Hidden),
            Place::Own => None,
        },
        _ => None,
    }
}

/// A run of a turn's thoughts and tool calls, folded into one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Worked {
    /// Its items, from its first step to its last. Its first item's place in
    /// the conversation is what keeps it open, as it stays while the run grows.
    pub range: Range<usize>,
    /// How many tools it called.
    pub tools: usize,
    /// Whether the turn still runs and nothing came after the run yet: its
    /// latest step shows under the row.
    pub live: bool,
    /// The step shown while it runs.
    pub latest: usize,
    /// How long the agent worked, from the user's message or the agent's
    /// words before the run to its words after it, when known.
    pub seconds: Option<u64>,
}

impl Worked {
    /// The row's words: "Worked for 40s · 3 tools", "Working… · 3 tools".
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

/// The run of work the item at `index` is in, if it folds: one with at least
/// a tool call. A run of thoughts alone shows as its "Thought for 3s" lines,
/// which take less room than a row. `busy`: whether the agent is working on a turn.
pub(super) fn worked_at(items: &[Item], index: usize, busy: bool) -> Option<Worked> {
    step(items.get(index)?)?;
    let start = items[..index].iter().rposition(|item| step(item).is_none()).map_or(0, |at| at + 1);
    let end = items[index..].iter().position(|item| step(item).is_none()).map_or(items.len(), |at| index + at);
    let range = start..end;
    let tools = items[range.clone()].iter().filter(|item| step(item) == Some(Step::Call)).count();
    if tools == 0 {
        return None;
    }
    let latest =
        range.clone().rev().find(|&at| matches!(step(&items[at]), Some(Step::Call | Step::Thought))).unwrap_or(end - 1);
    // From the user's message or the agent's words before it to its words after it.
    let before = match start.checked_sub(1).map(|at| &items[at]) {
        Some(Item::User { at, .. } | Item::Agent { at, .. }) => *at,
        _ => None,
    };
    let after = match items.get(end) {
        Some(Item::Agent { at, .. }) => *at,
        _ => None,
    };
    let seconds = before.zip(after).and_then(|(before, after)| u64::try_from(after - before).ok());
    Some(Worked { range, tools, live: busy && end == items.len(), latest, seconds })
}

/// Whether the work or thought at `index` comes right before the agent's
/// words, which then sit close under it, a paragraph's gap away.
pub(super) fn leads_to_words(items: &[Item], index: usize) -> bool {
    matches!(items.get(index + 1), Some(Item::Agent { .. }))
}

/// Whether the agent's words at `index` come right before more of its turn's
/// work (a run of it, or a thought), which then sits a little further below
/// them than they sit below the work before. Turns stay further apart.
pub(super) fn leads_to_work(items: &[Item], index: usize, busy: bool) -> bool {
    matches!(items.get(index + 1), Some(Item::Thinking { .. })) || worked_at(items, index + 1, busy).is_some()
}

impl ChatView {
    /// Whether the user opened the run of work, or find shows a match in it.
    pub(super) fn worked_is_open(&self, worked: &Worked, cx: &App) -> bool {
        let start = self.transcript(cx).offset + worked.range.start;
        self.worked_open.contains(&start) || self.find_item().is_some_and(|item| worked.range.contains(&item))
    }

    /// Opens or closes the run of work in `range`, as the thread keeps it: by
    /// its first item's place in the conversation.
    fn toggle_worked(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let start = self.transcript(cx).offset + range.start;
        if !self.worked_open.remove(&start) {
            self.worked_open.insert(start);
        }
        self.save_worked_open();
        self.scroller.update(cx, |scroller, cx| scroller.remeasure_items(range, cx));
        cx.notify();
    }

    /// Keeps which runs of work are open with the app's UI state.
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

/// The row a run of work folds into; the whole row opens or closes it.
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

/// The item at `index`, in the run of work `worked`: the row on its first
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
    // The agent's words after the run sit close under it; what ends a turn, further.
    let to_words = leads_to_words(&view.read(cx).transcript(cx).items, worked.range.end - 1);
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
        .when(last && to_words, gpui::Styled::pb_1)
        .when(last && !to_words, |this| this.pb(px(after)))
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
    fn runs_of_steps_fold_between_what_the_agent_says() {
        let items = vec![
            user(100),
            thought(),
            tool(ToolKind::Read),
            tool(ToolKind::Search),
            said("The build is running", 140),
            tool(ToolKind::Run),
            said("It hit my limit", 150),
            thought(),
            tool(ToolKind::Edit),
            said("Fixed it.", 172),
            user(200),
            said("Sure.", 201),
        ];
        // Each run counts its own tools and time, from the words before it to those after it.
        let first = worked_at(&items, 2, false).unwrap();
        assert_eq!((first.range.clone(), first.tools, first.latest, first.live), (1..4, 2, 3, false));
        assert_eq!(first.label(), "Worked for 40s · 2 tools");
        assert_eq!(worked_at(&items, 1, false), Some(first));
        let second = worked_at(&items, 5, false).unwrap();
        assert_eq!((second.range.clone(), second.label()), (5..6, "Worked for 10s · 1 tool".to_owned()));
        let third = worked_at(&items, 7, false).unwrap();
        assert_eq!((third.range.clone(), third.label()), (7..9, "Worked for 22s · 1 tool".to_owned()));
        // What the agent says shows on its own, between the runs and after the last.
        for at in [0, 4, 6, 9, 10, 11] {
            assert_eq!(worked_at(&items, at, false), None, "item {at}");
        }
    }

    #[test]
    fn thoughts_alone_show_as_they_are() {
        let items = vec![user(100), thought(), said("Here's the plan", 110), thought(), tool(ToolKind::Read)];
        assert_eq!(worked_at(&items, 1, false), None);
        assert_eq!(worked_at(&items, 3, false).unwrap().range, 3..5);
    }

    #[test]
    fn a_running_turn_shows_it_works() {
        let mut items = vec![user(100), thought(), tool(ToolKind::Search), tool(ToolKind::Read)];
        let worked = worked_at(&items, 1, true).unwrap();
        assert_eq!((worked.range.clone(), worked.latest, worked.live), (1..4, 3, true));
        assert_eq!(worked.label(), "Working… · 2 tools");
        // Once the agent says something, that run is done, though the turn runs on.
        items.push(said("Still going", 130));
        let done = worked_at(&items, 1, true).unwrap();
        assert!(!done.live);
        assert_eq!(done.label(), "Worked for 30s · 2 tools");
        // The run after its words is the live one, starting where it did as it grows.
        items.push(tool(ToolKind::Run));
        let live = worked_at(&items, 5, true).unwrap();
        assert_eq!((live.range.clone(), live.live, live.label()), (5..6, true, "Working… · 1 tool".to_owned()));
        items.push(tool(ToolKind::Edit));
        assert_eq!(worked_at(&items, 6, true).unwrap().range, 5..7);
        // An older turn doesn't run.
        items.extend([said("Done", 160), user(170), tool(ToolKind::Run)]);
        assert!(!worked_at(&items, 5, true).unwrap().live);
        assert!(worked_at(&items, 9, true).unwrap().live);
        // Without the times, as in older threads, it just says it worked.
        items[4] = Item::Agent { text: "Still going".into(), at: None };
        assert_eq!(worked_at(&items, 1, false).unwrap().label(), "Worked · 2 tools");
        assert_eq!(worked_at(&items, 5, false).unwrap().label(), "Worked · 2 tools");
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
