//! What reviewing a pull request here sends to GitHub: the outbox effects the review's changes
//! queue in the transaction that makes them, what an acknowledgement writes back (the ids GitHub
//! gave), and what the screen shows of what hasn't gone out. The sending itself is
//! `ar-github`'s.
//!
//! The operator's own comments, replies, verdicts and resolves go by themselves. A bot's or
//! agent's go only when it said they're for the operator (`Op::ForOperator`), as the operator's
//! (the token is theirs), without a prefix. Merging and closing are the operator's alone.
//! Everything is sent as it was written here; each body that goes ends with a hidden marker
//! (`<!-- agent-hub:<nonce> -->`), which is how a send that may have gone out already is found.

use ar_data::sync::{RemoteField, Unsent};
use ar_data::{Action, Actor as DataActor, Error, Reader, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::connection::{Connection, connection, repo_sync_off};
use crate::data::invalid;
use crate::model::{CommentThread, ReviewChange, ThreadComment, Verdict};
use crate::remote::{Host, RemoteId};
use crate::review::{CodeReview, ReviewId};
use crate::tasks::{Op, Tasks};

/// The connector, and so the outbox's name for GitHub.
pub const GITHUB: &str = "github";

pub const COMMENT: &str = "pr.comment";
pub const REVIEW: &str = "pr.review";
pub const REPLY: &str = "pr.thread.reply";
pub const RESOLVE: &str = "pr.thread.resolve";
pub const UNRESOLVE: &str = "pr.thread.unresolve";
pub const MERGE: &str = "pr.merge";
pub const CLOSE: &str = "pr.close";

const MARKER: &str = "<!-- agent-hub:";

/// `body` with the hidden marker for `nonce` after it.
pub fn with_marker(body: &str, nonce: &str) -> String {
    let marker = format!("{MARKER}{nonce} -->");
    if body.trim().is_empty() { marker } else { format!("{}\n\n{marker}", body.trim_end()) }
}

/// `text` without the hidden marker, and the nonce it carried.
pub fn split_marker(text: &str) -> (String, Option<String>) {
    let Some(start) = text.find(MARKER) else { return (text.to_owned(), None) };
    let rest = &text[start + MARKER.len()..];
    let Some(end) = rest.find("-->") else { return (text.to_owned(), None) };
    let nonce = rest[..end].trim().to_owned();
    let mut clean = String::from(text[..start].trim_end());
    clean.push_str(rest[end + 3..].trim_end());
    (clean.trim_end().to_owned(), Some(nonce))
}

/// Where on GitHub a push goes: the pull request, as it was when the change was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub review: ReviewId,
    /// The pull request's node id.
    pub pr: String,
    /// `owner/name`.
    pub scope: String,
    pub number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentPush {
    pub target: Target,
    pub nonce: String,
    pub body: String,
    /// When it was written here, which finds it again.
    pub at: i64,
}

/// A thread a review starts, on the lines GitHub names them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewThread {
    /// Its number here.
    pub n: u64,
    pub path: String,
    /// None for a whole file.
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    /// `LEFT` or `RIGHT`.
    pub side: String,
    pub start_side: Option<String>,
    pub body: String,
}

