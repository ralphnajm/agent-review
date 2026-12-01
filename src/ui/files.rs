//! The file viewer beside a chat: what changed in the thread's workspace, its
//! files, a file's diff or its whole contents with the changes in place, and
//! the review open in it, whose files take comments on any line and
//! reviewed marks.
//!
//! A [`Folder`] follows one workspace folder (shared by the threads working
//! in it) and refreshes when files change; each thread has its own
//! [`FilesPanel`], so what it shows stays with the thread.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use crate::reviews::{Baseline, Reviews, SincePrevious, text_of};
use crate::ui::empty::empty_state;
use crate::ui::icons::{IconName, icon};
use crate::ui::review::status_chip;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::changes::ChangeKind;
use ar_repo::diff::LineKind;
use ar_repo::files::{self, Changes, Contents, Entry, WorkspaceInfo};
use ar_repo::git::Repo;
use ar_repo::watcher::{self, WatchHandle};
use ar_store::threads::relative_time;
use ar_tasks::TaskId;
use ar_tasks::model::{LineComment, ReviewItem};

/// A workspace folder, its branch and what changed there, kept up to date.
pub struct Folder {
    pub info: WorkspaceInfo,
    pub changes: Changes,
    /// Whether a refresh is running, and whether another is wanted after it.
    refreshing: bool,
    again: bool,
    /// Every file and folder, for finding them by name; read when first
    /// asked for, and again after files change.
    index: Option<Arc<[Entry]>>,
    /// The files of the index, for telling whether a path names one.
    files: HashSet<String>,
    index_stale: bool,
    indexing: bool,
    _watch: Option<WatchHandle>,
    _changes_task: Option<Task<()>>,
}

