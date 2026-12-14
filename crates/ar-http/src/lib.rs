//! HTTP through `curl`, as the app's other web requests go. The whole
//! request (its URL, headers and body, with the `Authorization` header among
//! them) reaches `curl` on its standard input as a configuration file, so a
//! token is never in an argument list, where other users' processes could
//! read it. No HTTP crate and no async runtime: a request blocks the thread
//! it's made on, so make it on a connector's worker.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value;

pub mod pace;

/// Set (in debug builds) to the program that stands in for `curl`, for the
/// UI checks, which must never reach a real service.
pub const TEST_CURL: &str = "AR_TEST_CURL";

/// How long a request may take unless it says, in seconds.
const TIMEOUT: u32 = 20;

/// A request. Its `Debug` leaves out the headers, which hold the token.
#[derive(Clone)]
pub struct Request {
    pub method: &'static str,
    pub url: String,
    /// The `Authorization` header's value, such as `Bearer …`.
    pub authorization: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout: u32,
    follow_redirects: bool,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request").field("method", &self.method).field("url", &self.url).finish_non_exhaustive()
    }
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET",
            url: url.into(),
            authorization: None,
            headers: Vec::new(),
            body: None,
            timeout: TIMEOUT,
            follow_redirects: false,
        }
    }

    /// A POST of the JSON `body`.
    pub fn post_json(url: impl Into<String>, body: &Value) -> Self {
        Self {
            method: "POST",
            body: Some(body.to_string()),
            headers: vec![("Content-Type".into(), "application/json".into())],
            ..Self::get(url)
        }
    }

    #[must_use]
    pub fn authorization(mut self, value: impl Into<String>) -> Self {
        self.authorization = Some(value.into());
        self
    }

    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Follow HTTPS redirects for a public GET. Requests carrying credentials
    /// or other headers stay on the original host.
    #[must_use]
    pub fn follow_https_redirects(mut self) -> Self {
        self.follow_redirects = true;
        self
    }

    /// The configuration `curl` reads on its standard input.
    fn config(&self) -> String {
        let mut config = String::new();
        let mut line = |name: &str, value: &str| {
            let _ = writeln!(config, "{name} = \"{}\"", quoted(value));
        };
        line("url", &self.url);
        line("request", self.method);
        for (name, value) in &self.headers {
            line("header", &format!("{name}: {value}"));
        }
        if let Some(authorization) = &self.authorization {
            line("header", &format!("Authorization: {authorization}"));
        }
        if let Some(body) = &self.body {
            line("data", body);
        }
        if self.follow_redirects && self.method == "GET" && self.authorization.is_none() && self.headers.is_empty() {
            config.push_str("location\nproto = \"=https\"\nproto-redir = \"=https\"\nmax-redirs = 3\n");
        }
        config
    }
}

/// `text` as curl's configuration quotes it.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// What the service answered.
#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
    /// Seconds the service asked to wait before the next request (`Retry-After`).
    pub retry_after: Option<u64>,
    /// The response headers, names in lower case (the last value of a repeated one).
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A service may echo what it was sent; the body stays out of logs.
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .field("retry_after", &self.retry_after)
            .field("headers", &self.headers.len())
            .finish()
    }
}

impl Response {
    /// An answer with `status` and `body` and no headers.
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self { status, body: body.into(), retry_after: None, headers: BTreeMap::new() }
    }

    /// The header `name` (lower case), if the answer had it.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// The header `name` as a number, if it is one.
    pub fn header_number(&self, name: &str) -> Option<f64> {
        self.header(name)?.trim().parse().ok()
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Whether the service refused the credentials.
    pub fn unauthorized(&self) -> bool {
        matches!(self.status, 401 | 403)
    }

    /// The body as JSON, or why not.
    pub fn json(&self) -> Result<Value, Error> {
        serde_json::from_str(&self.body).map_err(|_| Error::Failed(format!("Unexpected answer (HTTP {})", self.status)))
    }

    /// What the service said went wrong, short and with `secret` taken out,
    /// for showing to the user: services can echo what they were sent.
    pub fn reason(&self, secret: &str) -> String {
        let json = serde_json::from_str::<Value>(&self.body).ok();
        let said = json.as_ref().and_then(|json| {
            json["message"]
                .as_str()
                .or_else(|| json["errors"][0]["message"].as_str())
                .or_else(|| json["error"].as_str())
        });
        let text = said.unwrap_or_else(|| self.body.lines().next().unwrap_or_default());
        let text = redact(text, secret);
        let text: String = text.trim().chars().take(120).collect();
        if text.is_empty() { format!("HTTP {}", self.status) } else { text }
    }
}

/// curl's `%{header_json}`: an object of header names to lists of values.
fn parse_headers(json: &str) -> BTreeMap<String, String> {
    let Ok(Value::Object(found)) = serde_json::from_str::<Value>(json.trim()) else { return BTreeMap::new() };
    found
        .into_iter()
        .filter_map(|(name, values)| {
            let value = values.as_array().and_then(|values| values.last()).unwrap_or(&values).as_str()?.to_owned();
            Some((name.to_ascii_lowercase(), value))
        })
        .collect()
}

/// `text` without `secret`.
pub fn redact(text: &str, secret: &str) -> String {
    if secret.is_empty() { text.to_owned() } else { text.replace(secret, "…") }
}

/// Why a request didn't get an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No network, or the service didn't answer in time.
    Offline(String),
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

/// The `curl` that makes requests.
#[derive(Debug, Clone)]
pub struct Http {
    curl: PathBuf,
}

impl Default for Http {
    fn default() -> Self {
        Self::system()
    }
}