/// A reply to a thread, by its number here: its node id is read when it's sent, since a thread
/// started by the review before it has none until that goes out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub thread: u64,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewPush {
    pub target: Target,
    pub nonce: String,
    /// `APPROVE`, `REQUEST_CHANGES` or `COMMENT`.
    pub event: String,
    pub body: String,
    pub at: i64,
    /// The commit it was written on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub threads: Vec<NewThread>,
    pub replies: Vec<Reply>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyPush {
    pub target: Target,
    pub nonce: String,
    pub thread: u64,
    pub body: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatePush {
    pub target: Target,
    pub thread: u64,
    pub resolved: bool,
    /// What it was before this, here.
    pub was: bool,
}

/// A merge or a close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Land {
    pub target: Target,
    /// The commit that was merged, so a push in between isn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// Whether the change goes to GitHub: the operator's own does, and so does a bot's or agent's
/// that the operator asked to have posted. The rest stay here.
pub fn sent_to_host(actor: &crate::Actor, for_operator: bool) -> bool {
    for_operator || matches!(actor, crate::Actor::Operator)
}

pub(super) fn state_field(review: ReviewId, thread: u64) -> RemoteField {
    RemoteField::new::<CodeReview>(review.key(), format!("thread.{thread}.resolved"))
}

/// The connection a review on GitHub syncs through, if it's on for its repo.
pub fn linked(read: &Reader<'_>, review: &CodeReview) -> Result<Option<Connection>, Error> {
    let Some(remote) = review.remote.as_ref().filter(|remote| remote.host == Host::Github && remote.id.is_some())
    else {
        return Ok(None);
    };
    let off = repo_sync_off(read)?;
    Ok(connection(read, Host::Github)?.filter(|conn| {
        conn.on && conn.id == remote.connection && !review.repo.as_ref().is_some_and(|repo| off.contains(repo))
    }))
}

pub fn connection_on(read: &Reader<'_>, review: &CodeReview) -> Result<bool, Error> {
    Ok(linked(read, review)?.is_some())
}

fn require_connection(read: &Reader<'_>, review: &CodeReview) -> Result<(), Refused> {
    linked(read, review).map_err(invalid)?.map(|_| ()).ok_or_else(|| {
        Refused::NotAllowed(
            "Turn on GitHub for this repo in Settings → Integrations to act on its pull requests".into(),
        )
    })
}

fn target(review: &CodeReview) -> Result<Target, Refused> {
    let remote = review.remote.as_ref();
    Ok(Target {
        review: review.id,
        pr: remote.and_then(|remote| remote.id.clone()).ok_or_else(|| Refused::Invalid("No pull request".into()))?,
        scope: remote.and_then(|remote| remote.scope.clone()).unwrap_or_default(),
        number: review.request.hosted.as_ref().map_or(0, |pr| pr.number),
    })
}

fn nonce() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Refused> {
    serde_json::from_value(value).map_err(|error| Refused::Invalid(error.to_string()))
}

fn verdict_event(verdict: &Verdict) -> Option<&'static str> {
    match verdict {
        Verdict::Approved => Some("APPROVE"),
        Verdict::ChangesRequested => Some("REQUEST_CHANGES"),
        Verdict::Commented => Some("COMMENT"),
        _ => None,
    }
}

/// What a change added to a review.
struct Added<'a> {
    comments: Vec<(i64, &'a str)>,
    threads: Vec<&'a CommentThread>,
    replies: Vec<(u64, &'a ThreadComment)>,
    flips: Vec<(u64, bool, bool)>,
}

fn added<'a>(before: &CodeReview, after: &'a CodeReview) -> Added<'a> {
    let said = |review: &CodeReview| {
        review.request.timeline.iter().filter(|event| matches!(event.what, ReviewChange::Comment { .. })).count()
    };
    let comments = after
        .request
        .timeline
        .iter()
        .filter_map(|event| match &event.what {
            ReviewChange::Comment { text, .. } => Some((event.at, text.as_str())),
            _ => None,
        })
        .skip(said(before))
        .collect();
    let mut added = Added { comments, threads: Vec::new(), replies: Vec::new(), flips: Vec::new() };
    for thread in &after.request.threads {
        let Some(old) = before.request.thread(thread.id) else {
            added.threads.push(thread);
            continue;
        };
        added.replies.extend(thread.comments.iter().skip(old.comments.len()).map(|comment| (thread.id, comment)));
        if old.resolved != thread.resolved {
            added.flips.push((thread.id, thread.resolved, old.resolved));
        }
    }
    added
}

fn new_thread(thread: &CommentThread) -> NewThread {
    let side = |old: bool| if old { "LEFT" } else { "RIGHT" }.to_owned();
    let lines = thread.lines();
    NewThread {
        n: thread.id,
        path: thread.path.clone().unwrap_or_default(),
        line: lines.map(|lines| lines.line),
        start_line: lines.filter(|lines| lines.start_line != lines.line).map(|lines| lines.start_line),
        side: side(lines.map_or(thread.old_side, |lines| lines.old_side)),
        start_side: lines.filter(|lines| lines.start_line != lines.line).map(|lines| side(lines.start_old_side)),
        body: thread.comments.first().map_or_else(String::new, |comment| comment.text.clone()),
    }
}

