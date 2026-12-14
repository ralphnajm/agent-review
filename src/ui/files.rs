//! A thread's file viewer: beside the chat, what changed in the thread's
//! workspace and its files; in the chat's place, the file opened from them,
//! as its diff (unified or side by side) or its whole contents with the
//! changes in place. Reviews have their own screen (`ui::review`).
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
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, UniformListScrollHandle, WeakEntity, Window,
    canvas, div, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_base::SelectableText;
use gpui_component::button::{Button, ButtonVariants as _};

use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use crate::data::Live;

use crate::ui::empty::empty_state;
use crate::ui::icons::{IconName, icon};
use crate::ui::resize_handle::Split;
use crate::ui::syntax;

use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::{Actor, Entity as _};
use ar_repo::changes::ChangeKind;
use ar_repo::diff::{DiffLine, LineKind};
use ar_repo::files::{self, Changes, Contents, Entry, WorkspaceInfo};
use ar_repo::git::Repo;
use ar_repo::watcher::{self, WatchHandle};
use ar_store::git_data::{self, GitAction, GitState};
use ar_syntax::Language;
use ar_syntax::rows::{self as syntax_row, RowHighlights, cached_rows, highlight_rows};

/// The workspace folders made so far, by path. A repo's own folder is kept
/// while the repo is open; any other (a thread's worktree, a chat's own
/// folder) lives only while something shows or uses it (a thread, a file
/// panel, a review), and its watch goes with it.
#[derive(Default)]
pub struct Folders {
    by_path: HashMap<PathBuf, HeldFolder>,
}

struct HeldFolder {
    folder: WeakEntity<Folder>,
    /// Set for a repo's own folder.
    kept: Option<Entity<Folder>>,
}

impl Folders {
    /// The folder `path`, while something has it.
    pub fn get(&self, path: &Path) -> Option<Entity<Folder>> {
        self.by_path.get(path)?.folder.upgrade()
    }

    /// The folder `path`, made when first needed or again once let go; with
    /// `keep`, kept until [`Self::release`].
    pub fn folder(&mut self, path: &Path, keep: bool, cx: &mut App) -> Entity<Folder> {
        self.by_path.retain(|_, held| held.kept.is_some() || held.folder.upgrade().is_some());
        let folder = self.get(path).unwrap_or_else(|| cx.new(|cx| Folder::new(path, cx)));
        let held = self
            .by_path
            .entry(path.to_path_buf())
            .or_insert_with(|| HeldFolder { folder: folder.downgrade(), kept: None });
        held.folder = folder.downgrade();
        if keep {
            held.kept = Some(folder.clone());
        }
        folder
    }

    /// No longer keeps the folder `path`: it goes once nothing uses it.
    pub fn release(&mut self, path: &Path) {
        if let Some(held) = self.by_path.get_mut(path) {
            held.kept = None;
        }
    }
}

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
    listings: HashMap<String, Listing>,
    /// Watches the repository's files, once its git folder is known.
    watch: Option<WatchHandle>,
    _changes_task: Option<Task<()>>,
    /// Hears the watcher, from its own thread.
    changed: async_channel::Sender<()>,
    _git: Entity<Live<Option<GitState>>>,
    /// A plain folder, never read as a repository: a chat's with no repo,
    /// even where a repository holds the app's data.
    plain: bool,
}

#[derive(Default)]
struct Listing {
    entries: Option<Arc<[Entry]>>,
    stale: bool,
    task: Option<Task<()>>,
}

struct ListingReady;

impl gpui::EventEmitter<ListingReady> for Folder {}

