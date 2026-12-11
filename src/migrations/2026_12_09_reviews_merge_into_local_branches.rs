//! A review compared its branch with the remote's default branch when it
//! named none, and kept that remote-tracking branch as its base
//! (`origin/main`), while approving it squashed into the local branch. A
//! review now compares with the local branch it merges into and keeps that
//! one ([`ar_repo::git::Repo::review_base_branch`]), so a stored
//! remote-tracking base becomes its local branch. A review whose repository
//! or local branch is gone stays as it is.

use std::collections::BTreeMap;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use ar_repo::git::Repo;
use ar_tasks::{CodeReview, ReviewId};

pub const SCRIPT: Script = Script { name: "2026_12_09_reviews_merge_into_local_branches", run };

/// The reviews whose base names a folder, as a remote-tracking branch does:
/// a scan of the reviews, which the script narrows to those that aren't
/// local branches.
const SLASHED_BASES: &str = "json_extract(body, '$.request.snapshot.base_branch') LIKE '%/%'";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let reviews = run.read(|read| read.filter::<CodeReview>(SLASHED_BASES, &[]))?;
    let local: BTreeMap<ReviewId, (String, String)> = reviews
        .iter()
        .filter_map(|review| {
            let stored = review.request.snapshot.as_ref()?.base_branch.clone()?;
            let repo = Repo::discover(review.repo.as_ref()?).ok()?;
            let local = repo.review_base_branch(Some(&stored)).ok().filter(|local| *local != stored)?;
            Some((review.id, (stored, local)))
        })
        .collect();
    if local.is_empty() {
        return Ok(0);
    }
    let converted = local.len();
    run.apply(&MergeIntoLocal(local))?;
    Ok(converted)
}

/// Each review's stored base and the local branch it becomes.
#[derive(Debug)]
struct MergeIntoLocal(BTreeMap<ReviewId, (String, String)>);

impl Action for MergeIntoLocal {
    fn name(&self) -> &'static str {
        "review.merge_into_local_branches"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut review in tx.read().filter::<CodeReview>(SLASHED_BASES, &[]).map_err(invalid)? {
            let Some((stored, local)) = self.0.get(&review.id) else { continue };
            let Some(snapshot) = review.request.snapshot.as_mut() else { continue };
            if snapshot.base_branch.as_ref() == Some(stored) {
                snapshot.base_branch = Some(local.clone());
                tx.put(&review);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::load;
    use ar_tasks::model::{Actor, ReviewRequest, ReviewSnapshot};
    use ar_tasks::{ReviewOn, TaskId};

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

    fn review(id: u64, project: &Path, base: &str) -> CodeReview {
        let snapshot =
            ReviewSnapshot { branch: Some("work".into()), base_branch: Some(base.into()), ..ReviewSnapshot::default() };
        CodeReview {
            remote: None,
            id: ReviewId(id),
            title: format!("Review {id}"),
            repo: Some(project.to_path_buf()),
            on: ReviewOn::Ticket { ticket: TaskId(id) },
            reviewers: Vec::new(),
            requester: None,
            created_by: Actor::Operator,
            status: ar_tasks::ReviewStatus::Open,
            request: ReviewRequest { snapshot: Some(snapshot), ..ReviewRequest::default() },
            created: 1,
            updated: 2,
        }
    }

    #[derive(Debug)]
    struct Before(Vec<CodeReview>);

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.remote_bases"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for review in &self.0 {
                tx.put(review);
            }
            Ok(())
        }
    }

    #[test]
    fn remote_tracking_bases_become_their_local_branches_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["commit", "-q", "--allow-empty", "-m", "Start"]);
        git(root, &["branch", "feature/x"]);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(root, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        git(root, &["update-ref", "refs/remotes/origin/gone", "HEAD"]);
        let hub = Hub::in_memory().unwrap();
        let reviews = vec![
            review(1, root, "origin/main"),
            review(2, root, "origin/HEAD"),
            // A local branch with a slash, and a remote one without a local branch, stay.
            review(3, root, "feature/x"),
            review(4, root, "origin/gone"),
            review(5, root, "main"),
        ];
        hub.apply(&DataActor::App, &Before(reviews)).unwrap();

        assert_eq!(super::super::run_one(&hub, SCRIPT), 2);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let tasks = hub.read(load).unwrap();
        let bases: Vec<_> = tasks
            .review_records()
            .map(|review| review.request.snapshot.as_ref().and_then(|s| s.base_branch.clone()).unwrap_or_default())
            .collect();
        assert_eq!(bases, ["main", "main", "feature/x", "origin/gone", "main"]);
    }
}
