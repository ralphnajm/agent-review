//! The app's MCP servers at work (`ar_store::mcp` holds the list): the
//! values of their environment variables and headers, kept in the system's
//! keyring (or, without one, a file only the user reads); what each session
//! is started with; and the servers of the agents' own files, which come in
//! only when the user imports them (from Settings or setup, choosing which)
//! and are offered when new ones show up. The app never writes the agents' files.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gpui::{App, AppContext as _, Entity, Global, Task};

use ar_agents::{AgentKind, StartOptions};
use ar_data::{Actor, Hub};
use ar_store::mcp::{self as store, McpAction, McpServer, Own, Secrets};
use ar_store::settings;

use crate::{agents, clock, data, keyring};

/// Set to `file` to keep the values in the file even where there's a keyring
/// (a headless run, where a keyring would ask to be unlocked).
pub const KEEP_IN: &str = "AGENT_HUB_SECRETS";
/// How long starting up waits for the keyring before going on without it.
const KEYRING_WAIT: Duration = Duration::from_secs(3);
/// The keyring's entry holding every server's values.
const KEYRING: keyring::Item =
    keyring::Item { label: "Agent Hub: MCP servers", kind: "mcp-secrets", url: "agent-hub://mcp-servers" };

/// Where the values are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kept {
    /// Not read yet: the keyring hasn't answered.
    #[default]
    Unread,
    Keyring,
    /// A file only the user reads, without a keyring.
    File,
}

#[derive(Default)]
struct State {
    secrets: Secrets,
    kept: Kept,
    /// The servers in the agents' own files that aren't the app's yet.
    found: Vec<Own>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Told when the values, where they're kept or the servers found change.
pub struct Changed;

struct Notifier(Entity<Changed>);

impl Global for Notifier {}

/// What to observe to hear of [`Changed`].
pub fn changes(cx: &mut App) -> Entity<Changed> {
    if let Some(notifier) = cx.try_global::<Notifier>() {
        return notifier.0.clone();
    }
    let entity = cx.new(|_| Changed);
    cx.set_global(Notifier(entity.clone()));
    entity
}

fn changed(cx: &mut App) {
    changes(cx).update(cx, |_, cx| cx.notify());
}

/// The file the values are in without a keyring.
fn secrets_file() -> PathBuf {
    settings::data_dir().join("mcp-secrets.json")
}

/// Where the app writes what only lasts while it runs: each session's MCP configuration.
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map_or_else(|| settings::state_dir().join("run"), |dir| dir.join("agent-hub"))
}

/// Where the values are kept, for the settings to say.
pub fn kept() -> Kept {
    state().kept
}

/// The names of `server`'s environment variables or headers that have a value.
pub fn valued(server: &str) -> Vec<String> {
    state().secrets.of(server).map_or_default(|values| values.keys().cloned().collect())
}

/// The servers of the agents' own files that aren't the app's yet.
pub fn found() -> Vec<Own> {
    state().found.clone()
}

/// Gives `options` those of `servers` (the app's list) that are on,
/// themselves, after the servers it has, and has the agent leave out the
/// ones of its own files: for the short sessions that say how each server is
/// doing and sign in to one. Any thread.
pub fn for_session(options: &mut StartOptions, servers: &[McpServer]) {
    options.mcp_servers.extend(launched(servers).into_iter().map(|(_, server)| server));
    only_the_apps(options);
}

