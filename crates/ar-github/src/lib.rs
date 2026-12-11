//! GitHub: the calls to its REST API, and the connector. For now the
//! connector only checks the connection: it reads who the token is and which
//! of the user's repos with a github.com origin it reaches, and records them
//! (`ConnectionAction`). The pull requests come later.
//!
//! The token is the one the user saved, else the GitHub CLI's
//! (`gh auth token`), asked when the connector needs it and again after
//! GitHub refuses it, and never stored.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::{Action, Effect};
use ar_http::{Http, Request, Response};
use ar_tasks::connection::HostedRepo;
use ar_tasks::{Account, ConnectionAction, Host};

const API: &str = "https://api.github.com";
/// How often the token is checked again while connected.
const CHECK_EVERY: Duration = Duration::from_mins(15);
/// How long the CLI's having no token is believed, before it's asked again.
const CLI_RECHECK: Duration = Duration::from_secs(30);

/// Why GitHub's answer isn't what was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// GitHub refused the token; the reason is safe to show.
    Rejected(String),
    Unreachable(ar_http::Error),
}

fn get(http: &Http, token: &str, path: &str) -> Result<Response, Failure> {
    let request = Request::get(format!("{API}{path}"))
        .authorization(format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        // GitHub refuses requests that don't say who's asking.
        .header("User-Agent", "agent-hub");
    let response = http.send(&request).map_err(Failure::Unreachable)?;
    if response.status == 401 {
        return Err(Failure::Rejected(format!("GitHub didn't accept this token: {}", response.reason(token))));
    }
    Ok(response)
}

/// Who `token` is.
pub fn viewer(http: &Http, token: &str) -> Result<Account, Failure> {
    let response = get(http, token, "/user")?;
    let user = response.json().ok().filter(|_| response.ok()).filter(|user| user["login"].is_string());
    let Some(user) = user else {
        let reason = response.reason(token);
        return Err(if response.unauthorized() {
            Failure::Rejected(format!("GitHub didn't accept this token: {reason}"))
        } else {
            Failure::Unreachable(ar_http::Error::Failed(format!("GitHub answered: {reason}")))
        });
    };
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    Ok(Account { id: user["id"].to_string(), login: text(&user["login"]), url: text(&user["html_url"]) })
}

/// Whether `token` can see the repo `name` (`owner/name`).
pub fn reachable(http: &Http, token: &str, name: &str) -> Result<bool, Failure> {
    let response = get(http, token, &format!("/repos/{name}"))?;
    match response.status {
        200 => Ok(true),
        // Not there, or not for this token (an organization that wants SSO).
        403 | 404 => Ok(false),
        _ => Err(Failure::Unreachable(ar_http::Error::Failed(format!("GitHub answered: {}", response.reason(token))))),
    }
}

/// The GitHub CLI's token, if it's installed and signed in.
pub fn gh_auth_token() -> Option<String> {
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !token.is_empty()).then_some(token)
}

/// What the connector asks the app and the machine.
pub struct Sources {
    /// The token the user saved.
    pub saved: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Whether the GitHub CLI's token may be used: not after Disconnect.
    pub cli_allowed: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The GitHub CLI's token ([`gh_auth_token`]).
    pub cli: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// The folders of the user's repos.
    pub repos: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
}

/// GitHub as a connector of the sync engine, named as its connection.
pub struct GithubConnector {
    sources: Sources,
    http: Http,
    /// What the CLI said last, and when.
    cli: Mutex<Option<(Instant, Option<String>)>>,
}

impl std::fmt::Debug for GithubConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubConnector").finish_non_exhaustive()
    }
}

impl GithubConnector {
    pub fn new(sources: Sources) -> Self {
        Self { sources, http: Http::system(), cli: Mutex::new(None) }
    }

    #[must_use]
    pub fn with_http(mut self, http: Http) -> Self {
        self.http = http;
        self
    }

