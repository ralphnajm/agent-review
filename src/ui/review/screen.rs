//! A review on its own screen, read like a pull request: everything the
//! asking thread's branch or worktree changed (what it committed since it
//! left its base branch, and what it hasn't committed yet), the files on the
//! left and their diffs in one scroll on the right, with comments on lines,
//! ranges and files, viewed marks, and one answer: approve while nothing was
//! written, request changes with what was.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Context, DispatchPhase, ElementId, Entity, EntityId, EventEmitter, FocusHandle,
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement as _, Pixels, Render, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledText, Subscription, Task, WeakEntity, Window, canvas, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::diff::{
    DiffAnnotation, DiffEvent, DiffFile, DiffLinePosition, DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::scroll::Scrollbar;
use gpui_component::text::TextView;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use super::status_chip;
use crate::reviews::{Answer, Reviews, SincePrevious, text_of};
use crate::ui::empty::empty_state;
use crate::ui::files::{Folder, kind_color, line_counts, split_path};
use crate::ui::hover_card::{HoverCardExt as _, Target as Link, hover_link};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::syntax;
use ar_repo::changes::ChangeKind;
use ar_repo::files::{BranchChanges, FileChange, WorkspaceInfo};
use ar_repo::git::Commit;
use ar_store::threads::relative_time;
use ar_syntax::Language;
use ar_tasks::model::{LineComment, ReviewItem, ReviewRequest};
use ar_tasks::{TaskId, ThreadRef};

/// The width of the list of files.
const FILES_WIDTH: f32 = 300.;
/// How close below the top of the diff a file's header must be for the file to count as the one shown.
const HEADER_SLACK: f32 = 48.;

/// What the review screen asks of the workspace.
#[derive(Debug, Clone)]
pub enum ScreenEvent {
    /// Back to where the screen was opened from.
    Close,
    OpenThread(ThreadRef),
    OpenTask(TaskId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenTab {
    Overview,
    Files,
}

/// A file of the review, as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFile {
    /// From the repository's top.
    pub path: String,
    /// How the work changed it; `None` for a file the agent listed that the work didn't change.
    pub kind: Option<ChangeKind>,
    pub additions: u32,
    pub deletions: u32,
    /// Whether the agent listed it in the review.
    pub listed: bool,
}

/// The review's files: those the agent listed first, in its order, then
/// everything else the work changed, in the order of the changes.
pub fn order_files(changed: &[FileChange], listed: &[String]) -> Vec<ReviewFile> {
    let mut files: Vec<ReviewFile> = Vec::new();
    for path in listed {
        if files.iter().any(|file| file.path == *path) {
            continue;
        }
        let change = changed.iter().find(|change| change.path == *path);
        files.push(ReviewFile {
            path: path.clone(),
            kind: change.map(|change| change.kind),
            additions: change.map_or(0, |change| change.additions),
            deletions: change.map_or(0, |change| change.deletions),
            listed: true,
        });
    }
    for change in changed {
        if !files.iter().any(|file| file.path == change.path) {
            files.push(ReviewFile {
                path: change.path.clone(),
                kind: Some(change.kind),
                additions: change.additions,
                deletions: change.deletions,
                listed: false,
            });
        }
    }
    files
}

/// The files whose path has `query` in it, ignoring case.
pub fn filter_files<'a>(files: &'a [ReviewFile], query: &str) -> Vec<&'a ReviewFile> {
    let query = query.trim().to_lowercase();
    files.iter().filter(|file| query.is_empty() || file.path.to_lowercase().contains(&query)).collect()
}

/// Where a comment goes: lines of one side of a file, or the whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub path: String,
    /// The side, and the first and last line.
    pub lines: Option<(DiffSide, u32, u32)>,
}

impl Target {
    /// The lines `range` selected, on the side it started on.
    pub fn of_range(range: &DiffLineRange) -> Self {
        let (start, end) = (to_line(range.start()), to_line(range.end()));
        let (first, last) =
            if range.end_side() == range.side() { (start.min(end), start.max(end)) } else { (start, start) };
        Self { path: range.path().to_string(), lines: Some((range.side(), first, last)) }
    }

