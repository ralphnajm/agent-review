//! The app's MCP servers at work (`ar_store::mcp` holds the list): the
//! values of their environment variables and headers, kept in the system's
//! keyring (or, without one, a file only the user reads); what each session
//! is started with; and the servers of the agents' own files, brought in once
//! and offered when new ones show up. The app never writes the agents' files.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gpui::{App, AppContext as _, Entity, Global, Task};

use ar_agents::{AgentKind, StartOptions};
use ar_data::{Actor, Hub};
use ar_store::mcp::{self as store, McpAction, McpServer, Own, Secrets};
use ar_store::settings;

use crate::{agents, clock, data};

/// Set to `file` to keep the values in the file even where there's a keyring
/// (a headless run, where a keyring would ask to be unlocked).
const KEEP_IN: &str = "AGENT_HUB_SECRETS";
/// How long starting up waits for the keyring before going on without it.
const KEYRING_WAIT: Duration = Duration::from_secs(3);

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

/// Gives `options` those of `servers` (the app's list) that a session in
/// `project` gets (the bot `bot`'s own session, if it's one), after the
/// servers it has, and has the agent leave out the ones of its own files. Any thread.
pub fn for_session(options: &mut StartOptions, servers: &[McpServer], project: &Path, bot: Option<&str>) {
    {
        let state = state();
        for server in store::applying(servers, project, bot) {
            if state.kept == Kept::Unread && !server.transport.secret_names().is_empty() {
                tracing::warn!(server = %server.name, "The keyring hasn't answered: an MCP server starts without its values");
            }
            options.mcp_servers.push(server.launch(&state.secrets));
        }
    }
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

/// The bot whose home `folder` is, if it's one.
pub fn bot_of(folder: &Path) -> Option<String> {
    let rest = folder.strip_prefix(settings::bots_dir()).ok()?;
    let mut parts = rest.components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(id)), None) => Some(id.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// Reads the values, brings in the agents' own servers the first time, and
/// looks for new ones. Before any session starts.
pub fn init(cx: &mut App) {
    // What an earlier run's sessions left: nothing of this run is there yet.
    let _ = std::fs::remove_dir_all(runtime_dir().join("mcp"));
    let hub = data::hub(cx);
    let file = secrets_file();
    if std::env::var_os(KEEP_IN).is_some_and(|keep| keep == "file") {
        loaded(Secrets::read_file(&file).unwrap_or_default(), Kept::File);
        after_load(&hub, cx);
        return;
    }
    // The keyring is only asked (and unlocked, if it's locked) once a server has a value in it.
    if !servers(&hub).iter().any(|server| !server.transport.secret_names().is_empty()) {
        loaded(Secrets::read_file(&file).unwrap_or_default(), Kept::Keyring);
        after_load(&hub, cx);
        return;
    }
    let read = keyring::read(cx);
    // Sessions resumed as the app starts need the values: wait a moment for
    // them, and no longer than that for a keyring that asks to be unlocked.
    match cx.foreground_executor().block_with_timeout(KEYRING_WAIT, read) {
        Ok(read) => {
            take(read, &file);
            after_load(&hub, cx);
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
                    after_load(&hub, cx);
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

/// Once the values are read: the first import, or a look for new servers.
fn after_load(hub: &Hub, cx: &mut App) {
    let first = !hub.read(store::imported).unwrap_or(true);
    let projects = data::settings().read(|settings| settings.projects.clone());
    if first {
        // Once, before anything else uses the list: the files are small.
        let own = read_own(&projects);
        back_up(&projects);
        import(&own, true, hub, cx);
    } else {
        scan(projects, cx);
    }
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

/// Brings `own` into the app's list, with their values; `first` for the one-time import.
fn import(own: &[Own], first: bool, hub: &Hub, cx: &mut App) {
    let (existing, seen) = match hub.read(|read| Ok((store::all(read)?, store::seen(read)?))) {
        Ok(read) => read,
        Err(err) => {
            tracing::error!("Could not read the MCP servers: {err}");
            return;
        }
    };
    let imports = store::plan_import(own, &existing, &state().secrets, &seen, clock::now());
    let count = imports.servers.len();
    if !imports.values.is_empty() {
        let mut state = state();
        for (id, values) in &imports.values {
            state.secrets.set(id, values.clone());
        }
    }
    if let Err(err) = hub.apply(&Actor::App, &McpAction::Import { servers: imports.servers, seen: imports.seen, first })
    {
        tracing::error!("Could not import the agents' MCP servers: {err}");
        return;
    }
    if count > 0 {
        tracing::info!(count, "Imported MCP servers from the agents' own configuration");
    }
    if !imports.values.is_empty() {
        persist(cx);
    }
    state().found.retain(|found| !own.iter().any(|own| own.key() == found.key()));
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
    let hub = data::hub(cx);
    import(&own, false, &hub, cx);
}

/// Leaves the found server with `key` where it is, for good.
pub fn ignore_found(key: &str, cx: &mut App) {
    state().found.retain(|found| found.key() != key);
    data::apply(Actor::App, McpAction::Import { servers: Vec::new(), seen: vec![key.to_owned()], first: false }, cx);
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
            let write = keyring::write(&secrets.to_bytes(), cx);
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

/// The system's keyring: one item holding every value.
mod keyring {
    use super::{App, Task};

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    mod system {
        use gpui::AppContext as _;

        use super::{App, Task};

        const LABEL: &str = "Agent Hub: MCP servers";
        const ATTRIBUTES: [(&str, &str); 2] = [("application", "agent-hub"), ("kind", "mcp-secrets")];

        pub fn read(cx: &App) -> Task<anyhow::Result<Option<Vec<u8>>>> {
            cx.background_spawn(async {
                let keyring = oo7::Keyring::new().await?;
                keyring.unlock().await?;
                let Some(item) = keyring.search_items(&ATTRIBUTES).await?.into_iter().next() else { return Ok(None) };
                item.unlock().await?;
                Ok(Some(item.secret().await?.to_vec()))
            })
        }

        pub fn write(bytes: &[u8], cx: &App) -> Task<anyhow::Result<()>> {
            let bytes = bytes.to_vec();
            cx.background_spawn(async move {
                let keyring = oo7::Keyring::new().await?;
                keyring.unlock().await?;
                keyring.create_item(LABEL, &ATTRIBUTES, bytes, true).await?;
                Ok(())
            })
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    mod system {
        use gpui::AppContext as _;

        use super::{App, Task};

        const URL: &str = "agent-hub://mcp-servers";

        pub fn read(cx: &App) -> Task<anyhow::Result<Option<Vec<u8>>>> {
            let read = cx.read_credentials(URL);
            cx.background_spawn(async move { Ok(read.await?.map(|(_, bytes)| bytes)) })
        }

        pub fn write(bytes: &[u8], cx: &App) -> Task<anyhow::Result<()>> {
            cx.write_credentials(URL, "mcp-servers", bytes)
        }
    }

    /// The values as they were written, if any were.
    pub fn read(cx: &App) -> Task<anyhow::Result<Option<Vec<u8>>>> {
        system::read(cx)
    }

    pub fn write(bytes: &[u8], cx: &App) -> Task<anyhow::Result<()>> {
        system::write(bytes, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bots_home_says_whose_session_it_is() {
        let bots = settings::bots_dir();
        assert_eq!(bot_of(&bots.join("b1")), Some("b1".into()));
        assert_eq!(bot_of(&bots.join("b1").join("memory")), None);
        assert_eq!(bot_of(Path::new("/somewhere/else")), None);
    }
}
