//! A review on its own screen, read like a pull request. The Overview is
//! its conversation, one stream in order of time as on a pull request's:
//! its commits, the comments on it, each answer, the threads on its files
//! as compact cards, and what else happened (asked, reviewers added,
//! threads resolved, merged), with the comment box at the end. Files shows what the work's
//! branch changed, pinned when the review was last asked for (its head
//! commit against where it left its base branch): the files on the left and
//! their diffs in one scroll on the right, with the threads under their
//! lines, comments on lines, ranges and files, and viewed marks. A comment on code always
//! joins the pending round; the one answer button in the top bar reads
//! Approve with nothing pending and Request changes · N with N pending, and
//! sends the round as that verdict. A comment on the Overview posts at once.
//! Its reviewers, whom it waits on, head the Overview, where the operator can
//! add another.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, DispatchPhase, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Render, ScrollEvent, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledText, Subscription, Task, WeakEntity, Window, canvas, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::diff::{
    DiffAnnotation, DiffDecoration, DiffEvent, DiffFile, DiffLinePosition, DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::notification::Notification;
use gpui_component::scroll::Scrollbar;
use gpui_component::text::TextView;
use gpui_component::tooltip::Tooltip;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use super::status_chip;
use crate::data::Live;
use crate::reviews::{Reviews, ViewStatus};
use crate::ui::copy_button::CopyFeedback;
use crate::ui::empty::empty_state;
use crate::ui::files::{Folder, kind_color, line_counts, split_path};
use crate::ui::hover_card::{HoverCardExt as _, Target as Link, hover_link};
use crate::ui::icons::{IconName, icon};
use crate::ui::keep_place::KeepPlace;
use crate::ui::lightbox::{self, Picture};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::syntax;
use ar_data::Entity as _;
use ar_repo::diff::FileDiff;
use ar_repo::files::FileChange;
use ar_repo::pinned;
use ar_store::git_content::{Content, ContentRequest, GitContentAction};
use ar_store::threads::relative_time;
use ar_store::ui_state::ReviewLayout;
use ar_syntax::Language;
use ar_tasks::hosted::github_edits;
use ar_tasks::hosted::reviews::LinkReview;
use ar_tasks::model::{
    Actor, CommentThread, LineComment, LineRange, ReviewChange, ReviewCommit, ReviewEvent, ReviewItem, ReviewRequest,
    ReviewSnapshot, Verdict,
};
use ar_tasks::review::ReviewChecks;
use ar_tasks::review_git::{ReviewGit, ReviewGitAction, ThreadPlace};
use ar_tasks::{CodeReview, Party, RemoteId, ReviewId, ReviewOn, TaskId, ThreadRef};

/// The width of the list of files.
const FILES_WIDTH: f32 = 300.;
/// How close below the top of the diff a file's header must be for the file to count as the one shown.
const HEADER_SLACK: f32 = 48.;
/// The width of the Overview stream's left column, where its line runs: a
/// face, or a small row's icon, centered on it.
const GUTTER: f32 = 32.;

/// The header's answer button, wide enough for "Request changes · 99".
const ANSWER_WIDTH: f32 = 188.;
/// The widths of Merge and Close, so the bar doesn't shift while they say Merging… and Closing…,
/// or Retry merge and Retry close after GitHub refused.
const MERGE_WIDTH: f32 = 124.;
const CLOSE_WIDTH: f32 = 116.;

/// What the review screen asks of the workspace.
#[derive(Debug, Clone)]
pub enum ScreenEvent {
    /// Back to where the screen was opened from.
    Close,
    /// Shown beside a chat: the whole-app page instead.
    OpenFull,
    OpenThread(ThreadRef),
    OpenTask(TaskId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenTab {
    Overview,
    Files,
}

/// The files whose path has `query` in it, ignoring case.
pub fn filter_files<'a>(files: &'a [FileChange], query: &str) -> Vec<&'a FileChange> {
    let query = query.trim().to_lowercase();
    files.iter().filter(|file| query.is_empty() || file.path.to_lowercase().contains(&query)).collect()
}

/// Where a comment goes: lines of a file, or the whole file. In Unified,
/// a range can start on a removed line and end on an added one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub path: String,
    pub lines: Option<LineRange>,
}

impl Target {
    /// The lines `range` selected: on one side, from the first to the
    /// last; across both, from where it started to where it ended.
    pub fn of_range(range: &DiffLineRange) -> Self {
        let (start, end) = (to_line(range.start()), to_line(range.end()));
        let lines = LineRange::new(is_old(range.side()), start, is_old(range.end_side()), end);
        Self { path: range.path().to_string(), lines: Some(lines) }
    }

    pub fn of_comment(comment: &LineComment) -> Self {
        Self { path: comment.path.clone(), lines: comment.lines() }
    }

    /// Where `thread` is, unless it's on the review as a whole. An outdated
    /// thread's lines aren't in the diff anymore: it's on its file.
    pub fn of_thread(thread: &CommentThread) -> Option<Self> {
        let lines = thread.lines().filter(|_| !thread.outdated);
        Some(Self { path: thread.path.clone()?, lines })
    }

    /// Its lines in the order `diff` (its file's) shows them, a range across
    /// both sides dragged upwards starting where it was let go.
    fn in_order(mut self, diff: Option<&FileDiff>) -> Self {
        if let (Some(lines), Some(diff)) = (self.lines, diff)
            && lines.crosses_sides()
            && diff.locate(lines.start_old_side, lines.start_line) > diff.locate(lines.old_side, lines.line)
        {
            self.lines = Some(LineRange::new(lines.old_side, lines.line, lines.start_old_side, lines.start_line));
        }
        self
    }

    /// As a comment's card says where it is: "line R67", "the file".
    fn place(&self) -> String {
        match self.lines {
            Some(_) => self.label().replacen("Comment on ", "", 1),
            None => "the file".to_owned(),
        }
    }

    /// As the comment box says it: "Comment on lines R67–R72", or "Comment
    /// on lines L45–R894" across both sides.
    pub fn label(&self) -> String {
        match self.lines {
            None => "Comment on the file".to_owned(),
            Some(lines) if lines.start_line == lines.line && !lines.crosses_sides() => {
                format!("Comment on line {}", lines.label())
            }
            Some(lines) => format!("Comment on lines {}", lines.label()),
        }
    }

    /// The comment `text` there, on lines that read `code`.
    pub fn comment(&self, text: String, code: Option<String>) -> LineComment {
        LineComment::on(self.path.clone(), self.lines, text, code)
    }

    /// The lines it's on, as the diff marks them: a range across both sides
    /// as the lines it covers on each (from `diff`, its file's), since the
    /// diff would mark more.
    fn ranges(&self, diff: Option<&FileDiff>) -> Vec<DiffLineRange> {
        let Some(lines) = self.lines else { return Vec::new() };
        let range = |old: bool, first: u32, last: u32| {
            DiffLineRange::new(self.path.clone(), side(old), first as usize, last as usize)
        };
        if !lines.crosses_sides() {
            return vec![range(lines.old_side, lines.start_line, lines.line)];
        }
        let covered =
            diff.and_then(|diff| diff.covered((lines.start_old_side, lines.start_line), (lines.old_side, lines.line)));
        match covered {
            Some(sides) => (sides.into_iter().zip([true, false]))
                .filter_map(|(span, old)| span.map(|(first, last)| range(old, first, last)))
                .collect(),
            None => vec![range(lines.start_old_side, lines.start_line, lines.line).with_end_side(side(lines.old_side))],
        }
    }

    /// The line the comment shows under: its last.
    fn position(&self) -> Option<DiffLinePosition> {
        self.lines.map(|lines| DiffLinePosition::new(self.path.clone(), side(lines.old_side), lines.line as usize))
    }
}

/// Whether `side` is the old one: removed lines.
fn is_old(side: DiffSide) -> bool {
    side == DiffSide::Original
}

/// The diff's side for old (or new) lines.
fn side(old: bool) -> DiffSide {
    if old { DiffSide::Original } else { DiffSide::Modified }
}

/// How a diff is laid out in `layout`.
fn layout_mode(layout: ReviewLayout) -> DiffMode {
    match layout {
        ReviewLayout::Split => DiffMode::Split,
        ReviewLayout::Unified => DiffMode::Unified,
    }
}

fn to_line(line: usize) -> u32 {
    u32::try_from(line).unwrap_or(u32::MAX)
}

/// The comment being written, or a written one being changed.
struct Composer {
    target: Target,
    input: Entity<TextareaState>,
    /// The index of the written comment it changes.
    editing: Option<usize>,
}

/// What the work changed, as the git connector read it last, with its diff
/// from the cache.
#[derive(Default)]
struct Loaded {
    /// The diff's name in the cache: what's shown.
    key: String,
    files: Vec<FileChange>,
    /// Each file's version at the head (`DELETED` for a deleted one), and
    /// at the base, where it was there.
    versions: HashMap<String, String>,
    old_versions: HashMap<String, String>,
    /// How many commits it shows.
    commits: usize,
    /// Where the threads are in the work as it is now, when it moved since it was asked for.
    places: HashMap<u64, ThreadPlace>,
    /// Each file's diff, by path: the lines a range across both sides is on.
    diffs: HashMap<String, FileDiff>,
    /// The patch the diff view shows, to tell an update that changes nothing in it.
    patch: String,
    /// The one commit it shows, none for all the work.
    commit: Option<String>,
}

/// Where the review's work lands, as its header shows it: `base ← head`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lands {
    /// The local branch it merges into.
    base: String,
    head: String,
    /// How many commits of `base` the branch lacks, while the review follows the branches.
    behind: Option<usize>,
    /// The files merging it into `base` would conflict on, as the git connector last found.
    conflicts: Option<Vec<String>>,
}

impl Lands {
    /// Where the work `snapshot` pinned lands, as `git` (the connector's
    /// last read, if any) has its branches now.
    fn of(snapshot: &ReviewSnapshot, git: Option<&ReviewGit>) -> Option<Self> {
        let head = snapshot.branch.clone()?;
        let stored = snapshot.base_branch.clone()?;
        let base = git.and_then(|git| git.base.as_ref()).map_or(stored, |tip| tip.branch.clone());
        let behind = git.and_then(|git| git.behind_target.as_ref().map(|behind| behind.commits));
        let conflicts = git.and_then(|git| git.conflicts.clone());
        Some(Self { base, head, behind, conflicts })
    }
}

/// What the screen last loaded from: the review's snapshot, what the git
/// connector read of it, and whether it's reading it again.
type Seen = (Option<ReviewSnapshot>, Option<ReviewGit>, bool);

/// A comment not sent yet, a thread or the comment box, under a line or a file's header.
#[derive(Clone)]
enum Note {
    Written { index: usize, comment: LineComment },
    Thread(ThreadCard),
    Composer { label: String, input: Entity<TextareaState>, editing: bool },
}

/// A comment thread as its card shows it.
#[derive(Clone)]
struct ThreadCard {
    thread: CommentThread,
    /// Where it is, in words.
    place: String,
    /// Who wrote each of its comments.
    authors: Vec<String>,
    /// What shows by each comment's time, of one on GitHub that's on its way, didn't go or was posted for the operator.
    marks: Vec<Option<&'static str>>,
    /// Shown in full: a resolved or outdated one is folded until it's opened.
    expanded: bool,
    /// Whether its review still takes replies.
    open: bool,
    /// Opened in place in the Overview: its code shows, and Files is a link away.
    inline: bool,
    /// The reply being written in it.
    reply: Option<Entity<TextareaState>>,
    pending: Vec<(usize, String)>,
    reviewing: bool,
    now: i64,
    /// What its comments embed.
    shown: Arc<Shown>,
}

/// Something the Overview's stream shows, in its place in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moment<'a> {
    Commit(&'a ReviewCommit),
    /// The `index`th event of the review's timeline.
    Event(usize, &'a ReviewEvent),
}

/// The review's commits (as it keeps them from when it was last asked for)
/// and what happened to it, in one stream, oldest first; a commit goes
/// before what happened at the same second.
pub fn stream(request: &ReviewRequest) -> Vec<Moment<'_>> {
    let commits = request.snapshot.as_ref().map_or(&[][..], |snap| snap.commits.as_slice());
    stream_with_commits(request, commits)
}

fn stream_with_commits<'a>(request: &'a ReviewRequest, commits: &'a [ReviewCommit]) -> Vec<Moment<'a>> {
    let mut commits: Vec<_> = commits.iter().rev().collect();
    commits.sort_by_key(|commit| commit.time);
    let mut commits = commits.into_iter().peekable();
    let mut moments = Vec::new();
    for (index, event) in request.timeline.iter().enumerate() {
        while let Some(commit) = commits.next_if(|commit| commit.time <= event.at) {
            moments.push(Moment::Commit(commit));
        }
        moments.push(Moment::Event(index, event));
    }
    moments.extend(commits.map(Moment::Commit));
    moments
}

/// What a thread on a file says on its compact card: how many replies it
/// has, or that it's resolved or outdated.
pub fn thread_status(thread: &CommentThread) -> String {
    if thread.resolved {
        return "Resolved".to_owned();
    }
    if thread.outdated {
        return "Outdated".to_owned();
    }
    match thread.comments.len().saturating_sub(1) {
        0 => String::new(),
        1 => "1 reply".to_owned(),
        replies => format!("{replies} replies"),
    }
}

/// What happened to a review, as its timeline says it: the icon and the
/// sentence. `who` did it and `place` says where a thread is; `party` names
/// someone who reviews, and `reviewers` are whom it waits on. An answer an
/// agent wrote down is the operator's, given in the chat.
pub fn event_line(
    event: &ReviewEvent,
    who: &str,
    place: impl Fn(u64) -> String,
    party: impl Fn(&Party) -> String,
    reviewers: &[Party],
) -> (IconName, String) {
    let recorded = matches!(event.by, Actor::Agent { .. });
    let whom = |added: &Party| if added.is_operator() { "you".to_owned() } else { party(added) };
    match &event.what {
        ReviewChange::Requested { version: None } => (IconName::Eye, format!("{who} asked for a review")),
        ReviewChange::Requested { .. } | ReviewChange::Updated { .. } => {
            let names: Vec<String> = reviewers.iter().map(whom).collect();
            let again = if matches!(event.what, ReviewChange::Updated { .. }) { " again" } else { "" };
            let mut line = match names.as_slice() {
                [] => format!("{who} asked for a review{again}"),
                [one] => format!("{who} asked {one} to review{again}"),
                [rest @ .., last] => format!("{who} asked {} and {last} to review{again}", rest.join(", ")),
            };
            if let Some(version) = event.version() {
                line.push_str(" · ");
                line.push_str(version.short_head());
            }
            (IconName::Eye, line)
        }
        ReviewChange::Submitted { verdict, .. } if recorded => {
            let said = match verdict {
                Verdict::Approved => "Approved".to_owned(),
                Verdict::ChangesRequested => "Changes requested".to_owned(),
                Verdict::Closed => "Closed".to_owned(),
                Verdict::Merge => "Merge asked for".to_owned(),
                Verdict::Commented => "Comments".to_owned(),
                Verdict::Chose(choice) => format!("{choice} chosen"),
            };
            (verdict_icon(verdict), format!("{said} by you in chat (recorded by {who})"))
        }
        ReviewChange::Submitted { verdict, .. } => {
            let did = match verdict {
                Verdict::Approved => "approved".to_owned(),
                Verdict::ChangesRequested => "requested changes".to_owned(),
                Verdict::Closed => "closed the review".to_owned(),
                Verdict::Merge => "asked for the merge, without a review".to_owned(),
                Verdict::Commented => "commented".to_owned(),
                Verdict::Chose(choice) => format!("chose {choice}"),
            };
            (verdict_icon(verdict), format!("{who} {did}"))
        }
        ReviewChange::Commented { thread } => {
            (IconName::MessageSquare, format!("{who} commented on {}", place(*thread)))
        }
        ReviewChange::Comment { .. } => (IconName::MessageSquare, format!("{who} commented")),
        ReviewChange::Resolved { thread } => {
            (IconName::CircleCheck, format!("{who} resolved the thread on {}", place(*thread)))
        }
        ReviewChange::Reopened { thread } => {
            (IconName::MessageSquare, format!("{who} reopened the thread on {}", place(*thread)))
        }
        ReviewChange::Merged { commit, subject } => {
            let short = commit.get(..7).unwrap_or(commit);
            let by = if matches!(event.by, Actor::App) { String::new() } else { format!(" by {who}") };
            (IconName::GitMerge, format!("Merged as {short}{by}: {subject}"))
        }
        ReviewChange::ReviewerAdded { party: added, .. } => {
            (IconName::UserPlus, format!("{who} asked {} to review", whom(added)))
        }
        ReviewChange::Cancelled => (IconName::CircleX, format!("{who} cancelled the review")),
    }
}

