//! Reviews as they were kept when they were tasks: a task row whose `kind`
//! is a review, a subtask of the ticket it reviewed (or of none, before
//! reviews belonged to tickets), with the review in its `kind`. Before a
//! ticket had one review that stays open through updates, each update asked
//! for a follow-up review (`previous`), and a review had no timeline.
//!
//! Only the data migration that turns them into review entities
//! ([`crate::review::CodeReview`]) reads them, through [`ReviewsAsEntities`]:
//! each chain of follow-ups becomes one review ([`merge_chains`]), each
//! review an entity on its ticket (or on the thread that asked for it,
//! when it was on none) that keeps its task ids as aliases, and the review
//! tasks go, their history with them (what happened to a review is its
//! timeline). The tickets' history and the review drafts name the reviews
//! by their new ids; the reviewed marks keep the old ones, which still name
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_data::{Action, Entity, Refused, Tx};

use crate::data::{Counter, HistoryEntry, ReviewCounter, invalid};
use crate::model::{
    Actor, Assignee, CommentThread, LineComment, Party, ReviewChange, ReviewEvent, ReviewRequest, Status, Task, TaskId,
    TaskThreads, ThreadComment, ThreadRef, Verdict, WaitingOn,
};
use crate::review::{CodeReview, ReviewId, ReviewOn, ReviewStatus};

/// Which task rows are reviews.
pub const REVIEW_TASKS: &str = "json_extract(body, '$.kind.type') = 'review'";

/// The drafts still filed under a review's task id.
pub const TASK_DRAFTS: &str = "json_extract(body, '$.review') LIKE 't%'";

/// How many review task rows and drafts under a review's task id are left
/// to convert: a scan of the task rows and of the drafts.
pub fn left(read: &ar_data::Reader<'_>) -> Result<usize, ar_data::Error> {
    Ok(read.count_where::<ReviewRow>(REVIEW_TASKS, &[])? + read.count_where::<DraftRow>(TASK_DRAFTS, &[])?)
}

/// A review task's row, as it is: what the tasks folder from before the data
/// layer had is put in as it was, for the migration to convert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReviewRow(pub Value);

impl Entity for ReviewRow {
    const KIND: &'static str = Task::KIND;
    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

/// A review task, as it was kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewTask {
    pub id: TaskId,
    pub title: String,
    #[serde(default, alias = "project")]
    pub repo: Option<PathBuf>,
    pub kind: Kind,
    /// Who answered it.
    #[serde(default)]
    pub assignee: Assignee,
    #[serde(default)]
    pub status: Status,
    pub created_by: Actor,
    /// The ticket it reviewed.
    #[serde(default)]
    pub parent: Option<TaskId>,
    /// The thread that asked for it was attached to it.
    #[serde(default)]
    pub threads: TaskThreads,
    pub created: i64,
    pub updated: i64,
    #[serde(default)]
    pub deleted: bool,
}

impl Entity for ReviewTask {
    const KIND: &'static str = Task::KIND;
    fn id(&self) -> String {
        self.id.key()
    }
}

/// A review task's kind: the review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    Review(Request),
}

/// What a review task asked, with what follow-ups kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    #[serde(flatten)]
    pub request: ReviewRequest,
    /// The review it followed up on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<TaskId>,
}

impl ReviewTask {
    pub fn request(&self) -> &ReviewRequest {
        let Kind::Review(request) = &self.kind;
        &request.request
    }

    fn previous(&self) -> Option<TaskId> {
        let Kind::Review(request) = &self.kind;
        request.previous
    }

    fn is_open(&self) -> bool {
        !self.deleted && self.status.is_open()
    }

    /// Whether it's from before reviews stayed open through updates: it has no timeline.
    pub fn is_legacy(&self) -> bool {
        self.request().timeline.is_empty()
    }

    /// The thread whose agent asked for it.
    fn requester(&self) -> Option<ThreadRef> {
        match &self.created_by {
            Actor::Agent { thread } => Some(thread.clone()),
            _ => self.threads.attached.first().cloned(),
        }
    }
}

/// What [`merge_chains`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainsMerged {
    /// The reviews rewritten: each chain's newest, and those that were alone.
    pub kept: Vec<TaskId>,
    /// The follow-ups made part of another review: (theirs, the review they're part of).
    pub removed: Vec<(TaskId, TaskId)>,
}

