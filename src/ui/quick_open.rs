//! The global search, opened over any screen with Ctrl+P (⌘P): a palette
//! with a tab for files, tickets, documents, reviews and conversations.
//! What each tab finds and how it ranks is in `crate::quick_open`; here are
//! the palette, where its rows come from, and what opening one does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp, OutdentInline};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use super::board::{Rail, status_icon};
use super::files::Folder;
use super::host_mark::host_mark;
use super::icons::{IconName, icon};
use super::marks::marked;
use super::sidebar::path_name;
use super::sizes::{IconSize, SizeExt as _, Text};
use super::workspace::WorkspaceView;
use crate::quick_open::{Hit, Index, LIMIT, Row, Tab, Target};
use ar_repo::files::Entry;

const ROW_HEIGHT: f32 = 32.;
const ROWS: f32 = 12.;
const WIDTH: f32 = 640.;

/// What the palette asks of the window.
pub enum QuickOpenEvent {
    /// Open what the row chosen stands for.
    Open(Target),
}

impl EventEmitter<QuickOpenEvent> for QuickOpen {}

/// What the tabs other than Files find.
#[derive(Default)]
pub struct Sources {
    pub tickets: Vec<Row>,
    pub documents: Vec<Row>,
    pub reviews: Vec<Row>,
    pub conversations: Vec<Row>,
}

/// One repo's files: followed while the palette is open, an index of its own
/// that the index of all the repos borrows.
struct RepoFiles {
    path: PathBuf,
    /// What its files' rows call it.
    label: String,
    folder: Entity<Folder>,
    /// The entries the rows were made of, or are being made of.
    entries: Option<Arc<[Entry]>>,
    index: Option<Arc<Index>>,
    building: Option<Task<()>>,
    watch: Option<Subscription>,
}

pub struct QuickOpen {
    shown: bool,
    tab: Tab,
    input: Entity<InputState>,
    /// Each tab's rows, ready to rank. Files stay from one showing to the next.
    indexes: HashMap<Tab, Arc<Index>>,
    /// Every repo's files, the repo shown first at the top. While the palette is open they're followed.
    repos: Vec<RepoFiles>,
    /// The one repo the files are narrowed to; none for all of them.
    filter: Option<PathBuf>,
    /// What the repo chip offers, as rows to search: all repos, then each.
    choices: Arc<Index>,
    choosing_repo: bool,
    hits: Vec<Hit>,
    selected: usize,
    searching: Option<Task<()>>,
    scroll: ScrollHandle,
    previous_focus: Option<FocusHandle>,
    _input_events: Subscription,
}

