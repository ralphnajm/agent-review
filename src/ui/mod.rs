//! The app's window, built with GPUI and gpui-component.

mod assets;
mod attachments;
mod automations;
pub(crate) mod avatar;
mod board;
mod bot_delete;
mod bot_routing;
mod bot_settings;
mod bots;
mod chat;
mod continue_with;
mod conversation_history;
mod conversations;
mod copy_button;
mod data_error;
mod diff_view;
pub mod doc_editor;
mod documents;
mod empty;
pub(crate) mod files;
mod filter;
mod host_mark;
mod hover_card;
mod icons;
mod keep_place;
mod lightbox;
mod marks;
mod new_task;
// Keeps the port's options (speed, pause) that nothing sets yet.
mod app_tools;
mod github_sync;
mod linear_sync;
mod mcp_import;
mod mcp_servers;
mod mentions;
mod notifications;
#[allow(dead_code)]
mod orb;
mod places;
mod planner;
mod process_tools;
pub(crate) mod processes;
mod projects_page;
mod quick_open;
mod repo_diff;
mod repo_history;
mod repo_init;
mod repo_settings;
mod repo_tabs;
mod repos;
mod requests;
mod resize_handle;
mod review;
mod review_row;
mod reviews_page;
mod running_tasks;
pub(crate) mod settings;
mod setup;
mod sidebar;
mod sizes;
mod software_updates;
mod status_bar;
mod syntax;
mod task_detail;
mod task_files;
mod task_filters;
mod task_picker;
mod task_plan;
mod tasks;
mod terminal;
mod theme;
mod thread_links;
mod title_bar;
mod upcoming;
mod usage_resets;
pub(crate) mod workspace;
mod worktrees;

use std::path::PathBuf;

use gpui::{
    Action, App, AppContext as _, Bounds, Context, Entity, IntoElement, KeyBinding, Render, Subscription, Window,
    WindowBounds, WindowOptions, actions, point, px, size,
};
use gpui_component::{Root, WindowExt as _};

use ar_agents::supervisor;

use crate::config;
use ar_agents::DetectedAgent;
use ar_store::settings::{self as store, Settings, WindowGeometry, schema};

actions!(
    agent_hub,
    [
        /// Shows or hides the section sidebar.
        ToggleSidebar,
        /// Starts a new thread in the open repo.
        NewThread,
        /// Puts the cursor in the message box.
        FocusComposer,
        /// Opens the next thread of the repo, as the sidebar lists them.
        NextThread,
        /// Opens the thread before.
        PreviousThread,
        /// Opens the next review waiting on the user.
        NextReview,
        /// Opens the search for files, tickets, documents, reviews and conversations.
        QuickOpen,
        /// Selects the next result of the search.
        QuickOpenNext,
        /// Selects the result before.
        QuickOpenPrevious,
        /// Opens the repo's first to ninth thread.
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
        /// Records the message while the keys are held; a quick press starts and stops.
        VoiceInput,
        DismissFind,
        /// Skips the agent's questions, from their questionnaire.
        SkipQuestions,
        /// Answers the review on the review screen, as its button says.
        AnswerReview,
        /// Shows the keyboard shortcuts.
        ShowShortcuts,
        /// Opens the Settings section.
        OpenSettings,
        /// Shows the terminals (opening one where the user is) or hides them.
        ToggleTerminal
    ]
);

/// The action of the shortcut `id` (see [`schema::shortcuts`]).
fn shortcut_action(id: &str) -> Option<Box<dyn Action>> {
    Some(match id {
        "new_thread" => Box::new(NewThread),
        "focus_composer" => Box::new(FocusComposer),
        "next_thread" => Box::new(NextThread),
        "previous_thread" => Box::new(PreviousThread),
        "next_review" => Box::new(NextReview),
        "quick_open" => Box::new(QuickOpen),
        "stop_turn" => Box::new(StopTurn),
        "voice_input" => Box::new(VoiceInput),
        "show_shortcuts" => Box::new(ShowShortcuts),
        "open_settings" => Box::new(OpenSettings),
        "toggle_sidebar" => Box::new(ToggleSidebar),
        "toggle_terminal" => Box::new(ToggleTerminal),
        _ => return None,
    })
}