/// Makes each chain of follow-up reviews among `reviews` one review, as a
/// ticket has now: the newest keeps its id and the older ones' ids name it
/// (as aliases); their comments become threads (resolved where a later round
/// showed they were dealt with, outdated otherwise), their answers and
/// follow-ups its timeline. A review that ended with changes requested is
/// open again, waiting on its author, while its ticket is (`ticket_open`).
/// Reviews that were alone get their thread and timeline the same way.
/// Reviews with a timeline already are left as they are.
pub fn merge_chains(reviews: &mut Vec<ReviewTask>, ticket_open: impl Fn(TaskId) -> bool) -> ChainsMerged {
    let legacy: Vec<ReviewTask> = reviews.iter().filter(|review| review.is_legacy()).cloned().collect();
    let mut merged = ChainsMerged::default();
    let mut rewritten = Vec::new();
    for chain in chains(&legacy) {
        let Some(newest) = chain.last() else { continue };
        let review = merge(&chain, newest.parent.is_some_and(&ticket_open));
        merged.kept.push(review.id);
        for old in &chain[..chain.len() - 1] {
            merged.removed.push((old.id, review.id));
        }
        rewritten.push(review);
    }
    let gone: BTreeSet<TaskId> = merged.removed.iter().map(|(old, _)| *old).collect();
    reviews.retain(|review| !gone.contains(&review.id));
    for review in rewritten {
        if let Some(kept) = reviews.iter_mut().find(|kept| kept.id == review.id) {
            *kept = review;
        }
    }
    merged
}

/// `reviews` as chains, each oldest first: a review follows the one it
/// names as its previous, or the one before it on its ticket when that was
/// still open or ended with changes requested. Deleted reviews stay alone.
fn chains(reviews: &[ReviewTask]) -> Vec<Vec<ReviewTask>> {
    // Each review's chain, by the index of the chain's oldest.
    let mut chain_of: Vec<usize> = (0..reviews.len()).collect();
    let goes_on = |task: &ReviewTask| {
        let changes = task.request().answer.as_ref();
        task.is_open() || changes.is_some_and(|answer| answer.verdict == Verdict::ChangesRequested)
    };
    for (index, review) in reviews.iter().enumerate() {
        if review.deleted {
            continue;
        }
        let named = review
            .previous()
            .and_then(|previous| reviews[..index].iter().rposition(|r| r.id == previous && !r.deleted));
        let before = || {
            let on_ticket =
                |other: &ReviewTask| !other.deleted && other.parent.is_some() && other.parent == review.parent;
            reviews[..index].iter().rposition(on_ticket).filter(|before| goes_on(&reviews[*before]))
        };
        if let Some(earlier) = named.or_else(before) {
            chain_of[index] = chain_of[earlier];
        }
    }
    let mut chains: BTreeMap<usize, Vec<ReviewTask>> = BTreeMap::new();
    for (index, review) in reviews.iter().enumerate() {
        chains.entry(chain_of[index]).or_default().push(review.clone());
    }
    chains.into_values().collect()
}

