//! The agents as the sync engine's connectors (`ar_data::sync`): each agent's
//! CLI is a service the app pulls from on the engine's worker threads. A pull
//! reads the agent's plan usage when it's due or asked for
//! (`ar_data::usage`), and answers what the app asked of the agent
//! (`ar_data::catalog`): its readiness, models and offer in a repo, from a
//! short session there, and a repo's setup, from the agent's files.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ar_agents::usage::{ResetRequest, UsageStatus};
use ar_agents::{
    Adapter, Capabilities, DetectedAgent, Event, McpStatus, ModelOption, Readiness, SlashCommand, StartOptions,
    Subagent,
};
use ar_data::catalog::{self, Asked, CatalogAction, CatalogRequest};
use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::usage::{APPLY_RESET, AgentUsage, UsageAction, UsageRefresh, key as usage_key};
use ar_data::{Action, Effect, Entity as _};
use ar_repo::worktree::NotRemoved;
use ar_store::git_content::{self, ContentRequest, GitContentAction};
use ar_store::git_data::{self, GitAction, GitRequest, GitState};
use ar_store::git_history::{self, GitHistoryAction, HistoryRequest};
use ar_store::mcp::{self as mcp_data, McpAction, McpServer, McpSignIn};
use ar_store::processes;
use ar_store::thread_data;
use ar_store::worktree_sweep::{self, SweepRequest};
use ar_tasks::CodeReview;
use ar_tasks::review_git::{self, MergeClaim, ReviewGitAction, ReviewGitRequest};
use ar_tasks::{ReviewId, TaskId};

use crate::agents;
use crate::clock::now;

/// How often an agent's usage is read again while the app is open.
const REFRESH: Duration = Duration::from_mins(5);
/// How often an agent with no plan data (or no answer) is read on schedule.
const QUIET: Duration = Duration::from_hours(1);
/// How long after a window resets its agent is asked again, so the agent has reset it too.
const AFTER_RESET: i64 = 15;
/// How long a session asked what the agent offers has to say it.
const PROBE: Duration = Duration::from_secs(30);
/// How long that session's MCP servers have to start, and how often it's asked how they're doing.
const MCP_SETTLE: Duration = Duration::from_secs(15);
const MCP_ASK: Duration = Duration::from_millis(500);

/// One agent's CLI, pulled from by the sync engine.
pub struct AgentConnector {
    agent: DetectedAgent,
    adapter: &'static dyn Adapter,
    name: String,
    /// When its usage was last read (Unix seconds, as the read started), and
    /// whether that read had no plan data, so it's read again only hourly.
    last_read: Cell<Option<(i64, bool)>>,
    last_refresh: Cell<u64>,
}

impl AgentConnector {
    /// The connectors of `agents`, those the app can drive.
    pub fn all(agents: Vec<DetectedAgent>) -> Vec<Box<dyn Connector>> {
        agents
            .into_iter()
            .filter_map(|agent| {
                let adapter = agents::adapter(agent.kind)?;
                let name = usage_key(agent.kind);
                Some(Box::new(Self { agent, adapter, name, last_read: Cell::new(None), last_refresh: Cell::new(0) })
                    as Box<dyn Connector>)
            })
            .collect()
    }

    fn refresh_generation(&self, ctx: &Context<'_>) -> u64 {
        ctx.read(|read| read.get::<UsageRefresh>(&self.name)).ok().flatten().map_or(0, |refresh| refresh.generation)
    }

    /// When its usage is due to be read again (Unix seconds): now, the first time.
    fn usage_due(&self, refresh: u64, ctx: &Context<'_>) -> i64 {
        let Some((read_at, quiet)) = self.last_read.get() else { return 0 };
        if refresh != self.last_refresh.get() {
            return 0;
        }
        let usage = ctx.read(|read| read.get::<AgentUsage>(&self.name)).ok().flatten();
        usage_due(read_at, quiet, usage.as_ref().map(|usage| &usage.status))
    }

    fn read_usage(&self) -> UsageAction {
        let agent = self.agent.kind;
        self.last_read.set(Some((now(), false)));
        let read = self.adapter.usage(&self.agent);
        let quiet = matches!(&read, Ok(None)) || matches!(&read, Ok(Some(update)) if update.windows.is_empty());
        if let Some((at, _)) = self.last_read.get() {
            self.last_read.set(Some((at, quiet)));
        }
        match read {
            Ok(Some(update)) => UsageAction::Record { agent, update },
            // The CLI didn't answer the read: it doesn't support it.
            Ok(None) => UsageAction::Unsupported { agent },
            Err(err) => {
                tracing::warn!("Couldn't read {}'s usage: {err:#}", agent.name());
                UsageAction::ReadFailed { agent, error: format!("{err:#}") }
            }
        }
    }

