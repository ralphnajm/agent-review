//! OAuth for remote MCP servers, as the MCP authorization spec has it: find
//! where a server's sign-in is ([`discover`]), register Agent Hub as a client
//! there ([`register`]), send the user to their browser with a PKCE challenge
//! ([`Pkce`], [`authorize_url`], [`open_in_browser`]), catch the redirect on a
//! loopback port ([`Loopback`]), and trade the code for tokens
//! ([`exchange_code`]) that are refreshed when they run out ([`refresh`]).
//!
//! Requests go through `ar_http` (`curl`, with the body on its standard
//! input). Nothing here logs a request or a grant: a token never leaves the
//! values it's in, and their `Debug` hides them.

use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use url::Url;

use ar_http::{Http, Request};

/// Set (in debug builds) to the program that opens the sign-in page instead
/// of a browser, for the UI checks.
pub const TEST_BROWSER: &str = "AR_TEST_BROWSER";

/// The name Agent Hub registers under.
const CLIENT_NAME: &str = "Agent Hub";
/// How long the user has to finish signing in.
pub const SIGN_IN_WITHIN: Duration = Duration::from_mins(5);
/// A token that expires within this long is refreshed first.
pub const REFRESH_AHEAD: i64 = 60;

/// Why a step of signing in or refreshing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The tokens can't be refreshed: the user signs in again.
    SignInAgain,
    /// The server can't be signed in to without the user giving a client.
    Unsupported(String),
    /// The server refused the registered redirect (its port may have changed).
    RedirectMismatch,
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignInAgain => f.write_str("The sign-in ran out: sign in again"),
            Self::RedirectMismatch => f.write_str("The server refused the sign-in's redirect"),
            Self::Unsupported(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

impl From<ar_http::Error> for Error {
    fn from(err: ar_http::Error) -> Self {
        Self::Failed(err.to_string())
    }
}

/// Where a server's sign-in is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthServer {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

/// What discovery found: the resource (the MCP server) and the server that signs users in to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    pub resource: String,
    pub server: AuthServer,
}

/// Agent Hub as a client of one authorization server.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    pub id: String,
    #[serde(default)]
    pub secret: Option<String>,
    /// The redirect it registered with.
    pub redirect_uri: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").field("redirect_uri", &self.redirect_uri).finish_non_exhaustive()
    }
}

/// The tokens of a sign-in.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub access: String,
    #[serde(default)]
    pub refresh: Option<String>,
    /// When the access token runs out, in Unix seconds, if the server said.
    #[serde(default)]
    pub expires_at: Option<i64>,
}

impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grant").field("expires_at", &self.expires_at).finish_non_exhaustive()
    }
}

impl Grant {
    /// Whether the access token is out, or about to be, at `now` (Unix seconds).
    pub fn stale_at(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|at| at - REFRESH_AHEAD <= now)
    }
}

/// The time now, in Unix seconds.
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX))
}

fn get_json(http: &Http, url: &str) -> Option<Value> {
    let response = http.send(&Request::get(url).header("Accept", "application/json")).ok()?;
    if response.ok() { response.json().ok() } else { None }
}

/// The well-known URLs of `kind` for `url` (RFC 8414 and RFC 9728: the name
/// goes between the host and the path, and for `OpenID` also after it).
fn well_known(url: &str, kind: &str, appended: bool) -> Vec<String> {
    let Ok(parsed) = Url::parse(url) else { return Vec::new() };
    let origin = parsed.origin().ascii_serialization();
    let path = parsed.path().trim_end_matches('/');
    let mut urls = Vec::new();
    if !path.is_empty() {
        urls.push(format!("{origin}/.well-known/{kind}{path}"));
        if appended {
            urls.push(format!("{origin}{path}/.well-known/{kind}"));
        }
    }
    urls.push(format!("{origin}/.well-known/{kind}"));
    urls
}

/// An authorization server's metadata, as it was served for `issuer`.
fn parse_server(metadata: &Value, issuer: &str) -> Result<AuthServer, Error> {
    let text = |key: &str| metadata[key].as_str().map(str::to_owned);
    let (Some(authorization_endpoint), Some(token_endpoint)) = (text("authorization_endpoint"), text("token_endpoint"))
    else {
        return Err(Error::Failed("The sign-in server's description lacks its endpoints".into()));
    };
    if let Some(methods) = metadata["code_challenge_methods_supported"].as_array()
        && !methods.iter().any(|method| method == "S256")
    {
        return Err(Error::Unsupported("The server's sign-in doesn't support PKCE".into()));
    }
    Ok(AuthServer {
        issuer: text("issuer").unwrap_or_else(|| issuer.to_owned()),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint: text("registration_endpoint"),
        scopes: metadata["scopes_supported"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|scope| scope.as_str().map(str::to_owned))
            .collect(),
    })
}

