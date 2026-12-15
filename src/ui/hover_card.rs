//! Hover cards: a ticket, review, thread or file link shows what it points
//! at in a small card while the pointer rests on it.
//!
//! One [`HoverCards`] view, drawn over the workspace, owns the card: it opens
//! [`OPEN_DELAY`] after the pointer reaches a link, stays while the pointer is
//! on the link or the card, and closes when it leaves both, on Escape, a click
//! elsewhere or a scroll. It never takes the keyboard focus, and it's placed
//! below its link, or above when there's no room, inside the window.
//!
//! Links tell it they're hovered in one of two ways: an element (a row, a
//! button) through [`HoverCardExt::hover_card`], or a link inside text through
//! [`enter`] and [`leave`] (`InteractiveText`), or [`text_link_probe`] for a
//! `TextView`, which reports only while it's drawn.
//!
//! The card is built from the stores in memory when it opens ([`Card`], one
//! builder per kind, plain data so it can be tested).

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, AnyView, App, AppContext as _, Bounds, Context, Div, ElementId, Entity, FontWeight, Global,
    HighlightStyle, Hsla, InteractiveElement as _, InteractiveText, IntoElement, MouseDownEvent, ParentElement as _,
    Pixels, Point, Render, ScrollEvent, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    StyledText, Subscription, Task, WeakEntity, Window, accesskit::Role, anchored, canvas, deferred, div, point,
    prelude::FluentBuilder as _, px, size,
};
use gpui_component::{ActiveTheme as _, ThemeStyled as _, h_flex, v_flex};

use super::assets::agent_icon;
use super::icons::{IconName, icon};
use super::sizes::{IconSize, SizeExt as _, Text};
use super::workspace::WorkspaceView;
use ar_agents::AgentKind;
use ar_repo::files::FileChange;
use ar_store::threads::{ThreadState, relative_time};
use ar_tasks::documents::DocId;
use ar_tasks::model::ReviewState;
use ar_tasks::{AgentSpec, Assignee, Priority, ReviewOn, ReviewRef, Status, TaskId, Tasks, ThreadRef};

/// How long the pointer rests on a link before its card opens.
pub const OPEN_DELAY: Duration = Duration::from_millis(350);
/// How long the card stays after the pointer left the link and the card,
/// enough to cross from one to the other.
const CLOSE_DELAY: Duration = Duration::from_millis(200);
/// The card's width, at most.
const WIDTH: f32 = 320.;
/// The space between a link and its card, and the card and the window's edge.
const GAP: f32 = 4.;
const MARGIN: f32 = 8.;
/// How much of a ticket's purpose the card shows, at most, in characters.
const EXCERPT_MOST: usize = 220;

/// What a link points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ticket(TaskId),
    /// A review, by its id or a task id it had when reviews were tasks.
    Review(ReviewRef),
    /// A document of the library.
    Document(DocId),
    Thread(ThreadRef),
    /// A file of the workspace folder `folder`.
    File {
        folder: PathBuf,
        path: String,
        line: Option<u32>,
    },
}

/// Where the link is, to put its card beside.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Place {
    /// An element's bounds.
    Element(Bounds<Pixels>),
    /// The pointer, on a link inside text whose bounds aren't known.
    Pointer(Point<Pixels>),
}

impl Place {
    /// The bounds the card is put beside: an element's own, or a line of text around the pointer.
    fn bounds(self) -> Bounds<Pixels> {
        match self {
            Self::Element(bounds) => bounds,
            Self::Pointer(at) => Bounds::new(point(at.x, at.y - px(10.)), size(px(1.), px(20.))),
        }
    }
}

/// The link the pointer is on.
#[derive(Debug, Clone)]
struct Over {
    target: Target,
    place: Place,
    /// A link in a `TextView`, which says it's hovered each frame it's drawn hovered.
    probed: bool,
}

/// The card on screen and the link it's for.
struct Open {
    target: Target,
    place: Place,
    card: Card,
}

/// The one hover card of the window.
pub struct HoverCards {
    workspace: WeakEntity<WorkspaceView>,
    over: Option<Over>,
    open: Option<Open>,
    /// Whether the pointer is on the card.
    on_card: bool,
    /// Where the card was drawn, so a click on it doesn't close it.
    card_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Whether a probed link said it's hovered since the last frame was painted.
    probed_this_frame: bool,
    /// Opens or closes the card when it fires.
    timer: Option<Task<()>>,
    /// Escape closes the card before anything else hears it.
    _escape: Subscription,
}

struct Cards(Entity<HoverCards>);

impl Global for Cards {}

