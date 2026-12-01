//! A project's agent setup, as its files say: MCP servers (with how they're
//! doing in the project's sessions), commands and skills, subagents, hooks,
//! permission rules, environment and model. Read from the agent's own
//! files through its adapter ([`ar_agents::Adapter::project_config`]).

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::agents;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::config::{ConfiguredServer, Decision, ProjectConfig, Scope, Transport};
use ar_agents::{AgentKind, Capabilities, McpStatus, Source};

/// The widest the settings read.
const COLUMN: f32 = 760.;

pub struct ProjectSettingsView {
    project: PathBuf,
    agent: AgentKind,
    /// The setup, once read.
    config: Option<ProjectConfig>,
    /// What the project's latest session said it offers, for the servers' status.
    live: Option<Capabilities>,
}

impl ProjectSettingsView {
    pub fn new(project: PathBuf, agent: AgentKind, cx: &mut Context<Self>) -> Self {
        let mut this = Self { project, agent, config: None, live: None };
        this.reload(cx);
        this
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    /// Reads the setup again, off the UI thread.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let (project, agent) = (self.project.clone(), self.agent);
        let read = cx.background_executor().spawn(async move {
            let home = std::env::home_dir().unwrap_or_default();
            agents::adapter(agent).map_or_default(|adapter| adapter.project_config(&project, &home))
        });
        cx.spawn(async move |this, cx| {
            let config = read.await;
            let _ = this.update(cx, |this, cx| {
                this.config = Some(config);
                cx.notify();
            });
        })
        .detach();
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
            .child(div().text_color(cx.theme().muted_foreground).child(self.agent.name()))
            .into_any_element()
    }

    fn render_servers(&self, config: &ProjectConfig, cx: &App) -> AnyElement {
        let rows = config.mcp_servers.iter().map(|server| self.render_server(server, cx));
        section("MCP servers", config.mcp_servers.is_empty(), rows, cx)
    }

    fn render_server(&self, server: &ConfiguredServer, cx: &App) -> AnyElement {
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
        row(cx)
            .child(div().size(px(8.)).flex_none().rounded_full().bg(color))
            .child(name(&server.name))
            .child(badge(scope_label(server.scope), cx))
            .child(div().flex_1().min_w_0().child(mono(detail, cx)))
            .when_some(tools, |this, tools| {
                this.child(muted(if tools == 1 { "1 tool".into() } else { format!("{tools} tools") }, cx))
            })
            .child(div().flex_none().text_color(color).child(status))
            .into_any_element()
    }
}

impl Render for ProjectSettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(config) = self.config.clone() else {
            return div().size_full().bg(theme.background).into_any_element();
        };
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
        div()
            .id("project-settings")
            .size_full()
            .bg(theme.background)
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(COLUMN))
                    .mx_auto()
                    .px_4()
                    .py_8()
                    .gap_8()
                    .text(Text::Sm, cx)
                    .child(self.render_servers(&config, cx))
                    .child(section("Commands and skills", config.commands.is_empty(), commands, cx))
                    .child(section("Subagents", config.subagents.is_empty(), subagents, cx))
                    .child(section("Hooks", config.hooks.is_empty(), hooks, cx))
                    .child(section("Permissions", config.permissions.is_empty(), rules, cx))
                    .child(section("General", general_empty, general.into_iter(), cx)),
            )
            .into_any_element()
    }
}

/// A titled list, or "None" under the title.
fn section(title: &'static str, empty: bool, rows: impl Iterator<Item = AnyElement>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .gap_2()
        .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child(title))
        .child(
            v_flex()
                .rounded(cx.theme().radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .when(empty, |this| this.child(div().px_3().py_2p5().text_color(theme.muted_foreground).child("None")))
                .children(rows.map(|row| div().border_b_1().border_color(theme.border.opacity(0.5)).child(row))),
        )
        .into_any_element()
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
