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
use ar_tasks::{CodeReview, Op, Role};

pub const SCRIPT: Script = Script { name: "2026_12_08_reviews_as_branch_pairs", run };

/// The reviews without a snapshot: one look at each review.
const UNPINNED: &str = "json_type(body, '$.request.snapshot') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    if run.read(|read| read.count_where::<CodeReview>(UNPINNED, &[]))? == 0 {
        return Ok(0);
    }
    let tasks = run.read(load)?;
    let mut pinned_reviews = 0;
    for review in tasks.reviews().filter(|review| review.request.snapshot.is_none()) {
        let folder = if let Some(thread) = tasks.requester(review.id) {
            run.read(|read| read.get::<StoredThread>(&thread.id))?
                .and_then(|stored| stored.meta.workspace)
                .unwrap_or(thread.project)
        } else if let Some(project) = &review.project {
            project.clone()
        } else {
            continue;
        };
        let info = WorkspaceInfo::of(&folder);
        match pinned::legacy(&info) {
            Ok(Some(pinned)) => {
                if let Some(root) = info.root
                    && let Err(err) = pinned::keep(&root, &pinned::head_ref(&review.id.to_string()), &pinned.head)
                {
                    tracing::warn!("Couldn't retain the snapshot for review {}: {err:#}", review.id);
                }
                let op = Op::PinReview { id: review.id, snapshot: snapshot(pinned) };
                run.apply(&TaskAction::new(Role::App, op))?;
                pinned_reviews += 1;
            }
            Ok(None) => (),
            Err(err) => tracing::warn!("Couldn't migrate review {}: {err:#}", review.id),
        }
    }
    Ok(pinned_reviews)
}

/// What a pinned branch shows, as a review keeps it.
fn snapshot(pinned: pinned::Pinned) -> ar_tasks::model::ReviewSnapshot {
    use ar_tasks::model::{ReviewCommit, ReviewFile, ReviewSnapshot};
    ReviewSnapshot {
        base: pinned.base,
        head: pinned.head,
        branch: pinned.branch,
        base_branch: pinned.base_branch,
        files: pinned.files.into_iter().map(|(path, blob)| ReviewFile { path, blob }).collect(),
        commits: pinned
            .commits
            .into_iter()
            .map(|commit| ReviewCommit {
                id: commit.id,
                subject: commit.subject,
                time: commit.time,
                author: commit.author,
                email: commit.email,
            })
            .collect(),
        at: crate::clock::now(),
    }
}
