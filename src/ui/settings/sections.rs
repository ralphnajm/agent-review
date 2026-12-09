//! The parts of the settings tabs the app draws itself, after the tab's
//! declared settings: the MCP servers, each project's setup and reviewed marks, the deleted
//! bots to restore, and who the user is.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use super::page::{PageEvent, SettingsPage};
use super::store;
use crate::ui::icons::{IconName, icon};
use crate::ui::mcp_servers::{McpServersView, Place};
use crate::ui::project_settings::ProjectSettingsView;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::{Actor, Entity as _};
use ar_profiles::{Avatar, GithubStatus, Profile};
use ar_store::bots::BotStore;
use ar_store::settings::schema::Tab;
use ar_store::settings::{bots_dir, bots_trash_dir};
use ar_store::threads::relative_time;
use ar_store::worktree_sweep::{self, SweepAction, SweepRequest, WorktreeSummary};

/// A repo's worktrees as last swept, and whether a sweep waits.
pub(super) type Worktrees = (Option<WorktreeSummary>, bool);

/// The widest the rows read, as the declared settings.
const COLUMN: f32 = 720.;

impl SettingsPage {
    /// What the app draws in `tab` after its settings.
    pub(super) fn render_sections(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        match self.tab {
            Tab::Agents => self.render_servers(cx),
            Tab::Projects => self.render_projects(window, cx),
            Tab::Tasks => Self::render_reviewed(cx),
            Tab::Storage => Self::render_deleted_bots(cx),
            _ => Vec::new(),
        }
    }

    /// The MCP servers every repo's and bot's sessions get.
    fn render_servers(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let view = self.servers_view.get_or_insert_with(|| cx.new(|cx| McpServersView::new(Place::Everywhere, cx)));
        vec![column(div().pt_6().child(view.clone())).into_any_element()]
    }

    /// The project chosen in the Projects tab: the one picked, or the first.
    fn chosen_project(&self) -> Option<PathBuf> {
        let projects = store().read(|settings| settings.projects.clone());
        self.project.clone().filter(|project| projects.contains(project)).or_else(|| projects.first().cloned())
    }

    /// Opens the Repos tab on `repo`.
    pub fn open_repo(&mut self, repo: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(Tab::Projects, window, cx);
        self.choose_project(repo, cx);
    }

    /// Picks `project` in the Projects tab.
    fn choose_project(&mut self, project: PathBuf, cx: &mut Context<Self>) {
        self.project = Some(project);
        self.project_view = None;
        cx.notify();
    }