fn verdict_icon(verdict: &Verdict) -> IconName {
    match verdict {
        Verdict::Approved | Verdict::Chose(_) => IconName::Check,
        Verdict::Merge => IconName::GitMerge,
        Verdict::Closed => IconName::CircleX,
        Verdict::ChangesRequested | Verdict::Commented => IconName::MessageSquare,
    }
}

type HeaderPositions = Vec<(SharedString, Pixels)>;

/// A press on a line's add button that drags over other lines selects
/// them, as one on the line numbers does, and letting go comments on them.
/// The diff keeps a press on the button to itself, so it's followed here.
#[derive(Default)]
struct AddDrag {
    /// The line under the pointer.
    hovered: RefCell<Option<DiffLinePosition>>,
    /// The line a press the diff kept to itself started on, while it's held.
    from: RefCell<Option<DiffLinePosition>>,
    /// The lines it was dragged over.
    range: RefCell<Option<DiffLineRange>>,
}

impl AddDrag {
    /// The pointer is over `line` now. While a press drags, the lines from
    /// where it started to `line` (none back on that one) are selected, if
    /// it's in the same file, and on their side unless the diff is
    /// `unified`, which shows both sides' lines in one column: whether they changed.
    fn hover(&self, line: Option<&DiffLinePosition>, unified: bool) -> bool {
        self.hovered.replace(line.cloned());
        let from = self.from.borrow();
        let (Some(from), Some(to)) = (from.as_ref(), line) else { return false };
        if from.path() != to.path() || (from.side() != to.side() && !unified) {
            return false;
        }
        let range = (from != to).then(|| {
            DiffLineRange::new(from.path().clone(), from.side(), from.line(), to.line()).with_end_side(to.side())
        });
        self.range.replace(range);
        true
    }
}

#[derive(Default)]
struct ScrollSelection {
    drawn: RefCell<HeaderPositions>,
    /// Header positions after the explicit jump, refreshed until the user scrolls.
    held: RefCell<Option<HeaderPositions>>,
    input: Cell<bool>,
    dragging_scrollbar: Cell<bool>,
    /// The diff was drawn once: it knows how wide it is from then on.
    painted: Cell<bool>,
}

