//! The accounts the app syncs with (`ar_tasks::connection`): the Linear API
//! key and the GitHub token, kept in the system's keyring under the app's own
//! name (or, without one, in a file only the user reads), never in the
//! settings file, the data layer or a log; and the connectors that check
//! them (`ar_linear`, `ar_github`). What the connectors read goes to the data
//! layer as a `Connection`, which the settings follow.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, bail};
use gpui::{App, AppContext as _, Entity, Global, Task};

use ar_data::sync::Connector;
use ar_data::{Actor, Hub};
use ar_store::settings;
use ar_tasks::{ConnectionAction, Host};

use crate::keyring;

/// Where a host's token is kept.
#[derive(Debug, Clone, Copy)]
struct Place {
    keyring: keyring::Item,
    /// Its file without a keyring, in the data folder.
    file: &'static str,
    /// What it's called to the user.
    what: &'static str,
}

fn place(host: Host) -> Place {
    match host {
        Host::Linear => Place {
            keyring: keyring::Item {
                label: "Agent Hub: Linear API key",
                kind: "linear-api-key",
                url: "agent-hub://linear-api-key",
            },
            file: "linear-api-key",
            what: "Linear API key",
        },
        Host::Github => Place {
            keyring: keyring::Item {
                label: "Agent Hub: GitHub token",
                kind: "github-token",
                url: "agent-hub://github-token",
            },
            file: "github-token",
            what: "GitHub token",
        },
    }
}

/// What the app knows of a token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Known {
    /// Not read yet: the keyring is only asked once, at start.
    #[default]
    Unread,
    Reading,
    Read(Option<String>),
}

#[derive(Default)]
struct Slot {
    token: Known,
    /// Whether it's kept in the file rather than the keyring.
    in_file: bool,
}

static STATE: LazyLock<Mutex<BTreeMap<Host, Slot>>> = LazyLock::new(Mutex::default);

fn state() -> MutexGuard<'static, BTreeMap<Host, Slot>> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the GitHub CLI's token may be used: not after Disconnect.
static CLI_ALLOWED: AtomicBool = AtomicBool::new(true);

/// Told when a token is read, saved or cleared.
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

fn file(host: Host) -> PathBuf {
    settings::data_dir().join(place(host).file)
}

/// Whether the tokens are to be kept in files even where there's a keyring
/// (a headless run, where a keyring would ask to be unlocked).
fn file_only() -> bool {
    std::env::var_os(crate::mcp::KEEP_IN).is_some_and(|keep| keep == "file")
}

/// Whether `host` has a token saved, once it's been read.
pub fn has_token(host: Host) -> Option<bool> {
    match state().get(&host).map(|slot| &slot.token) {
        None | Some(Known::Unread | Known::Reading) => None,
        Some(Known::Read(token)) => Some(token.is_some()),
    }
}

/// The token saved for `host`, as read; none until it has been. Any thread.
pub fn token(host: Host) -> Option<String> {
    match state().get(&host).map(|slot| &slot.token) {
        Some(Known::Read(token)) => token.clone(),
        _ => None,
    }
}

/// Reads the tokens that haven't been, for [`has_token`] and the connectors to know them; [`changes`]
/// tells as each is read.
pub fn read_soon(cx: &mut App) {
    for host in Host::ALL {
        {
            let mut state = state();
            let slot = state.entry(host).or_default();
            if slot.token != Known::Unread {
                continue;
            }
            slot.token = Known::Reading;
        }
        read(host, cx).detach();
    }
}

fn read(host: Host, cx: &mut App) -> Task<()> {
    let read_file = move || std::fs::read_to_string(file(host)).ok().map(|token| token.trim().to_owned());
    let read = if file_only() { None } else { Some(keyring::read(place(host).keyring, cx)) };
    cx.spawn(async move |cx| {
        let (token, in_file) = match read {
            None => (read_file(), true),
            Some(read) => match read.await {
                Ok(bytes) => (bytes.and_then(|bytes| String::from_utf8(bytes).ok()), false),
                Err(err) => {
                    tracing::warn!("No keyring to keep the {} in ({err:#}): it's kept in a file", place(host).what);
                    (read_file(), true)
                }
            },
        };
        let token = token.filter(|token| !token.is_empty());
        {
            let mut state = state();
            let slot = state.entry(host).or_default();
            // A token saved or cleared while this read was under way is the one.
            if !matches!(slot.token, Known::Read(_)) {
                *slot = Slot { token: Known::Read(token), in_file };
            }
        }
        cx.update(changed);
    })
}

/// Whether `token` can be one: a single line, since it goes in a header.
pub fn check_token(token: &str) -> Result<()> {
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("That doesn't look like a token: it has spaces or line breaks");
    }
    Ok(())
}