/// The app's shortcuts as the user has them: id, what each does, and its
/// keys (none when another took them). No two share keys.
pub fn shortcuts(cx: &App) -> Vec<(&'static str, &'static str, Option<String>)> {
    let changed = settings::store().read(|settings| settings.shortcuts.clone());
    // Keys the platform can't read are left out, so their shortcuts keep their defaults.
    let readable = changed.into_iter().filter(|(_, keys)| keys_read(keys, cx)).collect();
    schema::effective_shortcuts(&readable)
}

/// Whether the platform reads `keys`, one keystroke or several.
pub fn keys_read(keys: &str, cx: &App) -> bool {
    KeyBinding::load(keys, Box::new(NewThread), None, false, None, cx).is_ok()
}

/// The app's key bindings, with the keys the user chose.
fn key_bindings(cx: &App) -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    // A terminal with the keys takes those a program in it reads (Ctrl+L, Escape…) from the app's shortcuts.
    let mut terminal_keys = Vec::new();
    let terminal = gpui::KeyBindingContextPredicate::parse("Terminal").ok().map(std::rc::Rc::new);
    for (id, _, keys) in shortcuts(cx) {
        let (Some(action), Some(keys)) = (shortcut_action(id), keys) else { continue };
        match KeyBinding::load(&keys, action, None, false, None, cx) {
            Ok(binding) => bindings.push(binding),
            Err(err) => tracing::warn!("Can't read the keys {keys} for {id}: {err}"),
        }
        if id != "toggle_terminal"
            && terminal_input(&keys)
            && let Ok(binding) = KeyBinding::load(&keys, Box::new(gpui::NoAction), terminal.clone(), false, None, cx)
        {
            terminal_keys.push(binding);
        }
    }
    let threads: [Box<dyn Action>; 9] = [
        Box::new(OpenThread1),
        Box::new(OpenThread2),
        Box::new(OpenThread3),
        Box::new(OpenThread4),
        Box::new(OpenThread5),
        Box::new(OpenThread6),
        Box::new(OpenThread7),
        Box::new(OpenThread8),
        Box::new(OpenThread9),
    ];
    for (number, action) in (1..).zip(threads) {
        bindings.extend(KeyBinding::load(&schema::secondary(&number.to_string()), action, None, false, None, cx).ok());
    }
    bindings.push(KeyBinding::new("escape", DismissFind, Some("ChatFind")));
    // In the search, Ctrl+N and Ctrl+P move through the results (before the app's own Ctrl+N and Ctrl+P).
    bindings.push(KeyBinding::new("ctrl-n", QuickOpenNext, Some("QuickOpen")));
    bindings.push(KeyBinding::new("ctrl-p", QuickOpenPrevious, Some("QuickOpen")));
    // Escape skips the questions while their questionnaire has the keys, rather than stopping the turn.
    bindings.push(KeyBinding::new("escape", SkipQuestions, Some("Questionnaire")));
    // On the review screen, but for its text boxes, which take Ctrl+Enter themselves.
    let answer = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    bindings.push(KeyBinding::new(answer, AnswerReview, Some("ReviewScreen")));
    // Last, to outrank the app's own bindings of the same keys.
    bindings.extend(terminal_keys);
    bindings
}

/// Whether `keys` start with a keystroke a program in a terminal reads:
/// Escape, Ctrl with a key (but Ctrl+Tab and Ctrl+Shift, the app's), Alt
/// with one. ⌘ is always the app's.
fn terminal_input(keys: &str) -> bool {
    let Some(first) = keys.split_whitespace().next() else { return false };
    let parts: Vec<&str> = first.split('-').collect();
    let Some((key, modifiers)) = parts.split_last() else { return false };
    let has = |modifier: &str| modifiers.contains(&modifier);
    if has("cmd") || has("super") || has("win") || has("platform") || has("fn") {
        return false;
    }
    match (has("ctrl"), has("alt"), has("shift")) {
        _ if modifiers.is_empty() => *key == "escape",
        (true, _, false) => *key != "tab",
        (false, true, _) => true,
        _ => false,
    }
}