pub struct ReviewScreen {
    pub id: ReviewId,
    /// The thread that asked, and its title.
    thread: Option<(ThreadRef, String)>,
    reviews: Entity<Reviews>,
    /// The repository's top, which the files' paths start from.
    root: PathBuf,
    /// The repo folder, whose operator writes the comments.
    repo: PathBuf,
    /// The folder of the work, held while the review is open: its watch, which
    /// reads its branch again as it moves, lives as long.
    _folder: Entity<Folder>,
    pub tab: ScreenTab,
    /// Shown in a pane beside a chat: narrow, with its own header, unified, no file list.
    pane: bool,
    mode: DiffMode,
    loaded: Option<Result<Loaded, String>>,
    requested: Option<ReviewSnapshot>,
    /// What it loaded from last.
    seen: Option<Seen>,
    /// The diff asked of the git connector, by its name in the cache, until it's there.
    waiting: Option<String>,
    /// The diffs asked of the git connector, as they stand.
    content: Entity<Live<Vec<ContentRequest>>>,
    /// Has the git connector follow its branches while it's shown.
    on_screen: Option<crate::connectors::OnScreen>,
    /// Where the work lands, read with the branches; none without them.
    lands: Option<Lands>,
    copy: Entity<CopyFeedback>,
    viewed: HashSet<String>,
    diff: Entity<DiffState>,
    filter: Entity<InputState>,
    /// The explicitly selected file or the file at the top of the diff.
    selected: Option<String>,
    composer: Option<Composer>,
    /// The one commit Files shows, opened from the Overview; none for all the work.
    commit: Option<ReviewCommit>,
    /// The commits whose authors were asked for, to show their faces.
    authors_of: Vec<String>,
    /// The resolved and outdated threads opened by hand.
    expanded: HashSet<u64>,
    /// The threads opened in place in the Overview.
    overview_open: HashSet<u64>,
    /// The reply being written, and the thread it's in.
    reply: Option<(u64, Entity<TextareaState>)>,
    /// Who the review's actors are, in words.
    names: Vec<(Actor, String)>,
    /// Who could review it, in words: the operator, the bots and the people.
    parties: Vec<(Party, String)>,
    /// The comment on the whole, at the end of the Overview.
    overall: Entity<TextareaState>,
    scroll_selection: Rc<ScrollSelection>,
    /// The Overview's scroll, and what holds the reader's place in it as it changes.
    overview_scroll: ScrollHandle,
    keep_place: KeepPlace,
    add_drag: Rc<AddDrag>,
    focus: FocusHandle,
    loading: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ScreenEvent> for ReviewScreen {}

impl ReviewScreen {
    /// Review `id`, of the work in `folder`, which `thread` (with its title) asked for.
    pub fn new(
        id: ReviewId,
        thread: Option<(ThreadRef, String)>,
        reviews: Entity<Reviews>,
        folder: &Entity<Folder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = folder.read(cx).path().to_path_buf();
        let root = folder.read(cx).info.root.clone().unwrap_or_else(|| path.clone());
        let mode = layout_mode(crate::ui::places::store().read(|state| state.review_layout));
        let diff = crate::ui::diff_view::state(mode, cx);
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files"));
        let overall = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 16).placeholder("Add a comment…");
            input.set_value(reviews.read(cx).overall(id).to_owned(), window, cx);
            input
        });
        let content = Live::new(&[ContentRequest::KIND], ar_store::git_content::all_requests, cx);
        let subscriptions = vec![
            cx.observe(&reviews, |this, _, cx| {
                if Some(this.seen_now(cx)) != this.seen {
                    this.load(cx);
                }
                this.sync_viewed(cx);
                cx.notify();
            }),
            // The diff it waits for came, or couldn't.
            cx.observe(&content, |this, _, cx| {
                if this.waiting.is_some() {
                    this.load(cx);
                }
            }),
            cx.subscribe_in(&diff, window, |this, _, event: &DiffEvent, window, cx| {
                if let DiffEvent::SelectionEnded(range) = event {
                    this.compose(Target::of_range(range), None, window, cx);
                }
            }),
            cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.observe_keystrokes(|this: &mut Self, event, window, cx| {
                if this.focus.contains_focused(window, cx)
                    && event.action.as_ref().is_some_and(|action| {
                        matches!(
                            action.name(),
                            "diff::ScrollUp"
                                | "diff::ScrollDown"
                                | "diff::PageUp"
                                | "diff::PageDown"
                                | "diff::First"
                                | "diff::Last"
                        )
                    })
                {
                    this.scroll_selection.input.set(true);
                    cx.notify();
                }
            }),
            cx.subscribe(&overall, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    let id = this.id;
                    this.reviews.update(cx, |reviews, cx| reviews.set_overall(id, &text, cx));
                }
            }),
        ];
        let mut this = Self {
            id,
            thread,
            reviews,
            root,
            repo: path,
            _folder: folder.clone(),
            tab: ScreenTab::Overview,
            pane: false,
            mode,
            loaded: None,
            requested: None,
            seen: None,
            waiting: None,
            content,
            on_screen: Some(crate::connectors::OnScreen::new(id)),
            lands: None,
            copy: CopyFeedback::new(cx),
            viewed: HashSet::new(),
            diff,
            filter,
            selected: None,
            composer: None,
            commit: None,
            authors_of: Vec::new(),
            expanded: HashSet::new(),
            overview_open: HashSet::new(),
            reply: None,
            names: Vec::new(),
            parties: Vec::new(),
            overall,
            scroll_selection: Rc::default(),
            overview_scroll: ScrollHandle::new(),
            keep_place: KeepPlace::default(),
            add_drag: Rc::default(),
            focus: cx.focus_handle(),
            loading: Task::ready(()),
            _subscriptions: subscriptions,
        };
        // What was read last shows at once; the git connector reads it again now.
        crate::data::apply(ar_data::Actor::App, ReviewGitAction::Ask { review: id }, cx);
        this.load(cx);
        this
    }

    /// Whether the review is on screen: only then does the connector follow its branches.
    /// One shown again reads them anew.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if shown == self.on_screen.is_some() {
            return;
        }
        if shown {
            self.on_screen = Some(crate::connectors::OnScreen::new(self.id));
            crate::data::apply(ar_data::Actor::App, ReviewGitAction::Ask { review: self.id }, cx);
        } else {
            self.on_screen = None;
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    /// Whether the keys are in the review.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    /// Says who the review's actors are, and who could review it.
    pub fn set_names(&mut self, names: Vec<(Actor, String)>, parties: Vec<(Party, String)>, cx: &mut Context<Self>) {
        self.names = names;
        self.parties = parties;
        cx.notify();
    }

    fn party_name(&self, party: &Party) -> String {
        if let Some((_, name)) = self.parties.iter().find(|(named, _)| named == party) {
            return name.clone();
        }
        match party {
            Party::Person { id } | Party::Bot { id } => id.clone(),
        }
    }

    fn name(&self, actor: &Actor) -> String {
        if let Some((_, name)) = self.names.iter().find(|(named, _)| named == actor) {
            return name.clone();
        }
        match actor {
            Actor::Operator => "You".into(),
            Actor::Bot { id } | Actor::Person { id } => id.clone(),
            Actor::Agent { .. } => "The agent".into(),
            Actor::App => "Agent Hub".into(),
            Actor::Host { host } => host.label().into(),
        }
    }

    /// What the screen would load from now: the review's snapshot, what the
    /// git connector read of it, and whether it's reading it again.
    fn seen_now(&self, cx: &App) -> Seen {
        let reviews = self.reviews.read(cx);
        let snapshot = reviews.request(self.id).and_then(|request| request.snapshot.clone());
        (snapshot, reviews.git(self.id).cloned(), reviews.is_updating(self.id))
    }

    /// Whether the git connector is reading the review, or the diff to show, now.
    fn updating(&self) -> bool {
        self.seen.as_ref().is_some_and(|(_, _, updating)| *updating) || self.waiting.is_some()
    }

    /// Shows what the git connector last read of the review (the branches'
    /// comparison as they are, or what landed of a merged review), or of the
    /// one commit opened from the Overview, with its diff from the cache;
    /// a diff the cache doesn't have yet is asked of the connector, and
    /// shown once it's there. It never runs git.
    fn load(&mut self, cx: &mut Context<Self>) {
        let seen = self.seen_now(cx);
        let (next, git, updating) = seen.clone();
        let request_changed = self.requested != next;
        self.seen = Some(seen);
        self.requested = next;
        self.look_up_authors(cx);
        let Some(snapshot) = self.requested.clone() else {
            // Nothing pinned: it's being pinned, or it shows no commits.
            self.loaded = if updating { None } else { Some(Ok(Loaded::default())) };
            self.lands = None;
            cx.notify();
            return;
        };
        self.lands = Lands::of(&snapshot, git.as_ref());
        let one_commit = self.commit.as_ref().map(|commit| commit.id.clone());
        let content = match (one_commit.clone(), git.as_ref().and_then(|git| git.range.as_ref())) {
            (Some(commit), _) => Content::Commit { commit },
            (None, Some(range)) => Content::Range { base: range.base.clone(), head: range.head.clone() },
            // Not read yet: the connector was asked as the screen opened.
            (None, None) => {
                if !updating {
                    self.loaded = Some(git.and_then(|git| git.error).map_or_else(|| Ok(Loaded::default()), Err));
                }
                cx.notify();
                return;
            }
        };
        let Some(key) = content.key() else { return };
        let places: HashMap<u64, ThreadPlace> =
            git.as_ref().map_or_default(|git| git.threads.iter().map(|place| (place.id, place.clone())).collect());
        let commits = git.as_ref().map_or(0, |git| git.commits.len());
        // The diff shown already: what's said of it may still have changed.
        if !request_changed
            && let Some(Ok(loaded)) = &mut self.loaded
            && loaded.key == key
        {
            if one_commit.is_none() {
                loaded.places = places;
                loaded.commits = commits;
            }
            cx.notify();
            return;
        }
        let asked = self.content.read(cx).get().iter().find(|request| request.content == content).cloned();
        let root = git.and_then(|git| git.root).unwrap_or_else(|| self.root.clone());
        let cache = ar_store::git_content::cache_dir();
        let wanted = content.clone();
        let read = cx.background_spawn(async move {
            let diff = ar_store::git_content::diff(&cache, &wanted)?;
            let diffs: HashMap<String, FileDiff> =
                ar_repo::diff::parse(&diff.patch).into_iter().map(|diff| (diff.path().to_owned(), diff)).collect();
            Some((diff, diffs))
        });
        self.loading = cx.spawn(async move |this, cx| {
            let read = read.await;
            let _ = this.update(cx, |this, cx| {
                let Some((diff, diffs)) = read else {
                    let failed = asked.and_then(|asked| asked.failed);
                    match failed {
                        Some(error) if this.waiting.as_deref() == Some(key.as_str()) => {
                            this.waiting = None;
                            this.loaded = Some(Err(error));
                            this.viewed.clear();
                        }
                        // Not in the cache: the git connector reads it, and it's shown then.
                        _ if this.waiting.as_deref() != Some(key.as_str()) => {
                            this.waiting = Some(key);
                            crate::data::apply(ar_data::Actor::App, GitContentAction::Ask { root, content }, cx);
                        }
                        _ => {}
                    }
                    cx.notify();
                    return;
                };
                this.waiting = None;
                let files = diff.files();
                let mut parsed: HashMap<String, DiffFile> = DiffFile::parse(&diff.patch)
                    .unwrap_or_else(|err| {
                        tracing::warn!("Couldn't read the review's diff: {err}");
                        Vec::new()
                    })
                    .into_iter()
                    .map(|file| (file.path().to_string(), file))
                    .collect();
                let shown = files.iter().filter_map(|file| parsed.remove(&file.path)).collect();
                // The same patch of the same thing stays as it is, scroll included; a new one
                // is shown from the file the reader was at.
                let before = this.loaded.as_ref().and_then(|loaded| loaded.as_ref().ok());
                let unchanged = before.is_some_and(|loaded| loaded.patch == diff.patch && loaded.commit == one_commit);
                let place = before
                    .filter(|loaded| loaded.commit == one_commit)
                    .and_then(|loaded| reader_place(&loaded.files, this.selected.as_deref(), &files));
                if this.selected.as_ref().is_none_or(|path| !files.iter().any(|file| file.path == *path)) {
                    this.selected = files.first().map(|file| file.path.clone());
                }
                if !unchanged {
                    set_files(&this.diff, shown, cx);
                    if let Some(path) = place {
                        this.keep_place(&path, cx);
                    }
                }
                // A commit's lines aren't the work's: its threads stay where the work has them.
                let (places, commits) = if one_commit.is_some() {
                    let loaded = this.loaded.take().and_then(Result::ok);
                    (loaded.map_or_else(HashMap::new, |loaded| loaded.places), 1)
                } else {
                    (places, commits)
                };
                let versions = diff.blobs.into_iter().collect();
                let old_versions = diff.old_blobs.into_iter().collect();
                let (patch, commit) = (diff.patch, one_commit);
                this.loaded =
                    Some(Ok(Loaded { key, files, versions, old_versions, commits, places, diffs, patch, commit }));
                this.sync_viewed(cx);
                cx.notify();
            });
        });
    }

    /// `thread` where the work as it is now has it.
    fn live_thread<'a>(&self, thread: &'a CommentThread) -> Cow<'a, CommentThread> {
        let place = self
            .loaded
            .as_ref()
            .and_then(|loaded| loaded.as_ref().ok())
            .and_then(|loaded| loaded.places.get(&thread.id))
            .filter(|_| !thread.outdated);
        place.map_or(Cow::Borrowed(thread), |place| Cow::Owned(place.applied(thread)))
    }

    fn file_version(&self, path: &str) -> Option<&str> {
        self.loaded.as_ref()?.as_ref().ok()?.versions.get(path).map(String::as_str)
    }

    /// The diff of the file at `path`, as shown.
    fn file_diff(&self, path: &str) -> Option<&FileDiff> {
        self.loaded.as_ref()?.as_ref().ok()?.diffs.get(path)
    }

    /// Keep automatic folding in step with Viewed changes, preserving manual folds on other files.
    fn sync_viewed(&mut self, cx: &mut Context<Self>) {
        let reviews = self.reviews.read(cx);
        let viewed = self
            .files()
            .iter()
            .filter(|file| {
                reviews.viewed_status(self.id, &file.path, self.file_version(&file.path)) == ViewStatus::Viewed
            })
            .map(|file| file.path.clone())
            .collect::<HashSet<_>>();
        self.diff.update(cx, |diff, cx| {
            diff.set_files_collapsed(viewed.difference(&self.viewed).cloned().map(SharedString::from), true, cx);
            diff.set_files_collapsed(self.viewed.difference(&viewed).cloned().map(SharedString::from), false, cx);
        });
        self.viewed = viewed;
    }

    fn files(&self) -> &[FileChange] {
        match &self.loaded {
            Some(Ok(loaded)) => &loaded.files,
            _ => &[],
        }
    }

    /// Whether the review still takes comments and an answer.
    fn open(&self, cx: &App) -> bool {
        self.reviews.read(cx).get(self.id).is_some_and(|r| r.is_open() && (r.remote.is_none() || r.on_github()))
    }

    /// Whether it's a pull request from a host that isn't answered here.
    fn read_only(&self, cx: &App) -> bool {
        self.reviews.read(cx).get(self.id).is_some_and(|review| review.remote.is_some() && !review.on_github())
    }

    /// What shows beside the time of something said on a pull request from GitHub: that it's on its
    /// way, that it didn't go, or (for a bot's or agent's words that were posted) that it did for the operator.
    fn sent_mark(
        &self,
        by: &Actor,
        remote: Option<&RemoteId>,
        waiting: Option<github_edits::Mark>,
        cx: &App,
    ) -> Option<&'static str> {
        if !self.reviews.read(cx).get(self.id).is_some_and(CodeReview::on_github) {
            return None;
        }
        match (remote.is_some(), waiting) {
            (_, Some(github_edits::Mark::Sending)) => Some("Sending…"),
            (_, Some(github_edits::Mark::NotSent)) => Some("Not sent"),
            (true, None) if matches!(by, Actor::Bot { .. } | Actor::Agent { .. }) => Some("Posted to GitHub for you"),
            (false, None) if *by == Actor::Operator => Some("Not sent"),
            _ => None,
        }
    }

    /// What shows while the git connector hasn't pinned what the review's
    /// last request asked for (it can't be approved or merged then): that
    /// it's pinning, or why it couldn't.
    fn pinning(&self, cx: &App) -> Option<String> {
        let request = self.reviews.read(cx).request(self.id).filter(|request| request.unpinned())?;
        Some(
            request
                .pin_error()
                .map_or_else(|| "Pinning the diff…".to_owned(), |error| format!("Couldn't pin the diff: {error}")),
        )
    }

    /// Marks the version of `path` now there viewed, folding it, or takes the mark back.
    pub fn set_viewed(&mut self, path: &str, viewed: bool, cx: &mut Context<Self>) {
        let Some(blob) = self.file_version(path).map(str::to_owned) else { return };
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.set_reviewed(id, path, blob, viewed, cx));
        self.sync_viewed(cx);
        cx.notify();
    }

    fn toggle_viewed(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else { return };
        self.set_viewed(&path, !self.viewed.contains(&path), cx);
    }

    /// Selects `path` and scrolls it as close to the top as the diff allows.
    pub fn select(&mut self, path: &str, cx: &mut Context<Self>) {
        self.selected = Some(path.to_owned());
        self.tab = ScreenTab::Files;
        self.scroll_selection.held.replace(Some(Vec::new()));
        self.scroll_selection.input.set(false);
        self.diff.update(cx, |diff, cx| diff.scroll_to_file(path, cx));
        cx.notify();
    }

    /// Puts the diff, just replaced by an update, back at the file the reader was at: the one
    /// place that keeps Files' scroll, to be swapped for the diff view's own scroll anchor
    /// (a line and its offset) where gpui-component offers one.
    fn keep_place(&mut self, path: &str, cx: &mut Context<Self>) {
        tracing::info!("Kept the review's place at {path}");
        self.selected = Some(path.to_owned());
        self.scroll_selection.held.replace(Some(Vec::new()));
        self.scroll_selection.input.set(false);
        self.diff.update(cx, |diff, cx| diff.scroll_to_file(path, cx));
    }

    /// Selects the file `delta` places from the selected one, among those the filter shows.
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let query = self.filter.read(cx).value().to_string();
        let shown: Vec<String> = filter_files(self.files(), &query).into_iter().map(|file| file.path.clone()).collect();
        let at = self.selected.as_ref().and_then(|selected| shown.iter().position(|path| path == selected));
        let next = match at {
            Some(at) => at.checked_add_signed(delta).filter(|next| *next < shown.len()),
            None => (!shown.is_empty()).then_some(0),
        };
        if let Some(path) = next.and_then(|next| shown.get(next)).cloned() {
            self.select(&path, cx);
        }
    }

    /// Opens the comment box on `target`, with the text of written comment `editing`.
    fn compose(&mut self, target: Target, editing: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        // A commit's lines aren't where the work's threads are: comments go on all of it.
        if !self.open(cx) || self.commit.is_some() {
            self.diff.update(cx, |diff, cx| diff.set_selected_lines(None, cx));
            return;
        }
        let text = editing
            .and_then(|index| self.reviews.read(cx).written(self.id).get(index))
            .map_or_default(|comment| comment.text.clone());
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(2, 12).placeholder("Leave a comment");
            input.set_value(text, window, cx);
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let diff = self.file_diff(&target.path);
        let target = target.in_order(diff);
        self.composer = Some(Composer { target, input, editing });
        // Its lines show tinted instead (see `render_files`).
        self.diff.update(cx, |diff, cx| diff.set_selected_lines(None, cx));
        cx.notify();
    }

    /// Adds the comment being written, or keeps the change to a written one.
    fn keep_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = self.composer.take() else { return };
        let text = composer.input.read(cx).value().trim().to_owned();
        let id = self.id;
        let code = self.code_of(&composer.target);
        self.reviews.update(cx, |reviews, cx| {
            if let Some(index) = composer.editing {
                reviews.edit_comment(id, index, &text, cx);
            } else {
                reviews.add_comment(id, composer.target.comment(text, code), cx);
            }
        });
        self.end_composing(window, cx);
    }

    /// The lines `target` is on, as the review shows them: what its thread
    /// is found by after an update, and shown with once it's outdated. A
    /// range across both sides is all the diff's lines from its start to
    /// its end, marked removed, added or unchanged.
    fn code_of(&self, target: &Target) -> Option<String> {
        let lines = target.lines?;
        if lines.crosses_sides() {
            let diff = self.file_diff(&target.path)?;
            return diff.excerpt((lines.start_old_side, lines.start_line), (lines.old_side, lines.line));
        }
        // The diff has each file whole: its lines on either side are there.
        let diff = self.file_diff(&target.path)?;
        let [old, new] = diff.sides::<&str>(None);
        let side = if lines.old_side { old } else { new };
        let text: Vec<&str> = side
            .into_iter()
            .filter(|(number, _)| (lines.start_line..=lines.line).contains(number))
            .map(|(_, text)| text)
            .collect();
        (!text.is_empty()).then(|| text.join("\n"))
    }

    fn cancel_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer = None;
        self.end_composing(window, cx);
    }

    fn end_composing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diff.update(cx, |diff, cx| diff.set_selected_lines(None, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn remove_comment(&mut self, index: usize, cx: &mut Context<Self>) {
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.remove_comment(id, index, cx));
        if self.composer.as_ref().is_some_and(|composer| composer.editing.is_some()) {
            self.composer = None;
        }
    }

    /// Asks the profile connector who wrote the review's commits, as it keeps
    /// them, for their faces in the Overview: initials until it knows.
    fn look_up_authors(&mut self, cx: &mut Context<Self>) {
        let commits = self.requested.as_ref().map_or(&[][..], |snapshot| snapshot.commits.as_slice());
        let shas: Vec<String> = commits.iter().map(|commit| commit.id.clone()).collect();
        if shas.is_empty() || shas == self.authors_of {
            return;
        }
        let authors = commits
            .iter()
            .map(|commit| ar_profiles::CommitAuthor {
                sha: commit.id.clone(),
                name: commit.author.clone(),
                email: commit.email.clone(),
            })
            .collect();
        self.authors_of = shas;
        let ask = ar_profiles::data::Ask::Authors { authors };
        let action = ar_profiles::data::ProfileAction::Ask { repo: self.repo.clone(), ask };
        crate::data::apply(ar_data::Actor::App, action, cx);
    }

    /// Shows what `commit` changed on its own in Files.
    fn open_commit(&mut self, commit: ReviewCommit, cx: &mut Context<Self>) {
        self.composer = None;
        self.commit = Some(commit);
        self.tab = ScreenTab::Files;
        self.loaded = None;
        self.load(cx);
        cx.notify();
    }

    /// Back to all the work's changes in Files, from one commit's.
    fn show_all_changes(&mut self, cx: &mut Context<Self>) {
        if self.commit.take().is_some() {
            self.load(cx);
        }
        cx.notify();
    }

    /// Opens thread `id` in Files, at its lines.
    fn open_thread(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(thread) = self.reviews.read(cx).request(self.id).and_then(|request| request.thread(id)).cloned()
        else {
            return;
        };
        let Some(target) = Target::of_thread(&self.live_thread(&thread)) else { return };
        self.show_all_changes(cx);
        // Folded, it opens.
        if thread.is_settled() {
            self.expanded.insert(id);
        }
        self.select(&target.path, cx);
        if let Some(position) = target.position() {
            self.diff.update(cx, |diff, cx| {
                if diff.has_line(&position) {
                    diff.scroll_to_line(position, cx);
                }
            });
        }
    }

    /// Opens a thread's compact card in the Overview in place, or folds it again.
    fn toggle_in_overview(&mut self, thread: u64, cx: &mut Context<Self>) {
        if !self.overview_open.remove(&thread) {
            self.overview_open.insert(thread);
        }
        cx.notify();
    }

    /// Unfolds a resolved or outdated thread, or folds it again.
    fn toggle_thread(&mut self, thread: u64, cx: &mut Context<Self>) {
        if !self.expanded.remove(&thread) {
            self.expanded.insert(thread);
        }
        cx.notify();
    }

    /// Opens the reply box in `thread`.
    fn start_reply(&mut self, thread: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open(cx) {
            return;
        }
        let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 12).placeholder("Reply"));
        input.update(cx, |input, cx| input.focus(window, cx));
        self.reply = Some((thread, input));
        cx.notify();
    }

    /// Sends the reply being written.
    fn send_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((thread, input)) = self.reply.take() else { return };
        let text = input.read(cx).value().to_string();
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.reply(id, thread, Some(text), None, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn cancel_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reply = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Resolves `thread`, with the reply being written in it.
    fn resolve(&mut self, thread: u64, window: &mut Window, cx: &mut Context<Self>) {
        let replying = self.reply.take_if(|(replying, _)| *replying == thread);
        let text = replying.map(|(_, input)| input.read(cx).value().to_string());
        // Resolved, it folds away again.
        self.expanded.remove(&thread);
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.reply(id, thread, text, Some(true), cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// The header's answer button: approves with nothing pending, otherwise
    /// requests changes with what is.
    fn answer_round(&self, cx: &mut Context<Self>) {
        let verdict =
            if self.reviews.read(cx).pending(self.id) == 0 { Verdict::Approved } else { Verdict::ChangesRequested };
        self.answer(verdict, cx);
    }

    /// Sends what was written with `verdict`. Plain comments keep the screen open.
    fn answer(&self, verdict: Verdict, cx: &mut Context<Self>) {
        if !self.open(cx)
            || self.composer.is_some()
            || self.reply.is_some()
            || (verdict == Verdict::Merge && self.conflicts().is_some())
            || (verdict.merges() && self.pinning(cx).is_some())
        {
            return;
        }
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.answer(id, verdict, cx));
    }

    /// Posts the comment written on the Overview at once, as one in the conversation.
    fn keep_overall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.overall.read(cx).value().trim().to_owned();
        if text.is_empty() || !self.takes_comments(cx) {
            return;
        }
        let id = self.id;
        self.reviews.update(cx, |_, cx| Reviews::post_single(id, LineComment::on(String::new(), None, text, None), cx));
        self.overall.update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    /// Whether its conversation takes comments: unless it was cancelled, even once it's over.
    fn takes_comments(&self, cx: &App) -> bool {
        self.reviews.read(cx).get(self.id).is_some_and(|review| {
            (review.remote.is_none() || review.on_github()) && review.status != ar_tasks::ReviewStatus::Cancelled
        })
    }

    fn press_answer(&mut self, _: &crate::ui::AnswerReview, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.is_some() {
            self.keep_comment(window, cx);
        } else if self.reply.is_some() {
            self.send_reply(window, cx);
        } else if self.tab == ScreenTab::Overview && self.overall.read(cx).focus_handle(cx).is_focused(window) {
            self.keep_overall(window, cx);
        } else {
            self.answer_round(cx);
        }
    }

    /// Shows the review in a pane beside a chat: narrow, so the diff is unified
    /// (the saved layout stays as it was) and the file list and the header's
    /// back button give way to the pane's own header.
    pub fn set_pane(&mut self, cx: &mut Context<Self>) {
        self.pane = true;
        self.mode = DiffMode::Unified;
        self.diff.update(cx, |diff, cx| diff.set_mode(DiffMode::Unified, cx));
        cx.notify();
    }

    /// The pane's header: the ticket and title, Open full and Close.
    fn render_pane_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let title = self.reviews.read(cx).get(self.id).map_or_default(|task| task.title.clone());
        h_flex()
            .flex_none()
            .h(px(40.))
            .pl_3()
            .pr_2()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title)),
            )
            .child(
                Button::new("review-open-full")
                    .icon(icon(IconName::Maximize2, IconSize::Md))
                    .label("Open full")
                    .ghost()
                    .small()
                    .tooltip("Open on its own page")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ScreenEvent::OpenFull))),
            )
            .child(
                Button::new("review-close")
                    .icon(icon(IconName::X, IconSize::Md))
                    .ghost()
                    .small()
                    .accessibility_label("Close review")
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ScreenEvent::Close))),
            )
    }

    /// Lays the diff out as `mode`, in this review and the ones opened from now on.
    fn set_mode(&mut self, mode: DiffMode, cx: &mut Context<Self>) {
        self.mode = mode;
        let layout = if mode == DiffMode::Unified { ReviewLayout::Unified } else { ReviewLayout::Split };
        crate::ui::places::store().update(|state| state.review_layout = layout);
        self.diff.update(cx, |diff, cx| diff.set_mode(mode, cx));
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if key == "escape" {
            cx.stop_propagation();
            if self.composer.is_some() {
                self.cancel_comment(window, cx);
            } else if self.reply.is_some() {
                self.cancel_reply(window, cx);
            } else {
                cx.emit(ScreenEvent::Close);
            }
            return;
        }
        if modifiers.modified() || window.has_focused_input(cx) {
            return;
        }
        match key {
            "j" | "down" => self.step(1, cx),
            "k" | "up" => self.step(-1, cx),
            "v" => self.toggle_viewed(cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The top bar: back, the ticket and the review's title.
    pub fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let title = self.reviews.read(cx).get(self.id).map_or_default(|task| task.title.clone());
        let hosted =
            self.reviews.read(cx).get(self.id).and_then(|review| review.remote.clone().map(|r| (r, review.key())));
        let ticket = self.reviews.read(cx).get(self.id).and_then(CodeReview::ticket);
        let ticket_key = ticket.map(|id| self.reviews.read(cx).ticket_key(id));
        let checks = self.reviews.read(cx).get(self.id).and_then(|r| {
            Some((r.request.hosted.as_ref()?.checks, format!("{}/checks", r.remote.as_ref()?.url.as_deref()?)))
        });
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .px_2()
            .gap_2()
            .text(Text::Sm, cx)
            .child(
                Button::new("review-back")
                    .icon(icon(IconName::ArrowLeft, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip("Back (Esc)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ScreenEvent::Close))),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .text_color(theme.muted_foreground)
                    .children(ticket.map(|ticket| {
                        h_flex()
                            .flex_none()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .id("review-ticket")
                                    .hover_card(Link::Ticket(ticket))
                                    .gap_1p5()
                                    .cursor_pointer()
                                    .hover(|style| style.text_color(theme.foreground))
                                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(ScreenEvent::OpenTask(ticket))))
                                    .child(icon(IconName::SquareKanban, IconSize::Sm))
                                    .child(SharedString::from(ticket_key.clone().unwrap_or_default())),
                            )
                            .child(icon(IconName::ChevronRight, IconSize::Sm))
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.foreground)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(title)),
                    ),
            )
            .children(checks.map(|(checks, url)| {
                let (glyph, color, label) = match checks {
                    ReviewChecks::Passing => (IconName::CircleCheck, theme.success, "Checks passing"),
                    ReviewChecks::Failing => (IconName::CircleX, theme.danger, "Checks failing"),
                    ReviewChecks::Running => (IconName::CircleDot, theme.warning, "Checks running"),
                    ReviewChecks::None => (IconName::CircleDashed, theme.muted_foreground, "No checks"),
                };
                Button::new("review-checks")
                    .icon(icon(glyph, IconSize::Sm).text_color(color))
                    .ghost()
                    .small()
                    .accessibility_label(label)
                    .tooltip(label)
                    .on_click(move |_, _, cx| cx.open_url(&url))
            }))
            .children(hosted.map(|(remote, key)| crate::ui::host_mark::host_chip("review-host".into(), &remote, &key)))
            .into_any_element()
    }

    /// Where the work lands, as a pull request shows it: `main ← work`, each
    /// branch copied by a click. Nothing for a review without branches.
    fn render_lands(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let lands = self.lands.as_ref()?;
        let theme = cx.theme();
        Some(
            h_flex()
                .id("review-lands")
                .role(gpui::Role::Group)
                .aria_label(format!("{} ← {}", lands.base, lands.head))
                .flex_shrink(1.)
                .min_w_0()
                .ml_2()
                .gap_1()
                .child(CopyFeedback::chip(&self.copy, "review-base-branch".into(), lands.base.clone(), cx))
                .child(icon(IconName::ArrowLeft, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                // The head branch gives way first, ending in an ellipsis.
                .child(
                    CopyFeedback::chip(&self.copy, "review-head-branch".into(), lands.head.clone(), cx)
                        .flex_shrink(1.)
                        .min_w_0(),
                ),
        )
    }

    /// That the branch has fallen behind the one the work lands in: the
    /// review still shows only the branch's own changes, and a rebase catches it up.
    fn render_behind(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let lands = self.lands.as_ref()?;
        let behind = lands.behind?;
        let commits = if behind == 1 { "1 commit".to_owned() } else { format!("{behind} commits") };
        let text = SharedString::from(format!("{commits} behind {}", lands.base));
        let theme = cx.theme();
        Some(
            h_flex()
                .id("review-behind")
                .role(gpui::Role::Status)
                .aria_label(text.clone())
                .gap_1p5()
                .text_color(theme.warning)
                .child(icon(IconName::TriangleAlert, IconSize::Sm))
                .child(text),
        )
    }

    fn conflicts(&self) -> Option<(String, &[String])> {
        let lands = self.lands.as_ref()?;
        let files = lands.conflicts.as_deref()?;
        Some((format!("This branch has conflicts with {}", lands.base), files))
    }

    fn render_conflicts(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let (reason, files) = self.conflicts()?;
        let theme = cx.theme();
        let reason = SharedString::from(reason);
        Some(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .id("review-conflicts")
                        .role(gpui::Role::Status)
                        .aria_label(reason.clone())
                        .gap_1p5()
                        .text_color(theme.warning)
                        .child(icon(IconName::TriangleAlert, IconSize::Sm))
                        .child(reason),
                )
                .children(files.iter().enumerate().map(|(index, path)| {
                    let path = SharedString::from(path.clone());
                    div()
                        .id(("review-conflict-path", index))
                        .role(gpui::Role::ListItem)
                        .aria_label(path.clone())
                        .pl_5()
                        .text(Text::Sm, cx)
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(path)
                })),
        )
    }

    /// The review links and actions shared by both tabs.
    fn render_actions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let reviews = self.reviews.read(cx);
        let open = self.open(cx);
        let pending = reviews.pending(self.id);
        let merges = reviews.request(self.id).is_some_and(|request| request.merges().is_some())
            && self.loaded.as_ref().and_then(|loaded| loaded.as_ref().ok()).is_some_and(|loaded| loaded.commits > 0);
        let busy = self.composer.is_some() || self.reply.is_some();
        let pinning = self.pinning(cx).map(SharedString::from);
        let merge_blocked = pinning.clone().or_else(|| self.conflicts().map(|(reason, _)| SharedString::from(reason)));
        let task = reviews.get(self.id).cloned();
        let github = task.as_ref().is_some_and(CodeReview::on_github);
        let outgoing = reviews.outgoing(self.id);
        // A refused merge or close offers Retry in its place, instead of looking busy until retried elsewhere.
        let refused =
            |kind: &str| outgoing.rows.iter().find(|row| row.kind == kind && row.failed).map(|row| row.id.clone());
        let (retry_merge, retry_close) = (refused(github_edits::MERGE), refused(github_edits::CLOSE));
        let merging = outgoing.merging().is_some() && retry_merge.is_none();
        let closing = outgoing.closing().is_some() && retry_close.is_none();
        let id = self.id;
        let theme = cx.theme().clone();
        h_flex()
            .flex_none()
            .gap_2()
            .when_some(pinning.clone().filter(|_| open), |this, pinning| {
                let tip = pinning.clone();
                this.child(
                    div()
                        .id("review-pinning")
                        .role(gpui::Role::Status)
                        .aria_label(pinning.clone())
                        .max_w(px(320.))
                        .truncate()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(pinning.clone()),
                )
            })
            .children(self.thread.clone().map(|(thread, title)| {
                let target = Link::Thread(thread.clone());
                let button = Button::new("review-thread")
                    .icon(icon(IconName::MessagesSquare, IconSize::Md))
                    .ghost()
                    .small()
                    .accessibility_label(format!("Open the thread: {title}"))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(ScreenEvent::OpenThread(thread.clone()))));
                hover_link("review-thread-card", target, button)
            }))
            .when(open && github, move |this| {
                this.child(
                    Button::new("review-close")
                        .icon(icon(IconName::CircleX, IconSize::Sm))
                        .label(match (&retry_close, closing) {
                            (Some(_), _) => "Retry close",
                            (None, true) => "Closing…",
                            (None, false) => "Close",
                        })
                        .ghost()
                        .small()
                        .min_w(px(CLOSE_WIDTH))
                        .disabled(busy || merging || closing || retry_merge.is_some())
                        .tooltip("Close the pull request without merging")
                        .on_click({
                            let retry = retry_close.clone();
                            move |_, _, cx| match &retry {
                                Some(effect) => crate::ui::github_sync::retry(effect.clone(), cx),
                                None => crate::ui::github_sync::land(id, false, cx),
                            }
                        }),
                )
                .child(
                    Button::new("review-merge")
                        .icon(icon(IconName::GitMerge, IconSize::Sm))
                        .label(match (&retry_merge, merging) {
                            (Some(_), _) => "Retry merge",
                            (None, true) => "Merging…",
                            (None, false) => "Merge",
                        })
                        .outline()
                        .small()
                        .min_w(px(MERGE_WIDTH))
                        .disabled(busy || merging || closing || retry_close.is_some())
                        .tooltip("Squash and merge on GitHub, where the repo allows it")
                        .on_click({
                            let retry = retry_merge.clone();
                            move |_, _, cx| match &retry {
                                Some(effect) => crate::ui::github_sync::retry(effect.clone(), cx),
                                None => crate::ui::github_sync::land(id, true, cx),
                            }
                        }),
                )
            })
            .when(open, |this| {
                this.when(pending == 0 && merges && !github, |this| {
                    this.child(
                        Button::new("review-merge")
                            .icon(icon(IconName::GitMerge, IconSize::Sm))
                            .label("Merge")
                            .outline()
                            .small()
                            .disabled(busy || merge_blocked.is_some())
                            .tooltip(merge_blocked.unwrap_or_else(|| "Merge without review".into()))
                            .on_click(cx.listener(|this, _, _, cx| this.answer(Verdict::Merge, cx))),
                    )
                })
                .child(
                    Button::new("review-answer")
                        .icon(icon(if pending == 0 { IconName::Check } else { IconName::MessageSquare }, IconSize::Sm))
                        .label(if pending == 0 { "Approve".into() } else { format!("Request changes · {pending}") })
                        .primary()
                        .small()
                        // The longer label's width, so the bar doesn't shift as it changes.
                        .min_w(px(ANSWER_WIDTH))
                        .disabled(busy || (pending == 0 && pinning.is_some()))
                        .tooltip(pinning.clone().filter(|_| pending == 0).unwrap_or_else(|| "Ctrl+Enter".into()))
                        .on_click(cx.listener(|this, _, _, cx| this.answer_round(cx))),
                )
            })
            .when(task.as_ref().is_some_and(|r| r.remote.is_some() && r.on == ReviewOn::Unlinked), |this| {
                this.child(
                    Button::new("link-review-ticket")
                        .icon(icon(IconName::Link, IconSize::Sm))
                        .label("Link to ticket")
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| this.link_ticket(window, cx))),
                )
            })
            .when(!open, |this| this.children(task.map(|task| status_chip(&task, cx))))
    }

    fn link_ticket(&self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Ticket key"));
        let focus = input.read(cx).focus_handle(cx);
        let first = Cell::new(true);
        let id = self.id;
        let view = cx.weak_entity();
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                focus.focus(window, cx);
            }
            let input = input.clone();
            let view = view.clone();
            dialog
                .title("Link to ticket")
                .centered()
                .child(Input::new(&input))
                .footer(
                    DialogFooter::new()
                        .child(Button::new("cancel-link-ticket").label("Cancel").on_click(|_, window, cx| {
                            window.close_dialog(cx);
                        }))
                        .child(Button::new("confirm-link-ticket").label("Link ticket").primary().on_click(
                            |_, window, cx| window.dispatch_action(Box::new(Confirm { secondary: false }), cx),
                        )),
                )
                .on_ok(move |_, window, cx| {
                    let ticket = input.read(cx).value().trim().to_owned();
                    if ticket.is_empty() {
                        return false;
                    }
                    let hub = crate::data::hub(cx);
                    let action = LinkReview { review: id, ticket };
                    let work = cx.background_spawn(async move { hub.apply(&ar_data::Actor::Operator, &action) });
                    let _ = view.update(cx, |_, cx| {
                        cx.spawn_in(window, async move |view, cx| {
                            let outcome = work.await;
                            let _ = view.update_in(cx, |_, window, cx| {
                                let toast = match outcome {
                                    Ok(_) => Notification::success("Pull request linked"),
                                    Err(error) => Notification::error(error.to_string()),
                                };
                                window.push_notification(toast, cx);
                            });
                        })
                        .detach();
                    });
                    true
                })
        });
    }

    /// The tabs, diff controls, viewed count and review actions.
    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let files = self.files();
        let total = files.len();
        let viewed = self.viewed.len();
        let (additions, deletions) = files.iter().fold((0, 0), |(a, d), file| (a + file.additions, d + file.deletions));
        let tab = |id: &'static str, label: &'static str, tab: ScreenTab, cx: &mut Context<Self>| {
            Button::new(id).label(label).ghost().small().selected(self.tab == tab).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.tab = tab;
                    // Out of a box the other tab doesn't show.
                    this.focus.focus(window, cx);
                    cx.notify();
                },
            ))
        };
        let mode = |id: &'static str, glyph: IconName, tip: &'static str, mode: DiffMode, cx: &mut Context<Self>| {
            Button::new(id)
                .icon(icon(glyph, IconSize::Md))
                .ghost()
                .small()
                .selected(self.mode == mode)
                .accessibility_label(tip)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| this.set_mode(mode, cx)))
        };
        h_flex()
            .flex_none()
            .h(px(44.))
            .px_3()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .child(tab("review-tab-overview", "Overview", ScreenTab::Overview, cx))
            .child(tab("review-tab-files", "Files", ScreenTab::Files, cx))
            .when(additions + deletions > 0 && !self.pane, |this| this.child(line_counts(additions, deletions, cx)))
            .children(self.render_lands(cx))
            // The git connector is reading the review again: what shows is what it read last.
            .when(self.updating() && self.loaded.is_some(), |this| {
                this.child(
                    div()
                        .id("review-updating")
                        .role(gpui::Role::Status)
                        .aria_label("Updating…")
                        .px_2()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child("Updating…"),
                )
            })
            .child(div().flex_1())
            .when(self.tab == ScreenTab::Files && !self.pane, |this| {
                this.child(mode("review-split", IconName::Columns2, "Side by side", DiffMode::Split, cx)).child(mode(
                    "review-unified",
                    IconName::Rows2,
                    "Unified",
                    DiffMode::Unified,
                    cx,
                ))
            })
            // The pane is too narrow for it beside the answer; each file's box shows it.
            .when(total > 0 && !self.pane, |this| {
                let label = SharedString::from(format!("{viewed} / {total} viewed"));
                this.child(
                    div()
                        .id("review-viewed-count")
                        .role(gpui::Role::Status)
                        .aria_label(label.clone())
                        .px_2()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
            })
            .child(self.render_actions(cx))
    }

    /// The changed files: a filter, then each with its name, folder and counts.
    fn render_file_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let query = self.filter.read(cx).value().to_string();
        let files = self.files();
        let shown = filter_files(files, &query);
        let reviews = self.reviews.read(cx);
        let comments = if self.read_only(cx) { &[] } else { reviews.written(self.id) };
        let threads = reviews.request(self.id).map_or(&[][..], |request| request.threads.as_slice());
        let mut list = v_flex().gap_px();
        for (index, file) in shown.into_iter().enumerate() {
            let (dir, name) = split_path(&file.path);
            let is_viewed = self.viewed.contains(&file.path);
            let selected = self.selected.as_deref() == Some(file.path.as_str());
            // The comments not sent yet and the threads still open.
            let count = comments.iter().filter(|comment| comment.path == file.path).count()
                + threads.iter().filter(|t| !t.resolved && t.path.as_deref() == Some(file.path.as_str())).count();
            let changed =
                reviews.viewed_status(self.id, &file.path, self.file_version(&file.path)) == ViewStatus::Changed;
            let path = file.path.clone();
            let full_path = SharedString::from(path.clone());
            let viewed_tip = if is_viewed { "Viewed" } else { "Not viewed yet · press v" };
            let (glyph, color) = if is_viewed {
                (IconName::CircleCheck, theme.success)
            } else {
                (IconName::File, kind_color(file.kind, cx))
            };
            list = list.child(
                h_flex()
                    .id(("review-file", index))
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.sidebar_accent.opacity(0.6)))
                    .when(selected, |this| this.bg(theme.sidebar_accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(&path, cx)))
                    .child(
                        div()
                            .id("viewed-status")
                            .flex_none()
                            .tooltip(move |window, cx| Tooltip::new(viewed_tip).build(window, cx))
                            .child(icon(glyph, IconSize::Sm).text_color(color)),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .when(is_viewed, |this| this.opacity(0.6))
                            .child(
                                div()
                                    .id("file-name")
                                    .flex_initial()
                                    .min_w_0()
                                    .truncate()
                                    .tooltip(move |window, cx| Tooltip::new(full_path.clone()).build(window, cx))
                                    .child(SharedString::from(name)),
                            )
                            .when(!dir.is_empty(), |this| {
                                // The folder takes the space left after the name's natural width.
                                this.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(dir)),
                                )
                            }),
                    )
                    .when(count > 0, |this| {
                        this.child(
                            h_flex()
                                .flex_none()
                                .gap_0p5()
                                .text(Text::Xs, cx)
                                .text_color(theme.muted_foreground)
                                .child(icon(IconName::MessageSquare, IconSize::Sm))
                                .child(SharedString::from(count.to_string())),
                        )
                    })
                    .when(changed, |this| {
                        this.child(
                            div()
                                .id("changed-since-viewed")
                                .role(gpui::Role::Status)
                                .aria_label("Changed since you viewed")
                                .flex_none()
                                .whitespace_nowrap()
                                .text(Text::Xs, cx)
                                .text_color(theme.info)
                                .child("Changed since you viewed"),
                        )
                    })
                    .child(line_counts(file.additions, file.deletions, cx)),
            );
        }
        v_flex()
            .w(px(FILES_WIDTH))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                div().p_2().child(
                    Input::new(&self.filter)
                        .small()
                        .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                ),
            )
            .child(div().id("review-files").flex_1().min_h_0().px_2().pb_2().overflow_y_scroll().child(list))
    }

    /// A thread as its card shows it, saying where it is as `place`.
    fn thread_card(&self, thread: &CommentThread, place: String, cx: &App) -> ThreadCard {
        let mut thread = thread.clone();
        thread.outdated = self.live_thread(&thread).outdated;
        let reviews = self.reviews.read(cx);
        let hosted = self.read_only(cx);
        let replies = if hosted { &[] } else { reviews.replies(self.id) };
        let outgoing = reviews.outgoing(self.id);
        let marks = thread
            .comments
            .iter()
            .map(|comment| {
                let waiting =
                    outgoing.in_thread(thread.id, Some(comment.at), &comment.text).filter(|_| comment.remote.is_none());
                self.sent_mark(&comment.by, comment.remote.as_ref(), waiting, cx)
            })
            .collect();
        let pending: Vec<_> = replies
            .iter()
            .enumerate()
            .filter(|(_, reply)| reply.thread == thread.id)
            .map(|(index, reply)| (index, reply.text.clone()))
            .collect();
        ThreadCard {
            place,
            reviewing: !hosted && reviews.reviewing(self.id),
            expanded: !pending.is_empty() || !thread.is_settled() || self.expanded.contains(&thread.id),
            pending,
            authors: thread.comments.iter().map(|comment| self.name(&comment.by)).collect(),
            marks,
            open: self.open(cx),
            inline: false,
            reply: self.reply.as_ref().filter(|(replying, _)| *replying == thread.id).map(|(_, input)| input.clone()),
            now: crate::clock::now(),
            shown: Arc::new(
                reviews.get(self.id).map_or_else(|| Shown { dir: PathBuf::new(), gallery: Arc::new([]) }, Shown::of),
            ),
            thread,
        }
    }

    /// The notes under lines and file headers: the threads on the files,
    /// the comments written and not sent yet, and the comment box.
    fn notes(&self, cx: &App) -> (Vec<DiffAnnotation>, HashMap<String, Note>) {
        let reviews = self.reviews.read(cx);
        let diff = self.diff.read(cx);
        let mut annotations = Vec::new();
        let mut notes = HashMap::new();
        // One commit's lines aren't the work's, which its threads and comments are on.
        if self.commit.is_some() {
            return (annotations, notes);
        }
        // The diff lays out its first frame without knowing its width; a note under a file's
        // header would make it as narrow as the note. Those come in the frame after.
        let painted = self.scroll_selection.painted.get();
        let mut place = |key: String, target: &Target, note: Note| {
            let annotation = match target.position().filter(|position| diff.has_line(position)) {
                Some(position) => DiffAnnotation::line(ElementId::Name(key.clone().into()), position),
                None if painted => DiffAnnotation::file(ElementId::Name(key.clone().into()), target.path.clone()),
                None => return,
            };
            annotations.push(annotation);
            notes.insert(key, note);
        };
        let threads = reviews.request(self.id).map_or(&[][..], |request| request.threads.as_slice());
        for thread in threads {
            let current = self.live_thread(thread);
            let Some(target) = Target::of_thread(&current) else { continue };
            // A resolved one whose lines the diff doesn't show anymore is done with here:
            // it stays in the Overview, not on its file.
            if thread.resolved
                && thread.lines().is_some()
                && !target.position().is_some_and(|position| diff.has_line(&position))
            {
                continue;
            }
            // An outdated one says the lines it was on.
            let said = if current.outdated { thread.place() } else { target.place() };
            place(format!("thread-{}", thread.id), &target, Note::Thread(self.thread_card(thread, said, cx)));
        }
        if self.read_only(cx) {
            return (annotations, notes);
        }
        let editing = self.composer.as_ref().and_then(|composer| composer.editing);
        for (index, comment) in reviews.written(self.id).iter().enumerate() {
            if editing == Some(index) {
                continue;
            }
            place(
                format!("written-{index}"),
                &Target::of_comment(comment),
                Note::Written { index, comment: comment.clone() },
            );
        }
        if let Some(composer) = &self.composer {
            let note = Note::Composer {
                label: composer.target.label(),
                input: composer.input.clone(),
                editing: composer.editing.is_some(),
            };
            place("composer".to_owned(), &composer.target, note);
        }
        (annotations, notes)
    }

    /// Images at the revisions the diff shows, including the base for a deletion.
    fn image_gallery(&self) -> Vec<(String, Picture)> {
        let Some(Ok(loaded)) = &self.loaded else { return Vec::new() };
        let root: Arc<Path> = self.root.clone().into();
        loaded
            .files
            .iter()
            .filter(|file| crate::ui::attachments::is_image(Path::new(&file.path)))
            .filter_map(|file| {
                let head = loaded.versions.get(&file.path).filter(|blob| *blob != pinned::DELETED);
                let blob: Arc<str> = head.or_else(|| loaded.old_versions.get(&file.path))?.as_str().into();
                Some((file.path.clone(), Picture::blob(root.clone(), blob, PathBuf::from(&file.path))))
            })
            .collect()
    }

    fn preview_link(&self, url: &str, window: &mut Window, cx: &mut App) -> bool {
        let path = Path::new(url.strip_prefix("file://").unwrap_or(url));
        if !crate::ui::attachments::is_image(path) || path.to_string_lossy().contains("://") {
            return false;
        }
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        let images = self.image_gallery();
        if let Some(index) = images.iter().position(|(name, _)| Path::new(name) == relative) {
            lightbox::open(images.into_iter().map(|(_, picture)| picture).collect(), index, window, cx);
        } else {
            let path = self.root.join(path);
            if !path.is_file() {
                return false;
            }
            lightbox::open_file(&path, &[], window, cx);
        }
        true
    }

    fn render_files(&self, viewed: &HashSet<String>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        match &self.loaded {
            None => return centered("Updating…", cx),
            Some(Err(err)) => {
                return v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(icon(IconName::TriangleAlert, IconSize::Xl).text_color(theme.muted_foreground))
                    .child("Couldn't read the changes")
                    .child(div().text_color(theme.muted_foreground).child(SharedString::from(err.clone())))
                    .into_any_element();
            }
            Some(Ok(loaded)) if loaded.commits == 0 => {
                let (title, hint) = ("No commits yet", "Reviews show committed changes only.");
                return div()
                    .id("review-no-commits")
                    .role(gpui::Role::Status)
                    .aria_label(format!("{title}. {hint}"))
                    .size_full()
                    .child(empty_state(IconName::FileDiff, title, hint, None, cx))
                    .into_any_element();
            }
            Some(Ok(loaded)) if loaded.files.is_empty() => {
                return empty_state(IconName::FileDiff, "No changes", "The work changed no files.", None, cx)
                    .into_any_element();
            }
            Some(Ok(_)) => {}
        }
        let view = cx.entity().downgrade();
        let open = self.open(cx);
        let (annotations, notes) = self.notes(cx);
        let notes = Rc::new(notes);
        let viewed = Rc::new(viewed.clone());
        let scroll = self.scroll_selection.clone();
        let images = Arc::new(self.image_gallery());
        let diff = crate::ui::diff_view::view(&self.diff)
            .size_full()
            .annotations(annotations)
            // The lines the comment box is on stay tinted while it's open, as are those
            // an add button is dragged over: the rows only, where the diff's own selection
            // would also mark their text, and goes when the box takes focus.
            .decorations({
                let target =
                    self.composer.as_ref().map(|composer| composer.target.clone()).filter(|t| t.lines.is_some());
                let target = target.or_else(|| self.add_drag.range.borrow().as_ref().map(Target::of_range));
                let background = cx.theme().selection;
                target
                    .map_or_default(|target| target.ranges(self.file_diff(&target.path)))
                    .into_iter()
                    .map(move |range| DiffDecoration::new(range).with_background(background))
            })
            .render_annotation({
                let view = view.clone();
                move |annotation, _, cx| {
                    let key = match annotation.id() {
                        ElementId::Name(name) => name.to_string(),
                        _ => String::new(),
                    };
                    notes.get(&key).map_or_else(|| div().into_any_element(), |note| render_note(note, &view, cx))
                }
            })
            .render_header_prefix(move |file, _, _| {
                // Where each file's header is drawn, for the file list to follow the scroll.
                let (scroll, path) = (scroll.clone(), file.path().clone());
                canvas(move |bounds, _, _| scroll.drawn.borrow_mut().push((path, bounds.top())), |_, (), _, _| {})
                    .absolute()
                    .size_0()
            })
            .render_header_suffix({
                let view = view.clone();
                move |file, _, _| {
                    let path = file.path().to_string();
                    let checked = viewed.contains(&path);
                    let (on_comment, on_viewed) = (view.clone(), view.clone());
                    let comment_path = path.clone();
                    let image = images.iter().position(|(name, _)| *name == path);
                    h_flex()
                        .gap_2()
                        .when_some(image, |row, index| {
                            let images = images.clone();
                            row.child(
                                Button::new(SharedString::from(format!("preview-{path}")))
                                    .icon(icon(IconName::Image, IconSize::Sm))
                                    .label("Preview image")
                                    .ghost()
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        lightbox::open(
                                            images.iter().map(|(_, picture)| picture.clone()).collect(),
                                            index,
                                            window,
                                            cx,
                                        );
                                    }),
                            )
                        })
                        .when(open, |this| {
                            this.child(
                                Button::new(SharedString::from(format!("comment-file-{comment_path}")))
                                    .icon(icon(IconName::MessageSquarePlus, IconSize::Sm))
                                    .ghost()
                                    .small()
                                    .tooltip("Comment on the file")
                                    .on_click(move |_, window, cx| {
                                        let target = Target { path: comment_path.clone(), lines: None };
                                        let _ =
                                            on_comment.update(cx, |this, cx| this.compose(target, None, window, cx));
                                    }),
                            )
                        })
                        .child(
                            Checkbox::new(SharedString::from(format!("viewed-{path}")))
                                .label("Viewed")
                                .checked(checked)
                                .on_click(move |checked: &bool, _, cx| {
                                    let _ = on_viewed.update(cx, |this, cx| this.set_viewed(&path, *checked, cx));
                                }),
                        )
                }
            })
            .when(open, |diff| {
                let (add, hover) = (view.clone(), view.clone());
                let unified = self.mode == DiffMode::Unified;
                let drag = self.add_drag.clone();
                diff.on_add_annotation(move |range, window, cx| {
                    let _ = add.update(cx, |this, cx| this.compose(Target::of_range(range), None, window, cx));
                })
                .on_line_hover(move |line, _, cx| {
                    if drag.hover(line, unified) {
                        let _ = hover.update(cx, |_, cx| cx.notify());
                    }
                })
            });
        // Once the diff is drawn: the file whose header is nearest above its top is the one shown,
        // unless the user picked a file and hasn't scrolled since.
        let order = self.files().iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        let selected = self.selected.clone();
        let scroll = self.scroll_selection.clone();
        let entity = cx.entity_id();
        let follow = canvas(
            move |bounds, window, cx| {
                if !scroll.painted.replace(true) {
                    // The diff measured itself in this frame and asks for the next, which is
                    // lost when notes were drawn in it: ask again once this one is done.
                    window.defer(cx, move |_, cx| cx.notify(entity));
                }
                let mut drawn = std::mem::take(&mut *scroll.drawn.borrow_mut());
                for (_, top) in &mut drawn {
                    *top -= bounds.top();
                }
                let input = scroll.input.replace(false);
                let mut held = scroll.held.borrow_mut();
                if let Some(previous) = held.as_mut() {
                    // Held until the user's input moves the diff: the jump settling, files
                    // folding or a scroll that can't move keep the picked file.
                    if !input || previous.is_empty() || *previous == drawn {
                        *previous = drawn;
                        return;
                    }
                    *held = None;
                }
                let top = drawn
                    .iter()
                    .filter(|(_, at)| *at <= px(HEADER_SLACK))
                    .max_by(|(a_path, a), (b_path, b)| {
                        let rank = |path: &SharedString| order.iter().position(|p| p == path.as_ref());
                        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal).then(rank(a_path).cmp(&rank(b_path)))
                    })
                    .map(|(path, _)| path.to_string());
                if let Some(top) = top.filter(|top| selected.as_ref() != Some(top)) {
                    let view = view.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.selected = Some(top);
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        // While a picked file is held, notes the user scrolling the diff. The diff scrolls in the
        // capture phase and stops the event there, so these listeners go in before it paints.
        let input = self.scroll_selection.clone();
        let entity = cx.entity_id();
        let drag = self.add_drag.clone();
        let view = cx.entity().downgrade();
        let watch = canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                // A press the diff keeps to itself, on an add button, starts a drag over lines; the
                // ones it lets through (line numbers, code) reach the bubble phase, which ends it.
                let down = drag.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, _| {
                    if event.button == MouseButton::Left {
                        let from = (phase == DispatchPhase::Capture && bounds.contains(&event.position))
                            .then(|| down.hovered.borrow().clone())
                            .flatten();
                        down.from.replace(from);
                        down.range.replace(None);
                    }
                });
                let up = drag.clone();
                let view = view.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                        return;
                    }
                    let from = up.from.take();
                    if let Some(range) = up.range.take().filter(|_| from.is_some()) {
                        let view = view.clone();
                        window.defer(cx, move |window, cx| {
                            let _ =
                                view.update(cx, |this, cx| this.compose(Target::of_range(&range), None, window, cx));
                        });
                    }
                });
                if input.held.borrow().is_none() {
                    return;
                }
                let scroll = input.clone();
                window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                    let delta = event.delta.pixel_delta(px(1.));
                    if phase == DispatchPhase::Capture
                        && bounds.contains(&event.position)
                        && delta.y.abs() >= delta.x.abs()
                        && delta.y != px(0.)
                    {
                        scroll.input.set(true);
                        cx.notify(entity);
                    }
                });
                let scroll = input.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        let scrollbar =
                            bounds.contains(&event.position) && event.position.x >= bounds.right() - Scrollbar::width();
                        scroll.dragging_scrollbar.set(scrollbar);
                        if scrollbar {
                            scroll.input.set(true);
                            cx.notify(entity);
                        }
                    }
                });
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.dragging() && input.dragging_scrollbar.get() {
                        input.input.set(true);
                        cx.notify(entity);
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div().relative().size_full().bg(theme.background).child(watch).child(diff).child(follow).into_any_element()
    }

    /// The review's conversation: what it is, what it asks to look at, then
    /// what happened to it in order, with the threads where they started.
    fn render_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let reviews = self.reviews.read(cx);
        let (Some(task), Some(request)) = (reviews.get(self.id), reviews.request(self.id)) else {
            return empty_state(IconName::Eye, "No review", "The review isn't there anymore.", None, cx)
                .into_any_element();
        };
        let now = crate::clock::now();
        let mut facts = vec![format!("asked {}", relative_time(now, task.created))];
        if let Some((_, title)) = &self.thread {
            facts.push(format!("by {title}"));
        }
        let mut body = v_flex().gap_6().w_full().max_w(px(820.)).mx_auto().px_6().py_6();
        let keep = &self.keep_place;
        body = body.child(
            keep.anchor(
                "head",
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_start()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text(Text::Xl, cx)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(task.title.clone())),
                            )
                            .child(h_flex().flex_none().gap_3().child(status_chip(task, cx))),
                    )
                    .child(div().text_color(theme.muted_foreground).child(SharedString::from(facts.join(" · "))))
                    .children(self.render_behind(cx))
                    .children(self.render_conflicts(cx)),
            ),
        );
        if !request.summary.trim().is_empty() {
            body = body.child(keep.anchor(
                "summary",
                section("Summary", cx).child(review_text(
                    "review-summary",
                    &request.summary,
                    &Shown::of(task),
                    &cx.entity().downgrade(),
                    cx,
                )),
            ));
        }
        let items: Vec<AnyElement> = request
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| render_item(index, item, &cx.entity(), cx))
            .collect();
        if !items.is_empty() {
            body = body.child(keep.anchor("notes", section("Notes", cx).child(v_flex().gap_2().children(items))));
        }
        body = body.child(keep.anchor("reviewers", self.render_reviewers(task, cx)));
        let moments = self.render_stream(task, now, cx);
        let comment_box = self.takes_comments(cx).then(|| keep.anchor("comment-box", self.render_comment_box(cx)));
        if !moments.is_empty() || comment_box.is_some() {
            // The line the stream's rows hang on, behind their icons and faces.
            let line = div().absolute().top_0().bottom_0().left(px(GUTTER / 2. - 1.)).w(px(2.)).bg(theme.border);
            body = body.child(
                v_flex()
                    .id("review-stream")
                    .role(gpui::Role::List)
                    .aria_label("Timeline")
                    .relative()
                    .gap_3()
                    .child(line)
                    .children(moments)
                    .children(comment_box),
            );
        }
        let scroll = div().id("review-overview").size_full().overflow_y_scroll().track_scroll(&self.overview_scroll);
        keep.column(&self.overview_scroll, scroll.child(body)).into_any_element()
    }

    /// Whom the review waits on: the one its work is for, then those added,
    /// with who added them (what they were told is in the timeline); and, while it's open,
    /// Add reviewer, offering whoever isn't one yet.
    fn render_reviewers(&self, review: &CodeReview, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let rows = review.reviewers.iter().enumerate().map(|(index, reviewer)| {
            let name = self.party_name(&reviewer.party);
            let glyph = if matches!(reviewer.party, Party::Bot { .. }) { IconName::Bot } else { IconName::CircleUser };
            let added = reviewer.added_by.as_ref().map(|by| format!("added by {}", self.name(by)));
            let label =
                added.as_ref().map_or_else(|| format!("Reviewer {name}"), |added| format!("Reviewer {name}, {added}"));
            // The note is the timeline's: it says it where they were added.
            h_flex()
                .id(("review-reviewer", index))
                .role(gpui::Role::ListItem)
                .aria_label(SharedString::from(label))
                .gap_2()
                .child(icon(glyph, IconSize::Md).text_color(theme.muted_foreground))
                .child(SharedString::from(name))
                .children(added.map(|added| {
                    div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(added))
                }))
        });
        let candidates: Vec<(Party, String)> =
            self.parties.iter().filter(|(party, _)| !review.has_reviewer(party)).cloned().collect();
        let (id, reviews) = (self.id, self.reviews.clone());
        let add = (self.open(cx) && !candidates.is_empty()).then(|| {
            Button::new("review-add-reviewer")
                .icon(icon(IconName::UserPlus, IconSize::Sm))
                .label("Add reviewer")
                .ghost()
                .small()
                .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                    for (party, name) in &candidates {
                        let (party, reviews) = (party.clone(), reviews.clone());
                        menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, _, cx| {
                            reviews.update(cx, |_, cx| Reviews::add_reviewer(id, party.clone(), cx));
                        }));
                    }
                    menu
                })
        });
        section("Reviewers", cx)
            .child(v_flex().gap_2().children(rows))
            .children(add.map(|add| h_flex().child(add)))
            .into_any_element()
    }

    /// The Overview's stream, oldest first ([`stream`]): commits and what
    /// happened as small rows on its line, comments and answers with a
    /// message as cards with their writer's face, and under an answer the
    /// threads it started (those on files as compact cards that open them in
    /// Files). Threads nothing names (from before reviews had a timeline)
    /// come last.
    fn render_stream(&self, review: &CodeReview, now: i64, cx: &Context<Self>) -> Vec<AnyElement> {
        let request = &review.request;
        let mut reviewers: Vec<Party> = review
            .reviewers
            .iter()
            .filter(|reviewer| reviewer.added_by.is_none())
            .map(|reviewer| reviewer.party.clone())
            .collect();
        let place = |thread: u64| request.thread(thread).map_or_else(|| "the review".to_owned(), CommentThread::place);
        let mut shown = HashSet::new();
        let images = Shown::of(review);
        let mut rows = Vec::new();
        // Commits one after another, with nothing between them, show as pushed together.
        let mut pushed: Vec<&ReviewCommit> = Vec::new();
        let flush = |pushed: &mut Vec<&ReviewCommit>, rows: &mut Vec<AnyElement>| {
            if !pushed.is_empty() {
                let first = pushed.first().map_or_default(|commit| commit.id.clone());
                rows.push(
                    self.keep_place
                        .anchor(format!("pushed:{first}"), Self::render_pushed(pushed, now, cx))
                        .into_any_element(),
                );
                pushed.clear();
            }
        };
        let git = self.reviews.read(cx).git(review.id);
        let timeline = if review.remote.is_some() {
            stream_with_commits(request, git.map_or(&[][..], |git| git.commits.as_slice()))
        } else {
            stream(request)
        };
        for moment in timeline {
            let (index, event) = match moment {
                Moment::Commit(commit) => {
                    pushed.push(commit);
                    continue;
                }
                Moment::Event(index, event) => (index, event),
            };
            flush(&mut pushed, &mut rows);
            let who = self.name(&event.by);
            let (glyph, line) = event_line(event, &who, place, |party| self.party_name(party), &reviewers);
            if let ReviewChange::ReviewerAdded { party, .. } = &event.what {
                reviewers.push(party.clone());
            }
            let started: Vec<u64> = match &event.what {
                ReviewChange::Submitted { threads, .. } => threads.clone(),
                ReviewChange::Commented { thread } => vec![*thread],
                _ => Vec::new(),
            };
            let started: Vec<&CommentThread> = started
                .into_iter()
                .filter(|thread| shown.insert(*thread))
                .filter_map(|thread| request.thread(thread))
                .collect();
            let (said, card) = match &event.what {
                ReviewChange::Comment { text, .. } => (Some(text), true),
                ReviewChange::Submitted { comment, .. } => (comment.as_ref(), true),
                ReviewChange::ReviewerAdded { note, .. } => (note.as_ref(), false),
                _ => (None, false),
            };
            let said = said.filter(|said| !said.trim().is_empty());
            let id = SharedString::from(format!("review-event-{index}"));
            let mut moment = v_flex().gap_2();
            moment = match said {
                // Something said: a card with its writer's face.
                Some(text) if card => moment.child(self.render_card(&id, event, &who, &line, text, &images, now, cx)),
                // An event, with what was said to whom in a card under it.
                _ => moment.child(small_row(id, glyph, &line, event.at, now, cx)).children(said.map(|said| {
                    let card = note_card(cx).id(("review-note", index)).role(gpui::Role::Note);
                    let card = card.aria_label(SharedString::from(said.clone()));
                    indented(card.child(review_text(
                        ("review-said", index),
                        said,
                        &images,
                        &cx.entity().downgrade(),
                        cx,
                    )))
                })),
            };
            for thread in started {
                moment = moment.child(indented(self.render_started(thread, cx)));
            }
            let remote = match &event.what {
                ReviewChange::Submitted { remote, .. } | ReviewChange::Comment { remote, .. } => remote.as_ref(),
                _ => None,
            };
            let anchor = remote
                .and_then(|remote| remote.id.as_ref())
                .map_or_else(|| format!("event:{index}"), |id| format!("remote:{id}"));
            rows.push(self.keep_place.anchor(anchor, moment).into_any_element());
        }
        flush(&mut pushed, &mut rows);
        let rest: Vec<&CommentThread> = request.threads.iter().filter(|thread| !shown.contains(&thread.id)).collect();
        if !rest.is_empty() {
            let rest = rest.into_iter().map(|thread| self.render_started(thread, cx));
            rows.push(self.keep_place.anchor("unplaced", indented(v_flex().gap_2().children(rest))).into_any_element());
        }
        rows
    }

    /// A thread under what started it: one on a file as a compact card, one
    /// on the whole (what came with an answer) in full, to reply and resolve.
    fn render_started(&self, thread: &CommentThread, cx: &Context<Self>) -> AnyElement {
        if thread.path.is_none() {
            let view = cx.entity().downgrade();
            return render_note(&Note::Thread(self.thread_card(thread, thread.place(), cx)), &view, cx);
        }
        if self.overview_open.contains(&thread.id) {
            let view = cx.entity().downgrade();
            let mut card = self.thread_card(thread, thread.place(), cx);
            card.inline = true;
            card.expanded = true;
            return render_note(&Note::Thread(card), &view, cx);
        }
        let theme = cx.theme();
        let mut current = thread.clone();
        current.outdated = self.live_thread(thread).outdated;
        let status = thread_status(&current);
        let first = thread.comments.first();
        let said = first.map_or_default(|comment| comment.text.lines().next().unwrap_or_default().to_owned());
        let face = first.map(|comment| face(&comment.by, &self.repo, IconSize::Md, cx));
        let label = if status.is_empty() {
            format!("Thread on {}: {said}", thread.place())
        } else {
            format!("Thread on {}: {said} · {status}", thread.place())
        };
        let id = thread.id;
        let glyph = if thread.resolved { IconName::CircleCheck } else { IconName::MessageSquare };
        h_flex()
            .id(("review-thread-card", id))
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(label))
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_in_overview(id, cx)))
            .child(icon(glyph, IconSize::Sm).text_color(theme.muted_foreground))
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.))
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(thread.place())),
            )
            .children(face)
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(said)))
            .when(!status.is_empty(), |this| {
                this.child(
                    div()
                        .flex_none()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(status)),
                )
            })
            .into_any_element()
    }

    /// Commits pushed together: who pushed how many, then each of them.
    fn render_pushed(commits: &[&ReviewCommit], now: i64, cx: &Context<Self>) -> AnyElement {
        let authors: Vec<String> = commits
            .iter()
            .map(|commit| {
                crate::ui::avatar::author(&commit.id, cx).map_or_else(|| commit.author.clone(), |profile| profile.name)
            })
            .collect();
        let count = match commits.len() {
            1 => "1 commit".to_owned(),
            count => format!("{count} commits"),
        };
        let line = match authors.first() {
            Some(author) if !author.is_empty() && authors.iter().all(|other| other == author) => {
                format!("{author} pushed {count}")
            }
            _ => format!("Pushed {count}"),
        };
        let first = commits.first().map_or_default(|commit| commit.id.clone());
        let at = commits.last().map_or(now, |commit| commit.time);
        let id = SharedString::from(format!("review-pushed-{first}"));
        v_flex()
            .gap_1p5()
            .child(small_row(id, IconName::GitCommitVertical, &line, at, now, cx))
            .children(commits.iter().map(|commit| Self::render_commit(commit, now, cx)))
            .into_any_element()
    }

    /// A commit on the stream's line: its author's face, its subject (which
    /// opens what it changed in Files), its short id and when it was made.
    fn render_commit(commit: &ReviewCommit, now: i64, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let author = crate::ui::avatar::author(&commit.id, cx);
        let name = author.as_ref().map_or_else(|| commit.author.clone(), |profile| profile.name.clone());
        let label = if name.is_empty() {
            format!("Commit {}: {}", commit.short_id(), commit.subject)
        } else {
            format!("Commit {} by {name}: {}", commit.short_id(), commit.subject)
        };
        let opened = commit.clone();
        h_flex()
            .id(SharedString::from(format!("review-commit-{}", commit.id)))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(label))
            .gap_3()
            .child(gutter(div().bg(theme.background).child(icon(IconName::GitCommitVertical, IconSize::Sm)), cx))
            .text_color(theme.foreground)
            .child(crate::ui::avatar::avatar(author.as_ref(), IconSize::Md, cx))
            .child(
                div()
                    .id(SharedString::from(format!("review-commit-open-{}", commit.id)))
                    .role(gpui::Role::Link)
                    .aria_label(SharedString::from(commit.subject.clone()))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.primary))
                    .tooltip(|window, cx| Tooltip::new("Show what it changed").build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_commit(opened.clone(), cx)))
                    .child(SharedString::from(commit.subject.clone())),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(commit.short_id().to_owned())),
            )
            .child(time(commit.time, now, None, cx))
            .into_any_element()
    }

    /// What shows by the time of something said in a round or on the conversation of a pull request from GitHub.
    fn event_mark(&self, event: &ReviewEvent, cx: &App) -> Option<&'static str> {
        let outgoing = self.reviews.read(cx).outgoing(self.id);
        let (remote, waiting) = match &event.what {
            ReviewChange::Comment { text, remote } => (remote.as_ref(), outgoing.comment(event.at, text)),
            ReviewChange::Submitted { remote, .. } => (remote.as_ref(), outgoing.round(event.at)),
            _ => return None,
        };
        self.sent_mark(&event.by, remote, waiting.filter(|_| remote.is_none()), cx)
    }

    /// Something said on the review, as a card: its writer's face beside it,
    /// then who and what (`line`, which starts with `who`), when, and what they said.
    #[expect(clippy::too_many_arguments, reason = "a card is all of these")]
    fn render_card(
        &self,
        id: &str,
        event: &ReviewEvent,
        who: &str,
        line: &str,
        text: &str,
        shown: &Shown,
        now: i64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (name, rest) = match line.strip_prefix(who) {
            Some(rest) if !who.is_empty() => (who.to_owned(), rest.trim().to_owned()),
            _ => (String::new(), line.to_owned()),
        };
        h_flex()
            .id(SharedString::from(id.to_owned()))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("{line}: {text}")))
            .gap_3()
            .items_start()
            .child(gutter(face(&event.by, &self.repo, IconSize::Xl, cx), cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_1p5()
                            .bg(theme.secondary)
                            .border_b_1()
                            .border_color(theme.border)
                            .when(!name.is_empty(), |this| {
                                this.child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(rest)),
                            )
                            .child(time(event.at, now, self.event_mark(event, cx), cx)),
                    )
                    .child(div().px_3().py_2().child(review_text(
                        SharedString::from(format!("{id}-text")),
                        text,
                        shown,
                        &cx.entity().downgrade(),
                        cx,
                    ))),
            )
            .into_any_element()
    }

    /// The bar over Files while it shows one commit: which, and back to all the work's changes.
    fn render_commit_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let commit = self.commit.as_ref()?;
        let theme = cx.theme().clone();
        let label = format!("Commit {}: {}", commit.short_id(), commit.subject);
        Some(
            h_flex()
                .id("review-commit-bar")
                .role(gpui::Role::Status)
                .aria_label(SharedString::from(label))
                .flex_none()
                .h(px(40.))
                .px_3()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .child(icon(IconName::GitCommitVertical, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().flex_none().font_weight(FontWeight::MEDIUM).child("Showing one commit ·"))
                .child(
                    div()
                        .flex_none()
                        .font_family(theme.mono_font_family.clone())
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(commit.short_id().to_owned())),
                )
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(commit.subject.clone())))
                .child(
                    Button::new("review-all-changes")
                        .label("Back to all changes")
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.show_all_changes(cx))),
                )
                .into_any_element(),
        )
    }

    /// Comments on the whole review, followed by its composer.
    fn render_comment_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let operator = crate::ui::avatar::operator(Some(&self.repo), cx);
        let empty = self.overall.read(cx).value().trim().is_empty();
        let busy = self.composer.is_some();
        let view = cx.weak_entity();
        let reviews = self.reviews.read(cx);
        let pending: Vec<_> = reviews
            .written(self.id)
            .iter()
            .enumerate()
            .filter(|(_, comment)| comment.path.is_empty())
            .map(|(index, comment)| render_note(&Note::Written { index, comment: comment.clone() }, &view, cx))
            .collect();
        h_flex()
            .id("review-comment-box")
            .gap_3()
            .items_start()
            .child(gutter(crate::ui::avatar::avatar(operator.as_ref(), IconSize::Xl, cx), cx).pt_1())
            .child(
                v_flex().flex_1().min_w_0().gap_2().children(pending).child(Textarea::new(&self.overall)).child(
                    h_flex().gap_2().justify_end().child(
                        Button::new("review-post-comment")
                            .label("Comment")
                            .primary()
                            .small()
                            .disabled(empty || busy)
                            .tooltip("Ctrl+Enter")
                            .on_click(cx.listener(|this, _, window, cx| this.keep_overall(window, cx))),
                    ),
                ),
            )
            .into_any_element()
    }
}