    fn apply_reset(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        let request: ResetRequest = serde_json::from_value(effect.payload.clone())
            .map_err(|err| SyncError::Failed(format!("Unreadable reset request: {err}")))?;
        let pending = ctx.read(|read| read.get::<AgentUsage>(&self.name))?.and_then(|usage| usage.reset_attempt);
        if !pending
            .is_some_and(|attempt| attempt.idempotency_key == request.idempotency_key && attempt.result.is_none())
        {
            return Ok(Outcome::Done);
        }
        let result = self.adapter.apply_limit_reset(&self.agent, &request).map_err(|err| format!("{err:#}"));
        // The same connector serializes reads and redemption. The refreshed
        // usage also wakes threads waiting for the limit to go away.
        ctx.apply(&self.read_usage())?;
        ctx.apply(&UsageAction::ResetFinished {
            agent: self.agent.kind,
            idempotency_key: request.idempotency_key,
            result: result.clone(),
        })?;
        Ok(result.map_or_else(|message| Outcome::Rejected { message }, |()| Outcome::Done))
    }

    /// Answers `requests`, asked by `started`.
    fn answer(&self, requests: Vec<CatalogRequest>, started: i64, ctx: &Context<'_>) -> Vec<Box<dyn Action>> {
        let (agent, version) = (self.agent.kind, self.agent.version.clone().unwrap_or_default());
        let home = std::env::home_dir().unwrap_or_default();
        let mut readiness: Option<Readiness> = None;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        for request in requests {
            if ctx.is_stopping() {
                break;
            }
            let repo = request.repo;
            match request.asked {
                Asked::Setup => {
                    let config = self.adapter.repo_config(&repo, &home);
                    actions.push(Box::new(CatalogAction::SetUp { agent, repo, asked_at: started, config }));
                }
                Asked::Offer => {
                    // Whether it can be used, once a pull: a supported version, signed in.
                    let ready = readiness.get_or_insert_with(|| {
                        let checked = self.adapter.check(&self.agent);
                        actions.push(Box::new(CatalogAction::Checked {
                            agent,
                            version: version.clone(),
                            readiness: checked.clone(),
                        }));
                        checked
                    });
                    let ready = matches!(ready, Readiness::Ready | Readiness::Unknown(_));
                    let Probe { models, settings, mut capabilities } =
                        if ready { self.probe(&repo, ctx) } else { Probe::default() };
                    // The repo's files say which commands are skills, which the agent says
                    // only once a conversation starts.
                    if let Some(offered) = capabilities.as_mut() {
                        let files = self.adapter.repo_config(&repo, &home);
                        with_files(offered, files.commands, files.subagents);
                    }
                    let (model, effort) = settings.unwrap_or_default();
                    actions.push(Box::new(CatalogAction::Offered {
                        agent,
                        version: version.clone(),
                        repo,
                        asked_at: started,
                        models,
                        model,
                        effort,
                        capabilities,
                    }));
                }
            }
        }
        actions
    }

