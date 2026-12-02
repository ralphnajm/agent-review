//! A project's agent setup, as its files say: MCP servers (with how they're
//! doing in the project's sessions), commands and skills, subagents, hooks,
//! permission rules, environment and model. The agent's connector reads it
//! from the agent's own files ([`ar_agents::Adapter::project_config`]) into
//! the data layer (`ar_data::catalog`), which this follows.

use std::path::{Path, PathBuf};

use gpui::Entity;
use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::switch::Switch;
use gpui_component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};

use crate::data::{self, Live};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::config::{ConfiguredServer, Decision, NewServer, ProjectConfig, Scope, Transport};
use ar_agents::{AgentKind, Capabilities, DetectedAgent, McpStatus, Source};
use ar_data::Actor;
use ar_data::Entity as _;
use ar_data::catalog::{
    Asked, CatalogAction, ChangeStatus, ConfigChange, ProjectConfigAction, ProjectSetup, SetupChange, project_id,
    setup_changes,
};

/// The widest the settings read.
const COLUMN: f32 = 760.;

pub struct ProjectSettingsView {
    project: PathBuf,
    agent: DetectedAgent,
    /// The setup, once read.
    config: Option<ProjectConfig>,
    /// The setup in the data layer, followed once asked for.
    setup: Option<Entity<Live<Option<ProjectSetup>>>>,
    /// What the project's latest session said it offers, for the servers' status.
    live: Option<Capabilities>,
    /// The servers being changed or signed in to, by name.
    busy: std::collections::HashSet<String>,
    /// What went wrong with the last change.
    error: Option<String>,
    /// The new server being filled in.
    adding: Option<AddForm>,
    /// The name of the server being added, until its change is done.
    adding_server: Option<String>,
    /// The changes asked of the agent in the project, as the data has them.
    changes: Option<Entity<Live<Vec<SetupChange>>>>,
    /// When the view opened (Unix seconds): older failures aren't shown.
    opened: i64,
    /// The last finished change the setup was read again after (Unix seconds).
    reloaded: i64,
    /// Drawn inside another page, which scrolls it.
    embedded: bool,
}

/// The fields of a new MCP server.
struct AddForm {
    name: Entity<InputState>,
    /// A command, or a URL.
    target: Entity<InputState>,
    scope: Scope,
}