impl Folder {
    pub fn new(folder: &Path, cx: &mut Context<Self>) -> Self {
        let plain = folder.starts_with(ar_store::settings::no_repo_dir());
        let id = folder.to_path_buf();
        let git = Live::new(&[GitState::KIND], move |read| git_data::state(read, &id), cx);
        cx.observe(&git, |this: &mut Self, git, cx| {
            if this.plain {
                return;
            }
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
        let known = git.read(cx).get().clone().filter(|_| !plain);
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
            listings: HashMap::new(),
            watch: None,
            _changes_task: Some(task),
            changed,
            _git: git,
            plain,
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
            // The shared refs too, in the main checkout as in a linked worktree: a
            // branch moved anywhere (a commit in another worktree, a fetch) is read
            // again, and the reviews on it with it.
            let common_dir = state.info.worktree_of.as_ref().map_or_else(|| git_dir.clone(), |main| main.join(".git"));
            let repo = Repo { root, git_dir, scope: None };
            self.watch = Some(watcher::watch(repo, Some(common_dir), move || {
                let _ = sender.try_send(());
            }));
        }
        self.info = state.info;
        self.changes = state.changes;
        self.removal = state.removal;
        self.files_changed(cx);
    }

    /// Asks for the branch and the changes to be read again (by the git
    /// connector, in the background); they come through the live query.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.plain {
            // No watcher: its files are listed again once asked for.
            self.files_changed(cx);
            return;
        }
        crate::data::apply(Actor::App, GitAction::Ask { folder: self.info.folder.clone() }, cx);
    }

    fn files_changed(&mut self, cx: &mut Context<Self>) {
        self.index_stale = true;
        for listing in self.listings.values_mut() {
            listing.stale = true;
        }
        cx.notify();
    }

    /// Returns the last listing and queues a read when first shown or stale.
    fn entries(&mut self, relative: &str, cx: &mut Context<Self>) -> Option<Arc<[Entry]>> {
        let listing = self.listings.entry(relative.to_owned()).or_default();
        if (listing.entries.is_none() || listing.stale) && listing.task.is_none() {
            listing.stale = false;
            let (folder, git) = (self.info.folder.clone(), !self.plain);
            let path = relative.to_owned();
            let read = path.clone();
            let work = cx.background_spawn(async move { files::list_of(&folder, &read, git).unwrap_or_default() });
            listing.task = Some(cx.spawn(async move |this, cx| {
                let entries = work.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(listing) = this.listings.get_mut(&path) {
                        listing.entries = Some(entries.into());
                        listing.task = None;
                        cx.emit(ListingReady);
                    }
                });
            }));
        }
        listing.entries.clone()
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
            let (folder, git) = (self.info.folder.clone(), !self.plain);
            let work = cx.background_spawn(async move { files::index_of(&folder, git) });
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
}

/// How an open file shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// Its changes only.
    Diff,
    /// The whole file, its changes in place.
    File,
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
    /// The row of the unified view it is, for its highlights.
    row: usize,
    kind: LineKind,
    /// Its number on its side.
    number: Option<u32>,
    /// Its number in the file now, if it's still there.
    new: Option<u32>,
    text: String,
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
fn split_rows(rows: &[Row]) -> Vec<SplitRow> {
    fn flush(run: &mut Vec<DiffLine>, at: &mut Vec<usize>, out: &mut Vec<SplitRow>) {
        for (old, new) in ar_repo::split::pairs(run) {
            let half = |index: Option<usize>, left: bool| {
                index.map(|index| {
                    let line = &run[index];
                    Half {
                        row: at[index],
                        kind: line.kind,
                        number: if left { line.old_no.or(line.new_no) } else { line.new_no },
                        new: line.new_no,
                        text: line.text.clone(),
                    }
                })
            };
            out.push(SplitRow::Pair(half(old, true), half(new, false)));
        }
        run.clear();
        at.clear();
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut run = Vec::new();
    let mut at = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        match row {
            Row::Line { kind, old, new, text } => {
                run.push(DiffLine { kind: *kind, old_no: *old, new_no: *new, text: text.clone() });
                at.push(index);
            }
            Row::Hunk(header) => {
                flush(&mut run, &mut at, &mut out);
                out.push(SplitRow::Hunk(header.clone()));
            }
            Row::Note(note) => {
                flush(&mut run, &mut at, &mut out);
                out.push(SplitRow::Note(note));
            }
        }
    }
    flush(&mut run, &mut at, &mut out);
    out
}

struct OpenFile {
    path: String,
    mode: Mode,
    /// The way the user asked to see it, if they picked one; else the diff when there is one.
    requested: Option<Mode>,
    rows: Arc<Vec<Row>>,
    /// The rows' syntax highlights, once ready.
    highlights: Option<Arc<RowHighlights>>,
    /// The same rows side by side.
    split: Rc<Vec<SplitRow>>,
    /// Whether any row is added or removed, so that a side-by-side layout means something.
    has_changes: bool,
    /// The line to bring into view once shown.
    line: Option<u32>,
}

/// What a [`FilesPanel`] tells whoever shows it.
pub enum FileEvent {
    /// The user opened the file at this path, from the panel's lists.
    Opened(String),
    /// The user went back from the open file, which is closed.
    Back,
}

