//! A thread's file viewer: beside the chat, what changed in the thread's
//! workspace, its files and the review open in it; in the chat's place, the
//! file opened from them, as its diff (unified or side by side) or its whole
//! contents with the changes in place. A review's files take comments on any
//! line and reviewed marks.
//!
//! A [`Folder`] follows one workspace folder (shared by the threads working
//! in it) and refreshes when files change; each thread has its own
//! [`FilesPanel`], so what it shows stays with the thread.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Pixels, Render, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, UniformListScrollHandle, Window, canvas, div,
    prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_base::SelectableText;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::text::TextView;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use crate::data::Live;
use crate::reviews::{Baseline, Reviews, SincePrevious, text_of};
use crate::ui::empty::empty_state;
use crate::ui::icons::{IconName, icon};
use crate::ui::resize_handle::Split;
use crate::ui::review::status_chip;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::{Actor, Entity as _};
use ar_repo::changes::ChangeKind;
use ar_repo::diff::{DiffLine, LineKind};
use ar_repo::files::{self, Changes, Contents, Entry, WorkspaceInfo};
use ar_repo::git::Repo;
use ar_repo::watcher::{self, WatchHandle};
use ar_store::git_data::{self, GitAction, GitState};
use ar_store::threads::relative_time;
use ar_tasks::TaskId;
use ar_tasks::model::{LineComment, ReviewItem};

/// A workspace folder, its branch and what changed there, kept up to date:
/// as the git connector last read them (`ar_store::git_data`), read again when
/// its files change.
pub struct Folder {
    pub info: WorkspaceInfo,
    pub changes: Changes,
    /// For a linked worktree: whether it could be removed, as last read.
    pub removal: Option<ar_repo::worktree::Removal>,
    /// Every file and folder, for finding them by name; read when first
    /// asked for, and again after files change.
    index: Option<Arc<[Entry]>>,
    /// The files of the index, for telling whether a path names one.
    files: HashSet<String>,
    index_stale: bool,
    indexing: bool,
    /// Watches the repository's files, once its git folder is known.
    watch: Option<WatchHandle>,
    _changes_task: Option<Task<()>>,
    /// Hears the watcher, from its own thread.
    changed: async_channel::Sender<()>,
    _git: Entity<Live<Option<GitState>>>,
}

impl Folder {
    pub fn new(folder: &Path, cx: &mut Context<Self>) -> Self {
        let id = folder.to_path_buf();
        let git = Live::new(&[GitState::KIND], move |read| git_data::state(read, &id), cx);
        cx.observe(&git, |this: &mut Self, git, cx| {
            if let Some(state) = git.read(cx).get().clone() {
                this.take(state, cx);
            }
        })
        .detach();
        // The watcher reports from its own thread; the folder is read again on the app's.
        let (changed, heard) = async_channel::unbounded::<()>();
        let task = cx.spawn(async move |this, cx| {
            while heard.recv().await.is_ok() {
                if this.update(cx, Self::refresh).is_err() {
                    break;
                }
            }
        });
        let known = git.read(cx).get().clone();
        let mut this = Self {
            info: WorkspaceInfo {
                folder: folder.to_path_buf(),
                root: None,
                worktree_of: None,
                branch: None,
                base_branch: None,
            },
            changes: Changes::default(),
            removal: None,
            index: None,
            files: HashSet::new(),
            index_stale: false,
            indexing: false,
            watch: None,
            _changes_task: Some(task),
            changed,
            _git: git,
        };
        // What was read last time shows at once; it's read again now.
        if let Some(state) = known {
            this.take(state, cx);
        }
        this.refresh(cx);
        this
    }

    /// Takes what git last said of the folder, and watches its repository once known.
    fn take(&mut self, state: GitState, cx: &mut Context<Self>) {
        if self.watch.is_none()
            && let (Some(root), Some(git_dir)) = (state.info.root.clone(), state.git_dir.clone())
        {
            let sender = self.changed.clone();
            let repo = Repo { root, git_dir, scope: None };
            self.watch = Some(watcher::watch(repo, move || {
                let _ = sender.try_send(());
            }));
        }
        self.info = state.info;
        self.changes = state.changes;
        self.removal = state.removal;
        self.index_stale = true;
        cx.notify();
    }