/// The one review `chain` (oldest first, never empty) becomes.
fn merge(chain: &[ReviewTask], ticket_open: bool) -> ReviewTask {
    let (oldest, newest) = (&chain[0], &chain[chain.len() - 1]);
    let mut review = newest.clone();
    let last = newest.request().clone();
    let mut request = ReviewRequest {
        summary: oldest.request().summary.clone(),
        items: last.items.clone(),
        choices: last.choices.clone(),
        aliases: chain[..chain.len() - 1].iter().map(|task| task.id).collect(),
        ..ReviewRequest::default()
    };
    // The round each thread was started in, to tell what later rounds made of it.
    let mut started_in: Vec<(u64, usize, LineComment)> = Vec::new();
    for (round, task) in chain.iter().enumerate() {
        let asked = task.request();
        let what = if round == 0 {
            ReviewChange::Requested { version: None }
        } else {
            ReviewChange::Updated { version: None, changed: Vec::new() }
        };
        request.timeline.push(ReviewEvent { at: task.created, by: task.created_by.clone(), what });
        // What a later round said is a comment of its own, as an update's is.
        let summary = asked.summary.trim();
        if round > 0 && !summary.is_empty() {
            let what = ReviewChange::Comment { remote: None, text: summary.to_owned() };
            request.timeline.push(ReviewEvent { at: task.created, by: task.created_by.clone(), what });
        }
        let reviewer = task.assignee.actor().unwrap_or(Actor::Operator);
        if let Some(answer) = &asked.answer {
            let said = |text: &str| {
                vec![ThreadComment { remote: None, by: reviewer.clone(), at: task.updated, text: text.to_owned() }]
            };
            let mut threads = Vec::new();
            let comment = answer.comment.as_deref().map(str::trim).filter(|comment| !comment.is_empty());
            let closing = comment.filter(|_| answer.verdict.ends()).map(str::to_owned);
            if let Some(comment) = comment.filter(|_| !answer.verdict.ends()) {
                let id = request.next_thread();
                threads.push(id);
                request.threads.push(CommentThread {
                    remote: None,
                    id,
                    path: None,
                    line: None,
                    end_line: None,
                    old_side: false,
                    start_old_side: None,
                    code: None,
                    comments: said(comment),
                    // What was said on the whole of an earlier round was about that round.
                    resolved: round + 1 < chain.len(),
                    outdated: false,
                });
            }
            // Comments carried over from an earlier round have their thread already.
            for comment in answer.line_comments.iter().filter(|comment| comment.from.is_none()) {
                let id = request.next_thread();
                threads.push(id);
                started_in.push((id, round, comment.clone()));
                request.threads.push(CommentThread {
                    remote: None,
                    id,
                    path: Some(comment.path.clone()),
                    line: comment.line,
                    end_line: comment.end_line.filter(|end| Some(*end) != comment.line),
                    old_side: comment.old_side,
                    start_old_side: None,
                    code: comment.code.clone(),
                    comments: said(&comment.text),
                    resolved: false,
                    outdated: false,
                });
            }
            let what = ReviewChange::Submitted {
                remote: None,
                verdict: answer.verdict.clone(),
                comment: closing,
                threads,
                round: None,
            };
            request.timeline.push(ReviewEvent { at: task.updated, by: reviewer, what });
        } else if task.status == Status::Cancelled && round + 1 == chain.len() {
            request.timeline.push(ReviewEvent { at: task.updated, by: Actor::App, what: ReviewChange::Cancelled });
        }
    }
    for (id, round, comment) in started_in {
        let later = chain[round + 1..].iter().filter_map(|task| task.request().answer.as_ref()).next_back();
        let still_open = |answer: &crate::model::ReviewAnswer| {
            answer.verdict != Verdict::Approved
                && answer.line_comments.iter().any(|carried| {
                    carried.from == Some(chain[round].id)
                        && (carried.path.as_str(), carried.line, carried.text.as_str())
                            == (comment.path.as_str(), comment.line, comment.text.as_str())
                })
        };
        let Some(thread) = request.threads.iter_mut().find(|thread| thread.id == id) else { continue };
        match later {
            Some(answer) if !still_open(answer) => thread.resolved = true,
            // Still open, or never looked at again: the work changed since it was written.
            _ => thread.outdated = round + 1 < chain.len(),
        }
    }
    // How it ended, as its newest round did.
    request.answer = last.answer.map(|answer| crate::model::ReviewAnswer { line_comments: Vec::new(), ..answer });
    let changes_requested = request.answer.as_ref().is_some_and(|answer| answer.verdict == Verdict::ChangesRequested);
    if review.status == Status::Done && changes_requested && ticket_open && !review.deleted {
        // Changes were requested and the work goes on: the review does too.
        review.status = Status::ToDo;
        request.answer = None;
        request.waiting_on = WaitingOn::Author;
    }
    review.title.clone_from(&oldest.title);
    review.created = oldest.created;
    review.kind = Kind::Review(Request { request, previous: None });
    review
}

/// A draft row, read as it is: under a review's task id or its id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DraftRow {
    review: String,
    draft: Value,
}

impl Entity for DraftRow {
    const KIND: &'static str = crate::reviews::ReviewDraft::KIND;
    fn id(&self) -> String {
        self.review.clone()
    }
}