impl HoverCards {
    /// The window's hover cards, for `workspace`'s stores; links reach them through [`enter`] and [`leave`].
    pub fn install(workspace: WeakEntity<WorkspaceView>, cx: &mut App) -> Entity<Self> {
        let cards = cx.new(|cx| Self {
            _escape: cx.intercept_keystrokes(|event, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() && dismiss(cx) {
                    cx.stop_propagation();
                }
            }),
            workspace,
            over: None,
            open: None,
            on_card: false,
            card_bounds: Rc::default(),
            probed_this_frame: false,
            timer: None,
        });
        cx.set_global(Cards(cards.clone()));
        cards
    }

    fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<Cards>().map(|cards| cards.0.clone())
    }

    /// Whether a card is open.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    fn enter(&mut self, target: Target, place: Place, probed: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.probed_this_frame |= probed;
        if let Some(over) = self.over.as_mut().filter(|over| over.target == target) {
            // Still on it: until it opens, the card follows the pointer along the link.
            over.place = place;
            return;
        }
        let opened = self.open.as_ref().is_some_and(|open| open.target == target);
        self.over = Some(Over { target, place, probed });
        if opened {
            self.timer = None;
        } else {
            self.fire_after(OPEN_DELAY, window, cx);
        }
    }

    fn leave(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        if self.over.as_ref().is_none_or(|over| over.target != *target) {
            return;
        }
        self.over = None;
        if self.open.is_none() {
            self.timer = None;
        } else if !self.on_card {
            self.fire_after(CLOSE_DELAY, window, cx);
        }
    }

    fn hover_card(&mut self, hovered: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.on_card = hovered;
        if hovered {
            self.timer = None;
        } else if self.over.is_none() {
            self.fire_after(CLOSE_DELAY, window, cx);
        }
    }

    /// Closes the card at once and forgets the link.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.over = None;
        self.timer = None;
        self.on_card = false;
        if self.open.take().is_some() {
            cx.notify();
        }
    }

    /// After `delay`, opens the card of the link the pointer is on, or closes
    /// it when the pointer is on neither a link nor the card.
    fn fire_after(&mut self, delay: Duration, window: &mut Window, cx: &mut Context<Self>) {
        self.timer = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, Self::fire);
        }));
    }

    fn fire(&mut self, cx: &mut Context<Self>) {
        self.timer = None;
        match self.over.clone() {
            Some(over) if self.open.as_ref().is_none_or(|open| open.target != over.target) => {
                let card = self.workspace.upgrade().map(|workspace| workspace.read(cx).card(&over.target, cx));
                self.open = card.map(|card| Open { target: over.target, place: over.place, card });
                self.on_card = false;
                cx.notify();
            }
            None if !self.on_card && self.open.take().is_some() => cx.notify(),
            _ => {}
        }
    }

    /// Once a frame is painted: a probed link not drawn hovered in it was left.
    fn end_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let probed = std::mem::take(&mut self.probed_this_frame);
        if let Some(over) = self.over.clone().filter(|over| over.probed && !probed) {
            self.leave(&over.target, window, cx);
        }
    }
}

impl Render for HoverCards {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let card_bounds = self.card_bounds.clone();
        let open = self.open.is_some();
        // Painted after every link of the frame was drawn, and listens for what closes the card,
        // or keeps one from opening: a click elsewhere (which may open what a link points at) or a scroll.
        let watch = canvas(
            |_, _, _| {},
            move |_, (), window, cx| {
                this.update(cx, |cards, cx| cards.end_frame(window, cx));
                let close = this.clone();
                let card = card_bounds.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    if phase.capture() && !(open && card.get().contains(&event.position)) {
                        close.update(cx, Self::dismiss);
                    }
                });
                let close = this.clone();
                window.on_mouse_event(move |_: &ScrollEvent, phase, _, cx| {
                    if phase.capture() {
                        close.update(cx, Self::dismiss);
                    }
                });
            },
        )
        .absolute()
        .size_0();
        div().absolute().size_0().child(watch).children(self.open.as_ref().map(|open| {
            let card = render_card(&open.card, window, cx);
            let measured = self.card_bounds.clone();
            let hover = cx.listener(|this, hovered: &bool, window, cx| this.hover_card(*hovered, window, cx));
            deferred(
                anchored()
                    .attach(open.place.bounds(), gpui::Anchor::BottomLeft)
                    .anchor(gpui::Anchor::TopLeft)
                    .offset(point(px(0.), px(GAP)))
                    .snap_to_window_with_margin(px(MARGIN))
                    .child(div().id("hover-card").occlude().on_hover(hover).child(card).child(
                        canvas(move |bounds, _, _| measured.set(bounds), |_, (), _, _| {}).absolute().size_full(),
                    )),
            )
            .with_priority(2)
        }))
    }
}

/// Tells the hover cards the pointer is on a link to `target`.
pub fn enter(target: Target, place: Place, window: &mut Window, cx: &mut App) {
    if let Some(cards) = HoverCards::global(cx) {
        cards.update(cx, |cards, cx| cards.enter(target, place, false, window, cx));
    }
}

/// Tells the hover cards the pointer left the link to `target`.
pub fn leave(target: &Target, window: &mut Window, cx: &mut App) {
    if let Some(cards) = HoverCards::global(cx) {
        cards.update(cx, |cards, cx| cards.leave(target, window, cx));
    }
}

/// The workspace whose stores the cards read, for links outside a chat to open what they point at.
pub fn workspace(cx: &App) -> Option<Entity<WorkspaceView>> {
    HoverCards::global(cx)?.read(cx).workspace.upgrade()
}

/// Opens what `target` points at: a ticket, a review or a document, a thread.
pub fn open(target: &Target, window: &mut Window, cx: &mut App) {
    let Some(workspace) = workspace(cx) else { return };
    // A ticket, review or document opens beside the chat on screen, else on its own page.
    if super::chat::open_target_here(&workspace, target, window, cx) {
        return;
    }
    workspace.update(cx, |workspace, cx| {
        if let Target::Thread(thread) = target {
            workspace.open_linked_thread(thread.clone(), window, cx);
        }
    });
}