    /// Asks the agent, in a short session in `repo`, what it offers.
    fn probe(&self, repo: &Path, ctx: &Context<'_>) -> Probe {
        let mut probe = Probe::default();
        // With the MCP servers a thread there would get, so it says how they're doing.
        let options = session_options(ctx);
        let session = match self.adapter.launch(&self.agent, repo, &options) {
            Ok(session) => session,
            Err(err) => {
                tracing::warn!("Couldn't ask {} what it offers: {err:#}", self.agent.kind.name());
                return probe;
            }
        };
        let events = session.events();
        let deadline = Instant::now() + PROBE;
        while probe.models.is_none() || probe.settings.is_none() {
            match events.try_recv() {
                Ok(Event::Models(options)) => probe.models = Some(options),
                Ok(Event::Settings { model, effort }) => probe.settings = Some((model, effort)),
                Ok(Event::Capabilities(offered)) => probe.capabilities = Some(offered),
                Ok(Event::Exited { .. }) | Err(async_channel::TryRecvError::Closed) => break,
                Ok(_) => {}
                Err(async_channel::TryRecvError::Empty) => {
                    if Instant::now() >= deadline || ctx.is_stopping() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        // How its MCP servers are doing, once they've started or failed to. An agent that's
        // asked says so each time; another says by itself as they start.
        let expected: Vec<&str> =
            options.mcp_servers.iter().filter(|server| !server.trusted).map(|server| server.name.as_str()).collect();
        let started = |offered: Option<&Capabilities>| {
            expected.iter().all(|name| {
                offered.is_some_and(|offered| {
                    offered.mcp_servers.iter().any(|server| server.name == *name && server.status != McpStatus::Pending)
                })
            })
        };
        let settled = Instant::now() + MCP_SETTLE;
        'settling: while !started(probe.capabilities.as_ref()) && Instant::now() < settled && !ctx.is_stopping() {
            let _ = session.request_mcp_status();
            let again = Instant::now() + MCP_ASK;
            loop {
                match events.try_recv() {
                    Ok(Event::Capabilities(offered)) => {
                        probe.capabilities = Some(offered);
                        if started(probe.capabilities.as_ref()) {
                            break 'settling;
                        }
                    }
                    Ok(Event::Exited { .. }) | Err(async_channel::TryRecvError::Closed) => break 'settling,
                    Ok(_) => {}
                    Err(async_channel::TryRecvError::Empty) => {
                        if Instant::now() >= again {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        }
        // Dropping the session ends the agent's process.
        drop(session);
        probe
    }
}

/// What a short session said the agent offers.
#[derive(Default)]
struct Probe {
    models: Option<Vec<ModelOption>>,
    /// The model and effort it uses unless told otherwise.
    settings: Option<(Option<String>, Option<String>)>,
    capabilities: Option<Capabilities>,
}

impl Connector for AgentConnector {
    fn name(&self) -> &str {
        &self.name
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(REFRESH),
            triggers: vec![Trigger::Change(UsageRefresh::KIND), Trigger::Change(CatalogRequest::KIND)],
            ..Schedule::default()
        }
    }

    /// The CLI is local: it's always there to ask.
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let started = now();
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        let refresh = self.refresh_generation(ctx);
        if self.usage_due(refresh, ctx) <= started {
            self.last_refresh.set(refresh);
            actions.push(Box::new(self.read_usage()));
        }
        let requests = ctx.read(|read| catalog::requests(read, self.agent.kind))?;
        actions.extend(self.answer(requests, started, ctx));
        Ok(actions)
    }

    /// When its usage is due: at once on start, then every few minutes
    /// (hourly without plan data), or just after one of its windows resets.
    fn next_pull(&self, ctx: &Context<'_>) -> Option<Instant> {
        let seconds = self.usage_due(self.refresh_generation(ctx), ctx).saturating_sub(now());
        Instant::now().checked_add(Duration::from_secs(u64::try_from(seconds).unwrap_or(0)))
    }

    /// Signs the user in to an MCP server (in their browser) through the
    /// agent, which is given the server as a session there would be; how it
    /// went is recorded (the settings then ask again how the servers are doing).
    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        if effect.kind == APPLY_RESET {
            return self.apply_reset(effect, ctx);
        }
        if effect.kind != mcp_data::SIGN_IN {
            return Ok(Outcome::Rejected { message: format!("{} doesn't do {}", self.agent.kind.name(), effect.kind) });
        }
        let asked: McpSignIn = serde_json::from_value(effect.payload.clone())
            .map_err(|err| SyncError::Failed(format!("Unreadable sign-in: {err}")))?;
        let options = session_options(ctx);
        // The agent knows the server by its name.
        let name = ctx.read(|read| read.get::<McpServer>(&asked.server))?.map(|server| server.name);
        let result = match name {
            Some(name) => {
                self.adapter.sign_in_mcp(&self.agent, &asked.repo, &name, &options).map_err(|err| format!("{err:#}"))
            }
            None => Err("The server is gone".to_owned()),
        };
        let failed = result.as_ref().err().cloned();
        let (agent, repo) = (self.agent.kind, asked.repo);
        ctx.apply(&McpAction::SignedIn { agent, server: asked.server, repo, result })?;
        Ok(failed.map_or(Outcome::Done, |message| Outcome::Rejected { message }))
    }
}

/// What a session starts with, as far as its MCP servers go:
/// every one of the user's that's on, and no others.
fn session_options(ctx: &Context<'_>) -> StartOptions {
    let mut options = StartOptions::default();
    let servers = ctx.read(mcp_data::all).unwrap_or_default();
    crate::mcp::for_session(&mut options, &servers);
    options
}

/// When usage read at `read_at` is due again (Unix seconds): every few
/// minutes, hourly if `quiet`, or just after a window of `status` (or its
/// limit) resets since, if that's sooner.
fn usage_due(read_at: i64, quiet: bool, status: Option<&UsageStatus>) -> i64 {
    let every = if quiet { QUIET } else { REFRESH };
    let scheduled = read_at.saturating_add(i64::try_from(every.as_secs()).unwrap_or(i64::MAX));
    let reset = status.and_then(|status| {
        let until = status.limited.as_ref().and_then(|limited| limited.until);
        status.windows.iter().filter_map(|window| window.resets_at).chain(until).filter(|at| *at > read_at).min()
    });
    reset.map_or(scheduled, |reset| scheduled.min(reset + AFTER_RESET))
}

/// `offered` with what the agent's files describe: which commands are
/// skills, and the commands and subagents it didn't list.
fn with_files(offered: &mut Capabilities, commands: Vec<SlashCommand>, subagents: Vec<Subagent>) {
    for command in commands {
        match offered.commands.iter_mut().find(|known| known.name == command.name) {
            Some(known) => known.skill |= command.skill,
            None => offered.commands.push(command),
        }
    }
    for subagent in subagents {
        if !offered.subagents.iter().any(|known| known.name == subagent.name) {
            offered.subagents.push(subagent);
        }
    }
}

/// The app's own connectors, beside the agents': git, the sweep of the
/// agents' worktrees, the processes agents start (`crate::processes`), and
/// the people the views show (`ar_profiles`).
pub fn app_connectors() -> Vec<Box<dyn Connector>> {
    let profiles = ar_profiles::Profiles::new(ar_store::settings::cache_dir().join("profiles"));
    vec![
        Box::new(GitConnector::new(git_content::cache_dir())),
        Box::new(ar_tasks::review_delivery::DeliveryConnector),
        Box::new(WorktreeConnector::default()),
        Box::new(crate::processes::ProcessConnector::new(crate::data::database().clone())),
        Box::new(ar_profiles::data::ProfileConnector::new(profiles)),
    ]
}

/// How often the reviews followed are read again with no change seen in their
/// repositories (a branch moved where no folder of it is watched).
const REVIEWS_EVERY: Duration = Duration::from_mins(1);

/// How often the branches of a review on screen are checked, which shows
/// their moves where watching their repository can't (it isn't open, or the
/// system has no watches left).
const ON_SCREEN_EVERY: Duration = Duration::from_secs(2);

/// The reviews on screen, with how many screens show each.
static ON_SCREEN: Mutex<BTreeMap<ReviewId, usize>> = Mutex::new(BTreeMap::new());

/// Review `id` is on a screen until this is dropped: the git connector checks
/// its branches every [`ON_SCREEN_EVERY`] meanwhile, reading it again only
/// when one moved (two `rev-parse`s a check, and nothing written otherwise).
pub struct OnScreen(ReviewId);

impl OnScreen {
    pub fn new(id: ReviewId) -> Self {
        *ON_SCREEN.lock().unwrap_or_else(PoisonError::into_inner).entry(id).or_default() += 1;
        Self(id)
    }
}

impl Drop for OnScreen {
    fn drop(&mut self) {
        let mut shown = ON_SCREEN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = shown.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                shown.remove(&self.0);
            }
        }
    }
}

fn on_screen() -> Vec<ReviewId> {
    ON_SCREEN.lock().unwrap_or_else(PoisonError::into_inner).keys().copied().collect()
}

/// The tickets on a page, with how many pages show each.
static TASKS_ON_SCREEN: Mutex<BTreeMap<TaskId, usize>> = Mutex::new(BTreeMap::new());

/// Ticket `id` is on a page until this is dropped: the host's connector reads it again every
/// 15 seconds meanwhile if it's a hosted one (and does nothing for a local one).
pub struct OnScreenTask(TaskId);

impl OnScreenTask {
    pub fn new(id: TaskId) -> Self {
        *TASKS_ON_SCREEN.lock().unwrap_or_else(PoisonError::into_inner).entry(id).or_default() += 1;
        Self(id)
    }
}

impl Drop for OnScreenTask {
    fn drop(&mut self) {
        let mut shown = TASKS_ON_SCREEN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = shown.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                shown.remove(&self.0);
            }
        }
    }
}