/// A history entry row, read as it is, so one naming a review by its task id reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
struct EntryRow(Value);

impl Entity for EntryRow {
    const KIND: &'static str = HistoryEntry::KIND;
    fn id(&self) -> String {
        let task = self.0["task"].as_str().unwrap_or_default();
        format!("{task}.{:08}", self.0["n"].as_u64().unwrap_or_default())
    }
}

/// The task rows that aren't reviews, read as tasks are.
const WORK_TASKS: &str = "json_extract(body, '$.kind.type') IS NOT 'review'";

/// History entries whose cause names a review by its task id.
const ENTRIES_NAMING_REVIEWS: &str = "json_extract(body, '$.change.cause.review') LIKE 't%'
    OR json_extract(body, '$.change.cause.type') = 'followed_up'";

/// Turns every review task into a review entity ([module docs](self)), and
/// files the drafts kept under a review's task id under its review.
#[derive(Debug, Default)]
pub struct ReviewsAsEntities;

impl Action for ReviewsAsEntities {
    fn name(&self) -> &'static str {
        "review.as_entities"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != ar_data::Actor::App {
            return Err(Refused::NotAllowed("Only Agent Hub converts reviews".into()));
        }
        let mut rows = tx.read().filter::<ReviewTask>(REVIEW_TASKS, &[]).map_err(invalid)?;
        let mut tasks: BTreeMap<TaskId, Task> =
            tx.read().filter::<Task>(WORK_TASKS, &[]).map_err(invalid)?.into_iter().map(|t| (t.id, t)).collect();
        let merged = merge_chains(&mut rows, |ticket| tasks.get(&ticket).is_some_and(Task::is_open));
        let mut gone: Vec<TaskId> = merged.removed.iter().map(|(old, _)| *old).collect();

        let mut next = tx.read().get::<ReviewCounter>("next").map_err(invalid)?.map_or(1, |counter| counter.next);
        let kept = tx.read().all::<CodeReview>().map_err(invalid)?;
        next = next.max(kept.iter().map(|review| review.id.0 + 1).max().unwrap_or(1));
        let mut next_task = tx.read().get::<Counter>("next").map_err(invalid)?.map_or(1, |counter| counter.next);
        next_task = next_task.max(tasks.keys().chain(rows.iter().map(|r| &r.id)).map(|id| id.0 + 1).max().unwrap_or(1));
        // Every task id that named a review, and the review it names now.
        let mut renamed: BTreeMap<TaskId, ReviewId> = BTreeMap::new();

        rows.sort_by_key(|row| row.id);
        let mut converted: Vec<CodeReview> = Vec::new();
        for row in rows {
            gone.push(row.id);
            let Some(on) = on(tx, &row, &mut tasks, &mut next_task)? else {
                tracing::info!("Dropped review {}, deleted with no ticket to come back with", row.id);
                continue;
            };
            let id = ReviewId(next);
            next += 1;
            let mut request = row.request().clone();
            let mut aliases = vec![row.id];
            aliases.append(&mut request.aliases);
            for alias in &aliases {
                renamed.insert(*alias, id);
            }
            request.aliases = aliases;
            let status = match row.status {
                Status::Done => ReviewStatus::Closed,
                Status::Cancelled => ReviewStatus::Cancelled,
                _ => ReviewStatus::Open,
            };
            let reviewer = match &row.assignee {
                Assignee::Bot { id } => Party::Bot { id: id.clone() },
                _ => Party::operator(),
            };
            let review = CodeReview {
                remote: None,
                id,
                title: row.title.clone(),
                repo: row.repo.clone(),
                on,
                reviewers: vec![crate::review::Reviewer::first(reviewer)],
                requester: row.requester(),
                created_by: row.created_by.clone(),
                status,
                request,
                created: row.created,
                updated: row.updated,
            };
            converted.push(review);
        }
        // A ticket has one open review: the newest. Older ones were left behind.
        let mut open_on: BTreeSet<TaskId> = BTreeSet::new();
        for review in converted.iter_mut().rev() {
            if let (Some(ticket), true) = (review.ticket(), review.is_open())
                && !open_on.insert(ticket)
            {
                review.status = ReviewStatus::Cancelled;
            }
        }
        for review in &converted {
            tx.put(review);
        }
        if next > 1 {
            tx.put(&ReviewCounter { next });
        }
        tx.put(&Counter { next: next_task });