/// `text` with `links` (ranges of it and what they point at) drawn as links
/// that open what they point at, and show its card on hover.
pub fn linked_text(
    id: impl Into<ElementId>,
    text: String,
    links: Vec<(Range<usize>, Target)>,
    cx: &App,
) -> InteractiveText {
    let theme = cx.theme();
    let style = HighlightStyle { color: Some(theme.link), ..Default::default() };
    let ranges: Vec<Range<usize>> = links.iter().map(|(range, _)| range.clone()).collect();
    let styled = StyledText::new(text).with_highlights(ranges.iter().map(|range| (range.clone(), style)));
    let links = Rc::new(links);
    let hovered: Rc<RefCell<Option<Target>>> = Rc::default();
    let clicked = links.clone();
    InteractiveText::new(id, styled)
        .on_click(ranges, move |index, window, cx| {
            dismiss(cx);
            open(&clicked[index].1, window, cx);
        })
        .on_hover(move |index, event, window, cx| {
            let target = index.and_then(|at| links.iter().find(|(range, _)| range.contains(&at))).map(|(_, t)| t);
            let before = hovered.replace(target.cloned());
            if let Some(before) = before.filter(|before| Some(before) != target) {
                leave(&before, window, cx);
            }
            if let Some(target) = target {
                enter(target.clone(), Place::Pointer(event.position), window, cx);
            }
        })
}

/// Closes the card, if one is open; whether one was.
pub fn dismiss(cx: &mut App) -> bool {
    let Some(cards) = HoverCards::global(cx) else { return false };
    let open = cards.read(cx).is_open();
    cards.update(cx, HoverCards::dismiss);
    open
}

/// What a `TextView` shows as the tooltip of a link to `target`: nothing,
/// but while it's drawn the link is hovered, so the hover card follows it.
pub fn text_link_probe(target: Option<Target>, cx: &mut App) -> AnyView {
    cx.new(|_| LinkProbe { target }).into()
}

struct LinkProbe {
    target: Option<Target>,
}

impl Render for LinkProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let (Some(target), Some(cards)) = (self.target.clone(), HoverCards::global(cx)) {
            let place = Place::Pointer(window.mouse_position());
            cards.update(cx, |cards, cx| cards.enter(target, place, true, window, cx));
        }
        div()
    }
}

/// Elements that show a hover card for what they link to.
pub trait HoverCardExt {
    /// Shows the card of `target` while the pointer rests on this element.
    #[must_use]
    fn hover_card(self, target: Target) -> Self;
}

impl HoverCardExt for Stateful<Div> {
    fn hover_card(self, target: Target) -> Self {
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = bounds.clone();
        self.relative()
            .child(canvas(move |at, _, _| measured.set(at), |_, (), _, _| {}).absolute().top_0().left_0().size_full())
            .on_hover(move |hovered, window, cx| {
                if *hovered {
                    enter(target.clone(), Place::Element(bounds.get()), window, cx);
                } else {
                    leave(&target, window, cx);
                }
            })
    }
}

/// Wraps `trigger` (a button, say) in an element showing the card of `target` on hover.
pub fn hover_link(id: impl Into<ElementId>, target: Target, trigger: impl IntoElement) -> Stateful<Div> {
    div().id(id).flex_none().child(trigger).hover_card(target)
}

/// What a card says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub kind: Kind,
    /// The ticket's or review's id.
    pub id: Option<String>,
    pub title: String,
    pub state: Option<State>,
    pub facts: Vec<Fact>,
    /// The start of a ticket's purpose.
    pub excerpt: Option<String>,
    /// Lines added and removed.
    pub lines: Option<(u32, u32)>,
    /// When it last changed.
    pub footer: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ticket,
    Review,
    Document,
    Thread(Option<AgentKind>),
    File,
}

/// Where it stands, in a word or two, with the color that means it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub label: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Muted,
    Accent,
    Info,
    Success,
    Warning,
    Danger,
}

/// A line of the card: what, and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub label: &'static str,
    pub value: String,
}

impl Card {
    /// The card in a line, for screen readers: what it is, its id, title and state.
    pub fn label(&self) -> String {
        let kind = match self.kind {
            Kind::Ticket => "Ticket",
            Kind::Review => "Review",
            Kind::Document => "Document",
            Kind::Thread(_) => "Thread",
            Kind::File => "File",
        };
        let mut label = kind.to_owned();
        for part in [self.id.as_deref(), Some(self.title.as_str())].into_iter().flatten() {
            label.push(' ');
            label.push_str(part);
        }
        if let Some(state) = &self.state {
            label.push_str(" · ");
            label.push_str(&state.label);
        }
        label
    }

    /// The rest of the card, a fact a line.
    pub fn description(&self) -> String {
        let mut lines: Vec<String> = self.facts.iter().map(|fact| format!("{}: {}", fact.label, fact.value)).collect();
        lines.extend(self.excerpt.clone());
        lines.extend(self.lines.map(|(added, removed)| format!("{added} lines added, {removed} removed")));
        lines.extend(self.footer.clone());
        lines.join("\n")
    }
}

fn fact(label: &'static str, value: impl Into<String>) -> Fact {
    Fact { label, value: value.into() }
}

fn state(label: impl Into<String>, tone: Tone) -> State {
    State { label: label.into(), tone }
}

/// How the app names people and agents, for the cards.
pub struct Names<'a> {
    pub assignee: &'a dyn Fn(&Assignee) -> String,
    pub agent: &'a dyn Fn(&AgentSpec) -> String,
}

/// The card of something that isn't there anymore.
fn deleted(kind: Kind, id: Option<String>, title: Option<&str>) -> Card {
    Card {
        kind,
        title: title.map_or_else(|| id.clone().unwrap_or_default(), str::to_owned),
        id,
        state: Some(state("Deleted", Tone::Muted)),
        facts: Vec::new(),
        excerpt: None,
        lines: None,
        footer: None,
    }
}