/// Finds the sign-in of the MCP server at `mcp_url`. `hint` is the
/// `resource_metadata` URL its 401 named, if it did.
pub fn discover(http: &Http, mcp_url: &str, hint: Option<&str>) -> Result<Discovery, Error> {
    let mut candidates: Vec<String> = hint.map(str::to_owned).into_iter().collect();
    candidates.extend(well_known(mcp_url, "oauth-protected-resource", false));
    let resource = candidates.iter().find_map(|url| get_json(http, url));
    // A server without resource metadata (the spec's earlier revision) is its own authorization server.
    let issuer = resource
        .as_ref()
        .and_then(|resource| resource["authorization_servers"][0].as_str().map(str::to_owned))
        .or_else(|| Url::parse(mcp_url).ok().map(|url| url.origin().ascii_serialization()))
        .ok_or_else(|| Error::Failed("Not a URL the app can sign in to".into()))?;
    let resource_id = resource
        .as_ref()
        .and_then(|resource| resource["resource"].as_str().map(str::to_owned))
        .unwrap_or_else(|| mcp_url.to_owned());
    let urls = well_known(&issuer, "oauth-authorization-server", false).into_iter().chain(well_known(
        &issuer,
        "openid-configuration",
        true,
    ));
    let metadata = urls
        .into_iter()
        .find_map(|url| get_json(http, &url))
        .ok_or_else(|| Error::Failed("Couldn't find the server's sign-in".into()))?;
    if let Some(said) = metadata["issuer"].as_str()
        && said.trim_end_matches('/') != issuer.trim_end_matches('/')
    {
        return Err(Error::Failed("The sign-in server isn't the one the MCP server named".into()));
    }
    Ok(Discovery { resource: resource_id, server: parse_server(&metadata, &issuer)? })
}

/// Registers Agent Hub with `server` as a public client that redirects to
/// `redirect_uri` (RFC 7591).
pub fn register(http: &Http, server: &AuthServer, redirect_uri: &str) -> Result<Client, Error> {
    let Some(endpoint) = &server.registration_endpoint else {
        return Err(Error::Unsupported("The server doesn't support automatic sign-in".into()));
    };
    let body = json!({
        "client_name": CLIENT_NAME,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let response = http.send(&Request::post_json(endpoint, &body).header("Accept", "application/json"))?;
    if !response.ok() {
        return Err(Error::Failed(format!("The server refused to register Agent Hub: {}", response.reason(""))));
    }
    let answer = response.json()?;
    let id = answer["client_id"].as_str().ok_or_else(|| Error::Failed("The server gave no client id".into()))?;
    Ok(Client {
        id: id.to_owned(),
        secret: answer["client_secret"].as_str().filter(|secret| !secret.is_empty()).map(str::to_owned),
        redirect_uri: redirect_uri.to_owned(),
    })
}

/// A random URL-safe string of `bytes` random bytes.
fn random(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    // A system without randomness can't sign anyone in safely.
    getrandom::fill(&mut buffer).expect("the system has no source of randomness");
    URL_SAFE_NO_PAD.encode(buffer)
}

/// A random `state` value for one sign-in.
pub fn state() -> String {
    random(16)
}

/// A PKCE verifier and its challenge (RFC 7636, S256).
#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl fmt::Debug for Pkce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pkce(…)")
    }
}

impl Pkce {
    pub fn new() -> Self {
        Self::from_verifier(random(32))
    }

    pub fn from_verifier(verifier: String) -> Self {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self { verifier, challenge }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

/// The page the user signs in on.
pub fn authorize_url(found: &Discovery, client: &Client, pkce: &Pkce, state: &str) -> Result<String, Error> {
    let mut url = Url::parse(&found.server.authorization_endpoint)
        .map_err(|_| Error::Failed("The server's sign-in page isn't a URL".into()))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.id)
            .append_pair("redirect_uri", &client.redirect_uri)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("resource", &found.resource);
        if !found.server.scopes.is_empty() {
            query.append_pair("scope", &found.server.scopes.join(" "));
        }
    }
    Ok(url.into())
}

/// A port on the loopback interface that catches the sign-in's redirect.
#[derive(Debug)]
pub struct Loopback {
    listener: TcpListener,
}