/// The tickets on a page now.
pub fn tasks_on_screen() -> Vec<TaskId> {
    TASKS_ON_SCREEN.lock().unwrap_or_else(PoisonError::into_inner).keys().copied().collect()
}

/// Git, as the sync engine's connector, and the only part of the app that
/// reads git for what the views show: it reads the folders the app asks for
/// (`ar_store::git_data`), the reviews' branches, pins and merge claims
/// (`ar_tasks::review_git`) and the content of their diffs into a cache
/// (`ar_store::git_content`), on the engine's thread, so the views never run
/// git themselves.
pub struct GitConnector {
    /// Where the content of diffs and files is cached.
    cache: PathBuf,
    /// When it last read every followed review, in this run of the app.
    reviews_read: Cell<Option<Instant>>,
    /// When to check refs for reviews on screen even if no watcher reports a move.
    on_screen_due: Cell<Option<Instant>>,
}

impl GitConnector {
    pub fn new(cache: PathBuf) -> Self {
        Self { cache, reviews_read: Cell::new(None), on_screen_due: Cell::new(None) }
    }

    /// The content the views asked for, read into the cache.
    fn fetch_content(&self, ctx: &Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        for request in ctx.read(git_content::requests)? {
            if ctx.is_stopping() {
                break;
            }
            let failed = git_content::fetch(&self.cache, &request.root, &request.content).err().map(|err| {
                tracing::warn!("Couldn't read {:?} from git: {err:#}", request.content);
                format!("{err:#}")
            });
            actions.push(Box::new(GitContentAction::Fetched { content: request.content, failed }));
        }
        Ok(actions)
    }

