//! The file viewer beside a chat: what changed in the thread's workspace, its
//! files, and a file's contents or diff.
//!
//! A [`Folder`] follows one workspace folder (shared by the threads working
//! in it) and refreshes when files change; each thread has its own
//! [`FilesPanel`], so what it shows stays with the thread.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use crate::ui::empty::empty_state;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::changes::ChangeKind;
use ar_repo::diff::LineKind;
use ar_repo::files::{self, Changes, Contents, Entry, WorkspaceInfo};
use ar_repo::git::Repo;
use ar_repo::watcher::{self, WatchHandle};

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
}

/// How an open file shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Diff,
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

struct OpenFile {
    path: String,
    mode: Mode,
    /// The way the user asked to see it, if they picked one; else the diff when there is one.
    requested: Option<Mode>,
    rows: Rc<Vec<Row>>,
    /// The line to bring into view once shown.
    line: Option<u32>,
}

/// A thread's file viewer.
pub struct FilesPanel {
    folder: Entity<Folder>,
    tab: Tab,
    expanded: BTreeSet<String>,
    listings: HashMap<String, Vec<Entry>>,
    open: Option<OpenFile>,
    scroll: UniformListScrollHandle,
    subscription: Subscription,
}

impl FilesPanel {
    pub fn new(folder: Entity<Folder>, cx: &mut Context<Self>) -> Self {
        let subscription = Self::follow(&folder, cx);
        Self {
            folder,
            tab: Tab::Changes,
            expanded: BTreeSet::new(),
            listings: HashMap::new(),
            open: None,
            scroll: UniformListScrollHandle::new(),
            subscription,
        }
    }

    fn follow(folder: &Entity<Folder>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(folder, |this, _, cx| {
            // Files changed: read the folders and the open file again.
            this.listings.clear();
            if let Some(open) = &this.open {
                let (path, line) = (open.path.clone(), open.line);
                let requested = open.requested;
                this.show(path, requested, line, cx);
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

    /// Opens `path`, on its diff if it changed, scrolled to `line`.
    pub fn reveal(&mut self, path: String, line: Option<u32>, cx: &mut Context<Self>) {
        self.show(path, None, line, cx);
    }

    fn show(&mut self, path: String, requested: Option<Mode>, line: Option<u32>, cx: &mut Context<Self>) {
        let folder = self.folder.read(cx);
        let diff = folder.changes.diff(&path);
        let mode = if diff.is_some() && requested != Some(Mode::File) { Mode::Diff } else { Mode::File };
        let rows = match (mode, diff) {
            (Mode::Diff, Some(diff)) => diff_rows(diff),
            _ => file_rows(folder.path(), &path),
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
        self.open = Some(OpenFile { path, mode, requested, rows: Rc::new(rows), line });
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

    fn render_changes(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let changes = self.folder.read(cx).changes.clone();
        if changes.files.is_empty() {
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
            .child(v_flex().id("changes").flex_1().min_h_0().overflow_y_scroll().children(rows))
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

    fn render_open(&self, open: &OpenFile, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let changed = self.folder.read(cx).changes.diff(&open.path).is_some();
        let (dir, name) = split_path(&open.path);
        let rows = open.rows.clone();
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
            .when(changed, |this| {
                let (path_diff, path_file) = (open.path.clone(), open.path.clone());
                this.child(
                    h_flex()
                        .gap_0p5()
                        .child(
                            Button::new("mode-diff")
                                .label("Diff")
                                .ghost()
                                .small()
                                .selected(open.mode == Mode::Diff)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show(path_diff.clone(), Some(Mode::Diff), None, cx);
                                })),
                        )
                        .child(
                            Button::new("mode-file")
                                .label("File")
                                .ghost()
                                .small()
                                .selected(open.mode == Mode::File)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show(path_file.clone(), Some(Mode::File), None, cx);
                                })),
                        ),
                )
            });
        let line = open.line;
        let list = uniform_list("file-lines", rows.len(), move |range, _, cx| {
            range.map(|index| render_row(&rows[index], line, cx)).collect()
        })
        .track_scroll(&self.scroll)
        .flex_1()
        .min_h_0();
        v_flex().size_full().gap_1().child(header).child(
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
    }
}

impl Render for FilesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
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
                );
            let content = match self.tab {
                Tab::Changes => self.render_changes(cx).into_any_element(),
                Tab::Files => self.render_files(cx).into_any_element(),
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

fn render_row(row: &Row, highlight: Option<u32>, cx: &App) -> gpui::AnyElement {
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
            let highlighted = highlight.is_some() && *new == highlight;
            h_flex()
                .h(px(22.))
                .when_some(background, gpui::Styled::bg)
                .when(highlighted, |this| this.bg(theme.primary.opacity(0.18)))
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

/// A file's lines as rows.
fn file_rows(folder: &Path, path: &str) -> Vec<Row> {
    match files::read(folder, path) {
        Ok(Contents::Text(text)) => (1..)
            .zip(text.lines())
            .map(|(number, line)| Row::Line {
                kind: LineKind::Context,
                old: None,
                new: Some(number),
                text: line.to_owned(),
            })
            .collect(),
        Ok(Contents::Binary) => vec![Row::Note("Binary file")],
        Ok(Contents::TooLarge) => vec![Row::Note("Too large to show")],
        Ok(Contents::Missing) | Err(_) => vec![Row::Note("Not in the workspace")],
    }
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