impl gpui::EventEmitter<FileEvent> for FilesPanel {}

/// A thread's file viewer, or a repo's in Repos.
pub struct FilesPanel {
    folder: Entity<Folder>,
    /// The repo the thread belongs to, which commit authors are looked up in.
    repo: PathBuf,
    tab: Tab,
    expanded: BTreeSet<String>,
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
    subscriptions: [Subscription; 2],
    /// The commits whose authors were asked for last.
    authors_of: Vec<String>,
    /// Highlighting the open file, off the UI thread.
    highlighting: Option<Task<()>>,
    /// Where the open file's way back leads, as its tooltip says.
    back: &'static str,
}

impl FilesPanel {
    pub fn new(folder: Entity<Folder>, repo: PathBuf, cx: &mut Context<Self>) -> Self {
        let subscriptions = Self::follow(&folder, cx);
        let mut this = Self {
            folder,
            repo,
            tab: Tab::Changes,
            expanded: BTreeSet::new(),
            open: None,
            scroll: UniformListScrollHandle::new(),
            scroll_to: None,
            layout: None,
            view_width: Pixels::ZERO,
            focus: cx.focus_handle(),
            want_focus: false,
            subscriptions,
            authors_of: Vec::new(),
            highlighting: None,
            back: "Back to the chat  Esc",
        };
        this.look_up_authors(cx);
        this
    }

    fn follow(folder: &Entity<Folder>, cx: &mut Context<Self>) -> [Subscription; 2] {
        [
            cx.observe(folder, |this, _, cx| {
                this.look_up_authors(cx);
                if let Some(open) = &this.open {
                    let (path, line) = (open.path.clone(), open.line);
                    let requested = open.requested.clone();
                    this.show(path, requested, line, cx);
                }
                cx.notify();
            }),
            cx.subscribe(folder, |_, _, _: &ListingReady, cx| cx.notify()),
        ]
    }

    /// Shows the files of `folder` instead, as when the thread moves to a worktree.
    pub fn set_folder(&mut self, folder: Entity<Folder>, cx: &mut Context<Self>) {
        self.subscriptions = Self::follow(&folder, cx);
        self.folder = folder;
        self.expanded.clear();
        self.open = None;
        cx.notify();
    }

    /// Says where the open file's way back leads, as its tooltip.
    pub fn set_back(&mut self, tooltip: &'static str) {
        self.back = tooltip;
    }

    /// The folders open in the tree, by their paths.
    pub fn expanded(&self) -> &BTreeSet<String> {
        &self.expanded
    }

