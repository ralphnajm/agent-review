//! Repos: the repos added, listed in the sidebar by name with their branch,
//! each opening onto its files (the file viewer's tree, `ui::files`); in the
//! main area, a repo's overview or the file opened from its tree.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::board::Rail;
use super::empty::empty_state;
use super::files::{FileEvent, FilesPanel};
use super::sidebar::{chevron, path_name};
use super::workspace::WorkspaceView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::worktree::{self, Listed};
use ar_store::ui_state::{RepoPage, SidebarGroup, SidebarState};

/// A repo's remote and worktrees, as last read for its overview.
#[derive(Debug, Clone, Default)]
pub struct RepoFacts {
    pub remote: Option<String>,
    /// Every worktree, the main checkout first.
    pub worktrees: Vec<Listed>,
    /// Whether they were read yet.
    pub read: bool,
}

impl RepoFacts {
    /// Reads them, off the UI thread.
    fn read(repo: &Path) -> Self {
        let remote = ar_repo::git::Repo::discover(repo).ok().and_then(|git| git.remote_url());
        Self { remote, worktrees: worktree::all_worktrees(repo), read: true }
    }
}

impl WorkspaceView {
    /// The repos, by name.
    fn repos_by_name(&self) -> Vec<PathBuf> {
        let mut repos = self.workspace.projects().to_vec();
        repos.sort_by_cached_key(|repo| (path_name(repo).to_lowercase(), repo.clone()));
        repos
    }

    /// Makes what Repos shows before it's drawn: each repo's folder, for its
    /// branch and changes, and the file tree of those open; forgets repos removed.
    pub(super) fn prepare_repos(&mut self, cx: &mut Context<Self>) {
        let repos = self.workspace.projects().to_vec();
        self.repo_files.retain(|repo, _| repos.contains(repo));
        self.repo_facts.retain(|repo, _| repos.contains(repo));
        if self.sidebar.repo_page.as_ref().is_some_and(|page| !repos.contains(&page.repo)) {
            self.sidebar.repo_page = None;
        }
        if self.rail() != Rail::Repos {
            return;
        }
        for repo in &repos {
            self.folder(repo, cx);
            if self.sidebar.expanded.contains(&SidebarGroup::Repo(repo.clone())) {
                self.repo_panel(repo, cx);
            }
        }
        if let Some(repo) = self.sidebar.repo_page.as_ref().map(|page| page.repo.clone())
            && !self.repo_facts.contains_key(&repo)
        {
            self.read_repo_facts(&repo, cx);
        }
    }

    /// Puts Repos back as it was: the file open, or the overview.
    pub(super) fn restore_repos(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.sidebar.repo_page.clone() else { return };
        if !self.workspace.projects().contains(&page.repo) {
            self.sidebar.repo_page = None;
            return;
        }
        let panel = self.repo_panel(&page.repo, cx);
        if let Some(file) = page.file {
            panel.update(cx, |panel, cx| panel.reveal(file, None, cx));
        }
    }

    /// Notes in `sidebar` the folders open in each repo's tree and the file open in Repos.
    pub(super) fn note_repos(&self, sidebar: &mut SidebarState, cx: &App) {
        for (repo, panel) in &self.repo_files {
            sidebar.expanded.retain(|group| !matches!(group, SidebarGroup::RepoFolder(of, _) if of == repo));
            let open = panel.read(cx).expanded().iter();
            sidebar.expanded.extend(open.map(|path| SidebarGroup::RepoFolder(repo.clone(), path.clone())));
        }
        if let Some(page) = &mut sidebar.repo_page {
            page.file = self.repo_files.get(&page.repo).and_then(|panel| panel.read(cx).open_path().map(str::to_owned));
        }
    }

    /// The file tree and file view of `repo`, made when first needed, with its folders open as they were.
    fn repo_panel(&mut self, repo: &Path, cx: &mut Context<Self>) -> Entity<FilesPanel> {
        if let Some(panel) = self.repo_files.get(repo) {
            return panel.clone();
        }
        let folder = self.folder(repo, cx);
        let open: Vec<String> = self
            .sidebar
            .expanded
            .iter()
            .filter_map(|group| match group {
                SidebarGroup::RepoFolder(of, path) if of == repo => Some(path.clone()),
                _ => None,
            })
            .collect();
        let panel = cx.new(|cx| {
            let mut panel = FilesPanel::new(folder, repo.to_path_buf(), cx);
            panel.set_back("Back to the repo  Esc");
            panel.expand(open, cx);
            panel
        });
        let at = repo.to_path_buf();
        cx.subscribe(&panel, move |this, _, event: &FileEvent, cx| match event {
            FileEvent::Opened(path) => {
                this.sidebar.repo_page = Some(RepoPage { repo: at.clone(), file: Some(path.clone()) });
                cx.notify();
            }
        })
        .detach();
        cx.observe(&panel, |_, _, cx| cx.notify()).detach();
        self.repo_files.insert(repo.to_path_buf(), panel.clone());
        panel
    }

