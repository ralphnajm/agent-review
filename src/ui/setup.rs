//! First-run setup: choose which of the installed agents to use, then the
//! projects to work on, found from where those agents were used before, then
//! the MCP servers to import from the agents' own files (a step skipped when
//! there are none).

use std::path::PathBuf;

use gpui::{
    AppContext as _, Context, EventEmitter, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::tag::Tag;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use crate::agents;
use crate::projects;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::mcp_import::{self, Choice};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::title_bar::{self, TitleBar};
use ar_agents::{AgentKind, DetectedAgent};
use ar_orbs::{OrbSize, OrbState};
use ar_store::mcp::Own;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Agents,
    Projects,
    Mcp,
}

/// Setup is done: the agents the user enabled, the projects they added, and
/// the MCP servers they chose to import of those shown.
#[derive(Debug, Clone)]
pub struct SetupDone {
    pub agents: Vec<AgentKind>,
    pub projects: Vec<PathBuf>,
    pub mcp: Vec<Own>,
    pub mcp_shown: Vec<Own>,
}

struct Project {
    path: PathBuf,
    selected: bool,
}

pub struct SetupView {
    installed: Vec<DetectedAgent>,
    step: Step,
    agents: Vec<AgentKind>,
    projects: Vec<Project>,
    initial_folder: Option<PathBuf>,
    adding: bool,
    /// The agents whose projects were looked for, and how many were found.
    searched: Option<(Vec<AgentKind>, usize)>,
    searching: bool,
    /// The MCP servers found in the agents' own files, to choose from.
    mcp: Vec<Choice>,
    /// Looking for them, after the projects.
    looking: bool,
}

impl EventEmitter<SetupDone> for SetupView {}

impl SetupView {
    pub fn new(
        installed: Vec<DetectedAgent>,
        agents: Vec<AgentKind>,
        projects: Vec<PathBuf>,
        initial_folder: Option<PathBuf>,
    ) -> Self {
        let initial_folder = initial_folder.filter(|folder| !projects.contains(folder));
        let agents = agents.into_iter().filter(|kind| agents::supported(*kind)).collect();
        let projects = projects.into_iter().map(|path| Project { path, selected: true }).collect();
        Self {
            installed,
            step: Step::Agents,
            agents,
            projects,
            initial_folder,
            adding: false,
            searched: None,
            searching: false,
            mcp: Vec::new(),
            looking: false,
        }
    }