fn status_state(status: Status) -> State {
    let tone = match status {
        Status::Backlog | Status::ToDo | Status::Cancelled => Tone::Muted,
        Status::Planning | Status::InDevelopment => Tone::Accent,
        Status::InReview => Tone::Warning,
        Status::Blocked => Tone::Danger,
        Status::Done => Tone::Success,
    };
    state(status.label(), tone)
}

fn priority_name(priority: Priority) -> &'static str {
    match priority {
        Priority::Urgent => "Urgent",
        Priority::High => "High",
        Priority::Normal => "Normal",
        Priority::Low => "Low",
    }
}

fn ago(now: i64, then: i64) -> String {
    match relative_time(now, then) {
        just if just == "now" => just,
        ago => format!("{ago} ago"),
    }
}

/// The card of ticket `id`.
pub fn ticket_card(id: TaskId, tasks: &Tasks, names: &Names<'_>, now: i64) -> Card {
    let Some(task) = tasks.get_including_deleted(id) else {
        return deleted(Kind::Ticket, Some(id.to_string()), None);
    };
    if task.deleted {
        return deleted(Kind::Ticket, Some(task.key()), Some(&task.title));
    }
    let mut facts =
        vec![fact("Priority", priority_name(task.priority)), fact("Assignee", (names.assignee)(&task.assignee))];
    if let Some(delegate) = &task.delegate {
        facts.push(fact("Delegate", (names.assignee)(&Assignee::from(delegate.clone()))));
    }
    if let Some(agent) = &task.agent {
        facts.push(fact("Agent", (names.agent)(agent)));
    }
    if let Some(repo) = &task.repo {
        facts.push(fact("Repo", super::sidebar::path_name(repo)));
    }
    if let Some(parent) = task.parent {
        let title = tasks.get(parent).map_or("Deleted", |parent| parent.title.as_str());
        facts.push(fact("Parent", format!("{} {title}", tasks.key_of(parent))));
    }
    if let Some(review) = tasks.review_of(id) {
        let (state, request) = (review.state(), &review.request);
        let threads = match request.open_threads().count() {
            0 => String::new(),
            1 => " · 1 open thread".to_owned(),
            open => format!(" · {open} open threads"),
        };
        facts.push(fact("Review", format!("{} · {}{threads}", review.key(), state.label())));
    }
    // Whether its plan waits on approval, or is approved.
    if let Some(plan) = tasks.plan(id)
        && let Some(version) = plan.proposed().or_else(|| plan.approved())
    {
        facts.push(fact("Plan", format!("{} · v{}", version.state.label(), version.n)));
    }
    Card {
        kind: Kind::Ticket,
        id: Some(task.key()),
        title: task.title.clone(),
        state: Some(status_state(task.status)),
        facts,
        excerpt: excerpt(&task.purpose),
        lines: None,
        footer: Some(format!("Updated {}", ago(now, task.updated))),
    }
}

/// What a review card shows beyond the review itself, from the stores of the workspace.
#[derive(Debug, Clone, Default)]
pub struct ReviewFacts {
    /// The agent of the thread that asked for it.
    pub requester: Option<String>,
}

/// The card of review `name`: by its id, or a task id it had when reviews were tasks.
pub fn review_card(name: ReviewRef, tasks: &Tasks, names: &Names<'_>, facts: &ReviewFacts, now: i64) -> Card {
    let Some(review) = tasks.review_named(name) else {
        // Gone with its deleted ticket.
        let gone = tasks.review_records().find(|review| review.is_named(name));
        return deleted(Kind::Review, Some(name.to_string()), gone.map(|review| review.title.as_str()));
    };
    let request = &review.request;
    let review_state = review.state();
    // Only a review that waits on the operator stands out.
    let (label, tone) = (review_state.label(), if review.awaits_operator() { Tone::Accent } else { Tone::Muted });
    let mut lines = Vec::new();
    match &review.on {
        ReviewOn::Ticket { ticket } => {
            let title = tasks.get(*ticket).map_or("Deleted", |ticket| ticket.title.as_str());
            lines.push(fact("Ticket", format!("{} {title}", tasks.key_of(*ticket))));
        }
        ReviewOn::Thread { .. } | ReviewOn::Unlinked => {}
    }
    let files = request.changed_files().len();
    if files > 0 {
        lines.push(fact("Files", format!("{files} {}", if files == 1 { "file" } else { "files" })));
    }
    let open_threads = request.open_threads().count();
    if open_threads > 0 {
        lines.push(fact("Threads", format!("{open_threads} open")));
    }
    let waiting = match review_state {
        ReviewState::WaitingOnReviewer => Some(
            review
                .reviewers
                .iter()
                .map(|reviewer| (names.assignee)(&Assignee::from(reviewer.party.clone())))
                .collect::<Vec<_>>()
                .join(", "),
        ),
        ReviewState::ChangesRequested => facts.requester.clone(),
        _ => None,
    };
    if let Some(waiting) = waiting {
        lines.push(fact("Waiting on", waiting));
    }
    // What whoever asked the operator to review it told them.
    if let Some(note) = review.reviewer(&ar_tasks::Party::operator()).and_then(|reviewer| reviewer.note.clone()) {
        lines.push(fact("Note", note));
    }
    let updated = request.last_activity().unwrap_or(review.created);
    Card {
        kind: Kind::Review,
        id: Some(review.key()),
        title: review.title.clone(),
        state: Some(state(label, tone)),
        facts: lines,
        excerpt: None,
        lines: None,
        footer: Some(format!("Updated {}", ago(now, updated))),
    }
}