impl Render for ReviewScreen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let content = match self.tab {
            ScreenTab::Overview => self.render_overview(cx),
            ScreenTab::Files => v_flex()
                .size_full()
                .children(self.render_commit_bar(cx))
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .children((!self.pane).then(|| self.render_file_list(cx)))
                        .child(div().flex_1().min_w_0().h_full().child(self.render_files(&self.viewed, cx))),
                )
                .into_any_element(),
        };
        v_flex()
            .id("review-screen")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .key_context("ReviewScreen")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::press_answer))
            .on_key_down(cx.listener(Self::on_key))
            .bg(theme.background)
            .text(Text::Sm, cx)
            .when(self.pane, |this| this.child(self.render_pane_header(cx)))
            .child(self.render_tabs(cx))
            .child(div().flex_1().min_h_0().child(content))
    }
}

/// The file of `new` a reader of `selected` in `old` stays at when the diff is replaced:
/// the same one if it's still there, else the one at its place in the list, or the last.
fn reader_place(old: &[FileChange], selected: Option<&str>, new: &[FileChange]) -> Option<String> {
    let selected = selected?;
    if new.iter().any(|file| file.path == selected) {
        return Some(selected.to_owned());
    }
    let index = old.iter().position(|file| file.path == selected)?;
    new.get(index.min(new.len().checked_sub(1)?)).map(|file| file.path.clone())
}

