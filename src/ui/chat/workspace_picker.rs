//! The new chat's repo and checkout menu: where the chat works, picked
//! before its first message, in two steps. First No repo, a repo or a repo
//! added from here; then, for a repo, its checkout or a new worktree of it.
//! Repos are managed in Settings.

use std::path::{Path, PathBuf};

use gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, StyleRefinement, Styled as _, Task,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::Button;
use gpui_component::input::{Backspace, Escape};
use gpui_component::list::{List, ListDelegate, ListItem, ListState};
use gpui_component::popover::Popover;
use gpui_component::{ActiveTheme as _, IndexPath, h_flex};

use super::ChatView;
use crate::agents;
use crate::ui::files::Folder;
use crate::ui::icons::{IconName, icon};
use crate::ui::places;
use crate::ui::sidebar::{matches_query, path_name};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::WorkspaceView;
use ar_repo::files::WorkspaceInfo;
use ar_store::settings;
use ar_store::ui_state::RepoPick;

pub(super) fn checkout_label(info: &WorkspaceInfo, repo: &Path) -> String {
    if info.worktree_of.is_some() && info.folder != repo {
        return info.name();
    }
    info.branch.clone().unwrap_or_else(|| if info.root.is_some() { "Detached HEAD" } else { "Local folder" }.into())
}

pub(super) type PickerList = ListState<WorkspacePicker>;

struct Repo {
    path: PathBuf,
    folder: Entity<Folder>,
}

/// Which of the two menus the picker shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Repos,
    /// The checkouts of the repo at this index.
    Repo(usize),
}

#[derive(Clone, Copy)]
enum Action {
    /// A folder of its own, outside any repository.
    NoRepo,
    /// Open the repo's checkouts.
    Repo(usize),
    /// Back to the repos.
    Back,
    Checkout {
        repo: usize,
        worktree: bool,
    },
    ShowFiles,
    AddRepo,
}

#[derive(Clone)]
struct Choice {
    label: String,
    glyph: IconName,
    action: Action,
    current: bool,
    /// What assistive technology reads, where the label alone isn't enough.
    accessible: Option<String>,
}

impl Choice {
    fn new(label: impl Into<String>, glyph: IconName, action: Action) -> Self {
        Self { label: label.into(), glyph, action, current: false, accessible: None }
    }
}

pub(super) struct WorkspacePicker {
    chat: WeakEntity<ChatView>,
    /// Where the chat works now: one of `repos`, or no repo.
    repo: PathBuf,
    /// Where the chats with no repo are kept.
    no_repo: PathBuf,
    /// Whether no repo was picked for the chat, rather than none yet.
    no_repo_picked: bool,
    repos: Vec<Repo>,
    offers_worktrees: bool,
    new_worktree: bool,
    /// Whether the chat's own repo offers to show its files.
    show_files: bool,
    can_add_repo: bool,
    stage: Stage,
    /// The repo whose checkouts were left, for selecting it again.
    choices_origin: Option<usize>,
    query: String,
    selected: Option<IndexPath>,
}

impl ChatView {
    pub(super) fn offers_worktrees(&self, cx: &App) -> bool {
        let thread = self.thread(cx);
        thread.transcript.items.is_empty()
            && thread.transcript.session_id.is_none()
            && thread.agent_kind().and_then(agents::adapter).is_some_and(ar_agents::Adapter::worktrees)
    }