    pub fn of_comment(comment: &LineComment) -> Self {
        let side = if comment.old_side { DiffSide::Original } else { DiffSide::Modified };
        let lines = comment.line.map(|line| (side, line, comment.last_line().unwrap_or(line)));
        Self { path: comment.path.clone(), lines }
    }

    /// As the comment box says it: "Comment on lines R67–R72".
    pub fn label(&self) -> String {
        match self.lines {
            None => "Comment on the file".to_owned(),
            Some((side, first, last)) => {
                let letter = if side == DiffSide::Original { 'L' } else { 'R' };
                if first == last {
                    format!("Comment on line {letter}{first}")
                } else {
                    format!("Comment on lines {letter}{first}–{letter}{last}")
                }
            }
        }
    }

    pub fn comment(&self, text: String) -> LineComment {
        let (line, end_line, old_side) = match self.lines {
            Some((side, first, last)) => (Some(first), (last > first).then_some(last), side == DiffSide::Original),
            None => (None, None, false),
        };
        LineComment { path: self.path.clone(), line, end_line, old_side, text, from: None }
    }

    /// The line the comment shows under: its last.
    fn position(&self) -> Option<DiffLinePosition> {
        self.lines.map(|(side, _, last)| DiffLinePosition::new(self.path.clone(), side, last as usize))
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

/// What the work changed, as read last.
#[derive(Default)]
struct Loaded {
    files: Vec<ReviewFile>,
    commits: Vec<Commit>,
}

/// A comment or the comment box, under a line or a file's header.
#[derive(Clone)]
enum Note {
    Written { index: usize, comment: LineComment },
    Carried { index: usize, comment: LineComment, resolved: bool },
    Composer { label: String, input: Entity<TextareaState>, editing: bool },
}

type HeaderPositions = Vec<(SharedString, Pixels)>;

#[derive(Default)]
struct ScrollSelection {
    drawn: RefCell<HeaderPositions>,
    /// Header positions after the explicit jump, refreshed until the user scrolls.
    held: RefCell<Option<HeaderPositions>>,
    input: Cell<bool>,
    dragging_scrollbar: Cell<bool>,
}

pub struct ReviewScreen {
    pub id: TaskId,
    /// The ticket the review belongs to.
    pub ticket: Option<TaskId>,
    /// The thread that asked, and its title.
    thread: Option<(ThreadRef, String)>,
    reviews: Entity<Reviews>,
    /// The repository's top, which the files' paths start from.
    root: PathBuf,
    /// The folder the thread works in.
    folder: PathBuf,
    pub tab: ScreenTab,
    mode: DiffMode,
    loaded: Option<Result<Loaded, String>>,
    diff: Entity<DiffState>,
    filter: Entity<InputState>,
    /// The explicitly selected file or the file at the top of the diff.
    selected: Option<String>,
    composer: Option<Composer>,
    overall: Entity<TextareaState>,
    overall_open: bool,
    scroll_selection: Rc<ScrollSelection>,
    focus: FocusHandle,
    loading: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ScreenEvent> for ReviewScreen {}

impl ReviewScreen {
    /// Review `id`, of the work in `folder`, which `thread` (with its title) asked for.
    pub fn new(
        id: TaskId,
        ticket: Option<TaskId>,
        thread: Option<(ThreadRef, String)>,
        reviews: Entity<Reviews>,
        folder: &Entity<Folder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = folder.read(cx).path().to_path_buf();
        let root = folder.read(cx).info.root.clone().unwrap_or_else(|| path.clone());
        let diff = crate::ui::diff_view::state(DiffMode::Split, cx);
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files"));
        let overall = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 12).placeholder("Comment on the whole");
            input.set_value(reviews.read(cx).overall(id).to_owned(), window, cx);
            input
        });
        let subscriptions = vec![
            cx.observe(&reviews, |_, _, cx| cx.notify()),
            cx.observe(folder, |this, _, cx| this.load(cx)),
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
        let tab =
            if crate::ui::settings::open_reviews_on_first_file() { ScreenTab::Files } else { ScreenTab::Overview };
        let mut this = Self {
            id,
            ticket,
            thread,
            reviews,
            root,
            folder: path,
            tab,
            mode: DiffMode::Split,
            loaded: None,
            diff,
            filter,
            selected: None,
            composer: None,
            overall,
            overall_open: false,
            scroll_selection: Rc::default(),
            focus: cx.focus_handle(),
            loading: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    /// The paths the agent listed, from the repository's top.
    fn listed(&self, cx: &App) -> Vec<String> {
        let prefix = self.folder.strip_prefix(&self.root).ok().filter(|prefix| !prefix.as_os_str().is_empty());
        let files = self.reviews.read(cx).request(self.id).map_or_default(ReviewRequest::files);
        files
            .into_iter()
            .map(|path| match prefix {
                Some(prefix) => prefix.join(path).to_string_lossy().replace('\\', "/"),
                None => path.to_owned(),
            })
            .collect()
    }

    /// Reads what the work changed, in the background, and shows it.
    fn load(&mut self, cx: &mut Context<Self>) {
        let folder = self.folder.clone();
        let root = self.root.clone();
        let listed = self.listed(cx);
        let work = cx.background_spawn(async move {
            let read = ar_repo::files::branch_changes(&WorkspaceInfo::of(&folder));
            read.map(|read| {
                let BranchChanges { files: changes, patch, commits, .. } = read;
                let files = order_files(&changes, &listed);
                // Listed files the work didn't change show as they are.
                let unchanged: Vec<(String, String)> = files
                    .iter()
                    .filter(|file| file.kind.is_none())
                    .filter_map(|file| Some((file.path.clone(), text_of(&root, &file.path)?)))
                    .collect();
                (files, patch, unchanged, commits)
            })
        });
        self.loading = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((files, patch, unchanged, commits)) => {
                        let mut parsed: HashMap<String, DiffFile> = DiffFile::parse(&patch)
                            .unwrap_or_else(|err| {
                                tracing::warn!("Couldn't read the review's diff: {err}");
                                Vec::new()
                            })
                            .into_iter()
                            .map(|file| (file.path().to_string(), file))
                            .collect();
                        let mut unchanged: HashMap<String, String> = unchanged.into_iter().collect();
                        let diffs: Vec<DiffFile> = files
                            .iter()
                            .filter_map(|file| {
                                parsed.remove(&file.path).or_else(|| {
                                    unchanged
                                        .remove(&file.path)
                                        .map(|text| DiffFile::unchanged(file.path.clone(), &text))
                                })
                            })
                            .collect();
                        let first = this.loaded.is_none();
                        set_files(&this.diff, diffs, cx);
                        if first {
                            // Files already viewed in this version start folded.
                            let viewed = this.viewed_paths(&files, cx);
                            this.diff.update(cx, |diff, cx| {
                                for path in &viewed {
                                    diff.set_file_collapsed(path, true, cx);
                                }
                            });
                            this.selected = files.first().map(|file| file.path.clone());
                        }
                        this.loaded = Some(Ok(Loaded { files, commits }));
                    }
                    Err(err) => this.loaded = Some(Err(format!("{err:#}"))),
                }
                cx.notify();
            });
        });
    }

    /// The paths of `files` the operator marked viewed as they are now.
    fn viewed_paths(&self, files: &[ReviewFile], cx: &App) -> HashSet<String> {
        let reviews = self.reviews.read(cx);
        let Some(project) = reviews.get(self.id).and_then(|task| task.project.clone()) else {
            return HashSet::new();
        };
        files
            .iter()
            .filter(|file| reviews.reviewed(&project, &self.root, &file.path).is_some())
            .map(|file| file.path.clone())
            .collect()
    }

    fn files(&self) -> &[ReviewFile] {
        match &self.loaded {
            Some(Ok(loaded)) => &loaded.files,
            _ => &[],
        }
    }

    /// Whether the review still takes an answer.
    fn open(&self, cx: &App) -> bool {
        self.reviews.read(cx).get(self.id).is_some_and(ar_tasks::Task::is_open)
    }

    /// Marks the version of `path` now there viewed, folding it, or takes the mark back.
    pub fn set_viewed(&mut self, path: &str, viewed: bool, cx: &mut Context<Self>) {
        let (id, root) = (self.id, self.root.clone());
        self.reviews.update(cx, |reviews, cx| reviews.set_reviewed(id, &root, path, viewed, cx));
        self.diff.update(cx, |diff, cx| diff.set_file_collapsed(path, viewed, cx));
        cx.notify();
    }

    fn toggle_viewed(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else { return };
        let viewed = self.viewed_paths(std::slice::from_ref(&self.file(&path)), cx).contains(&path);
        self.set_viewed(&path, !viewed, cx);
    }

    fn file(&self, path: &str) -> ReviewFile {
        self.files().iter().find(|file| file.path == path).cloned().unwrap_or(ReviewFile {
            path: path.to_owned(),
            kind: None,
            additions: 0,
            deletions: 0,
            listed: false,
        })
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
        if !self.open(cx) {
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
        self.composer = Some(Composer { target, input, editing });
        cx.notify();
    }

    /// Adds the comment being written, or keeps the change to a written one.
    fn keep_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = self.composer.take() else { return };
        let text = composer.input.read(cx).value().trim().to_owned();
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| match composer.editing {
            Some(index) => reviews.edit_comment(id, index, &text, cx),
            None if !text.is_empty() => reviews.add_comment(id, composer.target.comment(text), cx),
            None => {}
        });
        self.end_composing(window, cx);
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

    fn set_resolved(&mut self, index: usize, resolved: bool, cx: &mut Context<Self>) {
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.set_resolved(id, index, resolved, cx));
    }

    /// Answers the review as its button says, and goes back.
    pub fn answer(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.open(cx) || self.composer.is_some() {
            return;
        }
        let id = self.id;
        self.reviews.update(cx, |reviews, cx| reviews.answer(id, cx));
        cx.emit(ScreenEvent::Close);
    }

    /// Ctrl+Enter: adds the comment being written, or else answers.
    fn press_answer(&mut self, _: &crate::ui::AnswerReview, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.is_some() {
            self.keep_comment(window, cx);
        } else {
            self.answer(window, cx);
        }
    }

    fn set_mode(&mut self, mode: DiffMode, cx: &mut Context<Self>) {
        self.mode = mode;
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
            } else if self.overall_open {
                self.overall_open = false;
                self.focus.focus(window, cx);
                cx.notify();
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

    /// The top bar: back, the ticket and the review's title, its size, the
    /// thread that asked, the comment on the whole and the answer.
    pub fn render_header(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let reviews = self.reviews.read(cx);
        let title = reviews.get(self.id).map_or_default(|task| task.title.clone());
        let open = self.open(cx);
        let answer = reviews.answer_for(self.id);
        let task = reviews.get(self.id).cloned();
        let has_overall = !reviews.overall(self.id).trim().is_empty();
        let (additions, deletions) =
            self.files().iter().fold((0, 0), |(a, d), file| (a + file.additions, d + file.deletions));
        let ticket = self.ticket;
        let thread = self.thread.clone();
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
                            .id("review-ticket")
                            .hover_card(Link::Ticket(ticket))
                            .flex_none()
                            .gap_1p5()
                            .cursor_pointer()
                            .hover(|style| style.text_color(theme.foreground))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(ScreenEvent::OpenTask(ticket))))
                            .child(icon(IconName::SquareKanban, IconSize::Sm))
                            .child(SharedString::from(ticket.to_string()))
                            .child(icon(IconName::ChevronRight, IconSize::Sm))
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.foreground)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(title)),
                    )
                    .when(additions + deletions > 0, |this| this.child(line_counts(additions, deletions, cx))),
            )
            .children(thread.map(|(thread, title)| {
                let target = Link::Thread(thread.clone());
                let button = Button::new("review-thread")
                    .icon(icon(IconName::MessagesSquare, IconSize::Md))
                    .ghost()
                    .small()
                    .accessibility_label(format!("Open the thread: {title}"))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(ScreenEvent::OpenThread(thread.clone()))));
                hover_link("review-thread-card", target, button)
            }))
            .children(ticket.map(|ticket| {
                let button = Button::new("review-open-ticket")
                    .icon(icon(IconName::SquareKanban, IconSize::Md))
                    .ghost()
                    .small()
                    .accessibility_label(format!("Open {ticket}"))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(ScreenEvent::OpenTask(ticket))));
                hover_link("review-ticket-card", Link::Ticket(ticket), button)
            }))
            .when(open, |this| {
                this.child(
                    Button::new("review-overall")
                        .icon(icon(IconName::MessageSquareText, IconSize::Md))
                        .ghost()
                        .small()
                        .selected(self.overall_open || has_overall)
                        .tooltip("Comment on the whole")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.overall_open = !this.overall_open;
                            if this.overall_open {
                                this.overall.update(cx, |input, cx| input.focus(window, cx));
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("review-answer")
                        .icon(icon(
                            if answer == Answer::Approve { IconName::Check } else { IconName::MessageSquare },
                            IconSize::Sm,
                        ))
                        .label(answer.label())
                        .primary()
                        .small()
                        .disabled(self.composer.is_some())
                        .tooltip("Ctrl+Enter")
                        .on_click(cx.listener(|this, _, window, cx| this.answer(window, cx))),
                )
            })
            .when(!open, |this| this.children(task.map(|task| status_chip(&task, cx))))
            .into_any_element()
    }

    /// The tabs, with how many files were viewed and how the diffs lay out.
    fn render_tabs(&self, viewed: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let total = self.files().len();
        let tab = |id: &'static str, label: &'static str, tab: ScreenTab, cx: &mut Context<Self>| {
            Button::new(id).label(label).ghost().small().selected(self.tab == tab).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.tab = tab;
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
            .child(div().flex_1())
            .when(total > 0, |this| {
                this.child(
                    div()
                        .px_2()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(format!("{viewed} / {total} viewed"))),
                )
            })
            .when(self.tab == ScreenTab::Files, |this| {
                this.child(mode("review-split", IconName::Columns2, "Side by side", DiffMode::Split, cx)).child(mode(
                    "review-unified",
                    IconName::Rows2,
                    "Unified",
                    DiffMode::Unified,
                    cx,
                ))
            })
    }

    /// The changed files: a filter, then each with its name, folder and counts.
    fn render_file_list(&self, viewed: &HashSet<String>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let query = self.filter.read(cx).value().to_string();
        let files = self.files();
        let shown = filter_files(files, &query);
        let sections = files.iter().any(|file| file.listed) && files.iter().any(|file| !file.listed);
        let reviews = self.reviews.read(cx);
        let comments = reviews.written(self.id);
        let mut list = v_flex().gap_px();
        let mut listed_label = false;
        let mut other_label = false;
        for (index, file) in shown.into_iter().enumerate() {
            if sections && file.listed && !std::mem::replace(&mut listed_label, true) {
                list = list.child(list_label("Asked to look at", cx));
            }
            if sections && !file.listed && !std::mem::replace(&mut other_label, true) {
                list = list.child(list_label("Also changed", cx));
            }
            let (dir, name) = split_path(&file.path);
            let is_viewed = viewed.contains(&file.path);
            let selected = self.selected.as_deref() == Some(file.path.as_str());
            let count = comments.iter().filter(|comment| comment.path == file.path).count();
            // In a follow-up, what changed since the round before.
            let since = match reviews.since_previous(self.id, &file.path) {
                Some(SincePrevious::New) => Some("new"),
                Some(SincePrevious::Changed) => Some("changed"),
                _ => None,
            };
            let path = file.path.clone();
            let (glyph, color) = match file.kind {
                _ if is_viewed => (IconName::CircleCheck, theme.success),
                Some(kind) => (IconName::File, kind_color(kind, cx)),
                None => (IconName::File, theme.muted_foreground),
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
                    .child(icon(glyph, IconSize::Sm).text_color(color))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .when(is_viewed, |this| this.opacity(0.6))
                            .child(div().flex_none().child(SharedString::from(name)))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(dir)),
                            ),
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
                    .when_some(since, |this, since| {
                        this.child(div().flex_none().text(Text::Xs, cx).text_color(theme.info).child(since))
                    })
                    .when(file.kind.is_none(), |this| {
                        this.child(
                            div().flex_none().text(Text::Xs, cx).text_color(theme.muted_foreground).child("unchanged"),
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

    /// The notes under lines and file headers: the comments written, those
    /// still open from earlier rounds, and the comment box.
    fn notes(&self, cx: &App) -> (Vec<DiffAnnotation>, HashMap<String, Note>) {
        let reviews = self.reviews.read(cx);
        let diff = self.diff.read(cx);
        let mut annotations = Vec::new();
        let mut notes = HashMap::new();
        let mut place = |key: String, target: &Target, note: Note| {
            let annotation = match target.position().filter(|position| diff.has_line(position)) {
                Some(position) => DiffAnnotation::line(ElementId::Name(key.clone().into()), position),
                None => DiffAnnotation::file(ElementId::Name(key.clone().into()), target.path.clone()),
            };
            annotations.push(annotation);
            notes.insert(key, note);
        };
        for (index, comment, resolved) in reviews.carried(self.id) {
            let note = Note::Carried { index, comment: comment.clone(), resolved };
            place(format!("carried-{index}"), &Target::of_comment(comment), note);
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

    fn render_files(&self, viewed: &HashSet<String>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        match &self.loaded {
            None => return centered("Reading the changes…", cx),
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
        let diff = crate::ui::diff_view::view(&self.diff)
            .size_full()
            .annotations(annotations)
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
                    h_flex()
                        .gap_2()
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
                let view = view.clone();
                diff.on_add_annotation(move |range, window, cx| {
                    let _ = view.update(cx, |this, cx| this.compose(Target::of_range(range), None, window, cx));
                })
            });
        // Once the diff is drawn: the file whose header is nearest above its top is the one shown,
        // unless the user picked a file and hasn't scrolled since.
        let order = self.files().iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        let selected = self.selected.clone();
        let scroll = self.scroll_selection.clone();
        let follow = canvas(
            move |bounds, window, cx| {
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
        let watch = canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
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

    fn render_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let reviews = self.reviews.read(cx);
        let (Some(task), Some(request)) = (reviews.get(self.id), reviews.request(self.id)) else {
            return empty_state(IconName::Eye, "No review", "The review isn't there anymore.", None, cx)
                .into_any_element();
        };
        let now = crate::clock::now();
        let round = round_of(reviews, self.id);
        let mut facts = vec![format!("Round {round}"), format!("asked {}", relative_time(now, task.created))];
        if let Some((_, title)) = &self.thread {
            facts.push(format!("by {title}"));
        }
        let mut body = v_flex().gap_6().w_full().max_w(px(820.)).mx_auto().px_6().py_6();
        body = body.child(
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
                        .child(status_chip(task, cx)),
                )
                .child(div().text_color(theme.muted_foreground).child(SharedString::from(facts.join(" · ")))),
        );
        if !request.summary.trim().is_empty() {
            body = body.child(section("Summary", cx).child(
                TextView::markdown("review-summary", SharedString::from(request.summary.clone())).selectable(true),
            ));
        }
        let entity = cx.entity_id();
        let items: Vec<AnyElement> =
            request.items.iter().enumerate().filter_map(|(index, item)| render_item(index, item, entity, cx)).collect();
        if !items.is_empty() {
            body = body.child(section("Notes", cx).child(v_flex().gap_2().children(items)));
        }
        let carried = reviews.carried(self.id);
        if !carried.is_empty() {
            let view = cx.entity().downgrade();
            let list = carried.into_iter().map(|(index, comment, resolved)| {
                render_note(&Note::Carried { index, comment: comment.clone(), resolved }, &view, cx)
            });
            body = body.child(section("Open from earlier rounds", cx).child(v_flex().gap_2().children(list)));
        }
        if let Some(comment) = request.answer.as_ref().and_then(|answer| answer.comment.clone()) {
            body = body.child(section("Answer", cx).child(SharedString::from(comment)));
        }
        if let Some(Ok(loaded)) = &self.loaded
            && !loaded.commits.is_empty()
        {
            let commits = loaded.commits.iter().map(|commit| {
                h_flex()
                    .gap_3()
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
                        div()
                            .flex_none()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(relative_time(now, commit.time))),
                    )
            });
            body = body.child(section("Commits", cx).child(v_flex().gap_1p5().children(commits)));
        }
        div().id("review-overview").size_full().overflow_y_scroll().child(body).into_any_element()
    }

    /// The comment on the whole, under the top bar's button while it's open.
    fn render_overall(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        v_flex()
            .id("review-overall-box")
            .absolute()
            .top_2()
            .right_3()
            .w(px(420.))
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .occlude()
            .child(div().text_color(theme.muted_foreground).child("Comment on the whole"))
            .child(Textarea::new(&self.overall))
            .child(h_flex().justify_end().child(
                Button::new("review-overall-done").label("Done").ghost().small().on_click(cx.listener(
                    |this, _, window, cx| {
                        this.overall_open = false;
                        this.focus.focus(window, cx);
                        cx.notify();
                    },
                )),
            ))
    }
}

impl Render for ReviewScreen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let viewed = self.viewed_paths(self.files(), cx);
        let content = match self.tab {
            ScreenTab::Overview => self.render_overview(cx),
            ScreenTab::Files => h_flex()
                .size_full()
                .child(self.render_file_list(&viewed, cx))
                .child(div().flex_1().min_w_0().h_full().child(self.render_files(&viewed, cx)))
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
            .child(self.render_tabs(viewed.len(), cx))
            .child(div().flex_1().min_h_0().child(content))
            .when(self.overall_open && self.open(cx), |this| this.child(self.render_overall(cx)))
    }
}

/// Which round of review `id` is: 1, then one more for each it follows up on.
fn round_of(reviews: &Reviews, id: TaskId) -> usize {
    let mut round = 1;
    let mut at = id;
    while let Some(previous) = reviews.previous(at) {
        round += 1;
        at = previous.id;
        if round > 100 {
            break;
        }
    }
    round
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

fn list_label(text: &'static str, cx: &App) -> impl IntoElement {
    div()
        .px_2()
        .pt_2()
        .pb_1()
        .text(Text::Xs, cx)
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

/// A titled part of the overview.
fn section(title: &'static str, cx: &App) -> gpui::Div {
    v_flex().gap_2().child(
        div().text(Text::Xs, cx).font_weight(FontWeight::MEDIUM).text_color(cx.theme().muted_foreground).child(title),
    )
}

/// A review item that isn't a file: a link, a note or a command's output.
/// `entity` hears when a command's output is highlighted.
fn render_item(index: usize, item: &ReviewItem, entity: EntityId, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    Some(match item {
        ReviewItem::File { .. } => return None,
        ReviewItem::Link { url } => {
            let link = url.clone();
            h_flex()
                .id(("review-link", index))
                .gap_2()
                .cursor_pointer()
                .on_click(move |_, _, cx| cx.open_url(&link))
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
                            .map_or_default(|language| syntax::text(language, &shown, false, entity, cx));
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

/// A comment under its line or file, or the comment box.
fn render_note(note: &Note, view: &WeakEntity<ReviewScreen>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let card = v_flex()
        .mx_3()
        .my_2()
        .p_3()
        .gap_2()
        .max_w(px(760.))
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text(Text::Sm, cx);
    match note {
        Note::Composer { label, input, editing } => {
            let (cancel, keep) = (view.clone(), view.clone());
            card.border_color(theme.primary.opacity(0.6))
                .child(
                    div()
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
                                .label(if *editing { "Save" } else { "Add" })
                                .outline()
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
                        SharedString::from(match target.lines {
                            Some(_) => target.label().replacen("Comment on ", "", 1),
                            None => "the file".to_owned(),
                        }),
                    ))
                    .child(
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
            .child(
                TextView::markdown(("comment-text", index), SharedString::from(comment.text.clone())).selectable(true),
            )
            .into_any_element()
        }
        Note::Carried { index, comment, resolved } => {
            let (index, resolved, toggle) = (*index, *resolved, view.clone());
            let from = comment.from.map_or_else(|| "Earlier round".to_owned(), |from| format!("From {from}"));
            card.when(resolved, |this| this.opacity(0.6))
                .child(
                    h_flex()
                        .gap_2()
                        .child(icon(IconName::MessageSquareDashed, IconSize::Sm).text_color(theme.warning))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text(Text::Xs, cx)
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(format!("{from} · {}", comment.place()))),
                        )
                        .child(
                            Button::new(("comment-resolve", index))
                                .label(if resolved { "Reopen" } else { "Resolve" })
                                .ghost()
                                .small()
                                .on_click(move |_, _, cx| {
                                    let _ = toggle.update(cx, |this, cx| this.set_resolved(index, !resolved, cx));
                                }),
                        ),
                )
                .child(div().child(SharedString::from(comment.text.clone())))
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: ChangeKind) -> FileChange {
        FileChange { path: path.to_owned(), kind, additions: 2, deletions: 1 }
    }

    #[test]
    fn the_files_asked_about_come_first_then_the_rest_of_the_changes() {
        let changed = [
            change("a.rs", ChangeKind::Modified),
            change("b.rs", ChangeKind::Added),
            change("c.rs", ChangeKind::Deleted),
        ];
        let listed = ["c.rs".to_owned(), "notes.md".to_owned(), "c.rs".to_owned()];
        let files = order_files(&changed, &listed);
        let paths: Vec<_> = files.iter().map(|file| (file.path.as_str(), file.listed, file.kind)).collect();
        assert_eq!(
            paths,
            [
                ("c.rs", true, Some(ChangeKind::Deleted)),
                ("notes.md", true, None),
                ("a.rs", false, Some(ChangeKind::Modified)),
                ("b.rs", false, Some(ChangeKind::Added)),
            ]
        );
        assert_eq!((files[0].additions, files[1].additions), (2, 0));
    }

    #[test]
    fn the_filter_keeps_the_paths_with_the_text() {
        let changed = [change("src/ui/Review.rs", ChangeKind::Modified), change("README.md", ChangeKind::Modified)];
        let files = order_files(&changed, &[]);
        let shown = |query| filter_files(&files, query).into_iter().map(|f| f.path.as_str()).collect::<Vec<_>>();
        assert_eq!(shown("review"), ["src/ui/Review.rs"]);
        assert_eq!(shown("  "), ["src/ui/Review.rs", "README.md"]);
        assert_eq!(shown("nothing").len(), 0);
    }

    #[test]
    fn a_range_says_its_lines_and_becomes_a_comment() {
        let range = DiffLineRange::new("src/a.rs", DiffSide::Modified, 72, 67);
        let target = Target::of_range(&range);
        assert_eq!(target.label(), "Comment on lines R67–R72");
        let comment = target.comment("Split this".to_owned());
        assert_eq!((comment.line, comment.end_line, comment.old_side), (Some(67), Some(72), false));
        assert_eq!(Target::of_comment(&comment), target);

        let one = Target::of_range(&DiffLineRange::new("src/a.rs", DiffSide::Original, 3, 3));
        assert_eq!(one.label(), "Comment on line L3");
        let comment = one.comment("Why?".to_owned());
        assert_eq!((comment.line, comment.end_line, comment.old_side), (Some(3), None, true));
        assert_eq!(Target { path: "a".into(), lines: None }.label(), "Comment on the file");
    }
}