    /// The histories Repos' panel asked for, read; and those kept for a repo
    /// of `read` (folders just read, as their files or refs changed) read
    /// again from the top when its `HEAD` moved.
    fn histories(read: &[GitState], ctx: &Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let (requests, kept) = ctx.read(|read| Ok((git_history::requests(read)?, git_history::all(read)?)))?;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        let mut done = Vec::new();
        let answer = |root: &Path, path: Option<&str>, want: usize, kept: Option<&git_history::GitHistory>| {
            let result = git_history::read(root, path, want, kept, now()).map(Box::new).map_err(|err| {
                tracing::warn!("Couldn't read the history of {} from git: {err:#}", root.display());
                format!("{err:#}")
            });
            Box::new(GitHistoryAction::Read { root: root.to_path_buf(), path: path.map(str::to_owned), want, result })
                as Box<dyn Action>
        };
        for request in requests {
            if ctx.is_stopping() {
                return Ok(actions);
            }
            let held = kept.iter().find(|held| held.root == request.root && held.path == request.path);
            actions.push(answer(&request.root, request.path.as_deref(), request.want, held));
            done.push((request.root, request.path));
        }
        for held in &kept {
            let followed = read.iter().any(|state| {
                [&state.info.root, &state.info.worktree_of, &Some(state.folder.clone())]
                    .into_iter()
                    .flatten()
                    .any(|folder| git_data::same_path(folder, &held.root))
            });
            if !followed || done.contains(&(held.root.clone(), held.path.clone())) {
                continue;
            }
            if ctx.is_stopping() {
                break;
            }
            if ar_repo::git::Repo::discover(&held.root).is_ok_and(|repo| repo.head() == held.head) {
                continue;
            }
            actions.push(answer(&held.root, held.path.as_deref(), held.commits.len().max(git_history::PAGE), None));
        }
        Ok(actions)
    }

    /// The reviews asked for (pinned, or read again), the merge claims
    /// checked, and the followed reviews read again where their branches
    /// moved: in a repository of `read` (folders just read, as their files
    /// or refs changed), on screen, or any every minute.
    fn reviews(&self, read: &[GitState], ctx: &Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let started = now();
        let (tasks, book) = ctx.read(|read| Ok((ar_tasks::data::load(read)?, review_git::book(read)?)))?;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        let mut done = Vec::new();
        // The reviews pinned now, as they will be: the claims about them waited for it.
        let mut pinned_now: HashMap<ReviewId, CodeReview> = HashMap::new();
        for request in ctx.read(review_git::requests)? {
            let Some(review) = tasks.review(request.review) else { continue };
            if ctx.is_stopping() {
                return Ok(actions);
            }
            done.push(review.id);
            actions.push(if let Some(asked) = &request.pin {
                match review_git::pin(review, asked, &self.cache, started) {
                    Ok(review_git::Pinned { git, snapshot, texts }) => {
                        tracing::info!("Pinned review {}", review.id);
                        if let Some(pinned) = review_git::pinned_as(review, asked.ask, &snapshot.0) {
                            pinned_now.insert(review.id, pinned);
                        }
                        let (git, snapshot) = (Box::new(git), Box::new(snapshot));
                        Box::new(ReviewGitAction::Pinned { git, snapshot, texts, ask: asked.ask })
                    }
                    Err(error) => {
                        tracing::info!("Couldn't pin review {}: {error}", review.id);
                        Box::new(ReviewGitAction::PinFailed { review: review.id, error, ask: asked.ask })
                    }
                }
            } else {
                let git = review_git::read(review, book.get(review.id), &self.cache, started);
                Box::new(ReviewGitAction::Read { git: Box::new(git), asked_at: request.at })
            });
        }
        for claim in book.claims.iter().filter(|claim| claim.outcome.is_none()) {
            let review = match &claim.of {
                review_git::Claimed::Review { review } => pinned_now.get(review).or_else(|| tasks.review(*review)),
                review_git::Claimed::Work { .. } => None,
            };
            // A claim about a review waiting on its pin waits too.
            let Some(outcome) = review_git::check(claim, review) else { continue };
            tracing::info!("Checked the merge of {:?} as {}: {outcome:?}", claim.of, claim.commit);
            actions.push(Box::new(ReviewGitAction::Checked { claim: claim.id.clone(), outcome }));
        }
        let all = self.reviews_read.get().is_none_or(|at| at.elapsed() + Duration::from_secs(1) >= REVIEWS_EVERY);
        let moved = |review: &CodeReview| {
            review.repo.as_deref().is_some_and(|repo| {
                read.iter().any(|state| {
                    [&state.info.root, &state.info.worktree_of]
                        .into_iter()
                        .flatten()
                        .any(|folder| git_data::same_path(folder, repo))
                })
            })
        };
        let shown = on_screen();
        for review in review_git::followed(&tasks) {
            if done.contains(&review.id) || !(all || moved(review) || shown.contains(&review.id)) {
                continue;
            }
            if ctx.is_stopping() {
                return Ok(actions);
            }
            let kept = book.get(review.id);
            if kept.is_some_and(|kept| review_git::current(kept, review_git::tips(review).as_ref())) {
                continue;
            }
            let git = review_git::read(review, kept, &self.cache, started);
            actions.push(Box::new(ReviewGitAction::Read { git: Box::new(git), asked_at: started }));
        }
        if all {
            self.reviews_read.set(Some(Instant::now()));
            git_content::prune(&self.cache, git_content::KEEP);
        }
        Ok(actions)
    }
}