/// Queues what `op` (made by `actor`) changed on a pull request from GitHub, from the reviews
/// as they were before it and after.
pub(crate) fn queue(
    tx: &mut Tx<'_>,
    before: &Tasks,
    after: &Tasks,
    op: &Op,
    actor: &crate::Actor,
) -> Result<(), Refused> {
    let for_operator = matches!(op, Op::ForOperator(_));
    let (Op::ReviewComment { id, .. } | Op::Answer { id, .. }) = op.unwrapped() else { return Ok(()) };
    let (Some(old), Some(new)) = (before.review(*id), after.review(*id)) else { return Ok(()) };
    if !new.on_github() {
        return Ok(());
    }
    let new_added = added(old, new);
    let sent = sent_to_host(actor, for_operator);
    if !sent {
        // A resolve that stays here is one the next pull takes back.
        if !new_added.flips.is_empty() {
            return Err(Refused::NotAllowed(
                "Resolving goes to GitHub: set for_operator, or leave it to the operator".into(),
            ));
        }
        return Ok(());
    }
    require_connection(&tx.read(), new)?;
    let target = target(new)?;
    let head = new.request.snapshot.as_ref().map(|snapshot| snapshot.head.clone());
    #[allow(clippy::single_match_else)] // Answer is a round; every other op is the same kind of comment
    match op.unwrapped() {
        Op::Answer { .. } => {
            let Some(event) = new.request.timeline.iter().rev().find_map(|event| match &event.what {
                ReviewChange::Submitted { verdict, comment, remote: None, .. } => {
                    Some((event.at, verdict, comment.clone().unwrap_or_default()))
                }
                _ => None,
            }) else {
                return Ok(());
            };
            let Some(kind) = verdict_event(event.1) else { return Ok(()) };
            let id = nonce();
            let push = ReviewPush {
                target: target.clone(),
                nonce: id,
                event: kind.into(),
                body: event.2,
                at: event.0,
                head,
                threads: new_added.threads.iter().map(|thread| new_thread(thread)).collect(),
                replies: new_added
                    .replies
                    .iter()
                    .map(|(thread, comment)| Reply { thread: *thread, body: comment.text.clone() })
                    .collect(),
            };
            tx.effect(GITHUB, REVIEW, json!(push));
        }
        _ => {
            for (at, text) in &new_added.comments {
                let push = CommentPush { target: target.clone(), nonce: nonce(), body: (*text).to_owned(), at: *at };
                tx.effect(GITHUB, COMMENT, json!(push));
            }
            // A thread started on a line outside a round goes as a review of its own.
            for thread in &new_added.threads {
                let push = ReviewPush {
                    target: target.clone(),
                    nonce: nonce(),
                    event: "COMMENT".into(),
                    body: String::new(),
                    at: thread.comments.first().map_or(0, |comment| comment.at),
                    head: head.clone(),
                    threads: vec![new_thread(thread)],
                    replies: Vec::new(),
                };
                tx.effect(GITHUB, REVIEW, json!(push));
            }
            for (thread, comment) in &new_added.replies {
                let push = ReplyPush {
                    target: target.clone(),
                    nonce: nonce(),
                    thread: *thread,
                    body: comment.text.clone(),
                    at: comment.at,
                };
                tx.effect(GITHUB, REPLY, json!(push));
            }
        }
    }
    for (thread, resolved, was) in new_added.flips {
        queue_state(tx, &target, thread, resolved, was)?;
    }
    Ok(())
}

fn queue_state(tx: &mut Tx<'_>, target: &Target, thread: u64, resolved: bool, was: bool) -> Result<(), Refused> {
    let field = state_field(target.review, thread);
    let edits = tx.unsent_field_edits(GITHUB, &field).map_err(invalid)?;
    let from = edits.last().map_or(json!(was), |last| last.value.clone());
    if from == json!(resolved) {
        return Ok(());
    }
    let push = StatePush { target: target.clone(), thread, resolved, was: from.as_bool().unwrap_or(was) };
    let kind = if resolved { RESOLVE } else { UNRESOLVE };
    tx.sync_field_effect(GITHUB, kind, json!(push), field, json!(resolved));
    Ok(())
}