/// Keeps `token` as `host`'s, in place of any other, and connects: the connector checks it.
pub fn save(host: Host, token: &str, cx: &mut App) -> Task<Result<()>> {
    let token = token.trim().to_owned();
    if let Err(err) = check_token(&token) {
        return Task::ready(Err(err));
    }
    let place = place(host);
    let in_file = file_only() || state().get(&host).is_some_and(|slot| slot.in_file);
    let write = (!in_file).then(|| keyring::write(place.keyring, token.as_bytes(), cx));
    cx.spawn(async move |cx| {
        let in_file = match write {
            None => {
                write_file(host, &token)?;
                true
            }
            Some(write) => match write.await {
                Ok(()) => false,
                Err(err) => {
                    tracing::warn!("Could not write to the keyring ({err:#}): the {} is kept in a file", place.what);
                    write_file(host, &token)?;
                    true
                }
            },
        };
        state().insert(host, Slot { token: Known::Read(Some(token)), in_file });
        if host == Host::Github {
            CLI_ALLOWED.store(true, Ordering::Release);
        }
        // The token is in place before the connector is told to look at it.
        cx.update(|cx| {
            changed(cx);
            crate::data::apply(Actor::Operator, ConnectionAction::TokenSaved { host }, cx);
        });
        Ok(())
    })
}

/// Forgets `host`'s saved token. GitHub then falls back to the GitHub CLI's, if allowed.
pub fn clear(host: Host, cx: &mut App) -> Task<Result<()>> {
    let removed: Result<()> = match std::fs::remove_file(file(host)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    };
    let delete = (!file_only()).then(|| keyring::delete(place(host).keyring, cx));
    cx.spawn(async move |cx| {
        if let Some(delete) = delete
            && let Err(err) = delete.await
        {
            tracing::warn!("Could not remove the {} from the keyring: {err:#}", place(host).what);
        }
        removed?;
        state().insert(host, Slot { token: Known::Read(None), in_file: false });
        cx.update(changed);
        Ok(())
    })
}

/// Stops syncing through `host`: forgets its token, and the GitHub CLI's isn't used
/// until the user connects again. What was synced stays.
pub fn disconnect(host: Host, cx: &mut App) -> Task<Result<()>> {
    if host == Host::Github {
        CLI_ALLOWED.store(false, Ordering::Release);
    }
    let cleared = clear(host, cx);
    cx.spawn(async move |cx| {
        let cleared = cleared.await;
        cx.update(|cx| crate::data::apply(Actor::Operator, ConnectionAction::Disconnect { host }, cx));
        cleared
    })
}

/// What the Clear button of a saved token does: Linear has nothing else to use, so it
/// disconnects; GitHub looks at what the GitHub CLI has, which the connector checks now.
pub fn forget(host: Host, cx: &mut App) -> Task<Result<()>> {
    if host == Host::Linear {
        return disconnect(host, cx);
    }
    let cleared = clear(host, cx);
    cx.spawn(async move |cx| {
        let cleared = cleared.await;
        cx.update(|cx| sync_now(host, cx));
        cleared
    })
}

/// The host whose token the setting `id` holds.
pub fn host_of(id: &str) -> Option<Host> {
    match id {
        "integrations.linear_key" => Some(Host::Linear),
        "integrations.github_token" => Some(Host::Github),
        _ => None,
    }
}

/// Connects `host` again with what's there (the GitHub CLI's token), and checks it now.
pub fn sync_now(host: Host, cx: &mut App) {
    if host == Host::Github {
        CLI_ALLOWED.store(true, Ordering::Release);
    }
    crate::data::apply(Actor::Operator, ConnectionAction::SyncNow { host }, cx);
}

/// Writes `token` to its file, which only the user can read.
fn write_file(host: Host, token: &str) -> Result<()> {
    use std::io::Write as _;

    let file = file(host);
    let dir = file.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    // A temporary file is the user's alone from the start.
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(token.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(&file)?;
    Ok(())
}

/// The connectors of Linear and GitHub, which check the connection.
pub fn connectors(hub: &Arc<Hub>) -> Vec<Box<dyn Connector>> {
    // Reading a token needs the app's executor; the connectors only see what it read.
    let off = hub
        .read(|read| ar_tasks::connection::connection(read, Host::Github))
        .ok()
        .flatten()
        .is_some_and(|connection| !connection.on);
    CLI_ALLOWED.store(!off, Ordering::Release);
    let github = ar_github::Sources {
        saved: Arc::new(|| token(Host::Github)),
        cli_allowed: Arc::new(|| CLI_ALLOWED.load(Ordering::Acquire)),
        cli: Arc::new(ar_github::gh_auth_token),
        repos: Arc::new(|| crate::data::settings().read(|settings| settings.repos.clone())),
    };
    vec![
        Box::new(
            ar_linear::LinearConnector::new(Arc::new(|| token(Host::Linear)))
                .with_on_screen(Arc::new(crate::connectors::tasks_on_screen)),
        ),
        Box::new(ar_github::GithubConnector::new(github).with_on_screen(Arc::new(crate::connectors::on_screen))),
    ]
}