/// What a thread card shows, from the thread's record and its runner.
#[derive(Debug, Clone)]
pub struct ThreadFacts {
    pub title: String,
    pub agent: AgentKind,
    /// Its model, as the app names it.
    pub model: Option<String>,
    /// What its agent is doing: from its runner when it's loaded, else as saved.
    pub state: ThreadState,
    /// Its agent waits on the user for an answer or a permission.
    pub asking: bool,
    /// When a paused thread goes on, as a time of day.
    pub paused_until: Option<String>,
    /// The task it works on.
    pub task: Option<(String, String)>,
    /// The review its agent asked for, and where that stands.
    pub review: Option<(String, String)>,
    pub updated: i64,
}

/// The card of a thread, from what's known of it; none when it isn't there.
pub fn thread_card(facts: Option<&ThreadFacts>, now: i64) -> Card {
    let Some(facts) = facts else { return deleted(Kind::Thread(None), None, Some("Thread")) };
    let state = if facts.asking {
        Some(state("Waiting for you", Tone::Warning))
    } else {
        match facts.state {
            ThreadState::Running => Some(state("Running", Tone::Info)),
            ThreadState::Idle => Some(state("Idle", Tone::Muted)),
            ThreadState::Interrupted => Some(state("Interrupted", Tone::Warning)),
            ThreadState::Failed => Some(state("Failed", Tone::Danger)),
            ThreadState::Paused => match &facts.paused_until {
                Some(until) => Some(state(format!("Paused until {until}"), Tone::Warning)),
                None => Some(state("Paused", Tone::Warning)),
            },
            ThreadState::Done => Some(state("Done", Tone::Success)),
        }
    };
    let mut agent = facts.agent.name().to_owned();
    if let Some(model) = &facts.model {
        agent.push_str(" · ");
        agent.push_str(model);
    }
    let mut lines = vec![fact("Agent", agent)];
    if let Some((task, title)) = &facts.task {
        lines.push(fact("Works on", format!("{task} {title}")));
    }
    if let Some((review, review_state)) = &facts.review {
        lines.push(fact("Review", format!("{review} · {review_state}")));
    }
    let title = facts.title.trim();
    Card {
        kind: Kind::Thread(Some(facts.agent)),
        id: None,
        title: if title.is_empty() { "New thread".to_owned() } else { title.to_owned() },
        state,
        facts: lines,
        excerpt: None,
        lines: None,
        footer: Some(format!("Active {}", ago(now, facts.updated))),
    }
}

/// The card of document `key`, from what the library shows of it: its title, where it is, and
/// whether it's archived. `None` for a document that isn't there.
pub fn document_card(key: DocId, found: Option<(&str, &str, bool)>) -> Card {
    let Some((title, place, archived)) = found else { return deleted(Kind::Document, Some(key.to_string()), None) };
    Card {
        kind: Kind::Document,
        id: Some(key.to_string()),
        title: title.to_owned(),
        state: archived.then(|| state("Archived", Tone::Warning)),
        facts: vec![fact("Folder", place)],
        excerpt: None,
        lines: None,
        footer: None,
    }
}

/// The card of the file `path`, with how it changed when it's in the folder's changes.
pub fn file_card(path: &str, line: Option<u32>, change: Option<&FileChange>) -> Card {
    let mut facts = Vec::new();
    if let Some(line) = line {
        facts.push(fact("Line", line.to_string()));
    }
    Card {
        kind: Kind::File,
        id: None,
        title: path.to_owned(),
        state: change.map(|change| State { label: change.kind.label().to_owned(), tone: Tone::Warning }),
        facts,
        excerpt: None,
        lines: change.map(|change| (change.additions, change.deletions)).filter(|(added, removed)| added + removed > 0),
        footer: None,
    }
}

/// The first lines of a purpose written in Markdown, as plain words.
fn excerpt(purpose: &str) -> Option<String> {
    let mut words = String::new();
    let mut fenced = false;
    for line in purpose.lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        let line = line.trim_start_matches(['#', '>', '-', '*', '+', ' ']);
        if fenced || line.is_empty() || line.starts_with("![") {
            continue;
        }
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(&line.replace(['*', '`'], ""));
        if words.chars().count() > EXCERPT_MOST {
            break;
        }
    }
    match words.char_indices().nth(EXCERPT_MOST) {
        _ if words.is_empty() => None,
        Some((at, _)) => Some(format!("{}…", words[..at].trim_end())),
        None => Some(words),
    }
}

impl WorkspaceView {
    /// The card of `target`, from the stores in memory.
    fn card(&self, target: &Target, cx: &App) -> Card {
        let now = crate::clock::now();
        let tasks = self.tasks.tasks();
        let assignee = |assignee: &Assignee| self.assignee_name(assignee);
        let agent = |spec: &AgentSpec| self.agent_spec_name(spec, cx);
        let names = Names { assignee: &assignee, agent: &agent };
        match target {
            Target::Ticket(id) => ticket_card(*id, tasks, &names, now),
            Target::Review(name) => {
                let requester = tasks.review_named(*name).and_then(|review| tasks.requester(review.id));
                let requester = requester
                    .and_then(|thread| self.workspace.thread(&thread.repo, &thread.id))
                    .map(|meta| meta.agent.name().to_owned());
                review_card(*name, tasks, &names, &ReviewFacts { requester }, now)
            }
            Target::Document(key) => {
                let found = self.documents.read(cx).summary(*key);
                document_card(
                    *key,
                    found.as_ref().map(|(title, place, archived)| (title.as_str(), place.as_str(), *archived)),
                )
            }
            Target::Thread(thread) => thread_card(self.thread_facts(thread, cx).as_ref(), now),
            Target::File { folder, path, line } => {
                let folder = self.folders.get(folder).map(|folder| folder.read(cx));
                let change = folder.and_then(|folder| folder.changes.files.iter().find(|file| file.path == *path));
                file_card(path, *line, change)
            }
        }
    }