/// What an effect of GitHub's is about, as a review shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub id: String,
    pub kind: String,
    pub failed: bool,
    pub running: bool,
    pub error: Option<String>,
    pub payload: Value,
}

/// What hasn't gone out from a review yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outgoing {
    pub rows: Vec<Waiting>,
}

/// How an item that's waiting to go out shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Sending,
    /// GitHub refused it, or it couldn't be sent: it stays here.
    NotSent,
}

impl Outgoing {
    pub fn of(read: &Reader<'_>, review: ReviewId) -> Result<Self, Error> {
        let key = review.key();
        let rows = read
            .unsent(GITHUB)?
            .into_iter()
            .filter(|row| row.effect.payload["target"]["review"].as_str() == Some(key.as_str()))
            .map(|Unsent { effect, error, failed, running }| Waiting {
                id: effect.id,
                kind: effect.kind,
                failed,
                running,
                error,
                payload: effect.payload,
            })
            .collect();
        Ok(Self { rows })
    }

    fn mark(row: &Waiting) -> Mark {
        if row.failed { Mark::NotSent } else { Mark::Sending }
    }

    fn about(&self, kind: &str) -> Option<&Waiting> {
        self.rows.iter().find(|row| row.kind == kind)
    }

    /// The merge that's waiting to go out, if there is one.
    pub fn merging(&self) -> Option<Mark> {
        self.about(MERGE).map(Self::mark)
    }

    pub fn closing(&self) -> Option<Mark> {
        self.about(CLOSE).map(Self::mark)
    }

    /// The conversation comment written at `at`.
    pub fn comment(&self, at: i64, text: &str) -> Option<Mark> {
        self.rows
            .iter()
            .find(|row| row.kind == COMMENT && row.payload["at"] == at && row.payload["body"] == text)
            .map(Self::mark)
    }

    /// A reply written at `at` in thread `thread`, or a thread (`at` none) its round or comment started.
    pub fn in_thread(&self, thread: u64, at: Option<i64>, text: &str) -> Option<Mark> {
        self.rows
            .iter()
            .find(|row| match row.kind.as_str() {
                REPLY => row.payload["thread"] == thread && Some(&row.payload["at"]) == at.map(Value::from).as_ref(),
                REVIEW => {
                    row.payload["replies"]
                        .as_array()
                        .is_some_and(|replies| replies.iter().any(|r| r["thread"] == thread && r["body"] == text))
                        || row.payload["threads"]
                            .as_array()
                            .is_some_and(|threads| threads.iter().any(|t| t["n"] == thread))
                }
                _ => false,
            })
            .map(Self::mark)
    }

    /// The round answered at `at`.
    pub fn round(&self, at: i64) -> Option<Mark> {
        self.rows.iter().find(|row| row.kind == REVIEW && row.payload["at"] == at).map(Self::mark)
    }

    pub fn failed(&self) -> impl Iterator<Item = &Waiting> {
        self.rows.iter().filter(|row| row.failed)
    }
}

/// What waits to go out of every review, by review.
pub fn all_outgoing(read: &Reader<'_>) -> Result<std::collections::BTreeMap<ReviewId, Outgoing>, Error> {
    let mut all = std::collections::BTreeMap::<ReviewId, Outgoing>::new();
    for Unsent { effect, error, failed, running } in read.unsent(GITHUB)? {
        let Some(review) = effect.payload["target"]["review"].as_str().and_then(|key| key.parse().ok()) else {
            continue;
        };
        all.entry(review).or_default().rows.push(Waiting {
            id: effect.id,
            kind: effect.kind,
            failed,
            running,
            error,
            payload: effect.payload,
        });
    }
    Ok(all)
}

/// The kinds a view of what waits to go out follows.
pub const KINDS: &[&str] = &[Unsent::KIND];

/// Where thread `n` of `review` is on GitHub, read when a push is sent.
pub fn thread_remote(review: &CodeReview, n: u64) -> Option<String> {
    review.request.thread(n)?.remote.as_ref()?.id.clone()
}

