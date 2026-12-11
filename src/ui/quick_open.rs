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
    /// Search the files of this repo instead.
    Repo(PathBuf),
}

impl EventEmitter<QuickOpenEvent> for QuickOpen {}

/// What the tabs other than Files find, and the repos the files can be of.
#[derive(Default)]
pub struct Sources {
    pub tickets: Vec<Row>,
    pub documents: Vec<Row>,
    pub reviews: Vec<Row>,
    pub conversations: Vec<Row>,
    pub repos: Vec<PathBuf>,
}

pub struct QuickOpen {
    shown: bool,
    tab: Tab,
    input: Entity<InputState>,
    /// Each tab's rows, ready to rank. Files stay from one showing to the next.
    indexes: HashMap<Tab, Arc<Index>>,
    /// Where the files are, while the palette is open they're followed.
    folder: Option<Entity<Folder>>,
    folder_watch: Option<Subscription>,
    /// The entries the files' rows were made of, or are being made of.
    entries: Option<Arc<[Entry]>>,
    building: Option<Task<()>>,
    /// The repos the repo chip offers, as rows to search.
    repos: Arc<Index>,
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
            folder: None,
            folder_watch: None,
            entries: None,
            building: None,
            repos: Arc::default(),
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

    /// Opens on Files with nothing typed. The files last read show at once
    /// while they're read again in the background.
    pub fn show(
        &mut self,
        sources: Sources,
        folder: Option<Entity<Folder>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.previous_focus = window.focused(cx);
        self.shown = true;
        self.tab = Tab::Files;
        self.choosing_repo = false;
        self.indexes.insert(Tab::Tickets, Arc::new(Index::new(Tab::Tickets, sources.tickets)));
        self.indexes.insert(Tab::Documents, Arc::new(Index::new(Tab::Documents, sources.documents)));
        self.indexes.insert(Tab::Reviews, Arc::new(Index::new(Tab::Reviews, sources.reviews)));
        self.indexes.insert(Tab::Conversations, Arc::new(Index::new(Tab::Conversations, sources.conversations)));
        let repos = sources
            .repos
            .into_iter()
            .map(|repo| {
                let name = path_name(&repo);
                let detail = repo.parent().map_or_default(|parent| parent.display().to_string());
                Row::new(Target::Repo(repo), name).detail(detail)
            })
            .collect();
        self.repos = Arc::new(Index::new(Tab::Conversations, repos));
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        self.follow(folder, cx);
        self.hits.clear();
        self.selected = 0;
        self.search(cx);
        cx.notify();
    }

    /// Searches the files of `folder`, the index it last had shown until its own is ready.
    pub fn follow(&mut self, folder: Option<Entity<Folder>>, cx: &mut Context<Self>) {
        let same = self.folder.as_ref().map(Entity::entity_id) == folder.as_ref().map(Entity::entity_id);
        if !same {
            self.indexes.remove(&Tab::Files);
            self.entries = None;
            self.building = None;
        }
        self.folder_watch = folder.as_ref().map(|folder| cx.observe(folder, |this, _, cx| this.read_files(cx)));
        self.folder = folder;
        self.read_files(cx);
    }

    /// Makes the files' rows again if the folder's index is another than they were made of.
    fn read_files(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.clone() else { return };
        let Some(entries) = folder.update(cx, Folder::index) else { return };
        if self.entries.as_ref().is_some_and(|have| Arc::ptr_eq(have, &entries)) {
            return;
        }
        self.entries = Some(entries.clone());
        let path: Arc<Path> = Arc::from(folder.read(cx).path());
        let changed: Vec<String> = folder.read(cx).changes.files.iter().map(|file| file.path.clone()).collect();
        let work = cx.background_spawn(async move {
            Index::new(Tab::Files, crate::quick_open::file_rows(&path, &entries, &changed))
        });
        self.building = Some(cx.spawn(async move |this, cx| {
            let index = work.await;
            let _ = this.update(cx, |this, cx| {
                this.indexes.insert(Tab::Files, Arc::new(index));
                this.building = None;
                if this.tab == Tab::Files {
                    this.search(cx);
                }
            });
        }));
    }