fn set_files(diff: &Entity<DiffState>, files: Vec<DiffFile>, cx: &mut App) {
    let files: Vec<DiffFile> = files.into_iter().map(crate::ui::diff_view::with_language).collect();
    diff.update(cx, |diff, cx| diff.set_files(files, cx));
}

fn centered(text: &'static str, cx: &App) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(cx.theme().muted_foreground)
        .child(text)
        .into_any_element()
}

/// The stream's left column, with `child` centered on its line.
fn gutter(child: impl IntoElement, _cx: &App) -> gpui::Div {
    div().flex_none().w(px(GUTTER)).flex().justify_center().child(child)
}

/// `child` on a circle that hides the stream's line behind it.
fn circled(child: impl IntoElement, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div()
        .size(IconSize::Xl.px())
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_color(theme.muted_foreground)
        .child(child)
}

/// `child` in the stream's column of text, past its line.
fn indented(child: impl IntoElement) -> gpui::Div {
    div().pl(px(GUTTER + 12.)).child(child)
}

/// When something happened, as the stream says it, and where it stands on its host if that's worth saying.
fn time_text(now: i64, at: i64, mark: Option<&str>) -> String {
    match mark {
        Some(mark) => format!("{} · {mark}", relative_time(now, at)),
        None => relative_time(now, at),
    }
}