/// The merge method GitHub's repository settings allow, as the wire names it: squash where it
/// can, else a merge commit, else a rebase.
pub fn merge_method(squash: bool, merge: bool, rebase: bool) -> Option<&'static str> {
    if squash {
        Some("SQUASH")
    } else if merge {
        Some("MERGE")
    } else if rebase {
        Some("REBASE")
    } else {
        None
    }
}

/// Actions on what's sent to GitHub: the operator's, and what the connector acknowledges.
#[derive(Debug)]
pub enum GithubEditAction {
    Retry {
        id: String,
    },
    Discard {
        id: String,
    },
    /// Merges the pull request of `review` on GitHub (the operator's alone).
    Merge {
        review: ReviewId,
    },
    Close {
        review: ReviewId,
    },
    CommentSent {
        push: CommentPush,
        remote: RemoteId,
    },
    ReplySent {
        push: ReplyPush,
        remote: RemoteId,
    },
    /// The round, each thread it started (its node and its first comment), and each reply, in the push's order.
    ReviewSent {
        push: ReviewPush,
        round: RemoteId,
        threads: Vec<(u64, RemoteId, RemoteId)>,
        replies: Vec<RemoteId>,
    },
    StateSent {
        id: String,
        push: StatePush,
    },
    /// A merge or a close went out; the next pull is what changes the review.
    Landed {
        review: ReviewId,
    },
}

impl Action for GithubEditAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Retry { .. } => "github.retry",
            Self::Discard { .. } => "github.discard",
            Self::Merge { .. } => "github.merge",
            Self::Close { .. } => "github.close",
            _ => "github.sent",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let acknowledging =
            !matches!(self, Self::Retry { .. } | Self::Discard { .. } | Self::Merge { .. } | Self::Close { .. });
        let allowed = if acknowledging {
            matches!(tx.actor(), DataActor::Connector { name } if name == GITHUB)
        } else {
            matches!(tx.actor(), DataActor::Operator | DataActor::App)
        };
        if !allowed {
            return Err(Refused::NotAllowed("This GitHub action isn't available to this actor".into()));
        }
        // What goes out is read back at once, which is what ties it to what GitHub made of it.
        let sent = match self {
            Self::CommentSent { push, .. } => Some(push.target.review),
            Self::ReplySent { push, .. } => Some(push.target.review),
            Self::ReviewSent { push, .. } => Some(push.target.review),
            Self::StateSent { push, .. } => Some(push.target.review),
            Self::Landed { review } => Some(*review),
            _ => None,
        };
        if let Some(review) = sent {
            tx.put(&super::reviews::RefreshReview { review, at: tx.now() });
        }
        match self {
            Self::Retry { id } => tx.retry_unsent(GITHUB, id),
            Self::Discard { id } => discard(tx, id),
            Self::Merge { review } => land(tx, *review, MERGE),
            Self::Close { review } => land(tx, *review, CLOSE),
            Self::CommentSent { push, remote } => edit(tx, push.target.review, |review| {
                for event in &mut review.request.timeline {
                    if let ReviewChange::Comment { text, remote: saved @ None } = &mut event.what
                        && event.at == push.at
                        && *text == push.body
                    {
                        *saved = Some(remote.clone());
                        return true;
                    }
                }
                false
            }),
            Self::ReplySent { push, remote } => {
                edit(tx, push.target.review, |review| reply_sent(review, push.thread, &push.body, remote))
            }
            Self::ReviewSent { push, round, threads, replies } => edit(tx, push.target.review, |review| {
                let mut changed = false;
                for event in &mut review.request.timeline {
                    if let ReviewChange::Submitted { remote: saved @ None, .. } = &mut event.what
                        && event.at == push.at
                    {
                        *saved = Some(round.clone());
                        changed = true;
                        break;
                    }
                }
                for (n, node, first) in threads {
                    if let Some(thread) = review.request.threads.iter_mut().find(|thread| thread.id == *n)
                        && thread.remote.is_none()
                    {
                        thread.remote = Some(node.clone());
                        if let Some(comment) = thread.comments.first_mut() {
                            comment.remote = Some(first.clone());
                        }
                        changed = true;
                    }
                }
                for (reply, remote) in push.replies.iter().zip(replies) {
                    changed |= reply_sent(review, reply.thread, &reply.body, remote);
                }
                changed
            }),
            Self::StateSent { id, push } => tx.supersede_field_edits(&state_field(push.target.review, push.thread), id),
            Self::Landed { .. } => Ok(()),
        }
    }
}