    fn cli_cache(&self) -> std::sync::MutexGuard<'_, Option<(Instant, Option<String>)>> {
        self.cli.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The token to use, and whether it's the CLI's.
    fn token(&self) -> Option<(String, bool)> {
        if let Some(saved) = (self.sources.saved)() {
            return Some((saved, false));
        }
        if !(self.sources.cli_allowed)() {
            *self.cli_cache() = None;
            return None;
        }
        let known = self.cli_cache().clone();
        let token = match known {
            Some((_, Some(token))) => Some(token),
            Some((at, None)) if at.elapsed() < CLI_RECHECK => None,
            _ => {
                let token = (self.sources.cli)();
                *self.cli_cache() = Some((Instant::now(), token.clone()));
                token
            }
        };
        token.map(|token| (token, true))
    }

    fn check(&self, token: &str, from_cli: bool) -> Result<ConnectionAction, Failure> {
        let account = viewer(&self.http, token)?;
        let mut repos: Vec<HostedRepo> = Vec::new();
        for path in (self.sources.repos)() {
            let Some(name) = ar_profiles::github_repository(&path) else { continue };
            if repos.iter().any(|known| known.name == name) {
                continue;
            }
            let reachable = reachable(&self.http, token, &name)?;
            repos.push(HostedRepo { path, name, reachable });
        }
        Ok(ConnectionAction::Verified { host: Host::Github, viewer: account, teams: Vec::new(), repos, from_cli })
    }
}

