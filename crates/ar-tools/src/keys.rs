//! A key per bot, so a bot's own scripts can call the app as that bot
//! (`agent-hub call`, `agent-hub notify`).
//!
//! Keys live in the app's memory only: they are made when the app starts (or
//! when a bot is made or restored), and end when the bot is deleted or the
//! app quits. On the app's socket a key *is* the caller's identity: the call
//! runs as that bot, in the bot's own thread, with the bot's tools, whatever
//! else the request says. A key is never logged, printed or written to disk.

use std::collections::HashMap;
use std::path::Path;

use ar_agents::mcp::Secret;
use serde::{Deserialize, Serialize};

use crate::ipc::{Envelope, Request};

/// The variables a bot's session and scripts get.
pub const KEY_VARIABLE: &str = "AGENT_HUB_KEY";
pub const SOCKET_VARIABLE: &str = ar_agents::mcp::GATEWAY_APP_SOCKET;
pub const BOT_VARIABLE: &str = "AGENT_HUB_BOT";
/// The run a script belongs to, which names the script in a notice.
pub const RUN_VARIABLE: &str = "AGENT_HUB_RUN";

/// A bot's key: 32 random bytes, in hex. Its `Debug` output hides it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Key(String);

impl Key {
    /// A new random key.
    ///
    /// # Panics
    /// When the system has no randomness, which no key can be made without.
    pub fn random() -> Self {
        use std::fmt::Write as _;

        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the system's randomness");
        Self(bytes.iter().fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        }))
    }

    /// A key as it was read from the environment.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value itself, for the one place that hands it on.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether both are the same, taking as long whatever differs.
    fn matches(&self, other: &Self) -> bool {
        let (a, b) = (self.0.as_bytes(), other.0.as_bytes());
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(…)")
    }
}

/// The keys of the bots, by bot id.
#[derive(Debug, Default)]
pub struct Keys {
    by_bot: HashMap<String, Key>,
}

impl Keys {
    /// A new key for `bot`; the one it had before stops working.
    pub fn issue(&mut self, bot: &str) -> Key {
        let key = Key::random();
        self.by_bot.insert(bot.to_owned(), key.clone());
        key
    }

    /// Makes a key for `bot` unless it has one; the bot's key.
    pub fn ensure(&mut self, bot: &str) -> Key {
        match self.by_bot.get(bot) {
            Some(key) => key.clone(),
            None => self.issue(bot),
        }
    }

    /// Ends the key of every bot `keep` doesn't name.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.by_bot.retain(|bot, _| keep(bot));
    }

    /// Ends `bot`'s key: its scripts can't call the app any more.
    pub fn end(&mut self, bot: &str) {
        self.by_bot.remove(bot);
    }

    pub fn key_of(&self, bot: &str) -> Option<Key> {
        self.by_bot.get(bot).cloned()
    }

    /// The bot `key` is the key of, if it's still one.
    pub fn bot_of(&self, key: &Key) -> Option<&str> {
        self.by_bot.iter().find(|(_, mine)| mine.matches(key)).map(|(bot, _)| bot.as_str())
    }
}

/// A request whose caller is settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// What to answer, now naming the bot's own thread if a key made it the bot's.
    pub request: Request,
    /// The bot the key stands for; none for a request without one.
    pub bot: Option<String>,
}

/// Settles who `envelope` is from. A request with a key runs as the bot the
/// key belongs to, in the bot's own thread (`thread_of_bot`): the thread it
/// names is replaced, so it can never act as another thread, another bot or
/// a worker. A key that's unknown or ended is refused. A request without a
/// key is as it was for the tool servers the app starts itself.
///
/// # Errors
/// What to answer when the request is refused.
pub fn resolve(
    keys: &Keys,
    envelope: Envelope,
    thread_of_bot: impl Fn(&str) -> Option<String>,
) -> Result<Resolved, String> {
    let Some(key) = envelope.key else {
        if matches!(envelope.request, Request::Notify { .. }) {
            return Err("A notice needs a bot's key: set AGENT_HUB_KEY".into());
        }
        return Ok(Resolved { request: envelope.request, bot: None });
    };
    let Some(bot) = keys.bot_of(&key) else {
        return Err("This key isn't valid (any more): the bot may be deleted, or Agent Hub restarted".into());
    };
    let thread = thread_of_bot(bot).ok_or_else(|| "The bot has no thread".to_owned())?;
    match envelope.request {
        Request::McpToken { .. } | Request::Activate { .. } => Err("A bot's key can't ask for that".into()),
        request => Ok(Resolved { request: request.with_thread(thread), bot: Some(bot.to_owned()) }),
    }
}

/// How a notice from a script reads: "From scripts/x.sh", or "From a script".
pub fn script_title(from: Option<&str>) -> String {
    format!("From {}", script_name(from))
}

/// The script's name as it stands in a notice: the `AGENT_HUB_RUN` it names, or "a script".
pub fn script_name(from: Option<&str>) -> String {
    from.map(str::trim).filter(|name| !name.is_empty()).map_or_else(|| "a script".to_owned(), str::to_owned)
}

