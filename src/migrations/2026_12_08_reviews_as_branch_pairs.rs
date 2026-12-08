//! Before a review compared two branches, as a pull request does, it kept no
//! snapshot of what it showed. Each review without one is pinned to the
//! committed comparison of its requester's current branch with the default
//! base branch ([`ar_repo::pinned::legacy`]), and the ref that keeps its head
//! is written. A review whose folder has no repository or branch stays as it
//! is.

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_repo::{files::WorkspaceInfo, pinned};
use ar_store::thread_data::StoredThread;
use ar_tasks::data::{TaskAction, load};
use ar_tasks::{Op, Role, Task};

pub const SCRIPT: Script = Script { name: "2026_12_08_reviews_as_branch_pairs", run };

/// The reviews without a snapshot, not deleted: one look at each task row.
const UNPINNED: &str = "json_extract(body, '$.kind.type') = 'review' AND json_type(body, '$.kind.snapshot') IS NULL
    AND json_extract(body, '$.deleted') IS NOT 1";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    if run.read(|read| read.count_where::<Task>(UNPINNED, &[]))? == 0 {
        return Ok(0);
    }
    let tasks = run.read(load)?;
    let mut pinned_reviews = 0;
    for task in tasks.all().filter(|task| task.review_request().is_some_and(|request| request.snapshot.is_none())) {
        let folder = if let Some(thread) = tasks.requester(task.id) {
            run.read(|read| read.get::<StoredThread>(&thread.id))?
                .and_then(|stored| stored.meta.workspace)
                .unwrap_or(thread.project)
        } else if let Some(project) = &task.project {
            project.clone()
        } else {
            continue;
        };
        let info = WorkspaceInfo::of(&folder);
        match pinned::legacy(&info) {
            Ok(Some(pinned)) => {
                if let Some(root) = info.root
                    && let Err(err) = pinned::keep(&root, &pinned::head_ref(&task.id.to_string()), &pinned.head)
                {
                    tracing::warn!("Couldn't retain the snapshot for review {}: {err:#}", task.id);
                }
                let op = Op::PinReview { id: task.id, snapshot: crate::reviews::snapshot(pinned) };
                run.apply(&TaskAction::new(Role::App, op))?;
                pinned_reviews += 1;
            }
            Ok(None) => (),
            Err(err) => tracing::warn!("Couldn't migrate review {}: {err:#}", task.id),
        }
    }
    Ok(pinned_reviews)
}
