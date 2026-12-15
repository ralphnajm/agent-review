//! What reviewing a pull request here sends to GitHub: GraphQL mutations on node ids, as the
//! connected account (a bot's or agent's words that the operator asked to post go as theirs,
//! with no prefix). Every body that goes ends with a hidden marker (`<!-- agent-hub:<nonce> -->`)
//! so that a send that went out before its answer was written is found, never sent twice.

use std::time::Duration;

use ar_data::Effect;
use ar_data::sync::{Context, Outcome, SyncError};
use ar_http::Request;
use ar_tasks::hosted::github_edits::{
    CommentPush, GithubEditAction, Land, ReplyPush, ReviewPush, StatePush, Target, linked, merge_method, split_marker,
    thread_remote, with_marker,
};
use ar_tasks::{CodeReview, RemoteId};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{API, Failure, GithubConnector};

const LIMITED: &str = "GitHub rate limit reached";
const NO_WRITE: &str = "Needs write access to pull requests";

const FIND_COMMENT: &str = "query FindComment($id: ID!) { node(id: $id) { ... on PullRequest {
  comments(last: 100) { nodes { id url body } } } } }";
const FIND_REPLY: &str = "query FindReply($id: ID!) { node(id: $id) { ... on PullRequestReviewThread {
  comments(last: 100) { nodes { id url body } } } } }";
const FIND_REVIEW: &str = "query FindReview($id: ID!) { node(id: $id) { ... on PullRequest {
  reviews(last: 50) { nodes { id url body state viewerDidAuthor } }
  reviewThreads(last: 100) { nodes { id path comments(first: 50) { nodes { id url body pullRequestReview { id } } } } } } } }";
const THREAD_STATE: &str =
    "query ThreadState($id: ID!) { node(id: $id) { ... on PullRequestReviewThread { isResolved } } }";
const PULL_STATE: &str = "query PullState($id: ID!, $owner: String!, $name: String!) {
  node(id: $id) { ... on PullRequest { state merged headRefOid } }
  repository(owner: $owner, name: $name) { squashMergeAllowed mergeCommitAllowed rebaseMergeAllowed } }";

const ADD_COMMENT: &str = "mutation AddComment($input: AddCommentInput!) {
  addComment(input: $input) { commentEdge { node { id url } } } }";
const ADD_REVIEW: &str = "mutation AddReview($input: AddPullRequestReviewInput!) {
  addPullRequestReview(input: $input) { pullRequestReview { id url } } }";
const ADD_FILE_THREAD: &str = "mutation AddThread($input: AddPullRequestReviewThreadInput!) {
  addPullRequestReviewThread(input: $input) { thread { id } } }";
const ADD_REPLY: &str = "mutation AddReply($input: AddPullRequestReviewThreadReplyInput!) {
  addPullRequestReviewThreadReply(input: $input) { comment { id url } } }";
const SUBMIT: &str = "mutation Submit($input: SubmitPullRequestReviewInput!) {
  submitPullRequestReview(input: $input) { pullRequestReview { id url } } }";
const DELETE_REVIEW: &str = "mutation DeleteReview($input: DeletePullRequestReviewInput!) {
  deletePullRequestReview(input: $input) { clientMutationId } }";
const RESOLVE: &str = "mutation Resolve($input: ResolveReviewThreadInput!) {
  resolveReviewThread(input: $input) { thread { id isResolved } } }";
const UNRESOLVE: &str = "mutation Unresolve($input: UnresolveReviewThreadInput!) {
  unresolveReviewThread(input: $input) { thread { id isResolved } } }";
const CLOSE: &str = "mutation Close($input: ClosePullRequestInput!) {
  closePullRequest(input: $input) { pullRequest { id state } } }";
const MERGE: &str = "mutation Merge($input: MergePullRequestInput!) {
  mergePullRequest(input: $input) { pullRequest { id state merged } } }";

/// Why a step didn't give the data it was after: the outcome the effect ends with, or an error
/// the engine retries or pauses on.
enum Stop {
    Done(Outcome),
    Error(SyncError),
}

impl From<SyncError> for Stop {
    fn from(error: SyncError) -> Self {
        Self::Error(error)
    }
}

impl From<ar_data::Error> for Stop {
    fn from(error: ar_data::Error) -> Self {
        Self::Error(SyncError::Failed(error.to_string()))
    }
}

fn rejected(message: impl Into<String>) -> Stop {
    Stop::Done(Outcome::Rejected { message: message.into() })
}