/// Gives `options` the app's gateway with every server of `hub`'s list
/// that's on behind it, and allows its search: what a thread of `agent`
/// works with, wherever it works and whoever it is (a chat, a ticket's
/// worker, a bot). The agent sees the gateway's two tools, however many
/// servers there are (`ar_tools::gateway`).
///
/// A server the user signed in to through `agent` is given itself: the agent
/// keeps that sign-in, and the gateway has none of its own.
pub fn for_thread(options: &mut StartOptions, hub: &Hub, agent: AgentKind) {
    let signed_in = hub.read(store::sign_ins).unwrap_or_default();
    let with_agent = |id: &str| {
        signed_in.iter().any(|sign_in| {
            sign_in.server == id && sign_in.agent == agent && sign_in.status == store::SignInStatus::Done
        })
    };
    let program = std::env::current_exe().ok();
    let mut behind = Vec::new();
    for (id, server) in launched(&servers(hub)) {
        if store::reserved(&server.name) {
            tracing::warn!(server = %server.name, "An MCP server has the name of one of the app's own: left out");
        } else if program.is_none() || with_agent(&id) {
            options.mcp_servers.push(server);
        } else {
            behind.push(server);
        }
    }
    if let Some(program) = program.filter(|_| !behind.is_empty()) {
        options.mcp_servers.push(ar_agents::mcp::gateway(&program, &behind, &|name| std::env::var(name).ok()));
        // Looking is free; a call is asked about as the tool it reaches.
        options.allowed_tools.push(format!("mcp__{}__{}", ar_agents::mcp::GATEWAY, ar_agents::mcp::GATEWAY_SEARCH));
    }
    only_the_apps(options);
}

/// Those of `servers` sessions get (`store::applying`), each by its id and
/// with its values.
fn launched(servers: &[McpServer]) -> Vec<(String, ar_agents::mcp::Server)> {
    let state = state();
    store::applying(servers)
        .into_iter()
        .map(|server| {
            if state.kept == Kept::Unread && !server.transport.secret_names().is_empty() {
                tracing::warn!(server = %server.name, "The keyring hasn't answered: an MCP server starts without its values");
            }
            (server.id.clone(), server.launch(&state.secrets))
        })
        .collect()
}

/// Has the agent load only the servers `options` names, not those of its own files.
fn only_the_apps(options: &mut StartOptions) {
    options.without_own_mcp = true;
    options.mcp_launcher = std::env::current_exe().ok();
    options.runtime_dir = Some(runtime_dir());
}

/// The app's list, read from `hub`.
pub fn servers(hub: &Hub) -> Vec<McpServer> {
    hub.read(store::all).unwrap_or_else(|err| {
        tracing::error!("Could not read the MCP servers: {err}");
        Vec::new()
    })
}

/// Reads the values, and looks for new servers in the agents' own files
/// (which aren't brought in until the user imports them). Before any session starts.
pub fn init(cx: &mut App) {
    // What an earlier run's sessions left: nothing of this run is there yet.
    let _ = std::fs::remove_dir_all(runtime_dir().join("mcp"));
    let hub = data::hub(cx);
    let file = secrets_file();
    if std::env::var_os(KEEP_IN).is_some_and(|keep| keep == "file") {
        loaded(Secrets::read_file(&file).unwrap_or_default(), Kept::File);
        after_load(cx);
        return;
    }
    // The keyring is only asked (and unlocked, if it's locked) once a server has a value in it.
    if !servers(&hub).iter().any(|server| !server.transport.secret_names().is_empty()) {
        loaded(Secrets::read_file(&file).unwrap_or_default(), Kept::Keyring);
        after_load(cx);
        return;
    }
    let read = keyring::read(KEYRING, cx);
    // Sessions resumed as the app starts need the values: wait a moment for
    // them, and no longer than that for a keyring that asks to be unlocked.
    match cx.foreground_executor().block_with_timeout(KEYRING_WAIT, read) {
        Ok(read) => {
            take(read, &file);
            after_load(cx);
        }
        Err(read) => {
            tracing::warn!("The keyring is slow to answer: MCP servers start without their values until it does");
            cx.spawn(async move |cx| {
                let read = read.await;
                cx.update(|cx| {
                    let saved_meanwhile = !state().secrets.is_empty();
                    take(read, &file);
                    if saved_meanwhile {
                        persist(cx);
                    }
                    after_load(cx);
                    changed(cx);
                });
            })
            .detach();
        }
    }
}