    fn active_index(&self) -> Option<Arc<Index>> {
        if self.choosing_repo { Some(self.repos.clone()) } else { self.indexes.get(&self.tab).cloned() }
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
        self.folder_watch = None;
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
        let Some(row) = self.hits.get(at).and_then(|hit| index.rows().get(hit.index)) else { return };
        match row.target.clone() {
            Target::Repo(repo) => {
                self.choosing_repo = false;
                self.input.update(cx, |input, cx| input.set_value("", window, cx));
                self.hits.clear();
                cx.emit(QuickOpenEvent::Repo(repo));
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
            .aria_label(SharedString::from(match &row.key {
                Some(key) => format!("{key} {}", row.title),
                None => row.title.clone(),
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
            .children(row.key.as_ref().map(|key| {
                div()
                    .flex_none()
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(marked(key, &hit.key_marks, cx))
            }))
            .child(div().flex_none().max_w_2_3().truncate().child(marked(&row.title, &hit.title_marks, cx)))
            .when(!row.detail.is_empty(), |this| {
                this.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text(Text::Sm, cx)
                        .text_color(theme.muted_foreground)
                        .child(marked(&row.detail, &hit.detail_marks, cx)),
                )
            })
            .when(row.detail.is_empty(), |this| this.child(div().flex_1()))
            .children(row.badge.as_ref().map(|badge| {
                div()
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(badge.clone()))
            }))
            .children(row.host.as_ref().map(|host| {
                div()
                    .flex_none()
                    .px_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(theme.border)
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(host.clone()))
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
                .filter_map(|(at, hit)| Some(self.render_row(at, hit, index.rows().get(hit.index)?, cx)))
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

    /// The repo the files are of, to change: its slot is there on every tab.
    fn render_repo_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let name = self.folder.as_ref().map(|folder| path_name(folder.read(cx).path()));
        let chip = name.filter(|_| self.tab == Tab::Files && !self.repos.is_empty()).map(|name| {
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
fn project_of(path: Option<&PathBuf>) -> Option<PathBuf> {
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
        let folder = self.quick_folder(cx);
        self.quick_open.update(cx, |palette, cx| palette.show(sources, folder, window, cx));
    }

    /// The folder whose files are searched first: the open chat's workspace, else the repo
    /// the screen is on, else the one last used.
    fn quick_folder(&mut self, cx: &mut Context<Self>) -> Option<Entity<Folder>> {
        if let Some(chat) = self.visible_chat() {
            let folder = chat.read(cx).folder().clone();
            if project_of(Some(&folder.read(cx).path().to_path_buf())).is_some() {
                return Some(folder);
            }
        }
        let on_screen = match self.rail() {
            Rail::Repos => self.sidebar.repo_page.as_ref().map(|page| page.repo.clone()),
            Rail::Tasks => self
                .task_page_open()
                .and_then(|id| self.tasks.tasks().get_including_deleted(id))
                .and_then(|task| task.project.clone()),
            Rail::Reviews => self
                .sidebar
                .review
                .and_then(|id| self.tasks.tasks().review_named(ar_tasks::ReviewRef::Id(ar_tasks::ReviewId(id))))
                .and_then(|review| review.project.clone()),
            _ => None,
        };
        let known = |path: &PathBuf| self.workspace.projects().contains(path);
        let path = project_of(on_screen.filter(known).as_ref())
            .or_else(|| project_of(self.workspace.active().map(Path::to_path_buf).as_ref()))?;
        Some(self.folder(&path, cx))
    }

    /// What the tabs but Files find, from what's loaded: nothing is read from elsewhere.
    fn quick_sources(&self, cx: &App) -> Sources {
        let tasks = self.tasks.tasks();
        let mut open: Vec<&ar_tasks::Task> = tasks.all().filter(|task| task.is_open()).collect();
        let mut closed: Vec<&ar_tasks::Task> = tasks.all().filter(|task| !task.is_open()).collect();
        open.sort_by_key(|task| std::cmp::Reverse(task.updated));
        closed.sort_by_key(|task| std::cmp::Reverse(task.updated));
        let tickets = open
            .into_iter()
            .chain(closed)
            .map(|task| {
                let mut row = Row::new(Target::Ticket(task.id), task.title.clone())
                    .key(task.id.to_string())
                    .status(task.status)
                    .purpose(task.purpose.clone());
                if let Some(party) = task.assignee.party() {
                    row = row.badge(self.party_name(&party));
                }
                if let Some(project) = &task.project {
                    row = row.detail(path_name(project));
                }
                row
            })
            .collect();
        let documents = self
            .documents
            .read(cx)
            .for_search()
            .into_iter()
            .map(|(id, title, folder)| Row::new(Target::Document(id), title).detail(folder))
            .collect();
        let inbox = tasks.review_inbox();
        let reviews = [
            (super::review_row::Section::WaitingOnYou, &inbox.waiting_on_you),
            (super::review_row::Section::WaitingOnOthers, &inbox.waiting_on_others),
            (super::review_row::Section::Done, &inbox.done),
        ]
        .into_iter()
        .flat_map(|(section, reviews)| {
            reviews.iter().map(move |review| super::review_row::ReviewRow::new(review, section, None))
        })
        .map(|review| {
            let detail = [review.repo.clone(), Some(review.state.label())].into_iter().flatten().collect::<Vec<_>>();
            let mut row = Row::new(Target::Review(review.id), review.title.clone())
                .key(review.id.to_string())
                .detail(detail.join(" · "));
            if let Some(host) = review.host {
                row = row.host(host);
            }
            row
        })
        .collect();
        let active = self.chat_order(cx).into_iter().map(|(project, id)| (project, id, false));
        let finished = self.done_conversations(cx).into_iter().map(|(thread, _)| (thread.project, thread.id, true));
        let conversations = active
            .chain(finished)
            .filter_map(|(project, id, done)| {
                let title = self.workspace.thread(&project, &id)?.title.clone();
                let mut row =
                    Row::new(Target::Conversation(ar_tasks::ThreadRef { project: project.clone(), id }), title)
                        .detail(path_name(&project));
                if done {
                    row = row.badge("Done");
                }
                Some(row)
            })
            .collect();
        let repos = self.workspace.projects().iter().filter(|repo| project_of(Some(repo)).is_some()).cloned();
        let mut repos: Vec<PathBuf> = repos.collect();
        repos.sort_by_key(|repo| path_name(repo).to_lowercase());
        Sources { tickets, documents, reviews, conversations, repos }
    }

    /// Does what Enter on a row of the search means.
    pub(super) fn open_found(&mut self, event: &QuickOpenEvent, window: &mut Window, cx: &mut Context<Self>) {
        let target = match event {
            QuickOpenEvent::Repo(repo) => {
                let folder = self.folder(repo, cx);
                self.quick_open.update(cx, |palette, cx| palette.follow(Some(folder), cx));
                return;
            }
            QuickOpenEvent::Open(target) => target.clone(),
        };
        match target {
            Target::Ticket(id) => self.select_task(id, window, cx),
            Target::Document(id) => self.show_document(id, cx),
            Target::Review(id) => {
                self.close_review(window, cx);
                self.show_rail(Rail::Reviews, cx);
                self.select_review(id, true, window, cx);
            }
            Target::Conversation(thread) => self.open_thread(&thread.project, &thread.id, window, cx),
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
        } else if self.workspace.projects().iter().any(|repo| repo == folder) {
            self.open_repo_file(folder, path, cx);
        } else {
            window.push_notification(Notification::error("That folder isn't a repo here"), cx);
        }
    }
}