    /// Asks for the branch and the changes to be read again (by the git
    /// connector, in the background); they come through the live query.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        crate::data::apply(Actor::App, GitAction::Ask { folder: self.info.folder.clone() }, cx);
    }

    pub fn path(&self) -> &Path {
        &self.info.folder
    }

    /// Every file and folder in the workspace, as last read; reads them again
    /// in the background when files changed since, and notifies when done.
    /// `None` until the first read finishes.
    pub fn index(&mut self, cx: &mut Context<Self>) -> Option<Arc<[Entry]>> {
        if (self.index.is_none() || self.index_stale) && !self.indexing {
            self.indexing = true;
            self.index_stale = false;
            let folder = self.info.folder.clone();
            let work = cx.background_spawn(async move { files::index(&folder) });
            cx.spawn(async move |this, cx| {
                let index = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.indexing = false;
                    match index {
                        Ok(index) => {
                            this.files = index.iter().filter(|entry| !entry.is_dir).map(|e| e.path.clone()).collect();
                            this.index = Some(index.into());
                        }
                        Err(err) => {
                            tracing::warn!("Couldn't list the files of {}: {err:#}", this.info.folder.display());
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        self.index.clone()
    }

    /// Whether `path`, relative to the folder, is one of its files, as last
    /// read by [`Self::index`]; `false` before that.
    pub fn has_file(&self, path: &str) -> bool {
        self.files.contains(path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Changes,
    Files,
    /// The review open in the viewer.
    Review,
}

/// How an open file shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// Its changes only.
    Diff,
    /// The whole file, its changes in place.
    File,
    /// The whole file, with what changed since an earlier version.
    Since(Baseline),
}

/// A line of the file view.
#[derive(Debug, Clone)]
enum Row {
    /// A diff hunk's header.
    Hunk(String),
    Line {
        kind: LineKind,
        old: Option<u32>,
        new: Option<u32>,
        text: String,
    },
    /// Why there's nothing to show.
    Note(&'static str),
}

impl Row {
    /// Where a comment on the row goes: its line in the file as it is, or
    /// a removed line by its number before.
    fn place(&self, mode: &Mode) -> Option<Place> {
        match self {
            Self::Line { kind: LineKind::Removed, old, .. } if !matches!(mode, Mode::Since(_)) => {
                Some(Place { line: *old, old_side: true })
            }
            Self::Line { kind: LineKind::Removed, .. } => None,
            Self::Line { new, .. } => Some(Place { line: *new, old_side: false }),
            _ => None,
        }
    }
}

/// How a file's changes lay out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// Removed and added lines one under the other.
    Unified,
    /// The version before on the left, the one now on the right.
    Split,
}

impl Layout {
    fn name(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }

    fn named(name: &str) -> Option<Self> {
        match name {
            "unified" => Some(Self::Unified),
            "split" => Some(Self::Split),
            _ => None,
        }
    }
}

/// The narrowest file view that shows changes side by side, until the user picks a layout.
const SPLIT_WIDTH: f32 = 960.;
/// The height of a line of the file view.
const ROW_HEIGHT: f32 = 22.;

/// One side of a side-by-side row: a line of the version before or of the one now.
#[derive(Debug, Clone)]
struct Half {
    kind: LineKind,
    /// Its number on its side.
    number: Option<u32>,
    /// Its number in the file now, if it's still there.
    new: Option<u32>,
    text: String,
    /// Where a comment on it goes.
    place: Option<Place>,
}

/// A line of the side-by-side view.
#[derive(Debug, Clone)]
enum SplitRow {
    Hunk(String),
    /// The lines beside each other; `None` where a side has none.
    Pair(Option<Half>, Option<Half>),
    Note(&'static str),
}

impl SplitRow {
    /// The line of the file now that the row shows, if any.
    fn line(&self) -> Option<u32> {
        match self {
            Self::Pair(old, new) => new.as_ref().and_then(|half| half.new).or_else(|| old.as_ref()?.new),
            _ => None,
        }
    }
}

/// Lays `rows` out side by side: unchanged lines beside themselves, and each
/// run of removed lines beside the added lines that follow it.
fn split_rows(rows: &[Row], mode: &Mode) -> Vec<SplitRow> {
    fn flush(run: &mut Vec<DiffLine>, mode: &Mode, out: &mut Vec<SplitRow>) {
        for (old, new) in ar_repo::split::pairs(run) {
            let half = |index: Option<usize>, left: bool| {
                index.map(|index| {
                    let line = &run[index];
                    let row = Row::Line { kind: line.kind, old: line.old_no, new: line.new_no, text: String::new() };
                    Half {
                        kind: line.kind,
                        number: if left { line.old_no.or(line.new_no) } else { line.new_no },
                        new: line.new_no,
                        text: line.text.clone(),
                        place: row.place(mode),
                    }
                })
            };
            out.push(SplitRow::Pair(half(old, true), half(new, false)));
        }
        run.clear();
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut run = Vec::new();
    for row in rows {
        match row {
            Row::Line { kind, old, new, text } => {
                run.push(DiffLine { kind: *kind, old_no: *old, new_no: *new, text: text.clone() });
            }
            Row::Hunk(header) => {
                flush(&mut run, mode, &mut out);
                out.push(SplitRow::Hunk(header.clone()));
            }
            Row::Note(note) => {
                flush(&mut run, mode, &mut out);
                out.push(SplitRow::Note(note));
            }
        }
    }
    flush(&mut run, mode, &mut out);
    out
}

/// Where a comment being written goes: a line, or the whole file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Place {
    line: Option<u32>,
    old_side: bool,
}

impl Place {
    const FILE: Self = Self { line: None, old_side: false };

    fn of(comment: &LineComment) -> Self {
        Self { line: comment.line, old_side: comment.old_side }
    }

    fn label(self) -> String {
        match (self.line, self.old_side) {
            (Some(line), false) => format!("Line {line}"),
            (Some(line), true) => format!("Removed line {line}"),
            (None, _) => "File".to_owned(),
        }
    }
}

struct OpenFile {
    path: String,
    mode: Mode,
    /// The way the user asked to see it, if they picked one; else the diff when there is one.
    requested: Option<Mode>,
    rows: Rc<Vec<Row>>,
    /// The same rows side by side.
    split: Rc<Vec<SplitRow>>,
    /// Whether any row is added or removed, so that a side-by-side layout means something.
    has_changes: bool,
    /// The line to bring into view once shown.
    line: Option<u32>,
    /// Where the comment being written goes, while one is.
    place: Option<Place>,
}

/// A thread's file viewer.
pub struct FilesPanel {
    folder: Entity<Folder>,
    /// The project the thread belongs to, which reviewed marks are kept for.
    project: PathBuf,
    reviews: Entity<Reviews>,
    /// The review open in the viewer: its items, and comments on its files.
    review: Option<TaskId>,
    tab: Tab,
    expanded: BTreeSet<String>,
    listings: HashMap<String, Vec<Entry>>,
    open: Option<OpenFile>,
    scroll: UniformListScrollHandle,
    /// The line to bring into view once the open file is drawn, and where.
    scroll_to: Option<(u32, ScrollStrategy)>,
    /// The layout the user picked; else side by side when the view is wide enough.
    layout: Option<Layout>,
    /// The measured width of the file view, excluding the side panels.
    view_width: Pixels,
    /// The open file's view, for its keys; focused when a file opens.
    focus: FocusHandle,
    want_focus: bool,
    /// The comment being written on a line or file, and the one on the review
    /// as a whole; made once the panel is drawn, which needs the window.
    comment_input: Option<Entity<InputState>>,
    answer_input: Option<Entity<TextareaState>>,
    subscription: Subscription,
    subscriptions: Vec<Subscription>,
    /// The commits whose authors were asked for last.
    authors_of: Vec<String>,
}

impl FilesPanel {
    pub fn new(folder: Entity<Folder>, project: PathBuf, reviews: Entity<Reviews>, cx: &mut Context<Self>) -> Self {
        let subscription = Self::follow(&folder, cx);
        let observing = cx.observe(&reviews, |_, _, cx| cx.notify());
        let mut this = Self {
            folder,
            project,
            reviews,
            review: None,
            tab: Tab::Changes,
            expanded: BTreeSet::new(),
            listings: HashMap::new(),
            open: None,
            scroll: UniformListScrollHandle::new(),
            scroll_to: None,
            layout: None,
            view_width: Pixels::ZERO,
            focus: cx.focus_handle(),
            want_focus: false,
            comment_input: None,
            answer_input: None,
            subscription,
            subscriptions: vec![observing],
            authors_of: Vec::new(),
        };
        this.look_up_authors(cx);
        this
    }

    fn follow(folder: &Entity<Folder>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(folder, |this, _, cx| {
            // Files changed: read the folders and the open file again.
            this.listings.clear();
            this.look_up_authors(cx);
            if let Some(open) = &this.open {
                let (path, line, place) = (open.path.clone(), open.line, open.place);
                let requested = open.requested.clone();
                this.show(path, requested, line, cx);
                if let Some(open) = &mut this.open {
                    open.place = place;
                }
            }
            cx.notify();
        })
    }

    /// Shows the files of `folder` instead, as when the thread moves to a worktree.
    pub fn set_folder(&mut self, folder: Entity<Folder>, cx: &mut Context<Self>) {
        self.subscription = Self::follow(&folder, cx);
        self.folder = folder;
        self.listings.clear();
        self.expanded.clear();
        self.open = None;
        cx.notify();
    }

    /// Whether a file is open, which shows in the chat's place.
    pub fn has_open(&self) -> bool {
        self.open.is_some()
    }

    /// Closes the open file, back to the chat.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = None;
        self.scroll_to = None;
        cx.notify();
    }

    /// Where the viewer is, to open it there again: its tab, and the open file and how it shows.
    pub fn place(&self, panel_hidden: bool) -> ar_store::ui_state::FileViewer {
        ar_store::ui_state::FileViewer {
            tab: if self.tab == Tab::Files { "files" } else { "changes" }.to_owned(),
            path: self.open.as_ref().map(|open| open.path.clone()),
            mode: match self.open.as_ref().map(|open| &open.mode) {
                Some(Mode::Diff) | None => "diff",
                Some(Mode::File | Mode::Since(_)) => "file",
            }
            .to_owned(),
            top: if self.open.is_some() {
                let state = self.scroll.0.borrow();
                state
                    .deferred_scroll_to_item
                    .as_ref()
                    .map_or_else(|| state.base_handle.logical_scroll_top().0, |to| to.item_index)
            } else {
                0
            },
            layout: self.layout.map_or_default(|layout| layout.name().to_owned()),
            panel_hidden,
        }
    }

    /// Opens the viewer at `place`, as [`Self::place`] gave it.
    pub fn go_to(&mut self, place: &ar_store::ui_state::FileViewer, cx: &mut Context<Self>) {
        self.tab = if place.tab == "files" { Tab::Files } else { Tab::Changes };
        self.layout = Layout::named(&place.layout);
        if let Some(path) = &place.path {
            let requested = (place.mode == "file").then_some(Mode::File);
            self.show(path.clone(), requested, None, cx);
            if place.top > 0 {
                self.scroll.scroll_to_item(place.top, ScrollStrategy::Top);
            }
        }
        cx.notify();
    }

    /// Opens `path`, on its diff if it changed, scrolled to `line`.
    pub fn reveal(&mut self, path: String, line: Option<u32>, cx: &mut Context<Self>) {
        self.show(path, None, line, cx);
    }

    /// Opens review `id`: its first file, at its line, when `first_item`;
    /// else the review itself.
    pub fn open_review(&mut self, id: TaskId, first_item: bool, cx: &mut Context<Self>) {
        self.review = Some(id);
        self.tab = Tab::Review;
        self.open = None;
        let first = self.reviews.read(cx).request(id).and_then(|request| {
            request.items.iter().find_map(|item| match item {
                ReviewItem::File { path, line, diff, .. } => Some((path.clone(), *line, *diff)),
                _ => None,
            })
        });
        if let Some((path, line, diff)) = first.filter(|_| first_item) {
            self.show_item(path, line, diff, cx);
            // A test hook for screenshots, which can't click: the comment box on that line.
            #[cfg(debug_assertions)]
            if std::env::var_os("AR_TEST_PICK").is_some()
                && let Some(open) = &mut self.open
            {
                open.place = Some(Place { line, old_side: false });
            }
        }
        cx.notify();
    }

    /// Opens a review's file: on its diff when the agent asked for the
    /// diff, else the whole file with its changes in place.
    fn show_item(&mut self, path: String, line: Option<u32>, diff: bool, cx: &mut Context<Self>) {
        self.show(path, Some(if diff { Mode::Diff } else { Mode::File }), line, cx);
    }

    fn show(&mut self, path: String, requested: Option<Mode>, line: Option<u32>, cx: &mut Context<Self>) {
        let folder = self.folder.read(cx);
        let diff = folder.changes.diff(&path);
        let mode = match &requested {
            Some(Mode::Since(baseline)) => Mode::Since(baseline.clone()),
            Some(Mode::File) => Mode::File,
            _ if diff.is_some() => Mode::Diff,
            _ => Mode::File,
        };
        let rows = match &mode {
            Mode::Diff => diff.map_or_else(|| whole_rows(folder.path(), &path, None), diff_rows),
            Mode::File => whole_rows(folder.path(), &path, diff),
            Mode::Since(baseline) => {
                let before = self.reviews.read(cx).contents(&baseline.blob).unwrap_or_default();
                match text_of(folder.path(), &path) {
                    Some(now) => lines_rows(ar_repo::diff::between(&before, &now)),
                    None => vec![Row::Note("Not in the workspace")],
                }
            }
        };
        // Opening another file takes the keys, for Esc and [ ].
        if self.open.as_ref().is_none_or(|open| open.path != path) {
            self.want_focus = true;
            if line.is_none() {
                self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
        }
        self.scroll_to = line.map(|line| (line, ScrollStrategy::Center));
        let has_changes =
            rows.iter().any(|row| matches!(row, Row::Line { kind: LineKind::Added | LineKind::Removed, .. }));
        let split = Rc::new(split_rows(&rows, &mode));
        self.open =
            Some(OpenFile { path, mode, requested, rows: Rc::new(rows), split, has_changes, line, place: None });
        cx.notify();
    }

    /// Opens the changed file `delta` places from the open one, in the order of
    /// the list of changes.
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let (at, count) = self.changed_position(self.open_path(), cx);
        let next = match at {
            Some(at) => at.checked_add_signed(delta),
            None if delta > 0 => Some(0),
            None => count.checked_sub(1),
        };
        let Some(path) = next.and_then(|next| self.folder.read(cx).changes.files.get(next)).map(|f| f.path.clone())
        else {
            return;
        };
        // How it shows stays, unless it's since a version of the file left.
        let requested = self.open.as_ref().and_then(|open| open.requested.clone()).filter(|mode| *mode == Mode::File);
        self.show(path, requested, None, cx);
    }

    /// The place of `path` among the changed files, and how many there are.
    fn changed_position(&self, path: Option<&str>, cx: &App) -> (Option<usize>, usize) {
        let files = &self.folder.read(cx).changes.files;
        let at = path.and_then(|path| files.iter().position(|file| file.path == path));
        (at, files.len())
    }

    /// The layout `open` shows in.
    fn layout_of(&self, open: &OpenFile) -> Layout {
        match self.layout {
            _ if !open.has_changes => Layout::Unified,
            Some(layout) => layout,
            None if self.view_width >= px(SPLIT_WIDTH) => Layout::Split,
            None => Layout::Unified,
        }
    }

    /// Shows the open file in `layout`, keeping the line at the top in view.
    fn set_layout(&mut self, layout: Layout, cx: &mut Context<Self>) {
        if let Some(open) = &self.open {
            let top = self.scroll.0.borrow().base_handle.logical_scroll_top().0;
            let line = match self.layout_of(open) {
                Layout::Unified => open.rows.iter().skip(top).find_map(|row| match row {
                    Row::Line { new, .. } => *new,
                    _ => None,
                }),
                Layout::Split => open.split.iter().skip(top).find_map(SplitRow::line),
            };
            if let Some(line) = line {
                self.scroll_to = Some((line, ScrollStrategy::Top));
            }
        }
        self.layout = Some(layout);
        cx.notify();
    }

    fn toggle_dir(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&path) {
            self.expanded.insert(path);
        }
        cx.notify();
    }

    /// The entries of `relative`, read when first shown.
    fn entries(&mut self, relative: &str, cx: &App) -> Vec<Entry> {
        if !self.listings.contains_key(relative) {
            let entries = files::list(self.folder.read(cx).path(), relative).unwrap_or_default();
            self.listings.insert(relative.to_owned(), entries);
        }
        self.listings.get(relative).cloned().unwrap_or_default()
    }

    /// The tree's visible rows: entries with their depth.
    fn tree(&mut self, relative: &str, depth: usize, rows: &mut Vec<(usize, Entry)>, cx: &App) {
        for entry in self.entries(relative, cx) {
            let expanded = entry.is_dir && self.expanded.contains(&entry.path);
            let path = entry.path.clone();
            rows.push((depth, entry));
            if expanded {
                self.tree(&path, depth + 1, rows, cx);
            }
        }
    }

    /// The open file's path.
    fn open_path(&self) -> Option<&str> {
        self.open.as_ref().map(|open| open.path.as_str())
    }

    /// The review open in the viewer, while it still waits for its answer.
    fn answerable(&self, cx: &App) -> Option<TaskId> {
        self.review.filter(|id| self.reviews.read(cx).get(*id).is_some_and(ar_tasks::Task::is_open))
    }

    /// Picks where the next comment goes in the open file, or puts the
    /// comment box away when it's picked again.
    fn pick(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        if self.answerable(cx).is_none() {
            return;
        }
        let Some(open) = &mut self.open else { return };
        open.place = if open.place == Some(place) { None } else { Some(place) };
        if open.place.is_some()
            && let Some(input) = &self.comment_input
        {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// Adds the comment written to where it was picked.
    fn add_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(open), Some(input)) = (self.answerable(cx), &self.open, self.comment_input.clone()) else {
            return;
        };
        let Some(place) = open.place else { return };
        let text = input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let comment =
            LineComment { path: open.path.clone(), line: place.line, old_side: place.old_side, text, from: None };
        self.reviews.update(cx, |reviews, cx| reviews.add_comment(id, comment, cx));
        input.update(cx, |input, cx| input.clean(window, cx));
        cx.notify();
    }

    fn remove_comment(&mut self, comment: &LineComment, cx: &mut Context<Self>) {
        if let Some(id) = self.answerable(cx) {
            self.reviews.update(cx, |reviews, cx| reviews.remove_comment(id, comment, cx));
        }
    }

    /// Answers the open review, with what's written on it as a whole.
    fn answer(&mut self, approve: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.answerable(cx) else { return };
        let comment = self.answer_input.as_ref().map(|input| input.read(cx).value().to_string());
        self.reviews.update(cx, |reviews, cx| reviews.answer(id, approve, comment, cx));
        if let Some(input) = &self.answer_input {
            input.update(cx, |input, cx| input.clean(window, cx));
        }
    }

    /// Marks the open file's version reviewed in the open review, or takes the mark back.
    fn toggle_reviewed(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(id) = self.review else { return };
        let folder = self.folder.read(cx).path().to_path_buf();
        let reviewed = self.reviews.read(cx).reviewed(&self.project, &folder, path).is_some();
        self.reviews.update(cx, |reviews, cx| reviews.set_reviewed(id, &folder, path, !reviewed, cx));
        // A file just marked reviewed folds away: on to the next one left, or back to the review.
        if !reviewed && self.open.as_ref().is_some_and(|open| open.path == path) {
            let reviews = self.reviews.read(cx);
            let next = reviews.request(id).and_then(|request| {
                request.items.iter().find_map(|item| match item {
                    ReviewItem::File { path, line, diff, .. }
                        if reviews.reviewed(&self.project, &folder, path).is_none() =>
                    {
                        Some((path.clone(), *line, *diff))
                    }
                    _ => None,
                })
            });
            self.tab = Tab::Review;
            match next {
                Some((path, line, diff)) => self.show_item(path, line, diff, cx),
                None => self.close(cx),
            }
        }
        cx.notify();
    }

    /// Makes the text boxes, which need the window, once.
    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.comment_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Comment"));
            self.subscriptions.push(cx.subscribe_in(&input, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_comment(window, cx);
                }
            }));
            self.comment_input = Some(input);
        }
        if self.answer_input.is_none() {
            let input =
                cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 8).placeholder("Comment on the review"));
            self.answer_input = Some(input);
        }
    }

    /// Asks who made the commits since the base branch: their GitHub
    /// pictures and names come through the people the workspace follows,
    /// initials until then.
    fn look_up_authors(&mut self, cx: &mut Context<Self>) {
        let commits = self.folder.read(cx).changes.commits.clone();
        let shas: Vec<String> = commits.iter().map(|commit| commit.id.clone()).collect();
        if shas == self.authors_of || shas.is_empty() {
            return;
        }
        self.authors_of.clone_from(&shas);
        let authors: Vec<ar_profiles::CommitAuthor> = commits
            .iter()
            .map(|commit| ar_profiles::CommitAuthor {
                sha: commit.id.clone(),
                name: commit.author.clone(),
                email: commit.email.clone(),
            })
            .collect();
        let ask = ar_profiles::data::Ask::Authors { authors };
        let action = ar_profiles::data::ProfileAction::Ask { project: self.project.clone(), ask };
        crate::data::apply(Actor::App, action, cx);
    }

    /// The commits since the base branch, each with its author's face.
    fn render_commits(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let commits = &self.folder.read(cx).changes.commits;
        if commits.is_empty() {
            return None;
        }
        let rows = commits.iter().map(|commit| {
            let author = crate::ui::avatar::author(&commit.id, cx);
            let author = author.as_ref();
            let name = author.map_or_else(|| commit.author.clone(), |profile| profile.name.clone());
            h_flex()
                .px_2()
                .h_8()
                .gap_2()
                .child(crate::ui::avatar::avatar(author, IconSize::Md, cx))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(commit.subject.clone())))
                .child(
                    div()
                        .flex_none()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(format!("{name} · {}", commit.short_id()))),
                )
        });
        Some(
            v_flex()
                .gap_0p5()
                .child(
                    div()
                        .px_2()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(format!("Commits ({})", commits.len()))),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_changes(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let changes = self.folder.read(cx).changes.clone();
        if changes.files.is_empty() && changes.commits.is_empty() {
            let branch = self.folder.read(cx).info.branch.clone();
            let hint = "Files the agent edits in this workspace show up here.";
            return empty_state(IconName::GitCompareArrows, "No changes", hint, branch, cx).into_any_element();
        }
        let base = if changes.base == "HEAD" { "Uncommitted".to_owned() } else { format!("Since {}", changes.base) };
        let open = self.open_path();
        let rows = changes.files.iter().enumerate().map(|(index, file)| {
            let (dir, name) = split_path(&file.path);
            let path = file.path.clone();
            h_flex()
                .id(("change", index))
                .px_2()
                .h_8()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|style| style.bg(theme.accent))
                .when(open == Some(file.path.as_str()), |row| row.bg(theme.sidebar_accent))
                .on_click(cx.listener(move |this, _, _, cx| this.reveal(path.clone(), None, cx)))
                .child(kind_badge(file.kind, cx))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .child(div().flex_none().child(SharedString::from(name)))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(dir)),
                        ),
                )
                .child(line_counts(file.additions, file.deletions, cx))
        });
        v_flex()
            .size_full()
            .gap_1()
            .child(div().px_2().text_color(theme.muted_foreground).child(SharedString::from(base)))
            .child(
                v_flex()
                    .id("changes")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .children(self.render_commits(cx).map(|commits| div().pt_3().child(commits))),
            )
            .into_any_element()
    }

    fn render_files(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut rows = Vec::new();
        self.tree("", 0, &mut rows, cx);
        if rows.is_empty() {
            let hint = "The workspace folder has no files yet.";
            return empty_state(IconName::FolderTree, "No files", hint, None, cx).into_any_element();
        }
        let changes = self.folder.read(cx).changes.clone();
        let open = self.open_path().map(str::to_owned);
        let items = rows.into_iter().enumerate().map(|(index, (depth, entry))| {
            let expanded = self.expanded.contains(&entry.path);
            let kind = changes.kind_of(&entry.path);
            // A folder holding changes is marked too.
            let holds_changes =
                entry.is_dir && changes.files.iter().any(|file| file.path.starts_with(&format!("{}/", entry.path)));
            let path = entry.path.clone();
            let glyph = match (entry.is_dir, expanded) {
                (true, true) => IconName::ChevronDown,
                (true, false) => IconName::ChevronRight,
                (false, _) => IconName::File,
            };
            #[allow(clippy::cast_precision_loss)]
            let indent = px(8. + depth as f32 * 14.);
            h_flex()
                .id(("file", index))
                .pl(indent)
                .pr_2()
                .h_7()
                .gap_1p5()
                .rounded_md()
                .cursor_pointer()
                .hover(|style| style.bg(theme.accent))
                .when(!entry.is_dir && open.as_deref() == Some(entry.path.as_str()), |row| row.bg(theme.sidebar_accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if entry.is_dir {
                        this.toggle_dir(path.clone(), cx);
                    } else {
                        this.reveal(path.clone(), None, cx);
                    }
                }))
                .child(icon(glyph, IconSize::Sm).text_color(theme.muted_foreground))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when_some(kind, |this, kind| this.text_color(kind_color(kind, cx)))
                        .when(holds_changes, |this| this.text_color(theme.warning))
                        .child(SharedString::from(entry.name.clone())),
                )
                .when_some(kind, |this, kind| this.child(kind_badge(kind, cx)))
        });
        v_flex().id("tree").size_full().overflow_y_scroll().children(items.collect::<Vec<_>>()).into_any_element()
    }

    /// The review open in the viewer: what it asks to look at, how far the
    /// operator got, the comments so far and the answer.
    fn render_review(&self, id: TaskId, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let reviews = self.reviews.read(cx);
        let (Some(task), Some(request)) = (reviews.get(id), reviews.request(id)) else {
            return empty_state(IconName::Eye, "No review", "The review isn't there anymore.", None, cx)
                .into_any_element();
        };
        let folder = self.folder.read(cx).path().to_path_buf();
        let changes = self.folder.read(cx).changes.clone();
        let (reviewed, total) = reviews.progress(id, &folder);
        let open = task.is_open();
        let comments = reviews.open_comments(id);
        let previous = reviews.previous(id).map(|previous| (previous.id, previous.title.clone()));
        let opened = self.open_path();
        let previous_answer = reviews
            .previous(id)
            .and_then(|previous| reviews.request(previous.id))
            .and_then(|request| request.answer.as_ref())
            .and_then(|answer| answer.comment.clone());

        let mut body = v_flex().gap_4();
        // The header: title, state, follow-up, progress.
        body = body.child(
            v_flex()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text(Text::Base, cx)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(SharedString::from(task.title.clone())),
                        )
                        .child(status_chip(task, cx)),
                )
                .when_some(previous, |this, (previous, title)| {
                    this.child(
                        h_flex()
                            .id("follow-up")
                            .gap_1p5()
                            .min_w_0()
                            .cursor_pointer()
                            .text_color(theme.muted_foreground)
                            .hover(|style| style.text_color(theme.foreground))
                            .on_click(cx.listener(move |this, _, _, cx| this.open_review(previous, false, cx)))
                            .child(icon(IconName::CornerDownRight, IconSize::Sm))
                            .child(div().flex_none().child("Follow-up of"))
                            .child(div().min_w_0().truncate().text_color(theme.link).child(SharedString::from(title))),
                    )
                })
                .when(total > 0, |this| {
                    this.child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(format!("{reviewed} of {total} files reviewed"))),
                    )
                }),
        );
        if !request.summary.trim().is_empty() {
            body = body.child(
                div()
                    .text(Text::Sm, cx)
                    .child(TextView::markdown("review-summary", request.summary.clone()).selectable(true)),
            );
        }
        if let Some(comment) = previous_answer {
            body = body.child(
                section("Asked before", cx)
                    .child(div().text_color(theme.muted_foreground).child(SharedString::from(comment))),
            );
        }

        // What to look at: files (reviewed ones folded), links, text, output.
        let mut items = v_flex().gap_0p5();
        for (index, item) in request.items.iter().enumerate() {
            items = items.child(match item {
                ReviewItem::File { path, line, diff, .. } => {
                    let marked = reviews.reviewed(&self.project, &folder, path).is_some();
                    let shown = opened == Some(path.as_str());
                    let since = reviews.since_previous(id, path);
                    let count = comments.iter().filter(|comment| comment.path == *path).count();
                    let change = changes.files.iter().find(|file| file.path == *path);
                    let (dir, name) = split_path(path);
                    let (path, line, diff) = (path.clone(), *line, *diff);
                    h_flex()
                        .id(("review-file", index))
                        .px_2()
                        .h_8()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.accent))
                        .when(shown, |row| row.bg(theme.sidebar_accent))
                        .on_click(cx.listener(move |this, _, _, cx| this.show_item(path.clone(), line, diff, cx)))
                        .child(
                            icon(if marked { IconName::CircleCheck } else { IconName::File }, IconSize::Sm)
                                .text_color(if marked { theme.success } else { theme.muted_foreground }),
                        )
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_none()
                                        .when(marked, |this| this.text_color(theme.muted_foreground))
                                        .child(SharedString::from(name)),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(dir)),
                                ),
                        )
                        .when(marked, |this| this.child(badge("Reviewed", theme.success, cx)))
                        .when(!marked, |this| {
                            this.when(count > 0, |this| {
                                this.child(
                                    h_flex()
                                        .gap_1()
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(icon(IconName::MessageSquare, IconSize::Sm))
                                        .child(SharedString::from(count.to_string())),
                                )
                            })
                            .when_some(since, |this, since| {
                                let (label, color) = match since {
                                    SincePrevious::New => ("New", theme.info),
                                    SincePrevious::Changed => ("Changed", theme.warning),
                                    SincePrevious::Unchanged => ("Unchanged", theme.muted_foreground),
                                };
                                this.child(badge(label, color, cx))
                            })
                            .when_some(change, |this, change| {
                                this.child(line_counts(change.additions, change.deletions, cx))
                            })
                        })
                        .into_any_element()
                }
                ReviewItem::Link { url } => {
                    let link = url.clone();
                    h_flex()
                        .id(("review-link", index))
                        .px_2()
                        .h_8()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.accent))
                        .on_click(move |_, _, cx| cx.open_url(&link))
                        .child(icon(IconName::ExternalLink, IconSize::Sm).text_color(theme.muted_foreground))
                        .child(div().min_w_0().truncate().text_color(theme.link).child(SharedString::from(url.clone())))
                        .into_any_element()
                }
                ReviewItem::Text { text } => h_flex()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .pt_0p5()
                            .child(icon(IconName::TextQuote, IconSize::Sm).text_color(theme.muted_foreground)),
                    )
                    .child(div().min_w_0().child(SharedString::from(text.clone())))
                    .into_any_element(),
                ReviewItem::Output { command, output } => v_flex()
                    .px_2()
                    .py_1p5()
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
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(tail(output, 12))),
                    )
                    .into_any_element(),
            });
        }
        if !request.items.is_empty() {
            body = body.child(section("Items", cx).child(items));
        }

        // The comments so far, each opening its file at its line.
        if !comments.is_empty() {
            let mut list = v_flex().gap_0p5();
            for (index, comment) in comments.iter().enumerate() {
                let (path, line) = (comment.path.clone(), comment.line);
                let removable = comment.clone();
                list = list.child(
                    h_flex()
                        .id(("review-comment", index))
                        .group("review-comment")
                        .px_2()
                        .py_1p5()
                        .gap_2()
                        .items_start()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.accent))
                        .on_click(cx.listener(move |this, _, _, cx| this.show_item(path.clone(), line, false, cx)))
                        .child(
                            div()
                                .pt_0p5()
                                .child(icon(IconName::MessageSquare, IconSize::Sm).text_color(theme.muted_foreground)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(div().min_w_0().truncate().child(SharedString::from(comment.place())))
                                        .when_some(comment.from, |this, from| {
                                            this.child(
                                                div().flex_none().child(SharedString::from(format!("from {from}"))),
                                            )
                                        }),
                                )
                                .child(SharedString::from(comment.text.clone())),
                        )
                        .when(open, |this| {
                            this.child(
                                Button::new(("remove-comment", index))
                                    .icon(icon(IconName::X, IconSize::Sm))
                                    .ghost()
                                    .small()
                                    .tooltip(if comment.from.is_some() { "Resolve" } else { "Remove" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove_comment(&removable, cx);
                                    })),
                            )
                        }),
                );
            }
            body = body.child(section("Comments", cx).child(list));
        }

        // The answer: to give, or as given.
        if open {
            if let Some(input) = &self.answer_input {
                body = body.child(
                    v_flex().gap_2().child(Textarea::new(input)).child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(
                                Button::new("request-changes")
                                    .label("Request changes")
                                    .ghost()
                                    .on_click(cx.listener(|this, _, window, cx| this.answer(false, window, cx))),
                            )
                            .child(
                                Button::new("approve")
                                    .icon(icon(IconName::Check, IconSize::Sm))
                                    .label("Approve")
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| this.answer(true, window, cx))),
                            ),
                    ),
                );
            }
        } else if let Some(comment) = request.answer.as_ref().and_then(|answer| answer.comment.clone()) {
            body = body.child(section("Answer", cx).child(SharedString::from(comment)));
        }
        div().id("review").size_full().overflow_y_scroll().child(body.p_1()).into_any_element()
    }

    /// The open file, in the chat's place: a header with the way back, the
    /// file's place among the changes, how it shows and its review mark; its
    /// lines; and the comment box while one is being written. `pill` tells
    /// what happens in the chat meanwhile. `None` with no file open.
    pub fn render_file(
        &mut self,
        pill: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.review.is_some() {
            self.ensure_inputs(window, cx);
        }
        if std::mem::take(&mut self.want_focus) && !window.has_focused_input(cx) {
            self.focus.focus(window, cx);
        }
        let open = self.open.take()?;
        let element = self.render_open(&open, pill, window, cx);
        self.open = Some(open);
        Some(element)
    }

    #[allow(clippy::too_many_lines)]
    fn render_open(
        &mut self,
        open: &OpenFile,
        pill: Option<AnyElement>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let folder = self.folder.read(cx).path().to_path_buf();
        let changed = self.folder.read(cx).changes.diff(&open.path).is_some();
        let (at, count) = self.changed_position(Some(&open.path), cx);
        let (dir, name) = split_path(&open.path);
        let layout = self.layout_of(open);
        let reviews = self.reviews.read(cx);
        // In a review, its files take comments and reviewed marks.
        let in_review = self
            .review
            .filter(|id| reviews.request(*id).is_some_and(|request| request.files().contains(&open.path.as_str())));
        let answerable = self.answerable(cx).is_some();
        let marked = in_review.and_then(|_| reviews.reviewed(&self.project, &folder, &open.path)).cloned();
        let progress = in_review.map(|id| reviews.progress(id, &folder)).filter(|(_, total)| *total > 0);
        let baselines = in_review.map_or_default(|id| reviews.baselines(id, &folder, &open.path));
        let comments = self.review.map_or_default(|id| reviews.comments_on(id, &open.path));
        let commented: Rc<HashSet<Place>> = Rc::new(comments.iter().map(Place::of).collect());

        // The line asked for, brought into view now that the layout is known.
        if let Some((line, strategy)) = self.scroll_to.take() {
            let index = match layout {
                Layout::Unified => {
                    open.rows.iter().position(|row| matches!(row, Row::Line { new, .. } if *new == Some(line)))
                }
                Layout::Split => open.split.iter().position(|row| row.line() == Some(line)),
            };
            if let Some(index) = index {
                self.scroll.scroll_to_item(index, strategy);
            }
        }

        let mode_button = |id: &'static str, label: SharedString, mode: Mode, cx: &mut Context<Self>| {
            let (path, selected) = (open.path.clone(), open.mode == mode);
            Button::new(id).label(label).ghost().small().selected(selected).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.show(path.clone(), Some(mode.clone()), None, cx);
                },
            ))
        };
        let mut modes = h_flex().flex_none().gap_0p5();
        if changed {
            modes = modes.child(mode_button("mode-diff", "Diff".into(), Mode::Diff, cx)).child(mode_button(
                "mode-file",
                "File".into(),
                Mode::File,
                cx,
            ));
        }
        for (index, baseline) in baselines.into_iter().take(2).enumerate() {
            let id: &'static str = if index == 0 { "mode-since-0" } else { "mode-since-1" };
            modes = modes.child(mode_button(id, baseline.label.clone().into(), Mode::Since(baseline), cx));
        }
        let layout_button =
            |id: &'static str, glyph: IconName, tip: &'static str, pick: Layout, cx: &mut Context<Self>| {
                Button::new(id)
                    .icon(icon(glyph, IconSize::Sm))
                    .ghost()
                    .small()
                    .selected(layout == pick)
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_layout(pick, cx)))
            };
        let layouts = open.has_changes.then(|| {
            h_flex()
                .flex_none()
                .gap_0p5()
                .child(layout_button("layout-unified", IconName::Rows2, "Unified", Layout::Unified, cx))
                .child(layout_button("layout-split", IconName::Columns2, "Side by side", Layout::Split, cx))
        });
        let steps = (count > 0).then(|| {
            let previous = at.map_or(count > 0, |at| at > 0);
            let next = at.map_or(count > 0, |at| at + 1 < count);
            h_flex()
                .flex_none()
                .gap_0p5()
                .child(
                    Button::new("previous-file")
                        .icon(icon(IconName::ChevronUp, IconSize::Sm))
                        .ghost()
                        .small()
                        .disabled(!previous)
                        .tooltip("Previous changed file  [")
                        .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx))),
                )
                .when_some(at, |this, at| {
                    this.child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(format!("{} of {count}", at + 1))),
                    )
                })
                .child(
                    Button::new("next-file")
                        .icon(icon(IconName::ChevronDown, IconSize::Sm))
                        .ghost()
                        .small()
                        .disabled(!next)
                        .tooltip("Next changed file  ]")
                        .on_click(cx.listener(|this, _, _, cx| this.step(1, cx))),
                )
        });
        // On top, the way back and what's open; below, how it shows and where to go next.
        let title = h_flex()
            .h(px(40.))
            .px_2()
            .gap_2()
            .child(
                Button::new("back-to-chat")
                    .icon(icon(IconName::ArrowLeft, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip("Back to the chat  Esc")
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w_full()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div().min_w_0().truncate().text_color(theme.muted_foreground).child(SharedString::from(dir)),
                    ),
            )
            .when_some(progress, |this, (reviewed, total)| {
                this.child(
                    div()
                        .flex_none()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(format!("{reviewed} of {total} reviewed"))),
                )
            })
            .children(pill);
        let review_controls = in_review.map(|_| {
            let path = open.path.clone();
            let tooltip = marked.as_ref().map_or_else(
                || "Mark this version reviewed".to_owned(),
                |mark| match &mark.by {
                    Some(by) => format!("Reviewed by {by}, {}", relative_time(crate::clock::now(), mark.at)),
                    None => format!("Reviewed {}", relative_time(crate::clock::now(), mark.at)),
                },
            );
            h_flex()
                .flex_none()
                .gap_1()
                .when(answerable, |this| {
                    this.child(
                        Button::new("comment-file")
                            .icon(icon(IconName::MessageSquarePlus, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Comment on the file")
                            .on_click(cx.listener(|this, _, window, cx| this.pick(Place::FILE, window, cx))),
                    )
                })
                .child(
                    Button::new("reviewed")
                        .icon(icon(
                            if marked.is_some() { IconName::CircleCheck } else { IconName::Circle },
                            IconSize::Sm,
                        ))
                        .label(if marked.is_some() { "Reviewed" } else { "Mark reviewed" })
                        .ghost()
                        .small()
                        .selected(marked.is_some())
                        .tooltip(tooltip)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_reviewed(&path, cx))),
                )
        });
        let show_modes = changed || open.mode != Mode::File;
        let toolbar = (show_modes || layouts.is_some() || steps.is_some() || review_controls.is_some()).then(|| {
            h_flex()
                .h(px(36.))
                .px_2()
                .gap_2()
                .when(show_modes, |this| this.child(modes))
                .children(layouts)
                .child(div().flex_1())
                .children(steps)
                .children(review_controls)
        });
        let header = v_flex().flex_none().pb_1().border_b_1().border_color(theme.border).child(title).children(toolbar);

        let line = open.line;
        let place = open.place;
        let view = cx.entity();
        let clickable = answerable && in_review.is_some();
        let (list, split) = match layout {
            Layout::Unified => {
                let (rows, mode) = (open.rows.clone(), open.mode.clone());
                // A file without changes has only its lines' numbers now.
                let old_numbers = open.has_changes || open.mode != Mode::File;
                let list = uniform_list("file-lines", rows.len(), move |range, _, cx| {
                    range
                        .map(|index| {
                            let row = &rows[index];
                            let at = row.place(&mode);
                            let marks = RowMarks {
                                highlight: line,
                                commented: at.is_some_and(|at| commented.contains(&at)),
                                picked: at.is_some() && at == place,
                            };
                            let element = render_row(row, &marks, old_numbers, index, cx);
                            clickable_line(element, at.filter(|_| clickable), ("line", index), &view, cx)
                        })
                        .collect()
                });
                (list, None)
            }
            Layout::Split => {
                let split = Split::diff(self.view_width, window, cx);
                let old_width = split.width;
                let rows = open.split.clone();
                let list = uniform_list("file-pairs", rows.len(), move |range, _, cx| {
                    range
                        .map(|index| match &rows[index] {
                            SplitRow::Hunk(header) => {
                                render_row(&Row::Hunk(header.clone()), &RowMarks::NONE, true, index, cx)
                            }
                            SplitRow::Note(note) => render_row(&Row::Note(note), &RowMarks::NONE, true, index, cx),
                            SplitRow::Pair(old, new) => {
                                let side = |half: Option<&Half>, id: &'static str| {
                                    let at = half.and_then(|half| half.place);
                                    let marks = RowMarks {
                                        highlight: line,
                                        commented: at.is_some_and(|at| commented.contains(&at)),
                                        picked: at.is_some() && at == place,
                                    };
                                    let element = render_half(half, &marks, (id, index), cx);
                                    clickable_line(element, at.filter(|_| clickable), (id, index), &view, cx)
                                };
                                h_flex()
                                    .w_full()
                                    .h(px(ROW_HEIGHT))
                                    .child(
                                        div()
                                            .w(old_width)
                                            .flex_none()
                                            .h_full()
                                            .overflow_hidden()
                                            .child(side(old.as_ref(), "old-line")),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h_full()
                                            .overflow_hidden()
                                            .border_l_1()
                                            .border_color(cx.theme().border)
                                            .child(side(new.as_ref(), "new-line")),
                                    )
                                    .into_any_element()
                            }
                        })
                        .collect()
                });
                (list, Some(split))
            }
        };
        let list = list.track_scroll(&self.scroll).size_full();
        // The available width controls the automatic layout and the two column limits.
        let entity = cx.entity().downgrade();
        let previous_width = self.view_width;
        let measure = canvas(
            move |bounds, window, cx| {
                let width = bounds.size.width;
                if width != previous_width {
                    window.defer(cx, move |_, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            this.view_width = width;
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        let dock = place.filter(|_| answerable).map(|place| self.render_comment_box(open, place, &comments, cx));
        v_flex()
            .id("file-view")
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers != gpui::Modifiers::default()
                    || window.has_focused_input(cx)
                    || window.has_active_dialog(cx)
                {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" => this.close(cx),
                    "[" => this.step(-1, cx),
                    "]" => this.step(1, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .text(Text::Sm, cx)
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .font_family(theme.mono_font_family.clone())
                    .child(measure)
                    .child(list)
                    .when_some(split, |body, split| body.child(split.handle(window, cx, None))),
            )
            .children(dock.map(|dock| div().flex_none().p_2().border_t_1().border_color(theme.border).child(dock)))
            .into_any_element()
    }

    /// The comments on the picked line (or file), and the box to add one.
    fn render_comment_box(
        &self,
        open: &OpenFile,
        place: Place,
        comments: &[LineComment],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let here: Vec<&LineComment> = comments.iter().filter(|comment| Place::of(comment) == place).collect();
        let label = if place.line.is_none() { open.path.clone() } else { place.label() };
        v_flex()
            .gap_1p5()
            .p_2()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(label)),
                    )
                    .child(
                        Button::new("close-comment")
                            .icon(icon(IconName::X, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Close")
                            .on_click(cx.listener(move |this, _, window, cx| this.pick(place, window, cx))),
                    ),
            )
            .children(here.into_iter().enumerate().map(|(index, comment)| {
                let removable = comment.clone();
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(div().flex_1().min_w_0().child(SharedString::from(comment.text.clone())))
                    .child(
                        Button::new(("remove-line-comment", index))
                            .icon(icon(IconName::X, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip(if comment.from.is_some() { "Resolve" } else { "Remove" })
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_comment(&removable, cx))),
                    )
            }))
            .children(self.comment_input.as_ref().map(|input| {
                h_flex().gap_2().child(div().flex_1().child(Input::new(input))).child(
                    Button::new("add-comment")
                        .label("Comment")
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| this.add_comment(window, cx))),
                )
            }))
            .into_any_element()
    }
}