        // What happened to a review is its timeline now.
        for id in gone.iter().chain(renamed.keys()).collect::<BTreeSet<_>>() {
            let key = id.key();
            tx.delete::<Task>(&key);
            let entries =
                tx.read().filter::<EntryRow>("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)?;
            for entry in entries {
                tx.delete::<EntryRow>(&entry.id());
            }
        }
        // The tickets' history names reviews by their ids.
        for mut entry in tx.read().filter::<EntryRow>(ENTRIES_NAMING_REVIEWS, &[]).map_err(invalid)? {
            let cause = &mut entry.0["change"]["cause"];
            let named = cause["review"].as_str().and_then(|id| id.parse::<TaskId>().ok());
            match named.and_then(|old| renamed.get(&old)) {
                Some(review) => cause["review"] = Value::String(review.key()),
                None => {
                    if let Some(change) = entry.0["change"].as_object_mut() {
                        change.remove("cause");
                    }
                }
            }
            tx.put(&entry);
        }
        // So do the drafts; those of reviews that went go with them.
        for draft in tx.read().filter::<DraftRow>(TASK_DRAFTS, &[]).map_err(invalid)? {
            tx.delete::<DraftRow>(&draft.id());
            let named = draft.review.parse::<TaskId>().ok().and_then(|old| renamed.get(&old));
            if let Some(review) = named {
                tx.put(&DraftRow { review: review.key(), draft: draft.draft });
            }
        }
        Ok(())
    }
}

/// What `row` is on: its ticket (kept, deleted or not, or the one an older
/// deletion detached it from), or the thread that asked for it, or else a
/// ticket made for it. None for a review deleted on its own, or with no
/// ticket to come back with: it's dropped.
fn on(
    tx: &mut Tx<'_>,
    row: &ReviewTask,
    tasks: &mut BTreeMap<TaskId, Task>,
    next_task: &mut u64,
) -> Result<Option<ReviewOn>, Refused> {
    let ticket = row.parent.filter(|ticket| tasks.contains_key(ticket)).or(detached_from(tx, row, tasks)?);
    if let Some(ticket) = ticket {
        // Deleted with its ticket, it comes back with it; deleted alone, it's gone.
        let ticket_deleted = tasks.get(&ticket).is_some_and(|task| task.deleted);
        return Ok((!row.deleted || ticket_deleted).then_some(ReviewOn::Ticket { ticket }));
    }
    if row.deleted {
        return Ok(None);
    }
    if let Some(thread) = row.requester() {
        return Ok(Some(ReviewOn::Thread { thread }));
    }
    // Asked for outside any thread and on no ticket: a ticket of its own, as old as it.
    let id = TaskId(*next_task);
    *next_task += 1;
    let ticket = Task {
        id,
        title: row.title.clone(),
        purpose: String::new(),
        repo: row.repo.clone(),
        assignee: Assignee::operator(),
        delegate: None,
        agent: None,
        planner: None,
        strongest: false,
        ran: None,
        status: if row.status.is_open() { Status::InReview } else { row.status },
        priority: crate::model::Priority::Normal,
        created_by: row.created_by.clone(),
        watchers: vec![Party::operator()],
        watching_threads: Vec::new(),
        parent: None,
        blocked_by: Vec::new(),
        asked: Vec::new(),
        unblocks_to: None,
        answered: Vec::new(),
        threads: TaskThreads::default(),
        remote: None,
        aliases: Vec::new(),
        remote_state: None,
        project: None,
        files: Vec::new(),
        outcome: None,
        idle: false,
        created: row.created,
        updated: row.updated,
        deleted: false,
        documents: Vec::new(),
        deletion_batch: None,
    };
    tx.put(&ticket);
    tasks.insert(id, ticket);
    Ok(Some(ReviewOn::Ticket { ticket: id }))
}