fn reply_sent(review: &mut CodeReview, thread: u64, body: &str, remote: &RemoteId) -> bool {
    let Some(thread) = review.request.threads.iter_mut().find(|candidate| candidate.id == thread) else {
        return false;
    };
    let Some(comment) = thread.comments.iter_mut().find(|comment| comment.remote.is_none() && comment.text == body)
    else {
        return false;
    };
    comment.remote = Some(remote.clone());
    true
}

/// Changes review `id` in place when `change` says it did, and keeps it.
fn edit(tx: &mut Tx<'_>, id: ReviewId, change: impl FnOnce(&mut CodeReview) -> bool) -> Result<(), Refused> {
    let Some(mut review) = crate::data::review(&tx.read(), id).map_err(invalid)? else { return Ok(()) };
    if change(&mut review) {
        tx.put(&review);
    }
    Ok(())
}

fn land(tx: &mut Tx<'_>, id: ReviewId, kind: &str) -> Result<(), Refused> {
    let review = crate::data::review(&tx.read(), id)
        .map_err(invalid)?
        .ok_or_else(|| Refused::NotFound("This pull request is gone".into()))?;
    if !review.on_github() {
        return Err(Refused::Invalid(format!("{} isn't a pull request on GitHub", review.key())));
    }
    if !review.is_open() {
        return Err(Refused::Invalid(format!("{} is {}", review.key(), review.state().label().to_lowercase())));
    }
    require_connection(&tx.read(), &review)?;
    let waiting = Outgoing::of(&tx.read(), id).map_err(invalid)?;
    if waiting.merging().is_some() || waiting.closing().is_some() {
        return Err(Refused::NotAllowed(format!("{} is already being merged or closed", review.key())));
    }
    let push =
        Land { target: target(&review)?, head: review.request.snapshot.as_ref().map(|snapshot| snapshot.head.clone()) };
    tx.effect(GITHUB, kind, json!(push));
    Ok(())
}

fn discard(tx: &mut Tx<'_>, id: &str) -> Result<(), Refused> {
    let unsent = tx
        .read()
        .unsent_effect(GITHUB, id)
        .map_err(invalid)?
        .ok_or_else(|| Refused::NotFound("This change is no longer waiting".into()))?;
    if unsent.running {
        return Err(Refused::NotAllowed("This change is being sent. Try again once it finishes".into()));
    }
    if matches!(unsent.effect.kind.as_str(), RESOLVE | UNRESOLVE) {
        let push: StatePush = decode(unsent.effect.payload)?;
        let field = state_field(push.target.review, push.thread);
        let others = tx.unsent_field_edits(GITHUB, &field).map_err(invalid)?;
        // What was said stays; a resolve goes back to what it was, unless another one followed it.
        if others.len() == 1
            && let Some(mut review) = crate::data::review(&tx.read(), push.target.review).map_err(invalid)?
            && let Some(thread) = review.request.threads.iter_mut().find(|thread| thread.id == push.thread)
            && thread.resolved == push.resolved
        {
            thread.resolved = push.was;
            tx.put(&review);
        }
    }
    // Words that didn't go stay in the review, marked as not sent.
    tx.discard_unsent(GITHUB, id)
}

/// Whether an unsent effect is one a toast offers to retry.
pub fn describe(kind: &str, payload: &Value) -> String {
    let number = payload["target"]["number"].as_u64().map_or_else(String::new, |n| format!(" #{n}"));
    match kind {
        MERGE => format!("merge{number}"),
        CLOSE => format!("close{number}"),
        COMMENT => format!("comment on{number}"),
        REVIEW => format!("send your review of{number}"),
        REPLY => format!("reply on{number}"),
        RESOLVE => format!("resolve a thread on{number}"),
        UNRESOLVE => format!("reopen a thread on{number}"),
        other => other.to_owned(),
    }
}