impl ProjectSettingsView {
    pub fn new(project: PathBuf, agent: DetectedAgent, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            project,
            agent,
            config: None,
            setup: None,
            live: None,
            busy: std::collections::HashSet::default(),
            error: None,
            adding: None,
            adding_server: None,
            changes: None,
            opened: crate::clock::now(),
            reloaded: crate::clock::now(),
            embedded: false,
        };
        this.reload(cx);
        this.follow_changes(cx);
        this
    }

    /// Drawn inside another page, which scrolls it: its sections only.
    pub fn embed(&mut self) {
        self.embedded = true;
    }

    /// Asks the agent's connector to make `change` (a project config
    /// action, carried out through the agent's CLI off the app); the server
    /// shows pending, then done or failed, from the data.
    fn change(&mut self, change: ConfigChange, cx: &mut Context<Self>) {
        let (agent, project) = (self.agent.kind, self.project.clone());
        self.error = None;
        if matches!(change, ConfigChange::Add { .. }) {
            self.adding_server = Some(change.server().to_owned());
        }
        data::apply(Actor::Operator, ProjectConfigAction::Change { agent, project, change }, cx);
        cx.notify();
    }

    /// Follows the changes asked of the agent in the project: which servers
    /// are being changed, and what went wrong with one asked since the view opened.
    fn follow_changes(&mut self, cx: &mut Context<Self>) {
        let (agent, project) = (self.agent.kind, self.project.clone());
        let changes = Live::new(&[SetupChange::KIND], move |read| setup_changes(read, agent, &project), cx);
        cx.observe(&changes, |this: &mut Self, changes, cx| {
            let changes = changes.read(cx).get().clone();
            this.take_changes(&changes);
            // A change finished: the setup as the agent's files say now.
            let finished = changes
                .iter()
                .filter(|change| change.status != ChangeStatus::Pending)
                .map(|change| change.at)
                .max()
                .unwrap_or(0);
            if finished > this.reloaded {
                this.reloaded = finished;
                this.reload(cx);
            }
            cx.notify();
        })
        .detach();
        let known = changes.read(cx).get().clone();
        self.take_changes(&known);
        self.changes = Some(changes);
    }

    fn take_changes(&mut self, changes: &[SetupChange]) {
        self.busy = changes
            .iter()
            .filter(|change| change.status == ChangeStatus::Pending)
            .map(|change| change.change.server().to_owned())
            .collect();
        let since = self.opened;
        let failed = changes
            .iter()
            .filter(|change| change.at >= since)
            .filter_map(|change| match &change.status {
                ChangeStatus::Failed { message } => Some((change.at, message.clone())),
                _ => None,
            })
            .max_by_key(|(at, _)| *at);
        if let Some((_, message)) = failed {
            self.error = Some(message);
        }
        if let Some(adding) = &self.adding_server
            && changes.iter().any(|change| {
                change.change.server() == adding.as_str()
                    && matches!(change.change, ConfigChange::Add { .. })
                    && change.status == ChangeStatus::Done
            })
        {
            self.adding = None;
            self.adding_server = None;
        }
    }

    fn set_enabled(&mut self, server: ConfiguredServer, enabled: bool, cx: &mut Context<Self>) {
        self.change(ConfigChange::SetEnabled { server, enabled }, cx);
    }

    fn sign_in(&mut self, name: String, cx: &mut Context<Self>) {
        self.change(ConfigChange::SignIn { name }, cx);
    }

    fn open_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let target = cx.new(|cx| InputState::new(window, cx).placeholder("Command, or URL"));
        name.update(cx, |name, cx| name.focus(window, cx));
        self.adding = Some(AddForm { name, target, scope: Scope::Local });
        cx.notify();
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.adding else { return };
        let name = form.name.read(cx).value().trim().to_owned();
        let target = form.target.read(cx).value().trim().to_owned();
        let Some(server) = new_server(&name, &target, form.scope) else {
            self.error = Some("A server needs a name, and a command or a URL.".into());
            cx.notify();
            return;
        };
        self.change(ConfigChange::Add { server }, cx);
    }

    fn render_add(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.adding.as_ref()?;
        let scopes = [Scope::Local, Scope::Project, Scope::User].map(|scope| {
            Button::new(scope_label(scope))
                .label(scope_label(scope))
                .small()
                .ghost()
                .selected(form.scope == scope)
                .tooltip(match scope {
                    Scope::Local => "Only you, in this project",
                    Scope::Project => "Everyone, in this project's .mcp.json",
                    Scope::User => "Only you, in every project",
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.adding {
                        form.scope = scope;
                    }
                    cx.notify();
                }))
        });
        Some(
            v_flex()
                .px_3()
                .py_2p5()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().border.opacity(0.5))
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().w(px(160.)).flex_none().child(Input::new(&form.name)))
                        .child(div().flex_1().child(Input::new(&form.target))),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .children(scopes)
                        .child(div().flex_1())
                        .child(Button::new("cancel-add").label("Cancel").ghost().small().on_click(cx.listener(
                            |this, _, _, cx| {
                                this.adding = None;
                                cx.notify();
                            },
                        )))
                        .child(
                            Button::new("add-server")
                                .label("Add")
                                .primary()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.add(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    pub fn agent_kind(&self) -> AgentKind {
        self.agent.kind
    }

    /// Has the agent's connector read the setup again, in the background.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let (project, agent) = (self.project.clone(), self.agent.kind);
        data::apply(Actor::App, CatalogAction::Ask { agent, project: project.clone(), asked: Asked::Setup }, cx);
        if self.setup.is_none() {
            let id = project_id(agent, &project);
            let setup = Live::new(&[ProjectSetup::KIND], move |read| read.get::<ProjectSetup>(&id), cx);
            cx.observe(&setup, |this: &mut Self, setup, cx| {
                this.config = setup.read(cx).get().as_ref().map(|setup| setup.config.clone());
                cx.notify();
            })
            .detach();
            self.config = setup.read(cx).get().as_ref().map(|setup| setup.config.clone());
            self.setup = Some(setup);
        }
    }

    /// What the project's sessions last said they offer.
    pub fn set_live(&mut self, live: Option<Capabilities>, cx: &mut Context<Self>) {
        if self.live != live {
            self.live = live;
            cx.notify();
        }
    }

    /// The view's part of the window's top bar.
    pub fn render_header(&self, cx: &App) -> AnyElement {
        let name = self.project.file_name().map_or_default(|name| name.to_string_lossy().into_owned());
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::Settings, IconSize::Sm).text_color(cx.theme().muted_foreground))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
            .child(div().text_color(cx.theme().muted_foreground).child(self.agent.kind.name()))
            .into_any_element()
    }

    fn render_servers(&self, config: &ProjectConfig, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let add = self.render_add(cx);
        let mut rows: Vec<AnyElement> = add.into_iter().collect();
        rows.extend(config.mcp_servers.iter().enumerate().map(|(index, server)| self.render_server(index, server, cx)));
        let empty = rows.is_empty();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .child(div().flex_1().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child("MCP servers"))
                    .when(self.adding.is_none(), |this| {
                        this.child(
                            Button::new("open-add")
                                .icon(icon(IconName::Plus, IconSize::Sm))
                                .label("Add")
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| this.open_add(window, cx))),
                        )
                    }),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_color(theme.danger).child(SharedString::from(error)))
            })
            .child(list(empty, rows.into_iter(), cx))
            .into_any_element()
    }

    fn render_server(&self, index: usize, server: &ConfiguredServer, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let live = self.live.as_ref().and_then(|live| live.mcp_servers.iter().find(|live| live.name == server.name));
        let (status, color) = match (server.enabled, live.map(|live| live.status)) {
            (false, _) | (true, Some(McpStatus::Disabled)) => ("Off", theme.muted_foreground),
            (true, Some(McpStatus::Connected)) => ("Connected", theme.success),
            (true, Some(McpStatus::NeedsSignIn)) => ("Needs sign-in", theme.warning),
            (true, Some(McpStatus::Failed)) => ("Failed", theme.danger),
            (true, Some(McpStatus::Pending)) => ("Starting", theme.muted_foreground),
            (true, None) => ("On", theme.muted_foreground),
        };
        let detail = match &server.transport {
            Transport::Stdio { command, args } => {
                std::iter::once(command.as_str()).chain(args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
            }
            Transport::Remote { url } => url.clone(),
        };
        let tools = live.map(|live| live.tools.len()).filter(|count| *count > 0);
        let busy = self.busy.contains(&server.name);
        row(cx)
            .child(div().size(px(8.)).flex_none().rounded_full().bg(color))
            .child(name(&server.name))
            .child(badge(scope_label(server.scope), cx))
            .child(div().flex_1().min_w_0().child(mono(detail, cx)))
            .when_some(tools, |this, tools| {
                this.child(muted(if tools == 1 { "1 tool".into() } else { format!("{tools} tools") }, cx))
            })
            .child(div().flex_none().text_color(color).child(status))
            .when(live.is_some_and(|live| live.status == McpStatus::NeedsSignIn) && server.enabled, |this| {
                let name = server.name.clone();
                this.child(
                    Button::new(("sign-in", index))
                        .label(if busy { "Signing in" } else { "Sign in" })
                        .small()
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| this.sign_in(name.clone(), cx))),
                )
            })
            .child({
                let toggled = server.clone();
                Switch::new(("server-on", index))
                    .checked(server.enabled)
                    .disabled(busy)
                    .tooltip("For new sessions")
                    .on_click(cx.listener(move |this, on: &bool, _, cx| this.set_enabled(toggled.clone(), *on, cx)))
            })
            .into_any_element()
    }
}