impl Http {
    /// The `curl` on the PATH; in debug builds the one `AR_TEST_CURL` names.
    pub fn system() -> Self {
        let test = if cfg!(debug_assertions) { std::env::var_os(TEST_CURL).map(PathBuf::from) } else { None };
        Self { curl: test.unwrap_or_else(|| PathBuf::from("curl")) }
    }

    /// Runs `curl` from `curl` instead.
    pub fn with_curl(curl: impl Into<PathBuf>) -> Self {
        Self { curl: curl.into() }
    }

    /// Starts `curl`, trying again briefly if its file is still being written (a stand-in a
    /// test has just made, which a process forked meanwhile holds open).
    fn spawn(&self, timeout: &str) -> std::io::Result<std::process::Child> {
        let mut tries = 0;
        loop {
            let started = Command::new(&self.curl)
                .args(["--silent", "--show-error", "--config", "-", "--max-time", timeout])
                .args(["--write-out", "\nheaders:%{header_json}\n%{http_code}"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            match started {
                Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => return other,
            }
        }
    }

    /// Sends `request` and returns the answer, whatever its status.
    pub fn send(&self, request: &Request) -> Result<Response, Error> {
        let mut child = self
            .spawn(&request.timeout.to_string())
            .map_err(|err| Error::Failed(format!("Needs curl to reach the service: {err}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            // curl ending early (a bad option) closes the pipe: its exit says why.
            let _ = stdin.write_all(request.config().as_bytes());
        }
        let output = child.wait_with_output().map_err(|err| Error::Failed(err.to_string()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("curl failed");
            let reason = reason.trim().trim_start_matches("curl: ").to_owned();
            // Couldn't resolve or connect, timed out, or the connection broke.
            return Err(match output.status.code() {
                Some(6 | 7 | 28 | 35 | 52 | 55 | 56) => Error::Offline(reason),
                _ => Error::Failed(reason),
            });
        }
        let out = String::from_utf8_lossy(&output.stdout);
        let (body, status) = out.rsplit_once('\n').unwrap_or(("", &out));
        let status = status.trim().parse().map_err(|_| Error::Failed("Unreadable answer".into()))?;
        let (body, headers) =
            body.rsplit_once("\nheaders:").map_or((body, BTreeMap::new()), |(body, json)| (body, parse_headers(json)));
        let retry_after = headers.get("retry-after").and_then(|delay| delay.trim().parse().ok());
        Ok(Response { status, body: body.to_owned(), retry_after, headers })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// A `curl` that writes its arguments and standard input to `log`, and answers `answer` with `code`.
    fn fake(dir: &std::path::Path, answer: &str, code: u16, exit: i32) -> PathBuf {
        let program = dir.join("curl");
        let log = dir.join("log");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho \"$@\" > '{log}'\ncat >> '{log}'\nprintf '%s\\n%s' '{answer}' {code}\nexit {exit}\n",
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn the_token_reaches_curl_on_its_standard_input_only() {
        let dir = tempfile::tempdir().unwrap();
        let http = Http::with_curl(fake(dir.path(), r#"{"ok":true}"#, 200, 0));
        let request = Request::post_json("https://example.test/graphql", &serde_json::json!({"query": "{ a \"b\" }"}))
            .authorization("lin_api_SECRET");
        let response = http.send(&request).unwrap();
        assert!(response.ok());
        assert_eq!(response.json().unwrap()["ok"], true);
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        let (arguments, input) = log.split_once('\n').unwrap();
        assert!(!arguments.contains("SECRET") && !arguments.contains("example.test"), "{arguments}");
        assert!(input.contains("header = \"Authorization: lin_api_SECRET\""), "{input}");
        assert!(input.contains("url = \"https://example.test/graphql\""));
        // The body's quotes are escaped for curl's configuration.
        assert!(input.contains(r#"data = "{\"query\":\"{ a \\\"b\\\" }\"}""#), "{input}");
        assert!(!format!("{request:?}").contains("SECRET"));
    }

    #[test]
    fn redirects_are_opt_in_and_only_for_public_gets() {
        let request = Request::get("https://example.test");
        assert!(!request.config().contains("location"));
        let redirected = request.follow_https_redirects();
        assert!(redirected.config().contains("proto-redir = \"=https\""));
        assert!(!redirected.clone().authorization("Bearer tok").config().contains("location"));
        assert!(!redirected.header("Authorization", "Bearer tok").config().contains("location"));
    }

    #[test]
    fn a_status_is_an_answer_and_a_dead_network_is_offline() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Http::with_curl(fake(dir.path(), r#"{"message":"Bad credentials"}"#, 401, 0));
        let response = refused.send(&Request::get("https://example.test")).unwrap();
        assert!(response.unauthorized());
        assert_eq!(response.reason("tok"), "Bad credentials");
        assert!(!format!("{response:?}").contains("Bad credentials"));
        let offline = Http::with_curl(fake(dir.path(), "", 0, 6));
        assert!(matches!(offline.send(&Request::get("https://example.test")), Err(Error::Offline(_))));
        let broken = Http::with_curl(fake(dir.path(), "", 0, 2));
        assert!(matches!(broken.send(&Request::get("https://example.test")), Err(Error::Failed(_))));
    }

    #[test]
    fn a_reason_is_short_and_never_has_the_secret() {
        let response = Response::new(400, format!("Echoed: Bearer tok_123 {}", "x".repeat(500)));
        let reason = response.reason("tok_123");
        assert!(!reason.contains("tok_123"));
        assert!(reason.chars().count() <= 120);
        assert_eq!(Response::new(502, "").reason("t"), "HTTP 502");
    }
}
