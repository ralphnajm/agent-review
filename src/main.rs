//! Agent Hub: a native desktop app that sits on top of the coding agents
//! installed on the machine, to chat with them and review their work.

mod agents;
mod clock;
mod config;
mod connectors;
mod data;
mod logging;
mod projects;
mod reviews;
mod runner;
mod signals;
// Check for Updates comes back with the new app's menu.
mod ui;
#[allow(dead_code)]
mod update;
mod usage;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    // `agent-hub --mcp-tools …` is the tool server the app gives each agent session; no window.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--mcp-tools") {
        let served = ar_tools::mcp::parse_args(std::env::args_os().skip(2))
            .and_then(|(workspace, role, host)| ar_tools::mcp::serve(workspace, role, host, config::VERSION));
        return match served {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("agent-hub: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `agent-hub [path]` opens the project in `path`, or else the first of the user's projects.
    let project = match std::env::args_os().nth(1).map(PathBuf::from) {
        None => None,
        Some(path) => match path.canonicalize() {
            Ok(path) if path.is_dir() => Some(path),
            _ => {
                eprintln!("agent-hub: {} is not a folder", path.display());
                return ExitCode::FAILURE;
            }
        },
    };
    // Before anything reads the folders, which were named after Agent Review before.
    let moved = ar_store::settings::move_old_dirs();
    let _log = logging::init(&ar_store::settings::state_dir());
    tracing::info!(version = config::VERSION, "Agent Hub started");
    for dir in moved {
        let (from, to) = (dir.from.display(), dir.to.display());
        match dir.result {
            Ok(()) => tracing::info!(%from, %to, "Moved the app's folder"),
            Err(err) => tracing::warn!(%from, %to, "Could not move the app's folder: {err}"),
        }
    }
    let detected = agents::with_settings_paths(ar_agents::detect(), &ar_store::settings::Settings::load());
    ui::run(detected, project);
    ExitCode::SUCCESS
}
