//! Before a review compared two branches, as a pull request does, it kept no
//! snapshot of what it showed. Each review without one is pinned to the
//! committed comparison of its requester's current branch with the default
//! base branch ([`ar_repo::pinned::legacy`]), and the ref that keeps its head
//! is written. A review whose folder has no repository or branch stays as it
//! is, and so does one asked for since, which the git connector pins against
//! the branch its request named: one waiting on its pin, or whose pin failed
//! (`ReviewRequest::pin`, or a pin still queued).

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_repo::{files::WorkspaceInfo, pinned};
use ar_store::thread_data::StoredThread;
use ar_tasks::data::{TaskAction, load};
use ar_tasks::review_git;
use ar_tasks::{CodeReview, Op, ReviewId, Role};

pub const SCRIPT: Script = Script { name: "2026_12_08_reviews_as_branch_pairs", run };

/// The reviews without a snapshot or a pin of their own: one look at each review.
const UNPINNED: &str = "json_type(body, '$.request.snapshot') IS NULL AND json_type(body, '$.request.pin') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    if run.read(|read| read.count_where::<CodeReview>(UNPINNED, &[]))? == 0 {
        return Ok(0);
    }
    let tasks = run.read(load)?;
    let mut pinned_reviews = 0;
    let queued: Vec<ReviewId> = run.read(review_git::requests)?.into_iter().map(|asked| asked.review).collect();
    let legacy = |review: &&CodeReview| {
        review.request.snapshot.is_none() && review.request.pin.is_none() && !queued.contains(&review.id)
    };
    for review in tasks.reviews().filter(legacy) {
        let folder = if let Some(thread) = tasks.requester(review.id) {
            run.read(|read| read.get::<StoredThread>(&thread.id))?
                .and_then(|stored| stored.meta.workspace)
                .unwrap_or(thread.repo)
        } else if let Some(project) = &review.repo {
            project.clone()
        } else {
            continue;
        };
        let info = WorkspaceInfo::of(&folder);
        match pinned::legacy(&info) {
            Ok(Some(pinned)) => {
                if let Some(root) = info.root
                    && let Err(err) = pinned::keep(&root, &pinned::head_ref(&review.id.key()), &pinned.head)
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use ar_data::Hub;
    use ar_tasks::model::ReviewRequest;
    use ar_tasks::review_git::PinAsk;
    use ar_tasks::review_threads::Texts;
    use ar_tasks::{NewReview, NewTask, ThreadRef};

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
    }

    fn apply(hub: &Hub, role: &Role, op: Op) -> ar_tasks::Applied {
        let action = TaskAction::new(role.clone(), op);
        hub.apply(&ar_tasks::data::actor(role), &action).unwrap();
        action.take().unwrap().0
    }

    #[test]
    fn a_review_waiting_on_its_pin_keeps_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let (root, worktree) = (dir.path().join("main"), dir.path().join("wt"));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "Start"]);
        git(&root, &["branch", "release"]);
        git(&root, &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "work", "release"]);
        std::fs::write(worktree.join("a.txt"), "a\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-qm", "Work"]);

        let hub = Hub::in_memory().unwrap();
        let worker = ThreadRef { repo: worktree.clone(), id: "w".into() };
        let new = NewTask { title: "Fix it".into(), repo: Some(root.clone()), ready: true, ..NewTask::default() };
        let ticket = apply(&hub, &Role::Operator, Op::Create(new)).created.unwrap();
        apply(&hub, &Role::Operator, Op::Attach { id: ticket, thread: worker.clone(), executing: true });
        // Asked against release, not pinned yet when the app starts again.
        let pin =
            Some(PinAsk { folder: worktree.clone(), target: Some("release".into()), branch: None, threads: 0, ask: 0 });
        let request = ReviewRequest { summary: "Done".into(), ..ReviewRequest::default() };
        let review = NewReview { title: "Fix it".into(), request, pin, ..NewReview::default() };
        let id = apply(&hub, &Role::Agent { thread: worker }, Op::RequestReview { review, texts: Texts::new() })
            .review
            .unwrap();

        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let review = hub.read(|read| ar_tasks::data::review(read, id)).unwrap().unwrap();
        assert_eq!(review.request.snapshot, None);
        assert_eq!(review.request.pin.and_then(|pin| pin.target).as_deref(), Some("release"));
        let asked = hub.read(review_git::requests).unwrap();
        assert_eq!(asked[0].pin.as_ref().and_then(|pin| pin.target.as_deref()), Some("release"));
    }
}