impl QuickOpen {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.search(cx),
            InputEvent::PressEnter { .. } => this.open_selected(window, cx),
            _ => {}
        });
        Self {
            shown: false,
            tab: Tab::Files,
            input,
            indexes: HashMap::new(),
            repos: Vec::new(),
            filter: None,
            choices: Arc::default(),
            choosing_repo: false,
            hits: Vec::new(),
            selected: 0,
            searching: None,
            scroll: ScrollHandle::new(),
            previous_focus: None,
            _input_events: events,
        }
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// Opens on Files with nothing typed, in every repo. The files last read
    /// show at once while they're read again in the background. `primary` is
    /// the folder whose files come first.
    pub fn show(
        &mut self,
        sources: Sources,
        repos: Vec<(PathBuf, Entity<Folder>)>,
        primary: Option<Entity<Folder>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.previous_focus = window.focused(cx);
        self.shown = true;
        self.tab = Tab::Files;
        self.choosing_repo = false;
        self.filter = None;
        self.indexes.insert(Tab::Tickets, Arc::new(Index::new(Tab::Tickets, sources.tickets)));
        self.indexes.insert(Tab::Documents, Arc::new(Index::new(Tab::Documents, sources.documents)));
        self.indexes.insert(Tab::Reviews, Arc::new(Index::new(Tab::Reviews, sources.reviews)));
        self.indexes.insert(Tab::Conversations, Arc::new(Index::new(Tab::Conversations, sources.conversations)));
        let paths: Vec<PathBuf> = repos.iter().map(|(path, _)| path.clone()).collect();
        let labels = crate::quick_open::repo_labels(&paths);
        let mut entries: Vec<(PathBuf, String, Entity<Folder>)> =
            repos.into_iter().zip(labels).map(|((path, folder), label)| (path, label, folder)).collect();
        if let Some(primary) = primary {
            let path = primary.read(cx).path().to_path_buf();
            match entries.iter().position(|(repo, ..)| *repo == path) {
                Some(at) => {
                    let first = entries.remove(at);
                    entries.insert(0, first);
                }
                None => entries.insert(0, (path.clone(), path_name(&path), primary)),
            }
        }
        let mut before = std::mem::take(&mut self.repos);
        self.repos = entries
            .into_iter()
            .map(|(path, label, folder)| {
                // What was read of it before stays until it's read again.
                let had = before.iter().position(|repo| repo.path == path && repo.folder == folder);
                let kept = had.map(|at| before.swap_remove(at)).filter(|repo| repo.label == label);
                let (entries, index) = kept.map_or((None, None), |repo| (repo.entries, repo.index));
                RepoFiles { path, label, folder, entries, index, building: None, watch: None }
            })
            .collect();
        let mut choices = vec![Row::new(Target::Repo(None), "All repos")];
        choices.extend(self.repos.iter().map(|repo| {
            let detail = repo.path.parent().map_or_default(|parent| parent.display().to_string());
            Row::new(Target::Repo(Some(repo.path.clone())), path_name(&repo.path)).detail(detail)
        }));
        self.choices = Arc::new(Index::new(Tab::Conversations, choices));
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        for at in 0..self.repos.len() {
            let path = self.repos[at].path.clone();
            let folder = self.repos[at].folder.clone();
            let watched = path.clone();
            self.repos[at].watch = Some(cx.observe(&folder, move |this, _, cx| this.read_files(&watched, cx)));
            self.read_files(&path, cx);
        }
        self.merge_files();
        self.hits.clear();
        self.selected = 0;
        self.search(cx);
        cx.notify();
    }

    /// Makes `path`'s files' rows again if the repo's index is another than they were made of.
    fn read_files(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(repo) = self.repos.iter_mut().find(|repo| repo.path == path) else { return };
        let folder = repo.folder.clone();
        let Some(entries) = folder.update(cx, Folder::index) else { return };
        if repo.entries.as_ref().is_some_and(|have| Arc::ptr_eq(have, &entries)) {
            return;
        }
        repo.entries = Some(entries.clone());
        let root: Arc<Path> = Arc::from(folder.read(cx).path());
        let label = repo.label.clone();
        let changed: Vec<String> = folder.read(cx).changes.files.iter().map(|file| file.path.clone()).collect();
        let work = cx.background_spawn(async move {
            Index::new(Tab::Files, crate::quick_open::file_rows(&root, Some(&label), &entries, &changed))
        });
        let path = path.to_path_buf();
        let own = path.clone();
        let task = cx.spawn(async move |this, cx| {
            let index = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(repo) = this.repos.iter_mut().find(|repo| repo.path == own) {
                    repo.index = Some(Arc::new(index));
                    repo.building = None;
                }
                this.merge_files();
                if this.tab == Tab::Files {
                    this.search(cx);
                }
            });
        });
        if let Some(repo) = self.repos.iter_mut().find(|repo| repo.path == path) {
            repo.building = Some(task);
        }
    }

    /// The index of every repo's files, from the repos read so far; each
    /// repo's rows are shared with it, not copied.
    fn merge_files(&mut self) {
        let parts: Vec<&Index> = self.repos.iter().filter_map(|repo| repo.index.as_deref()).collect();
        if parts.is_empty() {
            self.indexes.remove(&Tab::Files);
        } else {
            let merged = Index::merge(parts);
            self.indexes.insert(Tab::Files, Arc::new(merged));
        }
    }

    fn active_index(&self) -> Option<Arc<Index>> {
        if self.choosing_repo {
            return Some(self.choices.clone());
        }
        match (&self.filter, self.tab) {
            (Some(path), Tab::Files) => self.repos.iter().find(|repo| repo.path == *path)?.index.clone(),
            _ => self.indexes.get(&self.tab).cloned(),
        }
    }

    /// Ranks the rows for what's typed, in the background; a search not done is dropped.
    fn search(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().to_string();
        let Some(index) = self.active_index() else {
            self.hits.clear();
            self.searching = None;
            cx.notify();
            return;
        };
        let (tab, choosing) = (self.tab, self.choosing_repo);
        let work = cx.background_spawn(async move { index.search(&query, LIMIT) });
        self.searching = Some(cx.spawn(async move |this, cx| {
            let hits = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.tab == tab && this.choosing_repo == choosing {
                    this.hits = hits;
                    this.selected = 0;
                    this.scroll.scroll_to_item(0);
                    cx.notify();
                }
            });
        }));
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if tab == self.tab && !self.choosing_repo {
            return;
        }
        self.tab = tab;
        self.choosing_repo = false;
        // The hits are of the rows of the tab before.
        self.hits.clear();
        self.selected = 0;
        self.search(cx);
        cx.notify();
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_add_signed(by).min(self.hits.len() - 1);
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.choosing_repo {
            self.choosing_repo = false;
            self.input.update(cx, |input, cx| input.set_value("", window, cx));
            self.hits.clear();
            self.search(cx);
            cx.notify();
        } else {
            self.close(window, cx);
        }
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.shown {
            return;
        }
        self.shown = false;
        self.choosing_repo = false;
        self.searching = None;
        // Not followed while closed: nothing reads the files again for it.
        for repo in &mut self.repos {
            repo.watch = None;
        }
        if let Some(focus) = self.previous_focus.take().filter(|focus| focus.is_rendered(window)) {
            focus.focus(window, cx);
        } else {
            window.blur(cx);
        }
        cx.notify();
    }

    fn choose_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choosing_repo = true;
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        self.hits.clear();
        self.search(cx);
        cx.notify();
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_at(self.selected, window, cx);
    }

    fn open_at(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active_index() else { return };
        let Some(row) = self.hits.get(at).and_then(|hit| index.row(hit.index)) else { return };
        match row.target.clone() {
            Target::Repo(repo) => {
                self.filter = repo;
                self.choosing_repo = false;
                self.input.update(cx, |input, cx| input.set_value("", window, cx));
                self.hits.clear();
                self.search(cx);
                cx.notify();
            }
            target => {
                self.close(window, cx);
                cx.emit(QuickOpenEvent::Open(target));
            }
        }
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        h_flex()
            .h(px(36.))
            .flex_none()
            .px_2()
            .gap_1()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .children(Tab::ALL.into_iter().enumerate().map(|(at, tab)| {
                let active = tab == self.tab && !self.choosing_repo;
                div()
                    .id(("quick-open-tab", at))
                    .role(gpui::Role::Tab)
                    .aria_label(SharedString::from(format!("Search {}", tab.label())))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text(Text::Sm, cx)
                    .text_color(if active { theme.foreground } else { theme.muted_foreground })
                    .when(active, |tab| tab.bg(theme.accent).font_weight(gpui::FontWeight::MEDIUM))
                    .hover(|style| style.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_tab(tab, cx);
                        this.input.update(cx, |input, cx| input.focus(window, cx));
                    }))
                    .child(tab.label())
            }))
            .into_any_element()
    }

    /// The row of hit `hit`: what it is, with the letters found marked, and where it stands.
    fn render_row(&self, at: usize, hit: &Hit, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let selected = at == self.selected;
        let status = row.status.map(|status| status_icon(status, cx));
        h_flex()
            .id(("quick-open-row", at))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from({
                let name = match &row.key {
                    Some(key) => format!("{key} {}", row.title),
                    None => row.title.clone(),
                };
                match &row.repo {
                    Some(repo) => format!("{name} · {repo}"),
                    None => name,
                }
            }))
            .h(px(ROW_HEIGHT))
            .flex_none()
            .px_2()
            .gap_2()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.accent))
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.selected != at {
                    this.selected = at;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| this.open_at(at, window, cx)))
            .children(status.map(|(glyph, color)| div().flex_none().child(icon(glyph, IconSize::Sm).text_color(color))))
            .children(row.host.map(|host| div().flex_none().child(host_mark(host, cx))))
            .children(row.key.as_ref().map(|key| {
                div()
                    .flex_none()
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(marked(key, &hit.key_marks, cx))
            }))
            .child(div().flex_none().max_w_2_3().truncate().child(marked(&row.title, &hit.title_marks, cx)))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .children(
                        row.repo.as_ref().map(|repo| {
                            div().flex_none().max_w_1_3().truncate().child(SharedString::from(repo.clone()))
                        }),
                    )
                    .when(row.repo.is_some() && !row.detail.is_empty(), |this| this.child(div().flex_none().child("·")))
                    .when(!row.detail.is_empty(), |this| {
                        this.child(div().flex_1().min_w_0().truncate().child(marked(
                            &row.detail,
                            &hit.detail_marks,
                            cx,
                        )))
                    }),
            )
            .children(row.badge.as_ref().map(|badge| {
                div()
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(badge.clone()))
            }))
            .into_any_element()
    }

    /// The results, or why there are none, in the same space.
    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let index = self.active_index();
        let rows: Vec<AnyElement> = match &index {
            Some(index) => self
                .hits
                .iter()
                .enumerate()
                .filter_map(|(at, hit)| Some(self.render_row(at, hit, index.row(hit.index)?, cx)))
                .collect(),
            None => Vec::new(),
        };
        let note = if !rows.is_empty() {
            None
        } else if self.choosing_repo {
            Some("No repos")
        } else if self.tab == Tab::Files && index.is_none() {
            Some("Reading files…")
        } else if self.input.read(cx).value().trim().is_empty() {
            Some(match self.tab {
                Tab::Files => "No files",
                Tab::Tickets => "No tickets",
                Tab::Documents => "No documents",
                Tab::Reviews => "No reviews",
                Tab::Conversations => "No conversations",
            })
        } else {
            Some("No matches")
        };
        let list = v_flex()
            .id("quick-open-list")
            .h(px(ROW_HEIGHT * ROWS))
            .flex_none()
            .p_1()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(rows);
        match note {
            Some(note) => list
                .items_center()
                .justify_center()
                .text(Text::Sm, cx)
                .text_color(theme.muted_foreground)
                .child(div().id("quick-open-note").role(gpui::Role::Status).aria_label(note).child(note))
                .into_any_element(),
            None => list.into_any_element(),
        }
    }

    /// The repo the files are narrowed to, to change: its slot is there on every tab.
    fn render_repo_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let name = match &self.filter {
            Some(path) => self.repos.iter().find(|repo| repo.path == *path).map(|repo| repo.label.clone()),
            None => Some("All repos".to_owned()),
        };
        let chip = name.filter(|_| self.tab == Tab::Files && self.repos.len() > 1).map(|name| {
            Button::new("quick-open-repo")
                .ghost()
                .small()
                .icon(icon(IconName::Folder, IconSize::Sm))
                .label(name)
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.choosing_repo {
                        this.escape(window, cx);
                    } else {
                        this.choose_repo(window, cx);
                    }
                    this.input.update(cx, |input, cx| input.focus(window, cx));
                }))
        });
        div().w(px(180.)).flex_none().flex().justify_end().children(chip).into_any_element()
    }
}

