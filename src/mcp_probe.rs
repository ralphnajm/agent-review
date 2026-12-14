//! How the user's MCP servers are doing, and signing in to them, with the
//! app's own client (the gateway's, `ar_tools::gateway::probe`) rather than
//! through any agent: one answer per server, the same for every agent.
//!
//! - [`ProbeConnector`] connects to each server that's on, lists its tools,
//!   and records what it found (`McpAction::Probed`): Connected with its tool
//!   count, Needs sign-in, or Failed with the reason. It probes every server
//!   when asked (`McpCheck`: the screen opening, an edit, a switch, a sign-in)
//!   and, on its own, only the servers at a URL: when they're due again, every
//!   quarter hour while they work and on a growing backoff while they don't.
//!   A local server's program isn't started again and again behind the user's back.
//! - [`SignInConnector`] signs the user in to a server at a URL, in their
//!   browser (`ar_oauth`), and keeps the tokens (`crate::mcp`). It waits on the
//!   user, so it's a connector of its own: probes don't wait on it.
//!
//! No token is logged or recorded: the actions say only what was found.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::{Action, Effect, Entity as _};
use ar_oauth::{Client, Discovery, Error as OauthError, Loopback, Pkce};
use ar_store::mcp::{self as data, Health, McpAction, McpCheck, McpServer, Probed, Signed, Transport};
use ar_tools::gateway::{self, ProbeError};

/// How often the probe looks at what's due.
const TICK: Duration = Duration::from_mins(1);
/// How often a server at a URL that works is checked again.
const EVERY: Duration = Duration::from_mins(15);
/// Where the wait to check a server that doesn't work starts, and where it stops growing.
const BACKOFF_FIRST: Duration = Duration::from_mins(1);
const BACKOFF_MAX: Duration = Duration::from_mins(30);
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// When a server was last probed, and how it went.
#[derive(Debug, Clone, Copy)]
struct Track {
    at: Instant,
    /// How many probes in a row failed to connect.
    failures: u32,
}

impl Track {
    /// When it's due again by itself.
    fn due(self) -> Instant {
        if self.failures == 0 {
            return self.at + EVERY;
        }
        let wait = BACKOFF_FIRST.saturating_mul(1 << (self.failures - 1).min(10));
        self.at + wait.min(BACKOFF_MAX)
    }
}

/// The servers of `servers` that are on and to be probed: all of them when
/// `asked`, else those at a URL that are due at `now`.
fn pick<'a>(
    servers: &'a [McpServer],
    asked: bool,
    tracks: &BTreeMap<String, Track>,
    now: Instant,
) -> Vec<&'a McpServer> {
    servers
        .iter()
        .filter(|server| server.enabled)
        .filter(|server| {
            asked
                || (matches!(server.transport, Transport::Remote { .. })
                    && tracks.get(&server.id).is_none_or(|track| track.due() <= now))
        })
        .collect()
}

/// What connecting to `server` finds, as the gateway would.
fn find_out(server: &McpServer) -> Probed {
    let Some((reach, ask)) = crate::mcp::reach(server) else {
        return Probed { health: Health::Failed, tools: 0, error: Some("The server can't be set up".into()) };
    };
    match gateway::probe(&reach.transport, &|name| reach.lookup(name), VERSION, Some(ask)) {
        Ok(tools) => Probed { health: Health::Connected, tools: u32::try_from(tools).unwrap_or(u32::MAX), error: None },
        Err(ProbeError::SignIn { .. }) => {
            Probed { health: Health::NeedsSignIn, tools: 0, error: Some("It needs you to sign in".into()) }
        }
        Err(ProbeError::Failed(message)) => Probed { health: Health::Failed, tools: 0, error: Some(message) },
    }
}

/// Checks how the servers are doing.
#[derive(Default)]
pub struct ProbeConnector {
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// How many checks had been asked for when it last looked, once it has.
    asked: Option<u64>,
    tracks: BTreeMap<String, Track>,
}

impl Connector for ProbeConnector {
    fn name(&self) -> &str {
        data::PROBE_CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        Schedule { interval: Some(TICK), triggers: vec![Trigger::Change(McpCheck::KIND)], ..Schedule::default() }
    }

    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let asked = ctx.read(data::asked)?;
        let servers = ctx.read(data::all)?;
        let now = Instant::now();
        let due: Vec<McpServer> = {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            // The first look, as the app starts, isn't an ask: only the servers at a URL are probed.
            let was_asked = seen.asked.is_some_and(|before| before != asked);
            seen.asked = Some(asked);
            seen.tracks.retain(|id, _| servers.iter().any(|server| server.id == *id));
            pick(&servers, was_asked, &seen.tracks, now).into_iter().cloned().collect()
        };
        if due.is_empty() {
            return Ok(Vec::new());
        }
        // The servers are connected to together: one that hangs doesn't hold up the others.
        let found: Vec<Probed> = std::thread::scope(|scope| {
            let handles: Vec<_> = due.iter().map(|server| scope.spawn(|| find_out(server))).collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| Probed {
                        health: Health::Failed,
                        tools: 0,
                        error: Some("The check failed".into()),
                    })
                })
                .collect()
        });
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        for (server, probed) in due.iter().zip(found) {
            let failures = if probed.health == Health::Connected {
                0
            } else {
                seen.tracks.get(&server.id).map_or(0, |track| track.failures) + 1
            };
            seen.tracks.insert(server.id.clone(), Track { at: Instant::now(), failures });
            actions.push(Box::new(McpAction::Probed { server: server.id.clone(), asked, probed }));
        }
        Ok(actions)
    }

    fn push(&self, effect: &Effect, _ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        Ok(Outcome::Rejected { message: format!("The MCP probe doesn't do {}", effect.kind) })
    }
}

