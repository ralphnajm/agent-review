//! The tabs of Repos' main area: the files opened from a repo's tree, and the
//! diffs of what a commit changed in a file ("repos.rs @ 1a2b3c4"), left to
//! right with the one showing highlighted. They're kept per repo in the
//! sidebar's state, so they come back with the app. The history panel
//! beside them lists the repo's commits, or those of the file open.

use std::path::Path;

use gpui::{
    AnyElement, AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::files::split_path;
use super::icons::{IconName, icon};
use super::repo_diff::RepoDiff;
use super::repo_history::{HistoryEvent, RepoHistory};
use super::repo_settings::RepoSettingsView;
use super::resize_handle::{Split, pane_visible, workspace_width};
use super::sizes::{IconSize, SizeExt as _, Text};
use super::workspace::WorkspaceView;
use ar_store::ui_state::{Pane, RepoPage, RepoTab, RepoTabs};

/// What a tab says: a file's name, or the file's name and the commit's short id.
fn label(tab: &RepoTab) -> String {
    match tab {
        RepoTab::File { path } => split_path(path).1,
        RepoTab::Commit { commit, path } => {
            format!("{} @ {}", split_path(path).1, commit.get(..7).unwrap_or(commit))
        }
        RepoTab::Settings => "Settings".to_owned(),
    }
}

impl WorkspaceView {
    fn tabs_of(&self, repo: &Path) -> RepoTabs {
        self.sidebar.repo_tabs.get(repo).cloned().unwrap_or_default()
    }

    /// The tab showing in `repo`.
    fn active_tab(&self, repo: &Path) -> Option<RepoTab> {
        let tabs = self.sidebar.repo_tabs.get(repo)?;
        tabs.tabs.get(tabs.active?).cloned()
    }

    /// Shows `tab`, opening it after the one showing unless it's open already.
    fn show_tab(&mut self, repo: &Path, tab: RepoTab, cx: &mut Context<Self>) {
        let tabs = self.sidebar.repo_tabs.entry(repo.to_path_buf()).or_default();
        let index = tabs.tabs.iter().position(|open| *open == tab).unwrap_or_else(|| {
            let at = tabs.active.map_or(tabs.tabs.len(), |active| (active + 1).min(tabs.tabs.len()));
            tabs.tabs.insert(at, tab);
            at
        });
        tabs.active = Some(index);
        self.tab_shown(repo, cx);
    }

    /// Shows what the tab showing in `repo` is, the file in the viewer, and notes the file open.
    pub(super) fn tab_shown(&mut self, repo: &Path, cx: &mut Context<Self>) {
        let file = if let Some(RepoTab::File { path }) = self.active_tab(repo) {
            let panel = self.repo_panel(repo, cx);
            if panel.read(cx).open_path() != Some(path.as_str()) {
                panel.update(cx, |panel, cx| panel.reveal(path.clone(), None, cx));
            }
            Some(path)
        } else {
            if let Some(panel) = self.repo_files.get(repo).filter(|panel| panel.read(cx).has_open()) {
                panel.update(cx, super::files::FilesPanel::close);
            }
            None
        };
        self.sidebar.repo_page = Some(RepoPage { repo: repo.to_path_buf(), file });
        cx.notify();
    }

    /// Opens `path` of `repo` in a tab, or switches to its tab.
    pub(super) fn open_file_tab(&mut self, repo: &Path, path: &str, cx: &mut Context<Self>) {
        self.show_tab(repo, RepoTab::File { path: path.to_owned() }, cx);
    }

    /// Opens `repo`'s settings as a tab, or switches to it.
    pub(super) fn open_settings_tab(&mut self, repo: &Path, cx: &mut Context<Self>) {
        self.show_tab(repo, RepoTab::Settings, cx);
    }

    /// Opens what `commit` changed in `path` as a tab of its own, after the one showing.
    pub(super) fn open_commit_tab(&mut self, repo: &Path, commit: &str, path: &str, cx: &mut Context<Self>) {
        let tab = RepoTab::Commit { commit: commit.to_owned(), path: path.to_owned() };
        self.show_tab(repo, tab, cx);
    }

    fn select_tab(&mut self, repo: &Path, index: usize, cx: &mut Context<Self>) {
        if let Some(tabs) = self.sidebar.repo_tabs.get_mut(repo).filter(|tabs| index < tabs.tabs.len()) {
            tabs.active = Some(index);
            self.tab_shown(repo, cx);
        }
    }

    /// Closes tab `index`: the one next to it shows, else the repo's overview.
    pub(super) fn close_tab(&mut self, repo: &Path, index: usize, cx: &mut Context<Self>) {
        let Some(tabs) = self.sidebar.repo_tabs.get_mut(repo).filter(|tabs| index < tabs.tabs.len()) else { return };
        tabs.tabs.remove(index);
        tabs.active = match tabs.active {
            Some(active) if active == index => (!tabs.tabs.is_empty()).then(|| index.min(tabs.tabs.len() - 1)),
            Some(active) if active > index => Some(active - 1),
            other => other,
        };
        self.tab_shown(repo, cx);
    }

    /// Goes back from the tab showing (Escape): it closes.
    pub(super) fn close_active_tab(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.sidebar.repo_page.as_ref().map(|page| page.repo.clone()) else { return };
        if let Some(active) = self.sidebar.repo_tabs.get(&repo).and_then(|tabs| tabs.active) {
            self.close_tab(&repo, active, cx);
        }
    }

    /// Shows `repo`'s overview, its tabs staying open.
    pub(super) fn show_overview(&mut self, repo: &Path, cx: &mut Context<Self>) {
        if let Some(tabs) = self.sidebar.repo_tabs.get_mut(repo) {
            tabs.active = None;
        }
        self.tab_shown(repo, cx);
    }

    /// Puts `repo`'s tabs back as they were, those of files still there; a repo
    /// saved before tabs opens the file it had open as its one tab.
    pub(super) fn restore_tabs(&mut self, repo: &Path, file: Option<String>) {
        let tabs = self.sidebar.repo_tabs.entry(repo.to_path_buf()).or_default();
        if tabs.tabs.is_empty()
            && let Some(file) = file
        {
            tabs.tabs.push(RepoTab::File { path: file });
            tabs.active = Some(0);
        }
        let active = tabs.active.and_then(|active| tabs.tabs.get(active)).cloned();
        tabs.tabs.retain(|tab| !matches!(tab, RepoTab::File { path } if !repo.join(path).is_file()));
        tabs.active = active.and_then(|active| tabs.tabs.iter().position(|tab| *tab == active));
    }

    /// Makes what the repo open in Repos shows beside its files: the history panel,
    /// listing the file showing, and the diff of a commit's tab.
    pub(super) fn prepare_repo_tabs(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.sidebar.repo_page.as_ref().map(|page| page.repo.clone()) else { return };
        let active = self.active_tab(&repo);
        let history = self.repo_history(&repo, cx);
        let path = active.as_ref().and_then(RepoTab::path).map(str::to_owned);
        history.update(cx, |history, cx| history.show(path, cx));
        if let Some(RepoTab::Commit { commit, path }) = active {
            let diff = self.repo_diff(&repo, cx);
            diff.update(cx, |diff, cx| diff.show(&commit, &path, cx));
        }
    }

    fn repo_history(&mut self, repo: &Path, cx: &mut Context<Self>) -> gpui::Entity<RepoHistory> {
        if let Some(history) = self.repo_history.get(repo) {
            return history.clone();
        }
        let history = cx.new(|cx| RepoHistory::new(repo.to_path_buf(), cx));
        let at = repo.to_path_buf();
        cx.subscribe(&history, move |this, _, event: &HistoryEvent, cx| {
            let HistoryEvent::Open { commit, path } = event;
            this.open_commit_tab(&at, commit, path, cx);
        })
        .detach();
        self.repo_history.insert(repo.to_path_buf(), history.clone());
        history
    }

    fn repo_diff(&mut self, repo: &Path, cx: &mut Context<Self>) -> gpui::Entity<RepoDiff> {
        if let Some(diff) = self.repo_diffs.get(repo) {
            return diff.clone();
        }
        let diff = cx.new(|cx| RepoDiff::new(repo.to_path_buf(), cx));
        self.repo_diffs.insert(repo.to_path_buf(), diff.clone());
        diff
    }

    /// The tab row of `repo`: each tab with a close button, the one showing highlighted;
    /// a middle click closes one. Nothing with no tab open.
    fn render_tab_row(&self, repo: &Path, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tabs = self.tabs_of(repo);
        if tabs.tabs.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let mut row = h_flex()
            .id("repo-tabs")
            .flex_none()
            .h(px(36.))
            .px_1()
            .gap_0p5()
            .items_center()
            .overflow_x_scroll()
            .border_b_1()
            .border_color(theme.border);
        for (index, tab) in tabs.tabs.iter().enumerate() {
            let active = tabs.active == Some(index);
            let label = SharedString::from(label(tab));
            let glyph = match tab {
                RepoTab::File { .. } => IconName::File,
                RepoTab::Commit { .. } => IconName::GitCommitVertical,
                RepoTab::Settings => IconName::Settings,
            };
            let (select, middle, close) = (repo.to_path_buf(), repo.to_path_buf(), repo.to_path_buf());
            row = row.child(
                h_flex()
                    .id(("repo-tab", index))
                    .role(gpui::Role::Tab)
                    .aria_label(label.clone())
                    .flex_none()
                    .h(px(28.))
                    .pl_2()
                    .pr_0p5()
                    .gap_1p5()
                    .items_center()
                    .rounded_md()
                    .cursor_pointer()
                    .text(Text::Sm, cx)
                    .text_color(if active { theme.foreground } else { theme.muted_foreground })
                    .when(active, |tab| tab.bg(theme.accent))
                    .hover(|tab| tab.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_tab(&select, index, cx)))
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            this.close_tab(&middle, index, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(icon(glyph, IconSize::Sm))
                    .child(div().max_w(px(220.)).truncate().child(label.clone()))
                    .child(
                        Button::new(("close-repo-tab", index))
                            .icon(icon(IconName::X, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Close")
                            .accessibility_label(format!("Close {label}"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_tab(&close, index, cx);
                            })),
                    ),
            );
        }
        Some(row.into_any_element())
    }

    /// A commit's diff tab: the file and the commit over the diff.
    fn render_commit_tab(&mut self, repo: &Path, commit: &str, path: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (dir, name) = split_path(path);
        let diff = self.repo_diff(repo, cx);
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .h(px(40.))
                    .px_3()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name.clone())))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text(Text::Sm, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(dir.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text(Text::Sm, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(commit.get(..7).unwrap_or(commit).to_owned())),
                    ),
            )
            .child(div().flex_1().min_h_0().child(diff))
            .into_any_element()
    }

    /// A repo's settings tab: its worktrees and agent setup, and Remove repo.
    fn render_settings_tab(&mut self, repo: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        // Follows the agents enabled now: a view made for another agent is made again.
        let agent = self.agents.first().cloned();
        let current = self
            .repo_settings_tabs
            .get(repo)
            .filter(|view| view.read(cx).agent_kind() == agent.as_ref().map(|agent| agent.kind));
        let view = if let Some(view) = current {
            view.clone()
        } else {
            let at = repo.to_path_buf();
            let view = cx.new(|cx| {
                let mut view = RepoSettingsView::new(at, agent, cx);
                view.embed();
                view
            });
            self.repo_settings_tabs.insert(repo.to_path_buf(), view.clone());
            view
        };
        // Taking it off the list leaves its folder and its chats alone.
        let removed = repo.to_path_buf();
        let remove = Button::new("remove-repo")
            .icon(icon(IconName::X, IconSize::Sm))
            .label("Remove repo")
            .small()
            .outline()
            .on_click(cx.listener(move |this, _, window, cx| this.remove_repo(&removed, window, cx)));
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .w_full()
                    .max_w(px(760.))
                    .mx_auto()
                    .px_4()
                    .pt_8()
                    .pb_4()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text(Text::Sm, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(repo.display().to_string())),
                    )
                    .child(remove),
            )
            .child(div().w_full().max_w(px(760.)).mx_auto().px_4().pb_8().child(view))
            .into_any_element()
    }

    /// The main area of a repo open in Repos: its tabs over the tab showing (the overview
    /// with none), and the history panel beside, while it's shown.
    pub(super) fn render_repo_tabs(&mut self, repo: &Path, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let body = match self.active_tab(repo) {
            Some(RepoTab::Commit { commit, path }) => Some(self.render_commit_tab(repo, &commit, &path, cx)),
            Some(RepoTab::Settings) => Some(self.render_settings_tab(repo, cx)),
            Some(RepoTab::File { .. }) => {
                let panel = self.repo_files.get(repo).cloned();
                panel.and_then(|panel| panel.update(cx, |panel, cx| panel.render_file(None, window, cx)))
            }
            None => None,
        };
        let body = body.unwrap_or_else(|| self.render_repo_overview(repo, cx));
        let tabs = self.render_tab_row(repo, cx);
        let main = v_flex().flex_1().min_w_0().h_full().children(tabs).child(div().flex_1().min_h_0().child(body));
        if !pane_visible(Pane::RepoHistory) {
            return main.into_any_element();
        }
        let split = Split::panel(Pane::RepoHistory, px(320.), workspace_width(window, cx), window, cx);
        let history = self.repo_history(repo, cx);
        h_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_start()
            .child(main)
            .child(
                div()
                    .id("repo-history")
                    .w(split.width)
                    .flex_none()
                    .h_full()
                    .border_l_1()
                    .border_color(cx.theme().border)
                    .child(history),
            )
            .child(split.handle(window, cx, None))
            .into_any_element()
    }
}