impl Loopback {
    /// Listens on `preferred` (the port the last sign-in used, so a client
    /// registered then still fits) or, if that's taken, on any free port.
    pub fn bind(preferred: Option<u16>) -> io::Result<Self> {
        let listener = preferred
            .and_then(|port| TcpListener::bind(("127.0.0.1", port)).ok())
            .map_or_else(|| TcpListener::bind(("127.0.0.1", 0)), Ok)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener })
    }

    pub fn port(&self) -> u16 {
        self.listener.local_addr().map_or(0, |address| address.port())
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port())
    }

    /// Waits for the redirect: the code it carries, if its `state` is `state`.
    pub fn wait(&self, state: &str, within: Duration) -> Result<String, Error> {
        let deadline = Instant::now() + within;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(answer) = Self::answer(stream, state) {
                        return answer;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(Error::Failed("The sign-in took too long".into()));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => return Err(Error::Failed(format!("The sign-in's redirect failed: {err}"))),
            }
        }
    }

    /// Reads one request: `None` if it isn't the redirect (a browser's favicon).
    fn answer(mut stream: TcpStream, state: &str) -> Option<Result<String, Error>> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buffer = [0u8; 4096];
        let read = stream.read(&mut buffer).ok()?;
        let request = String::from_utf8_lossy(&buffer[..read]);
        let target = request.lines().next()?.split_whitespace().nth(1)?.to_owned();
        let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
        if url.path() != "/callback" {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return None;
        }
        let param = |name: &str| url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
        let result = if param("state").as_deref() != Some(state) {
            Err(Error::Failed("The sign-in answered with the wrong state".into()))
        } else if let Some(error) = param("error") {
            let said = param("error_description").unwrap_or(error);
            Err(Error::Failed(format!("The server refused the sign-in: {said}")))
        } else {
            param("code").ok_or_else(|| Error::Failed("The sign-in gave no code".into()))
        };
        let page = if result.is_ok() {
            "Signed in. You can close this tab and go back to Agent Hub."
        } else {
            "The sign-in didn't work. Go back to Agent Hub."
        };
        let body = format!("<!doctype html><meta charset=utf-8><title>Agent Hub</title><p>{page}</p>");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        Some(result)
    }
}

/// A POST of a form to the token endpoint.
fn token_request(http: &Http, endpoint: &str, form: &[(&str, &str)]) -> Result<Value, Error> {
    let body = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
    let mut request = Request::get(endpoint).header("Accept", "application/json");
    request.method = "POST";
    request.body = Some(body);
    request.headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
    let response = http.send(&request)?;
    let answer = response.json().ok();
    if response.ok() {
        return answer.ok_or_else(|| Error::Failed("The server's token answer isn't readable".into()));
    }
    let code = answer.as_ref().and_then(|answer| answer["error"].as_str()).unwrap_or_default();
    let description = answer.as_ref().and_then(|answer| answer["error_description"].as_str()).unwrap_or_default();
    Err(match code {
        "invalid_grant" => Error::SignInAgain,
        _ if description.to_ascii_lowercase().contains("redirect") => Error::RedirectMismatch,
        _ => Error::Failed(format!("The server refused the sign-in: {}", response.reason(""))),
    })
}

/// The grant a token endpoint's answer holds; `kept` is the refresh token it
/// doesn't repeat.
fn grant(answer: &Value, kept: Option<&str>) -> Result<Grant, Error> {
    let access = answer["access_token"].as_str().ok_or_else(|| Error::Failed("The server gave no token".into()))?;
    Ok(Grant {
        access: access.to_owned(),
        refresh: answer["refresh_token"].as_str().or(kept).map(str::to_owned),
        expires_at: answer["expires_in"].as_i64().map(|seconds| now() + seconds),
    })
}

fn with_client<'a>(client: &'a Client, form: &mut Vec<(&'a str, &'a str)>) {
    form.push(("client_id", &client.id));
    if let Some(secret) = &client.secret {
        form.push(("client_secret", secret));
    }
}

/// Trades the code the redirect carried for tokens.
pub fn exchange_code(http: &Http, found: &Discovery, client: &Client, code: &str, pkce: &Pkce) -> Result<Grant, Error> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &client.redirect_uri),
        ("code_verifier", &pkce.verifier),
        ("resource", &found.resource),
    ];
    with_client(client, &mut form);
    grant(&token_request(http, &found.server.token_endpoint, &form)?, None)
}

/// New tokens from the refresh token of `old`.
pub fn refresh(http: &Http, found: &Discovery, client: &Client, old: &Grant) -> Result<Grant, Error> {
    let Some(token) = &old.refresh else { return Err(Error::SignInAgain) };
    let mut form = vec![("grant_type", "refresh_token"), ("refresh_token", token), ("resource", &found.resource)];
    with_client(client, &mut form);
    grant(&token_request(http, &found.server.token_endpoint, &form)?, Some(token))
}

/// Opens `url` in the user's browser (in debug builds, the program `AR_TEST_BROWSER` names).
pub fn open_in_browser(url: &str) -> Result<(), Error> {
    let test = if cfg!(debug_assertions) { std::env::var_os(TEST_BROWSER) } else { None };
    let mut command = if let Some(program) = test {
        Command::new(program)
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|err| Error::Failed(format!("Couldn't open the sign-in page in a browser: {err}")))
}

// The fake `curl` of the tests is a shell script.
#[cfg(all(test, unix))]
mod tests;