    /// Opens `path` of `repo` in Repos, as a file picked from its tree.
    pub(super) fn open_repo_file(&mut self, repo: &Path, path: String, cx: &mut Context<Self>) {
        let panel = self.repo_panel(repo, cx);
        panel.update(cx, |panel, cx| panel.reveal(path.clone(), None, cx));
        self.sidebar.repo_page = Some(RepoPage { repo: repo.to_path_buf(), file: Some(path) });
        self.show_rail(Rail::Repos, cx);
    }

    /// Shows `repo`'s files under its row, or hides them.
    fn toggle_repo(&mut self, repo: &Path, cx: &mut Context<Self>) {
        let group = SidebarGroup::Repo(repo.to_path_buf());
        if !self.sidebar.expanded.remove(&group) {
            self.sidebar.expanded.insert(group);
            self.repo_panel(repo, cx);
        }
        cx.notify();
    }

    /// Opens `repo`'s overview in Repos.
    pub(super) fn open_repo_overview(&mut self, repo: &Path, cx: &mut Context<Self>) {
        if let Some(panel) = self.repo_files.get(repo) {
            panel.update(cx, FilesPanel::close);
        }
        self.sidebar.repo_page = Some(RepoPage { repo: repo.to_path_buf(), file: None });
        self.read_repo_facts(repo, cx);
        self.show_rail(Rail::Repos, cx);
    }

    /// Closes the file open in Repos, back to its repo's overview.
    pub(super) fn close_repo_file(&mut self, cx: &mut Context<Self>) {
        let Some(page) = &self.sidebar.repo_page else { return };
        if let Some(panel) = self.repo_files.get(&page.repo) {
            panel.update(cx, FilesPanel::close);
        }
    }