impl Connector for GitConnector {
    fn name(&self) -> &str {
        git_data::CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(REVIEWS_EVERY),
            triggers: vec![
                Trigger::Change(GitRequest::KIND),
                Trigger::Change(ContentRequest::KIND),
                Trigger::Change(HistoryRequest::KIND),
                Trigger::Change(ReviewGitRequest::KIND),
                Trigger::Change(MergeClaim::KIND),
            ],
            ..Schedule::default()
        }
    }

    /// Soon while a review is on screen, to follow its branches.
    fn next_pull(&self, _: &Context<'_>) -> Option<Instant> {
        let deadline = (!on_screen().is_empty())
            .then(|| self.on_screen_due.get().unwrap_or_else(|| Instant::now() + ON_SCREEN_EVERY));
        self.on_screen_due.set(deadline);
        deadline
    }

    /// Git is local: it's always there to ask.
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let started = now();
        let requests = ctx.read(git_data::requests)?;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        let mut read = Vec::new();
        for request in requests {
            if ctx.is_stopping() {
                break;
            }
            let state = git_data::read_folder(&request.folder, started);
            read.push(state.clone());
            actions.push(Box::new(GitAction::Read { state: Box::new(state), asked_at: started }));
        }
        actions.extend(self.fetch_content(ctx)?);
        actions.extend(Self::histories(&read, ctx)?);
        actions.extend(self.reviews(&read, ctx)?);
        self.on_screen_due.set(None);
        Ok(actions)
    }

    /// Carries out what the app queued for git: removing a thread's worktree
    /// (checked again first, and for the app's own, only while its thread is
    /// still done). What happened is recorded for the thread, with the
    /// repo's folder read again; work that keeps it isn't a failure.
    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        if effect.kind != git_data::REMOVE_WORKTREE {
            return Ok(Outcome::Rejected { message: format!("Git doesn't do {}", effect.kind) });
        }
        let mut request: git_data::RemoveWorktree = serde_json::from_value(effect.payload.clone())
            .map_err(|err| SyncError::Failed(format!("Unreadable request: {err}")))?;
        // The thread's ticket may have been settled since the app asked.
        if request.auto && !request.settled {
            request.settled = ctx.read(|read| Ok(settled(&ar_tasks::data::load(read)?, &request.thread)))?;
        }
        // A server its thread ran there, stopped with it, keeps it busy until it has ended.
        let stopping = ctx.read(|read| processes::live_in(read, &request.folder))?;
        if stopping.iter().any(|process| process.status == processes::Status::Stopping) {
            let message = "Waiting for the processes in it to stop".to_owned();
            return Ok(Outcome::RetryAfter { delay: Duration::from_secs(2), message });
        }
        let folder = request.folder.display().to_string();
        let result = if ctx.read(|read| git_data::still_wanted(read, &request))? {
            git_data::remove_worktree(&request, now()).map(|main| main.map(Box::new))
        } else {
            Err(NotRemoved::Failed("A thread works in it again".into()))
        };
        match &result {
            Ok(_) => tracing::info!(folder, thread = request.thread, auto = request.auto, "Removed a worktree"),
            Err(err) => tracing::info!(folder, thread = request.thread, "Kept a worktree: {err}"),
        }
        let failed = match &result {
            Err(NotRemoved::Failed(message)) if !request.auto => Some(message.clone()),
            _ => None,
        };
        ctx.apply(&GitAction::Removed { thread: request.thread, folder: request.folder, result })?;
        Ok(failed.map_or(Outcome::Done, |message| Outcome::Rejected { message }))
    }
}