/// `id`'s history entries, as they're kept: a review task's held changes
/// only reviews had.
fn raw_history(tx: &Tx<'_>, id: TaskId) -> Result<Vec<Value>, Refused> {
    let key = id.key();
    let entries = tx.read().filter::<EntryRow>("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)?;
    Ok(entries.into_iter().map(|entry| entry.0).collect())
}

/// The ticket an older deletion of a ticket detached `row` from, as its
/// history tells: its parent was taken off when that ticket was deleted.
fn detached_from(tx: &Tx<'_>, row: &ReviewTask, tasks: &BTreeMap<TaskId, Task>) -> Result<Option<TaskId>, Refused> {
    if row.parent.is_some() {
        return Ok(None);
    }
    let entries = raw_history(tx, row.id)?;
    let edit =
        entries.iter().rev().find(|entry| entry["change"]["type"] == "set" && entry["change"]["field"] == "parent");
    let Some(entry) = edit else { return Ok(None) };
    let Some(ticket) = entry["change"]["from"]
        .as_str()
        .and_then(|id| id.parse::<TaskId>().ok())
        .filter(|_| entry["change"]["to"].is_null())
    else {
        return Ok(None);
    };
    if !tasks.get(&ticket).is_some_and(|task| task.deleted) {
        return Ok(None);
    }
    let deleted_then = raw_history(tx, ticket)?.iter().any(|deletion| {
        deletion["change"]["type"] == "deleted" && deletion["at"] == entry["at"] && deletion["actor"] == entry["actor"]
    });
    Ok(deleted_then.then_some(ticket))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::model::ReviewState;

    /// A review as it was kept before reviews stayed open: one task a round.
    fn old_review(id: u64, status: &str, at: i64, extra: Value) -> ReviewTask {
        let mut kind = json!({"type": "review", "summary": format!("Round {id}"), "completes_parent": true});
        let Value::Object(extra) = extra else { panic!("{extra} isn't an object") };
        kind.as_object_mut().unwrap().extend(extra);
        serde_json::from_value(json!({
            "id": format!("t{id}"), "title": format!("Login fix {id}"), "project": "/work/app", "parent": "t1",
            "kind": kind, "assignee": {"type": "person", "id": "operator"}, "status": status,
            "created_by": {"type": "agent", "thread": {"project": "/work/app", "id": "a"}},
            "created": at, "updated": at + 5
        }))
        .unwrap()
    }

    /// Four follow-up reviews of one ticket: changes requested three times, the last still open.
    fn chain_of_four() -> Vec<ReviewTask> {
        let comment = |text: &str, from: Option<&str>| json!({"path": "a.rs", "line": 4, "text": text, "from": from});
        let changes = |comments: Vec<Value>, comment: Option<&str>| json!({"verdict": {"type": "changes_requested"}, "comment": comment, "line_comments": comments});
        vec![
            old_review(
                2,
                "done",
                10,
                json!({"answer": changes(vec![comment("Check for None", None), comment("Rename", None)], Some("Close"))}),
            ),
            // The second round carried both over; its answer kept one open and added another.
            old_review(
                3,
                "done",
                20,
                json!({
                    "previous": "t2",
                    "carried": [comment("Check for None", Some("t2")), comment("Rename", Some("t2"))],
                    "answer": changes(vec![comment("Check for None", Some("t2")), comment("And test it", None)], None)
                }),
            ),
            old_review(
                4,
                "done",
                30,
                json!({
                    "previous": "t3",
                    "carried": [comment("Check for None", Some("t2")), comment("And test it", Some("t3"))],
                    "answer": changes(vec![comment("And test it", Some("t3"))], None)
                }),
            ),
            old_review(5, "to_do", 40, json!({"previous": "t4", "carried": [comment("And test it", Some("t3"))]})),
        ]
    }

    /// Where `review` stands, once it's a review record.
    fn state(review: &ReviewTask) -> ReviewState {
        let status = match review.status {
            Status::Done => ReviewStatus::Closed,
            Status::Cancelled => ReviewStatus::Cancelled,
            _ => ReviewStatus::Open,
        };
        CodeReview {
            remote: None,
            id: ReviewId(1),
            title: String::new(),
            repo: None,
            on: ReviewOn::Ticket { ticket: TaskId(1) },
            reviewers: Vec::new(),
            requester: None,
            created_by: Actor::Operator,
            status,
            request: review.request().clone(),
            created: 0,
            updated: 0,
        }
        .state()
    }

    #[test]
    fn a_chain_of_four_follow_up_reviews_becomes_one_review_named_by_every_id() {
        let mut reviews = chain_of_four();
        let merged = merge_chains(&mut reviews, |_| true);
        assert_eq!(merged.kept, [TaskId(5)]);
        assert_eq!(merged.removed, [(TaskId(2), TaskId(5)), (TaskId(3), TaskId(5)), (TaskId(4), TaskId(5))]);
        // One review: the newest, named by the older ones' ids too.
        assert_eq!(reviews.iter().map(|review| review.id).collect::<Vec<_>>(), [TaskId(5)]);
        let review = &reviews[0];
        let request = review.request();
        assert_eq!((review.title.as_str(), review.created, request.summary.as_str()), ("Login fix 2", 10, "Round 2"));
        assert_eq!(state(review), ReviewState::WaitingOnReviewer);
        assert_eq!(request.aliases, [TaskId(2), TaskId(3), TaskId(4)]);
        assert_eq!(review.previous(), None);
        // Its comments are threads: resolved where a later round no longer carried them, outdated otherwise.
        let threads: Vec<(u64, &str, bool, bool)> = request
            .threads
            .iter()
            .map(|thread| (thread.id, thread.comments[0].text.as_str(), thread.resolved, thread.outdated))
            .collect();
        assert_eq!(
            threads,
            [
                (1, "Close", true, false),
                (2, "Check for None", true, false),
                (3, "Rename", true, false),
                (4, "And test it", false, true),
            ]
        );
        // The answers and the follow-ups are its timeline, in order.
        let changes = |threads: Vec<u64>| ReviewChange::Submitted {
            remote: None,
            verdict: Verdict::ChangesRequested,
            comment: None,
            threads,
            round: None,
        };
        let updated = ReviewChange::Updated { version: None, changed: vec![] };
        let said = |text: &str| ReviewChange::Comment { remote: None, text: text.into() };
        let timeline: Vec<(i64, ReviewChange)> =
            request.timeline.iter().map(|event| (event.at, event.what.clone())).collect();
        assert_eq!(
            timeline,
            [
                (10, ReviewChange::Requested { version: None }),
                (15, changes(vec![1, 2, 3])),
                (20, updated.clone()),
                (20, said("Round 3")),
                (25, changes(vec![4])),
                (30, updated.clone()),
                (30, said("Round 4")),
                (35, changes(vec![])),
                (40, updated.clone()),
                (40, said("Round 5")),
            ]
        );
        // Again changes nothing.
        let before = reviews.clone();
        assert_eq!(merge_chains(&mut reviews, |_| true), ChainsMerged::default());
        assert_eq!(reviews, before);
    }

    #[test]
    fn a_chain_that_ended_with_changes_requested_is_open_again_while_its_ticket_is() {
        let chain = || chain_of_four().into_iter().take(2).collect::<Vec<_>>();
        let mut reviews = chain();
        merge_chains(&mut reviews, |_| true);
        assert_eq!(state(&reviews[0]), ReviewState::ChangesRequested);
        // The last round's comments are open, not outdated: nothing changed since.
        let last = reviews[0].request().threads.last().unwrap();
        assert_eq!((last.comments[0].text.as_str(), last.resolved, last.outdated), ("And test it", false, false));

        // On a ticket that's over, it's closed.
        let mut reviews = chain();
        merge_chains(&mut reviews, |_| false);
        assert_eq!(state(&reviews[0]), ReviewState::Closed);
    }

    #[test]
    fn separate_reviews_of_a_ticket_stay_separate() {
        let approved = json!({"answer": {"verdict": {"type": "approved"}, "comment": "Good"}});
        let mut reviews = vec![old_review(2, "done", 10, approved), old_review(3, "to_do", 20, json!({}))];
        let merged = merge_chains(&mut reviews, |_| true);
        assert_eq!((merged.kept, merged.removed), (vec![TaskId(2), TaskId(3)], vec![]));
        assert_eq!(state(&reviews[0]), ReviewState::Approved);
        assert_eq!(
            reviews[0].request().timeline[1].what,
            ReviewChange::Submitted {
                remote: None,
                verdict: Verdict::Approved,
                comment: Some("Good".into()),
                threads: vec![],
                round: None
            }
        );
    }
}
