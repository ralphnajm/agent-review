//! The parts of the settings tabs the app draws itself, after the tab's
//! declared settings: the MCP servers, each repo's setup and reviewed marks, the deleted
//! bots to restore, and who the user is.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::switch::Switch;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use super::page::{PageEvent, SettingsPage};
use super::store;
use crate::ui::icons::{IconName, icon};
use crate::ui::mcp_servers::McpServersView;
use crate::ui::repo_settings::RepoSettingsView;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::sync::{ConnectorState, ConnectorStatus};
use ar_data::{Actor, Entity as _};
use ar_profiles::{Avatar, GithubStatus, Profile};
use ar_store::bots::BotStore;
use ar_store::settings::schema::Tab;
use ar_store::settings::{bots_dir, bots_trash_dir};
use ar_store::threads::relative_time;
use ar_store::worktree_sweep::{self, SweepAction, SweepRequest, WorktreeSummary};
use ar_tasks::connection::{PullRequests, connections};
use ar_tasks::{Connection, ConnectionAction, Host};

/// A repo's worktrees as last swept, and whether a sweep waits.
pub(super) type Worktrees = (Option<WorktreeSummary>, bool);

/// The widest the rows read, as the declared settings.
const COLUMN: f32 = 720.;

impl SettingsPage {
    /// What the app draws in `tab` after its settings.
    pub(super) fn render_sections(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        match self.tab {
            Tab::Agents => self.render_servers(cx),
            Tab::Repos => self.render_repos(window, cx),
            Tab::Tasks => Self::render_reviewed(cx),
            Tab::Storage => Self::render_deleted_bots(cx),
            _ => Vec::new(),
        }
    }

    /// The MCP servers every session gets.
    fn render_servers(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let view = self.servers_view.get_or_insert_with(|| cx.new(McpServersView::new));
        vec![column(div().pt_6().child(view.clone())).into_any_element()]
    }

    /// The repo chosen in the Repos tab: the one picked, or the first.
    fn chosen_repo(&self) -> Option<PathBuf> {
        let repos = store().read(|settings| settings.repos.clone());
        self.repo.clone().filter(|repo| repos.contains(repo)).or_else(|| repos.first().cloned())
    }

    /// Opens the Repos tab on `repo`.
    pub fn open_repo(&mut self, repo: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(Tab::Repos, window, cx);
        self.choose_repo(repo, cx);
    }

    /// Picks `repo` in the Repos tab.
    fn choose_repo(&mut self, repo: PathBuf, cx: &mut Context<Self>) {
        self.repo = Some(repo);
        self.repo_view = None;
        cx.notify();
    }