/// Whether thread `thread`'s ticket is done or cancelled: its work is settled.
fn settled(tasks: &ar_tasks::Tasks, thread: &str) -> bool {
    tasks.all().any(|task| {
        !task.status.is_open() && task.threads.executing.as_ref().is_some_and(|executing| executing.id == thread)
    })
}

/// How often the agents' worktrees are swept while the app runs, after the sweep at its start.
const SWEEP_EVERY: Duration = Duration::from_hours(24);

/// The agents' worktrees, as the sync engine's connector: it sweeps every
/// repo's at the start and once a day, and a repo's when the user asks
/// (`ar_store::worktree_sweep`), removing those no thread needs through the
/// git connector's outbox and measuring what's left.
#[derive(Default)]
pub struct WorktreeConnector {
    /// When it last swept every repo, in this run of the app.
    swept_all: Cell<Option<i64>>,
}

impl Connector for WorktreeConnector {
    fn name(&self) -> &str {
        worktree_sweep::CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(SWEEP_EVERY),
            triggers: vec![Trigger::Change(SweepRequest::KIND)],
            ..Schedule::default()
        }
    }

    /// The worktrees are local: always there to sweep.
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let started = now();
        let mut repos: Vec<_> = ctx.read(worktree_sweep::requests)?.into_iter().map(|request| request.repo).collect();
        let every = SWEEP_EVERY.as_secs().cast_signed();
        let all = self.swept_all.get().is_none_or(|at| started - at >= every - 60);
        if all {
            for repo in ctx.read(ar_data::settings::read)?.repos {
                if !repos.contains(&repo) {
                    repos.push(repo);
                }
            }
        }
        let (threads, tasks) = ctx.read(|read| Ok((thread_data::all(read)?, ar_tasks::data::load(read)?)))?;
        let settled = |thread: &str| settled(&tasks, thread);
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        for repo in repos {
            if ctx.is_stopping() {
                return Ok(actions);
            }
            // Not a repository (such as the chats with no repo): nothing to sweep.
            let planned = ar_repo::git::main_checkout(&repo).map_or_else(Vec::new, |main| {
                let owners = |folder: &Path| worktree_sweep::owners_among(&threads, settled, folder);
                worktree_sweep::plan(&main, owners, SystemTime::now())
            });
            actions.push(Box::new(worktree_sweep::swept(&repo, planned, started)));
        }
        if all {
            self.swept_all.set(Some(started));
        }
        Ok(actions)
    }

    fn push(&self, effect: &Effect, _ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        Ok(Outcome::Rejected { message: format!("The worktree sweep doesn't do {}", effect.kind) })
    }
}

#[cfg(test)]
mod tests {
    use ar_agents::usage::UsageWindow;
    use ar_agents::{AgentKind, Source};

    use super::*;

    #[test]
    fn usage_is_read_every_few_minutes_hourly_when_quiet_and_just_after_a_reset() {
        let read_at = 1_000_000;
        assert_eq!(usage_due(read_at, false, None), read_at + 300);
        assert_eq!(usage_due(read_at, true, None), read_at + 3600);
        let mut status = UsageStatus::new(AgentKind::Claude);
        status.windows.push(UsageWindow {
            id: "five_hour".into(),
            label: "5-hour".into(),
            used_percent: 100.,
            resets_at: Some(read_at + 60),
        });
        assert_eq!(usage_due(read_at, false, Some(&status)), read_at + 75);
        // A reset before the read is behind it.
        status.windows[0].resets_at = Some(read_at - 60);
        assert_eq!(usage_due(read_at, false, Some(&status)), read_at + 300);
    }

    #[test]
    fn the_files_say_which_commands_are_skills() {
        let command = |name: &str, skill| SlashCommand {
            name: name.into(),
            description: String::new(),
            argument_hint: None,
            skill,
            source: Source::User,
        };
        let mut offered = Capabilities { commands: vec![command("notes", false)], ..Capabilities::default() };
        with_files(&mut offered, vec![command("notes", true), command("tidy", true)], Vec::new());
        let commands: Vec<_> = offered.commands.iter().map(|c| (c.name.as_str(), c.skill)).collect();
        assert_eq!(commands, [("notes", true), ("tidy", true)]);
    }