impl Render for QuickOpen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.shown {
            return div().into_any_element();
        }
        let theme = cx.theme().clone();
        div()
            .id("quick-open")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .justify_center()
            .pt(px(80.))
            .bg(theme.overlay)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .child(
                v_flex()
                    .id("quick-open-card")
                    .key_context("QuickOpen")
                    .w(px(WIDTH))
                    .max_w_full()
                    .h(px(ROW_HEIGHT * ROWS + 8. + 36. + 44.))
                    .flex_none()
                    .occlude()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .overflow_hidden()
                    .text(Text::Sm, cx)
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                        cx.stop_propagation();
                        this.step(-1, cx);
                    }))
                    .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                        cx.stop_propagation();
                        this.step(1, cx);
                    }))
                    .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                        cx.stop_propagation();
                        this.escape(window, cx);
                    }))
                    .capture_action(cx.listener(|this, _: &IndentInline, _, cx| {
                        cx.stop_propagation();
                        this.set_tab(this.tab.next(), cx);
                    }))
                    .capture_action(cx.listener(|this, _: &OutdentInline, _, cx| {
                        cx.stop_propagation();
                        this.set_tab(this.tab.previous(), cx);
                    }))
                    .capture_action(cx.listener(|this, _: &super::QuickOpenNext, _, cx| {
                        cx.stop_propagation();
                        this.step(1, cx);
                    }))
                    .capture_action(cx.listener(|this, _: &super::QuickOpenPrevious, _, cx| {
                        cx.stop_propagation();
                        this.step(-1, cx);
                    }))
                    .child(
                        h_flex()
                            .h(px(44.))
                            .flex_none()
                            .px_2()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.input).appearance(false).prefix(
                                        icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground),
                                    ),
                                ),
                            )
                            .child(self.render_repo_chip(cx)),
                    )
                    .child(self.render_tabs(cx))
                    .child(self.render_list(cx)),
            )
            .into_any_element()
    }
}

