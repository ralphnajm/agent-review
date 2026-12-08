//! The new chat's repo and checkout menu: where the chat works, picked
//! before its first message. No repo, a repo's checkout or a new worktree
//! of it, or a repo added from here; repos are managed in Settings.

use std::path::{Path, PathBuf};

use gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, StyleRefinement, Styled as _, Task,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::Button;
use gpui_component::input::Escape;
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

pub(super) fn checkout_label(info: &WorkspaceInfo, project: &Path) -> String {
    if info.worktree_of.is_some() && info.folder != project {
        return info.name();
    }
    info.branch.clone().unwrap_or_else(|| if info.root.is_some() { "Detached HEAD" } else { "Local folder" }.into())
}

pub(super) type PickerList = ListState<WorkspacePicker>;

struct Repo {
    path: PathBuf,
    folder: Entity<Folder>,
}

#[derive(Clone, Copy)]
enum Action {
    /// A folder of its own, outside any repository.
    NoRepo,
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
}

impl Choice {
    fn new(label: impl Into<String>, glyph: IconName, action: Action) -> Self {
        Self { label: label.into(), glyph, action, current: false }
    }
}

pub(super) struct WorkspacePicker {
    chat: WeakEntity<ChatView>,
    /// Where the chat works now: one of `repos`, or no repo.
    project: PathBuf,
    /// Where the chats with no repo are kept.
    no_repo: PathBuf,
    /// Whether no repo was picked for the chat, rather than none yet.
    no_repo_picked: bool,
    repos: Vec<Repo>,
    offers_worktrees: bool,
    new_worktree: bool,
    actions: Vec<Choice>,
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
                div()
                    .id("workspace-picker-content")
                    .capture_action(move |_: &Escape, window, cx| {
                        let _ = popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                        cx.stop_propagation();
                    })
                    .children(list.as_ref().map(|list| {
                        List::new(list).w(px(288.)).max_h(px(288.)).search_placeholder("Search repos and branches")
                    }))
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
                for path in workspace.workspace.projects().to_vec() {
                    if path != self.cwd {
                        let folder = workspace.folder(&path, cx);
                        repos.push(Repo { path, folder });
                    }
                }
            });
        }
        let offers_worktrees = self.offers_worktrees(cx);
        let mut actions = Vec::new();
        if !in_no_repo && (!offers_worktrees || self.folder.read(cx).info.root.is_none()) {
            actions.push(Choice::new("Show files", IconName::Folder, Action::ShowFiles));
        }
        if workspace.is_some() {
            actions.push(Choice::new("Add repo…", IconName::FolderPlus, Action::AddRepo));
        }
        let chat = cx.weak_entity();
        let picker = WorkspacePicker {
            chat: chat.clone(),
            project: self.cwd.clone(),
            no_repo,
            no_repo_picked: in_no_repo && no_repo_picked(),
            repos,
            offers_worktrees,
            new_worktree: self.thread(cx).in_worktree,
            actions,
            query: String::new(),
            selected: None,
        };
        let list = cx.new(|cx| {
            for repo in &picker.repos {
                cx.observe(&repo.folder, |_: &mut PickerList, _, cx| cx.notify()).detach();
            }
            ListState::new(picker, window, cx).searchable(true)
        });
        let focus = list.clone();
        window.defer(cx, move |window, cx| {
            if chat.upgrade().is_some_and(|chat| chat.read(cx).workspace_picker.as_ref() == Some(&focus)) {
                focus.update(cx, |list, cx| list.focus(window, cx));
            }
        });
        list
    }
}

/// Whether the operator picked no repo for the last chat, rather than nothing yet.
pub(super) fn no_repo_picked() -> bool {
    places::store().read(|state| state.last_pick == Some(RepoPick::NoRepo))
}

/// Whether a repo's row, shown as "name · label", matches `query`. Only the
/// shown text counts, so a word found only elsewhere in the path doesn't.
fn row_matches(query: &str, repo: &Path, label: &str) -> bool {
    matches_query(query, &[&path_name(repo), label])
}