impl Connector for GithubConnector {
    fn name(&self) -> &str {
        Host::Github.key()
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(CHECK_EVERY),
            triggers: vec![
                Trigger::Action("connection.token_saved"),
                Trigger::Action("connection.sync_now"),
                Trigger::Action("connection.disconnect"),
            ],
            ..Schedule::default()
        }
    }

    /// Without a token (the user's, or the CLI's as last asked) there's nothing to ask GitHub.
    fn status(&self) -> ConnectorStatus {
        if (self.sources.saved)().is_some() {
            return ConnectorStatus::Synced { at: 0 };
        }
        if !(self.sources.cli_allowed)() {
            *self.cli_cache() = None;
            return ConnectorStatus::NeedsSignIn;
        }
        match &*self.cli_cache() {
            Some((at, None)) if at.elapsed() < CLI_RECHECK => ConnectorStatus::NeedsSignIn,
            _ => ConnectorStatus::Synced { at: 0 },
        }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let Some((token, from_cli)) = self.token() else { return Err(SyncError::NeedsSignIn) };
        match self.check(&token, from_cli) {
            Ok(verified) => Ok(vec![Box::new(verified)]),
            Err(Failure::Rejected(message)) => {
                tracing::warn!("GitHub refused the token");
                if from_cli {
                    // The CLI may have a new one by the next check.
                    *self.cli_cache() = None;
                }
                ctx.apply(&ConnectionAction::TokenRejected { host: Host::Github, message })?;
                Err(SyncError::NeedsSignIn)
            }
            Err(Failure::Unreachable(ar_http::Error::Offline(_))) => Err(SyncError::Offline),
            Err(Failure::Unreachable(error)) => Err(SyncError::Failed(error.to_string())),
        }
    }

    /// Nothing is queued for GitHub yet.
    fn push(&self, _effect: &Effect, _ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        Ok(Outcome::Rejected { message: "Sending changes to GitHub isn't built yet".into() })
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    fn fixture(file: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// A `curl` that answers by the URL it's given on its standard input: a fixture and a status.
    fn fake_curl(dir: &std::path::Path, answers: &[(&str, &str, u16)]) -> Http {
        let mut script = String::from("#!/bin/sh\ninput=$(cat)\n");
        for (url, file, status) in answers {
            let body = dir.join(file);
            std::fs::write(&body, fixture(file)).unwrap();
            let _ = writeln!(
                script,
                "case \"$input\" in *'{url}'*) cat '{}'; printf '\\n%s' {status}; exit 0;; esac",
                body.display()
            );
        }
        script.push_str("printf '\\n%s' 404\n");
        let program = dir.join("curl");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Http::with_curl(program)
    }

    fn sources(saved: Option<&'static str>, cli: Option<&'static str>) -> (Sources, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        let sources = Sources {
            saved: Arc::new(move || saved.map(str::to_owned)),
            cli_allowed: Arc::new(|| true),
            cli: Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                cli.map(str::to_owned)
            }),
            repos: Arc::new(Vec::new),
        };
        (sources, asked)
    }

    #[test]
    fn the_viewer_is_read_and_a_refused_token_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let http = fake_curl(dir.path(), &[("/user", "user.json", 200)]);
        let account = viewer(&http, "ghp_x").unwrap();
        assert_eq!((account.login.as_deref(), account.id.as_str()), (Some("ada"), "583231"));
        let refused = fake_curl(dir.path(), &[("/user", "bad_credentials.json", 401)]);
        assert!(
            matches!(viewer(&refused, "ghp_x"), Err(Failure::Rejected(message)) if message.contains("Bad credentials"))
        );
    }

    #[test]
    fn a_repo_is_reachable_unless_github_says_it_isnt_there() {
        let dir = tempfile::tempdir().unwrap();
        let http =
            fake_curl(dir.path(), &[("/repos/o/there", "user.json", 200), ("/repos/o/gone", "not_found.json", 404)]);
        assert_eq!(reachable(&http, "t", "o/there"), Ok(true));
        assert_eq!(reachable(&http, "t", "o/gone"), Ok(false));
    }

    #[test]
    fn the_saved_token_comes_before_the_cli_and_the_cli_is_asked_lazily() {
        let (with_saved, asked) = sources(Some("saved"), Some("from-cli"));
        let connector = GithubConnector::new(with_saved);
        assert_eq!(connector.token(), Some(("saved".into(), false)));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        let (cli_only, asked) = sources(None, Some("from-cli"));
        let connector = GithubConnector::new(cli_only);
        assert!(matches!(connector.status(), ConnectorStatus::Synced { .. }));
        assert_eq!(connector.token(), Some(("from-cli".into(), true)));
        assert_eq!(connector.token(), Some(("from-cli".into(), true)));
        assert_eq!(asked.load(Ordering::SeqCst), 1, "kept until GitHub refuses it");
    }

    #[test]
    fn no_token_anywhere_needs_sign_in_and_disconnecting_forgets_the_cli() {
        let (none, asked) = sources(None, None);
        let connector = GithubConnector::new(none);
        assert_eq!(connector.token(), None);
        assert_eq!(connector.status(), ConnectorStatus::NeedsSignIn);
        assert_eq!(connector.token(), None);
        assert_eq!(asked.load(Ordering::SeqCst), 1, "not asked again at once");
        let allowed = Arc::new(AtomicBool::new(true));
        let gate = allowed.clone();
        let mut gated = sources(None, Some("from-cli")).0;
        gated.cli_allowed = Arc::new(move || gate.load(Ordering::SeqCst));
        let connector = GithubConnector::new(gated);
        assert!(connector.token().is_some());
        allowed.store(false, Ordering::SeqCst);
        assert_eq!(connector.status(), ConnectorStatus::NeedsSignIn);
        assert_eq!(connector.token(), None);
    }

    #[test]
    fn checking_reads_the_viewer_and_the_repos_it_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let http = fake_curl(dir.path(), &[("/user", "user.json", 200)]);
        let connector = GithubConnector::new(sources(None, None).0).with_http(http);
        let ConnectionAction::Verified { viewer, repos, from_cli, .. } = connector.check("t", true).unwrap() else {
            panic!("not verified")
        };
        assert_eq!(viewer.login.as_deref(), Some("ada"));
        assert!(repos.is_empty() && from_cli);
    }
}
