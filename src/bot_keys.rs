//! The bots' keys in this run of the app (see [`ar_tools::keys`]): in memory only, one for each bot
//! that exists, made when the bot first shows (at start, made, restored) and ended when it's
//! deleted or the app quits. Pausing a bot suspends its key (calls are refused until it resumes: its own
//! session keeps the same key), and each key has a rate limit ([`check_call`]).

use std::path::Path;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Instant;

use ar_agents::mcp::Secret;
use ar_store::bots::Bot;
use ar_tools::ipc::Envelope;
use ar_tools::keys::{self, Guard, Keys, Over, Resolved};

static KEYS: LazyLock<Mutex<Keys>> = LazyLock::new(Mutex::default);

static GUARD: LazyLock<Mutex<Guard>> = LazyLock::new(Mutex::default);

fn keys() -> std::sync::MutexGuard<'static, Keys> {
    KEYS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn guard() -> std::sync::MutexGuard<'static, Guard> {
    GUARD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts a call of `bot`'s key against its rate limit.
///
/// # Errors
/// When it's over the limit: what the call is answered, and whether the bot is told now.
pub fn check_call(bot: &str) -> Result<(), Over> {
    guard().call(bot, Instant::now())
}

/// Whether `bot` is to be told of a limit it hit now: once a minute at most.
pub fn limit_notice_due(bot: &str) -> bool {
    guard().notice_due(bot, Instant::now())
}

/// Holds `bot`'s key while it's paused: calls with it are refused until [`resume`].
pub fn suspend(bot: &str) {
    keys().suspend(bot);
}

pub fn resume(bot: &str) {
    keys().resume(bot);
}

/// Ends `bot`'s key: it was deleted.
pub fn end(bot: &str) {
    keys().end(bot);
    guard().forget(bot);
}

/// Gives each of `bots` a key and ends the keys of any other: those deleted, or gone.
pub fn sync(bots: &[Bot]) {
    let mut keys = keys();
    keys.retain(|id| bots.iter().any(|bot| bot.id == id));
    for bot in bots {
        keys.ensure(&bot.id);
    }
}

/// Settles who `envelope` is from (see [`keys::resolve`]); `thread_of_bot` is the bot's own thread.
pub fn resolve(envelope: Envelope, thread_of_bot: impl Fn(&str) -> Option<String>) -> Result<Resolved, String> {
    keys::resolve(&keys(), envelope, thread_of_bot)
}

/// The variables for the agent session of `bot` (none for any other session: a worker's or a chat's
/// never has a key), reaching the app at `socket`, with the shim first on `PATH`.
pub fn session_env(bot: Option<&str>, socket: Option<&Path>) -> Vec<(String, Secret)> {
    env_of(&keys(), bot, socket, &ar_store::shim::bin_dir(), std::env::var_os("PATH").as_deref())
}

/// The variables a bot's script runs with, as it starts: the key, the app's socket, the bot's id and
/// `PATH` with the shim first. None when the bot has no key (it was deleted) or is paused.
pub fn script_env(bot: &str) -> Option<Vec<(String, String)>> {
    if keys().is_suspended(bot) {
        return None;
    }
    let socket = ar_tools::ipc::socket_path();
    let env =
        env_of(&keys(), Some(bot), Some(&socket), &ar_store::shim::bin_dir(), std::env::var_os("PATH").as_deref());
    (!env.is_empty()).then(|| env.into_iter().map(|(name, value)| (name, value.expose().to_owned())).collect())
}

fn env_of(
    keys: &Keys,
    bot: Option<&str>,
    socket: Option<&Path>,
    shim_dir: &Path,
    path: Option<&std::ffi::OsStr>,
) -> Vec<(String, Secret)> {
    let (Some(bot), Some(socket)) = (bot, socket) else { return Vec::new() };
    let Some(key) = keys.key_of(bot) else { return Vec::new() };
    keys::session_env(&key, socket, bot, shim_dir, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bots_own_session_gets_the_variables() {
        let mut keys = Keys::default();
        let key = keys.issue("bob");
        let socket = Path::new("/run/app.sock");
        let env = |bot| env_of(&keys, bot, Some(socket), Path::new("/shim"), None);
        let names: Vec<_> = env(Some("bob")).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["AGENT_HUB_KEY", "AGENT_HUB_APP_SOCKET", "AGENT_HUB_BOT", "PATH"]);
        assert_eq!(env(Some("bob"))[0].1.expose(), key.expose());
        // A worker's or a chat's session has no bot; a bot with no key (deleted) gets nothing.
        assert_eq!(env(None).len(), 0);
        assert_eq!(env(Some("gone")).len(), 0);
        assert_eq!(env_of(&keys, Some("bob"), None, Path::new("/shim"), None).len(), 0);
    }
}