/// When something happened, as the stream says it.
fn time(at: i64, now: i64, mark: Option<&str>, cx: &App) -> gpui::Div {
    div()
        .flex_none()
        .text(Text::Xs, cx)
        .text_color(cx.theme().muted_foreground)
        .child(SharedString::from(time_text(now, at, mark)))
}

/// Something that happened, as a small muted row on the stream's line.
fn small_row(id: SharedString, glyph: IconName, line: &str, at: i64, now: i64, cx: &App) -> AnyElement {
    h_flex()
        .id(id)
        .role(gpui::Role::ListItem)
        .aria_label(SharedString::from(line.to_owned()))
        .gap_3()
        .child(gutter(circled(icon(glyph, IconSize::Sm), cx), cx))
        .child(
            div().flex_1().min_w_0().text_color(cx.theme().muted_foreground).child(SharedString::from(line.to_owned())),
        )
        .child(time(at, now, None, cx))
        .into_any_element()
}

/// Who did something, as their face at `size`: the operator's picture, or
/// the mark of an agent, a bot or the app on a circle.
fn face(actor: &Actor, repo: &Path, size: IconSize, cx: &App) -> AnyElement {
    if *actor == Actor::Operator {
        return crate::ui::avatar::avatar(crate::ui::avatar::operator(Some(repo), cx).as_ref(), size, cx);
    }
    let mark = if size == IconSize::Xl { IconSize::Md } else { IconSize::Sm };
    let theme = cx.theme();
    div()
        .size(size.px())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(theme.secondary)
        .child(crate::ui::avatar::actor_mark(actor, Some(repo), mark, cx))
        .into_any_element()
}

