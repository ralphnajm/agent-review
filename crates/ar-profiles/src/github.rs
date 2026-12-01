use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Cursor;
use std::path::Path;
use std::process::{Command, Stdio};

use image::{ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::CommandRunner;

pub(crate) const BATCH_SIZE: usize = 25;
const AVATAR_SIZE: u32 = 64;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Repository {
    pub owner: String,
    pub name: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Account {
    pub login: String,
    pub name: Option<String>,
    #[serde(alias = "avatarUrl")]
    avatar_url: Option<String>,
}

impl Account {
    pub fn from_noreply(email: &str) -> Option<Self> {
        let (local, domain) = email.rsplit_once('@')?;
        if !domain.eq_ignore_ascii_case("users.noreply.github.com") {
            return None;
        }
        let (id, name) = local.split_once('+').map_or((None, local), |(id, name)| (Some(id), name));
        let login = normalize_login(name)?;
        let avatar_url = match id {
            Some(id) if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) => {
                format!("https://avatars.githubusercontent.com/u/{id}")
            }
            Some(_) => return None,
            None => format!("https://github.com/{login}.png"),
        };
        Some(Self { login, name: None, avatar_url: Some(avatar_url) })
    }

    fn avatar_url(&self) -> Option<Url> {
        let mut url = Url::parse(self.avatar_url.as_deref()?).ok()?;
        if url.scheme() != "https" || !matches!(url.host_str(), Some("avatars.githubusercontent.com" | "github.com")) {
            return None;
        }
        let query: Vec<_> =
            url.query_pairs().filter(|(key, _)| key != "s").map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        url.set_query(None);
        url.query_pairs_mut().extend_pairs(query).append_pair("s", &AVATAR_SIZE.to_string());
        Some(url)
    }
}

pub(crate) struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn gh(&self, project: &Path, args: &[&str]) -> Option<Vec<u8>> {
        let output = Command::new("gh")
            .current_dir(project)
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        // GraphQL can return usable data alongside field errors.
        (output.status.success() || args.get(1) == Some(&"graphql")).then_some(output.stdout)
    }

    fn download_avatar(&self, url: &str) -> Option<Vec<u8>> {
        let output = Command::new("curl")
            .args([
                "-q",
                "--fail",
                "--silent",
                "--location",
                "--max-redirs",
                "3",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-time",
                "8",
                "--max-filesize",
                "1048576",
                "--",
            ])
            .arg(url)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        output.status.success().then_some(output.stdout)
    }
}

pub(crate) fn git(project: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(project)
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(crate) fn repository(project: &Path) -> Option<Repository> {
    let remotes = git(project, &["remote", "-v"])?;
    let mut github = remotes.lines().filter_map(|line| {
        let (remote, value) = line.split_once('\t')?;
        let url = value.strip_suffix(" (fetch)")?;
        Some((remote, parse_remote(url)?))
    });
    let (remote, first) = github.next()?;
    if remote == "origin" {
        return Some(first);
    }
    Some(github.find(|(remote, _)| *remote == "origin").map_or(first, |(_, repo)| repo))
}

fn parse_remote(remote: &str) -> Option<Repository> {
    let url = if remote.contains("://") {
        Url::parse(remote).ok()?
    } else {
        let (authority, path) = remote.split_once(':')?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        Url::parse(&format!("ssh://github.com/{}", path.trim_start_matches('/'))).ok()?
    };
    match (url.scheme(), url.host_str()) {
        ("http" | "https" | "git" | "ssh", Some("github.com")) | ("ssh", Some("ssh.github.com")) => {}
        _ => return None,
    }
    let (owner, name) = url.path().trim_matches('/').split_once('/')?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return None;
    }
    Some(Repository { owner: normalize_login(owner)?, name: name.to_ascii_lowercase() })
}

pub(crate) fn normalize_login(login: &str) -> Option<String> {
    let name = login.strip_suffix("[bot]").unwrap_or(login);
    (!name.is_empty() && name.len() <= 39 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
        .then(|| login.to_ascii_lowercase())
}

pub(crate) fn current_user(runner: &dyn CommandRunner, project: &Path) -> Option<Account> {
    let bytes = runner.gh(project, &["api", "user", "--hostname", "github.com"])?;
    let account: Account = serde_json::from_slice(&bytes).ok()?;
    normalize_login(&account.login)?;
    Some(account)
}

pub(crate) fn commit_key(sha: &str) -> Option<String> {
    ((4..=64).contains(&sha.len()) && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
}

#[derive(Deserialize)]
struct BatchResponse {
    data: Option<BatchData>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct BatchData {
    repository: Option<HashMap<String, Option<Commit>>>,
}

#[derive(Deserialize)]
struct Commit {
    author: Option<GitActor>,
}

#[derive(Deserialize)]
struct GitActor {
    user: Option<Account>,
}

/// Return an entry for each confirmed result. Missing fields or GraphQL
/// errors leave that commit eligible for a later refresh.
pub(crate) fn commit_accounts(
    runner: &dyn CommandRunner,
    project: &Path,
    repo: &Repository,
    shas: &[String],
) -> Vec<(String, Option<Account>)> {
    let mut query = format!(r#"query {{ repository(owner: "{}", name: "{}") {{"#, repo.owner, repo.name);
    for (index, sha) in shas.iter().enumerate() {
        let _ = write!(
            query,
            r#" c{index}: object(expression: "{sha}") {{ ... on Commit {{ author {{ user {{ login name avatarUrl(size: 64) }} }} }} }} "#
        );
    }
    query.push_str("} }");
    let field = format!("query={query}");
    let response: Option<BatchResponse> = runner
        .gh(project, &["api", "graphql", "--hostname", "github.com", "-f", &field])
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let Some(BatchResponse { data: Some(BatchData { repository: Some(mut commits) }), errors }) = response else {
        return Vec::new();
    };
    shas.iter()
        .enumerate()
        .filter_map(|(index, sha)| {
            let commit = commits.remove(&format!("c{index}"))?;
            if !errors.is_empty()
                && commit
                    .as_ref()
                    .and_then(|commit| commit.author.as_ref())
                    .and_then(|author| author.user.as_ref())
                    .is_none()
            {
                return None;
            }
            let user = commit.and_then(|commit| commit.author).and_then(|author| author.user);
            Some((sha.clone(), user))
        })
        .collect()
}

pub(crate) fn avatar_png(runner: &dyn CommandRunner, account: &Account) -> Option<Vec<u8>> {
    let url = account.avatar_url()?;
    let bytes = runner.download_avatar(url.as_str())?;
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(512);
    limits.max_image_height = Some(512);
    limits.max_alloc = Some(8 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let mut png = Cursor::new(Vec::new());
    image.thumbnail(AVATAR_SIZE, AVATAR_SIZE).write_to(&mut png, ImageFormat::Png).ok()?;
    Some(png.into_inner())
}
