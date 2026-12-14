//! Repos' history panel, beside the file or diff open: the repo's commits on
//! its current branch, or the open file's (renames followed), newest first,
//! with a page showing at once and the next as the list scrolls. A commit of
//! the repo's history opens onto the files it changed; each of its rows, in a
//! file's history, opens that file's diff in the commit. Nothing here runs
//! git: it follows what the git connector read (`ar_store::git_history`, and
//! `git_content` for a commit's files) and asks it for more.

use std::path::PathBuf;

use gpui::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::clock::now;
use crate::data::Live;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::Entity as _;
use ar_repo::files::FileChange;
use ar_store::git_content::{self, Content, ContentRequest, GitContentAction};
use ar_store::git_history::{self, GitHistory, GitHistoryAction, HistoryRequest};
use ar_store::threads::relative_time;

/// What the panel tells whoever shows it.
pub enum HistoryEvent {
    /// The user picked what `commit` changed in `path`.
    Open { commit: String, path: String },
}

impl EventEmitter<HistoryEvent> for RepoHistory {}

/// A row of the list: all one height, so the list can be uniform.
#[derive(Debug, Clone)]
enum Item {
    Commit(usize),
    /// A file of the open commit, by its place among its files.
    File(usize),
}

/// The history panel of one repo.
pub struct RepoHistory {
    root: PathBuf,
    name: String,
    /// The file whose history it lists; none for the repo's.
    path: Option<String>,
    history: Option<Entity<Live<Option<GitHistory>>>>,
    /// The requests for histories, for a failure to say.
    requests: Entity<Live<Vec<HistoryRequest>>>,
    content: Entity<Live<Vec<ContentRequest>>>,
    /// The commit opened onto its files (in the repo's history), and its files once read.
    open: Option<String>,
    files: Vec<FileChange>,
    waiting: bool,
    /// How deep the history was asked for, so scrolling asks for the next page once.
    asked: usize,
    scroll: UniformListScrollHandle,
    reading: Task<()>,
    subscriptions: Vec<Subscription>,
}