/// A titled part of the overview.
fn section(title: &'static str, cx: &App) -> gpui::Div {
    v_flex().gap_2().child(
        div().text(Text::Xs, cx).font_weight(FontWeight::MEDIUM).text_color(cx.theme().muted_foreground).child(title),
    )
}

fn open_review_link(url: &str, view: &WeakEntity<ReviewScreen>, window: &mut Window, cx: &mut App) {
    if !view.update(cx, |this, cx| this.preview_link(url, window, cx)).unwrap_or(false) {
        cx.open_url(url);
    }
}

fn markdown(id: impl Into<ElementId>, text: String, view: &WeakEntity<ReviewScreen>) -> TextView {
    let view = view.clone();
    TextView::markdown(id, SharedString::from(text))
        .selectable(true)
        .on_link_click(move |url, _, window, cx| open_review_link(url, &view, window, cx))
}

/// Where a review's texts keep what they embed, and the images they show together.
#[derive(Clone)]
struct Shown {
    dir: PathBuf,
    gallery: Arc<[Picture]>,
}

impl Shown {
    /// What `review`'s summary, conversation and threads show.
    fn of(review: &CodeReview) -> Self {
        let dir = ar_tasks::FileStore::app().review_home(review);
        let request = &review.request;
        let mut texts: Vec<&str> = vec![&request.summary];
        for event in &request.timeline {
            match &event.what {
                ReviewChange::Comment { text, .. }
                | ReviewChange::Submitted { comment: Some(text), .. }
                | ReviewChange::ReviewerAdded { note: Some(text), .. } => texts.push(text),
                _ => {}
            }
        }
        texts.extend(
            request.threads.iter().flat_map(|thread| thread.comments.iter().map(|comment| comment.text.as_str())),
        );
        let gallery = texts
            .into_iter()
            .flat_map(ar_tasks::files::shown_images)
            .filter(|embed| embed.image)
            .map(|embed| ar_tasks::files::resolve(&dir, &embed.link))
            .filter(|path| path.is_file())
            .map(|path| Picture::file(&path))
            .collect();
        Self { dir, gallery }
    }
}

/// A review's text: Markdown, with the images it embeds shown where they are (a file stored with
/// the review, or an existing image's absolute path), each opening the review's images in the
/// lightbox, and any other file it embeds on a line of its own as its chip.
fn review_text(
    id: impl Into<ElementId>,
    text: &str,
    shown: &Shown,
    view: &WeakEntity<ReviewScreen>,
    cx: &App,
) -> AnyElement {
    use crate::ui::attachments::{Block, blocks_of, file_chip, inline_image};
    let id: ElementId = id.into();
    let key = SharedString::from(format!("{id}"));
    let mut blocks = v_flex().gap_2().min_w_0();
    for (number, block) in blocks_of(text, true).into_iter().enumerate() {
        let block_id = SharedString::from(format!("{key}-{number}"));
        blocks = match block {
            Block::Text(text) => {
                let view = view.clone();
                blocks.child(
                    TextView::markdown(block_id, SharedString::from(text))
                        .selectable(true)
                        .on_link_click(move |url, _, window, cx| open_review_link(url, &view, window, cx)),
                )
            }
            Block::Files(embeds) => blocks.child(h_flex().flex_wrap().items_start().gap_2().children(
                embeds.into_iter().enumerate().map(|(index, embed)| {
                    let path = ar_tasks::files::resolve(&shown.dir, &embed.link);
                    let id = ElementId::NamedInteger(block_id.clone(), index as u64);
                    if embed.image {
                        inline_image(id, &path, &embed.name, shown.gallery.clone(), cx)
                    } else {
                        file_chip(id, &path, &embed.name, None, shown.gallery.clone(), cx)
                    }
                }),
            )),
        };
    }
    blocks.into_any_element()
}

/// A review item that isn't a file: a link, a note or a command's output.
/// The view hears when a command's output is highlighted.
fn render_item(index: usize, item: &ReviewItem, view: &Entity<ReviewScreen>, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    Some(match item {
        ReviewItem::File { .. } => return None,
        ReviewItem::Link { url } => {
            let link = url.clone();
            let view = view.downgrade();
            h_flex()
                .id(("review-link", index))
                .gap_2()
                .cursor_pointer()
                .on_click(move |_, window, cx| open_review_link(&link, &view, window, cx))
                .child(icon(IconName::ExternalLink, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().min_w_0().truncate().text_color(theme.link).child(SharedString::from(url.clone())))
                .into_any_element()
        }
        ReviewItem::Text { text } => h_flex()
            .gap_2()
            .items_start()
            .child(div().pt_0p5().child(icon(IconName::TextQuote, IconSize::Sm).text_color(theme.muted_foreground)))
            .child(div().min_w_0().child(SharedString::from(text.clone())))
            .into_any_element(),
        ReviewItem::Output { command, output } => v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(icon(IconName::Terminal, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .child(SharedString::from(command.clone())),
                    ),
            )
            .child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child({
                        // What a command such as `git diff` prints is highlighted.
                        let shown = tail(output, 20);
                        let styles = Language::for_command(command)
                            .map_or_default(|language| syntax::text(language, &shown, false, view.entity_id(), cx));
                        StyledText::new(shown).with_highlights(styles)
                    }),
            )
            .into_any_element(),
    })
}

/// The last `count` lines of `text`.
fn tail(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// The card notes are drawn on.
fn note_card(cx: &App) -> gpui::Div {
    let theme = cx.theme();
    v_flex()
        .my_2()
        .p_3()
        .gap_2()
        .max_w(px(760.))
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text(Text::Sm, cx)
}

/// A thread: where it is and whether it's resolved or outdated, then (one
/// that's neither, or opened by hand) the lines an outdated one was written
/// on, what was said in it, and Reply and Resolve while its review is open.
fn render_thread(card: &ThreadCard, view: &WeakEntity<ReviewScreen>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let thread = &card.thread;
    let id = thread.id;
    let state = if thread.resolved {
        Some("Resolved")
    } else if thread.outdated {
        Some("Outdated")
    } else {
        None
    };
    let settled = thread.is_settled();
    let toggle = view.clone();
    let inline = card.inline;
    let glyph = if thread.resolved { IconName::CircleCheck } else { IconName::MessageSquare };
    let chevron = if card.expanded { IconName::ChevronDown } else { IconName::ChevronRight };
    let title = h_flex()
        .id(("thread-head", id))
        .when(inline, |this| {
            this.role(gpui::Role::Button).aria_label(SharedString::from(format!("Fold thread on {}", thread.place())))
        })
        .flex_1()
        .min_w_0()
        .gap_2()
        .child(icon(glyph, IconSize::Sm).text_color(theme.muted_foreground))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text(Text::Xs, cx)
                .text_color(theme.muted_foreground)
                .child(SharedString::from(card.place.clone())),
        )
        .children(state.map(|state| {
            div()
                .flex_none()
                .px_1p5()
                .py_0p5()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .text(Text::Xs, cx)
                .text_color(theme.muted_foreground)
                .child(state)
        }))
        .when(settled || card.inline, |this| {
            this.cursor_pointer().child(icon(chevron, IconSize::Sm).text_color(theme.muted_foreground)).on_click(
                move |_, _, cx| {
                    let _ = toggle.update(cx, |this, cx| {
                        if inline {
                            this.toggle_in_overview(id, cx);
                        } else {
                            this.toggle_thread(id, cx);
                        }
                    });
                },
            )
        });
    let show = view.clone();
    let head = h_flex().gap_2().child(title).when(inline, |this| {
        this.child(Button::new(("thread-show-in-files", id)).label("Show in Files").ghost().small().on_click(
            move |_, _, cx| {
                let _ = show.update(cx, |this, cx| this.open_thread(id, cx));
            },
        ))
    });
    let label = match state {
        Some(state) => format!("Thread on {} · {state}", thread.place()),
        None => format!("Thread on {}", thread.place()),
    };
    let mut body = note_card(cx).id(("thread", id)).role(gpui::Role::Group).aria_label(label).mx_3().child(head);
    if !card.expanded && thread.resolved {
        // Folded and resolved: its head line is enough.
        return body.into_any_element();
    }
    if !card.expanded {
        // Folded: how it started, in a line.
        let first = thread.comments.first().map_or_default(|comment| comment.text.lines().next().unwrap_or_default());
        return body
            .child(div().truncate().text_color(theme.muted_foreground).child(SharedString::from(first.to_owned())))
            .into_any_element();
    }
    if let Some(code) = thread.code.as_ref().filter(|_| thread.outdated || card.inline) {
        body = body.child(
            div()
                .id(("thread-code", id))
                .role(gpui::Role::Note)
                .aria_label(SharedString::from(code.clone()))
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.muted_foreground)
                .overflow_hidden()
                .child(SharedString::from(code.clone())),
        );
    }
    for (index, comment) in thread.comments.iter().enumerate() {
        let author = card.authors.get(index).cloned().unwrap_or_default();
        body = body.child(
            v_flex()
                .id(SharedString::from(format!("thread-{id}-said-{index}")))
                .role(gpui::Role::Comment)
                .aria_label(format!("{author}: {}", comment.text))
                .gap_1()
                .when(index > 0, |this| this.pt_2().border_t_1().border_color(theme.border))
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(author)))
                        .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(
                            time_text(card.now, comment.at, card.marks.get(index).copied().flatten()),
                        ))),
                )
                .child(review_text(
                    SharedString::from(format!("thread-{id}-comment-{index}")),
                    &comment.text,
                    &card.shown,
                    view,
                    cx,
                )),
        );
    }
    for (index, text) in &card.pending {
        let index = *index;
        let remove = view.clone();
        body = body.child(
            v_flex()
                .gap_1()
                .pt_2()
                .border_t_1()
                .border_color(theme.border)
                .child(
                    h_flex().gap_2().justify_between().child(pending_tag(cx)).child(
                        Button::new(("pending-reply-delete", index))
                            .icon(icon(IconName::Trash, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Delete")
                            .on_click(move |_, _, cx| {
                                let _ = remove.update(cx, |this, cx| {
                                    this.reviews.update(cx, |reviews, cx| reviews.remove_reply(this.id, index, cx));
                                });
                            }),
                    ),
                )
                .child(markdown(("pending-reply", index), text.clone(), view)),
        );
    }
    if !card.open {
        return body.into_any_element();
    }
    let (reply, cancel, send, resolve) = (view.clone(), view.clone(), view.clone(), view.clone());
    // A resolved thread opens again only with a reply, so it offers no button for that.
    let resolve = (!thread.resolved).then(|| {
        Button::new(("thread-resolve", id)).label("Resolve").ghost().small().on_click(move |_, window, cx| {
            let _ = resolve.update(cx, |this, cx| this.resolve(id, window, cx));
        })
    });
    match &card.reply {
        Some(input) => body
            .child(Textarea::new(input))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new(("thread-reply-cancel", id)).label("Cancel").ghost().small().on_click(
                        move |_, window, cx| {
                            let _ = cancel.update(cx, |this, cx| this.cancel_reply(window, cx));
                        },
                    ))
                    .children(resolve)
                    .child(
                        Button::new(("thread-reply-send", id))
                            .label(if card.reviewing { "Add to review" } else { "Reply" })
                            .outline()
                            .small()
                            .on_click(move |_, window, cx| {
                                let _ = send.update(cx, |this, cx| this.send_reply(window, cx));
                            }),
                    ),
            )
            .into_any_element(),
        None => body
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new(("thread-reply", id)).label("Reply").ghost().small().on_click(
                        move |_, window, cx| {
                            let _ = reply.update(cx, |this, cx| this.start_reply(id, window, cx));
                        },
                    ))
                    .children(resolve),
            )
            .into_any_element(),
    }
}

