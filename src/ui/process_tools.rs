//! The process tools (`ar_tools::processes`), carried out for the agent or
//! bot of a thread: starting a process is an action written first, which the
//! `processes` connector carries out (`crate::processes`); listing and
//! reading logs read the data layer and the log files.

use std::path::Path;

use gpui::Context;

use ar_data::{Actor, Entity as _};
use ar_store::processes::{self, Process, ProcessAction};
use ar_tasks::Role;
use ar_tools::processes::{self as tools, Call};

use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::data;

impl WorkspaceView {
    /// Carries out the process tool `tool` called by the agent of `thread`
    /// (acting as `role`), which works in `folder`.
    pub(crate) fn process_tool(
        thread: &str,
        folder: &Path,
        role: &Role,
        tool: &str,
        arguments: &serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let call = tools::parse(tool, arguments).map_err(|err| format!("{err:#}"))?;
        let actor = match role {
            Role::Bot { id } => Actor::Bot { id: id.clone() },
            _ => Actor::Agent { thread: thread.to_owned() },
        };
        let hub = data::hub(cx);
        let refused = |err: ar_data::Error| err.to_string();
        match call {
            Call::Start { command, folder: asked, name, env } => {
                let folder = tools::folder_of(asked.as_deref(), folder).map_err(|err| format!("{err:#}"))?;
                let action = ProcessAction::Start { thread: thread.to_owned(), command, folder, name, env };
                let applied = hub.apply(&actor, &action).map_err(refused)?;
                let id = applied
                    .changes
                    .changes
                    .iter()
                    .find(|change| change.kind == Process::KIND)
                    .map(|change| change.id.clone())
                    .ok_or("The process wasn't made")?;
                let process = hub.read(|read| processes::get(read, &id)).map_err(refused)?.ok_or("It's gone")?;
                Ok(tools::started(&process))
            }
            Call::List { all } => {
                let listed =
                    hub.read(|read| if all { processes::all(read) } else { processes::of_thread(read, thread) });
                Ok(tools::list(&listed.map_err(refused)?, now(), all))
            }
            Call::Logs { id, lines, cursor } => {
                let process = hub
                    .read(|read| processes::get(read, &id))
                    .map_err(refused)?
                    .ok_or_else(|| format!("There's no process {id}"))?;
                let log = processes::log_file(&id);
                let read = match cursor {
                    Some(cursor) => ar_pty::log::since(&log, cursor),
                    None => ar_pty::log::tail(&log, lines),
                }
                .map_err(|err| format!("Couldn't read {id}'s output: {err}"))?;
                Ok(tools::logs(&process, &read, now()))
            }
            Call::Stop { id } => {
                hub.apply(&actor, &ProcessAction::Stop { id: id.clone() }).map_err(refused)?;
                let grace = processes::GRACE.as_secs();
                Ok(format!(
                    "Stopping {id}: SIGTERM to it and what it started now, SIGKILL in {grace} seconds to what's left."
                ))
            }
        }
    }
}