impl Render for FilesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        if self.review.is_some() {
            self.ensure_inputs(window, cx);
        }
        let count = self.folder.read(cx).changes.files.len();
        let badge = (count > 0).then(|| {
            div()
                .px_1p5()
                .rounded_full()
                .bg(theme.primary.opacity(0.2))
                .text_color(theme.primary)
                .text(Text::Xs, cx)
                .child(SharedString::from(count.to_string()))
        });
        let tabs = h_flex()
            .gap_1()
            .child(
                Button::new("tab-changes")
                    .ghost()
                    .small()
                    .selected(self.tab == Tab::Changes)
                    .tooltip("Changes")
                    .child(h_flex().gap_1().child(icon(IconName::GitCompareArrows, IconSize::Md)).children(badge))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = Tab::Changes;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("tab-files")
                    .ghost()
                    .small()
                    .selected(self.tab == Tab::Files)
                    .tooltip("Files")
                    .child(icon(IconName::FolderTree, IconSize::Md))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = Tab::Files;
                        cx.notify();
                    })),
            )
            .when(self.review.is_some(), |this| {
                this.child(
                    Button::new("tab-review")
                        .ghost()
                        .small()
                        .selected(self.tab == Tab::Review)
                        .tooltip("Review")
                        .child(icon(IconName::Eye, IconSize::Md))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tab = Tab::Review;
                            cx.notify();
                        })),
                )
            });
        let content = match (self.tab, self.review) {
            (Tab::Review, Some(id)) => self.render_review(id, cx),
            (Tab::Files, _) => self.render_files(cx).into_any_element(),
            _ => self.render_changes(cx).into_any_element(),
        };
        v_flex()
            .size_full()
            .p_2()
            .gap_2()
            .text(Text::Sm, cx)
            .bg(theme.sidebar)
            .border_l_1()
            .border_color(theme.sidebar_border)
            .child(tabs)
            .child(div().flex_1().min_h_0().child(content))
    }
}

