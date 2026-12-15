//! Settings › Integrations: a row per service (its logo, name and what it does) with Enable, or
//! Manage once it's on, and the dialog both open. The dialog follows the connection in the data
//! layer (it reads local data only) and moves from asking for the credentials to the service's
//! options by itself once the connector has verified them.
//!
//! Adding a service is a [`Host`], a row in the settings schema and its part of the dialog
//! (`credentials` and `options`, keyed by the host).

use std::collections::BTreeSet;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::notification::Notification;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::switch::Switch;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};

use super::page::SettingsPage;
use super::sections::{Action, Integrations, menu, picker_menu, row, status_text, watch_connections};
use crate::data::Live;
use crate::ui::icons::{IconName, icon};
use crate::ui::notifications::toast;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::Actor;
use ar_data::sync::{ConnectorState, ConnectorStatus, Unsent};
use ar_store::settings::schema::Kind;
use ar_tasks::connection::{PullRequests, StateMap};
use ar_tasks::hosted::github_edits::GithubEditAction;
use ar_tasks::hosted::linear_edits::LinearEditAction;
use ar_tasks::{Connection, ConnectionAction, Host, Status};

/// The host an integration row is for.
pub(super) fn host_of(kind: &Kind) -> Option<Host> {
    match kind {
        Kind::Integration(key) => Host::from_key(key),
        _ => None,
    }
}

impl SettingsPage {
    /// What an enabled integration's row says in place of its description: how it's doing.
    pub(super) fn integration_line(&self, host: Host, cx: &App) -> Option<String> {
        let connection = self.connection(host, cx).filter(|connection| connection.on)?;
        let state = self.connections.read(cx).get().1.iter().find(|state| state.name == host.key()).cloned();
        Some(status_text(Some(&connection), state.as_ref(), crate::clock::now()))
    }

    /// Enable, or Manage once it's on: both open the dialog.
    pub(super) fn render_integration_control(&self, host: Host, cx: &App) -> AnyElement {
        let enabled = self.connection(host, cx).is_some_and(|connection| connection.on);
        let label = if enabled { "Manage" } else { "Enable" };
        Button::new(SharedString::from(format!("integration-{}", host.key())))
            .label(label)
            .accessibility_label(format!("{label} {host}"))
            .small()
            .outline()
            .on_click(move |_, window, cx| IntegrationDialog::open(host, window, cx))
            .into_any_element()
    }
}

/// How GitHub is signed in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Cli,
    Token,
}

/// Credentials sent, and what the connection looked like then, until the connector answers.
struct Pending {
    refresh: u64,
    viewer: Option<String>,
}