    /// Opens the folders `paths` in the tree.
    pub fn expand(&mut self, paths: impl IntoIterator<Item = String>, cx: &mut Context<Self>) {
        self.expanded.extend(paths);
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
                Some(Mode::File) => "file",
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

    fn pick_file(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let absolute = self.folder.read(cx).path().join(path);
        if super::attachments::is_image(&absolute) && absolute.is_file() {
            super::lightbox::open_file(&absolute, &[], window, cx);
        } else {
            self.reveal(path.to_owned(), None, cx);
            cx.emit(FileEvent::Opened(path.to_owned()));
        }
    }

    fn show(&mut self, path: String, requested: Option<Mode>, line: Option<u32>, cx: &mut Context<Self>) {
        let folder = self.folder.read(cx);
        let diff = folder.changes.diff(&path);
        let mode = match &requested {
            Some(Mode::File) => Mode::File,
            _ if diff.is_some() => Mode::Diff,
            _ => Mode::File,
        };
        let rows = match &mode {
            Mode::Diff => diff.map_or_else(|| whole_rows(folder.path(), &path, None), diff_rows),
            Mode::File => whole_rows(folder.path(), &path, diff),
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
        let split = Rc::new(split_rows(&rows));
        let rows = Arc::new(rows);
        // Highlighted at once when this version was before, else off the UI thread.
        let language = syntax_language(&path, &rows);
        let highlights = language.and_then(|language| cached_rows(language, &syntax_rows(&rows)).map(Arc::new));
        self.highlighting = None;
        if let (Some(language), None) = (language, &highlights) {
            let shown = rows.clone();
            let work = cx.background_spawn(async move { highlight_rows(language, &syntax_rows(&shown)) });
            let shown = rows.clone();
            self.highlighting = Some(cx.spawn(async move |this, cx| {
                let highlights = work.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(open) = this.open.as_mut().filter(|open| Arc::ptr_eq(&open.rows, &shown)) {
                        open.highlights = Some(Arc::new(highlights));
                        cx.notify();
                    }
                });
            }));
        }
        self.open = Some(OpenFile { path, mode, requested, rows, highlights, split, has_changes, line });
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

    /// The tree's visible rows, with a placeholder wherever a listing is pending.
    fn tree(&self, relative: &str, depth: usize, rows: &mut Vec<(usize, Option<Entry>)>, cx: &mut App) {
        if let Some(entries) = self.folder.update(cx, |folder, cx| folder.entries(relative, cx)) {
            for entry in &*entries {
                rows.push((depth, Some(entry.clone())));
                if entry.is_dir && self.expanded.contains(&entry.path) {
                    self.tree(&entry.path, depth + 1, rows, cx);
                }
            }
        } else {
            rows.push((depth, None));
        }
    }

    /// The open file's path.
    pub fn open_path(&self) -> Option<&str> {
        self.open.as_ref().map(|open| open.path.as_str())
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
        let action = ar_profiles::data::ProfileAction::Ask { repo: self.repo.clone(), ask };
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
        let base = "Uncommitted";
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
                .on_click(cx.listener(move |this, _, window, cx| this.pick_file(&path, window, cx)))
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
        let rows = self.render_tree(0, true, cx);
        if rows.is_empty() {
            let hint = "The workspace folder has no files yet.";
            return empty_state(IconName::FolderTree, "No files", hint, None, cx).into_any_element();
        }
        v_flex().id("tree").size_full().overflow_y_scroll().children(rows).into_any_element()
    }

    /// The rows of the file tree, its open folders' entries under them,
    /// indented from `depth`: a folder's row opens or closes it, a file's
    /// opens it. `mark_open` marks the open file's row. Folders are read
    /// when first shown, without what git ignores.
    pub fn render_tree(&mut self, depth: usize, mark_open: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let mut rows = Vec::new();
        self.tree("", depth, &mut rows, cx);
        let changes = self.folder.read(cx).changes.clone();
        let open = self.open_path().filter(|_| mark_open).map(str::to_owned);
        let items = rows.into_iter().enumerate().map(|(index, (depth, entry))| {
            #[allow(clippy::cast_precision_loss)]
            let indent = px(8. + depth as f32 * 14.);
            let Some(entry) = entry else {
                return h_flex()
                    .id(("loading-folder", index))
                    .role(gpui::Role::Status)
                    .aria_label("Loading…")
                    .pl(indent)
                    .h_7()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child("Loading…")
                    .into_any_element();
            };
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
            h_flex()
                .id(("file", index))
                .role(gpui::Role::TreeItem)
                .aria_label(SharedString::from(entry.name.clone()))
                .pl(indent)
                .pr_2()
                .h_7()
                .gap_1p5()
                .rounded_md()
                .cursor_pointer()
                .hover(|style| style.bg(theme.accent))
                .when(!entry.is_dir && open.as_deref() == Some(entry.path.as_str()), |row| row.bg(theme.sidebar_accent))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if entry.is_dir {
                        this.toggle_dir(path.clone(), cx);
                    } else {
                        this.pick_file(&path, window, cx);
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
                .into_any_element()
        });
        items.collect()
    }

    /// The open file, in the chat's place: a header with the way back, the
    /// file's place among the changes, and how it shows; its
    /// lines; and the comment box while one is being written. `pill` tells
    /// what happens in the chat meanwhile. `None` with no file open.
    pub fn render_file(
        &mut self,
        pill: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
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
        let changed = self.folder.read(cx).changes.diff(&open.path).is_some();
        let (at, count) = self.changed_position(Some(&open.path), cx);
        let (dir, name) = split_path(&open.path);
        let layout = self.layout_of(open);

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
                    .tooltip(self.back)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close(cx);
                        cx.emit(FileEvent::Back);
                    })),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1p5()
                    .child(
                        div()
                            .id("open-file-name")
                            .role(gpui::Role::Heading)
                            .aria_label(SharedString::from(open.path.clone()))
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
            .children(pill);
        let show_modes = changed || open.mode != Mode::File;
        let toolbar = (show_modes || layouts.is_some() || steps.is_some()).then(|| {
            h_flex()
                .h(px(36.))
                .px_2()
                .gap_2()
                .when(show_modes, |this| this.child(modes))
                .children(layouts)
                .child(div().flex_1())
                .children(steps)
        });
        let absolute = self.folder.read(cx).path().join(&open.path);
        let title = title.when(super::attachments::is_image(&absolute) && absolute.is_file(), |title| {
            title.child(
                Button::new("preview-file-image")
                    .icon(icon(IconName::Image, IconSize::Sm))
                    .label("Preview image")
                    .ghost()
                    .small()
                    .on_click(move |_, window, cx| super::lightbox::open_file(&absolute, &[], window, cx)),
            )
        });
        let header = v_flex().flex_none().pb_1().border_b_1().border_color(theme.border).child(title).children(toolbar);

        let line = open.line;
        let (list, split) = match layout {
            Layout::Unified => {
                let rows = open.rows.clone();
                let highlights = open.highlights.clone();
                // A file without changes has only its lines' numbers now.
                let old_numbers = open.has_changes || open.mode != Mode::File;
                let list = uniform_list("file-lines", rows.len(), move |range, _, cx| {
                    let started = std::time::Instant::now();
                    let shown = range
                        .map(|index| render_row(&rows[index], highlights.as_deref(), line, old_numbers, index, cx))
                        .collect();
                    log_timing(started, highlights.is_some());
                    shown
                });
                (list, None)
            }
            Layout::Split => {
                let split = Split::diff(self.view_width, window, cx);
                let old_width = split.width;
                let rows = open.split.clone();
                let highlights = open.highlights.clone();
                let list = uniform_list("file-pairs", rows.len(), move |range, _, cx| {
                    range
                        .map(|index| match &rows[index] {
                            SplitRow::Hunk(header) => {
                                render_row(&Row::Hunk(header.clone()), None, None, true, index, cx)
                            }
                            SplitRow::Note(note) => render_row(&Row::Note(note), None, None, true, index, cx),
                            SplitRow::Pair(old, new) => {
                                let side = |half: Option<&Half>, id: &'static str| {
                                    render_half(half, highlights.as_deref(), line, (id, index), cx)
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
            .into_any_element()
    }
}

impl Render for FilesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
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
            );
        // A terminal in the folder, as the right panel's way to one.
        let folder = self.folder.read(cx).info.folder.clone();
        let tabs = tabs.child(div().flex_1()).child(
            Button::new("open-terminal")
                .ghost()
                .small()
                .tooltip("Open a terminal here")
                .accessibility_label("Open a terminal here")
                .child(icon(IconName::Terminal, IconSize::Md))
                .on_click(move |_, window, cx| crate::ui::terminal::open_shell(&folder, window, cx)),
        );
        let content = match self.tab {
            Tab::Files => self.render_files(cx).into_any_element(),
            Tab::Changes => self.render_changes(cx).into_any_element(),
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

/// One side of a side-by-side row: blank where that side has no line; `highlight` is the line the view
/// was opened at.
fn render_half(
    half: Option<&Half>,
    highlights: Option<&RowHighlights>,
    highlight: Option<u32>,
    id: (&'static str, usize),
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let Some(half) = half else {
        return div().size_full().bg(theme.muted.opacity(0.4)).into_any_element();
    };
    let (sign, background): (&str, Option<Hsla>) = match half.kind {
        LineKind::Added => ("+", Some(theme.success.opacity(0.14))),
        LineKind::Removed => ("-", Some(theme.danger.opacity(0.14))),
        LineKind::Context => (" ", None),
    };
    let highlighted = highlight.is_some() && half.new == highlight;
    h_flex()
        .w_full()
        .h(px(ROW_HEIGHT))
        .when_some(background, gpui::Styled::bg)
        .when(highlighted, |this| this.bg(theme.primary.opacity(0.18)))
        .pl(px(18.))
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
        .child(div().whitespace_nowrap().child(code_line(id, &half.text, highlights, half.row, cx)))
        .into_any_element()
}

/// A row of the unified view; `old_numbers` shows the lines' numbers before beside those now, and
/// `highlight` is the line the view was opened at.
fn render_row(
    row: &Row,
    highlights: Option<&RowHighlights>,
    highlight: Option<u32>,
    old_numbers: bool,
    index: usize,
    cx: &App,
) -> AnyElement {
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
            let highlighted = highlight.is_some() && *new == highlight;
            h_flex()
                .w_full()
                .h(px(ROW_HEIGHT))
                .when_some(background, gpui::Styled::bg)
                .when(highlighted, |this| this.bg(theme.primary.opacity(0.18)))
                .pl(px(18.))
                .when(old_numbers, |this| this.child(number(*old)))
                .child(number(*new))
                .child(div().w(px(14.)).flex_none().text_color(theme.muted_foreground).child(sign))
                .child(div().whitespace_nowrap().child(code_line(("file-text", index), text, highlights, index, cx)))
                .into_any_element()
        }
    }
}

/// A test hook (debug builds): with `AR_TEST_TIMING` set, logs how long the
/// rows shown took to lay out, to measure scrolling a large file.
fn log_timing(started: std::time::Instant, highlighted: bool) {
    #[cfg(debug_assertions)]
    if std::env::var_os("AR_TEST_TIMING").is_some() {
        tracing::info!(micros = started.elapsed().as_micros(), highlighted, "file rows laid out");
    }
    #[cfg(not(debug_assertions))]
    let _ = (started, highlighted);
}

/// A line of code, selectable, with row `row`'s highlights.
fn code_line(
    id: (&'static str, usize),
    text: &str,
    highlights: Option<&RowHighlights>,
    row: usize,
    cx: &App,
) -> SelectableText {
    let (shown, styles) = syntax::line(text, syntax::row_runs(highlights, row), &cx.theme().highlight_theme);
    SelectableText::new(id, shown).highlights(styles)
}

/// The language to highlight a file's rows in: by its name, else by its first line.
fn syntax_language(path: &str, rows: &[Row]) -> Option<Language> {
    let first = rows.iter().find_map(|row| match row {
        Row::Line { new: Some(1), text, .. } => Some(text.as_str()),
        _ => None,
    });
    Language::detect(path, first.unwrap_or_default())
}

/// The rows as the highlighter sees them: each hunk's sides, apart.
fn syntax_rows(rows: &[Row]) -> Vec<syntax_row::Row<'_>> {
    rows.iter()
        .map(|row| match row {
            Row::Line { kind: LineKind::Added, text, .. } => syntax_row::Row::New(text),
            Row::Line { kind: LineKind::Removed, text, .. } => syntax_row::Row::Old(text),
            Row::Line { kind: LineKind::Context, text, .. } => syntax_row::Row::Both(text),
            Row::Hunk(_) | Row::Note(_) => syntax_row::Row::Break,
        })
        .collect()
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

pub(crate) fn split_path(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((dir, name)) => (dir.to_owned(), name.to_owned()),
        None => (String::new(), path.to_owned()),
    }
}

pub(crate) fn kind_color(kind: ChangeKind, cx: &App) -> Hsla {
    let theme = cx.theme();
    match kind {
        ChangeKind::Added => theme.success,
        ChangeKind::Modified => theme.warning,
        ChangeKind::Deleted => theme.danger,
        ChangeKind::Renamed => theme.info,
    }
}

/// The letter of a change, in its color.
pub(crate) fn kind_badge(kind: ChangeKind, cx: &App) -> impl IntoElement {
    div()
        .w(px(16.))
        .flex_none()
        .text_center()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(kind_color(kind, cx))
        .child(kind.letter())
}

pub(crate) fn line_counts(additions: u32, deletions: u32, cx: &App) -> impl IntoElement {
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
        let split = split_rows(&rows);
        assert_eq!(split.len(), 4);
        assert!(matches!(&split[0], SplitRow::Hunk(_)));
        let SplitRow::Pair(Some(old), Some(new)) = &split[2] else { panic!("{:?}", split[2]) };
        assert_eq!((old.text.as_str(), old.number, new.text.as_str(), new.number), ("b", Some(2), "B", Some(2)));
        assert!(matches!(&split[3], SplitRow::Pair(None, Some(new)) if new.text == "C"));
        assert_eq!(split[3].line(), Some(3));
    }

    #[test]
    fn splits_paths_into_folder_and_name() {
        assert_eq!(split_path("src/ui/chat.rs"), ("src/ui".into(), "chat.rs".into()));
        assert_eq!(split_path("README.md"), (String::new(), "README.md".into()));
    }

    /// Waits up to a few seconds for `done`.
    fn wait_until(done: impl Fn() -> bool) -> bool {
        let start = std::time::Instant::now();
        while !done() {
            if start.elapsed() > std::time::Duration::from_secs(5) {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    /// What git says of `repo`'s folder: where the repository is, which has the folder watch it.
    fn known(repo: &Repo) -> GitState {
        GitState {
            folder: repo.root.clone(),
            info: WorkspaceInfo {
                folder: repo.root.clone(),
                root: Some(repo.root.clone()),
                worktree_of: None,
                branch: None,
                base_branch: None,
            },
            changes: Changes::default(),
            git_dir: Some(repo.git_dir.clone()),
            branches: Vec::new(),
            removal: None,
            at: 0,
        }
    }

    #[test]
    fn an_open_review_holds_its_folder_and_watch() {
        let mut cx = gpui::TestAppContext::single();
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::data::use_hub(Arc::new(ar_data::Hub::in_memory().unwrap()), cx);
        });
        let dir = tempfile::tempdir().unwrap();
        // A thread's worktree, whose thread isn't loaded: nothing else holds its folder.
        let repo = Repo::init(dir.path()).unwrap();
        let reviews = cx.new(crate::reviews::Reviews::new);
        let window = cx.add_empty_window();
        let mut folders = Folders::default();
        let folder = window.update(|_, cx| folders.folder(&repo.root, false, cx));
        window.update(|_, cx| folder.update(cx, |folder, cx| folder.take(known(&repo), cx)));
        assert!(wait_until(|| watcher::is_followed(&repo.root)), "the folder is watched");

        // The review opens with the folder, and the one who asked for it lets go.
        let screen = window.update(|window, cx| {
            cx.new(|cx| {
                let id = ar_tasks::ReviewId(1);
                crate::ui::review::ReviewScreen::new(id, None, None, reviews, &folder, window, cx)
            })
        });
        drop(folder);
        window.update(|_, _| {});
        // The review holds it: it isn't made again on the next look, and its watch goes on.
        let held = folders.get(&repo.root).expect("the open review holds its folder");
        drop(held);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(watcher::is_followed(&repo.root), "the open review's folder is still watched");

        // Closed, it lets the folder go, and its watch with it.
        let closed = screen.downgrade();
        drop(screen);
        // Released entities are dropped as effects are flushed, at the end of an update.
        window.update(|_, _| {});
        assert!(closed.upgrade().is_none(), "the screen is gone");
        assert!(folders.get(&repo.root).is_none());
        assert!(wait_until(|| !watcher::is_followed(&repo.root)), "the closed review's folder is still watched");
    }

    #[test]
    fn a_folder_nothing_uses_goes_with_its_watch() {
        let mut cx = gpui::TestAppContext::single();
        let dir = tempfile::tempdir().unwrap();
        // A repo, kept while it's open, and a thread's worktree, used only by its thread.
        let repos = ["repo", "worktree"].map(|name| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            Repo::init(&path).unwrap()
        });
        let mut folders = Folders::default();
        let [repo, worktree] = [(&repos[0], true), (&repos[1], false)].map(|(repo, keep)| {
            let folder = cx.update(|cx| folders.folder(&repo.root, keep, cx));
            folder.update(&mut cx, |folder, cx| folder.take(known(repo), cx));
            folder
        });
        // Watched with the notifier, or by looking every few seconds when there's none.
        let watched = |repo: &Repo| watcher::is_followed(&repo.root);
        assert!(wait_until(|| repos.iter().all(watched)), "both are watched");

        // The thread closes: its worktree's folder goes, and its watch with it; the repo's stays.
        drop((repo, worktree));
        cx.update(|_| {});
        assert!(folders.get(&repos[1].root).is_none());
        assert!(wait_until(|| !watched(&repos[1])), "the worktree is still watched");
        assert!(folders.get(&repos[0].root).is_some());
        assert!(watched(&repos[0]));

        // Asked for again, it's made again.
        let again = cx.update(|cx| folders.folder(&repos[1].root, false, cx));
        assert_eq!(folders.get(&repos[1].root).map(|folder| folder.entity_id()), Some(again.entity_id()));

        // The repo removed, its folder goes too.
        folders.release(&repos[0].root);
        cx.update(|_| {});
        assert!(folders.get(&repos[0].root).is_none());
        assert!(wait_until(|| !watched(&repos[0])), "the removed repo is still watched");
    }
}