/// The variables of the bot's own agent session: the key, the app's socket,
/// the bot's id, and `PATH` with `shim_dir` first (`path`, the app's own).
pub fn session_env(
    key: &Key,
    socket: &Path,
    bot: &str,
    shim_dir: &Path,
    path: Option<&std::ffi::OsStr>,
) -> Vec<(String, Secret)> {
    let mut paths = vec![shim_dir.to_path_buf()];
    paths.extend(path.into_iter().flat_map(std::env::split_paths));
    let mut env = vec![
        (KEY_VARIABLE.to_owned(), Secret::new(key.expose())),
        (SOCKET_VARIABLE.to_owned(), Secret::new(socket.display().to_string())),
        (BOT_VARIABLE.to_owned(), Secret::new(bot)),
    ];
    if let Ok(joined) = std::env::join_paths(paths) {
        env.push(("PATH".to_owned(), Secret::new(joined.to_string_lossy())));
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> (Keys, Key, Key) {
        let mut keys = Keys::default();
        let (a, b) = (keys.issue("alice"), keys.issue("bob"));
        (keys, a, b)
    }

    #[allow(clippy::unnecessary_wraps)]
    fn thread_of(bot: &str) -> Option<String> {
        Some(format!("{bot}-thread"))
    }

    fn task(thread: &str) -> Request {
        Request::Task { thread: thread.into(), tool: "task_list".into(), arguments: serde_json::json!({}) }
    }

    #[test]
    fn a_key_is_32_random_bytes_and_stays_hidden() {
        let key = Key::random();
        assert_eq!(key.expose().len(), 64);
        assert_ne!(key, Key::random());
        assert!(!format!("{key:?}").contains(key.expose()));
    }

    #[test]
    fn a_keyed_request_acts_as_its_bot_even_if_it_claims_another_thread() {
        let (keys, alice, _) = keys();
        // Bob's thread, a worker's thread, or none: always Alice's own.
        for claimed in ["bob-thread", "worker-1", ""] {
            for request in [
                task(claimed),
                Request::Workspace { thread: claimed.into() },
                Request::Notify { thread: claimed.into(), text: "hi".into(), from: None },
                Request::Plan { thread: claimed.into(), steps: Vec::new() },
                Request::Reveal { thread: claimed.into(), path: "a".into(), line: None },
            ] {
                let envelope = Envelope { key: Some(alice.clone()), request };
                let resolved = resolve(&keys, envelope, thread_of).unwrap();
                assert_eq!(resolved.bot.as_deref(), Some("alice"));
                assert_eq!(resolved.request.thread(), Some("alice-thread"), "{claimed}");
            }
        }
    }

    #[test]
    fn an_unknown_or_ended_key_is_refused() {
        let (mut keys, alice, _) = keys();
        let unknown = Envelope { key: Some(Key::random()), request: task("alice-thread") };
        assert!(resolve(&keys, unknown, thread_of).is_err());
        keys.end("alice");
        let ended = Envelope { key: Some(alice.clone()), request: task("alice-thread") };
        let err = resolve(&keys, ended, thread_of).unwrap_err();
        assert!(err.contains("key") && !err.contains(alice.expose()));
        // A new key for the bot works; the old one stays dead.
        let fresh = keys.issue("alice");
        let envelope = Envelope { key: Some(fresh), request: task("x") };
        assert_eq!(resolve(&keys, envelope, thread_of).unwrap().bot.as_deref(), Some("alice"));
        let old = Envelope { key: Some(alice), request: task("x") };
        assert!(resolve(&keys, old, thread_of).is_err());
    }

    #[test]
    fn a_key_cant_ask_for_tokens_or_the_window() {
        let (keys, alice, _) = keys();
        for request in [Request::McpToken { server: "s".into(), rejected: None }, Request::Activate { repo: None }] {
            assert!(resolve(&keys, Envelope { key: Some(alice.clone()), request }, thread_of).is_err());
        }
    }

    #[test]
    fn a_request_without_a_key_is_as_before_but_notices_need_one() {
        let (keys, _, _) = keys();
        let resolved = resolve(&keys, Envelope { key: None, request: task("t1") }, thread_of).unwrap();
        assert_eq!((resolved.bot, resolved.request), (None, task("t1")));
        let notify = Request::Notify { thread: "t1".into(), text: "hi".into(), from: None };
        assert!(resolve(&keys, Envelope { key: None, request: notify }, thread_of).is_err());
    }

    #[test]
    fn a_notice_says_which_script_it_is_from() {
        assert_eq!(script_title(Some("scripts/check.sh")), "From scripts/check.sh");
        assert_eq!(script_title(None), "From a script");
        assert_eq!(script_title(Some("  ")), "From a script");
    }

    #[test]
    fn the_session_env_has_the_shim_first_on_the_path() {
        let key = Key::new("k");
        let joined = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let env = session_env(&key, Path::new("/s.sock"), "bob", Path::new("/shim"), Some(&joined));
        let get = |name: &str| env.iter().find(|(n, _)| n == name).map(|(_, v)| v.expose().to_owned());
        assert_eq!(get("AGENT_HUB_KEY").as_deref(), Some("k"));
        assert_eq!(get("AGENT_HUB_APP_SOCKET").as_deref(), Some("/s.sock"));
        assert_eq!(get("AGENT_HUB_BOT").as_deref(), Some("bob"));
        let path = get("PATH").unwrap();
        let parts: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(parts, [Path::new("/shim"), Path::new("/usr/bin"), Path::new("/bin")]);
    }
}