    /// The review views and the review and task tools read git only through
    /// the store: no `git` process starts from them. The git connector here is
    /// the only caller of what reads git for reviews.
    #[test]
    fn only_the_git_connector_reads_git_for_reviews() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut sources: Vec<PathBuf> =
            std::fs::read_dir(root.join("src/ui/review")).unwrap().map(|entry| entry.unwrap().path()).collect();
        sources.extend(
            [
                "src/reviews.rs",
                "src/tasks.rs",
                "src/ui/tasks.rs",
                "src/ui/board.rs",
                "src/ui/hover_card.rs",
                "src/ui/task_detail.rs",
                "src/ui/lightbox.rs",
                "src/ui/repo_history.rs",
                "crates/ar-tasks/src/data.rs",
                "crates/ar-tasks/src/review.rs",
                "crates/ar-tasks/src/reviews.rs",
                "crates/ar-tasks/src/review_delivery.rs",
                "crates/ar-tasks/src/tasks.rs",
            ]
            .map(|path| root.join(path)),
        );
        let git = [
            "Command::new",
            "std::process",
            "Repo::",
            "WorkspaceInfo::of",
            "Changes::of",
            "pinned::pin",
            "pinned::text",
            "pinned::keep",
            "pinned::changes",
            "pinned::branch_landed",
            "pinned::review_range",
            "git_content::fetch",
            "git_content::range",
            "git_history::read(",
            "review_git::read(",
            "review_git::pin(",
            "review_git::check(",
            "review_git::tips(",
        ];
        for path in &sources {
            let text = std::fs::read_to_string(path).unwrap();
            // Tests set up their repositories with git.
            let code = text.split("#[cfg(test)]").next().unwrap();
            for call in git {
                assert!(!code.contains(call), "{} calls {call}", path.display());
            }
        }
        // Of the app, only this connector calls what reads git for reviews.
        let mut stack = vec![root.join("src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") && !path.ends_with("src/connectors.rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for call in [
                        "review_git::read(",
                        "review_git::pin(",
                        "review_git::check(",
                        "git_content::fetch(",
                        "git_history::read(",
                    ] {
                        assert!(!text.contains(call), "{} calls {call}", path.display());
                    }
                }
            }
        }
    }

    /// What a sweep would do with a copy of a real repository, its worktrees
    /// linked to the copy, given a copy of the app's database: it says, and
    /// removes nothing. `AR_SWEEP_REPO` is the copy, `AR_SWEEP_AS` the path of
    /// the repository it copies (the threads' folders are there) and
    /// `AR_SWEEP_DB` the database's copy.
    #[test]
    #[ignore = "plans a sweep of a copy given in the environment"]
    #[allow(clippy::print_stdout)]
    fn plans_a_sweep_of_a_copy() {
        use ar_store::worktree_sweep::{Reason, Verdict};
        let var = |name: &str| PathBuf::from(std::env::var(name).unwrap_or_else(|_| panic!("{name}")));
        let (repo, real) = (var("AR_SWEEP_REPO").canonicalize().unwrap(), var("AR_SWEEP_AS"));
        let hub = ar_data::Hub::open(&var("AR_SWEEP_DB")).unwrap();
        let (threads, tasks) = hub.read(|read| Ok((thread_data::all(read)?, ar_tasks::data::load(read)?))).unwrap();
        let owners = |folder: &Path| {
            let real = real.join(folder.strip_prefix(&repo).unwrap());
            worktree_sweep::owners_among(&threads, |thread| settled(&tasks, thread), &real)
        };
        let planned = worktree_sweep::plan(&repo, owners, SystemTime::now());
        let mut counts = BTreeMap::<String, usize>::new();
        let mut freed = 0;
        for planned in &planned {
            let owner = if planned.owners.is_empty() { "no thread" } else { "thread" };
            let states: Vec<_> = planned.owners.iter().map(|owner| format!("{:?}", owner.state)).collect();
            let label = match &planned.verdict {
                Verdict::Remove { rule, .. } => {
                    // The disk the real worktree takes now, read only.
                    freed +=
                        ar_repo::worktree::disk_use(&real.join(planned.worktree.folder.strip_prefix(&repo).unwrap()));
                    let landed = ar_repo::worktree::check(&planned.worktree.folder, ar_repo::worktree::Rule::Landed);
                    let landed = if landed == ar_repo::worktree::Check::Removable { "landed" } else { "settled only" };
                    format!("remove ({owner}, {rule:?}, {landed})")
                }
                Verdict::Keep(Reason::Kept(kept)) => format!("keep ({owner}): {}", kept.describe()),
                Verdict::Keep(reason) => format!("keep ({owner} {}): {reason:?}", states.join(",")),
            };
            println!("{label}\t{}", planned.worktree.folder.display());
            *counts.entry(label).or_default() += 1;
        }
        println!("{} worktrees; removing frees {} MB", planned.len(), freed / 1_000_000);
        for (label, count) in counts {
            println!("{count}\t{label}");
        }
        assert!(planned.iter().all(|planned| planned.worktree.folder.exists()), "a plan removes nothing");
    }
}
