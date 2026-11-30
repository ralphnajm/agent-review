//! Agent Review: a native desktop app that sits on top of the coding agents
//! installed on the machine, to chat with them and review their work.

mod config;
mod core;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    // `agent-review [path]` works in `path`, or else in the current directory.
    let cwd = std::env::args_os().nth(1).map_or_else(|| std::env::current_dir().unwrap_or_default(), PathBuf::from);
    let cwd = match cwd.canonicalize() {
        Ok(cwd) if cwd.is_dir() => cwd,
        _ => {
            eprintln!("agent-review: {} is not a folder", cwd.display());
            return ExitCode::FAILURE;
        }
    };
    ui::run(core::agent::detect(), cwd);
    ExitCode::SUCCESS
}
