//! Agent Hub: a native desktop app that sits on top of the coding agents
//! installed on the machine, to chat with them and review their work.

mod agents;
mod bot_keys;
mod clock;
mod config;
mod connectors;
mod data;
mod integrations;
mod keyring;
mod logging;
mod mcp;
mod mcp_probe;
mod migrations;
mod processes;
mod quick_open;
mod repo_discovery;
mod reviews;
mod runner;
mod signals;
mod tasks;
// Check for Updates comes back with the new app's menu.
mod ui;
#[allow(dead_code)]
mod update;
mod usage;
mod voice;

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
    // `agent-hub call …` and `agent-hub notify …` are for a bot's scripts and shell: they call the
    // running app as the bot whose key the environment holds; no window.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "call" || arg == "notify") {
        let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
        let code = ar_tools::cli::run(&args, &mut std::io::stdout(), &mut std::io::stderr());
        return ExitCode::from(code);
    }
    // `agent-hub --mcp-gateway <servers>` is the one server a session gets in place of the
    // user's MCP servers, which are behind it (`ar_tools::gateway`); no window.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == ar_agents::mcp::GATEWAY_FLAG) {
        let servers = std::env::args_os().nth(2).map_or_default(|arg| arg.to_string_lossy().into_owned());
        return match ar_tools::gateway::serve(&servers, config::VERSION) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("agent-hub: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `agent-hub --mcp-env …` starts an MCP server for a session, with the values the
    // agent's configuration only names (see `ar_agents::mcp`); it becomes the server.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == ar_agents::mcp::LAUNCHER_FLAG) {
        let args: Vec<String> = std::env::args_os().skip(2).map(|arg| arg.to_string_lossy().into_owned()).collect();
        let err = match ar_agents::mcp::Launcher::parse(args) {
            Ok(launcher) => launcher.run().to_string(),
            Err(err) => err,
        };
        eprintln!("agent-hub: {err}");
        return ExitCode::FAILURE;
    }
    // `agent-hub [path]` opens the repo in `path`, or else the first of the user's repos.
    let repo = match std::env::args_os().nth(1).map(PathBuf::from) {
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
    // One app at a time: a second launch brings the running one to the front instead of
    // writing the same files.
    let _instance = match ar_store::instance::claim(&ar_store::settings::state_dir()) {
        Ok(ar_store::instance::Instance::First(lock)) => Some(lock),
        Ok(ar_store::instance::Instance::Running { pid }) => return hand_over(pid, repo),
        // Without a lock (no state folder, say) the app still runs.
        Err(err) => {
            eprintln!("agent-hub: can't check for another running Agent Hub: {err}");
            None
        }
    };
    let _log = logging::init(&ar_store::settings::state_dir());
    tracing::info!(version = config::VERSION, "Agent Hub started");
    for dir in moved {
        let (from, to) = (dir.from.display(), dir.to.display());
        match dir.result {
            Ok(()) => tracing::info!(%from, %to, "Moved the app's folder"),
            Err(err) => tracing::warn!(%from, %to, "Could not move the app's folder: {err}"),
        }
    }
    // The data first: if it can't be opened (a newer build wrote it), say so and stop,
    // rather than start over with nothing.
    if let Err(err) = data::open() {
        tracing::error!("Could not open the app's data: {err}");
        ui::run_data_error(&err);
        return ExitCode::FAILURE;
    }
    // The `agent-hub` bots' scripts find first on their PATH, running this binary: from where it is
    // now, which an AppImage changes at every start.
    match std::env::current_exe().and_then(|exe| ar_store::shim::write(&ar_store::shim::bin_dir(), &exe)) {
        Ok(shim) => tracing::info!(shim = %shim.display(), "Wrote the agent-hub shim"),
        Err(err) => tracing::warn!("Could not write the agent-hub shim: {err}"),
    }
    let detected = agents::with_settings_paths(ar_agents::detect(), &data::settings().settings());
    ui::run(detected, repo);
    ExitCode::SUCCESS
}

/// Asks the running app `pid` to come to the front (opening `repo`), for a second launch.
fn hand_over(pid: Option<u32>, repo: Option<PathBuf>) -> ExitCode {
    let Some(pid) = pid else {
        eprintln!("agent-hub: Agent Hub is already running");
        return ExitCode::FAILURE;
    };
    let request = ar_tools::ipc::Request::Activate { repo };
    match ar_tools::ipc::ask(&ar_tools::ipc::socket_path_of(pid), &request) {
        Ok(ar_tools::ipc::Response::Done) => {
            eprintln!("agent-hub: Agent Hub is already running; switched to it");
            ExitCode::SUCCESS
        }
        Ok(ar_tools::ipc::Response::Error { message }) => {
            eprintln!("agent-hub: Agent Hub is already running (process {pid}): {message}");
            ExitCode::FAILURE
        }
        Ok(_) | Err(_) => {
            eprintln!("agent-hub: Agent Hub is already running (process {pid}); switch to its window");
            ExitCode::FAILURE
        }
    }
}