/// Signs the user in to a server at a URL.
#[derive(Default)]
pub struct SignInConnector;

impl Connector for SignInConnector {
    fn name(&self) -> &str {
        data::SIGN_IN_CONNECTOR
    }

    /// It only answers sign-ins asked of it.
    fn schedule(&self) -> Schedule {
        Schedule::default()
    }

    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, _ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        Ok(Vec::new())
    }

    /// Signs in, in the user's browser; how it went is recorded (and the
    /// servers are checked again with the token if it went well).
    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        if effect.kind != data::SIGN_IN {
            return Ok(Outcome::Rejected { message: format!("The MCP sign-in doesn't do {}", effect.kind) });
        }
        let id =
            effect.payload["server"].as_str().ok_or_else(|| SyncError::Failed("Unreadable sign-in".into()))?.to_owned();
        let Some(server) = ctx.read(|read| read.get::<McpServer>(&id))? else {
            return Ok(Outcome::Rejected { message: "The server is gone".into() });
        };
        let result = sign_in(&server);
        let failed = result.as_ref().err().cloned();
        ctx.apply(&McpAction::SignedIn { server: id, result })?;
        Ok(failed.map_or(Outcome::Done, |message| Outcome::Rejected { message }))
    }
}

/// The port a redirect URI of `http://127.0.0.1:<port>/…` is on.
fn port_of(redirect: &str) -> Option<u16> {
    redirect.strip_prefix("http://127.0.0.1:")?.split('/').next()?.parse().ok()
}

/// Signs in to `server`: where it says its sign-in is, a client there, the
/// browser, the redirect, the tokens. Blocks until the user is done or the
/// wait ends. Why it failed, for the user, if it did.
fn sign_in(server: &McpServer) -> Result<(), String> {
    let Transport::Remote { url, .. } = &server.transport else {
        return Err("Only a server at a URL has a sign-in".into());
    };
    let http = ar_http::Http::system();
    // The server says where its sign-in is described in its refusal.
    let (reach, _) = crate::mcp::reach(server).ok_or("The server can't be set up")?;
    let metadata = match gateway::probe(&reach.transport, &|name| reach.lookup(name), VERSION, None) {
        Ok(_) => return Ok(()),
        Err(ProbeError::SignIn { metadata }) => metadata,
        Err(ProbeError::Failed(message)) => return Err(message),
    };
    let found = ar_oauth::discover(&http, url, metadata.as_deref()).map_err(|err| err.to_string())?;
    if found.server.registration_endpoint.is_none() {
        return Err(OauthError::Unsupported("The server doesn't support automatic sign-in".into()).to_string());
    }
    let mut previous = crate::mcp::signed(&server.id)
        .filter(|signed| signed.found.server.issuer == found.server.issuer)
        .map(|signed| signed.client);
    // The client it registered is used again unless the server turns out to refuse its redirect.
    for attempt in 0..2 {
        match sign_in_once(&http, &found, previous.take()) {
            Err(OauthError::RedirectMismatch) if attempt == 0 => {}
            Err(err) => return Err(err.to_string()),
            Ok((client, grant)) => {
                crate::mcp::keep_signed(&server.id, Signed { found, client, grant });
                return Ok(());
            }
        }
    }
    Err(OauthError::RedirectMismatch.to_string())
}

/// One round: the browser, the redirect and the code's exchange, with `client` if it fits the redirect.
fn sign_in_once(
    http: &ar_http::Http,
    found: &Discovery,
    client: Option<Client>,
) -> Result<(Client, ar_oauth::Grant), OauthError> {
    // The port the client was registered with, if it's free: its redirect then still fits.
    let preferred = client.as_ref().and_then(|client| port_of(&client.redirect_uri));
    let loopback =
        Loopback::bind(preferred).map_err(|err| OauthError::Failed(format!("No port to sign in on: {err}")))?;
    let redirect = loopback.redirect_uri();
    let client = match client.filter(|client| client.redirect_uri == redirect) {
        Some(client) => client,
        None => ar_oauth::register(http, &found.server, &redirect)?,
    };
    let pkce = Pkce::new();
    let state = ar_oauth::state();
    ar_oauth::open_in_browser(&ar_oauth::authorize_url(found, &client, &pkce, &state)?)?;
    let code = loopback.wait(&state, ar_oauth::SIGN_IN_WITHIN)?;
    let grant = ar_oauth::exchange_code(http, found, &client, &code, &pkce)?;
    Ok((client, grant))
}