impl RepoHistory {
    pub fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
        let name = crate::ui::sidebar::path_name(&root);
        let requests = Live::new(&[HistoryRequest::KIND], crate::data::all::<HistoryRequest>, cx);
        let content = Live::new(&[ContentRequest::KIND], git_content::all_requests, cx);
        let subscriptions = vec![
            cx.observe(&requests, |_, _, cx| cx.notify()),
            // The files of the commit opened came, or couldn't.
            cx.observe(&content, |this, _, cx| {
                if this.waiting {
                    this.read_files(cx);
                }
            }),
        ];
        Self {
            root,
            name,
            path: None,
            history: None,
            requests,
            content,
            open: None,
            files: Vec::new(),
            waiting: false,
            asked: 0,
            scroll: UniformListScrollHandle::new(),
            reading: Task::ready(()),
            subscriptions,
        }
    }

    /// Lists the history of `path` (the repo's, with none), asking for it.
    pub fn show(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        if self.history.is_some() && self.path == path {
            return;
        }
        self.path.clone_from(&path);
        self.open = None;
        self.files.clear();
        self.waiting = false;
        let root = self.root.clone();
        let at = root.clone();
        self.history =
            Some(Live::new(&[GitHistory::KIND], move |read| git_history::history(read, &at, path.as_deref()), cx));
        if let Some(history) = &self.history {
            self.subscriptions.truncate(2);
            self.subscriptions.push(cx.observe(history, |_, _, cx| cx.notify()));
        }
        self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        // As deep as it is, so the connector reads it as a page that adds nothing.
        let kept = self.history.as_ref().and_then(|history| history.read(cx).get().as_ref().map(|h| h.commits.len()));
        self.asked = kept.unwrap_or(0).max(git_history::PAGE);
        self.ask(self.asked, cx);
    }

    fn ask(&self, want: usize, cx: &mut Context<Self>) {
        let action = GitHistoryAction::Ask { root: self.root.clone(), path: self.path.clone(), want };
        crate::data::apply(ar_data::Actor::App, action, cx);
    }

    fn history<'a>(&'a self, cx: &'a Context<Self>) -> Option<&'a GitHistory> {
        self.history.as_ref()?.read(cx).get().as_ref()
    }

    /// Asks for the next page as the list nears its end.
    fn near_end(&mut self, shown_to: usize, cx: &mut Context<Self>) {
        let Some(history) = self.history(cx) else { return };
        let (len, more) = (history.commits.len(), history.more);
        if more && shown_to + 10 >= len && self.asked <= len {
            self.asked = len + git_history::PAGE;
            let want = self.asked;
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |this, cx| this.ask(want, cx)));
        }
    }

    /// Opens `commit` onto its files, or closes it again.
    fn toggle(&mut self, commit: &str, cx: &mut Context<Self>) {
        if self.open.as_deref() == Some(commit) {
            self.open = None;
            self.files.clear();
        } else {
            self.open = Some(commit.to_owned());
            self.files.clear();
            self.waiting = false;
            self.read_files(cx);
        }
        cx.notify();
    }

    /// Reads the files the open commit changed, from the cache; the connector is asked when it's not there.
    fn read_files(&mut self, cx: &mut Context<Self>) {
        let Some(commit) = self.open.clone() else { return };
        let content = Content::Commit { commit: commit.clone() };
        let cache = git_content::cache_dir();
        let wanted = content.clone();
        let read = cx.background_spawn(async move { git_content::diff(&cache, &wanted).map(|diff| diff.files()) });
        let failed = self.content.read(cx).get().iter().find(|request| request.content == content).cloned();
        let root = self.root.clone();
        self.reading = cx.spawn(async move |this, cx| {
            let read = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.open.as_deref() != Some(commit.as_str()) {
                    return;
                }
                match read {
                    Some(files) => {
                        this.waiting = false;
                        this.files = files;
                    }
                    None if !this.waiting => {
                        this.waiting = true;
                        crate::data::apply(ar_data::Actor::App, GitContentAction::Ask { root, content }, cx);
                    }
                    None if failed.is_some_and(|request| request.failed.is_some()) => this.waiting = false,
                    None => {}
                }
                cx.notify();
            });
        });
    }

    /// The rows: the commits, the open one followed by its files.
    fn items(&self, history: &GitHistory) -> Vec<Item> {
        let mut items = Vec::with_capacity(history.commits.len() + self.files.len());
        for (index, commit) in history.commits.iter().enumerate() {
            items.push(Item::Commit(index));
            if self.path.is_none() && self.open.as_deref() == Some(commit.id.as_str()) {
                items.extend((0..self.files.len()).map(Item::File));
            }
        }
        items
    }

    fn render_row(&self, item: &Item, history: &GitHistory, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let row = |id: (&'static str, usize)| {
            h_flex()
                .id(id)
                .w_full()
                .h(px(48.))
                .px_3()
                .gap_2()
                .items_center()
                .cursor_pointer()
                .hover(|row| row.bg(theme.list_hover))
        };
        match item {
            Item::Commit(index) => {
                let commit = &history.commits[*index];
                let id = commit.id.clone();
                let target = commit.path.clone();
                let details =
                    format!("{} · {} · {}", commit.author, relative_time(now(), commit.time), commit.short_id());
                let open = self.open.as_deref() == Some(commit.id.as_str());
                row(("history-commit", *index))
                    .role(gpui::Role::ListItem)
                    .aria_label(SharedString::from(commit.subject.clone()))
                    .aria_value(SharedString::from(details.clone()))
                    .when(open, |row| row.bg(theme.list_active))
                    .on_click(cx.listener(move |this, _, _, cx| match &target {
                        Some(path) => cx.emit(HistoryEvent::Open { commit: id.clone(), path: path.clone() }),
                        None => this.toggle(&id, cx),
                    }))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(SharedString::from(commit.subject.clone())))
                            .child(
                                div()
                                    .truncate()
                                    .text(Text::Sm, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(details)),
                            ),
                    )
                    .into_any_element()
            }
            Item::File(index) => {
                let Some(commit) = self.open.clone() else { return div().into_any_element() };
                let file = &self.files[*index];
                let path = file.path.clone();
                row(("history-file", *index))
                    .role(gpui::Role::ListItem)
                    .aria_label(SharedString::from(file.path.clone()))
                    .pl_6()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HistoryEvent::Open { commit: commit.clone(), path: path.clone() });
                    }))
                    .child(icon(IconName::File, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(file.path.clone())))
                    .into_any_element()
            }
        }
    }
}

impl Render for RepoHistory {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let title = SharedString::from(match &self.path {
            Some(path) => format!("History · {path}"),
            None => format!("History · {}", self.name),
        });
        let header = h_flex()
            .flex_none()
            .h_10()
            .px_3()
            .border_b_1()
            .border_color(theme.border)
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .id("history-title")
                    .role(gpui::Role::Label)
                    .aria_value(title.clone())
                    .min_w_0()
                    .truncate()
                    .child(title),
            );

        let history = self.history(cx).cloned();
        let failed = self
            .requests
            .read(cx)
            .get()
            .iter()
            .find(|request| request.root == self.root && request.path == self.path)
            .and_then(|request| request.failed.clone());
        let body: AnyElement = match history {
            // Not read yet: an empty list, so nothing shifts when it is.
            None => match failed {
                Some(error) => note(format!("Couldn't read the history: {error}"), cx),
                None => div().into_any_element(),
            },
            Some(history) if history.commits.is_empty() => note("No commits yet".to_owned(), cx),
            Some(history) => {
                let items = self.items(&history);
                let count = items.len();
                uniform_list(
                    "history-rows",
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                        this.near_end(range.end, cx);
                        range.map(|index| this.render_row(&items[index], &history, cx)).collect()
                    }),
                )
                .track_scroll(&self.scroll)
                .size_full()
                .into_any_element()
            }
        };
        v_flex().size_full().child(header).child(div().flex_1().min_h_0().font_weight(FontWeight::NORMAL).child(body))
    }
}

fn note(text: String, cx: &Context<RepoHistory>) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .px_4()
        .text(Text::Sm, cx)
        .text_color(cx.theme().muted_foreground)
        .child(SharedString::from(text))
        .into_any_element()
}