    pub(super) fn render_workspace_picker(&self, chip: Button, cx: &mut Context<Self>) -> AnyElement {
        let chat = cx.weak_entity();
        let list = self.workspace_picker.clone();
        Popover::new("workspace-picker")
            .anchor(Anchor::BottomLeft)
            .open(list.is_some())
            .p_1()
            .trigger_style(StyleRefinement::default().min_w_0().flex_shrink_1())
            .trigger(chip)
            .on_open_change(move |open, window, cx| {
                let _ = chat.update(cx, |chat, cx| {
                    chat.workspace_picker = open.then(|| chat.open_workspace_picker(window, cx));
                    cx.notify();
                });
            })
            .content(move |_, _, cx| {
                let popover = cx.weak_entity();
                let escape_list = list.clone();
                let backspace_list = list.clone();
                let placeholder = match list.as_ref().map(|list| list.read(cx).delegate().stage) {
                    Some(Stage::Repo(_)) => "Search branches",
                    _ => "Search repos",
                };
                div()
                    .id("workspace-picker-content")
                    // The second menu goes back to the first; the first closes.
                    .capture_action(move |_: &Escape, window, cx| {
                        let back = escape_list.as_ref().is_some_and(|list| {
                            list.update(cx, |list, cx| list.delegate_mut().back(false, window, cx))
                        });
                        if !back {
                            let _ = popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                        }
                        cx.stop_propagation();
                    })
                    .capture_action(move |_: &Backspace, window, cx| {
                        let back = backspace_list
                            .as_ref()
                            .is_some_and(|list| list.update(cx, |list, cx| list.delegate_mut().back(true, window, cx)));
                        if back {
                            cx.stop_propagation();
                        }
                    })
                    .children(
                        list.as_ref()
                            .map(|list| List::new(list).w(px(288.)).max_h(px(288.)).search_placeholder(placeholder)),
                    )
            })
            .into_any_element()
    }

    fn open_workspace_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<PickerList> {
        let no_repo = settings::no_repo_dir();
        let in_no_repo = self.cwd == no_repo;
        let mut repos = Vec::new();
        if !in_no_repo {
            repos.push(Repo { path: self.cwd.clone(), folder: self.folder.clone() });
        }
        let workspace = self.workspace.as_ref().and_then(WeakEntity::upgrade);
        if let Some(workspace) = &workspace {
            workspace.update(cx, |workspace, cx| {
                for path in workspace.workspace.repos().to_vec() {
                    if path != self.cwd {
                        let folder = workspace.folder(&path, cx);
                        repos.push(Repo { path, folder });
                    }
                }
            });
        }
        let offers_worktrees = self.offers_worktrees(cx);
        let show_files = !in_no_repo && (!offers_worktrees || self.folder.read(cx).info.root.is_none());
        let chat = cx.weak_entity();
        let picker = WorkspacePicker {
            chat: chat.clone(),
            repo: self.cwd.clone(),
            no_repo,
            no_repo_picked: in_no_repo && no_repo_picked(),
            repos,
            offers_worktrees,
            new_worktree: self.thread(cx).in_worktree,
            show_files,
            can_add_repo: workspace.is_some(),
            stage: Stage::Repos,
            choices_origin: None,
            query: String::new(),
            selected: None,
        };
        // The menu opens on where the chat is now, so Enter twice picks it again.
        let current =
            if in_no_repo { no_repo_picked().then(IndexPath::default) } else { Some(IndexPath::default().section(1)) };
        let list = cx.new(|cx| {
            for repo in &picker.repos {
                cx.observe(&repo.folder, |_: &mut PickerList, _, cx| cx.notify()).detach();
            }
            ListState::new(picker, window, cx).searchable(true)
        });
        let focus = list.clone();
        window.defer(cx, move |window, cx| {
            if chat.upgrade().is_some_and(|chat| chat.read(cx).workspace_picker.as_ref() == Some(&focus)) {
                focus.update(cx, |list, cx| {
                    list.focus(window, cx);
                    list.set_selected_index(current, window, cx);
                });
            }
        });
        list
    }
}

/// Whether the operator picked no repo for the last chat, rather than nothing yet.
pub(super) fn no_repo_picked() -> bool {
    places::store().read(|state| state.last_pick == Some(RepoPick::NoRepo))
}

impl WorkspacePicker {
    /// The repo of `section`, after No repo's, if it's a repo's.
    fn repo(&self, section: usize) -> Option<&Repo> {
        self.repos.get(section.checked_sub(1)?)
    }

    fn choices(&self, section: usize, cx: &App) -> Vec<Choice> {
        match self.stage {
            Stage::Repos => self.repo_choices(section),
            Stage::Repo(repo) => self.checkout_choices(repo, section, cx),
        }
    }