    fn thread_facts(&self, thread: &ThreadRef, cx: &App) -> Option<ThreadFacts> {
        let meta = self.workspace.thread(&thread.repo, &thread.id)?;
        let runner = self.runners.get(&thread.id).map(|runner| runner.read(cx));
        let now = crate::clock::now();
        let paused_until =
            self.paused_until(Some(meta), &thread.id, cx).map(|until| crate::usage::clock_time(until, now));
        Some(ThreadFacts {
            title: meta.title.clone(),
            agent: meta.agent,
            model: meta.model.as_ref().map(|model| self.model_name(meta.agent, model, cx)),
            state: self.thread_state(meta, cx),
            asking: runner.is_some_and(crate::runner::ThreadRunner::asks_operator),
            paused_until,
            task: self
                .tasks
                .tasks()
                .executed_by(thread)
                .or_else(|| self.tasks.tasks().planned_by(thread))
                .map(|task: &ar_tasks::Task| (task.key(), task.title.clone())),
            review: self.tasks.tasks().review_asked_by(thread).map(|review| (review.key(), review.state().label())),
            updated: meta.updated,
        })
    }
}

fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        Tone::Muted => theme.muted_foreground,
        Tone::Accent => theme.primary,
        Tone::Info => theme.info,
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Danger => theme.danger,
    }
}

