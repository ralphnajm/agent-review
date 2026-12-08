//! The agents as the sync engine's connectors (`ar_data::sync`): each agent's
//! CLI is a service the app pulls from on the engine's worker threads. A pull
//! reads the agent's plan usage when it's due or asked for
//! (`ar_data::usage`), and answers what the app asked of the agent
//! (`ar_data::catalog`): its readiness, models and offer in a project, from a
//! short session there, and a project's setup, from the agent's files.

use std::cell::Cell;
use std::path::Path;
use std::time::{Duration, Instant};

use ar_agents::usage::{ResetRequest, UsageStatus};
use ar_agents::{
    Adapter, Capabilities, DetectedAgent, Event, McpStatus, ModelOption, Readiness, SlashCommand, StartOptions,
    Subagent,
};
use ar_data::catalog::{self, Asked, CatalogAction, CatalogRequest};
use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::usage::{APPLY_RESET, AgentUsage, UsageAction, UsageRefresh, key as usage_key};
use ar_data::{Action, Effect, Entity as _};
use ar_store::git_data::{self, GitAction, GitRequest};
use ar_store::mcp::{self as mcp_data, McpAction, McpServer, McpSignIn};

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
            let project = request.project;
            match request.asked {
                Asked::Setup => {
                    let config = self.adapter.project_config(&project, &home);
                    actions.push(Box::new(CatalogAction::SetUp { agent, project, asked_at: started, config }));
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
                        if ready { self.probe(&project, ctx) } else { Probe::default() };
                    // The project's files say which commands are skills, which the agent says
                    // only once a conversation starts.
                    if let Some(offered) = capabilities.as_mut() {
                        let files = self.adapter.project_config(&project, &home);
                        with_files(offered, files.commands, files.subagents);
                    }
                    let (model, effort) = settings.unwrap_or_default();
                    actions.push(Box::new(CatalogAction::Offered {
                        agent,
                        version: version.clone(),
                        project,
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

    /// Asks the agent, in a short session in `project`, what it offers.
    fn probe(&self, project: &Path, ctx: &Context<'_>) -> Probe {
        let mut probe = Probe::default();
        // With the MCP servers a thread there would get, so it says how they're doing.
        let options = session_options(project, ctx);
        let session = match self.adapter.launch(&self.agent, project, &options) {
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
    fn next_pull(&self, ctx: &Context<'_>) -> Option<Duration> {
        Some(Duration::from_secs(u64::try_from(self.usage_due(self.refresh_generation(ctx), ctx) - now()).unwrap_or(0)))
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
        let options = session_options(&asked.project, ctx);
        // The agent knows the server by its name.
        let name = ctx.read(|read| read.get::<McpServer>(&asked.server))?.map(|server| server.name);
        let result = match name {
            Some(name) => {
                self.adapter.sign_in_mcp(&self.agent, &asked.project, &name, &options).map_err(|err| format!("{err:#}"))
            }
            None => Err("The server is gone".to_owned()),
        };
        let failed = result.as_ref().err().cloned();
        let (agent, project) = (self.agent.kind, asked.project);
        ctx.apply(&McpAction::SignedIn { agent, server: asked.server, project, result })?;
        Ok(failed.map_or(Outcome::Done, |message| Outcome::Rejected { message }))
    }
}

/// What a session in `project` starts with, as far as its MCP servers go:
/// the user's for the project (a bot's own, in its home), and no others.
fn session_options(project: &Path, ctx: &Context<'_>) -> StartOptions {
    let mut options = StartOptions::default();
    let bot = crate::mcp::bot_of(project);
    let servers = ctx.read(mcp_data::all).unwrap_or_default();
    crate::mcp::for_session(&mut options, &servers, project, bot.as_deref());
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

/// The app's own connectors, beside the agents': git, and the people the
/// views show (`ar_profiles`).
pub fn app_connectors() -> Vec<Box<dyn Connector>> {
    let profiles = ar_profiles::Profiles::new(ar_store::settings::cache_dir().join("profiles"));
    vec![Box::new(GitConnector), Box::new(ar_profiles::data::ProfileConnector::new(profiles))]
}

/// Git, as the sync engine's connector: it reads the folders the app asks
/// for (`ar_store::git_data`), on the engine's thread, so the views never
/// run git themselves.
pub struct GitConnector;

impl Connector for GitConnector {
    fn name(&self) -> &str {
        git_data::CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        Schedule { interval: None, triggers: vec![Trigger::Change(GitRequest::KIND)], ..Schedule::default() }
    }

    /// Git is local: it's always there to ask.
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let started = now();
        let requests = ctx.read(git_data::requests)?;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        for request in requests {
            if ctx.is_stopping() {
                break;
            }
            let state = git_data::read_folder(&request.folder, started);
            actions.push(Box::new(GitAction::Read { state: Box::new(state), asked_at: started }));
        }
        Ok(actions)
    }

    /// Carries out what the app queued for git: removing a done thread's
    /// worktree (checked again first). What happened is recorded for the
    /// thread, with the project's folder read again.
    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        if effect.kind != git_data::REMOVE_WORKTREE {
            return Ok(Outcome::Rejected { message: format!("Git doesn't do {}", effect.kind) });
        }
        let request: git_data::RemoveWorktree = serde_json::from_value(effect.payload.clone())
            .map_err(|err| SyncError::Failed(format!("Unreadable request: {err}")))?;
        let result = git_data::remove_worktree(&request, now()).map(|main| main.map(Box::new));
        if request.deleted_chat
            && let Err(err) = &result
        {
            tracing::warn!(folder = %request.folder.display(), "Kept a deleted chat's worktree: {err}");
        }
        let failed = result.as_ref().err().cloned();
        ctx.apply(&GitAction::Removed { thread: request.thread, folder: request.folder, result })?;
        Ok(failed.map_or(Outcome::Done, |message| Outcome::Rejected { message }))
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
}