    /// The first menu: No repo, a row for each repo, and Add repo….
    fn repo_choices(&self, section: usize) -> Vec<Choice> {
        if section == 0 {
            if !matches_query(&self.query, &["No repo"]) {
                return Vec::new();
            }
            let mut choice = Choice::new("No repo", IconName::FolderX, Action::NoRepo);
            choice.current = self.no_repo_picked;
            return vec![choice];
        }
        let Some(repo) = self.repo(section) else {
            if self.can_add_repo && matches_query(&self.query, &["Add repo…"]) {
                return vec![Choice::new("Add repo…", IconName::FolderPlus, Action::AddRepo)];
            }
            return Vec::new();
        };
        let name = path_name(&repo.path);
        if !matches_query(&self.query, &[&name]) {
            return Vec::new();
        }
        let mut choice = Choice::new(name, IconName::Folder, Action::Repo(section - 1));
        choice.current = repo.path == self.repo;
        vec![choice]
    }

    /// The second menu: back to the repos, then the repo's checkout, a new
    /// worktree of it, and showing its files.
    fn checkout_choices(&self, index: usize, section: usize, cx: &App) -> Vec<Choice> {
        let Some(repo) = self.repos.get(index) else { return Vec::new() };
        let name = path_name(&repo.path);
        if section == 0 {
            let mut back = Choice::new(name, IconName::ChevronLeft, Action::Back);
            back.accessible = Some("Back to repos".into());
            return vec![back];
        }
        let info = &repo.folder.read(cx).info;
        let label = checkout_label(info, &repo.path);
        let offer_new = self.offers_worktrees && info.root.is_some();
        let here = repo.path == self.repo;
        let mut choices = Vec::new();
        if matches_query(&self.query, &[&label]) {
            let glyph = if info.root.is_some() { IconName::GitBranch } else { IconName::Folder };
            let mut choice = Choice::new(label.clone(), glyph, Action::Checkout { repo: index, worktree: false });
            choice.current = here && !(offer_new && self.new_worktree);
            choice.accessible = Some(format!("{name} · {label}"));
            choices.push(choice);
        }
        if offer_new && matches_query(&self.query, &["New worktree"]) {
            let mut choice =
                Choice::new("New worktree", IconName::FolderPlus, Action::Checkout { repo: index, worktree: true });
            choice.current = here && self.new_worktree;
            choice.accessible = Some(format!("{name} · New worktree"));
            choices.push(choice);
        }
        if self.show_files && index == 0 && matches_query(&self.query, &["Show files"]) {
            choices.push(Choice::new("Show files", IconName::Folder, Action::ShowFiles));
        }
        choices
    }

    /// Shows `stage` with an empty search, the row for where we came from selected.
    fn go_to(&mut self, stage: Stage, window: &mut Window, cx: &mut Context<PickerList>) {
        self.stage = stage;
        self.query.clear();
        let row = match stage {
            Stage::Repos => {
                // The repo we left, in the first menu.
                let section = self.choices_origin.take().map_or(0, |repo| repo + 1);
                IndexPath::default().section(section)
            }
            Stage::Repo(_) => {
                let row = self.choices(1, cx).iter().position(|choice| choice.current).unwrap_or(0);
                IndexPath::default().section(1).row(row)
            }
        };
        cx.defer_in(window, move |list, window, cx| {
            list.set_query("", window, cx);
            list.set_selected_index(Some(row), window, cx);
            cx.notify();
        });
    }

    /// Goes back to the repos from a repo's checkouts, unless `only_when_empty`
    /// and a search is written; whether it did.
    fn back(&mut self, only_when_empty: bool, window: &mut Window, cx: &mut Context<PickerList>) -> bool {
        let Stage::Repo(repo) = self.stage else { return false };
        if only_when_empty && !self.query.is_empty() {
            return false;
        }
        self.choices_origin = Some(repo);
        self.go_to(Stage::Repos, window, cx);
        true
    }

