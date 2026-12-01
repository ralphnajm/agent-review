//! The app's window, built with GPUI and gpui-component.

mod assets;
mod beam;
mod chat;
mod files;
// Keeps the port's options (speed, pause) that nothing sets yet.
#[allow(dead_code)]
mod orb;
mod setup;
mod sidebar;
mod sizes;
mod theme;
mod workspace;

use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, IntoElement, Render, Subscription, Window, WindowBounds,
    WindowOptions, px, size,
};
use gpui_component::{Root, TitleBar};

use crate::config;
use crate::core::agent::DetectedAgent;
use crate::core::store::{self, Settings};

/// `project` is the folder the app was opened on, if any.
pub fn run(agents: Vec<DetectedAgent>, project: Option<PathBuf>) {
    gpui_platform::application().with_assets(assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx);
        theme::init(Settings::load().theme, store::themes_dir(), cx);
        let bounds = Bounds::centered(None, size(px(1100.), px(800.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            app_id: Some(config::APP_ID.to_owned()),
            ..TitleBar::window_options()
        };
        let opened = cx.open_window(options, |window, cx| {
            window.set_window_title(config::APP_NAME);
            let main = cx.new(|cx| MainView::new(agents, project, window, cx));
            cx.new(|cx| Root::new(main, window, cx))
        });
        if let Err(err) = opened {
            eprintln!("agent-review: could not open a window: {err:#}");
            cx.quit();
        }
        cx.activate(true);
    });
}

enum Screen {
    Setup { view: Entity<setup::SetupView>, _subscription: Subscription },
    Workspace(Entity<workspace::WorkspaceView>),
}

/// Setup until the user has chosen their agents and projects, then the chat.
struct MainView {
    installed: Vec<DetectedAgent>,
    project: Option<PathBuf>,
    settings: Settings,
    screen: Screen,
}

impl MainView {
    fn new(
        installed: Vec<DetectedAgent>,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Settings::load();
        let set_up = settings.setup_done && !settings.agents.is_empty() && !settings.projects.is_empty();
        let screen = if set_up {
            Screen::Workspace(Self::workspace(&installed, settings.clone(), project.clone(), window, cx))
        } else {
            let mut projects = settings.projects.clone();
            if let Some(project) = &project
                && !projects.contains(project)
            {
                projects.push(project.clone());
            }
            let view = cx.new(|_| setup::SetupView::new(installed.clone(), settings.agents.clone(), projects));
            let subscription = cx.subscribe_in(&view, window, |this, _, done: &setup::SetupDone, window, cx| {
                this.finish_setup(done.clone(), window, cx);
            });
            Screen::Setup { view, _subscription: subscription }
        };
        Self { installed, project, settings, screen }
    }

    fn finish_setup(&mut self, done: setup::SetupDone, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.setup_done = true;
        self.settings.agents = done.agents;
        self.settings.projects.clear();
        for project in done.projects {
            self.settings.add_project(project);
        }
        if let Err(err) = self.settings.save() {
            eprintln!("agent-review: could not save the settings: {err}");
        }
        let workspace = Self::workspace(&self.installed, self.settings.clone(), self.project.clone(), window, cx);
        self.screen = Screen::Workspace(workspace);
        cx.notify();
    }

    /// The projects and their threads, with the agents the user enabled.
    fn workspace(
        installed: &[DetectedAgent],
        settings: Settings,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<workspace::WorkspaceView> {
        let agents = installed
            .iter()
            .filter(|agent| agent.kind.supported() && settings.agents.contains(&agent.kind))
            .cloned()
            .collect();
        cx.new(|cx| workspace::WorkspaceView::new(agents, settings, project, window, cx))
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match &self.screen {
            Screen::Setup { view, .. } => view.clone().into_any_element(),
            Screen::Workspace(view) => view.clone().into_any_element(),
        }
    }
}