/// How a row of the file view stands out.
struct RowMarks {
    /// The line the view was opened at.
    highlight: Option<u32>,
    /// The row has comments.
    commented: bool,
    /// The row is where the comment being written goes.
    picked: bool,
}

impl RowMarks {
    const NONE: Self = Self { highlight: None, commented: false, picked: false };
}

/// A line of the file view, which picks where a comment goes when clicked, if it can.
fn clickable_line(
    element: AnyElement,
    at: Option<Place>,
    id: (&'static str, usize),
    view: &Entity<FilesPanel>,
    cx: &App,
) -> AnyElement {
    match at {
        Some(at) => {
            let view = view.clone();
            div()
                .id(id)
                .w_full()
                .cursor_pointer()
                .hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                .on_click(move |event, window, cx| {
                    if let gpui::ClickEvent::Mouse(event) = event {
                        let moved = event.up.position - event.down.position;
                        if moved.x.abs() > px(3.) || moved.y.abs() > px(3.) || event.down.click_count > 1 {
                            return;
                        }
                    }
                    view.update(cx, |this, cx| this.pick(at, window, cx));
                })
                .child(element)
                .into_any_element()
        }
        None => element,
    }
}

/// One side of a side-by-side row: blank where that side has no line.
fn render_half(half: Option<&Half>, marks: &RowMarks, id: (&'static str, usize), cx: &App) -> AnyElement {
    let theme = cx.theme();
    let Some(half) = half else {
        return div().size_full().bg(theme.muted.opacity(0.4)).into_any_element();
    };
    let (sign, background): (&str, Option<Hsla>) = match half.kind {
        LineKind::Added => ("+", Some(theme.success.opacity(0.14))),
        LineKind::Removed => ("-", Some(theme.danger.opacity(0.14))),
        LineKind::Context => (" ", None),
    };
    let highlighted = marks.highlight.is_some() && half.new == marks.highlight;
    h_flex()
        .w_full()
        .h(px(ROW_HEIGHT))
        .when_some(background, gpui::Styled::bg)
        .when(highlighted, |this| this.bg(theme.primary.opacity(0.18)))
        .when(marks.picked, |this| this.bg(theme.primary.opacity(0.28)))
        .child(div().w(px(18.)).flex_none().flex().justify_center().when(marks.commented, |this| {
            this.child(icon(IconName::MessageSquare, IconSize::Sm).text_color(theme.primary))
        }))
        .child(
            div()
                .w(px(40.))
                .flex_none()
                .text_right()
                .pr_2()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(half.number.map_or_default(|n| n.to_string()))),
        )
        .child(div().w(px(14.)).flex_none().text_color(theme.muted_foreground).child(sign))
        .child(div().whitespace_nowrap().child(SelectableText::new(id, half.text.replace('\t', "    "))))
        .into_any_element()
}

/// A row of the unified view; `old_numbers` shows the lines' numbers before beside those now.
fn render_row(row: &Row, marks: &RowMarks, old_numbers: bool, index: usize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let number = |n: Option<u32>| {
        div()
            .w(px(40.))
            .flex_none()
            .text_right()
            .pr_2()
            .text_color(theme.muted_foreground)
            .child(SharedString::from(n.map_or_default(|n| n.to_string())))
    };
    match row {
        Row::Hunk(header) => h_flex()
            .h(px(ROW_HEIGHT))
            .px_2()
            .bg(theme.muted)
            .text_color(theme.muted_foreground)
            .child(div().truncate().child(SharedString::from(header.clone())))
            .into_any_element(),
        Row::Note(note) => div().p_3().text_color(theme.muted_foreground).child(*note).into_any_element(),
        Row::Line { kind, old, new, text } => {
            let (sign, background): (&str, Option<Hsla>) = match kind {
                LineKind::Added => ("+", Some(theme.success.opacity(0.14))),
                LineKind::Removed => ("-", Some(theme.danger.opacity(0.14))),
                LineKind::Context => (" ", None),
            };
            let highlighted = marks.highlight.is_some() && *new == marks.highlight;
            h_flex()
                .w_full()
                .h(px(ROW_HEIGHT))
                .when_some(background, gpui::Styled::bg)
                .when(highlighted, |this| this.bg(theme.primary.opacity(0.18)))
                .when(marks.picked, |this| this.bg(theme.primary.opacity(0.28)))
                .child(div().w(px(18.)).flex_none().flex().justify_center().when(marks.commented, |this| {
                    this.child(icon(IconName::MessageSquare, IconSize::Sm).text_color(theme.primary))
                }))
                .when(old_numbers, |this| this.child(number(*old)))
                .child(number(*new))
                .child(div().w(px(14.)).flex_none().text_color(theme.muted_foreground).child(sign))
                .child(
                    div()
                        .whitespace_nowrap()
                        .child(SelectableText::new(("file-text", index), text.replace('\t', "    "))),
                )
                .into_any_element()
        }
    }
}

/// A changed file as diff rows.
fn diff_rows(diff: &ar_repo::diff::FileDiff) -> Vec<Row> {
    if diff.is_binary {
        return vec![Row::Note("Binary file")];
    }
    let mut rows = Vec::new();
    for hunk in &diff.hunks {
        rows.push(Row::Hunk(hunk.header.clone()));
        rows.extend(hunk.lines.iter().map(|line| Row::Line {
            kind: line.kind,
            old: line.old_no,
            new: line.new_no,
            text: line.text.clone(),
        }));
    }
    if rows.is_empty() {
        rows.push(Row::Note("No changes to the contents"));
    }
    rows
}

/// A file as rows: every line, with its changes in place when it changed.
fn whole_rows(folder: &Path, path: &str, diff: Option<&ar_repo::diff::FileDiff>) -> Vec<Row> {
    match (files::read(folder, path), diff) {
        (_, Some(diff)) if diff.is_binary => vec![Row::Note("Binary file")],
        (Ok(Contents::Text(text)), Some(diff)) => {
            let lines: Vec<&str> = text.lines().collect();
            lines_rows(diff.whole_file(&lines))
        }
        (Ok(Contents::Missing), Some(diff)) if diff.is_deleted => lines_rows(diff.whole_file::<&str>(&[])),
        (Ok(Contents::Text(text)), None) => (1..)
            .zip(text.lines())
            .map(|(number, line)| Row::Line {
                kind: LineKind::Context,
                old: None,
                new: Some(number),
                text: line.to_owned(),
            })
            .collect(),
        (Ok(Contents::Binary), _) => vec![Row::Note("Binary file")],
        (Ok(Contents::TooLarge), _) => vec![Row::Note("Too large to show")],
        _ => vec![Row::Note("Not in the workspace")],
    }
}

fn lines_rows(lines: Vec<DiffLine>) -> Vec<Row> {
    if lines.is_empty() {
        return vec![Row::Note("Empty file")];
    }
    lines
        .into_iter()
        .map(|line| Row::Line { kind: line.kind, old: line.old_no, new: line.new_no, text: line.text })
        .collect()
}

/// The last `count` lines of `text`.
fn tail(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// A titled part of the review.
fn section(title: &'static str, cx: &App) -> gpui::Div {
    v_flex().gap_1().child(
        div()
            .px_2()
            .text(Text::Xs, cx)
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().muted_foreground)
            .child(title),
    )
}

/// A small label in `color`.
fn badge(label: &'static str, color: Hsla, cx: &App) -> impl IntoElement {
    div()
        .flex_none()
        .px_1p5()
        .rounded_md()
        .border_1()
        .border_color(color.opacity(0.5))
        .text_color(color)
        .text(Text::Xs, cx)
        .child(label)
}

fn split_path(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((dir, name)) => (dir.to_owned(), name.to_owned()),
        None => (String::new(), path.to_owned()),
    }
}