impl Render for ProjectSettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(config) = self.config.clone() else {
            return div().size_full().bg(cx.theme().background).into_any_element();
        };
        let servers = self.render_servers(&config, cx);
        let theme = cx.theme();
        let commands = config.commands.iter().map(|command| {
            row(cx)
                .child(icon(if command.skill { IconName::Sparkles } else { IconName::SquareSlash }, IconSize::Sm))
                .child(name(&format!("/{}", command.name)))
                .child(badge(source_label(command.source), cx))
                .when_some(command.argument_hint.clone(), |this, hint| this.child(mono(hint, cx)))
                .child(muted(command.description.clone(), cx))
                .into_any_element()
        });
        let subagents = config.subagents.iter().map(|subagent| {
            row(cx)
                .child(icon(IconName::Bot, IconSize::Sm))
                .child(name(&subagent.name))
                .child(badge(source_label(subagent.source), cx))
                .child(muted(subagent.description.clone(), cx))
                .into_any_element()
        });
        let hooks = config.hooks.iter().map(|hook| {
            row(cx)
                .child(name(&hook.event))
                .when_some(hook.matcher.clone(), |this, matcher| this.child(muted(matcher, cx)))
                .child(badge(scope_label(hook.scope), cx))
                .child(mono(hook.command.clone(), cx))
                .into_any_element()
        });
        let rules = config.permissions.iter().map(|rule| {
            let (word, color) = match rule.decision {
                Decision::Allow => ("Allow", theme.success),
                Decision::Ask => ("Ask", theme.warning),
                Decision::Deny => ("Deny", theme.danger),
            };
            row(cx)
                .child(div().w(px(48.)).flex_none().text_color(color).child(word))
                .child(mono(rule.rule.clone(), cx))
                .child(badge(scope_label(rule.scope), cx))
                .into_any_element()
        });
        let general: Vec<AnyElement> = [
            config.model.as_ref().map(|(model, scope)| ("Model", model.clone(), *scope)),
            config.default_mode.as_ref().map(|(mode, scope)| ("Permission mode", mode.clone(), *scope)),
        ]
        .into_iter()
        .flatten()
        .map(|(label, value, scope)| {
            row(cx)
                .child(div().w(px(140.)).flex_none().child(label))
                .child(mono(value, cx))
                .child(badge(scope_label(scope), cx))
                .into_any_element()
        })
        .chain(config.env.iter().map(|(variable, scope)| {
            row(cx)
                .child(div().w(px(140.)).flex_none().child("Environment"))
                .child(mono(variable.clone(), cx))
                .child(badge(scope_label(*scope), cx))
                .into_any_element()
        }))
        .collect();
        let general_empty = general.is_empty();
        let embedded = self.embedded;
        let sections = v_flex()
            .w_full()
            .max_w(px(COLUMN))
            .mx_auto()
            .when(!embedded, |this| this.px_4().py_8())
            .gap_8()
            .text(Text::Sm, cx)
            .child(servers)
            .child(section("Commands and skills", config.commands.is_empty(), commands, cx))
            .child(section("Subagents", config.subagents.is_empty(), subagents, cx))
            .child(section("Hooks", config.hooks.is_empty(), hooks, cx))
            .child(section("Permissions", config.permissions.is_empty(), rules, cx))
            .child(section("General", general_empty, general.into_iter(), cx));
        if embedded {
            return sections.into_any_element();
        }
        div()
            .id("project-settings")
            .size_full()
            .bg(theme.background)
            .overflow_y_scrollbar()
            .child(sections)
            .into_any_element()
    }
}