impl Folder {
    pub fn new(folder: &Path, cx: &mut Context<Self>) -> Self {
        let info = WorkspaceInfo::of(folder);
        // The watcher reports from its own thread; refresh on the app's.
        let (sender, changed) = async_channel::unbounded::<()>();
        let watch = info.root.as_ref().and_then(|root| Repo::discover(root).ok()).map(|repo| {
            watcher::watch(repo, move || {
                let _ = sender.try_send(());
            })
        });
        let task = cx.spawn(async move |this, cx| {
            while changed.recv().await.is_ok() {
                if this.update(cx, Self::refresh).is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            info,
            changes: Changes::default(),
            refreshing: false,
            again: false,
            index: None,
            files: HashSet::new(),
            index_stale: false,
            indexing: false,
            _watch: watch,
            _changes_task: Some(task),
        };
        this.refresh(cx);
        this
    }

    /// Reads the branch and the changes again, in the background.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing {
            self.again = true;
            return;
        }
        self.refreshing = true;
        self.index_stale = true;
        let folder = self.info.folder.clone();
        let work = cx.background_spawn(async move {
            let info = WorkspaceInfo::of(&folder);
            let changes = files::changes(&info).unwrap_or_default();
            (info, changes)
        });
        cx.spawn(async move |this, cx| {
            let (info, changes) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.info = info;
                this.changes = changes;
                this.refreshing = false;
                cx.notify();
                if std::mem::take(&mut this.again) {
                    this.refresh(cx);
                }
            });
        })
        .detach();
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
    /// The comment being written on a line or file, and the one on the review
    /// as a whole; made once the panel is drawn, which needs the window.
    comment_input: Option<Entity<InputState>>,
    answer_input: Option<Entity<TextareaState>>,
    subscription: Subscription,
    subscriptions: Vec<Subscription>,
    /// The commits since the base branch's authors, by commit, as they resolve,
    /// and the commits they were looked up for.
    authors: HashMap<String, ar_profiles::Profile>,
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
            comment_input: None,
            answer_input: None,
            subscription,
            subscriptions: vec![observing],
            authors: HashMap::new(),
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

    /// Where the viewer is, to open it there again: its tab, and the open file and how it shows.
    pub fn place(&self) -> ar_store::ui_state::FileViewer {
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
        }
    }

    /// Opens the viewer at `place`, as [`Self::place`] gave it.
    pub fn go_to(&mut self, place: &ar_store::ui_state::FileViewer, cx: &mut Context<Self>) {
        self.tab = if place.tab == "files" { Tab::Files } else { Tab::Changes };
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
        let index = line.and_then(|line| {
            rows.iter().position(|row| match row {
                Row::Line { new, .. } => *new == Some(line),
                _ => false,
            })
        });
        if let Some(index) = index {
            self.scroll.scroll_to_item(index, ScrollStrategy::Center);
        }
        self.open = Some(OpenFile { path, mode, requested, rows: Rc::new(rows), line, place: None });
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
        // A file just marked reviewed folds away: back to the review.
        if !reviewed && self.open.as_ref().is_some_and(|open| open.path == path) {
            self.open = None;
            self.tab = Tab::Review;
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

    /// Finds who made the commits since the base branch: their GitHub
    /// pictures and names, in the background, initials until then.
    fn look_up_authors(&mut self, cx: &mut Context<Self>) {
        let commits = self.folder.read(cx).changes.commits.clone();
        let shas: Vec<String> = commits.iter().map(|commit| commit.id.clone()).collect();
        if shas == self.authors_of {
            return;
        }
        self.authors_of.clone_from(&shas);
        let Some(profiles) = crate::ui::avatar::profiles(cx) else { return };
        let authors: Vec<ar_profiles::CommitAuthor> = commits
            .iter()
            .map(|commit| ar_profiles::CommitAuthor {
                sha: commit.id.clone(),
                name: commit.author.clone(),
                email: commit.email.clone(),
            })
            .collect();
        let lookup = profiles.resolve_authors(&self.project, &authors);
        self.authors = shas.iter().cloned().zip(lookup.initial).collect();
        let updates = lookup.updates;
        cx.spawn(async move |this, cx| {
            while let Ok(resolved) = updates.recv().await {
                let shas = shas.clone();
                let current = this.update(cx, |this, cx| {
                    if this.authors_of != shas {
                        return false;
                    }
                    this.authors = shas.into_iter().zip(resolved).collect();
                    cx.notify();
                    true
                });
                if !current.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// The commits since the base branch, each with its author's face.
    fn render_commits(&self, cx: &App) -> Option<gpui::AnyElement> {
        let theme = cx.theme();
        let commits = &self.folder.read(cx).changes.commits;
        if commits.is_empty() {
            return None;
        }
        let rows = commits.iter().map(|commit| {
            let author = self.authors.get(&commit.id);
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

    fn render_changes(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let changes = self.folder.read(cx).changes.clone();
        if changes.files.is_empty() && changes.commits.is_empty() {
            let branch = self.folder.read(cx).info.branch.clone();
            let hint = "Files the agent edits in this workspace show up here.";
            return empty_state(IconName::GitCompareArrows, "No changes", hint, branch, cx).into_any_element();
        }
        let base = if changes.base == "HEAD" { "Uncommitted".to_owned() } else { format!("Since {}", changes.base) };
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

    fn render_files(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let mut rows = Vec::new();
        self.tree("", 0, &mut rows, cx);
        if rows.is_empty() {
            let hint = "The workspace folder has no files yet.";
            return empty_state(IconName::FolderTree, "No files", hint, None, cx).into_any_element();
        }
        let changes = self.folder.read(cx).changes.clone();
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
    fn render_review(&self, id: TaskId, cx: &mut Context<Self>) -> gpui::AnyElement {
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
            body = body
                .child(div().text(Text::Sm, cx).child(TextView::markdown("review-summary", request.summary.clone())));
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

    fn render_open(&self, open: &OpenFile, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let folder = self.folder.read(cx).path().to_path_buf();
        let changed = self.folder.read(cx).changes.diff(&open.path).is_some();
        let (dir, name) = split_path(&open.path);
        let rows = open.rows.clone();
        let reviews = self.reviews.read(cx);
        // In a review, its files take comments and reviewed marks.
        let in_review = self
            .review
            .filter(|id| reviews.request(*id).is_some_and(|request| request.files().contains(&open.path.as_str())));
        let answerable = self.answerable(cx).is_some();
        let marked = in_review.and_then(|_| reviews.reviewed(&self.project, &folder, &open.path)).cloned();
        let baselines = in_review.map_or_default(|id| reviews.baselines(id, &folder, &open.path));
        let comments = self.review.map_or_default(|id| reviews.comments_on(id, &open.path));
        let commented: Rc<HashSet<Place>> = Rc::new(comments.iter().map(Place::of).collect());

        let mode_button = |id: &'static str, label: SharedString, mode: Mode, cx: &mut Context<Self>| {
            let (path, selected) = (open.path.clone(), open.mode == mode);
            Button::new(id).label(label).ghost().small().selected(selected).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.show(path.clone(), Some(mode.clone()), None, cx);
                },
            ))
        };
        let mut modes = h_flex().gap_0p5();
        if changed {
            modes = modes.child(mode_button("mode-diff", "Diff".into(), Mode::Diff, cx)).child(mode_button(
                "mode-file",
                "File".into(),
                Mode::File,
                cx,
            ));
        }
        for (index, baseline) in baselines.into_iter().enumerate() {
            let id: &'static str = if index == 0 { "mode-since-0" } else { "mode-since-1" };
            if index > 1 {
                break;
            }
            modes = modes.child(mode_button(id, baseline.label.clone().into(), Mode::Since(baseline), cx));
        }
        let header = h_flex()
            .gap_1()
            .child(
                Button::new("back")
                    .icon(icon(IconName::ArrowLeft, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Back")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open = None;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
                    .child(
                        div().min_w_0().truncate().text_color(theme.muted_foreground).child(SharedString::from(dir)),
                    ),
            )
            .when(answerable && in_review.is_some(), |this| {
                this.child(
                    Button::new("comment-file")
                        .icon(icon(IconName::MessageSquarePlus, IconSize::Sm))
                        .ghost()
                        .small()
                        .tooltip("Comment on the file")
                        .on_click(cx.listener(|this, _, window, cx| this.pick(Place::FILE, window, cx))),
                )
            })
            .when(in_review.is_some(), |this| {
                let path = open.path.clone();
                let tooltip = marked.as_ref().map_or_else(
                    || "Mark reviewed".to_owned(),
                    |mark| match &mark.by {
                        Some(by) => format!("Reviewed by {by}, {}", relative_time(crate::clock::now(), mark.at)),
                        None => format!("Reviewed {}", relative_time(crate::clock::now(), mark.at)),
                    },
                );
                this.child(
                    Button::new("reviewed")
                        .icon(icon(
                            if marked.is_some() { IconName::CircleCheck } else { IconName::Circle },
                            IconSize::Sm,
                        ))
                        .label("Reviewed")
                        .ghost()
                        .small()
                        .selected(marked.is_some())
                        .tooltip(tooltip)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_reviewed(&path, cx))),
                )
            });
        let line = open.line;
        let place = open.place;
        let mode = open.mode.clone();
        let view = cx.entity();
        let clickable = answerable && in_review.is_some();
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
                    let element = render_row(row, &marks, cx);
                    match at.filter(|_| clickable) {
                        Some(at) => {
                            let view = view.clone();
                            div()
                                .id(("line", index))
                                .cursor_pointer()
                                .hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                                .on_click(move |_, window, cx| view.update(cx, |this, cx| this.pick(at, window, cx)))
                                .child(element)
                                .into_any_element()
                        }
                        None => element,
                    }
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .flex_1()
        .min_h_0();
        let dock = place.filter(|_| answerable).map(|place| self.render_comment_box(open, place, &comments, cx));
        v_flex()
            .size_full()
            .gap_1()
            .child(header)
            .when(changed || open.mode != Mode::File, |this| this.child(modes))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Sm, cx)
                    .child(list),
            )
            .children(dock)
    }

    /// The comments on the picked line (or file), and the box to add one.
    fn render_comment_box(
        &self,
        open: &OpenFile,
        place: Place,
        comments: &[LineComment],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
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
        let body = if let Some(open) = self.open.take() {
            let element = self.render_open(&open, cx).into_any_element();
            self.open = Some(open);
            element
        } else {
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
            v_flex().size_full().gap_2().child(tabs).child(div().flex_1().min_h_0().child(content)).into_any_element()
        };
        v_flex()
            .size_full()
            .p_2()
            .text(Text::Sm, cx)
            .bg(theme.sidebar)
            .border_l_1()
            .border_color(theme.sidebar_border)
            .child(body)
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

fn render_row(row: &Row, marks: &RowMarks, cx: &App) -> gpui::AnyElement {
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
            .h(px(22.))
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
                .h(px(22.))
                .when_some(background, gpui::Styled::bg)
                .when(highlighted, |this| this.bg(theme.primary.opacity(0.18)))
                .when(marks.picked, |this| this.bg(theme.primary.opacity(0.28)))
                .child(div().w(px(18.)).flex_none().flex().justify_center().when(marks.commented, |this| {
                    this.child(icon(IconName::MessageSquare, IconSize::Sm).text_color(theme.primary))
                }))
                .child(number(*old))
                .child(number(*new))
                .child(div().w(px(14.)).flex_none().text_color(theme.muted_foreground).child(sign))
                .child(div().whitespace_nowrap().child(SharedString::from(text.replace('\t', "    "))))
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

fn lines_rows(lines: Vec<ar_repo::diff::DiffLine>) -> Vec<Row> {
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
    fn splits_paths_into_folder_and_name() {
        assert_eq!(split_path("src/ui/chat.rs"), ("src/ui".into(), "chat.rs".into()));
        assert_eq!(split_path("README.md"), (String::new(), "README.md".into()));
    }
}