/// Binds the app's keys (again, after the user changed a shortcut), keeping
/// the bindings of gpui-component's widgets. The app's go first: bindings
/// without a context count as the deepest, and of equal ones the later wins,
/// so a widget's own keys (Escape closing a menu, keys in a text box) win
/// where it has focus, and the app's work everywhere else.
pub fn apply_key_bindings(cx: &mut App) {
    let others: Vec<KeyBinding> = cx
        .key_bindings()
        .borrow()
        .bindings()
        .filter(|binding| !binding.action().name().starts_with("agent_hub::"))
        .cloned()
        .collect();
    let ours = key_bindings(cx);
    cx.clear_key_bindings();
    cx.bind_keys(ours);
    cx.bind_keys(others);
}

pub use data_error::run_data_error;

/// `repo` is the folder the app was opened on, if any.
pub fn run(agents: Vec<DetectedAgent>, repo: Option<PathBuf>) {
    gpui_platform::application().with_assets(assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx);
        settings::init(cx);
        places::init(cx);
        // What other processes write (the tools agents call) reaches the views too.
        crate::data::follow_other_processes(cx);
        theme::init(store::themes_dir(), cx);
        syntax::init(cx);
        doc_editor::init(cx);
        // The MCP servers' values, before a thread resumes; the agents' own servers come in the first time.
        crate::mcp::init(cx);
        // Stop the agents an earlier run left behind, record ours, and end them when the app quits.
        let record = store::state_dir().join("agents.json");
        let reaped = supervisor::reap_orphans(&record);
        if !reaped.is_empty() {
            let agents = if reaped.len() == 1 { "agent" } else { "agents" };
            tracing::warn!("Stopped {} {agents} an earlier run left running", reaped.len());
        }
        supervisor::record_in(record);
        cx.on_app_quit(|cx| {
            // What's typed in a document and not yet saved.
            documents::flush_all(cx);
            crate::data::recover_running(crate::data::database());
            crate::processes::quit(crate::data::database());
            terminal::quit();
            supervisor::shutdown_all(crate::runner::SHUTDOWN_GRACE);
            if let Err(err) = places::store().flush() {
                tracing::error!("Could not save where the app was left: {err}");
            }
            async {}
        })
        .detach();
        // Logging out, shutting down or `kill` quits the same way, ending the agents with the app.
        crate::signals::quit_on_signals(cx);
        apply_key_bindings(cx);
        // The window opens maximized, unless the user last left it smaller.
        let geometry = settings::store().settings().main_window;
        let restore = geometry.map_or_else(
            || size(px(1280.), px(820.)),
            |geometry| {
                let side = |value: i32, least: u16| f32::from(u16::try_from(value).unwrap_or(least).max(least));
                size(px(side(geometry.width, 640)), px(side(geometry.height, 480)))
            },
        );
        // Where the window was, on screens that let apps place windows; centered otherwise.
        let saved = places::store().read(|state| state.window).map(|at| {
            let coordinate = |value: i32| px(f32::from(i16::try_from(value).unwrap_or(0)));
            point(coordinate(at.x), coordinate(at.y))
        });
        // Only where a screen still is: one unplugged since would hide the window.
        let restore = match saved.filter(|at| cx.displays().iter().any(|display| display.bounds().contains(at))) {
            Some(at) => Bounds::new(at, restore),
            None => Bounds::centered(None, restore, cx),
        };
        let bounds = match geometry {
            Some(geometry) if !geometry.maximized => WindowBounds::Windowed(restore),
            _ => WindowBounds::Maximized(restore),
        };
        let options = WindowOptions {
            window_bounds: Some(bounds),
            window_min_size: Some(size(resize_handle::WINDOW_MIN, px(480.))),
            app_id: Some(config::APP_ID.to_owned()),
            ..title_bar::window_options()
        };
        let opened = cx.open_window(options, |window, cx| {
            window.set_window_title(config::APP_NAME);
            let main = cx.new(|cx| MainView::new(agents, repo, window, cx));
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
    Setup {
        view: Entity<setup::SetupView>,
        _subscription: Subscription,
    },
    Workspace(Entity<workspace::WorkspaceView>),
    /// A test hook: the window shows a document editor alone (see `doc_editor::TestScreen`).
    #[cfg(debug_assertions)]
    DocEditorTest(Entity<doc_editor::TestScreen>),
}

/// Setup until the user has chosen their agents and repos, then the chat.
struct MainView {
    installed: Vec<DetectedAgent>,
    repo: Option<PathBuf>,
    settings: Settings,
    screen: Screen,
    /// The window's size and state as last saved.
    geometry: Option<WindowGeometry>,
    _bounds: Subscription,
    _appearance: Subscription,
    _activation: Subscription,
}

impl MainView {
    fn new(installed: Vec<DetectedAgent>, repo: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = settings::store().settings();
        let set_up = settings.setup_done && !settings.agents.is_empty() && !settings.repos.is_empty();
        let screen = if let Some(test) = Self::test_screen(window, cx) {
            test
        } else if set_up {
            Screen::Workspace(Self::workspace(&installed, settings.clone(), repo.clone(), window, cx))
        } else {
            let view = cx.new(|_| {
                setup::SetupView::new(installed.clone(), settings.agents.clone(), settings.repos.clone(), repo.clone())
            });
            let subscription = cx.subscribe_in(&view, window, |this, _, done: &setup::SetupDone, window, cx| {
                this.finish_setup(done.clone(), window, cx);
            });
            Screen::Setup { view, _subscription: subscription }
        };
        // Remember the window's size and whether it's maximized or full screen.
        let bounds = cx.observe_window_bounds(window, |this, window, _| this.save_geometry(window));
        // The System theme follows the system's light or dark.
        let appearance = cx.observe_window_appearance(window, |_, _, cx| theme::apply(cx));
        let geometry = settings.main_window;
        Self::report_newer_files(window, cx);
        let mut away: Option<std::time::Instant> = None;
        let activation = cx.observe_window_activation(window, move |_, window, cx| {
            if window.is_window_active() {
                if away.take().is_some_and(|at| at.elapsed() >= std::time::Duration::from_mins(5)) {
                    crate::data::apply(
                        ar_data::Actor::App,
                        ar_tasks::ConnectionAction::Refresh { host: ar_tasks::Host::Github },
                        cx,
                    );
                }
            } else {
                away = Some(std::time::Instant::now());
            }
        });
        Self {
            installed,
            repo,
            settings,
            screen,
            geometry,
            _bounds: bounds,
            _appearance: appearance,
            _activation: activation,
        }
    }

    /// A test hook (debug builds): the window on one component alone, as `AR_TEST_DOC_EDITOR` says.
    #[cfg(debug_assertions)]
    fn test_screen(window: &mut Window, cx: &mut Context<Self>) -> Option<Screen> {
        doc_editor::TestScreen::requested(window, cx).map(Screen::DocEditorTest)
    }

    #[cfg(not(debug_assertions))]
    fn test_screen(_window: &mut Window, _cx: &mut Context<Self>) -> Option<Screen> {
        None
    }

    /// Tells the user about files a newer version of the app wrote, which this one keeps
    /// read-only, as they're found (some are read only once their thread or task opens).
    fn report_newer_files(window: &mut Window, cx: &mut Context<Self>) {
        struct NewerFiles;
        cx.spawn_in(window, async move |_, cx| {
            let mut shown = 0;
            loop {
                let newer = ar_store::durable::newer_files();
                if newer.len() > shown {
                    shown = newer.len();
                    let note = gpui_component::notification::Notification::error(newer_files_message(&newer))
                        .title("Files from a newer Agent Hub")
                        .id::<NewerFiles>()
                        .autohide(false);
                    if cx.update(|window, cx| window.push_notification(note, cx)).is_err() {
                        return;
                    }
                }
                cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
            }
        })
        .detach();
    }

    fn save_geometry(&mut self, window: &Window) {
        let bounds = window.window_bounds();
        let origin = bounds.get_bounds().origin;
        #[allow(clippy::cast_possible_truncation)]
        let position = ar_store::ui_state::Position {
            x: f32::from(origin.x).round() as i32,
            y: f32::from(origin.y).round() as i32,
        };
        places::store().update(|state| state.window = Some(position));
        let restore = bounds.get_bounds().size;
        #[allow(clippy::cast_possible_truncation)]
        let geometry = WindowGeometry {
            width: f32::from(restore.width).round() as i32,
            height: f32::from(restore.height).round() as i32,
            maximized: window.is_maximized() || window.is_fullscreen(),
        };
        if self.geometry == Some(geometry) {
            return;
        }
        self.geometry = Some(geometry);
        if let Err(err) = settings::store().try_update(|settings| settings.main_window = Some(geometry)) {
            tracing::error!("Could not save the window's size: {err}");
        }
    }

    fn finish_setup(&mut self, done: setup::SetupDone, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.setup_done = true;
        self.settings.agents = done.agents;
        self.settings.repos.clear();
        for repo in done.repos {
            self.settings.add_repo(repo);
        }
        let (agents, repos) = (self.settings.agents.clone(), self.settings.repos.clone());
        let saved = settings::store().try_update(|settings| {
            settings.setup_done = true;
            settings.agents = agents;
            settings.repos = repos;
        });
        if let Err(err) = saved {
            tracing::error!("Could not save the settings: {err}");
        }
        // The MCP servers chosen in setup; the others shown aren't offered again.
        if !done.mcp_shown.is_empty() {
            crate::mcp::import_chosen(&done.mcp, &done.mcp_shown, &self.settings.repos, cx);
        }
        let repo = self.repo.clone().filter(|path| self.settings.repos.contains(path));
        let workspace = Self::workspace(&self.installed, self.settings.clone(), repo, window, cx);
        self.screen = Screen::Workspace(workspace);
        cx.notify();
    }

    /// The repos and their threads, with the agents the user enabled.
    fn workspace(
        installed: &[DetectedAgent],
        settings: Settings,
        repo: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<workspace::WorkspaceView> {
        let installed = installed.to_vec();
        cx.new(|cx| workspace::WorkspaceView::new(installed, settings, repo, window, cx))
    }
}

/// What the notification about files from a newer version says.
fn newer_files_message(newer: &[(PathBuf, u64)]) -> String {
    const SHOWN: usize = 3;
    let home = std::env::home_dir();
    let short = |path: &PathBuf| match home.as_deref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };
    let mut names: Vec<String> = newer.iter().take(SHOWN).map(|(path, _)| short(path)).collect();
    if newer.len() > SHOWN {
        names.push(format!("and {} more", newer.len() - SHOWN));
    }
    format!(
        "A newer version of Agent Hub wrote {}. This version reads them but doesn't save changes to them; \
         open them with the newer version.",
        names.join(", ")
    )
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match &self.screen {
            Screen::Setup { view, .. } => view.clone().into_any_element(),
            Screen::Workspace(view) => view.clone().into_any_element(),
            #[cfg(debug_assertions)]
            Screen::DocEditorTest(view) => view.clone().into_any_element(),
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
    /// A shortcut's keys the platform can't read would stop the app at start.
    #[test]
    fn every_default_shortcut_reads() {
        for (id, what, keys) in super::schema::shortcuts() {
            for stroke in keys.split_whitespace() {
                assert!(gpui::Keystroke::parse_with_os(stroke, gpui::OperatingSystem::Linux).is_ok(), "{what}: {keys}");
            }
            assert!(id.starts_with("fixed.") || super::shortcut_action(id).is_some(), "{id} has no action");
        }
    }
}