    /// Adds `paths` the user doesn't have yet, selected.
    fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let mut added = 0;
        for path in paths {
            if !self.projects.iter().any(|project| project.path == path) {
                self.projects.push(Project { path, selected: true });
                added += 1;
            }
        }
        added
    }

    fn show_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step = Step::Projects;
        if let Some(folder) = self.initial_folder.take() {
            self.check_folders(vec![folder], window, cx);
        }
        cx.notify();
        if self.searching || self.searched.as_ref().is_some_and(|(agents, _)| *agents == self.agents) {
            return;
        }
        self.searching = true;
        let agents = self.agents.clone();
        let found = cx.background_spawn({
            let agents = agents.clone();
            async move { projects::discover(&agents) }
        });
        cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |this, cx| {
                let count = found.len();
                this.add(found);
                this.searched = Some((agents, count));
                this.searching = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn selected_projects(&self) -> Vec<PathBuf> {
        self.projects.iter().filter(|project| project.selected).map(|project| project.path.clone()).collect()
    }

    /// After the projects: the MCP servers of the agents' files, if there are any.
    fn look_for_mcp(&mut self, cx: &mut Context<Self>) {
        if self.looking {
            return;
        }
        self.looking = true;
        cx.notify();
        let found = crate::mcp::candidates(self.selected_projects(), cx);
        cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |this, cx| {
                this.looking = false;
                this.mcp = mcp_import::choices(found);
                if this.mcp.is_empty() {
                    this.finish(false, cx);
                } else {
                    this.step = Step::Mcp;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Done: with the chosen MCP servers if `import`, else none.
    fn finish(&self, import: bool, cx: &mut Context<Self>) {
        let (mut mcp, mcp_shown) = mcp_import::chosen(&self.mcp);
        if !import {
            mcp.clear();
        }
        cx.emit(SetupDone { agents: self.agents.clone(), projects: self.selected_projects(), mcp, mcp_shown });
    }

    fn toggle_mcp(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(choice) = self.mcp.get_mut(index) {
            choice.chosen = !choice.chosen;
            cx.notify();
        }
    }

    fn toggle_agent(&mut self, kind: AgentKind, enabled: bool, cx: &mut Context<Self>) {
        self.agents.retain(|k| *k != kind);
        if enabled {
            self.agents.push(kind);
        }
        cx.notify();
    }

    fn add_projects(window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let _ = this.update_in(cx, |this, window, cx| this.check_folders(paths, window, cx));
        })
        .detach();
    }

    fn check_folders(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.adding = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let mut repos = Vec::new();
            for path in paths {
                let Ok(path) = path.canonicalize() else { continue };
                if path.is_dir() && super::repo_init::ensure_repo(path.clone(), cx).await.is_some() {
                    repos.push(path);
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.add(repos);
                this.adding = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn render_agents(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let list = v_flex().gap_2().children(self.installed.iter().enumerate().map(|(index, agent)| {
            let kind = agent.kind;
            let supported = agents::supported(kind);
            let enabled = self.agents.contains(&kind);
            // The whole card toggles the agent, not just its checkbox.
            h_flex()
                .id(("agent", index))
                .gap_3()
                .px_3()
                .py_2p5()
                .rounded_md()
                .border_1()
                .border_color(if enabled { theme.ring } else { theme.border })
                .when(supported, |this| {
                    this.cursor_pointer()
                        .hover(|style| style.bg(theme.muted))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_agent(kind, !enabled, cx)))
                })
                .child(Checkbox::new(SharedString::from(kind.name())).checked(enabled).disabled(!supported).on_click(
                    cx.listener(move |this, checked: &bool, _, cx| {
                        // Otherwise the card toggles it back.
                        cx.stop_propagation();
                        this.toggle_agent(kind, *checked, cx);
                    }),
                ))
                .child(
                    agent_icon(kind)
                        .size(IconSize::Lg.px())
                        .when(!supported, |logo| logo.text_color(theme.muted_foreground)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(kind.name()))
                        .child(div().text(Text::Sm, cx).truncate().text_color(theme.muted_foreground).child(
                            SharedString::from(
                                agent.version.clone().unwrap_or_else(|| agent.path.display().to_string()),
                            ),
                        )),
                )
                .when(!supported, |this| this.child(Tag::secondary().small().child("Coming soon")))
        }));

        let body = if self.installed.is_empty() {
            div()
                .text_color(theme.muted_foreground)
                .child("No coding agents found. Install Claude Code, then open Agent Hub again.")
                .into_any_element()
        } else {
            list.into_any_element()
        };

        step(
            "Choose your agents",
            "The coding agents installed on this computer. Agent Hub runs them with your own login and settings.",
            body,
            h_flex().justify_end().child(
                Button::new("next")
                    .label("Next")
                    .primary()
                    .disabled(self.agents.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.show_projects(window, cx))),
            ),
            cx,
        )
    }

    fn render_projects(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let list = v_flex().id("projects").max_h(px(360.)).overflow_y_scroll().gap_2().children(
            self.projects.iter().enumerate().map(|(index, project)| {
                let path = &project.path;
                let selected = project.selected;
                let name =
                    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                // The whole row toggles the project, not just its checkbox.
                h_flex()
                    .id(("project", index))
                    .flex_none()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if selected { theme.ring } else { theme.border })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.muted))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.projects[index].selected = !selected;
                        cx.notify();
                    }))
                    .child(Checkbox::new(("project-checkbox", index)).checked(selected).on_click(cx.listener(
                        move |this, checked: &bool, _, cx| {
                            // Otherwise the row toggles it back.
                            cx.stop_propagation();
                            this.projects[index].selected = *checked;
                            cx.notify();
                        },
                    )))
                    .child(icon(IconName::Folder, IconSize::Lg).text_color(theme.muted_foreground))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
                            .child(
                                div()
                                    .text(Text::Sm, cx)
                                    .truncate()
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(tilde(path))),
                            ),
                    )
            }),
        );

        let agents = self.agents.iter().map(|kind| kind.name()).collect::<Vec<_>>().join(" and ");
        let description = match &self.searched {
            _ if self.searching => format!("Looking in {agents}…"),
            Some((_, found @ 1..)) => format!("{found} found in {agents}."),
            _ => "The folders your agents work in.".to_owned(),
        };
        let description = h_flex()
            .gap_2()
            .when(self.searching, |this| {
                this.child(orb("search-orb", OrbState::Searching, OrbSize::Small).tint(theme.primary))
            })
            .child(SharedString::from(description));
        let selected = self.projects.iter().filter(|project| project.selected).count();

        step(
            "Your repos",
            description,
            v_flex().gap_3().when(!self.projects.is_empty(), |this| this.child(list)).child(
                h_flex().child(
                    Button::new("add")
                        .icon(icon(IconName::Plus, IconSize::Sm))
                        .label("Add repos…")
                        .outline()
                        .disabled(self.adding)
                        .on_click(cx.listener(|_, _, window, cx| Self::add_projects(window, cx))),
                ),
            ),
            h_flex()
                .justify_between()
                .child(Button::new("back").label("Back").ghost().on_click(cx.listener(|this, _, _, cx| {
                    this.step = Step::Agents;
                    cx.notify();
                })))
                .child(
                    Button::new("done")
                        .label("Next")
                        .primary()
                        .disabled(selected == 0 || self.adding)
                        .loading(self.looking)
                        .on_click(cx.listener(|this, _, _, cx| this.look_for_mcp(cx))),
                ),
            cx,
        )
    }

    fn render_mcp(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let rows = mcp_import::rows(&self.mcp, Self::toggle_mcp, cx);
        let list = v_flex()
            .id("mcp-servers")
            .max_h(px(320.))
            .overflow_y_scroll()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .children(
                rows.into_iter().map(|row| div().border_b_1().border_color(theme.border.opacity(0.5)).child(row)),
            );
        let count = self.mcp.iter().filter(|choice| choice.chosen).count();
        step(
            "MCP servers",
            "Found in Claude Code and Codex. Agent Hub gives its sessions only the servers in its own list: import the ones to keep.",
            v_flex().gap_3().child(list).child(mcp_import::connectors_note(cx)),
            h_flex()
                .gap_2()
                .child(Button::new("back").label("Back").ghost().on_click(cx.listener(|this, _, _, cx| {
                    this.step = Step::Projects;
                    cx.notify();
                })))
                .child(div().flex_1())
                .child(
                    Button::new("skip")
                        .label("Skip")
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| this.finish(false, cx))),
                )
                .child(
                    Button::new("import")
                        .label(if count > 0 { format!("Import {count}") } else { "Import".to_owned() })
                        .primary()
                        .disabled(count == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.finish(true, cx))),
                ),
            cx,
        )
    }
}

