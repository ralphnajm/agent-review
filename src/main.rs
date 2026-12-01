//! Agent Review: a native desktop app that sits on top of the coding agents
//! installed on the machine, to chat with them and review their work.

mod config;
mod core;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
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
    ui::run(core::agent::detect(), project);
    ExitCode::SUCCESS
}