/// Takes what the keyring said: its values, or the file's without one.
fn take(read: anyhow::Result<Option<Vec<u8>>>, file: &Path) {
    match read {
        Ok(Some(bytes)) => match Secrets::from_bytes(&bytes) {
            Ok(secrets) => loaded(secrets, Kept::Keyring),
            Err(err) => {
                tracing::error!("Could not read the MCP servers' values from the keyring: {err}");
                loaded(Secrets::default(), Kept::Keyring);
            }
        },
        // Nothing there yet; what a run without a keyring left in the file moves over at the next change.
        Ok(None) => loaded(Secrets::read_file(file).unwrap_or_default(), Kept::Keyring),
        Err(err) => {
            tracing::warn!("No keyring to keep the MCP servers' values in ({err:#}): they're kept in a file");
            loaded(Secrets::read_file(file).unwrap_or_default(), Kept::File);
        }
    }
}

/// The values as read; what was saved while the keyring was awaited stays over them.
fn loaded(mut secrets: Secrets, kept: Kept) {
    let mut state = state();
    secrets.merge(std::mem::take(&mut state.secrets));
    state.secrets = secrets;
    state.kept = kept;
}

/// Once the values are read: a look for new servers in the agents' files, to offer.
fn after_load(cx: &mut App) {
    scan(data::settings().read(|settings| settings.projects.clone()), cx);
}

/// The servers in the agents' own files: the user's, and those of `projects`.
fn read_own(projects: &[PathBuf]) -> Vec<Own> {
    let Some(home) = std::env::home_dir() else { return Vec::new() };
    let mut own = Vec::new();
    for agent in AgentKind::ALL {
        let Some(adapter) = agents::adapter(agent) else { continue };
        let places = std::iter::once(None).chain(projects.iter().map(Some));
        for project in places {
            for found in adapter.own_mcp_servers(project.map(PathBuf::as_path), &home) {
                own.push(Own { agent, project: project.cloned(), found });
            }
        }
    }
    own
}

/// Copies the agents' files that can hold servers into today's backup
/// folder, under `mcp` with each file's whole path.
fn back_up(projects: &[PathBuf]) {
    let Some(home) = std::env::home_dir() else { return };
    let data_dir = settings::data_dir();
    let mut files = Vec::new();
    for agent in AgentKind::ALL {
        let Some(adapter) = agents::adapter(agent) else { continue };
        files.extend(adapter.mcp_config_files(None, &home));
        for project in projects {
            files.extend(adapter.mcp_config_files(Some(project), &home));
        }
    }
    files.sort();
    files.dedup();
    for file in files {
        let under: PathBuf = std::iter::once(Component::Normal("mcp".as_ref()))
            .chain(file.components().filter(|part| matches!(part, Component::Normal(_))))
            .collect();
        match ar_data::backup_file(&file, &under, &data_dir) {
            Ok(Some(copy)) => {
                tracing::info!("Copied {} to {} before importing its MCP servers", file.display(), copy.display());
            }
            Ok(None) => {}
            Err(err) => tracing::error!("Could not copy {} aside: {err}", file.display()),
        }
    }
}

/// A server of an agent's own files an import can bring in, and whether
/// the app's list has it already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub own: Own,
    pub listed: bool,
}

/// Looks, off the UI thread, for what an import from the agents' own files
/// (the user's, and those of `projects`) can bring in: each server once.
pub fn candidates(projects: Vec<PathBuf>, cx: &mut App) -> Task<Vec<Candidate>> {
    let hub = data::hub(cx);
    cx.background_spawn(async move {
        let existing = servers(&hub);
        let mut keys = std::collections::BTreeSet::new();
        read_own(&projects)
            .into_iter()
            .filter(|own| keys.insert(own.key()))
            .filter(|own| !store::reserved(&own.found.name))
            .map(|own| Candidate { listed: store::listed(&own, &existing), own })
            .collect()
    })
}

