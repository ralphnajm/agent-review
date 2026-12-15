//! Translate a host's pull request to a review and its local relationships in one write.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use ar_data::{Action, Actor as DataActor, Entity, Error, Reader, Refused, Tx};
use ar_store::thread_data::{StoredThread, repo_key};
use serde::{Deserialize, Serialize};

use super::{People, PulledPerson, github_edits, person_actor, store_people};
use crate::connection::{Connection, PullRequests, connection, repo_sync_off};
use crate::data::{append_history, invalid, review};
use crate::history::{Cause, Change, Entry};
use crate::keys::{next_hosted_review, resolve_task};
use crate::model::{
    Actor, CommentThread, MergeCommit, ReviewAnswer, ReviewChange, ReviewEvent, ReviewRequest, ReviewSnapshot, Status,
    SubmittedComment, TaskId, ThreadComment, Verdict, WaitingOn,
};
use crate::remote::{Host, Remote, RemoteId};
use crate::review::{CodeReview, HostedReview, ReviewChecks, ReviewId, ReviewOn, ReviewStatus, Reviewer};
use crate::review_git::ReviewGitRequest;
use crate::tasks::Tasks;

const HOST: Host = Host::Github;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledReview {
    pub id: String,
    pub number: u64,
    pub url: String,
    pub title: String,
    pub body: String,
    pub author: Option<String>,
    pub reviewers: Vec<String>,
    pub branch: String,
    pub head: String,
    pub base_branch: String,
    pub base: String,
    pub created: i64,
    pub updated: i64,
    pub open: bool,
    pub draft: bool,
    pub changes_requested: bool,
    pub involves_viewer: bool,
    pub checks: ReviewChecks,
    pub merged: Option<MergeCommit>,
    pub rounds: Vec<PulledRound>,
    pub threads: Vec<PulledThread>,
    pub comments: Vec<PulledReviewComment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledRound {
    pub remote: RemoteId,
    pub by: Option<String>,
    pub at: i64,
    pub verdict: Verdict,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledThread {
    pub id: String,
    pub path: String,
    pub line: Option<u32>,
    pub end_line: Option<u32>,
    pub old_side: bool,
    pub start_old_side: Option<bool>,
    pub resolved: bool,
    pub outdated: bool,
    pub comments: Vec<PulledReviewComment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledReviewComment {
    pub remote: RemoteId,
    pub by: Option<String>,
    pub at: i64,
    pub body: String,
    pub round: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledReviews {
    pub repo: PathBuf,
    pub scope: String,
    pub selection: PullRequests,
    pub viewer: PulledPerson,
    pub people: Vec<PulledPerson>,
    pub reviews: Vec<PulledReview>,
    pub missing: Vec<ReviewId>,
    /// The time a read started, for requests it answers.
    pub asked_at: i64,
}

/// A hosted review that needs to be read again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshReview {
    pub review: ReviewId,
    pub at: i64,
}

impl Entity for RefreshReview {
    const KIND: &'static str = "host_review_refresh";
    fn id(&self) -> String {
        self.review.key()
    }
}

pub fn refresh_requests(read: &Reader<'_>) -> Result<Vec<RefreshReview>, Error> {
    read.all()
}

pub fn by_repo(read: &Reader<'_>, scope: &str) -> Result<Vec<CodeReview>, Error> {
    read.filter(
        "json_extract(body, '$.remote.host') = ?2 AND json_extract(body, '$.remote.scope') = ?3",
        &[&HOST.key(), &scope],
    )
}

fn by_remote(read: &Reader<'_>, id: &str) -> Result<Option<CodeReview>, Error> {
    Ok(read
        .filter(
            "json_extract(body, '$.remote.host') = ?2 AND json_extract(body, '$.remote.id') = ?3",
            &[&HOST.key(), &id],
        )?
        .into_iter()
        .next())
}

pub(super) fn store(tx: &mut Tx<'_>, pulled: &PulledReviews) -> Result<(), Refused> {
    if !matches!(tx.actor(), DataActor::Connector { name } if name == HOST.key()) {
        return Err(Refused::NotAllowed("Only the GitHub connector can store pull requests".into()));
    }
    let off = repo_sync_off(&tx.read()).map_err(invalid)?;
    let Some(conn) = connection(&tx.read(), HOST).map_err(invalid)?.filter(|conn| {
        conn.on
            && !off.contains(&pulled.repo)
            && conn.scope.pull_requests == pulled.selection
            && conn.viewer.as_ref().is_some_and(|viewer| viewer.id == pulled.viewer.id)
            && conn.repos.iter().any(|repo| {
                (repo.reachable || pulled.reviews.is_empty()) && repo.name == pulled.scope && repo.path == pulled.repo
            })
    }) else {
        return Ok(());
    };
    let people = store_people(tx, HOST, &pulled.people, Some(&pulled.viewer))?;
    for fresh in &pulled.reviews {
        store_review(tx, &conn, &people, pulled, fresh)?;
    }
    for id in &pulled.missing {
        if let Some(mut old) = review(&tx.read(), *id).map_err(invalid)?.filter(|r| {
            r.is_open()
                && r.remote
                    .as_ref()
                    .is_some_and(|remote| remote.host == HOST && remote.scope.as_deref() == Some(pulled.scope.as_str()))
        }) {
            old.status = ReviewStatus::Closed;
            old.updated = tx.now();
            old.request.timeline.push(ReviewEvent {
                at: old.updated,
                by: Actor::Host { host: HOST },
                what: ReviewChange::Comment {
                    text: "This pull request is no longer available on GitHub.".into(),
                    remote: None,
                },
            });
            tx.put(&old);
        }
        retire_refresh(tx, *id, pulled.asked_at)?;
    }
    Ok(())
}

fn store_review(
    tx: &mut Tx<'_>,
    conn: &Connection,
    people: &People,
    pulled: &PulledReviews,
    fresh: &PulledReview,
) -> Result<(), Refused> {
    let found = by_remote(&tx.read(), &fresh.id).map_err(invalid)?;
    let admitted = pulled.selection == PullRequests::AllOpen || fresh.involves_viewer;
    if found.is_none() && !(fresh.open && admitted) {
        return Ok(());
    }
    if found.as_ref().and_then(|r| r.remote.as_ref()?.remote_updated).is_some_and(|at| at > fresh.updated) {
        return Ok(());
    }
    let tasks = crate::data::load(&tx.read()).map_err(invalid)?;
    let (mut on, local) = match &found {
        Some(found) => (found.on.clone(), None),
        None => match matching_ticket(&tx.read(), &tasks, &pulled.repo, fresh)? {
            Some((ticket, local)) => (ReviewOn::Ticket { ticket }, local),
            None => (ReviewOn::Unlinked, None),
        },
    };
    let kept = found.as_ref().or(local);
    let id = kept.map_or_else(|| next_hosted_review(tx).map_err(invalid), |r| Ok(r.id))?;
    // A reopened PR can find a different review already open for its former ticket.
    if fresh.open
        && let ReviewOn::Ticket { ticket } = on
        && tasks.open_review_of(ticket).is_some_and(|other| other.id != id)
    {
        on = ReviewOn::Unlinked;
    }
    let author = actor(people, fresh.author.as_ref());
    let local = Local::read(tx, kept, fresh)?;
    let request = review_request(kept, fresh, people, &author, admitted, &local);
    let status = if fresh.open { ReviewStatus::Open } else { ReviewStatus::Closed };
    let mut stored = CodeReview {
        id,
        title: fresh.title.clone(),
        repo: Some(pulled.repo.clone()),
        on,
        requester: kept.and_then(|r| r.requester.clone()),
        reviewers: reviewer_list(kept, fresh, people),
        created_by: author,
        status,
        request,
        created: fresh.created,
        updated: fresh.updated,
        remote: Some(Remote {
            host: HOST,
            connection: conn.id.clone(),
            id: Some(fresh.id.clone()),
            key: Some(format!("{}#{}", pulled.scope.rsplit('/').next().unwrap_or(&pulled.scope), fresh.number)),
            url: Some(fresh.url.clone()),
            scope: Some(pulled.scope.clone()),
            remote_updated: Some(fresh.updated),
            synced: kept.and_then(|r| r.remote.as_ref()?.synced),
        }),
    };
    retire_refresh(tx, id, pulled.asked_at)?;
    if kept == Some(&stored) {
        return Ok(());
    }
    if let Some(remote) = &mut stored.remote {
        remote.synced = Some(tx.now());
    }
    tx.put(&stored);
    if kept.is_none_or(|old| {
        old.repo != stored.repo || old.request.snapshot != stored.request.snapshot || old.request.hosted.is_none()
    }) {
        // This replaces a pending local pin when a local review becomes a PR.
        tx.put(&ReviewGitRequest { review: id, at: tx.now(), pin: None });
    }
    if kept.is_none_or(|old| {
        old.on != stored.on
            || old.state() != stored.state()
            || old.request.hosted.as_ref().is_some_and(|pr| !pr.in_scope && admitted)
    }) {
        move_ticket(tx, &stored, actor(people, None))?;
    }
    Ok(())
}

fn retire_refresh(tx: &mut Tx<'_>, id: ReviewId, asked_at: i64) -> Result<(), Refused> {
    let key = id.key();
    if tx.read().get::<RefreshReview>(&key).map_err(invalid)?.is_some_and(|r| r.at <= asked_at) {
        tx.delete::<RefreshReview>(&key);
    }
    Ok(())
}

fn matching_ticket<'a>(
    read: &Reader<'_>,
    tasks: &'a Tasks,
    repo: &Path,
    fresh: &PulledReview,
) -> Result<Option<(TaskId, Option<&'a CodeReview>)>, Refused> {
    // Match an existing comparison before a key in the text, and keep its identity.
    let local = |review: &&CodeReview| {
        review.remote.is_none()
            && review.repo.as_deref() == Some(repo)
            && review.request.branches().is_some_and(|(head, _)| head == fresh.branch)
    };
    if let Some(review) = tasks.reviews().filter(|review| review.is_open() || review.request.awaits_merge()).find(local)
        && let Some(ticket) = review.ticket()
    {
        return Ok(Some((ticket, Some(review))));
    }
    let repo = repo_key(repo);
    for task in tasks.all().filter(|task| task.is_open()) {
        let Some(thread) = &task.threads.executing else { continue };
        if read.get::<StoredThread>(&thread.id).map_err(invalid)?.is_some_and(|stored| {
            stored.repo_key == repo && stored.meta.branch.as_deref() == Some(fresh.branch.as_str())
        }) {
            return Ok(Some((task.id, tasks.open_review_of(task.id).filter(local))));
        }
    }
    for text in [&fresh.branch, &fresh.title] {
        let keys = ticket_keys(text);
        if let Some(task) = tasks.all().find(|task| {
            std::iter::once(task.key())
                .chain(task.aliases.iter().cloned())
                .any(|key| keys.contains(&key.to_ascii_uppercase()))
        }) {
            return Ok(Some((task.id, None)));
        }
    }
    Ok(None)
}

/// Keys can be embedded in names like `ada/ww-9514-update-invoice`.
fn ticket_keys(text: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        let mut parts = word.split('-').peekable();
        while let Some(prefix) = parts.next() {
            if !prefix.is_empty()
                && prefix.bytes().any(|c| c.is_ascii_alphabetic())
                && let Some(number) = parts.peek()
                && !number.is_empty()
                && number.bytes().all(|c| c.is_ascii_digit())
            {
                keys.insert(format!("{}-{number}", prefix.to_ascii_uppercase()));
            }
        }
    }
    keys
}

fn actor(people: &People, account: Option<&String>) -> Actor {
    person_actor(people, account).unwrap_or(Actor::Host { host: HOST })
}

fn reviewer_list(old: Option<&CodeReview>, fresh: &PulledReview, people: &People) -> Vec<Reviewer> {
    fresh
        .reviewers
        .iter()
        .filter_map(|id| {
            let party = actor(people, Some(id)).party()?;
            Some(old.and_then(|old| old.reviewer(&party)).cloned().unwrap_or_else(|| Reviewer::first(party)))
        })
        .collect()
}

fn review_request(
    kept: Option<&CodeReview>,
    fresh: &PulledReview,
    people: &People,
    author: &Actor,
    admitted: bool,
    local: &Local,
) -> ReviewRequest {
    let mut request = kept.map_or_else(ReviewRequest::default, |old| old.request.clone());
    request.summary.clone_from(&fresh.body);
    request.pin = None;
    request.hosted = Some(HostedReview {
        number: fresh.number,
        draft: fresh.draft,
        checks: fresh.checks,
        in_scope: admitted || !fresh.open,
    });
    let at = request
        .snapshot
        .as_ref()
        .filter(|snap| snap.head == fresh.head && snap.base == fresh.base)
        .map_or(fresh.updated, |snap| snap.at);
    request.snapshot = Some(ReviewSnapshot {
        base: fresh.base.clone(),
        head: fresh.head.clone(),
        branch: Some(fresh.branch.clone()),
        base_branch: Some(fresh.base_branch.clone()),
        files: Vec::new(),
        commits: Vec::new(),
        at,
    });
    request.waiting_on = if fresh.draft || fresh.changes_requested { WaitingOn::Author } else { WaitingOn::Reviewer };
    request.merged.clone_from(&fresh.merged);
    request.answer = fresh.merged.as_ref().map(|_| ReviewAnswer {
        verdict: Verdict::Merge,
        comment: None,
        line_comments: Vec::new(),
        replies: Vec::new(),
    });
    conversation(&mut request, fresh, people, author, local);
    request
}

/// What this side has that a pull hasn't seen yet: where an unsent resolve stands, and the
/// things sent whose answer hasn't come back (by their hidden marker's nonce, and when they were written).
#[derive(Default)]
struct Local {
    /// Threads (by their id on GitHub) whose resolved state here stays what it is.
    resolved: BTreeMap<String, bool>,
    pending: BTreeMap<String, i64>,
}

impl Local {
    fn read(tx: &mut Tx<'_>, kept: Option<&CodeReview>, fresh: &PulledReview) -> Result<Self, Refused> {
        let mut local = Self::default();
        let Some(kept) = kept else { return Ok(local) };
        for row in github_edits::Outgoing::of(&tx.read(), kept.id).map_err(invalid)?.rows {
            if let (Some(nonce), Some(at)) = (row.payload["nonce"].as_str(), row.payload["at"].as_i64()) {
                local.pending.insert(nonce.to_owned(), at);
            }
        }
        for thread in &fresh.threads {
            let Some(mine) = kept
                .request
                .threads
                .iter()
                .find(|t| t.remote.as_ref().and_then(|r| r.id.as_deref()) == Some(thread.id.as_str()))
            else {
                continue;
            };
            let field = github_edits::state_field(kept.id, mine.id);
            let edits = tx.unsent_field_edits(github_edits::GITHUB, &field).map_err(invalid)?;
            let (Some(first), Some(last)) = (edits.first(), edits.last()) else { continue };
            let pulled = serde_json::json!(thread.resolved);
            // As Linear's fields do: GitHub still has what the edit started from (or already has
            // what it sends), so the edit stands; anything else is a change over there.
            if pulled == first.payload["was"] || pulled == first.value {
                local.resolved.insert(thread.id.clone(), last.value.as_bool().unwrap_or(thread.resolved));
            } else {
                tx.reconcile_remote_field(&field, &pulled)?;
            }
        }
        Ok(local)
    }
}

fn conversation(request: &mut ReviewRequest, fresh: &PulledReview, people: &People, author: &Actor, local: &Local) {
    let clean = |text: &str| github_edits::split_marker(text).0;
    let nonce_of = |text: &str| github_edits::split_marker(text).1.filter(|nonce| local.pending.contains_key(nonce));
    let mut ids = BTreeMap::new();
    let mut next = 0;
    for thread in &request.threads {
        next = next.max(thread.id);
        if let Some(id) = thread.remote.as_ref().and_then(|remote| remote.id.as_deref()) {
            ids.insert(id, thread.id);
        }
    }
    let was_hosted: BTreeSet<_> = ids.values().copied().collect();
    request.timeline.retain(|event| match &event.what {
        ReviewChange::Requested { .. } | ReviewChange::Merged { .. } => false,
        ReviewChange::Submitted { remote, .. } | ReviewChange::Comment { remote, .. } => remote.is_none(),
        ReviewChange::Commented { thread } => !was_hosted.contains(thread),
        _ => true,
    });
    let mut threads: Vec<_> = request.threads.iter().filter(|t| t.remote.is_none()).cloned().collect();
    // What was said here in a thread that's on GitHub, and hasn't gone out, is still said.
    let mut unsent: BTreeMap<String, Vec<ThreadComment>> = request
        .threads
        .iter()
        .filter_map(|thread| {
            let id = thread.remote.as_ref()?.id.clone()?;
            Some((id, thread.comments.iter().filter(|comment| comment.remote.is_none()).cloned().collect()))
        })
        .collect();
    // Sent, and its answer not back: the pulled one is it.
    let mut claimed: Vec<(String, String)> = Vec::new();
    let mut reused = BTreeMap::<String, u64>::new();
    let round_nonce: BTreeMap<&str, (String, i64)> = fresh
        .rounds
        .iter()
        .filter_map(|round| {
            let nonce = nonce_of(&round.body)?;
            Some((round.remote.id.as_deref()?, (nonce.clone(), local.pending[&nonce])))
        })
        .collect();
    for (_, at) in round_nonce.values() {
        if let Some(position) = request
            .timeline
            .iter()
            .position(|event| event.at == *at && matches!(event.what, ReviewChange::Submitted { remote: None, .. }))
        {
            request.timeline.remove(position);
        }
    }
    for comment in &fresh.comments {
        if nonce_of(&comment.body).is_some()
            && let Some(position) = request.timeline.iter().position(|event| {
                matches!(&event.what, ReviewChange::Comment { text, remote: None } if *text == clean(&comment.body))
            })
        {
            request.timeline.remove(position);
        }
    }
    for thread in &fresh.threads {
        for (index, comment) in thread.comments.iter().enumerate() {
            let in_round = comment.round.as_deref().is_some_and(|round| round_nonce.contains_key(round));
            if nonce_of(&comment.body).is_some() || in_round {
                claimed.push((thread.id.clone(), clean(&comment.body)));
                if index == 0
                    && in_round
                    && !ids.contains_key(thread.id.as_str())
                    && let Some(position) = threads.iter().position(|local| {
                        local.path.as_deref() == Some(thread.path.as_str())
                            && local.comments.first().is_some_and(|first| first.text == clean(&comment.body))
                    })
                {
                    reused.insert(thread.id.clone(), threads.remove(position).id);
                }
            }
        }
    }
    for (thread, text) in claimed {
        if let Some(comments) = unsent.get_mut(&thread)
            && let Some(position) = comments.iter().position(|comment| comment.text == text)
        {
            comments.remove(position);
        }
    }
    let mut comments_by_round = BTreeMap::<&str, Vec<(i64, SubmittedComment)>>::new();
    let rounds: BTreeSet<_> = fresh.rounds.iter().filter_map(|r| r.remote.id.as_deref()).collect();
    let mut timeline = std::mem::take(&mut request.timeline);
    timeline.insert(
        0,
        ReviewEvent { at: fresh.created, by: author.clone(), what: ReviewChange::Requested { version: None } },
    );
    for thread in &fresh.threads {
        let Some(first) = thread.comments.first() else { continue };
        let id = ids.get(thread.id.as_str()).or_else(|| reused.get(&thread.id)).copied().unwrap_or_else(|| {
            next += 1;
            next
        });
        threads.push(CommentThread {
            id,
            path: Some(thread.path.clone()),
            line: thread.line,
            end_line: thread.end_line,
            old_side: thread.old_side,
            start_old_side: thread.start_old_side,
            code: None,
            comments: thread
                .comments
                .iter()
                .map(|c| ThreadComment {
                    by: actor(people, c.by.as_ref()),
                    at: c.at,
                    text: clean(&c.body),
                    remote: Some(c.remote.clone()),
                })
                .chain(unsent.remove(&thread.id).unwrap_or_default())
                .collect(),
            remote: Some(RemoteId { id: Some(thread.id.clone()), url: first.remote.url.clone() }),
            resolved: local.resolved.get(&thread.id).copied().unwrap_or(thread.resolved),
            outdated: thread.outdated,
        });
        for (index, comment) in thread.comments.iter().enumerate() {
            if let Some(round) = comment.round.as_deref().filter(|id| rounds.contains(id)) {
                comments_by_round.entry(round).or_default().push((comment.at, SubmittedComment { thread: id, index }));
            } else if index == 0 {
                timeline.push(ReviewEvent {
                    at: comment.at,
                    by: actor(people, comment.by.as_ref()),
                    what: ReviewChange::Commented { thread: id },
                });
            }
        }
    }
    for round in &fresh.rounds {
        let mut comments = round.remote.id.as_deref().and_then(|id| comments_by_round.remove(id)).unwrap_or_default();
        comments.sort_by_key(|(at, _)| *at);
        let comments: Vec<_> = comments.into_iter().map(|(_, comment)| comment).collect();
        timeline.push(ReviewEvent {
            at: round.at,
            by: actor(people, round.by.as_ref()),
            what: ReviewChange::Submitted {
                verdict: round.verdict.clone(),
                comment: Some(clean(&round.body)).filter(|s| !s.is_empty()),
                threads: comments.iter().filter(|c| c.index == 0).map(|c| c.thread).collect(),
                round: Some(comments),
                remote: Some(round.remote.clone()),
            },
        });
    }
    timeline.extend(fresh.comments.iter().map(|comment| ReviewEvent {
        at: comment.at,
        by: actor(people, comment.by.as_ref()),
        what: ReviewChange::Comment { text: clean(&comment.body), remote: Some(comment.remote.clone()) },
    }));
    if let Some(merged) = &fresh.merged {
        timeline.push(ReviewEvent {
            at: merged.at,
            by: Actor::Host { host: HOST },
            what: ReviewChange::Merged { commit: merged.commit.clone(), subject: merged.subject.clone() },
        });
    }
    threads.sort_by_key(|thread| thread.id);
    timeline.sort_by_key(|event| event.at);
    request.threads = threads;
    request.timeline = timeline;
}

fn move_ticket(tx: &mut Tx<'_>, review: &CodeReview, by: Actor) -> Result<(), Refused> {
    let Some(id) = review.ticket() else { return Ok(()) };
    let Some(mut task) = tx.read().get::<crate::Task>(&id.key()).map_err(invalid)?.filter(crate::Task::is_open) else {
        return Ok(());
    };
    let to = if review.request.merged.is_some() {
        Status::Done
    } else if review.is_open() && review.request.hosted.as_ref().is_some_and(|pr| pr.in_scope) {
        if review.request.waiting_on == WaitingOn::Author && review.request.hosted.as_ref().is_some_and(|pr| !pr.draft)
        {
            Status::InDevelopment
        } else {
            Status::InReview
        }
    } else {
        return Ok(());
    };
    if task.status != to {
        let before = task.clone();
        let (from, at) = (task.status, tx.now());
        task.status = to;
        task.updated = at;
        task.idle = false;
        if from == Status::Blocked || !to.is_open() {
            task.asked.clear();
            task.answered.clear();
            task.unblocks_to = None;
        }
        tx.put(&task);
        if super::linear_edits::connection_on(&tx.read(), &task).map_err(invalid)? {
            super::linear_edits::queue_issue(tx, &before, &task)?;
        }
        let cause = if to == Status::InReview {
            Cause::ReviewRequested { review: review.id }
        } else {
            Cause::Reviewed { review: review.id }
        };
        append_history(tx, id, &[Entry { at, actor: by, change: Change::Status { from, to, cause: Some(cause) } }])?;
    }
    Ok(())
}

/// Link a hosted review to an existing ticket, in the local store only.
#[derive(Debug)]
pub struct LinkReview {
    pub review: ReviewId,
    pub ticket: String,
}

impl Action for LinkReview {
    fn name(&self) -> &'static str {
        "hosted.link_review"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), DataActor::App | DataActor::Operator) {
            return Err(Refused::NotAllowed("Only the operator can link a pull request".into()));
        }
        let tasks = crate::data::load(&tx.read()).map_err(invalid)?;
        let key = self.ticket.trim();
        let ticket = resolve_task(&tx.read(), key)
            .map_err(invalid)?
            .filter(|id| tasks.get(*id).is_some())
            .ok_or_else(|| Refused::Invalid(format!("There's no ticket {key}")))?;
        let mut review = tasks
            .review(self.review)
            .cloned()
            .filter(|review| review.remote.is_some() && review.on == ReviewOn::Unlinked)
            .ok_or_else(|| Refused::Invalid("This pull request no longer needs a ticket".into()))?;
        if review.is_open() && tasks.open_review_of(ticket).is_some() {
            return Err(Refused::Invalid(format!("{} already has an open review", tasks.key_of(ticket))));
        }
        review.on = ReviewOn::Ticket { ticket };
        tx.put(&review);
        move_ticket(tx, &review, Actor::Operator)
    }
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;
    use crate::connection::{ConnectionAction, HostedRepo};
    use crate::{Account, NewReview, NewTask, Op, Role, TaskAction};

    fn connector() -> DataActor {
        DataActor::Connector { name: HOST.key().into() }
    }

    fn task(hub: &Hub, title: &str) -> TaskId {
        let action = TaskAction::new(Role::Operator, Op::Create(NewTask { title: title.into(), ..NewTask::default() }));
        hub.apply(&DataActor::Operator, &action).unwrap();
        action.take().unwrap().1.all().last().unwrap().id
    }

    #[test]
    fn a_repo_whose_pull_requests_are_switched_off_stores_none() {
        let hub = Hub::in_memory().unwrap();
        let viewer = PulledPerson {
            id: "ada".into(),
            name: "Ada".into(),
            login: Some("ada".into()),
            email: None,
            avatar: None,
            url: None,
        };
        let repo = PathBuf::from("/demo");
        hub.apply(
            &connector(),
            &ConnectionAction::Verified {
                host: HOST,
                viewer: Account { id: viewer.id.clone(), login: viewer.login.clone(), url: None },
                teams: Vec::new(),
                repos: vec![HostedRepo { name: "o/demo".into(), path: repo.clone(), reachable: true }],
                from_cli: false,
            },
        )
        .unwrap();
        let fresh = PulledReview {
            id: "node".into(),
            number: 17,
            url: "https://github.com/o/demo/pull/17".into(),
            title: "A change".into(),
            body: String::new(),
            author: Some(viewer.id.clone()),
            reviewers: Vec::new(),
            branch: "sample".into(),
            head: "head".into(),
            base_branch: "main".into(),
            base: "base".into(),
            created: 1,
            updated: 2,
            open: true,
            draft: false,
            changes_requested: false,
            involves_viewer: true,
            checks: ReviewChecks::Passing,
            merged: None,
            rounds: Vec::new(),
            threads: Vec::new(),
            comments: Vec::new(),
        };
        let page = PulledReviews {
            repo: repo.clone(),
            scope: "o/demo".into(),
            selection: PullRequests::InvolvingMe,
            viewer,
            people: Vec::new(),
            reviews: vec![fresh],
            missing: Vec::new(),
            asked_at: 3,
        };
        let store = || hub.apply(&connector(), &crate::HostedAction::StoreReviews(Box::new(page.clone()))).unwrap();
        let count = || hub.read(|read| Ok(read.all::<CodeReview>()?.len())).unwrap();
        let set = |on| hub.apply(&DataActor::Operator, &ConnectionAction::SetRepo { repo: repo.clone(), on }).unwrap();
        set(false);
        store();
        assert_eq!(count(), 0, "the repo's own switch is read where the pull is stored");
        set(true);
        store();
        assert_eq!(count(), 1);
    }

    #[test]
    fn branch_promotes_a_local_review_before_a_title_key_and_replays_in_place() {
        let hub = Hub::in_memory().unwrap();
        let viewer = PulledPerson {
            id: "ada".into(),
            name: "Ada".into(),
            login: Some("ada".into()),
            email: None,
            avatar: None,
            url: None,
        };
        let repo = PathBuf::from("/demo");
        hub.apply(
            &connector(),
            &ConnectionAction::Verified {
                host: HOST,
                viewer: Account { id: viewer.id.clone(), login: viewer.login.clone(), url: None },
                teams: Vec::new(),
                repos: vec![HostedRepo { name: "o/demo".into(), path: repo.clone(), reachable: true }],
                from_cli: false,
            },
        )
        .unwrap();
        let branch = task(&hub, "Branch ticket");
        let title = task(&hub, "Mentioned ticket");
        let snapshot = ReviewSnapshot {
            base: "base".into(),
            head: "head".into(),
            branch: Some("sample".into()),
            base_branch: Some("main".into()),
            files: Vec::new(),
            commits: Vec::new(),
            at: 2,
        };
        let action = TaskAction::new(
            Role::Operator,
            Op::RequestReview {
                review: NewReview {
                    title: "Local work".into(),
                    repo: Some(repo.clone()),
                    ticket: Some(branch),
                    request: ReviewRequest { snapshot: Some(snapshot.clone()), ..ReviewRequest::default() },
                    ..NewReview::default()
                },
                texts: BTreeMap::new(),
            },
        );
        hub.apply(&DataActor::Operator, &action).unwrap();
        let id = action.take().unwrap().0.review.unwrap();
        let fresh = PulledReview {
            id: "node".into(),
            number: 17,
            url: "https://github.com/o/demo/pull/17".into(),
            title: format!("Work on {title}"),
            body: "A description".into(),
            author: Some(viewer.id.clone()),
            reviewers: Vec::new(),
            branch: "sample".into(),
            head: "head".into(),
            base_branch: "main".into(),
            base: "base".into(),
            created: 1,
            updated: 2,
            open: true,
            draft: false,
            changes_requested: true,
            involves_viewer: true,
            checks: ReviewChecks::Failing,
            merged: None,
            rounds: Vec::new(),
            threads: Vec::new(),
            comments: Vec::new(),
        };
        let mut page = PulledReviews {
            repo,
            scope: "o/demo".into(),
            selection: PullRequests::InvolvingMe,
            viewer,
            people: Vec::new(),
            reviews: vec![fresh],
            missing: Vec::new(),
            asked_at: 3,
        };
        let store = |page: &PulledReviews| {
            hub.apply(&connector(), &crate::HostedAction::StoreReviews(Box::new(page.clone()))).unwrap()
        };
        store(&page);
        let got = || hub.read(|read| review(read, id)).unwrap().unwrap();
        assert_eq!(got().ticket(), Some(branch));
        assert_eq!(got().key(), "demo#17");
        assert!(got().awaits_operator());
        let saved = got();
        store(&page);
        assert_eq!(got(), saved);
        let change = TaskAction::new(
            Role::Operator,
            Op::ReviewComment {
                id,
                thread: None,
                text: Some("A comment".into()),
                resolve: None,
                path: None,
                lines: None,
                code: None,
            },
        );
        // A pull request is commented on here too, and the comment goes to GitHub.
        hub.apply(&DataActor::Operator, &change).unwrap();
        assert_eq!(hub.read(|read| Ok(read.all::<CodeReview>()?.len())).unwrap(), 1);
        assert_eq!(
            hub.read(|read| read.get::<crate::Task>(&branch.key())).unwrap().unwrap().status,
            Status::InDevelopment
        );

        let pr = &mut page.reviews[0];
        pr.open = false;
        pr.updated = 4;
        pr.merged = Some(MergeCommit { commit: "merged".into(), subject: "Land the patch".into(), at: 4 });
        store(&page);
        assert_eq!(got().state(), crate::model::ReviewState::Merged);
        assert_eq!(hub.read(|read| read.get::<crate::Task>(&branch.key())).unwrap().unwrap().status, Status::Done);
    }
}