fn pending_tag(cx: &App) -> impl IntoElement + use<> {
    div()
        .id("pending")
        .role(gpui::Role::Label)
        .aria_label("Pending")
        .text(Text::Xs, cx)
        .text_color(cx.theme().muted_foreground)
        .child("Pending")
}

/// A comment or a thread under its line or file, or the comment box.
fn render_note(note: &Note, view: &WeakEntity<ReviewScreen>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let card = note_card(cx).mx_3();
    match note {
        Note::Thread(thread) => render_thread(thread, view, cx),
        Note::Composer { label, input, editing } => {
            let (cancel, keep) = (view.clone(), view.clone());
            card.border_color(theme.primary.opacity(0.6))
                .child(
                    div()
                        .id("comment-place")
                        .role(gpui::Role::Label)
                        .aria_value(label.clone())
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(label.clone())),
                )
                .child(Textarea::new(input))
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("comment-cancel").label("Cancel").ghost().small().on_click(
                            move |_, window, cx| {
                                let _ = cancel.update(cx, |this, cx| this.cancel_comment(window, cx));
                            },
                        ))
                        .child(
                            Button::new("comment-add")
                                .label(if *editing { "Save" } else { "Comment" })
                                .primary()
                                .small()
                                .on_click(move |_, window, cx| {
                                    let _ = keep.update(cx, |this, cx| this.keep_comment(window, cx));
                                }),
                        ),
                )
                .into_any_element()
        }
        Note::Written { index, comment } => {
            let (index, edit, remove) = (*index, view.clone(), view.clone());
            let target = Target::of_comment(comment);
            card.child(
                h_flex()
                    .gap_2()
                    .child(icon(IconName::MessageSquare, IconSize::Sm).text_color(theme.primary))
                    .child(div().flex_1().min_w_0().text(Text::Xs, cx).text_color(theme.muted_foreground).child(
                        SharedString::from(if comment.path.is_empty() {
                            "The review".to_owned()
                        } else {
                            target.place()
                        }),
                    ))
                    .child(pending_tag(cx))
                    .when(!comment.path.is_empty(), |this| {
                        this.child(
                            Button::new(("comment-edit", index))
                                .icon(icon(IconName::Pencil, IconSize::Sm))
                                .ghost()
                                .small()
                                .tooltip("Edit")
                                .on_click(move |_, window, cx| {
                                    let target = target.clone();
                                    let _ = edit.update(cx, |this, cx| this.compose(target, Some(index), window, cx));
                                }),
                        )
                    })
                    .child(
                        Button::new(("comment-delete", index))
                            .icon(icon(IconName::Trash, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Delete")
                            .on_click(move |_, _, cx| {
                                let _ = remove.update(cx, |this, cx| this.remove_comment(index, cx));
                            }),
                    ),
            )
            .child(markdown(("comment-text", index), comment.text.clone(), view))
            .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ar_repo::changes::ChangeKind;

    fn change(path: &str, kind: ChangeKind) -> FileChange {
        FileChange { path: path.to_owned(), kind, additions: 2, deletions: 1 }
    }

    #[test]
    fn the_reader_stays_at_their_file_or_its_place_in_the_list() {
        let list = |paths: &[&str]| paths.iter().map(|path| change(path, ChangeKind::Modified)).collect::<Vec<_>>();
        let old = list(&["a", "b", "c"]);
        assert_eq!(reader_place(&old, Some("b"), &list(&["x", "a", "b"])).as_deref(), Some("b"));
        assert_eq!(reader_place(&old, Some("b"), &list(&["a", "c", "d"])).as_deref(), Some("c"));
        assert_eq!(reader_place(&old, Some("c"), &list(&["a"])).as_deref(), Some("a"));
        assert_eq!(reader_place(&old, Some("c"), &[]), None);
        assert_eq!(reader_place(&old, None, &old), None);
    }

    #[test]
    fn the_filter_keeps_the_paths_with_the_text() {
        let changed = [change("src/ui/Review.rs", ChangeKind::Modified), change("README.md", ChangeKind::Modified)];
        let shown = |query| filter_files(&changed, query).into_iter().map(|f| f.path.as_str()).collect::<Vec<_>>();
        assert_eq!(shown("review"), ["src/ui/Review.rs"]);
        assert_eq!(shown("  "), ["src/ui/Review.rs", "README.md"]);
        assert_eq!(shown("nothing").len(), 0);
    }

    #[test]
    fn a_range_says_its_lines_and_becomes_a_comment() {
        let range = DiffLineRange::new("src/a.rs", DiffSide::Modified, 72, 67);
        let target = Target::of_range(&range);
        assert_eq!(target.label(), "Comment on lines R67–R72");
        let comment = target.comment("Split this".to_owned(), None);
        assert_eq!((comment.line, comment.end_line, comment.old_side), (Some(67), Some(72), false));
        assert_eq!(Target::of_comment(&comment), target);

        let one = Target::of_range(&DiffLineRange::new("src/a.rs", DiffSide::Original, 3, 3));
        assert_eq!(one.label(), "Comment on line L3");
        let comment = one.comment("Why?".to_owned(), Some("let a = 1;".to_owned()));
        assert_eq!(comment.code.as_deref(), Some("let a = 1;"));
        assert_eq!((comment.line, comment.end_line, comment.old_side), (Some(3), None, true));
        assert_eq!(Target { path: "a".into(), lines: None }.label(), "Comment on the file");
    }

    #[test]
    fn a_drag_from_an_add_button_selects_the_lines_it_goes_over() {
        let line = |side, line| DiffLinePosition::new("src/a.rs", side, line);
        let drag = AddDrag::default();
        // Hovering alone selects nothing.
        assert!(!drag.hover(Some(&line(DiffSide::Modified, 4)), false));
        drag.from.replace(Some(line(DiffSide::Modified, 4)));
        assert!(drag.hover(Some(&line(DiffSide::Modified, 2)), false));
        assert_eq!(*drag.range.borrow(), Some(DiffLineRange::new("src/a.rs", DiffSide::Modified, 4, 2)));
        assert_eq!(Target::of_range(drag.range.borrow().as_ref().unwrap()).label(), "Comment on lines R2–R4");
        // Back on the line it started on: that line alone, as a click.
        assert!(drag.hover(Some(&line(DiffSide::Modified, 4)), false));
        assert_eq!(*drag.range.borrow(), None);
        // The other side side by side, another file, or no line keep what was selected.
        drag.hover(Some(&line(DiffSide::Modified, 6)), false);
        assert!(!drag.hover(Some(&line(DiffSide::Original, 6)), false));
        assert!(!drag.hover(Some(&DiffLinePosition::new("src/b.rs", DiffSide::Modified, 6)), true));
        assert!(!drag.hover(None, true));
        assert_eq!(*drag.range.borrow(), Some(DiffLineRange::new("src/a.rs", DiffSide::Modified, 4, 6)));
        // In one column, it goes on to the other side's lines.
        assert!(drag.hover(Some(&line(DiffSide::Original, 6)), true));
        let across = DiffLineRange::new("src/a.rs", DiffSide::Modified, 4, 6).with_end_side(DiffSide::Original);
        assert_eq!(*drag.range.borrow(), Some(across));
    }

    /// A file whose old L2 and L3 became R2, between unchanged lines.
    const PATCH: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,4 +1,3 @@\n \
                         use x;\n-let a = 1;\n-let b = 2;\n+let ab = (1, 2);\n fn main() {}\n";

    #[test]
    fn a_range_from_a_removed_line_to_an_added_one_is_on_both() {
        let diff = &ar_repo::diff::parse(PATCH)[0];
        let range = DiffLineRange::new("src/a.rs", DiffSide::Original, 2, 2).with_end_side(DiffSide::Modified);
        let target = Target::of_range(&range).in_order(Some(diff));
        assert_eq!(target.label(), "Comment on lines L2–R2");
        assert_eq!(target.place(), "lines L2–R2");
        // It shows under its last line, the added one.
        assert_eq!(target.position(), Some(DiffLinePosition::new("src/a.rs", DiffSide::Modified, 2)));
        // Dragged up from the added line, it still starts on the removed one.
        let up = DiffLineRange::new("src/a.rs", DiffSide::Modified, 2, 2).with_end_side(DiffSide::Original);
        assert_eq!(Target::of_range(&up).in_order(Some(diff)), target);
        // Its code is the diff's lines from one to the other, both sides'.
        let code = diff.excerpt((true, 2), (false, 2));
        assert_eq!(code.as_deref(), Some("-let a = 1;\n-let b = 2;\n+let ab = (1, 2);"));
        let comment = target.comment("One tuple?".to_owned(), code);
        assert_eq!(comment.place(), "src/a.rs:L2–R2");
        assert_eq!(Target::of_comment(&comment), target);
        // Its lines are highlighted on each side: the old L2 and L3 and the new R2.
        assert_eq!(
            target.ranges(Some(diff)),
            [
                DiffLineRange::new("src/a.rs", DiffSide::Original, 2, 3),
                DiffLineRange::new("src/a.rs", DiffSide::Modified, 2, 2)
            ]
        );
        // From an unchanged line, the unchanged lines show on both sides.
        let from_top = Target::of_range(
            &DiffLineRange::new("src/a.rs", DiffSide::Modified, 1, 3).with_end_side(DiffSide::Original),
        );
        assert_eq!(
            from_top.ranges(Some(diff)),
            [
                DiffLineRange::new("src/a.rs", DiffSide::Original, 1, 3),
                DiffLineRange::new("src/a.rs", DiffSide::Modified, 1, 1)
            ]
        );
    }

    #[test]
    fn a_target_highlights_the_lines_it_is_on() {
        let range = DiffLineRange::new("src/a.rs", DiffSide::Modified, 72, 67);
        assert_eq!(Target::of_range(&range).ranges(None), [DiffLineRange::new("src/a.rs", DiffSide::Modified, 67, 72)]);
        let one = DiffLineRange::new("src/a.rs", DiffSide::Original, 3, 3);
        assert_eq!(Target::of_range(&one).ranges(None), [one]);
        assert_eq!(Target { path: "a".into(), lines: None }.ranges(None), []);
    }

    fn thread(line: Option<u32>, outdated: bool) -> CommentThread {
        CommentThread {
            remote: None,
            id: 1,
            path: Some("src/a.rs".into()),
            line,
            end_line: None,
            old_side: false,
            start_old_side: None,
            code: Some("let a = 1;".into()),
            comments: Vec::new(),
            resolved: false,
            outdated,
        }
    }

    #[test]
    fn a_thread_is_under_its_lines_until_they_change() {
        let target = Target::of_thread(&thread(Some(4), false)).unwrap();
        assert_eq!((target.place().as_str(), target.lines), ("line R4", Some(LineRange::one(false, 4))));
        // Outdated, its lines aren't in the diff anymore: it's shown on its file.
        assert_eq!(Target::of_thread(&thread(Some(4), true)).unwrap().lines, None);
        assert_eq!(Target::of_thread(&thread(None, false)).unwrap().place(), "the file");
        // One on the review as a whole is on no file.
        assert_eq!(Target::of_thread(&CommentThread { path: None, ..thread(None, false) }), None);
    }

    #[test]
    fn the_timeline_says_who_did_what() {
        let event = |by: Actor, what: ReviewChange| ReviewEvent { at: 0, by, what };
        let agent = || Actor::Agent { thread: ThreadRef { repo: "/p".into(), id: "a".into() } };
        let line = |event: &ReviewEvent, who: &str| {
            let reviewers = [Party::Bot { id: "hubie".into() }, Party::operator()];
            event_line(event, who, |_| "src/a.rs:4".to_owned(), |party| format!("{party:?}"), &reviewers).1
        };
        let submitted = |verdict| ReviewChange::Submitted {
            remote: None,
            verdict,
            comment: None,
            threads: Vec::new(),
            round: None,
        };
        assert_eq!(
            line(&event(agent(), ReviewChange::Requested { version: None }), "Claude Code"),
            "Claude Code asked for a review"
        );
        let updated = ReviewChange::Updated { version: None, changed: vec!["a".into(), "b".into()] };
        assert_eq!(
            line(&event(agent(), updated), "Claude Code"),
            "Claude Code asked Bot { id: \"hubie\" } and you to review again"
        );
        assert_eq!(line(&event(Actor::Operator, submitted(Verdict::ChangesRequested)), "You"), "You requested changes");
        assert_eq!(line(&event(Actor::Operator, submitted(Verdict::Approved)), "You"), "You approved");
        // An answer an agent wrote down is the operator's, given in the chat.
        assert_eq!(
            line(&event(agent(), submitted(Verdict::Approved)), "Claude Code"),
            "Approved by you in chat (recorded by Claude Code)"
        );
        assert_eq!(
            line(&event(agent(), submitted(Verdict::Closed)), "Claude Code"),
            "Closed by you in chat (recorded by Claude Code)"
        );
        assert_eq!(
            line(&event(Actor::Operator, ReviewChange::Resolved { thread: 1 }), "You"),
            "You resolved the thread on src/a.rs:4"
        );
        let merged = || ReviewChange::Merged { commit: "6072c50aa11".into(), subject: "Add the list".into() };
        assert_eq!(line(&event(agent(), merged()), "Claude Code"), "Merged as 6072c50 by Claude Code: Add the list");
        // Found on the base branch by the app: nobody reported it.
        assert_eq!(line(&event(Actor::App, merged()), "Agent Hub"), "Merged as 6072c50: Add the list");
        let hubie = Actor::Bot { id: "hubie".into() };
        let added = |party| ReviewChange::ReviewerAdded { party, note: Some("Yours to settle".into()) };
        assert_eq!(line(&event(hubie.clone(), added(Party::operator())), "Hubie"), "Hubie asked you to review");
        let other = Party::Bot { id: "other".into() };
        assert_eq!(line(&event(hubie, added(other)), "Hubie"), "Hubie asked Bot { id: \"other\" } to review");
        let comment = ReviewChange::Comment { remote: None, text: "Why a table?".into() };
        assert_eq!(line(&event(Actor::Operator, comment), "You"), "You commented");
    }

    #[test]
    fn the_stream_merges_commits_and_events_in_order_of_time() {
        let commit = |id: &str, time| ReviewCommit {
            id: id.into(),
            subject: format!("Commit {id}"),
            time,
            author: String::new(),
            email: String::new(),
        };
        let event = |at, what| ReviewEvent { at, by: Actor::Operator, what };
        let request = ReviewRequest {
            // Kept newest first.
            snapshot: Some(ReviewSnapshot {
                commits: vec![commit("c3", 40), commit("c2", 20), commit("c1", 5)],
                ..ReviewSnapshot::default()
            }),
            timeline: vec![
                event(10, ReviewChange::Requested { version: None }),
                event(20, ReviewChange::Comment { remote: None, text: "Why?".into() }),
                event(
                    30,
                    ReviewChange::Submitted {
                        remote: None,
                        verdict: Verdict::Approved,
                        comment: None,
                        threads: Vec::new(),
                        round: None,
                    },
                ),
            ],
            ..ReviewRequest::default()
        };
        let order: Vec<String> = stream(&request)
            .into_iter()
            .map(|moment| match moment {
                Moment::Commit(commit) => commit.id.clone(),
                Moment::Event(index, _) => format!("e{index}"),
            })
            .collect();
        // A commit goes before what happened at the same second.
        assert_eq!(order, ["c1", "e0", "c2", "e1", "e2", "c3"]);
        assert_eq!(stream(&ReviewRequest::default()), []);
    }

    #[test]
    fn a_thread_card_says_its_replies_or_that_it_is_settled() {
        let reply = ar_tasks::model::ThreadComment { remote: None, by: Actor::Operator, at: 2, text: "Done".into() };
        let mut thread = thread(Some(3), false);
        thread.comments.push(reply.clone());
        assert_eq!(thread_status(&thread), "");
        thread.comments.push(reply.clone());
        assert_eq!(thread_status(&thread), "1 reply");
        thread.comments.push(reply);
        assert_eq!(thread_status(&thread), "2 replies");
        thread.outdated = true;
        assert_eq!(thread_status(&thread), "Outdated");
        thread.resolved = true;
        assert_eq!(thread_status(&thread), "Resolved");
    }
}
