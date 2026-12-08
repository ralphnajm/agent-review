//! Threads from before participants were kept have none. Each gets those the
//! rules give it (a ticket's thread its assignee's party, any other the
//! operator), and ticket threads come in step with the assignees the split
//! of assignments gave their tasks ([`ar_tasks::participants::pending`]).

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_tasks::participants::{MigrateParticipants, pending};

pub const SCRIPT: Script = Script { name: "2026_12_04_thread_participants", run };

/// A scan of the threads, the tasks and the bots.
fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let threads = run.read(pending)?.len();
    if threads > 0 {
        run.apply(&MigrateParticipants)?;
    }
    Ok(threads)
}