    fn render_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(project) = self.chosen_project() else {
            return vec![column(muted("No repos yet. Add one from the chat’s repo menu.", cx)).into_any_element()];
        };
        let projects = store().read(|settings| settings.projects.clone());
        let entity = cx.entity();
        let picker = menu(
            "project-pick",
            path_name(&project),
            projects
                .iter()
                .map(|other| {
                    let (entity, other) = (entity.clone(), other.clone());
                    (
                        path_name(&other),
                        *other == project,
                        Box::new(move |cx: &mut App| {
                            entity.update(cx, |this, cx| this.choose_project(other.clone(), cx));
                        }) as Action,
                    )
                })
                .collect(),
        );
        // Taking it off the list leaves its folder and its chats alone.
        let removed = project.clone();
        let remove = Button::new("remove-project")
            .icon(icon(IconName::X, IconSize::Sm))
            .label("Remove repo")
            .small()
            .outline()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.project = None;
                this.project_view = None;
                cx.emit(PageEvent::RemoveProject(removed.clone()));
                cx.notify();
            }));
        let controls = h_flex().gap_2().child(picker).child(remove);
        let mut rows = vec![
            column(row("Repo", &project.display().to_string(), controls.into_any_element(), cx).into_any_element())
                .into_any_element(),
            column(self.render_worktrees(&project, cx)).into_any_element(),
        ];
        let enabled = store().read(|settings| settings.agents.clone());
        // The project's setup, as its agent reads it: MCP servers to turn on
        // and off, skills and hooks.
        let agent = enabled.first().and_then(|kind| self.detected.iter().find(|agent| agent.kind == *kind)).cloned();
        if let Some(agent) = agent {
            let stale = self.project_view.as_ref().is_none_or(|view| {
                let view = view.read(cx);
                view.project() != project.as_path() || view.agent_kind() != agent.kind
            });
            if stale {
                let view = cx.new(|cx| {
                    let mut view = ProjectSettingsView::new(project.clone(), agent.clone(), cx);
                    view.embed();
                    view
                });
                self.project_view = Some(view);
            }
            rows.push(group(&format!("{}'s setup", agent.kind.name()), cx));
            if let Some(view) = &self.project_view {
                rows.push(column(div().child(view.clone())).into_any_element());
            }
        }
        let _ = window;
        rows
    }

    /// The worktrees the agents made in `project`, with their disk use as last
    /// swept, and Clean up now, which sweeps it again.
    fn render_worktrees(&mut self, project: &Path, cx: &mut Context<Self>) -> AnyElement {
        let live = match &self.worktrees {
            Some((repo, live)) if repo == project => live.clone(),
            _ => {
                let repo = project.to_path_buf();
                let kinds = &[WorktreeSummary::KIND, SweepRequest::KIND];
                let live = crate::data::Live::new(
                    kinds,
                    move |read| Ok((worktree_sweep::summary(read, &repo)?, worktree_sweep::asked(read, &repo)?)),
                    cx,
                );
                cx.observe(&live, |_, _, cx| cx.notify()).detach();
                self.worktrees = Some((project.to_path_buf(), live.clone()));
                live
            }
        };
        let (summary, asked) = live.read(cx).get().clone();
        let description = summary.map_or_else(
            || "Not looked at yet".to_owned(),
            |summary| {
                let count = summary.worktrees.len();
                let worktrees = if count == 1 { "1 worktree".to_owned() } else { format!("{count} worktrees") };
                format!("{worktrees} · {}", super::page::size_label(summary.bytes()))
            },
        );
        let repo = project.to_path_buf();
        let clean = Button::new("clean-up-worktrees")
            .label(if asked { "Cleaning up…" } else { "Clean up now" })
            .small()
            .outline()
            .disabled(asked)
            .on_click(move |_, _, cx| {
                crate::data::apply(Actor::Operator, SweepAction::Ask { repo: repo.clone() }, cx);
            });
        row("Worktrees", &description, clean.into_any_element(), cx).into_any_element()
    }

    /// The deleted bots, kept for a while to restore. Nothing when there are none.
    fn render_deleted_bots(cx: &mut Context<Self>) -> Vec<AnyElement> {
        let now = crate::clock::now();
        let deleted = BotStore::new(crate::data::hub(cx), bots_dir(), bots_trash_dir()).deleted(now);
        if deleted.is_empty() {
            return Vec::new();
        }
        let mut rows = vec![group("Deleted bots", cx)];
        for bot in deleted {
            let days_left = bot.purged_at().map_or(0, |at| u64::try_from(at - now).unwrap_or(0).div_ceil(24 * 60 * 60));
            let description = format!(
                "Deleted {} · removed in {days_left} {}",
                match relative_time(now, bot.deleted.unwrap_or(now)).as_str() {
                    "now" => "just now".to_owned(),
                    ago => format!("{ago} ago"),
                },
                if days_left == 1 { "day" } else { "days" },
            );
            let id = bot.id.clone();
            let restore = Button::new(SharedString::from(format!("restore-bot-{}", bot.id)))
                .icon(icon(IconName::RotateCcw, IconSize::Sm))
                .label("Restore")
                .small()
                .outline()
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(PageEvent::RestoreBot(id.clone()));
                    cx.notify();
                }));
            rows.push(column(row(&bot.name, &description, restore.into_any_element(), cx)).into_any_element());
        }
        rows
    }

    fn render_reviewed(cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hub = crate::data::hub(cx);
        let projects = store().read(|settings| settings.projects.clone());
        let mut rows = vec![group("Reviewed files", cx)];
        for project in projects {
            let count = hub.read(|read| ar_tasks::reviews::marks(read, &project)).map_or(0, |marks| marks.files());
            let name = path_name(&project);
            let description = match count {
                0 => "No files marked reviewed".to_owned(),
                1 => "1 file marked reviewed".to_owned(),
                count => format!("{count} files marked reviewed"),
            };
            let clear = Button::new(SharedString::from(format!("reviewed-clear-{}", project.display())))
                .label("Clear")
                .small()
                .outline()
                .disabled(count == 0)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(PageEvent::ClearReviewed(project.clone()));
                    cx.notify();
                }));
            rows.push(column(row(&name, &description, clear.into_any_element(), cx)).into_any_element());
        }
        rows
    }

    /// Who the user is, under the profile's settings in General: one
    /// element, so a search's jump counts it as one.
    pub(super) fn render_profile(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex().w_full().children(self.render_profiles(cx)).into_any_element()
    }

    fn render_profiles(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let projects = store().read(|settings| settings.projects.clone());
        self.look_up_profiles(&projects, false, cx);
        let project = projects.first().map_or_else(|| Path::new("."), PathBuf::as_path);
        let detail = match seen(project, cx).as_ref() {
            Some(profile) => match profile.github_status {
                GithubStatus::SignedIn => h_flex()
                    .gap_2()
                    .child(crate::ui::avatar::avatar(Some(profile), IconSize::Lg, cx))
                    .child(format!("Signed in as {}", profile.github_login.as_deref().unwrap_or(&profile.name)))
                    .into_any_element(),
                GithubStatus::CliNotFound => {
                    muted("GitHub CLI not found. Install gh or run Agent Hub from the host.", cx).into_any_element()
                }
                GithubStatus::NotSignedIn => muted("Not signed in (run gh auth login)", cx).into_any_element(),
                GithubStatus::Unavailable => muted("Couldn’t check GitHub sign-in", cx).into_any_element(),
                GithubStatus::Checking => muted("Checking…", cx).into_any_element(),
            },
            None => muted("Checking…", cx).into_any_element(),
        };
        let mut rows = vec![column(row("GitHub status", "", detail, cx)).into_any_element()];
        rows.push(group("Git identity, by repo", cx));
        for project in projects {
            let detail = match seen(&project, cx).as_ref() {
                Some(profile) => person(profile, profile.email.as_deref().unwrap_or("No email set"), cx),
                None => muted("Reading…", cx).into_any_element(),
            };
            rows.push(
                column(row(&path_name(&project), "From git config, as commits here are made", detail, cx))
                    .into_any_element(),
            );
        }
        rows
    }

    /// Asks who the user is in each of `projects`, once, or again when
    /// `refresh` (the GitHub account looked up again now, for the first);
    /// the answers come through the people the workspace follows.
    pub(super) fn look_up_profiles(&mut self, projects: &[PathBuf], refresh: bool, cx: &mut Context<Self>) {
        let fallback = [PathBuf::from(".")];
        let projects = if projects.is_empty() { &fallback } else { projects };
        for (index, project) in projects.iter().enumerate() {
            if !refresh && !self.profiles_asked.insert(project.clone()) {
                continue;
            }
            let refresh_account = refresh && index == 0;
            if refresh_account && let Some(Profile { avatar: Avatar::Image(path), .. }) = seen(project, cx) {
                // The picture at the same path may change: it's read again.
                gpui::ImageSource::from(path).remove_asset(cx);
            }
            crate::ui::avatar::ask_operator(project, refresh_account, cx);
        }
    }
}