/// `path` with the home folder as `~`.
fn tilde(path: &std::path::Path) -> String {
    match std::env::home_dir().and_then(|home| path.strip_prefix(home).ok().map(std::path::Path::to_path_buf)) {
        Some(inside) if inside.as_os_str().is_empty() => "~".to_owned(),
        Some(inside) => format!("~{}{}", std::path::MAIN_SEPARATOR, inside.display()),
        None => path.display().to_string(),
    }
}

/// A step of setup: a heading and explanation, its content, and its buttons.
fn step(
    title: &'static str,
    description: impl IntoElement,
    content: impl IntoElement,
    buttons: impl IntoElement,
    cx: &Context<SetupView>,
) -> impl IntoElement {
    v_flex()
        .w_full()
        .max_w(px(560.))
        .mx_auto()
        .px_4()
        .gap_5()
        .child(
            v_flex()
                .gap_1()
                .child(div().text(Text::Xl, cx).font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_color(cx.theme().muted_foreground).child(description)),
        )
        .child(content)
        .child(buttons)
}

impl Render for SetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let number = match self.step {
            Step::Agents => 1,
            Step::Projects => 2,
            Step::Mcp => 3,
        };
        let title_bar = TitleBar::new().child(
            h_flex().w_full().h_full().px_3().justify_between().text(Text::Sm, cx).child(title_bar::brand(cx)).child(
                div().text_color(theme.muted_foreground).child(SharedString::from(format!("Step {number} of 3"))),
            ),
        );
        let body = match self.step {
            Step::Agents => self.render_agents(cx).into_any_element(),
            Step::Projects => self.render_projects(cx).into_any_element(),
            Step::Mcp => self.render_mcp(cx).into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(title_bar)
            .child(v_flex().flex_1().min_h_0().justify_center().child(body))
    }
}