fn payload<T: DeserializeOwned>(effect: &Effect) -> Result<T, Stop> {
    serde_json::from_value(effect.payload.clone()).map_err(|_| rejected("Unrecognized GitHub change"))
}

/// One comment of GitHub's, as a lookup found it.
struct Seen {
    remote: RemoteId,
    body: String,
}

struct Sender<'a> {
    connector: &'a GithubConnector,
    token: &'a str,
    ctx: &'a Context<'a>,
    effect: &'a Effect,
}

impl Sender<'_> {
    /// Runs a GraphQL operation and gives its `data`.
    fn graphql(&self, name: &str, query: &str, variables: &Value) -> Result<Value, Stop> {
        let request = Request::post_json(
            format!("{API}/graphql"),
            &json!({"operationName": name, "query": query, "variables": variables}),
        );
        let response = self.connector.send(self.token, request).map_err(|failure| match failure {
            Failure::Rejected(_) => Stop::Error(SyncError::NeedsSignIn),
            Failure::Unreachable(ar_http::Error::Offline(_)) => Stop::Error(SyncError::Offline),
            Failure::Unreachable(error) => Stop::Error(SyncError::Failed(error.to_string())),
            Failure::RateLimited(delay) => Stop::Done(Outcome::RetryAfter { delay, message: LIMITED.into() }),
        })?;
        let reason = response.reason(self.token);
        if response.status == 429 {
            let delay = Duration::from_secs(response.retry_after.unwrap_or(60));
            return Err(Stop::Done(Outcome::RetryAfter { delay, message: LIMITED.into() }));
        }
        if response.status >= 500 || matches!(response.status, 408 | 425) {
            return Err(Stop::Error(SyncError::Failed(format!("GitHub answered: {reason}"))));
        }
        let body: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
        if let Some(errors) = body["errors"].as_array().filter(|errors| !errors.is_empty()) {
            let first = &errors[0];
            let message = ar_http::redact(first["message"].as_str().unwrap_or("GitHub refused it"), self.token);
            let kind = first["type"].as_str().unwrap_or_default();
            return Err(if kind == "RATE_LIMITED" || message.to_ascii_lowercase().contains("rate limit") {
                Stop::Done(Outcome::RetryAfter { delay: Duration::from_secs(60), message: LIMITED.into() })
            } else if message.contains("Resource not accessible") {
                rejected(NO_WRITE)
            } else {
                rejected(message)
            });
        }
        if !response.ok() {
            return Err(if response.status == 403 && response.header("x-ratelimit-remaining") == Some("0") {
                Stop::Done(Outcome::RetryAfter { delay: Duration::from_secs(60), message: LIMITED.into() })
            } else {
                rejected(reason)
            });
        }
        if body["data"].is_null() {
            return Err(Stop::Error(SyncError::Failed("GitHub's answer wasn't understood".into())));
        }
        Ok(body["data"].clone())
    }

    /// The review as it is now, if it's still the pull request the push was made for and the
    /// connection is on.
    fn review(&self, target: &Target) -> Result<CodeReview, Stop> {
        let found = self.ctx.read(|read| {
            let Some(review) = ar_tasks::data::review(read, target.review)? else { return Ok(None) };
            let same = review.remote.as_ref().and_then(|remote| remote.id.as_deref()) == Some(target.pr.as_str());
            Ok(if same && linked(read, &review)?.is_some() { Some(review) } else { None })
        })?;
        found.ok_or_else(|| rejected("This pull request no longer syncs through this GitHub connection"))
    }

    fn comments(nodes: &Value) -> Vec<Seen> {
        nodes
            .as_array()
            .into_iter()
            .flatten()
            .map(|node| Seen {
                remote: RemoteId {
                    id: node["id"].as_str().map(str::to_owned),
                    url: node["url"].as_str().map(str::to_owned),
                },
                body: node["body"].as_str().unwrap_or_default().to_owned(),
            })
            .collect()
    }

    fn marked<'s>(seen: &'s [Seen], nonce: &str) -> Option<&'s Seen> {
        let marker = with_marker("", nonce);
        seen.iter().rev().find(|seen| seen.body.contains(&marker))
    }

    fn comment(&self, push: &CommentPush) -> Result<Outcome, Stop> {
        self.review(&push.target)?;
        let data = self.graphql("FindComment", FIND_COMMENT, &json!({"id": push.target.pr}))?;
        let seen = Self::comments(&data["node"]["comments"]["nodes"]);
        let (remote, outcome) = if let Some(found) = Self::marked(&seen, &push.nonce) {
            (found.remote.clone(), Outcome::AlreadyApplied)
        } else {
            let input = json!({"subjectId": push.target.pr, "body": with_marker(&push.body, &push.nonce)});
            let data = self.graphql("AddComment", ADD_COMMENT, &json!({"input": input}))?;
            let node = &data["addComment"]["commentEdge"]["node"];
            let remote =
                RemoteId { id: node["id"].as_str().map(str::to_owned), url: node["url"].as_str().map(str::to_owned) };
            (remote, Outcome::Done)
        };
        self.ack(&GithubEditAction::CommentSent { push: push.clone(), remote })?;
        Ok(outcome)
    }

    fn reply(&self, push: &ReplyPush) -> Result<Outcome, Stop> {
        let review = self.review(&push.target)?;
        let thread = thread_remote(&review, push.thread)
            .ok_or_else(|| rejected("The thread this answers isn't on GitHub (yet)"))?;
        let data = self.graphql("FindReply", FIND_REPLY, &json!({"id": thread}))?;
        let seen = Self::comments(&data["node"]["comments"]["nodes"]);
        let (remote, outcome) = if let Some(found) = Self::marked(&seen, &push.nonce) {
            (found.remote.clone(), Outcome::AlreadyApplied)
        } else {
            let input = json!({"pullRequestReviewThreadId": thread, "body": with_marker(&push.body, &push.nonce)});
            let data = self.graphql("AddReply", ADD_REPLY, &json!({"input": input}))?;
            let node = &data["addPullRequestReviewThreadReply"]["comment"];
            let remote =
                RemoteId { id: node["id"].as_str().map(str::to_owned), url: node["url"].as_str().map(str::to_owned) };
            (remote, Outcome::Done)
        };
        self.ack(&GithubEditAction::ReplySent { push: push.clone(), remote })?;
        Ok(outcome)
    }

    /// The round of ours with `nonce` (its id and url, and whether it's still pending), and
    /// every comment in the pull request's threads, with its thread and its review.
    fn find_review(&self, target: &Target, nonce: &str) -> Result<Option<Found>, Stop> {
        let data = self.graphql("FindReview", FIND_REVIEW, &json!({"id": target.pr}))?;
        let marker = with_marker("", nonce);
        let Some(round) = data["node"]["reviews"]["nodes"].as_array().into_iter().flatten().rev().find(|node| {
            node["viewerDidAuthor"] != json!(false) && node["body"].as_str().unwrap_or("").contains(&marker)
        }) else {
            return Ok(None);
        };
        let id = round["id"].as_str().unwrap_or_default().to_owned();
        let mut comments = Vec::new();
        for thread in data["node"]["reviewThreads"]["nodes"].as_array().into_iter().flatten() {
            for (index, comment) in thread["comments"]["nodes"].as_array().into_iter().flatten().enumerate() {
                if comment["pullRequestReview"]["id"].as_str() == Some(id.as_str()) {
                    comments.push(FoundComment {
                        thread: thread["id"].as_str().unwrap_or_default().to_owned(),
                        path: thread["path"].as_str().unwrap_or_default().to_owned(),
                        first: index == 0,
                        remote: RemoteId {
                            id: comment["id"].as_str().map(str::to_owned),
                            url: comment["url"].as_str().map(str::to_owned),
                        },
                        body: split_marker(comment["body"].as_str().unwrap_or_default()).0.trim().to_owned(),
                    });
                }
            }
        }
        Ok(Some(Found {
            round: RemoteId { id: Some(id), url: round["url"].as_str().map(str::to_owned) },
            pending: round["state"] == "PENDING",
            comments,
        }))
    }

    fn review_push(&self, push: &ReviewPush) -> Result<Outcome, Stop> {
        let review = self.review(&push.target)?;
        if let Some(found) = self.find_review(&push.target, &push.nonce)? {
            if !found.pending {
                self.ack_review(push, &review, found)?;
                return Ok(Outcome::AlreadyApplied);
            }
            // Something of ours that stopped half way: others can't see it.
            self.graphql("DeleteReview", DELETE_REVIEW, &json!({"input": {"pullRequestReviewId": found.round.id}}))?;
        }
        let line_threads: Vec<Value> = push
            .threads
            .iter()
            .filter_map(|thread| {
                let line = thread.line?;
                let mut draft = json!({"path": thread.path, "body": thread.body, "line": line, "side": thread.side});
                if let (Some(start), Some(side)) = (thread.start_line, &thread.start_side) {
                    draft["startLine"] = json!(start);
                    draft["startSide"] = json!(side);
                }
                Some(draft)
            })
            .collect();
        let mut input = json!({
            "pullRequestId": push.target.pr, "body": with_marker("", &push.nonce), "threads": line_threads,
        });
        if let Some(head) = &push.head {
            input["commitOID"] = json!(head);
        }
        let data = self.graphql("AddReview", ADD_REVIEW, &json!({"input": input}))?;
        let id = data["addPullRequestReview"]["pullRequestReview"]["id"].as_str().unwrap_or_default().to_owned();
        let sent = self.fill_review(push, &review, &id);
        if let Err(Stop::Done(Outcome::Rejected { .. })) = &sent {
            // A refusal leaves nothing half sent.
            let _ = self.graphql("DeleteReview", DELETE_REVIEW, &json!({"input": {"pullRequestReviewId": id}}));
        }
        sent?;
        let found = self
            .find_review(&push.target, &push.nonce)?
            .ok_or_else(|| Stop::Error(SyncError::Failed("GitHub's answer to the review wasn't understood".into())))?;
        self.ack_review(push, &review, found)?;
        Ok(Outcome::Done)
    }

    /// Adds what the pending review `id` still lacks and submits it.
    fn fill_review(&self, push: &ReviewPush, review: &CodeReview, id: &str) -> Result<(), Stop> {
        for thread in push.threads.iter().filter(|thread| thread.line.is_none()) {
            let input = json!({
                "pullRequestReviewId": id, "path": thread.path, "body": thread.body, "subjectType": "FILE",
            });
            self.graphql("AddThread", ADD_FILE_THREAD, &json!({"input": input}))?;
        }
        for reply in &push.replies {
            let thread = thread_remote(review, reply.thread)
                .ok_or_else(|| rejected("A thread this answers isn't on GitHub (yet)"))?;
            let input = json!({"pullRequestReviewId": id, "pullRequestReviewThreadId": thread, "body": reply.body});
            self.graphql("AddReply", ADD_REPLY, &json!({"input": input}))?;
        }
        let input = json!({
            "pullRequestReviewId": id, "event": push.event, "body": with_marker(&push.body, &push.nonce),
        });
        self.graphql("Submit", SUBMIT, &json!({"input": input}))?;
        Ok(())
    }

    fn ack_review(&self, push: &ReviewPush, review: &CodeReview, found: Found) -> Result<(), Stop> {
        let mut used = vec![false; found.comments.len()];
        let mut threads = Vec::new();
        for thread in &push.threads {
            let at = found.comments.iter().enumerate().position(|(index, comment)| {
                !used[index] && comment.first && comment.path == thread.path && comment.body == thread.body.trim()
            });
            if let Some(index) = at {
                used[index] = true;
                let comment = &found.comments[index];
                threads.push((
                    thread.n,
                    RemoteId { id: Some(comment.thread.clone()), url: comment.remote.url.clone() },
                    comment.remote.clone(),
                ));
            }
        }
        let mut replies = Vec::new();
        for reply in &push.replies {
            let node = thread_remote(review, reply.thread);
            let at = found.comments.iter().enumerate().position(|(index, comment)| {
                !used[index] && Some(&comment.thread) == node.as_ref() && comment.body == reply.body.trim()
            });
            replies.push(match at {
                Some(index) => {
                    used[index] = true;
                    found.comments[index].remote.clone()
                }
                None => RemoteId::default(),
            });
        }
        self.ack(&GithubEditAction::ReviewSent { push: push.clone(), round: found.round, threads, replies })
    }

    fn state(&self, effect: &Effect, push: &StatePush) -> Result<Outcome, Stop> {
        let review = self.review(&push.target)?;
        let thread = thread_remote(&review, push.thread).ok_or_else(|| rejected("The thread isn't on GitHub (yet)"))?;
        let data = self.graphql("ThreadState", THREAD_STATE, &json!({"id": thread}))?;
        let outcome = if data["node"]["isResolved"] == json!(push.resolved) {
            Outcome::AlreadyApplied
        } else if push.resolved {
            self.graphql("Resolve", RESOLVE, &json!({"input": {"threadId": thread}}))?;
            Outcome::Done
        } else {
            self.graphql("Unresolve", UNRESOLVE, &json!({"input": {"threadId": thread}}))?;
            Outcome::Done
        };
        self.ack(&GithubEditAction::StateSent { id: effect.id.clone(), push: push.clone() })?;
        Ok(outcome)
    }

    fn close(&self, land: &Land) -> Result<Outcome, Stop> {
        self.review(&land.target)?;
        let state = self.pull_state(&land.target)?;
        let outcome = if state.0 == "OPEN" {
            self.graphql("Close", CLOSE, &json!({"input": {"pullRequestId": land.target.pr}}))?;
            Outcome::Done
        } else {
            Outcome::AlreadyApplied
        };
        self.ack(&GithubEditAction::Landed { review: land.target.review })?;
        Ok(outcome)
    }

    /// Merges it as the repository allows: squashed where it can be, else a merge commit, else a rebase.
    fn merge(&self, land: &Land) -> Result<Outcome, Stop> {
        self.review(&land.target)?;
        let (state, allowed) = self.pull_state(&land.target)?;
        let outcome = match state.as_str() {
            "MERGED" => Outcome::AlreadyApplied,
            "CLOSED" => return Err(rejected("The pull request was closed on GitHub")),
            _ => {
                let method = merge_method(allowed.0, allowed.1, allowed.2)
                    .ok_or_else(|| rejected("This repository allows no way to merge a pull request"))?;
                let mut input = json!({"pullRequestId": land.target.pr, "mergeMethod": method});
                if let Some(head) = &land.head {
                    input["expectedHeadOid"] = json!(head);
                }
                self.graphql("Merge", MERGE, &json!({"input": input}))?;
                Outcome::Done
            }
        };
        self.ack(&GithubEditAction::Landed { review: land.target.review })?;
        Ok(outcome)
    }

    /// The pull request's state, and which merge methods its repository allows (squash, merge, rebase).
    fn pull_state(&self, target: &Target) -> Result<(String, (bool, bool, bool)), Stop> {
        let (owner, name) = target.scope.split_once('/').unwrap_or_default();
        let data = self.graphql("PullState", PULL_STATE, &json!({"id": target.pr, "owner": owner, "name": name}))?;
        let repository = &data["repository"];
        let state = if data["node"]["merged"] == json!(true) {
            "MERGED".to_owned()
        } else {
            data["node"]["state"].as_str().unwrap_or("OPEN").to_owned()
        };
        let allowed = |key: &str| repository[key].as_bool().unwrap_or(false);
        Ok((state, (allowed("squashMergeAllowed"), allowed("mergeCommitAllowed"), allowed("rebaseMergeAllowed"))))
    }

    fn ack(&self, action: &GithubEditAction) -> Result<(), Stop> {
        self.ctx.apply_effect(self.effect, action)?;
        Ok(())
    }
}