fn render_card(card: &Card, window: &Window, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mark = match card.kind {
        Kind::Ticket => {
            icon(IconName::SquareKanban, IconSize::Md).text_color(theme.muted_foreground).into_any_element()
        }
        Kind::Review => icon(IconName::Eye, IconSize::Md).text_color(theme.primary).into_any_element(),
        Kind::Document => icon(IconName::FileText, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
        Kind::Thread(Some(agent)) => agent_icon(agent).size(IconSize::Md.px()).into_any_element(),
        Kind::Thread(None) => {
            icon(IconName::MessagesSquare, IconSize::Md).text_color(theme.muted_foreground).into_any_element()
        }
        Kind::File => icon(IconName::File, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
    };
    let width = px(WIDTH).min(window.viewport_size().width - px(2. * MARGIN));
    v_flex()
        .id("hover-card-content")
        .role(Role::Tooltip)
        .aria_label(card.label())
        .aria_description(card.description())
        .w(width)
        .p_3()
        .gap_2()
        .popover_style(cx)
        .text(Text::Sm, cx)
        .child(
            h_flex()
                .gap_2()
                .items_start()
                .child(div().flex_none().pt_0p5().child(mark))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .children(card.id.clone().map(|id| {
                            div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(id))
                        }))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .when(card.kind == Kind::File, |title| {
                                    title.font_family(theme.mono_font_family.clone()).text(Text::Sm, cx)
                                })
                                .line_clamp(2)
                                .child(SharedString::from(card.title.clone())),
                        ),
                )
                .children(card.state.as_ref().map(|state| {
                    let color = tone_color(state.tone, cx);
                    div()
                        .flex_none()
                        .px_1p5()
                        .py_0p5()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(color.opacity(0.4))
                        .text(Text::Xs, cx)
                        .text_color(color)
                        .child(SharedString::from(state.label.clone()))
                })),
        )
        .when(!card.facts.is_empty(), |this| {
            this.child(v_flex().gap_1().children(card.facts.iter().map(|fact| {
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(div().w(px(76.)).flex_none().text_color(theme.muted_foreground).child(fact.label))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(fact.value.clone())))
            })))
        })
        .children(
            card.excerpt.clone().map(|excerpt| {
                div().text_color(theme.muted_foreground).line_clamp(3).child(SharedString::from(excerpt))
            }),
        )
        .when(card.lines.is_some() || card.footer.is_some(), |this| {
            this.child(
                h_flex()
                    .gap_2()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .children(card.lines.map(|(added, removed)| super::files::line_counts(added, removed, cx)))
                    .child(div().flex_1())
                    .children(card.footer.clone().map(SharedString::from)),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use ar_repo::changes::ChangeKind;
    use ar_tasks::model::ReviewRequest;
    use ar_tasks::permissions::Role;
    use ar_tasks::{NewReview, NewTask, Op};

    fn names() -> (impl Fn(&Assignee) -> String, impl Fn(&AgentSpec) -> String) {
        let assignee = |assignee: &Assignee| match assignee {
            Assignee::Unassigned => "No assignee".to_owned(),
            Assignee::Person { .. } if assignee.is_operator() => "You".to_owned(),
            Assignee::Person { id } | Assignee::Bot { id } => id.clone(),
        };
        let agent = |spec: &AgentSpec| format!("{} · {}", spec.kind.name(), spec.model.as_deref().unwrap_or("default"));
        (assignee, agent)
    }

    fn create(tasks: &mut Tasks, task: NewTask) -> TaskId {
        tasks.apply(&Role::Operator, Op::Create(task), 1_000).unwrap().created.unwrap()
    }

    fn work(title: &str) -> NewTask {
        NewTask { title: title.into(), repo: Some(PathBuf::from("/work/app")), ready: true, ..NewTask::default() }
    }

    fn fact_of<'a>(card: &'a Card, label: &str) -> Option<&'a str> {
        card.facts.iter().find(|fact| fact.label == label).map(|fact| fact.value.as_str())
    }

    #[test]
    fn a_ticket_card_shows_where_it_stands_and_who_has_it() {
        let mut tasks = Tasks::default();
        let parent = create(&mut tasks, work("Ship hover cards"));
        let agent = AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None };
        let purpose =
            "## Why\n\nLinks should **show** what they point at.\n\n```rust\nfn hidden() {}\n```\n- one `thing`";
        let id = create(
            &mut tasks,
            NewTask {
                purpose: purpose.into(),
                parent: Some(parent),
                assignee: Assignee::operator(),
                agent: Some(agent),
                priority: Priority::High,
                ..work("Ticket cards")
            },
        );
        let (assignee, agent) = names();
        let card = ticket_card(id, &tasks, &Names { assignee: &assignee, agent: &agent }, 1_000 + 2 * 3_600);
        assert_eq!(card.kind, Kind::Ticket);
        assert_eq!(card.id.as_deref(), Some("AH-2"));
        assert_eq!(card.title, "Ticket cards");
        assert_eq!(card.state, Some(state("To do", Tone::Muted)));
        assert_eq!(fact_of(&card, "Priority"), Some("High"));
        assert_eq!(fact_of(&card, "Assignee"), Some("You"));
        assert_eq!(fact_of(&card, "Agent"), Some("Claude Code · opus"));
        assert_eq!(fact_of(&card, "Repo"), Some("app"));
        assert_eq!(fact_of(&card, "Parent"), Some("AH-1 Ship hover cards"));
        assert_eq!(fact_of(&card, "Review"), None);
        assert_eq!(card.excerpt.as_deref(), Some("Why Links should show what they point at. one thing"));
        assert_eq!(card.footer.as_deref(), Some("Updated 2h ago"));
        assert_eq!(card.label(), "Ticket AH-2 Ticket cards · To do");
        assert!(card.description().starts_with("Priority: High\nAssignee: You\n"));
    }

    #[test]
    fn a_deleted_or_unknown_ticket_says_so() {
        let mut tasks = Tasks::default();
        let id = create(&mut tasks, work("Gone soon"));
        tasks.apply(&Role::Operator, Op::Delete { id, with_subtasks: false }, 1_001).unwrap();
        let (assignee, agent) = names();
        let names = Names { assignee: &assignee, agent: &agent };
        let card = ticket_card(id, &tasks, &names, 1_002);
        assert_eq!(card.title, "Gone soon");
        assert_eq!(card.state, Some(state("Deleted", Tone::Muted)));
        assert_eq!((card.facts.as_slice(), card.excerpt), (&[][..], None));
        let unknown = ticket_card(TaskId(99), &tasks, &names, 1_002);
        assert_eq!((unknown.title.as_str(), unknown.state), ("AH-99", Some(state("Deleted", Tone::Muted))));
    }

    #[test]
    fn a_review_card_shows_its_state_files_open_threads_and_who_it_waits_on() {
        let mut tasks = Tasks::default();
        let ticket = create(&mut tasks, work("Greet by name"));
        let request = ReviewRequest {
            summary: "Greets by name now.".into(),
            snapshot: Some(ar_tasks::model::ReviewSnapshot {
                files: vec![
                    ar_tasks::model::ReviewFile { path: "src/main.rs".into(), blob: "first".into() },
                    ar_tasks::model::ReviewFile { path: "README.md".into(), blob: "second".into() },
                ],
                ..ar_tasks::model::ReviewSnapshot::default()
            }),
            ..ReviewRequest::default()
        };
        let new = NewReview {
            title: "Check the greeting".into(),
            ticket: Some(ticket),
            thread: Some(ThreadRef { repo: PathBuf::from("/work/app"), id: "a".into() }),
            request,
            ..NewReview::default()
        };
        let op = Op::RequestReview { review: new, texts: ar_tasks::review_threads::Texts::new() };
        let review = tasks.apply(&Role::App, op, 1_000).unwrap().review.unwrap();
        let (assignee, agent) = names();
        let facts = ReviewFacts { requester: Some("Claude Code".into()) };
        let card = review_card(review.into(), &tasks, &Names { assignee: &assignee, agent: &agent }, &facts, 1_060);
        assert_eq!(card.kind, Kind::Review);
        assert_eq!((card.id.as_deref(), card.title.as_str()), (Some("CR-1"), "Check the greeting"));
        assert_eq!(card.state, Some(state("Review requested", Tone::Accent)));
        assert_eq!(fact_of(&card, "Ticket"), Some("AH-1 Greet by name"));
        assert_eq!(fact_of(&card, "Round"), None);
        assert_eq!(fact_of(&card, "Files"), Some("2 files"));
        assert_eq!(fact_of(&card, "Threads"), None);
        assert_eq!(fact_of(&card, "Waiting on"), Some("You"));
        assert_eq!(card.lines, None);
        assert_eq!(card.footer.as_deref(), Some("Updated 1m ago"));
        // Its ticket's card says where its review stands.
        let names = Names { assignee: &assignee, agent: &agent };
        assert_eq!(fact_of(&ticket_card(ticket, &tasks, &names, 1_060), "Review"), Some("CR-1 · Review requested"));

        // Changes requested with a comment: the author's turn, an open thread, and nothing stands out.
        let comment = ar_tasks::model::LineComment {
            path: "src/main.rs".into(),
            line: Some(3),
            end_line: None,
            old_side: false,
            start_old_side: None,
            text: "Handle no name".into(),
            code: None,
            from: None,
        };
        let answer = ar_tasks::model::ReviewAnswer {
            verdict: ar_tasks::model::Verdict::ChangesRequested,
            comment: None,
            line_comments: vec![comment],
            replies: Vec::new(),
        };
        tasks.apply(&Role::Operator, Op::Answer { id: review, answer }, 1_030).unwrap();
        let card = review_card(review.into(), &tasks, &names, &facts, 1_150);
        assert_eq!(card.state, Some(state("Changes requested", Tone::Muted)));
        assert_eq!(fact_of(&card, "Threads"), Some("1 open"));
        assert_eq!(fact_of(&card, "Waiting on"), Some("Claude Code"));
        assert_eq!(card.footer.as_deref(), Some("Updated 2m ago"));
        assert_eq!(
            fact_of(&ticket_card(ticket, &tasks, &names, 1_060), "Review"),
            Some("CR-1 · Changes requested · 1 open thread")
        );
        // A ticket's id doesn't name a review; a task id the review had does.
        let names = Names { assignee: &assignee, agent: &agent };
        let by_ticket = review_card(ReviewRef::Task(ticket), &tasks, &names, &facts, 1_060);
        assert_eq!(by_ticket.state, Some(state("Deleted", Tone::Muted)));
        // As the migration that made reviews records left one that was t71.
        let mut kept: Vec<_> = tasks.review_records().cloned().collect();
        kept[0].request.aliases = vec![TaskId(71)];
        let tasks = tasks.with_reviews(kept, 2);
        let by_alias = review_card("t71".parse().unwrap(), &tasks, &names, &facts, 1_060);
        assert_eq!((by_alias.id.as_deref(), by_alias.title.as_str()), (Some("CR-1"), "Check the greeting"));
    }

    #[test]
    fn a_thread_card_shows_its_agent_state_and_task() {
        let facts = ThreadFacts {
            title: "Add hover cards".into(),
            agent: AgentKind::Claude,
            model: Some("Opus".into()),
            state: ThreadState::Paused,
            asking: false,
            paused_until: Some("14:05".into()),
            task: Some((TaskId(91).to_string(), "Hover cards".into())),
            review: None,
            updated: 1_000,
        };
        let card = thread_card(Some(&facts), 1_000 + 300);
        assert_eq!(card.kind, Kind::Thread(Some(AgentKind::Claude)));
        assert_eq!(card.title, "Add hover cards");
        assert_eq!(card.state, Some(state("Paused until 14:05", Tone::Warning)));
        assert_eq!(fact_of(&card, "Agent"), Some("Claude Code · Opus"));
        assert_eq!(fact_of(&card, "Works on"), Some("AH-91 Hover cards"));
        assert_eq!(card.footer.as_deref(), Some("Active 5m ago"));
        assert_eq!(fact_of(&card, "Review"), None);
        let running = ThreadFacts { state: ThreadState::Running, ..facts.clone() };
        assert_eq!(thread_card(Some(&running), 1_000).state, Some(state("Running", Tone::Info)));
        // A thread that asked for a review is idle, not in review: the review has its own state.
        let asked = ThreadFacts {
            state: ThreadState::Idle,
            review: Some(("CR-1".into(), "Review requested".into())),
            ..facts.clone()
        };
        let card = thread_card(Some(&asked), 1_000);
        assert_eq!(card.state, Some(state("Idle", Tone::Muted)));
        assert_eq!(fact_of(&card, "Review"), Some("CR-1 · Review requested"));
        let working = ThreadFacts { state: ThreadState::Running, ..asked };
        assert_eq!(thread_card(Some(&working), 1_000).state, Some(state("Running", Tone::Info)));
        let done = ThreadFacts { state: ThreadState::Done, ..facts };
        assert_eq!(thread_card(Some(&done), 1_000).state, Some(state("Done", Tone::Success)));
        assert_eq!(thread_card(None, 1_000).state, Some(state("Deleted", Tone::Muted)));
    }

    #[test]
    fn a_file_card_shows_its_changed_lines() {
        let change =
            FileChange { path: "src/ui/chat.rs".into(), kind: ChangeKind::Modified, additions: 4, deletions: 1 };
        let card = file_card("src/ui/chat.rs", Some(12), Some(&change));
        assert_eq!(card.title, "src/ui/chat.rs");
        assert_eq!(fact_of(&card, "Line"), Some("12"));
        assert_eq!(card.state, Some(state("Modified", Tone::Warning)));
        assert_eq!(card.lines, Some((4, 1)));
        let unchanged = file_card("README.md", None, None);
        assert_eq!((unchanged.title.as_str(), unchanged.state, unchanged.lines), ("README.md", None, None));
        assert_eq!(unchanged.facts, []);
    }

    #[test]
    fn excerpts_are_plain_and_short() {
        assert_eq!(excerpt(""), None);
        assert_eq!(excerpt("![shot](a.png)\n\n> Quoted *bold*"), Some("Quoted bold".into()));
        let long = "word ".repeat(100);
        let cut = excerpt(&long).unwrap();
        assert!(cut.ends_with('…') && cut.chars().count() <= EXCERPT_MOST + 1, "{cut}");
    }
}