    /// Reads `repo`'s remote and worktrees again, in the background.
    fn read_repo_facts(&mut self, repo: &Path, cx: &mut Context<Self>) {
        self.repo_facts.entry(repo.to_path_buf()).or_default();
        let repo = repo.to_path_buf();
        let at = repo.clone();
        let work = cx.background_spawn(async move { RepoFacts::read(&at) });
        cx.spawn(async move |this, cx| {
            let facts = work.await;
            let _ = this.update(cx, |this, cx| {
                // Not for a repo removed meanwhile.
                if let Some(known) = this.repo_facts.get_mut(&repo) {
                    *known = facts;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Opens Settings on `repo`'s settings.
    fn open_repo_settings(&mut self, repo: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.open_app_settings(window, cx);
        if let Some(page) = &self.app_settings {
            let repo = repo.to_path_buf();
            page.update(cx, |page, cx| page.open_repo(repo, window, cx));
        }
    }

    /// Starts a chat working in `repo`'s checkout.
    fn new_chat_in(&mut self, repo: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.new_thread(repo, window, cx);
        Self::note_pick(repo, false);
        if let Some(chat) = self.active_chat().cloned() {
            chat.update(cx, |chat, cx| chat.focus_input(window, cx));
        }
    }

    /// The sidebar's top row in Repos: its name and Add repo.
    pub(super) fn render_repos_bar(cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        h_flex()
            .pl_3()
            .pr_2()
            .justify_between()
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child("Repos"))
            .child(
                Button::new("add-repo")
                    .icon(icon(IconName::Plus, IconSize::Sm))
                    .ghost()
                    .small()
                    .accessibility_label("Add repo")
                    .tooltip("Add repo")
                    .on_click(cx.listener(|_, _, window, cx| Self::add_repo_to_repos(window, cx))),
            )
    }

    /// The repos, by name, each with its files under it while open.
    pub(super) fn render_repos_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let repos = self.repos_by_name();
        if repos.is_empty() {
            return div()
                .px_3()
                .py_2()
                .text_color(cx.theme().muted_foreground)
                .child("No repos yet")
                .into_any_element();
        }
        let mut list = v_flex().gap_0p5();
        for (index, repo) in repos.iter().enumerate() {
            list = list.child(self.render_repo_row(index, repo, cx));
            if self.sidebar.expanded.contains(&SidebarGroup::Repo(repo.clone()))
                && let Some(panel) = self.repo_files.get(repo).cloned()
            {
                let page = self.sidebar.repo_page.as_ref();
                let mark_open = page.is_some_and(|page| page.repo == *repo);
                let rows = panel.update(cx, |panel, cx| panel.render_tree(1, mark_open, cx));
                let tree = if rows.is_empty() {
                    div()
                        .pl_10()
                        .h_7()
                        .flex()
                        .items_center()
                        .text_color(cx.theme().muted_foreground)
                        .child("No files")
                        .into_any_element()
                } else {
                    v_flex().mx_1().children(rows).into_any_element()
                };
                list = list.child(div().id(("repo-tree", index)).child(tree));
            }
        }
        list.into_any_element()
    }

    fn render_repo_row(&self, index: usize, repo: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let name = path_name(repo);
        let folder = self.folders.get(repo).map(|folder| folder.read(cx));
        let branch = folder.and_then(|folder| folder.info.branch.clone());
        let dirty = folder.is_some_and(|folder| !folder.changes.files.is_empty());
        let open = self.sidebar.expanded.contains(&SidebarGroup::Repo(repo.to_path_buf()));
        let selected = self.sidebar.repo_page.as_ref().is_some_and(|page| page.repo == repo)
            && self.repo_files.get(repo).is_none_or(|panel| !panel.read(cx).has_open());
        let (toggled, clicked) = (repo.to_path_buf(), repo.to_path_buf());
        let view = cx.weak_entity();
        let menu_repo = repo.to_path_buf();
        let hide_or_show = if open { "Hide files" } else { "Show files" };
        let label = [Some(name.clone()), branch.clone(), dirty.then(|| "Uncommitted changes".to_owned())]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        h_flex()
            .id(("repo", index))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(label))
            .mx_1()
            .h_8()
            .pl_0p5()
            .pr_2()
            .gap_1()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| this.open_repo_overview(&clicked, cx)))
            .child(
                Button::new("repo-toggle")
                    .icon(icon(chevron(open), IconSize::Sm))
                    .ghost()
                    .small()
                    .accessibility_label(SharedString::from(format!("{hide_or_show} of {name}")))
                    .tooltip(hide_or_show)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_repo(&toggled, cx);
                    })),
            )
            .child(icon(IconName::FolderGit2, IconSize::Md).text_color(if selected {
                theme.primary
            } else {
                theme.muted_foreground
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |name| name.font_weight(FontWeight::SEMIBOLD))
                    .child(SharedString::from(name.clone())),
            )
            .when_some(branch, |row, branch| {
                row.child(
                    div()
                        .flex_shrink(1.)
                        .min_w_0()
                        .max_w_1_2()
                        .truncate()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(branch)),
                )
            })
            .when(dirty, |row| {
                row.child(
                    div()
                        .id("repo-dirty")
                        .flex_none()
                        .size(gpui::px(6.))
                        .rounded_full()
                        .bg(theme.warning)
                        .tooltip(|window, cx| Tooltip::new("Uncommitted changes").build(window, cx)),
                )
            })
            .context_menu(move |menu, _, _| {
                let (chat, reveal, settings) = (view.clone(), menu_repo.clone(), view.clone());
                let (chat_repo, settings_repo) = (menu_repo.clone(), menu_repo.clone());
                menu.item(
                    PopupMenuItem::new("New chat in this repo")
                        .icon(icon(IconName::MessagesSquare, IconSize::Sm))
                        .on_click(move |_, window, cx| {
                            let _ = chat.update(cx, |this, cx| this.new_chat_in(&chat_repo, window, cx));
                        }),
                )
                .item(
                    PopupMenuItem::new("Reveal in folder")
                        .icon(icon(IconName::FolderOpen, IconSize::Sm))
                        .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                )
                .item(
                    PopupMenuItem::new("Settings").icon(icon(IconName::Settings, IconSize::Sm)).on_click(
                        move |_, window, cx| {
                            let _ = settings.update(cx, |this, cx| this.open_repo_settings(&settings_repo, window, cx));
                        },
                    ),
                )
            })
            .into_any_element()
    }

    /// The title bar's header in Repos: the repo shown.
    pub(super) fn render_repos_header(&self, cx: &App) -> AnyElement {
        let name = self.sidebar.repo_page.as_ref().map_or_else(|| "Repos".to_owned(), |page| path_name(&page.repo));
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::FolderGit2, IconSize::Sm).text_color(cx.theme().muted_foreground))
            .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
            .into_any_element()
    }

    /// Repos' main area: the file open, or the repo's overview.
    pub(super) fn render_repos_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(page) = self.sidebar.repo_page.clone() else {
            let (title, hint) = if self.workspace.projects().is_empty() {
                ("No repos", "Add a repo to see its files here.")
            } else {
                ("No repo open", "Pick a repo or one of its files in the sidebar.")
            };
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(empty_state(IconName::FolderGit2, title, hint, None, cx))
                .into_any_element();
        };
        let file = self
            .repo_files
            .get(&page.repo)
            .cloned()
            .and_then(|panel| panel.update(cx, |panel, cx| panel.render_file(None, window, cx)));
        let body = file.unwrap_or_else(|| self.render_repo_overview(&page.repo, cx));
        div().flex_1().min_w_0().h_full().child(body).into_any_element()
    }

    /// A repo at a glance: where it is, its branch and remote, its worktrees and a way to its settings.
    fn render_repo_overview(&self, repo: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let folder = self.folders.get(repo).map(|folder| folder.read(cx));
        let is_repo = folder.is_none_or(|folder| folder.info.root.is_some());
        let branch = folder.and_then(|folder| folder.info.branch.clone());
        let changed = folder.map_or(0, |folder| folder.changes.files.len());
        let facts = self.repo_facts.get(repo).cloned().unwrap_or_default();
        let fact = |label: &'static str, glyph: IconName, value: String| {
            h_flex()
                .id(label)
                .role(gpui::Role::Label)
                .aria_value(SharedString::from(format!("{label}: {value}")))
                .gap_3()
                .min_h_8()
                .child(icon(glyph, IconSize::Md).text_color(theme.muted_foreground))
                .child(div().w_24().flex_none().text_color(theme.muted_foreground).child(label))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(value)))
        };
        let reading = |value: Option<String>, none: &str| {
            if facts.read { value.unwrap_or_else(|| none.to_owned()) } else { "…".to_owned() }
        };
        let branch = match (is_repo, branch) {
            (false, _) => "Not a Git repo".to_owned(),
            (true, Some(branch)) if changed > 0 => {
                format!("{branch} · {changed} uncommitted {}", if changed == 1 { "file" } else { "files" })
            }
            (true, Some(branch)) => branch,
            (true, None) => "Detached".to_owned(),
        };
        let worktrees = facts.worktrees.iter().enumerate().map(|(index, listed)| {
            let main = index == 0;
            let agents = !main && worktree::is_agents(repo, &listed.folder);
            let shown = listed
                .folder
                .strip_prefix(repo)
                .ok()
                .filter(|_| !main)
                .map_or_else(|| listed.folder.display().to_string(), |inside| inside.display().to_string());
            let tag = if main {
                Some("Main checkout")
            } else if agents {
                Some("Agent")
            } else {
                None
            };
            let branch = listed.branch.clone().unwrap_or_else(|| "Detached".to_owned());
            let label = [Some(branch.as_str()), Some(shown.as_str()), tag].into_iter().flatten().collect::<Vec<_>>();
            h_flex()
                .id(("worktree", index))
                .role(gpui::Role::ListItem)
                .aria_label(SharedString::from(label.join(" · ")))
                .gap_3()
                .h_8()
                .child(icon(IconName::GitBranch, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().flex_none().max_w_64().truncate().child(SharedString::from(branch)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(shown)),
                )
                .children(tag.map(|tag| {
                    div()
                        .flex_none()
                        .px_1p5()
                        .rounded_md()
                        .bg(theme.secondary)
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(tag)
                }))
        });
        let worktree_count = facts.worktrees.len();
        let settings_repo = repo.to_path_buf();
        v_flex()
            .id("repo-overview")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .max_w(gpui::px(720.))
                    .mx_auto()
                    .px_6()
                    .py_6()
                    .gap_4()
                    .text(Text::Sm, cx)
                    .child(
                        h_flex()
                            .gap_3()
                            .child(icon(IconName::FolderGit2, IconSize::Xl).text_color(theme.primary))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text(Text::Xl, cx)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(path_name(repo))),
                            )
                            .child(
                                Button::new("repo-settings")
                                    .icon(icon(IconName::Settings, IconSize::Sm))
                                    .label("Settings")
                                    // Named apart from the repo menu's Settings.
                                    .accessibility_label(SharedString::from(format!("Settings of {}", path_name(repo))))
                                    .ghost()
                                    .small()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_repo_settings(&settings_repo, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .child(fact("Path", IconName::Folder, repo.display().to_string()))
                            .child(fact("Branch", IconName::GitBranch, branch))
                            .when(is_repo, |facts_list| {
                                facts_list.child(fact("Remote", IconName::Globe, reading(facts.remote.clone(), "None")))
                            }),
                    )
                    .when(is_repo, |overview| {
                        overview.child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .pt_2()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(if facts.read {
                                            format!("Worktrees ({worktree_count})")
                                        } else {
                                            "Worktrees".to_owned()
                                        })),
                                )
                                .children(worktrees),
                        )
                    }),
            )
            .into_any_element()
    }
}