#[cfg(test)]
mod tests {
    use ar_store::mcp::McpServer;

    use super::*;

    fn server(id: &str, remote: bool, enabled: bool) -> McpServer {
        McpServer {
            id: id.into(),
            name: id.into(),
            transport: if remote {
                Transport::Remote {
                    kind: ar_agents::mcp::RemoteKind::Http,
                    url: "https://mcp.test".into(),
                    headers: Vec::new(),
                }
            } else {
                Transport::Stdio { command: "sh".into(), args: Vec::new(), env: Vec::new(), cwd: None }
            },
            enabled,
            created: 1,
            imported_from: None,
        }
    }

    #[test]
    fn when_asked_every_server_thats_on_is_probed_and_otherwise_only_those_at_a_url_that_are_due() {
        let servers =
            [server("a", true, true), server("b", false, true), server("c", true, false), server("d", true, true)];
        let now = Instant::now();
        let ids = |picked: Vec<&McpServer>| picked.into_iter().map(|server| server.id.clone()).collect::<Vec<_>>();
        let mut tracks = BTreeMap::new();
        // Asked, or the first look: the screen's check covers local servers too.
        assert_eq!(ids(pick(&servers, true, &tracks, now)), ["a", "b", "d"]);
        // On its own, never a local server's program; and those at a URL not yet probed are due.
        assert_eq!(ids(pick(&servers, false, &tracks, now)), ["a", "d"]);
        tracks.insert("a".into(), Track { at: now, failures: 0 });
        tracks.insert("d".into(), Track { at: now.checked_sub(EVERY).unwrap(), failures: 0 });
        assert_eq!(ids(pick(&servers, false, &tracks, now)), ["d"]);
        assert_eq!(ids(pick(&servers, false, &tracks, now + EVERY)), ["a", "d"]);
    }

    #[test]
    fn a_server_that_keeps_failing_is_probed_less_and_less_often() {
        let at = Instant::now();
        let waits: Vec<u64> = (0..8).map(|failures| (Track { at, failures }.due() - at).as_secs() / 60).collect();
        assert_eq!(waits, [15, 1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn a_redirects_port_is_read_back() {
        assert_eq!(port_of("http://127.0.0.1:4242/callback"), Some(4242));
        assert_eq!(port_of("https://example.test/callback"), None);
    }

    /// A stand-in program that answers an MCP client as a server with `tools` tools.
    #[cfg(unix)]
    fn stdio_server(dir: &std::path::Path, tools: usize) -> McpServer {
        let list: Vec<String> = (0..tools).map(|n| format!(r#"{{"name":"t{n}"}}"#)).collect();
        let script = format!(
            "read -r hello; echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":\"2025-06-18\"}}}}'\n\
             read -r ready\nread -r list; echo '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"tools\":[{}]}}}}'\nread -r gone\n",
            list.join(",")
        );
        let file = dir.join("server.sh");
        std::fs::write(&file, script).unwrap();
        let mut server = server("local", false, true);
        server.transport = Transport::Stdio {
            command: "sh".into(),
            args: vec![file.display().to_string()],
            env: Vec::new(),
            cwd: None,
        };
        server
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_answers_is_connected_with_its_tool_count() {
        let dir = tempfile::tempdir().unwrap();
        let probed = find_out(&stdio_server(dir.path(), 3));
        assert_eq!(probed, Probed { health: Health::Connected, tools: 3, error: None });
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_cant_start_fails_with_its_reason() {
        let mut broken = server("broken", false, true);
        broken.transport =
            Transport::Stdio { command: "/no/such/program".into(), args: Vec::new(), env: Vec::new(), cwd: None };
        let probed = find_out(&broken);
        assert_eq!((probed.health, probed.tools), (Health::Failed, 0));
        assert!(probed.error.is_some_and(|reason| !reason.is_empty()));
    }

    /// A server at a URL that refuses everything with 401.
    fn refusing() -> String {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer resource_metadata=\"https://mcp.test/m\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        url
    }

    #[test]
    fn a_server_that_wants_a_sign_in_needs_one_and_one_thats_down_fails() {
        let mut at_a_url = server("remote", true, true);
        at_a_url.transport =
            Transport::Remote { kind: ar_agents::mcp::RemoteKind::Http, url: refusing(), headers: Vec::new() };
        let probed = find_out(&at_a_url);
        assert_eq!((probed.health, probed.tools), (Health::NeedsSignIn, 0));
        // Nothing listens where a port was just free.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        at_a_url.transport = Transport::Remote {
            kind: ar_agents::mcp::RemoteKind::Http,
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: Vec::new(),
        };
        let probed = find_out(&at_a_url);
        assert_eq!(probed.health, Health::Failed);
        assert!(probed.error.is_some_and(|reason| !reason.is_empty()));
    }
}
