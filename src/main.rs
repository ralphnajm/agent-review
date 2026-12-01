//! Agent Review: a native desktop app that sits on top of the coding agents
//! installed on the machine, to chat with them and review their work.

mod agents;
mod clock;
mod config;
mod logging;
mod projects;
// Check for Updates comes back with the new app's menu.
mod ui;
#[allow(dead_code)]
mod update;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    // `agent-review --mcp-tools …` is the tool server the app gives each agent session; no window.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--mcp-tools") {
        let served = ar_tools::mcp::parse_args(std::env::args_os().skip(2))
            .and_then(|(workspace, host)| ar_tools::mcp::serve(workspace, host, config::VERSION));
        return match served {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("agent-review: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `agent-review [path]` opens the project in `path`, or else the first of the user's projects.
    let project = match std::env::args_os().nth(1).map(PathBuf::from) {
        None => None,
        Some(path) => match path.canonicalize() {
            Ok(path) if path.is_dir() => Some(path),
            _ => {
                eprintln!("agent-review: {} is not a folder", path.display());
                return ExitCode::FAILURE;
            }
        },
    };
    let _log = logging::init(&ar_store::settings::state_dir());
    tracing::info!(version = config::VERSION, "Agent Review started");
    ui::run(ar_agents::detect(), project);
    ExitCode::SUCCESS
}