/// Brings `chosen` into the app's list, with their values, after copying the
/// agents' files (the user's and those of `projects`) aside. The others of
/// `shown` aren't offered again.
pub fn import_chosen(chosen: &[Own], shown: &[Own], projects: &[PathBuf], cx: &mut App) {
    if !chosen.is_empty() {
        back_up(projects);
    }
    let hub = data::hub(cx);
    import(chosen, shown.iter().map(Own::key).collect(), &hub, cx);
}

/// Brings `own` into the app's list, with their values, and notes them and
/// `dealt_with` (keys) as seen.
fn import(own: &[Own], dealt_with: Vec<String>, hub: &Hub, cx: &mut App) {
    let existing = match hub.read(store::all) {
        Ok(read) => read,
        Err(err) => {
            tracing::error!("Could not read the MCP servers: {err}");
            return;
        }
    };
    // What the user chose comes in, even one they had left or deleted before.
    let mut imports =
        store::plan_import(own, &existing, &state().secrets, &std::collections::BTreeSet::new(), clock::now());
    for key in dealt_with {
        if !imports.seen.contains(&key) {
            imports.seen.push(key);
        }
    }
    let count = imports.servers.len();
    if !imports.values.is_empty() {
        let mut state = state();
        for (id, values) in &imports.values {
            state.secrets.set(id, values.clone());
        }
    }
    let seen = imports.seen.clone();
    if let Err(err) = hub.apply(&Actor::App, &McpAction::Import { servers: imports.servers, seen: imports.seen }) {
        tracing::error!("Could not import the agents' MCP servers: {err}");
        return;
    }
    if count > 0 {
        tracing::info!(count, "Imported MCP servers from the agents' own configuration");
    }
    if !imports.values.is_empty() {
        persist(cx);
    }
    state().found.retain(|found| !seen.contains(&found.key()));
    changed(cx);
}

/// Looks, off the UI thread, for servers in the agents' own files (the
/// user's and those of `projects`) that the app hasn't dealt with.
pub fn scan(projects: Vec<PathBuf>, cx: &mut App) {
    let hub = data::hub(cx);
    cx.spawn(async move |cx| {
        let found = cx
            .background_spawn(async move {
                let seen = hub.read(store::seen).unwrap_or_default();
                let mut own = read_own(&projects);
                own.retain(|own| !seen.contains(&own.key()));
                let mut keys = std::collections::BTreeSet::new();
                own.retain(|own| keys.insert(own.key()));
                (projects, own)
            })
            .await;
        cx.update(|cx| {
            let (projects, own) = found;
            let fresh = {
                let mut state = state();
                // What was looked at is as found now; the rest stays.
                let looked = |found: &Own| found.project.as_ref().is_none_or(|project| projects.contains(project));
                let before = state.found.clone();
                state.found.retain(|found| !looked(found));
                state.found.extend(own);
                state.found != before
            };
            if fresh {
                changed(cx);
            }
        });
    })
    .detach();
}

/// Brings the found server with `key` into the app's list.
pub fn import_found(key: &str, cx: &mut App) {
    let own: Vec<Own> = state().found.iter().filter(|found| found.key() == key).cloned().collect();
    let projects = data::settings().read(|settings| settings.projects.clone());
    import_chosen(&own, &own, &projects, cx);
}

/// Leaves the found server with `key` where it is, for good.
pub fn ignore_found(key: &str, cx: &mut App) {
    state().found.retain(|found| found.key() != key);
    data::apply(Actor::App, McpAction::Import { servers: Vec::new(), seen: vec![key.to_owned()] }, cx);
    changed(cx);
}

/// Saves `server` (a new one, or one changed), with `values` for its
/// environment variables or headers: a name without one keeps the value it had.
pub fn save(server: McpServer, values: BTreeMap<String, String>, cx: &mut App) {
    {
        let mut state = state();
        let mut kept = state.secrets.of(&server.id).cloned().unwrap_or_default();
        kept.extend(values);
        kept.retain(|name, _| server.transport.secret_names().contains(name));
        state.secrets.set(&server.id, kept);
    }
    persist(cx);
    data::apply(Actor::Operator, McpAction::Save { server }, cx);
    changed(cx);
}