    fn render_repos(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(repo) = self.chosen_repo() else {
            return vec![column(muted("No repos yet. Add one from the chat’s repo menu.", cx)).into_any_element()];
        };
        let repos = store().read(|settings| settings.repos.clone());
        let entity = cx.entity();
        let picker = menu(
            "repo-pick",
            path_name(&repo),
            repos
                .iter()
                .map(|other| {
                    let (entity, other) = (entity.clone(), other.clone());
                    (
                        path_name(&other),
                        *other == repo,
                        Box::new(move |cx: &mut App| {
                            entity.update(cx, |this, cx| this.choose_repo(other.clone(), cx));
                        }) as Action,
                    )
                })
                .collect(),
        );
        // Taking it off the list leaves its folder and its chats alone.
        let removed = repo.clone();
        let remove = Button::new("remove-repo")
            .icon(icon(IconName::X, IconSize::Sm))
            .label("Remove repo")
            .small()
            .outline()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.repo = None;
                this.repo_view = None;
                cx.emit(PageEvent::RemoveRepo(removed.clone()));
                cx.notify();
            }));
        let controls = h_flex().gap_2().child(picker).child(remove);
        let mut rows = vec![
            column(row("Repo", &repo.display().to_string(), controls.into_any_element(), cx).into_any_element())
                .into_any_element(),
            column(self.render_worktrees(&repo, cx)).into_any_element(),
        ];
        let enabled = store().read(|settings| settings.agents.clone());
        // The repo's setup, as its agent reads it: skills, hooks and the like.
        let agent = enabled.first().and_then(|kind| self.detected.iter().find(|agent| agent.kind == *kind)).cloned();
        if let Some(agent) = agent {
            let stale = self.repo_view.as_ref().is_none_or(|view| {
                let view = view.read(cx);
                view.repo() != repo.as_path() || view.agent_kind() != agent.kind
            });
            if stale {
                let view = cx.new(|cx| {
                    let mut view = RepoSettingsView::new(repo.clone(), agent.clone(), cx);
                    view.embed();
                    view
                });
                self.repo_view = Some(view);
            }
            rows.push(group(&format!("{}'s setup", agent.kind.name()), cx));
            if let Some(view) = &self.repo_view {
                rows.push(column(div().child(view.clone())).into_any_element());
            }
        }
        let _ = window;
        rows
    }

    /// The worktrees the agents made in `repo`, with their disk use as last
    /// swept, and Clean up now, which sweeps it again.
    fn render_worktrees(&mut self, repo: &Path, cx: &mut Context<Self>) -> AnyElement {
        let live = match &self.worktrees {
            Some((path, live)) if path == repo => live.clone(),
            _ => {
                let path = repo.to_path_buf();
                let kinds = &[WorktreeSummary::KIND, SweepRequest::KIND];
                let live = crate::data::Live::new(
                    kinds,
                    move |read| Ok((worktree_sweep::summary(read, &path)?, worktree_sweep::asked(read, &path)?)),
                    cx,
                );
                cx.observe(&live, |_, _, cx| cx.notify()).detach();
                self.worktrees = Some((repo.to_path_buf(), live.clone()));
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
        let repo = repo.to_path_buf();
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
        let repos = store().read(|settings| settings.repos.clone());
        let mut rows = vec![group("Reviewed files", cx)];
        for repo in repos {
            let count = hub.read(|read| ar_tasks::reviews::marks(read, &repo)).map_or(0, |marks| marks.files());
            let name = path_name(&repo);
            let description = match count {
                0 => "No files marked reviewed".to_owned(),
                1 => "1 file marked reviewed".to_owned(),
                count => format!("{count} files marked reviewed"),
            };
            let clear = Button::new(SharedString::from(format!("reviewed-clear-{}", repo.display())))
                .label("Clear")
                .small()
                .outline()
                .disabled(count == 0)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(PageEvent::ClearReviewed(repo.clone()));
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
        let repos = store().read(|settings| settings.repos.clone());
        self.look_up_profiles(&repos, false, cx);
        let repo = repos.first().map_or_else(|| Path::new("."), PathBuf::as_path);
        let detail = match seen(repo, cx).as_ref() {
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
        for repo in repos {
            let detail = match seen(&repo, cx).as_ref() {
                Some(profile) => person(profile, profile.email.as_deref().unwrap_or("No email set"), cx),
                None => muted("Reading…", cx).into_any_element(),
            };
            rows.push(
                column(row(&path_name(&repo), "From git config, as commits here are made", detail, cx))
                    .into_any_element(),
            );
        }
        rows
    }

    /// Asks who the user is in each of `repos`, once, or again when
    /// `refresh` (the GitHub account looked up again now, for the first);
    /// the answers come through the people the workspace follows.
    pub(super) fn look_up_profiles(&mut self, repos: &[PathBuf], refresh: bool, cx: &mut Context<Self>) {
        let fallback = [PathBuf::from(".")];
        let repos = if repos.is_empty() { &fallback } else { repos };
        for (index, repo) in repos.iter().enumerate() {
            if !refresh && !self.profiles_asked.insert(repo.clone()) {
                continue;
            }
            let refresh_account = refresh && index == 0;
            if refresh_account && let Some(Profile { avatar: Avatar::Image(path), .. }) = seen(repo, cx) {
                // The picture at the same path may change: it's read again.
                gpui::ImageSource::from(path).remove_asset(cx);
            }
            crate::ui::avatar::ask_operator(repo, refresh_account, cx);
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

/// Who the user is in `repo`, as resolved so far.
fn seen(repo: &Path, cx: &App) -> Option<Profile> {
    cx.try_global::<crate::ui::avatar::People>()?.operators.get(repo).cloned()
}

/// The connections to Linear and GitHub, and how their connectors are doing.
pub(super) type Integrations = (Vec<Connection>, Vec<ConnectorState>);

/// Follows the connections and their connectors' states.
pub(super) fn watch_connections(cx: &mut App) -> gpui::Entity<crate::data::Live<Integrations>> {
    crate::data::Live::new(
        &[Connection::KIND, ConnectorState::KIND],
        |read| Ok((connections(read)?, read.connector_states()?)),
        cx,
    )
}

/// How a connection is doing, in words: the status row's text.
fn status_text(connection: Option<&Connection>, state: Option<&ConnectorState>, now: i64) -> String {
    let Some(connection) = connection.filter(|connection| connection.on) else { return "Not connected".to_owned() };
    let mut text = match state.map(|state| &state.status) {
        None | Some(ConnectorStatus::Syncing | ConnectorStatus::Synced { at: 0 }) => "Checking…".to_owned(),
        Some(ConnectorStatus::Synced { at }) => match relative_time(now, *at).as_str() {
            "now" => "Synced just now".to_owned(),
            ago => format!("Synced {ago} ago"),
        },
        Some(ConnectorStatus::Offline) => "Offline".to_owned(),
        Some(ConnectorStatus::NeedsSignIn) => return "Needs sign-in".to_owned(),
        Some(ConnectorStatus::Error { message }) => format!("Error: {message}"),
    };
    if let Some(login) = connection.viewer.as_ref().and_then(|viewer| viewer.login.as_deref()) {
        text.push_str(" · ");
        text.push_str(login);
        if connection.from_cli {
            text.push_str(" · from the GitHub CLI");
        }
    }
    text
}

impl SettingsPage {
    /// The connection to `host`, as last read.
    pub(super) fn connection(&self, host: Host, cx: &App) -> Option<Connection> {
        self.connections.read(cx).get().0.iter().find(|connection| connection.host == host).cloned()
    }

    /// What follows a host's token field: its status with Sync now and Disconnect, and what it syncs.
    /// One element, so a search's jump counts it as one.
    pub(super) fn render_connection(&mut self, host: Host, cx: &mut Context<Self>) -> AnyElement {
        let connection = self.connection(host, cx);
        let state = self.connections.read(cx).get().1.iter().find(|state| state.name == host.key()).cloned();
        let connected = connection.as_ref().is_some_and(|connection| connection.on);
        let description = status_text(connection.as_ref(), state.as_ref(), crate::clock::now());
        // GitHub can connect with the GitHub CLI's sign-in, so it can always be asked; Linear needs its key.
        let can_check = connected || host == Host::Github || crate::integrations::has_token(host) == Some(true);
        let sync_label = if connected { "Sync now" } else { "Connect" };
        let name = host.label();
        let sync = Button::new(SharedString::from(format!("sync-{}", host.key())))
            .label(sync_label)
            .small()
            .outline()
            .disabled(!can_check)
            .when(!can_check, |this| this.tooltip(format!("Save a {name} API key first")))
            .on_click(move |_, _, cx| crate::integrations::sync_now(host, cx));
        let disconnect = Button::new(SharedString::from(format!("disconnect-{}", host.key())))
            .label("Disconnect")
            .small()
            .outline()
            .disabled(!connected)
            .when(!connected, |this| this.tooltip(format!("Not connected to {name}")))
            .on_click(move |_, _, cx| {
                let disconnected = crate::integrations::disconnect(host, cx);
                cx.spawn(async move |cx| {
                    let result = disconnected.await;
                    cx.update(|cx| match result {
                        Ok(()) => crate::ui::notifications::toast(
                            gpui_component::notification::Notification::success(format!("Disconnected from {name}")),
                            cx,
                        ),
                        Err(err) => super::page::report(Some(format!("Could not disconnect: {err:#}")), cx),
                    });
                })
                .detach();
            });
        let mut rows: Vec<AnyElement> = vec![
            row("Status", &description, h_flex().gap_1().child(sync).child(disconnect).into_any_element(), cx)
                .into_any_element(),
        ];
        if connected {
            rows.extend(match host {
                Host::Linear => Self::render_teams(connection.as_ref(), cx),
                Host::Github => Self::render_github_repos(connection.as_ref(), cx),
            });
        }
        column(v_flex().children(rows)).into_any_element()
    }

    /// The Linear workspace's teams, each with a switch: none are on until picked.
    fn render_teams(connection: Option<&Connection>, cx: &App) -> Vec<AnyElement> {
        let Some(connection) = connection.filter(|connection| !connection.teams.is_empty()) else {
            return vec![muted("Teams appear once the key is checked.", cx).into_any_element()];
        };
        let mut rows = vec![
            row("Teams", "Only the teams switched on sync. None are on until you pick", div().into_any_element(), cx)
                .into_any_element(),
        ];
        for team in &connection.teams {
            let (id, on) = (team.id.clone(), connection.scope.teams.contains(&team.id));
            let switch = Switch::new(SharedString::from(format!("team-{}", team.key))).checked(on).on_click(
                move |on: &bool, _, cx| {
                    let action = ConnectionAction::SetTeam { host: Host::Linear, team: id.clone(), on: *on };
                    crate::data::apply(Actor::Operator, action, cx);
                },
            );
            rows.push(row(&team.name, &team.key, switch.into_any_element(), cx).into_any_element());
        }
        rows
    }

    /// Which pull requests sync, and the repos with a github.com origin, each with a switch.
    fn render_github_repos(connection: Option<&Connection>, cx: &App) -> Vec<AnyElement> {
        let Some(connection) = connection else { return Vec::new() };
        let mut rows = Vec::new();
        let scope = connection.scope.pull_requests;
        let items = PullRequests::ALL
            .into_iter()
            .map(|choice| {
                let action: Action = Box::new(move |cx| {
                    let action = ConnectionAction::SetPullRequests { host: Host::Github, pull_requests: choice };
                    crate::data::apply(Actor::Operator, action, cx);
                });
                (choice.label().to_owned(), choice == scope, action)
            })
            .collect();
        rows.push(
            row(
                "Pull requests",
                "Involving me: those you wrote, were asked to review, are assigned or mentioned in",
                menu("pull-requests-scope", scope.label().to_owned(), items).into_any_element(),
                cx,
            )
            .into_any_element(),
        );
        if connection.repos.is_empty() {
            rows.push(muted("None of your repos has a github.com origin.", cx).into_any_element());
            return rows;
        }
        rows.push(
            row("Repos", "Your repos whose origin is on github.com", div().into_any_element(), cx).into_any_element(),
        );
        for repo in &connection.repos {
            let name = repo.name.clone();
            let on = repo.reachable && connection.repo_on(&repo.name);
            let switch = Switch::new(SharedString::from(format!("repo-{}", repo.name)))
                .checked(on)
                .disabled(!repo.reachable)
                .when(!repo.reachable, |this| this.tooltip("This token can't see the repo on GitHub"))
                .on_click(move |on: &bool, _, cx| {
                    let action = ConnectionAction::SetRepo { host: Host::Github, repo: name.clone(), on: *on };
                    crate::data::apply(Actor::Operator, action, cx);
                });
            rows.push(row(&repo.name, &path_name(&repo.path), switch.into_any_element(), cx).into_any_element());
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use ar_tasks::Account;

    use super::*;

    fn state(status: ConnectorStatus) -> ConnectorState {
        ConnectorState { name: "linear".into(), status, cursor: None, last_synced_at: None, last_error: None }
    }

    #[test]
    fn the_status_row_says_how_the_connection_is_doing() {
        let mut connection = Connection::new(Host::Linear);
        let said = |connection: Option<&Connection>, status| status_text(connection, Some(&state(status)), 1_000);
        assert_eq!(said(None, ConnectorStatus::Syncing), "Not connected");
        assert_eq!(said(Some(&connection), ConnectorStatus::Syncing), "Checking…");
        assert_eq!(said(Some(&connection), ConnectorStatus::Synced { at: 700 }), "Synced 5m ago");
        assert_eq!(said(Some(&connection), ConnectorStatus::Synced { at: 1_000 }), "Synced just now");
        connection.viewer = Some(Account { id: "1".into(), login: Some("ada".into()), url: None });
        connection.from_cli = true;
        assert_eq!(
            said(Some(&connection), ConnectorStatus::Synced { at: 700 }),
            "Synced 5m ago · ada · from the GitHub CLI"
        );
        assert_eq!(said(Some(&connection), ConnectorStatus::NeedsSignIn), "Needs sign-in");
        assert_eq!(said(Some(&connection), ConnectorStatus::Offline), "Offline · ada · from the GitHub CLI");
        connection.on = false;
        assert_eq!(said(Some(&connection), ConnectorStatus::Offline), "Not connected");
    }
}