/// A menu item's label, whether it's checked, and what it does.
type Action = Box<dyn Fn(&mut App)>;

/// A button naming the current choice, opening the choices.
fn menu(id: &'static str, current: String, items: Vec<(String, bool, Action)>) -> impl IntoElement + use<> {
    let items = std::rc::Rc::new(items);
    Button::new(id)
        .label(SharedString::from(current))
        .icon(icon(IconName::ChevronDown, IconSize::Sm))
        .small()
        .outline()
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
            items.iter().enumerate().fold(menu, |menu, (index, (label, checked, _))| {
                let items = items.clone();
                menu.item(
                    PopupMenuItem::new(SharedString::from(label.clone()))
                        .checked(*checked)
                        .on_click(move |_, _, cx| (items[index].2)(cx)),
                )
            })
        })
}

/// A labeled row, as the declared settings draw theirs.
fn row(label: &str, description: &str, control: AnyElement, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .gap_4()
        .px_3()
        .py_3()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(label.to_owned())))
                .when(!description.is_empty(), |this| {
                    this.child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(SharedString::from(description.to_owned())),
                    )
                }),
        )
        .child(div().flex_none().child(control))
}

/// A heading within a tab.
fn group(title: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    column(
        h_flex()
            .pt_6()
            .pb_2()
            .gap_2()
            .text(Text::Base, cx)
            .font_weight(FontWeight::SEMIBOLD)
            .child(SharedString::from(title.to_owned()))
            .child(div().flex_1().h(px(1.)).ml_2().bg(theme.border)),
    )
    .into_any_element()
}

/// The column the settings read in.
fn column(child: impl IntoElement) -> gpui::Div {
    div().w_full().max_w(px(COLUMN)).mx_auto().px_6().child(child)
}

fn muted(text: &str, cx: &App) -> impl IntoElement {
    div()
        .px_3()
        .py_2()
        .text(Text::Sm, cx)
        .text_color(cx.theme().muted_foreground)
        .child(SharedString::from(text.to_owned()))
}

/// A person: their avatar or initials, name and `detail`.
fn person(profile: &Profile, detail: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let avatar = match &profile.avatar {
        Avatar::Image(path) => gpui::img(path.clone()).size(IconSize::Lg.px()).rounded_full().into_any_element(),
        Avatar::Initials { text, .. } => div()
            .size(IconSize::Lg.px())
            .rounded_full()
            .bg(theme.secondary)
            .flex()
            .items_center()
            .justify_center()
            .text(Text::Xs, cx)
            .child(SharedString::from(text.clone()))
            .into_any_element(),
    };
    h_flex()
        .gap_2()
        .child(avatar)
        .child(v_flex().child(div().text(Text::Sm, cx).child(SharedString::from(profile.name.clone()))).child(
            div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(detail.to_owned())),
        ))
        .into_any_element()
}

fn path_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// Who the user is in `project`, as resolved so far.
fn seen(project: &Path, cx: &App) -> Option<Profile> {
    cx.try_global::<crate::ui::avatar::People>()?.operators.get(project).cloned()
}