/// Deletes the server `id` and its values.
pub fn delete(id: &str, cx: &mut App) {
    state().secrets.remove(id);
    persist(cx);
    data::apply(Actor::Operator, McpAction::Delete { id: id.to_owned() }, cx);
    changed(cx);
}

/// Writes the values where they're kept: the keyring, or else the file.
fn persist(cx: &mut App) {
    let (secrets, kept) = {
        let state = state();
        (state.secrets.clone(), state.kept)
    };
    let file = secrets_file();
    match kept {
        // Not read yet: written once the keyring has answered and the values are merged.
        Kept::Unread => {}
        Kept::File => write_file(&secrets, &file),
        Kept::Keyring => {
            let write = keyring::write(KEYRING, &secrets.to_bytes(), cx);
            cx.spawn(async move |cx| match write.await {
                // What a run without a keyring left in the file is in the keyring now.
                Ok(()) => {
                    let _ = std::fs::remove_file(&file);
                }
                Err(err) => {
                    tracing::warn!(
                        "Could not write to the keyring ({err:#}): the MCP servers' values are kept in a file"
                    );
                    write_file(&secrets, &file);
                    state().kept = Kept::File;
                    cx.update(changed);
                }
            })
            .detach();
        }
    }
}

fn write_file(secrets: &Secrets, file: &Path) {
    if let Err(err) = secrets.write_file(file) {
        tracing::error!("Could not save the MCP servers' values in {}: {err}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use ar_store::mcp::Transport;

    use super::*;

    fn server(name: &str, enabled: bool) -> McpServer {
        McpServer {
            id: format!("{name}-id"),
            name: name.into(),
            transport: Transport::Stdio {
                command: format!("{name}-mcp"),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            },
            enabled,
            created: 1,
            imported_from: None,
        }
    }

    /// The names of the servers behind the gateway `options` were given.
    fn behind(options: &StartOptions) -> Vec<String> {
        let gateway = options.mcp_servers.iter().find(|server| server.name == ar_agents::mcp::GATEWAY).unwrap();
        let ar_agents::mcp::Transport::Stdio { args, .. } = &gateway.transport else { panic!("a stdio gateway") };
        ar_agents::mcp::gateway_servers(&args[1]).unwrap().into_iter().map(|planned| planned.name).collect()
    }

    /// The shape of a list from before servers were everyone's: one that was
    /// every repo's and two that were one repo's. Each kind of session gets
    /// every one that's on behind the gateway, wherever it works.
    #[test]
    fn every_session_gets_every_server_thats_on() {
        let hub = Hub::in_memory().unwrap();
        for server in [server("thunderbird", true), server("sentry", true), server("linear-server", true)] {
            hub.apply(&Actor::Operator, &McpAction::Save { server }).unwrap();
        }
        hub.apply(&Actor::Operator, &McpAction::Save { server: server("off", false) }).unwrap();
        let every = ["linear-server", "sentry", "thunderbird"];
        // A chat (Claude Code), a ticket's worker in another repo's worktree
        // (Codex) and a bot in its home (Claude Code): what a thread starts
        // with doesn't depend on where it works or whose it is.
        for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Claude] {
            let mut options = StartOptions::default();
            for_thread(&mut options, &hub, agent);
            assert_eq!(behind(&options), every);
            assert!(options.without_own_mcp);
        }
        // The short sessions that say how the servers are doing get them too.
        let mut options = StartOptions::default();
        for_session(&mut options, &servers(&hub));
        let names: Vec<&str> = options.mcp_servers.iter().map(|server| server.name.as_str()).collect();
        assert_eq!(names, every);
    }
}
