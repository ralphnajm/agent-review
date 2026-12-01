//! The app's window, built with GPUI and gpui-component.

mod assets;
mod automations;
mod beam;
mod board;
mod bot_panel;
mod bots;
mod chat;
mod empty;
pub(crate) mod files;
mod icons;
// Keeps the port's options (speed, pause) that nothing sets yet.
#[allow(dead_code)]
mod orb;
mod project_settings;
mod review;
mod setup;
mod sidebar;
mod sizes;
mod task_detail;
mod tasks;
mod theme;
mod title_bar;
pub(crate) mod workspace;

use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, IntoElement, KeyBinding, Render, Subscription, Window, WindowBounds,
    WindowOptions, actions, px, size,
};
use gpui_component::Root;

use ar_agents::supervisor;

use crate::agents;
use crate::config;
use ar_agents::DetectedAgent;
use ar_store::settings::{self, Settings, WindowGeometry};

actions!(
    agent_hub,
    [
        /// Shows the window full screen, or back.
        ToggleFullScreen,
        /// Starts a new thread in the open project.
        NewThread,
        /// Puts the cursor in the message box.
        FocusComposer,
        /// Opens the next thread of the project, as the sidebar lists them.
        NextThread,
        /// Opens the thread before.
        PreviousThread,
        /// Opens the project's first to ninth thread.
        OpenThread1,
        OpenThread2,
        OpenThread3,
        OpenThread4,
        OpenThread5,
        OpenThread6,
        OpenThread7,
        OpenThread8,
        OpenThread9,
        /// Stops the turn the agent is working on.
        StopTurn,
        /// Shows the keyboard shortcuts.
        ShowShortcuts
    ]
);

/// `key` with the platform's command modifier: ⌘ on macOS, Ctrl elsewhere.
/// (gpui's `secondary-` needs the system at run time, which `KeyBinding::new` doesn't take.)
macro_rules! secondary {
    ($key:literal) => {
        if cfg!(target_os = "macos") { concat!("cmd-", $key) } else { concat!("ctrl-", $key) }
    };
}

/// The app's shortcuts, as the shortcuts dialog lists them: what each does, and its keys.
pub const SHORTCUTS: [(&str, &str); 9] = [
    ("New thread", secondary!("n")),
    ("Focus the message box", secondary!("l")),
    ("Earlier messages", "up"),
    ("Next thread", "ctrl-tab"),
    ("Previous thread", "ctrl-shift-tab"),
    ("First to ninth thread", secondary!("1")),
    ("Stop the agent", "escape"),
    ("Full screen", "f11"),
    ("Shortcuts", secondary!("/")),
];

/// The app's key bindings.
fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("f11", ToggleFullScreen, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new(secondary!("n"), NewThread, None),
        KeyBinding::new(secondary!("l"), FocusComposer, None),
        KeyBinding::new("ctrl-tab", NextThread, None),
        KeyBinding::new("ctrl-shift-tab", PreviousThread, None),
        KeyBinding::new(secondary!("1"), OpenThread1, None),
        KeyBinding::new(secondary!("2"), OpenThread2, None),
        KeyBinding::new(secondary!("3"), OpenThread3, None),
        KeyBinding::new(secondary!("4"), OpenThread4, None),
        KeyBinding::new(secondary!("5"), OpenThread5, None),
        KeyBinding::new(secondary!("6"), OpenThread6, None),
        KeyBinding::new(secondary!("7"), OpenThread7, None),
        KeyBinding::new(secondary!("8"), OpenThread8, None),
        KeyBinding::new(secondary!("9"), OpenThread9, None),
        KeyBinding::new("escape", StopTurn, None),
        KeyBinding::new(secondary!("/"), ShowShortcuts, None),
    ]
}