struct Found {
    round: RemoteId,
    pending: bool,
    comments: Vec<FoundComment>,
}

struct FoundComment {
    thread: String,
    path: String,
    first: bool,
    remote: RemoteId,
    body: String,
}

impl GithubConnector {
    /// Sends one effect of the outbox.
    pub(super) fn push_effect(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        let Some((token, from_cli)) = self.token() else { return Err(SyncError::NeedsSignIn) };
        if let Some(Failure::RateLimited(delay)) = self.rate_limit() {
            return Ok(Outcome::RetryAfter { delay, message: LIMITED.into() });
        }
        let sender = Sender { connector: self, token: &token, ctx, effect };
        let sent = match effect.kind.as_str() {
            "pr.comment" => payload(effect).and_then(|push| sender.comment(&push)),
            "pr.review" => payload(effect).and_then(|push| sender.review_push(&push)),
            "pr.thread.reply" => payload(effect).and_then(|push| sender.reply(&push)),
            "pr.thread.resolve" | "pr.thread.unresolve" => payload(effect).and_then(|push| sender.state(effect, &push)),
            "pr.close" => payload(effect).and_then(|land| sender.close(&land)),
            "pr.merge" => payload(effect).and_then(|land| sender.merge(&land)),
            _ => Err(rejected("Unrecognized GitHub change")),
        };
        match sent {
            Ok(outcome) | Err(Stop::Done(outcome)) => Ok(outcome),
            Err(Stop::Error(SyncError::NeedsSignIn)) => {
                if from_cli {
                    *self.cli_cache() = None;
                }
                Err(SyncError::NeedsSignIn)
            }
            Err(Stop::Error(error)) => Err(error),
        }
    }
}