/// `path` unless it is the folder of a chat with no repo.
fn repo_of(path: Option<&PathBuf>) -> Option<PathBuf> {
    path.filter(|path| !path.starts_with(ar_store::settings::no_repo_dir())).cloned()
}

impl WorkspaceView {
    /// Opens the search over what's shown, or closes it if it's open.
    pub(super) fn toggle_quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick_open.read(cx).is_shown() {
            self.quick_open.update(cx, |palette, cx| palette.close(window, cx));
            return;
        }
        let sources = self.quick_sources(cx);
        let primary = self.quick_folder(cx);
        let repos: Vec<(PathBuf, Entity<Folder>)> =
            self.quick_repos().into_iter().map(|repo| (repo.clone(), self.folder(&repo, cx))).collect();
        self.quick_open.update(cx, |palette, cx| palette.show(sources, repos, primary, window, cx));
    }

    /// The folder whose files are searched first: the open chat's workspace, else the repo
    /// the screen is on, else the one last used.
    fn quick_folder(&mut self, cx: &mut Context<Self>) -> Option<Entity<Folder>> {
        if let Some(chat) = self.visible_chat() {
            let folder = chat.read(cx).folder().clone();
            if repo_of(Some(&folder.read(cx).path().to_path_buf())).is_some() {
                return Some(folder);
            }
        }
        let on_screen = match self.rail() {
            Rail::Repos => self.sidebar.repo_page.as_ref().map(|page| page.repo.clone()),
            Rail::Tasks => self
                .task_page_open()
                .and_then(|id| self.tasks.tasks().get_including_deleted(id))
                .and_then(|task| task.repo.clone()),
            Rail::Reviews => self
                .sidebar
                .review
                .and_then(|id| self.tasks.tasks().review_named(ar_tasks::ReviewRef::Id(ar_tasks::ReviewId(id))))
                .and_then(|review| review.repo.clone()),
            _ => None,
        };
        let known = |path: &PathBuf| self.workspace.repos().contains(path);
        let path = repo_of(on_screen.filter(known).as_ref())
            .or_else(|| repo_of(self.workspace.active().map(Path::to_path_buf).as_ref()))?;
        Some(self.folder(&path, cx))
    }

    /// The repos whose files are searched, by name.
    fn quick_repos(&self) -> Vec<PathBuf> {
        let mut repos: Vec<PathBuf> =
            self.workspace.repos().iter().filter(|repo| repo_of(Some(repo)).is_some()).cloned().collect();
        repos.sort_by_key(|repo| path_name(repo).to_lowercase());
        repos
    }

    /// What the tabs but Files find, from what's loaded: nothing is read from elsewhere.
    fn quick_sources(&self, cx: &App) -> Sources {
        let tasks = self.tasks.tasks();
        let repos = self.quick_repos();
        let labels: HashMap<PathBuf, String> =
            repos.iter().cloned().zip(crate::quick_open::repo_labels(&repos)).collect();
        let label = |repo: &Path| labels.get(repo).cloned().unwrap_or_else(|| path_name(repo));
        let mut open: Vec<&ar_tasks::Task> = tasks.all().filter(|task| task.is_open()).collect();
        let mut closed: Vec<&ar_tasks::Task> = tasks.all().filter(|task| !task.is_open()).collect();
        open.sort_by_key(|task| std::cmp::Reverse(task.updated));
        closed.sort_by_key(|task| std::cmp::Reverse(task.updated));
        let tickets = open
            .into_iter()
            .chain(closed)
            .map(|task| {
                let mut row = Row::new(Target::Ticket(task.id), task.title.clone())
                    .key(task.key())
                    .status(task.status)
                    .purpose(if task.aliases.is_empty() {
                        task.purpose.clone()
                    } else {
                        format!("{} {}", task.aliases.join(" "), task.purpose)
                    });
                if let Some(remote) = &task.remote {
                    row = row.host(remote.host);
                }
                if let Some(party) = task.assignee.party() {
                    row = row.badge(self.party_name(&party));
                }
                if let Some(repo) = &task.repo {
                    row = row.repo(label(repo));
                }
                row
            })
            .collect();
        let documents = self
            .documents
            .read(cx)
            .for_search()
            .into_iter()
            .map(|(id, title, folder, archived)| {
                let detail = if archived { format!("{folder} · Archived") } else { folder };
                Row::new(Target::Document(id), title).detail(detail)
            })
            .collect();
        let inbox = tasks.review_inbox();
        let reviews = [
            (super::review_row::Section::WaitingOnYou, &inbox.waiting_on_you),
            (super::review_row::Section::WaitingOnOthers, &inbox.waiting_on_others),
            (super::review_row::Section::Done, &inbox.done),
        ]
        .into_iter()
        .flat_map(|(section, reviews)| {
            reviews.iter().map(move |review| super::review_row::ReviewRow::new(review, tasks, section, None))
        })
        .map(|review| {
            let mut row = Row::new(Target::Review(review.id), review.title.clone())
                .key(review.key.clone())
                .detail(review.state.label());
            if let Some(repo) = &review.repo {
                row = row.repo(repo.clone());
            }
            if let Some(host) = review.host {
                row = row.host(host);
            }
            row
        })
        .collect();
        let active = self.chat_order(cx).into_iter().map(|(repo, id)| (repo, id, false));
        let finished = self.done_conversations(cx).into_iter().map(|(thread, _)| (thread.repo, thread.id, true));
        let conversations = active
            .chain(finished)
            .filter_map(|(repo, id, done)| {
                let title = self.workspace.thread(&repo, &id)?.title.clone();
                let in_repo = repo_of(Some(&repo)).is_some();
                let mut row = Row::new(Target::Conversation(ar_tasks::ThreadRef { repo: repo.clone(), id }), title);
                if in_repo {
                    row = row.repo(label(&repo));
                }
                if done {
                    row = row.badge("Done");
                }
                Some(row)
            })
            .collect();
        Sources { tickets, documents, reviews, conversations }
    }

    /// Does what Enter on a row of the search means.
    pub(super) fn open_found(&mut self, event: &QuickOpenEvent, window: &mut Window, cx: &mut Context<Self>) {
        let QuickOpenEvent::Open(target) = event;
        match target.clone() {
            Target::Ticket(id) => self.select_task(id, window, cx),
            Target::Document(id) => self.show_document(id, cx),
            Target::Review(id) => {
                self.close_review(window, cx);
                self.show_rail(Rail::Reviews, cx);
                self.select_review(id, true, window, cx);
            }
            Target::Conversation(thread) => self.open_thread(&thread.repo, &thread.id, window, cx),
            Target::File { folder, path } => self.open_found_file(&folder, path, window, cx),
            Target::Repo(_) => {}
        }
    }

    /// Opens a file in the open chat's viewer when the chat works in its folder, else in Repos.
    fn open_found_file(&mut self, folder: &Path, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let absolute = folder.join(&path);
        if !absolute.is_file() {
            window.push_notification(Notification::error(format!("{path} is gone")), cx);
            return;
        }
        if super::attachments::is_image(&absolute) {
            super::lightbox::open_file(&absolute, &[], window, cx);
            return;
        }
        if let Some(chat) = self.visible_chat().cloned()
            && chat.read(cx).folder().read(cx).path() == folder
        {
            chat.update(cx, |chat, cx| chat.reveal(path, None, cx));
        } else if self.workspace.repos().iter().any(|repo| repo == folder) {
            self.open_repo_file(folder, path, cx);
        } else {
            window.push_notification(Notification::error("That folder isn't a repo here"), cx);
        }
    }
}