fn kind_color(kind: ChangeKind, cx: &App) -> Hsla {
    let theme = cx.theme();
    match kind {
        ChangeKind::Added => theme.success,
        ChangeKind::Modified => theme.warning,
        ChangeKind::Deleted => theme.danger,
        ChangeKind::Renamed => theme.info,
    }
}

/// The letter of a change, in its color.
fn kind_badge(kind: ChangeKind, cx: &App) -> impl IntoElement {
    div()
        .w(px(16.))
        .flex_none()
        .text_center()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(kind_color(kind, cx))
        .child(kind.letter())
}

fn line_counts(additions: u32, deletions: u32, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .gap_1()
        .text(Text::Xs, cx)
        .when(additions > 0, |this| this.child(div().text_color(theme.success).child(format!("+{additions}"))))
        .when(deletions > 0, |this| this.child(div().text_color(theme.danger).child(format!("-{deletions}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_by_side_puts_removed_lines_beside_the_added_ones() {
        let line = |kind, old, new, text: &str| Row::Line { kind, old, new, text: text.into() };
        let rows = [
            Row::Hunk("@@ -1,3 +1,3 @@".into()),
            line(LineKind::Context, Some(1), Some(1), "a"),
            line(LineKind::Removed, Some(2), None, "b"),
            line(LineKind::Added, None, Some(2), "B"),
            line(LineKind::Added, None, Some(3), "C"),
        ];
        let split = split_rows(&rows, &Mode::Diff);
        assert_eq!(split.len(), 4);
        assert!(matches!(&split[0], SplitRow::Hunk(_)));
        let SplitRow::Pair(Some(old), Some(new)) = &split[2] else { panic!("{:?}", split[2]) };
        assert_eq!((old.text.as_str(), old.number, new.text.as_str(), new.number), ("b", Some(2), "B", Some(2)));
        // A removed line takes comments by its number before; an added one by its number now.
        assert_eq!(old.place, Some(Place { line: Some(2), old_side: true }));
        assert_eq!(new.place, Some(Place { line: Some(2), old_side: false }));
        assert!(matches!(&split[3], SplitRow::Pair(None, Some(new)) if new.text == "C"));
        assert_eq!(split[3].line(), Some(3));
    }

    #[test]
    fn splits_paths_into_folder_and_name() {
        assert_eq!(split_path("src/ui/chat.rs"), ("src/ui".into(), "chat.rs".into()));
        assert_eq!(split_path("README.md"), (String::new(), "README.md".into()));
    }
}