/// The dialog that sets an integration up, and manages it once it's on.
pub(super) struct IntegrationDialog {
    host: Host,
    /// Opened for an integration that's on.
    managing: bool,
    live: Entity<Live<Integrations>>,
    /// The API key or token being typed.
    key: Entity<InputState>,
    method: Method,
    pending: Option<Pending>,
    /// Linear's key is being replaced.
    replacing: bool,
    /// The last refusal said, so it's said once.
    said: Option<String>,
    status_maps: BTreeSet<String>,
    unsent_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl IntegrationDialog {
    pub(super) fn open(host: Host, window: &mut Window, cx: &mut App) {
        let dialog = cx.new(|cx| Self::new(host, window, cx));
        // Linear asks for its key first: ready to type.
        if host == Host::Linear {
            let key = dialog.read(cx).key.clone();
            key.update(cx, |key, cx| key.focus(window, cx));
        }
        let title = if dialog.read(cx).managing { format!("Manage {host}") } else { format!("Set up {host}") };
        window.open_dialog(cx, move |dialog_window, _, _| {
            dialog_window
                .title(SharedString::from(title.clone()))
                .w(px(560.))
                // Enter submits the field, never closes the dialog.
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }

    fn new(host: Host, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let live = watch_connections(cx);
        let placeholder = match host {
            Host::Linear => "lin_api_…",
            Host::Github => "ghp_… or github_pat_…",
        };
        let key = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(placeholder));
        let subscriptions = vec![
            cx.observe(&live, |this, _, cx| this.followed(cx)),
            cx.subscribe_in(&key, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.submit(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
        ];
        let connection = live.read(cx).get().0.iter().find(|connection| connection.host == host).cloned();
        let by_token =
            connection.as_ref().is_some_and(|connection| connection.viewer.is_some() && !connection.from_cli);
        Self {
            host,
            managing: connection.as_ref().is_some_and(|connection| connection.on),
            live,
            key,
            method: if by_token { Method::Token } else { Method::Cli },
            pending: None,
            replacing: false,
            said: connection.and_then(|connection| connection.token_error),
            status_maps: BTreeSet::new(),
            unsent_open: false,
            _subscriptions: subscriptions,
        }
    }

    fn connection(&self, cx: &App) -> Option<Connection> {
        self.live.read(cx).get().0.iter().find(|connection| connection.host == self.host).cloned()
    }

    fn state(&self, cx: &App) -> Option<ConnectorState> {
        self.live.read(cx).get().1.iter().find(|state| state.name == self.host.key()).cloned()
    }

    /// The data changed: says the connector's answer to what was sent, once.
    fn followed(&mut self, cx: &mut Context<Self>) {
        let (connection, state) = (self.connection(cx), self.state(cx));
        let Some(connection) = connection else { return };
        let host = self.host;
        let answered = self.pending.as_ref().filter(|pending| connection.refresh > pending.refresh);
        if let Some(pending) = answered {
            let status = state.map(|state| state.status);
            let reached = matches!(&status, Some(ConnectorStatus::Synced { at }) if *at > 0);
            let down = match &status {
                Some(ConnectorStatus::Offline) => Some(format!("Couldn't reach {host}")),
                Some(ConnectorStatus::Error { message }) => Some(format!("{host}: {message}")),
                _ => None,
            };
            let first = pending.viewer.is_none();
            let new_viewer =
                connection.viewer.as_ref().is_some_and(|viewer| Some(&viewer.id) != pending.viewer.as_ref());
            if let Some(error) = &connection.token_error {
                self.pending = None;
                self.said = Some(error.clone());
                toast(Notification::error(error.clone()), cx);
            } else if connection.viewer.is_some() && (new_viewer || reached) {
                self.pending = None;
                let said = if first { format!("Connected to {host}") } else { format!("{host} sign-in updated") };
                toast(Notification::success(said), cx);
            } else if connection.viewer.is_none()
                && let Some(down) = down
            {
                self.pending = None;
                toast(Notification::error(down), cx);
            }
        } else if connection.token_error != self.said {
            if let Some(error) = &connection.token_error {
                toast(Notification::error(error.clone()), cx);
            }
            self.said.clone_from(&connection.token_error);
        }
        cx.notify();
    }

    /// Sends what was chosen: the typed key or token, or GitHub's CLI sign-in.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let host = self.host;
        let connection = self.connection(cx);
        let pending = Pending {
            refresh: connection.as_ref().map_or(0, |connection| connection.refresh),
            viewer: connection.and_then(|connection| connection.viewer).map(|viewer| viewer.id),
        };
        let method = if host == Host::Linear { Method::Token } else { self.method };
        match method {
            Method::Token => {
                let typed = self.key.read(cx).value().trim().to_owned();
                if typed.is_empty() {
                    return;
                }
                self.pending = Some(pending);
                let save = crate::integrations::save(host, &typed, cx);
                cx.spawn_in(window, async move |this, cx| {
                    let saved = save.await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        match saved {
                            Ok(()) => {
                                this.key.update(cx, |key, cx| key.set_value("", window, cx));
                                this.replacing = false;
                            }
                            Err(err) => {
                                this.pending = None;
                                toast(Notification::error(format!("{err:#}")), cx);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Method::Cli => {
                self.pending = Some(pending);
                let signed_in = cx.background_spawn(async { ar_github::gh_auth_token().is_some() });
                cx.spawn(async move |this, cx| {
                    let signed_in = signed_in.await;
                    let _ = this.update(cx, |this, cx| {
                        if signed_in {
                            // The saved token goes, so the CLI's is the one used, and the connector looks again.
                            let forget = crate::integrations::forget(Host::Github, cx);
                            cx.spawn(async move |_, cx| {
                                if let Err(err) = forget.await {
                                    cx.update(|cx| {
                                        toast(Notification::error(format!("Could not forget the token: {err:#}")), cx);
                                    });
                                }
                            })
                            .detach();
                        } else {
                            this.pending = None;
                            toast(
                                Notification::error(
                                    "The GitHub CLI isn't signed in. Run gh auth login, then try again",
                                ),
                                cx,
                            );
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.host;
        let disconnected = crate::integrations::disconnect(host, cx);
        window.close_dialog(cx);
        cx.spawn(async move |_, cx| {
            let result = disconnected.await;
            cx.update(|cx| match result {
                Ok(()) => toast(Notification::success(format!("Disconnected from {host}")), cx),
                Err(err) => toast(Notification::error(format!("Could not disconnect: {err:#}")), cx),
            });
        })
        .detach();
    }

    fn toggle_map(&mut self, team: &str) {
        if !self.status_maps.remove(team) {
            self.status_maps.insert(team.to_owned());
        }
    }

    /// What of `connector`'s changes isn't sent yet.
    fn changes_of(&self, connector: &str, cx: &App) -> Vec<(Unsent, String)> {
        self.live.read(cx).get().2.iter().filter(|(row, _)| row.effect.connector == connector).cloned().collect()
    }

    fn toggle_unsent(&mut self) {
        self.unsent_open = !self.unsent_open;
    }
}

/// A line of help under a field.
fn help(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div().text(Text::Xs, cx).text_color(cx.theme().muted_foreground).child(text.into()).into_any_element()
}

fn label(text: &'static str) -> AnyElement {
    div().font_weight(FontWeight::MEDIUM).child(text).into_any_element()
}

impl IntegrationDialog {
    /// What's asked before the service is on: how to sign in.
    fn credentials(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.host {
            Host::Linear => v_flex()
                .gap_2()
                .child(label("API key"))
                .child(Input::new(&self.key))
                .child(help(
                    "Create one in Linear under Settings › Security and access › Personal API keys. \
                     It's kept in the system keyring",
                    cx,
                ))
                .into_any_element(),
            Host::Github => self.authorization(None, cx),
        }
    }

    /// GitHub's way to authorize: the GitHub CLI or a personal access token. `current` is how it's
    /// signed in now, once it is: then the choice needs its own button, as the footer's is Done.
    fn authorization(&self, current: Option<Method>, cx: &mut Context<Self>) -> AnyElement {
        let choice = |method: Method, text: &'static str, id: &'static str| {
            Button::new(id).label(text).small().outline().selected(self.method == method).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.method = method;
                    if method == Method::Token {
                        this.key.update(cx, |key, cx| key.focus(window, cx));
                    }
                    cx.notify();
                },
            ))
        };
        let busy = self.pending.is_some();
        let typed = !self.key.read(cx).value().trim().is_empty();
        let apply = current.map(|current| {
            let (text, ready) = match self.method {
                Method::Cli => ("Use GitHub CLI", current != Method::Cli),
                Method::Token => ("Save token", typed),
            };
            Button::new("integration-apply-auth")
                .label(text)
                .small()
                .outline()
                .loading(busy)
                .disabled(!ready)
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
        });
        let pane = match self.method {
            Method::Cli => v_flex()
                .gap_2()
                .child(help("Uses the account the GitHub CLI is signed in to. Run gh auth login first if it isn't", cx))
                .into_any_element(),
            Method::Token => v_flex()
                .gap_2()
                .child(Input::new(&self.key))
                .child(help(
                    "Needs write access to pull requests: the repo scope for a classic token, or Pull requests: \
                     Read and write for a fine-grained one. It's kept in the system keyring",
                    cx,
                ))
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(label("Authorize with"))
            .child(h_flex().gap_1().child(choice(Method::Cli, "GitHub CLI", "integration-method-cli")).child(choice(
                Method::Token,
                "Personal access token",
                "integration-method-token",
            )))
            .child(pane)
            .children(apply.map(|apply| h_flex().child(apply)))
            .into_any_element()
    }

    /// What's chosen once it's on: the sign-in, and what to sync.
    fn options(&self, connection: &Connection, cx: &mut Context<Self>) -> AnyElement {
        let who = connection.viewer.as_ref().and_then(|viewer| viewer.login.clone()).unwrap_or_default();
        match self.host {
            Host::Linear => {
                let key: AnyElement = if self.replacing {
                    v_flex()
                        .gap_2()
                        .px_3()
                        .child(Input::new(&self.key))
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new("integration-save-key")
                                        .label("Save key")
                                        .small()
                                        .outline()
                                        .loading(self.pending.is_some())
                                        .disabled(self.key.read(cx).value().trim().is_empty())
                                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                                )
                                .child(Button::new("integration-cancel-key").label("Cancel").small().ghost().on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.replacing = false;
                                        cx.notify();
                                    }),
                                )),
                        )
                        .into_any_element()
                } else {
                    div().into_any_element()
                };
                let change = Button::new("integration-change-key")
                    .label("Change key")
                    .small()
                    .outline()
                    .disabled(self.replacing)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.replacing = true;
                        this.key.update(cx, |key, cx| key.focus(window, cx));
                        cx.notify();
                    }));
                let account = format!("Signed in as {who}. The key is kept in the system keyring");
                let teams = teams_rows(connection, &self.status_maps, Self::toggle_map, cx);
                let changes = self.changes_of("linear", cx);
                let unsent = unsent_section(self.unsent_open, &changes, Self::toggle_unsent, cx);
                v_flex()
                    .child(row("API key", &account, change.into_any_element(), cx))
                    .child(key)
                    .children(teams)
                    .child(unsent)
                    .into_any_element()
            }
            Host::Github => {
                let current = if connection.from_cli { Method::Cli } else { Method::Token };
                let scope = connection.scope.pull_requests;
                let items = PullRequests::ALL
                    .into_iter()
                    .map(|choice| {
                        let action: Action = Box::new(move |cx| {
                            let action =
                                ConnectionAction::SetPullRequests { host: Host::Github, pull_requests: choice };
                            crate::data::apply(Actor::Operator, action, cx);
                        });
                        (choice.label().to_owned(), choice == scope, action)
                    })
                    .collect();
                let signed_in = format!(
                    "Signed in as {who} with {}",
                    if connection.from_cli { "the GitHub CLI" } else { "a personal access token" }
                );
                let changes = self.changes_of("github", cx);
                let unsent =
                    (!changes.is_empty()).then(|| unsent_section(self.unsent_open, &changes, Self::toggle_unsent, cx));
                v_flex()
                    .gap_3()
                    .child(div().px_3().text_color(cx.theme().muted_foreground).child(SharedString::from(signed_in)))
                    .child(div().px_3().child(self.authorization(Some(current), cx)))
                    .child(row(
                        "Pull requests",
                        "Involving me: those you wrote, were asked to review, are assigned or mentioned in",
                        menu("pull-requests-scope", scope.label().to_owned(), items).into_any_element(),
                        cx,
                    ))
                    .children(unsent)
                    .into_any_element()
            }
        }
    }

    fn footer(&self, verified: bool, cx: &mut Context<Self>) -> AnyElement {
        if !verified {
            let ready =
                self.host == Host::Github && self.method == Method::Cli || !self.key.read(cx).value().trim().is_empty();
            return h_flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("integration-cancel")
                        .label("Cancel")
                        .small()
                        .outline()
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(
                    Button::new("integration-connect")
                        .label("Connect")
                        .small()
                        .primary()
                        .loading(self.pending.is_some())
                        .disabled(!ready)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
                .into_any_element();
        }
        let host = self.host;
        let syncing = matches!(self.state(cx).map(|state| state.status), Some(ConnectorStatus::Syncing));
        h_flex()
            .gap_2()
            .child(
                Button::new("integration-sync")
                    .label("Sync now")
                    .accessibility_label(format!("Sync {host} now"))
                    .small()
                    .outline()
                    .loading(syncing)
                    .on_click(move |_, _, cx| crate::integrations::sync_now(host, cx)),
            )
            .child(
                Button::new("integration-disconnect")
                    .label("Disconnect")
                    .accessibility_label(format!("Disconnect {host}"))
                    .small()
                    .outline()
                    .on_click(cx.listener(|this, _, window, cx| this.disconnect(window, cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("integration-done")
                    .label("Done")
                    .small()
                    .primary()
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .into_any_element()
    }
}

impl Render for IntegrationDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connection = self.connection(cx);
        let verified = connection.as_ref().is_some_and(|connection| connection.on && connection.viewer.is_some());
        let body = match connection.filter(|_| verified) {
            Some(connection) => self.options(&connection, cx),
            None => self.credentials(cx),
        };
        v_flex()
            .gap_4()
            .text(Text::Sm, cx)
            .child(v_flex().max_h(px(460.)).overflow_y_scrollbar().child(body))
            .child(self.footer(verified, cx))
    }
}

/// The Linear workspace's teams, each with a switch: none are on until picked. Each can open its
/// status map.
fn teams_rows<T: 'static>(
    connection: &Connection,
    open: &BTreeSet<String>,
    toggle: fn(&mut T, &str),
    cx: &mut Context<T>,
) -> Vec<AnyElement> {
    if connection.teams.is_empty() {
        return vec![
            div()
                .px_3()
                .py_2()
                .text_color(cx.theme().muted_foreground)
                .child("Teams appear once the key is checked.")
                .into_any_element(),
        ];
    }
    let mut rows = vec![
        row("Teams", "Only the teams switched on sync. None are on until you pick", div().into_any_element(), cx)
            .into_any_element(),
    ];
    for team in &connection.teams {
        let (id, on) = (team.id.clone(), connection.scope.teams.contains(&team.id));
        let switch = Switch::new(SharedString::from(format!("team-{}", team.key)))
            .checked(on)
            .accessibility_label(format!("Sync {}", team.name))
            .on_click(move |on: &bool, _, cx| {
                let action = ConnectionAction::SetTeam { host: Host::Linear, team: id.clone(), on: *on };
                crate::data::apply(Actor::Operator, action, cx);
            });
        let map = connection.states.get(&team.id).filter(|map| on && !map.states.is_empty());
        let shown = open.contains(&team.id);
        let id = team.id.clone();
        let controls = h_flex()
            .gap_2()
            .when(map.is_some(), |controls| {
                controls.child(
                    Button::new(SharedString::from(format!("status-map-{}", team.key)))
                        .label("Status map")
                        .accessibility_label(format!("{} status map", team.key))
                        .icon(icon(disclosure_icon(shown), IconSize::Sm))
                        .small()
                        .ghost()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            toggle(this, &id);
                            cx.notify();
                        })),
                )
            })
            .child(switch);
        rows.push(row(&team.name, &team.key, controls.into_any_element(), cx).into_any_element());
        if let Some(map) = map.filter(|_| shown) {
            rows.push(state_map(&team.id, map, cx));
        }
    }
    rows
}

/// A connection's changes not sent yet, under a disclosure.
fn unsent_section<T: 'static>(
    open: bool,
    changes: &[(Unsent, String)],
    toggle: fn(&mut T),
    cx: &mut Context<T>,
) -> AnyElement {
    let disclosure = Button::new("linear-unsent")
        .label("Unsent changes")
        .icon(icon(disclosure_icon(open), IconSize::Sm))
        .small()
        .ghost()
        .on_click(cx.listener(move |this, _, _, cx| {
            toggle(this);
            cx.notify();
        }));
    v_flex()
        .items_start()
        .px_3()
        .py_2()
        .child(disclosure)
        .when(open, |this| {
            this.child(
                v_flex()
                    .w_full()
                    .h(px(192.))
                    .overflow_y_scrollbar()
                    .when(changes.is_empty(), |list| {
                        list.child(
                            div().px_3().py_2().text_color(cx.theme().muted_foreground).child("No unsent changes"),
                        )
                    })
                    .children(changes.iter().map(|(change, label)| unsent_row(change, label, cx))),
            )
        })
        .into_any_element()
}

fn disclosure_icon(open: bool) -> IconName {
    if open { IconName::ChevronDown } else { IconName::ChevronRight }
}

fn unsent_row(change: &Unsent, label: &str, cx: &App) -> impl IntoElement {
    let effect = change.effect.id.clone();
    let github = change.effect.connector == "github";
    let retry = if github {
        crate::ui::github_sync::retry_button(SharedString::from(format!("retry-{effect}")), effect.clone())
    } else {
        crate::ui::linear_sync::retry_button(SharedString::from(format!("retry-{effect}")), effect.clone())
    }
    .disabled(!change.failed)
    .when(!change.failed, |button| button.tooltip("This change will be sent automatically"));
    let discard = Button::new(SharedString::from(format!("discard-{effect}")))
        .label("Discard")
        .small()
        .ghost()
        .disabled(change.running)
        .when(change.running, |button| button.tooltip("This change is being sent"))
        .on_click(move |_, _, cx| {
            if github {
                crate::ui::github_sync::apply(GithubEditAction::Discard { id: effect.clone() }, cx);
            } else {
                crate::ui::linear_sync::apply(LinearEditAction::Discard { id: effect.clone() }, cx);
            }
        });
    let status = if change.running { "Sending" } else { change.error.as_deref().unwrap_or("Queued") };
    row(label, status, h_flex().gap_1().child(retry).child(discard).into_any_element(), cx)
}

fn state_map(team: &str, map: &StateMap, cx: &App) -> AnyElement {
    let inbound = map.states.iter().map(|state| {
        let status = map.into.get(&state.id).copied().unwrap_or_else(|| state.default_status());
        let choices = Status::ALL
            .into_iter()
            .map(|choice| {
                let team = team.to_owned();
                let state = state.id.clone();
                let apply: Action = Box::new(move |cx| {
                    crate::data::apply(
                        Actor::Operator,
                        ConnectionAction::SetStateIn { team: team.clone(), state: state.clone(), status: choice },
                        cx,
                    );
                });
                (choice.label().to_owned(), choice == status, apply)
            })
            .collect();
        let picker = picker_menu(
            SharedString::from(format!("{team}-in-{}", state.id)),
            status.label().to_owned(),
            choices,
            Some(format!("Map Linear {}", state.name)),
        );
        row(&state.name, "", picker.into_any_element(), cx)
    });
    let outbound = Status::ALL.into_iter().map(|status| {
        let selected = map.outgoing(status);
        let choices = std::iter::once(("Keep local", None))
            .chain(map.states.iter().map(|state| (state.name.as_str(), Some(state.id.as_str()))))
            .map(|(label, state)| {
                let checked = state == selected;
                let team = team.to_owned();
                let state = state.map(str::to_owned);
                let apply: Action = Box::new(move |cx| {
                    crate::data::apply(
                        Actor::Operator,
                        ConnectionAction::SetStateOut { team: team.clone(), status, state: state.clone() },
                        cx,
                    );
                });
                (label.to_owned(), checked, apply)
            })
            .collect();
        let current = selected.and_then(|id| map.state(id)).map_or("Keep local", |state| &state.name);
        let picker = picker_menu(
            SharedString::from(format!("{team}-out-{}", status.label())),
            current.to_owned(),
            choices,
            Some(format!("Send {}", status.label())),
        );
        row(status.label(), "", picker.into_any_element(), cx)
    });
    let muted =
        |text: &'static str| div().px_3().py_2().text(Text::Sm, cx).text_color(cx.theme().muted_foreground).child(text);
    v_flex()
        .ml_3()
        .pl_2()
        .border_l_1()
        .border_color(cx.theme().border)
        .child(muted("From Linear"))
        .children(inbound)
        .child(muted("To Linear"))
        .children(outbound)
        .into_any_element()
}