/// `project` is the folder the app was opened on, if any.
pub fn run(agents: Vec<DetectedAgent>, project: Option<PathBuf>) {
    gpui_platform::application().with_assets(assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx);
        theme::init(Settings::load().theme, settings::themes_dir(), cx);
        // Stop the agents an earlier run left behind, record ours, and end them when the app quits.
        let record = settings::state_dir().join("agents.json");
        let reaped = supervisor::reap_orphans(&record);
        if !reaped.is_empty() {
            let agents = if reaped.len() == 1 { "agent" } else { "agents" };
            tracing::warn!("Stopped {} {agents} an earlier run left running", reaped.len());
        }
        supervisor::record_in(record);
        cx.on_app_quit(|_| {
            supervisor::shutdown_all(std::time::Duration::from_secs(2));
            async {}
        })
        .detach();
        cx.bind_keys(key_bindings());
        cx.on_action(|_: &ToggleFullScreen, cx| {
            if let Some(window) = cx.active_window() {
                let _ = window.update(cx, |_, window, _| window.toggle_fullscreen());
            }
        });
        // The window opens maximized, unless the user last left it smaller.
        let geometry = Settings::load().main_window;
        let restore = geometry.map_or_else(
            || size(px(1280.), px(820.)),
            |geometry| {
                let side = |value: i32, least: u16| f32::from(u16::try_from(value).unwrap_or(least).max(least));
                size(px(side(geometry.width, 640)), px(side(geometry.height, 480)))
            },
        );
        let restore = Bounds::centered(None, restore, cx);
        let bounds = match geometry {
            Some(geometry) if !geometry.maximized => WindowBounds::Windowed(restore),
            _ => WindowBounds::Maximized(restore),
        };
        let options = WindowOptions {
            window_bounds: Some(bounds),
            app_id: Some(config::APP_ID.to_owned()),
            ..title_bar::window_options()
        };
        let opened = cx.open_window(options, |window, cx| {
            window.set_window_title(config::APP_NAME);
            let main = cx.new(|cx| MainView::new(agents, project, window, cx));
            cx.new(|cx| Root::new(main, window, cx))
        });
        if let Err(err) = opened {
            tracing::error!("Could not open a window: {err:#}");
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
    /// The window's size and state as last saved.
    geometry: Option<WindowGeometry>,
    _bounds: Subscription,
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
        // Remember the window's size and whether it's maximized or full screen.
        let bounds = cx.observe_window_bounds(window, |this, window, _| this.save_geometry(window));
        let geometry = settings.main_window;
        Self { installed, project, settings, screen, geometry, _bounds: bounds }
    }

    fn save_geometry(&mut self, window: &Window) {
        let bounds = window.window_bounds();
        let restore = bounds.get_bounds().size;
        #[allow(clippy::cast_possible_truncation)]
        let geometry = WindowGeometry {
            width: f32::from(restore.width).round() as i32,
            height: f32::from(restore.height).round() as i32,
            maximized: !matches!(bounds, WindowBounds::Windowed(_)),
        };
        if self.geometry == Some(geometry) {
            return;
        }
        self.geometry = Some(geometry);
        if let Err(err) = Settings::update(|settings| settings.main_window = Some(geometry)) {
            tracing::error!("Could not save the window's size: {err}");
        }
    }

    fn finish_setup(&mut self, done: setup::SetupDone, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.setup_done = true;
        self.settings.agents = done.agents;
        self.settings.projects.clear();
        for project in done.projects {
            self.settings.add_project(project);
        }
        let (agents, projects) = (self.settings.agents.clone(), self.settings.projects.clone());
        let saved = Settings::update(|settings| {
            settings.setup_done = true;
            settings.agents = agents;
            settings.projects = projects;
        });
        if let Err(err) = saved {
            tracing::error!("Could not save the settings: {err}");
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
            .filter(|agent| agents::supported(agent.kind) && settings.agents.contains(&agent.kind))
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

/// The UI's source files, in `src/ui` and its folders, for tests that read them.
#[cfg(test)]
fn sources() -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/ui")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    /// A key binding the platform can't read stops the app at start.
    #[test]
    fn every_key_binding_and_shortcut_reads() {
        assert!(super::key_bindings().len() >= super::SHORTCUTS.len());
        for (what, keys) in super::SHORTCUTS {
            assert!(gpui::Keystroke::parse(keys).is_ok(), "{what}: {keys}");
        }
    }
}