    fn apply(&self, action: Action, window: &mut Window, cx: &mut App) {
        let Some(chat) = self.chat.upgrade() else { return };
        let Some((workspace, current_repo, runner)) = chat.update(cx, |chat, cx| {
            chat.workspace_picker = None;
            cx.notify();
            chat.thread(cx).meta(cx).is_none().then(|| (chat.workspace.clone(), chat.cwd.clone(), chat.runner.clone()))
        }) else {
            return;
        };
        let workspace = workspace.and_then(|workspace| workspace.upgrade());
        let target = match action {
            Action::NoRepo => Some((self.no_repo.as_path(), false)),
            Action::Checkout { repo, worktree } => Some((self.repos[repo].path.as_path(), worktree)),
            Action::Repo(_) | Action::Back | Action::ShowFiles | Action::AddRepo => None,
        };
        if let Some((target, worktree)) = target {
            // The next new chat starts where this one was put.
            WorkspaceView::note_pick(target, worktree);
            chat.update(cx, |_, cx| cx.notify());
        }
        match action {
            Action::NoRepo => {
                if let Some(workspace) = workspace
                    && current_repo != self.no_repo
                {
                    workspace.update(cx, |workspace, cx| workspace.move_new_chat(&self.no_repo, window, cx));
                }
            }
            Action::Repo(_) | Action::Back => {}
            Action::Checkout { repo, worktree } => {
                let target = &self.repos[repo].path;
                let runner = if *target == current_repo {
                    Some(runner)
                } else {
                    workspace.and_then(|workspace| {
                        workspace.update(cx, |workspace, cx| {
                            workspace.move_new_chat(target, window, cx);
                            workspace.active_chat().map(|chat| chat.read(cx).runner().clone())
                        })
                    })
                };
                if let Some(runner) = runner {
                    runner.update(cx, |runner, cx| {
                        if runner.transcript.items.is_empty() && runner.transcript.session_id.is_none() {
                            runner.in_worktree = worktree;
                            cx.notify();
                        }
                    });
                }
            }
            Action::ShowFiles => chat.update(cx, ChatView::show_files),
            Action::AddRepo => {
                if let Some(workspace) = workspace {
                    workspace.update(cx, |_, cx| WorkspaceView::add_repo_to_new_chat(window, cx));
                }
            }
        }
    }
}

impl ListDelegate for WorkspacePicker {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut Context<PickerList>) -> Task<()> {
        self.query = query.trim().to_lowercase();
        Task::ready(())
    }

    fn sections_count(&self, _: &App) -> usize {
        match self.stage {
            Stage::Repos => self.repos.len() + 2,
            Stage::Repo(_) => 2,
        }
    }

    fn items_count(&self, section: usize, cx: &App) -> usize {
        self.choices(section, cx).len()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<PickerList>) -> Option<ListItem> {
        let choices = self.choices(ix.section, cx);
        let choice = choices.get(ix.row)?;
        let theme = cx.theme();
        let label = SharedString::from(choice.label.clone());
        let accessible_name = choice.accessible.clone().unwrap_or_else(|| choice.label.clone());
        let drills = matches!(choice.action, Action::Repo(_));
        Some(
            ListItem::new("workspace-choice")
                .role(Role::Group)
                .rounded(theme.radius)
                .accessibility_label(accessible_name)
                .child(
                    h_flex()
                        .h_5()
                        .gap_2()
                        .text(Text::Sm, cx)
                        .child(icon(choice.glyph, IconSize::Sm).flex_none())
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .when(matches!(choice.glyph, IconName::GitBranch), |this| {
                                    this.font_family(theme.mono_font_family.clone())
                                })
                                .child(label),
                        )
                        .when(choice.current, |this| {
                            this.child(icon(IconName::Check, IconSize::Sm).ml_auto().flex_none())
                        })
                        .when(drills, |this| {
                            this.child(
                                icon(IconName::ChevronRight, IconSize::Sm)
                                    .flex_none()
                                    .text_color(theme.muted_foreground)
                                    .when(!choice.current, gpui::Styled::ml_auto),
                            )
                        }),
                ),
        )
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<PickerList>) -> impl IntoElement {
        let message = if matches!(self.stage, Stage::Repos) { "No matching repos" } else { "No matching branches" };
        div()
            .id("workspace-picker-empty")
            .role(Role::Status)
            .aria_label(message)
            .p_3()
            .text(Text::Sm, cx)
            .text_color(cx.theme().muted_foreground)
            .child(message)
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, _: &mut Context<PickerList>) {
        self.selected = ix;
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<PickerList>) {
        let Some(ix) = self.selected else { return };
        let Some(choice) = self.choices(ix.section, cx).get(ix.row).cloned() else { return };
        match choice.action {
            Action::Repo(repo) => self.go_to(Stage::Repo(repo), window, cx),
            Action::Back => {
                self.back(false, window, cx);
            }
            action => self.apply(action, window, cx),
        }
    }
}