impl WorkspacePicker {
    /// The repo of `section`, after No repo's, if it's a repo's.
    fn repo(&self, section: usize) -> Option<&Repo> {
        self.repos.get(section.checked_sub(1)?)
    }

    fn choices(&self, section: usize, cx: &App) -> Vec<Choice> {
        if section == 0 {
            if !matches_query(&self.query, &["No repo"]) {
                return Vec::new();
            }
            let mut choice = Choice::new("No repo", IconName::FolderX, Action::NoRepo);
            choice.current = self.no_repo_picked;
            return vec![choice];
        }
        let Some(repo) = self.repo(section) else {
            return self
                .actions
                .iter()
                .filter(|choice| matches_query(&self.query, &[&choice.label]))
                .cloned()
                .collect();
        };
        let info = &repo.folder.read(cx).info;
        let label = checkout_label(info, &repo.path);
        let offer_new = self.offers_worktrees && info.root.is_some();
        let here = repo.path == self.project;
        let mut choices = Vec::new();
        if row_matches(&self.query, &repo.path, &label) {
            let glyph = if info.root.is_some() { IconName::GitBranch } else { IconName::Folder };
            let mut choice = Choice::new(label, glyph, Action::Checkout { repo: section - 1, worktree: false });
            choice.current = here && !(offer_new && self.new_worktree);
            choices.push(choice);
        }
        if offer_new && row_matches(&self.query, &repo.path, "New worktree") {
            let mut choice = Choice::new(
                "New worktree",
                IconName::FolderPlus,
                Action::Checkout { repo: section - 1, worktree: true },
            );
            choice.current = here && self.new_worktree;
            choices.push(choice);
        }
        choices
    }

    fn apply(&self, action: Action, window: &mut Window, cx: &mut App) {
        let Some(chat) = self.chat.upgrade() else { return };
        let Some((workspace, project, runner)) = chat.update(cx, |chat, cx| {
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
            Action::ShowFiles | Action::AddRepo => None,
        };
        if let Some((target, worktree)) = target {
            // The next new chat starts where this one was put.
            WorkspaceView::note_pick(target, worktree);
            chat.update(cx, |_, cx| cx.notify());
        }
        match action {
            Action::NoRepo => {
                if let Some(workspace) = workspace
                    && project != self.no_repo
                {
                    workspace.update(cx, |workspace, cx| workspace.move_new_chat(&self.no_repo, window, cx));
                }
            }
            Action::Checkout { repo, worktree } => {
                let target = &self.repos[repo].path;
                let runner = if *target == project {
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
        self.repos.len() + 2
    }

    fn items_count(&self, section: usize, cx: &App) -> usize {
        self.choices(section, cx).len()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<PickerList>) -> Option<ListItem> {
        let choices = self.choices(ix.section, cx);
        let choice = choices.get(ix.row)?;
        let theme = cx.theme();
        let label = SharedString::from(choice.label.clone());
        // A repo's rows lead with its name: the list has no headers, as No repo has none.
        let repo = self.repo(ix.section).map(|repo| path_name(&repo.path));
        let accessible_name = match &repo {
            Some(repo) => format!("{repo} · {label}"),
            None => label.to_string(),
        };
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
                        .when_some(repo, |row, repo| {
                            row.child(div().flex_none().max_w(px(120.)).truncate().child(SharedString::from(repo)))
                                .child(div().flex_none().text_color(theme.muted_foreground).child("·"))
                        })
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
                        }),
                ),
        )
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<PickerList>) -> impl IntoElement {
        let message = "No matching workspaces";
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
        if let Some(choice) = self.choices(ix.section, cx).get(ix.row) {
            self.apply(choice.action, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_rows_match_their_shown_text_not_their_path() {
        let repo = Path::new("/home/me/threads-have-no-in/chat-repo-picker");
        assert!(row_matches("chat-repo", repo, "main"));
        assert!(row_matches("picker main", repo, "main"));
        assert!(row_matches("new worktree", repo, "New worktree"));
        assert!(!row_matches("no repo", repo, "main"));
        assert!(!row_matches("no repo", repo, "New worktree"));
        assert!(!row_matches("threads", repo, "main"));
    }
}