/// A titled list, or "None" under the title.
fn section(title: &'static str, empty: bool, rows: impl Iterator<Item = AnyElement>, cx: &App) -> AnyElement {
    v_flex()
        .gap_2()
        .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child(title))
        .child(list(empty, rows, cx))
        .into_any_element()
}

/// Rows in a frame, or "None".
fn list(empty: bool, rows: impl Iterator<Item = AnyElement>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.35))
        .when(empty, |this| this.child(div().px_3().py_2p5().text_color(theme.muted_foreground).child("None")))
        .children(rows.map(|row| div().border_b_1().border_color(theme.border.opacity(0.5)).child(row)))
}

/// The server the form describes: a URL is a remote server, anything else a
/// command with its arguments (split on spaces, quotes kept together).
fn new_server(name: &str, target: &str, scope: Scope) -> Option<NewServer> {
    if name.is_empty() || target.is_empty() {
        return None;
    }
    let transport = if target.starts_with("http://") || target.starts_with("https://") {
        Transport::Remote { url: target.to_owned() }
    } else {
        let mut words = split_words(target).into_iter();
        Transport::Stdio { command: words.next()?, args: words.collect() }
    };
    Some(NewServer { name: name.to_owned(), scope, transport })
}

/// `text` split on whitespace, with quoted parts kept whole.
fn split_words(text: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut started) = (Vec::new(), String::new(), None, false);
    for c in text.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (_, c) => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

fn row(_cx: &App) -> gpui::Div {
    h_flex().min_w_0().px_3().py_2p5().gap_2p5()
}

fn name(text: &str) -> impl IntoElement {
    div().flex_none().font_weight(FontWeight::MEDIUM).child(SharedString::from(text.to_owned()))
}

fn muted(text: String, cx: &App) -> impl IntoElement {
    div().min_w_0().truncate().text_color(cx.theme().muted_foreground).child(SharedString::from(text))
}

fn mono(text: String, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .min_w_0()
        .truncate()
        .font_family(theme.mono_font_family.clone())
        .text_color(theme.muted_foreground)
        .child(SharedString::from(text))
}

fn badge(text: &'static str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .flex_none()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text(Text::Xs, cx)
        .text_color(theme.muted_foreground)
        .child(text)
}

fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::User => "User",
        Scope::Project => "Project",
        Scope::Local => "Local",
    }
}

fn source_label(source: Source) -> &'static str {
    match source {
        Source::Builtin => "Built in",
        Source::User => "User",
        Source::Project => "Project",
        Source::Plugin => "Plugin",
        Source::Account => "Account",
        Source::Unknown => "Other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_makes_a_server() {
        let stdio = new_server("docs", "npx -y \"docs mcp\"", Scope::Local).unwrap();
        assert_eq!(
            stdio.transport,
            Transport::Stdio { command: "npx".into(), args: vec!["-y".into(), "docs mcp".into()] }
        );
        let remote = new_server("docs", "https://docs.example.com/mcp", Scope::User).unwrap();
        assert_eq!(remote.transport, Transport::Remote { url: "https://docs.example.com/mcp".into() });
        assert!(new_server("", "npx", Scope::Local).is_none());
        assert!(new_server("docs", "", Scope::Local).is_none());
    }
}
