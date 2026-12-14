//! Typed responses to the REST list and the GraphQL read of one pull request.

use std::collections::BTreeMap;

use ar_tasks::hosted::PulledPerson;
use ar_tasks::hosted::reviews::{PulledReview, PulledReviewComment, PulledRound, PulledThread};
use ar_tasks::model::{MergeCommit, Verdict};
use ar_tasks::review::ReviewChecks;
use ar_tasks::{Account, RemoteId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Listed {
    pub number: u64,
    pub updated_at: String,
    pub state: String,
    // These can change independently of the PR's updatedAt (e.g. a push to its base).
    head: ListedTip,
    base: ListedTip,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct ListedTip {
    sha: String,
    #[serde(rename = "ref")]
    branch: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Person {
    id: Option<String>,
    login: String,
    name: Option<String>,
    email: Option<String>,
    url: String,
    avatar_url: Option<String>,
}

struct People<'a> {
    viewer: &'a Account,
    others: BTreeMap<String, PulledPerson>,
}

impl People<'_> {
    fn add(&mut self, person: Person) -> String {
        if self.viewer.login.as_ref().is_some_and(|viewer| viewer.eq_ignore_ascii_case(&person.login)) {
            return self.viewer.id.clone();
        }
        let id = person.id.unwrap_or_else(|| person.login.to_ascii_lowercase());
        self.others.insert(
            id.clone(),
            PulledPerson {
                id: id.clone(),
                name: person.name.filter(|name| !name.is_empty()).unwrap_or_else(|| person.login.clone()),
                login: Some(person.login),
                email: person.email.filter(|email| !email.is_empty()),
                avatar: person.avatar_url,
                url: Some(person.url),
            },
        );
        id
    }
}

#[derive(Debug, Deserialize)]
struct Nodes<T> {
    nodes: Option<Vec<Option<T>>>,
}

fn nodes<T>(connection: Option<Nodes<T>>) -> impl Iterator<Item = T> {
    connection.and_then(|connection| connection.nodes).into_iter().flatten().flatten()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    id: String,
    number: u64,
    url: String,
    title: String,
    body: String,
    state: String,
    is_draft: bool,
    created_at: String,
    updated_at: String,
    author: Option<Person>,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    base_ref_oid: String,
    merge_commit: Option<Commit>,
    merged_at: Option<String>,
    review_decision: Option<String>,
    status_check_rollup: Option<State>,
    assignees: Option<Nodes<Person>>,
    review_requests: Option<Nodes<Requested>>,
    latest_opinionated_reviews: Option<Nodes<State>>,
    reviews: Option<Nodes<Round>>,
    review_threads: Option<Nodes<Thread>>,
    comments: Option<Nodes<Comment>>,
}

#[derive(Debug, Deserialize)]
struct State {
    state: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Requested {
    requested_reviewer: Option<RequestedReviewer>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
enum RequestedReviewer {
    User(Person),
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    oid: String,
    message_headline: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Round {
    id: String,
    url: String,
    body: String,
    author: Option<Person>,
    state: String,
    submitted_at: Option<String>,
    created_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    path: String,
    line: Option<u32>,
    start_line: Option<u32>,
    original_line: Option<u32>,
    original_start_line: Option<u32>,
    diff_side: String,
    start_diff_side: Option<String>,
    is_resolved: bool,
    is_outdated: bool,
    comments: Option<Nodes<Comment>>,
}

#[derive(Debug, Deserialize)]
struct Id {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    id: String,
    url: String,
    body: String,
    author: Option<Person>,
    created_at: String,
    state: Option<String>,
    pull_request_review: Option<Id>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    pull_request: Option<PullRequest>,
}

#[derive(Debug, Deserialize)]
struct Data {
    repository: Option<Repository>,
}

#[derive(Debug, Deserialize)]
pub struct Graph {
    data: Option<Data>,
    #[serde(default)]
    errors: Vec<GraphError>,
}

#[derive(Debug, Deserialize)]
struct GraphError {
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReviewNodes {
    data: Option<NodeData>,
    #[serde(default)]
    errors: Vec<GraphError>,
}

#[derive(Debug, Deserialize)]
struct NodeData {
    nodes: Vec<Option<Id>>,
}

impl ReviewNodes {
    pub fn found(self, expected: usize) -> Option<impl Iterator<Item = bool>> {
        let nodes = self.data?.nodes;
        if nodes.len() != expected || self.errors.iter().any(|error| error.kind.as_deref() != Some("NOT_FOUND")) {
            return None;
        }
        Some(nodes.into_iter().map(|node| node.is_some()))
    }
}

impl Graph {
    /// GitHub returns a null pull request with `NOT_FOUND` for a deleted item.
    /// A missing repository or a partial response may be a permission or service error.
    pub fn pull_request(self) -> Result<Option<PullRequest>, ()> {
        let repo = self.data.and_then(|data| data.repository).ok_or(())?;
        if self.errors.is_empty()
            || (repo.pull_request.is_none() && self.errors.iter().all(|err| err.kind.as_deref() == Some("NOT_FOUND")))
        {
            Ok(repo.pull_request)
        } else {
            Err(())
        }
    }
}

fn seconds(text: &str) -> i64 {
    text.parse::<jiff::Timestamp>().map_or(0, jiff::Timestamp::as_second)
}

fn remote(id: String, url: String) -> RemoteId {
    RemoteId { id: Some(id), url: Some(url) }
}

impl PullRequest {
    pub fn pulled(self, viewer: &Account) -> (PulledReview, Vec<PulledPerson>) {
        let mut people = People { viewer, others: BTreeMap::new() };
        let author = self.author.map(|person| people.add(person));
        let reviewers: Vec<_> = nodes(self.review_requests)
            .filter_map(|r| match r.requested_reviewer? {
                RequestedReviewer::User(person) => Some(person),
                RequestedReviewer::Other => None,
            })
            .map(|person| people.add(person))
            .collect();
        let assigned = nodes(self.assignees).map(|person| people.add(person)).collect::<Vec<_>>();
        let rounds: Vec<_> = nodes(self.reviews).filter_map(|round| round.pulled(&mut people)).collect();
        let threads: Vec<_> = nodes(self.review_threads).map(|thread| thread.pulled(&mut people)).collect();
        let comments: Vec<_> = nodes(self.comments).map(|comment| comment.pulled(&mut people)).collect();
        let involves_viewer = author.as_ref() == Some(&viewer.id)
            || reviewers.contains(&viewer.id)
            || assigned.contains(&viewer.id)
            || viewer.login.as_deref().is_some_and(|login| {
                std::iter::once(self.body.as_str())
                    .chain(rounds.iter().map(|r| r.body.as_str()))
                    .chain(comments.iter().map(|c| c.body.as_str()))
                    .chain(threads.iter().flat_map(|t| t.comments.iter().map(|c| c.body.as_str())))
                    .any(|body| mentions(body, login))
            });
        let changes_requested = match self.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => true,
            Some("APPROVED") => false,
            _ => nodes(self.latest_opinionated_reviews).any(|review| review.state == "CHANGES_REQUESTED"),
        };
        let checks = match self.status_check_rollup.as_ref().map(|check| check.state.as_str()) {
            Some("SUCCESS") => ReviewChecks::Passing,
            Some("FAILURE" | "ERROR") => ReviewChecks::Failing,
            Some("PENDING" | "EXPECTED") => ReviewChecks::Running,
            _ => ReviewChecks::None,
        };
        let merged = self.merge_commit.zip(self.merged_at).map(|(commit, at)| MergeCommit {
            commit: commit.oid,
            subject: commit.message_headline,
            at: seconds(&at),
        });
        let review = PulledReview {
            id: self.id,
            number: self.number,
            url: self.url,
            title: self.title,
            body: self.body,
            author,
            reviewers,
            branch: self.head_ref_name,
            head: self.head_ref_oid,
            base_branch: self.base_ref_name,
            base: self.base_ref_oid,
            created: seconds(&self.created_at),
            updated: seconds(&self.updated_at),
            open: self.state == "OPEN",
            draft: self.is_draft,
            changes_requested,
            involves_viewer,
            checks,
            merged,
            rounds,
            threads,
            comments,
        };
        (review, people.others.into_values().collect())
    }
}

/// A GitHub user mention (GitHub logins are ASCII alphanumeric and hyphen).
fn mentions(body: &str, login: &str) -> bool {
    let name_char = |c: char| c.is_ascii_alphanumeric() || c == '-';
    body.match_indices('@').any(|(at, _)| {
        !body[..at].ends_with(name_char)
            && body[at + 1..].get(..login.len()).is_some_and(|name| name.eq_ignore_ascii_case(login))
            && !body[at + login.len() + 1..].starts_with(|c| name_char(c) || c == '/')
    })
}

impl Round {
    fn pulled(self, people: &mut People<'_>) -> Option<PulledRound> {
        let verdict = match self.state.as_str() {
            "APPROVED" => Verdict::Approved,
            "CHANGES_REQUESTED" => Verdict::ChangesRequested,
            "COMMENTED" | "DISMISSED" => Verdict::Commented,
            _ => return None,
        };
        Some(PulledRound {
            remote: remote(self.id, self.url),
            by: self.author.map(|person| people.add(person)),
            at: seconds(self.submitted_at.as_deref().unwrap_or(&self.created_at)),
            verdict,
            body: self.body,
        })
    }
}

impl Comment {
    fn pulled(self, people: &mut People<'_>) -> PulledReviewComment {
        PulledReviewComment {
            remote: remote(self.id, self.url),
            by: self.author.map(|person| people.add(person)),
            at: seconds(&self.created_at),
            body: self.body,
            round: self.pull_request_review.map(|round| round.id),
        }
    }
}

impl Thread {
    fn pulled(self, people: &mut People<'_>) -> PulledThread {
        let mut comments: Vec<_> =
            nodes(self.comments).filter(|c| c.state.as_deref() != Some("PENDING")).map(|c| c.pulled(people)).collect();
        comments.sort_by_key(|comment| comment.at);
        let end = self.line.or(self.original_line);
        let start = if self.line.is_some() { self.start_line } else { self.original_start_line };
        let old_side = self.diff_side == "LEFT";
        let start_old_side = self
            .start_diff_side
            .as_deref()
            .map(|side| side == "LEFT")
            .filter(|side| *side != old_side && start.is_some() && end.is_some());
        PulledThread {
            id: self.id,
            path: self.path,
            line: start.or(end),
            end_line: end.filter(|_| start.is_some()),
            old_side,
            start_old_side,
            resolved: self.is_resolved,
            outdated: self.is_outdated,
            comments,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recorded_pull_includes_a_review_round_and_thread_with_their_ids() {
        let response: Graph = serde_json::from_str(include_str!("../tests/fixtures/pull_17.json")).unwrap();
        let viewer = Account { id: "583231".into(), login: Some("ada".into()), url: None };
        let (review, people) = response.pull_request().unwrap().unwrap().pulled(&viewer);
        assert!(review.involves_viewer);
        assert_eq!(review.reviewers, ["583231"]);
        assert_eq!(review.checks, ReviewChecks::Running);
        assert_eq!(review.rounds[0].verdict, Verdict::Approved);
        assert_eq!(review.threads[0].comments[0].round, review.rounds[0].remote.id);
        assert_eq!(review.threads[0].comments.len(), 2);
        assert_eq!((review.threads[0].line, review.threads[0].end_line), (Some(4), Some(5)));
        assert!(review.threads[0].resolved);
        assert!(people.iter().any(|person| person.name == "Grace Hopper"));
        assert!(!people.iter().any(|person| person.login.as_deref() == Some("ada")));
    }

    #[test]
    fn mentions_handle_login_boundaries_and_case() {
        assert!(mentions("Would @Ada take a look?", "ada"));
        assert!(!mentions("@adam, @ada-team, me@ada.test, and @ada/team", "ada"));
    }
}
