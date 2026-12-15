//! Poll each selected repository's pull list conditionally. A change to a list
//! page is cheap to inspect, and a PR's conversation only needs a GraphQL read
//! if its list entry changed or its review is on screen.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ar_data::sync::Context;
use ar_http::Request;
use ar_tasks::connection::{Connection, HostedRepo, PullRequests, connection, repo_sync_off};
use ar_tasks::hosted::PulledPerson;
use ar_tasks::hosted::reviews::{PulledReviews, by_repo, refresh_requests};
use ar_tasks::{Account, CodeReview, ConnectionAction, Host, HostedAction, ReviewId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::wire::{Graph, Listed, PullRequest, ReviewNodes};
use crate::{API, CHECK_EVERY, Failure, GithubConnector};

pub const POLL_EVERY: Duration = Duration::from_mins(1);
pub const SCREEN_EVERY: Duration = Duration::from_secs(15);
const PAGE_SIZE: usize = 10;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    viewer: String,
    selection: PullRequests,
    repos: BTreeMap<String, RepoCursor>,
    refresh: u64,
    #[serde(default)]
    page_size: usize,
    #[serde(default)]
    reference_at: i64,
    #[serde(default)]
    reference: Option<Reference>,
    #[serde(default)]
    jobs: VecDeque<Job>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Reference {
    viewer: Option<Account>,
    pending: VecDeque<HostedRepo>,
    repos: Vec<HostedRepo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Job {
    List { repo: String, page: usize },
    Read { repo: String, number: u64 },
    Missing { repo: String, ids: Vec<(ReviewId, String)> },
}

impl Job {
    fn repo(&self) -> &str {
        match self {
            Self::List { repo, .. } | Self::Read { repo, .. } | Self::Missing { repo, .. } => repo,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RepoCursor {
    pages: Vec<Page>,
    newest: Option<String>,
    checked_at: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Page {
    etag: Option<String>,
    next: bool,
    rows: Vec<Listed>,
}

fn failed(error: impl std::fmt::Display) -> Failure {
    Failure::Unreachable(ar_http::Error::Failed(error.to_string()))
}

impl GithubConnector {
    pub(super) fn pull_reviews(&self, ctx: &mut Context<'_>, token: &str, from_cli: bool) -> Result<(), Failure> {
        let host = Host::Github;
        let connected =
            ctx.read(|read| connection(read, host)).map_err(failed)?.unwrap_or_else(|| Connection::new(host));
        if !connected.on {
            self.more_pages.set(false);
            self.list_due.set(Some(Instant::now() + POLL_EVERY));
            self.screen_due.set(None);
            return Ok(());
        }
        if ctx.is_stopping() {
            return Ok(());
        }
        if let Some(limited) = self.rate_limit() {
            return Err(limited);
        }
        // A trigger can run before the next paced deadline. Keep it due without
        // sleeping out a long gap on the worker or sending early.
        if self.pacer.ready_at().is_some() {
            self.more_pages.set(true);
            return Ok(());
        }
        let mut cursor: Cursor =
            ctx.cursor().cloned().and_then(|cursor| serde_json::from_value(cursor).ok()).unwrap_or_default();
        let now = jiff::Timestamp::now().as_second();
        let explicit = cursor.refresh != connected.refresh;
        if explicit
            || (cursor.reference.is_none()
                && (connected.viewer.is_none()
                    || now.saturating_sub(cursor.reference_at) >= CHECK_EVERY.as_secs().cast_signed()))
        {
            cursor.refresh = connected.refresh;
            cursor.reference = Some(self.reference());
        }
        if cursor.reference.is_some() {
            self.read_reference(ctx, &mut cursor, token, from_cli, &connected, now)?;
            self.more_pages.set(true);
        } else if let Some(viewer) = &connected.viewer {
            let client = Pull { ctx, token, viewer, connector: self };
            client.step(&mut cursor, &connected)?;
            self.more_pages.set(!cursor.jobs.is_empty());
        }
        ctx.set_cursor(Some(json!(cursor)));
        Ok(())
    }

    fn reference(&self) -> Reference {
        let mut seen = BTreeSet::new();
        let pending = (self.sources.repos)()
            .into_iter()
            .filter_map(|path| {
                let name = ar_profiles::github_repository(&path)?;
                seen.insert(name.clone()).then_some(HostedRepo { path, name, reachable: false })
            })
            .collect();
        Reference { pending, ..Reference::default() }
    }

    fn read_reference(
        &self,
        ctx: &Context<'_>,
        cursor: &mut Cursor,
        token: &str,
        from_cli: bool,
        connected: &Connection,
        now: i64,
    ) -> Result<(), Failure> {
        let Some(reference) = cursor.reference.as_mut() else { return Ok(()) };
        if reference.viewer.is_none() {
            reference.viewer = Some(self.viewer(token)?);
        } else if let Some(mut repo) = reference.pending.pop_front() {
            repo.reachable = self.reachable(token, &repo.name)?;
            reference.repos.push(repo);
        }
        if !reference.pending.is_empty() {
            return Ok(());
        }
        let reference = cursor.reference.take().expect("a reference scan is in progress");
        if ctx
            .read(|read| connection(read, Host::Github))
            .map_err(failed)?
            .is_some_and(|current| !current.on || current.refresh != connected.refresh)
        {
            return Ok(());
        }
        let viewer = reference.viewer.expect("the first request reads the viewer");
        ctx.apply(&ConnectionAction::Verified {
            host: Host::Github,
            viewer,
            teams: Vec::new(),
            repos: reference.repos,
            from_cli,
        })
        .map_err(failed)?;
        cursor.reference_at = now;
        self.list_due.set(None);
        Ok(())
    }
}

struct Pull<'a, 'ctx> {
    ctx: &'a Context<'ctx>,
    token: &'a str,
    viewer: &'a Account,
    connector: &'a GithubConnector,
}

impl Pull<'_, '_> {
    fn step(&self, cursor: &mut Cursor, connected: &Connection) -> Result<(), Failure> {
        let selection = connected.scope.pull_requests;
        let changed_scope = cursor.selection != selection || cursor.viewer != self.viewer.id;
        if changed_scope || cursor.page_size != PAGE_SIZE {
            cursor.repos.clear();
            cursor.jobs.clear();
            cursor.viewer.clone_from(&self.viewer.id);
            cursor.selection = selection;
            cursor.page_size = PAGE_SIZE;
            self.connector.list_due.set(None);
        }
        // Each repo's own setting, read once per step.
        let off = self.ctx.read(repo_sync_off).map_err(failed)?;
        cursor.repos.retain(|name, _| {
            connected.repos.iter().any(|repo| repo.name == *name && repo.reachable && !off.contains(&repo.path))
        });
        let queued = cursor.jobs.len();
        self.schedule(cursor, connected, &off)?;
        if cursor.jobs.len() > queued {
            return Ok(());
        }
        while let Some(job) = cursor.jobs.pop_front() {
            let Some(repo) = connected.repos.iter().find(|repo| repo.name == job.repo() && !off.contains(&repo.path))
            else {
                continue;
            };
            if !repo.reachable && !matches!(job, Job::Missing { .. }) {
                continue;
            }
            // One HTTP request per engine pull. On failure the engine keeps the
            // last durable queue, so this exact job is first on the next pull.
            return match job {
                Job::List { page, .. } => self.list(repo, cursor, page),
                Job::Read { number, .. } => self.store_review(repo, selection, number),
                Job::Missing { ids, .. } => self.check_missing(repo, selection, &ids),
            };
        }
        Ok(())
    }

    fn schedule(&self, cursor: &mut Cursor, connected: &Connection, off: &BTreeSet<PathBuf>) -> Result<(), Failure> {
        let now = Instant::now();
        if cursor.jobs.is_empty() && self.connector.list_due.get().is_none_or(|due| due <= now) {
            for repo in connected.repos.iter().filter(|repo| !off.contains(&repo.path)) {
                if repo.reachable {
                    cursor.jobs.push_back(Job::List { repo: repo.name.clone(), page: 0 });
                } else {
                    let old = self.ctx.read(|read| by_repo(read, &repo.name)).map_err(failed)?;
                    queue_missing(cursor, repo, old.iter().filter(|review| review.is_open()));
                }
            }
            self.connector.list_due.set(Some(now + POLL_EVERY));
        }

        let asked = self.ctx.read(refresh_requests).map_err(failed)?;
        let screen_due = self.connector.screen_due.get().is_some_and(|due| due <= now);
        let shown = (self.connector.on_screen)().into_iter().filter(|_| screen_due);
        let wanted: BTreeSet<_> = asked.into_iter().map(|request| request.review).chain(shown).collect();
        if screen_due {
            self.connector.screen_due.set(Some(now + SCREEN_EVERY));
        }
        for id in wanted {
            let review = self.ctx.read(|read| ar_tasks::data::review(read, id)).map_err(failed)?;
            let Some((repo, number)) = review.and_then(|r| Some((r.remote?.scope?, r.request.hosted?.number))) else {
                continue;
            };
            if connected.repos.iter().any(|r| r.name == repo && r.reachable && !off.contains(&r.path)) {
                let read = Job::Read { repo, number };
                if !cursor.jobs.contains(&read) {
                    cursor.jobs.push_front(read);
                }
            }
        }
        Ok(())
    }

    fn send(&self, request: Request) -> Result<ar_http::Response, Failure> {
        self.connector.send(self.token, request)
    }

    fn page(&self, repo: &HostedRepo, n: usize, kept: Option<&Page>) -> Result<Page, Failure> {
        let mut request = Request::get(format!(
            "{API}/repos/{}/pulls?state=all&sort=updated&direction=desc&per_page={PAGE_SIZE}&page={n}",
            repo.name
        ));
        if let Some(etag) = kept.and_then(|page| page.etag.as_deref()) {
            request = request.header("If-None-Match", etag);
        }
        let response = self.send(request)?;
        if response.status == 304 {
            return kept.cloned().ok_or_else(|| failed("GitHub sent an unexpected 304 response"));
        }
        if !response.ok() {
            return Err(failed(format!("GitHub answered: {}", response.reason(self.token))));
        }
        let rows =
            serde_json::from_str(&response.body).map_err(|_| failed("GitHub sent an unreadable pull request list"))?;
        let next =
            response.header("link").is_some_and(|link| link.split(',').any(|entry| entry.contains("rel=\"next\"")));
        Ok(Page { etag: response.header("etag").map(str::to_owned), next, rows })
    }

    fn read(&self, repo: &HostedRepo, number: u64) -> Result<Option<PullRequest>, Failure> {
        let (owner, name) = repo.name.split_once('/').ok_or_else(|| failed("Invalid GitHub repository name"))?;
        let request = Request::post_json(
            format!("{API}/graphql"),
            &json!({
                "operationName": "PullRequest", "query": include_str!("pull.graphql"),
                "variables": { "owner": owner, "repo": name, "number": number },
            }),
        );
        let response = self.send(request)?;
        if !response.ok() {
            return Err(failed(format!("GitHub answered: {}", response.reason(self.token))));
        }
        let graph: Graph =
            serde_json::from_str(&response.body).map_err(|_| failed("GitHub sent an unreadable pull request"))?;
        graph.pull_request().map_err(|()| {
            self.connector
                .rate_limit()
                .unwrap_or_else(|| failed(format!("GitHub answered: {}", response.reason(self.token))))
        })
    }

    fn empty(&self, repo: &HostedRepo, selection: PullRequests) -> PulledReviews {
        PulledReviews {
            repo: repo.path.clone(),
            scope: repo.name.clone(),
            selection,
            viewer: PulledPerson {
                id: self.viewer.id.clone(),
                name: self.viewer.login.clone().unwrap_or_default(),
                login: self.viewer.login.clone(),
                email: None,
                avatar: None,
                url: self.viewer.url.clone(),
            },
            people: Vec::new(),
            reviews: Vec::new(),
            missing: Vec::new(),
            asked_at: jiff::Timestamp::now().as_second(),
        }
    }

    fn store(&self, page: PulledReviews) -> Result<(), Failure> {
        self.ctx.apply(&HostedAction::StoreReviews(Box::new(page))).map_err(failed)?;
        Ok(())
    }

    fn store_review(&self, repo: &HostedRepo, selection: PullRequests, number: u64) -> Result<(), Failure> {
        let mut page = self.empty(repo, selection);
        if let Some(pr) = self.read(repo, number)? {
            let (review, people) = pr.pulled(self.viewer);
            page.reviews.push(review);
            page.people = people;
        } else {
            let old = self.ctx.read(|read| by_repo(read, &repo.name)).map_err(failed)?;
            page.missing.extend(
                old.iter().filter(|r| r.request.hosted.as_ref().is_some_and(|pr| pr.number == number)).map(|r| r.id),
            );
        }
        self.store(page)
    }

    fn list(&self, repo: &HostedRepo, cursor: &mut Cursor, n: usize) -> Result<(), Failure> {
        let previous = cursor.repos.entry(repo.name.clone()).or_default();
        let page = self.page(repo, n + 1, previous.pages.get(n))?;
        let old = self.ctx.read(|read| by_repo(read, &repo.name)).map_err(failed)?;
        let known: BTreeMap<_, _> = old.iter().filter_map(|r| Some((r.request.hosted.as_ref()?.number, r))).collect();
        let seen_before: BTreeMap<_, _> =
            previous.pages.iter().rev().flat_map(|page| &page.rows).map(|row| (row.number, row)).collect();
        for row in &page.rows {
            let old = known.get(&row.number).copied();
            let read = Job::Read { repo: repo.name.clone(), number: row.number };
            if (row.state == "open" || old.is_some())
                && (seen_before.get(&row.number) != Some(&row)
                    || old.is_some_and(|old| old.repo.as_ref() != Some(&repo.path)))
                && !cursor.jobs.contains(&read)
            {
                cursor.jobs.push_back(read);
            }
        }
        let next = page.next;
        if let Some(cached) = previous.pages.get_mut(n) {
            *cached = page;
        } else {
            previous.pages.push(page);
        }
        if next {
            cursor.jobs.push_back(Job::List { repo: repo.name.clone(), page: n + 1 });
        } else {
            previous.pages.truncate(n + 1);
            let rows = previous.pages.iter().flat_map(|page| &page.rows);
            previous.newest = rows.clone().map(|row| &row.updated_at).max().cloned();
            let now = jiff::Timestamp::now().as_second();
            if now.saturating_sub(previous.checked_at) >= CHECK_EVERY.as_secs().cast_signed() {
                let seen: BTreeSet<_> = rows.map(|row| row.number).collect();
                previous.checked_at = now;
                // Pages can shift while read. Confirm missing items before closing them.
                queue_missing(
                    cursor,
                    repo,
                    known
                        .iter()
                        .filter_map(|(number, review)| (review.is_open() && !seen.contains(number)).then_some(*review)),
                );
            }
        }
        // The connection's viewer becomes the operator even on an empty repo.
        if n == 0 {
            self.store(self.empty(repo, cursor.selection))?;
        }
        Ok(())
    }

    fn check_missing(
        &self,
        repo: &HostedRepo,
        selection: PullRequests,
        batch: &[(ReviewId, String)],
    ) -> Result<(), Failure> {
        let ids: Vec<_> = batch.iter().map(|(_, id)| id).collect();
        let response = self.send(Request::post_json(
            format!("{API}/graphql"),
            &json!({
                "operationName": "ReviewNodes",
                "query": "query ReviewNodes($ids: [ID!]!) { nodes(ids: $ids) { id } }",
                "variables": { "ids": ids },
            }),
        ))?;
        let found = serde_json::from_str::<ReviewNodes>(&response.body)
            .ok()
            .filter(|_| response.ok())
            .and_then(|result| result.found(batch.len()));
        let Some(found) = found else {
            return Err(self
                .connector
                .rate_limit()
                .unwrap_or_else(|| failed(format!("GitHub answered: {}", response.reason(self.token)))));
        };
        let mut pulled = self.empty(repo, selection);
        pulled.missing.extend(batch.iter().zip(found).filter_map(|((id, _), found)| (!found).then_some(*id)));
        if !pulled.missing.is_empty() {
            self.store(pulled)?;
        }
        Ok(())
    }
}

fn queue_missing<'a>(cursor: &mut Cursor, repo: &HostedRepo, reviews: impl Iterator<Item = &'a CodeReview>) {
    let ids: Vec<_> = reviews.filter_map(|review| Some((review.id, review.remote.as_ref()?.id.clone()?))).collect();
    for batch in ids.chunks(PAGE_SIZE) {
        cursor.jobs.push_back(Job::Missing { repo: repo.name.clone(), ids: batch.to_vec() });
    }
}
