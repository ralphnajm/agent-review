//! A project's settings: the MCP servers its sessions get (the app's own
//! list, [`McpServersView`]), and its agent setup as the agent's files say:
//! commands and skills, subagents, hooks, permission rules, environment and
//! model. The agent's connector reads the setup from the agent's own files
//! ([`ar_agents::Adapter::project_config`]) into the data layer
//! (`ar_data::catalog`), which this follows.

use std::path::{Path, PathBuf};

use gpui::Entity;
use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::data::{self, Live};
use crate::ui::icons::{IconName, icon};
use crate::ui::mcp_servers::{McpServersView, Place};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::config::{Decision, ProjectConfig, Scope};
use ar_agents::{AgentKind, DetectedAgent, Source};
use ar_data::Actor;
use ar_data::Entity as _;
use ar_data::catalog::{Asked, CatalogAction, ProjectSetup, project_id};

/// The widest the settings read.
const COLUMN: f32 = 760.;

pub struct ProjectSettingsView {
    project: PathBuf,
    agent: DetectedAgent,
    /// The setup, once read.
    config: Option<ProjectConfig>,
    /// The setup in the data layer, followed once asked for.
    setup: Option<Entity<Live<Option<ProjectSetup>>>>,
    /// The MCP servers its sessions get.
    servers: Entity<McpServersView>,
    /// Drawn inside another page, which scrolls it.
    embedded: bool,
}

impl ProjectSettingsView {
    pub fn new(project: PathBuf, agent: DetectedAgent, cx: &mut Context<Self>) -> Self {
        let servers = cx.new(|cx| McpServersView::new(Place::Repo(project.clone()), cx));
        let mut this = Self { project, agent, config: None, setup: None, servers, embedded: false };
        this.reload(cx);
        this
    }

    /// Drawn inside another page, which scrolls it: its sections only.
    pub fn embed(&mut self) {
        self.embedded = true;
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
}

impl Render for ProjectSettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(config) = self.config.clone() else {
            return div().size_full().bg(cx.theme().background).into_any_element();
        };
        let servers = self.servers.clone();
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
pub(super) fn list(empty: bool, rows: impl Iterator<Item = AnyElement>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.35))
        .when(empty, |this| this.child(div().px_3().py_2p5().text_color(theme.muted_foreground).child("None")))
        .children(rows.map(|row| div().border_b_1().border_color(theme.border.opacity(0.5)).child(row)))
}

pub(super) fn row(_cx: &App) -> gpui::Div {
    h_flex().min_w_0().px_3().py_2p5().gap_2p5()
}

pub(super) fn name(text: &str) -> impl IntoElement {
    div().flex_none().font_weight(FontWeight::MEDIUM).child(SharedString::from(text.to_owned()))
}

pub(super) fn muted(text: String, cx: &App) -> impl IntoElement {
    div().min_w_0().truncate().text_color(cx.theme().muted_foreground).child(SharedString::from(text))
}

pub(super) fn mono(text: String, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .min_w_0()
        .truncate()
        .font_family(theme.mono_font_family.clone())
        .text_color(theme.muted_foreground)
        .child(SharedString::from(text))
}

pub(super) fn badge(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .flex_none()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text(Text::Xs, cx)
        .text_color(theme.muted_foreground)
        .child(text.into())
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
