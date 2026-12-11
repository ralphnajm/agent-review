//! Repo Git identities and GitHub avatars, resolved without blocking the caller.

mod cache;
mod commands;
pub mod data;
mod github;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use async_channel::{Receiver, Sender};
use cache::{Cache, Entry};
use github::{Account, Repository};

/// The GitHub repository a folder's `origin` is, as `owner/name`, if it's on github.com.
pub fn github_repository(folder: &Path) -> Option<String> {
    let repository = github::repository(folder)?;
    Some(format!("{}/{}", repository.owner, repository.name))
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub name: String,
    pub email: Option<String>,
    pub github_login: Option<String>,
    pub github_status: GithubStatus,
    pub avatar: Avatar,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum GithubStatus {
    #[default]
    Checking,
    CliNotFound,
    NotSignedIn,
    SignedIn,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Avatar {
    Image(PathBuf),
    /// Palette index in 0..12, stable across processes.
    Initials {
        text: String,
        color_index: u8,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CommitAuthor {
    pub sha: String,
    pub name: String,
    /// An empty address is treated as unknown.
    pub email: String,
}

/// An immediate snapshot and replacement snapshots in order. The channel closes
/// when the worker finishes. An avatar refreshed at the same path also emits
/// a snapshot so callers can reload the image.
pub struct Lookup<T> {
    pub initial: T,
    pub updates: Receiver<T>,
}

/// External GitHub I/O. Both methods are called on background threads.
pub trait CommandRunner: Send + Sync + 'static {
    /// # Errors
    /// Returns the reason the GitHub CLI could not provide a response.
    fn gh(&self, repo_dir: &Path, args: &[&str]) -> Result<Vec<u8>, CommandError>;
    fn download_avatar(&self, url: &str) -> Option<Vec<u8>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandError {
    NotFound,
    NotSignedIn,
    Failed,
}

#[derive(Clone)]
pub struct Profiles {
    inner: Arc<Inner>,
}

struct Inner {
    cache: Cache,
    runner: Box<dyn CommandRunner>,
    memory: Mutex<Memory>,
}

#[derive(Default)]
struct Memory {
    operators: HashMap<PathBuf, Profile>,
    repos: HashMap<PathBuf, Repository>,
    logins: HashMap<Repository, HashMap<String, String>>,
    avatars: HashMap<String, PathBuf>,
}

impl Profiles {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self::with_runner(cache_dir, commands::SystemRunner)
    }

    pub fn with_runner(cache_dir: impl Into<PathBuf>, runner: impl CommandRunner) -> Self {
        Self {
            inner: Arc::new(Inner {
                cache: Cache(cache_dir.into()),
                runner: Box::new(runner),
                memory: Mutex::new(Memory::default()),
            }),
        }
    }

    /// Read the effective Git config for this repo and enrich it with the
    /// GitHub CLI's signed-in account. GitHub's name is a fallback for an unset
    /// Git name. A cold lookup starts with initials and publishes Git and disk
    /// results before refreshing over the network.
    pub fn operator(&self, repo_dir: &Path) -> Lookup<Profile> {
        self.lookup_operator(repo_dir, false)
    }

    /// Retry the GitHub account and picture lookup immediately.
    pub fn refresh_operator(&self, repo_dir: &Path) -> Lookup<Profile> {
        self.lookup_operator(repo_dir, true)
    }

    fn lookup_operator(&self, repo_dir: &Path, refresh: bool) -> Lookup<Profile> {
        let initial =
            self.inner.memory().operators.get(repo_dir).cloned().unwrap_or_else(|| profile(None, None, None, None));
        let repo = repo_dir.to_owned();
        self.lookup(initial, move |inner, update| inner.operator(&repo, refresh, update))
    }

    /// Resolve a history page in input order. For GitHub repositories, the
    /// worker batches commit lookups and infers GitHub noreply logins locally.
    pub fn resolve_authors(&self, repo_dir: &Path, authors: &[CommitAuthor]) -> Lookup<Vec<Profile>> {
        let initial = self.inner.memory().authors(repo_dir, authors);
        let repo = repo_dir.to_owned();
        let authors = authors.to_owned();
        self.lookup(initial, move |inner, update| inner.authors(&repo, &authors, update))
    }

    fn lookup<T: Clone + Eq + Send + 'static>(
        &self,
        initial: T,
        job: impl FnOnce(&Inner, &mut Update<T>) + Send + 'static,
    ) -> Lookup<T> {
        let (sender, updates) = async_channel::unbounded();
        let inner = self.inner.clone();
        let mut update = Update { sender, last: initial.clone() };
        let _ = thread::Builder::new().name("ar-profiles".to_owned()).spawn(move || job(&inner, &mut update));
        Lookup { initial, updates }
    }
}

struct Update<T> {
    sender: Sender<T>,
    last: T,
}

impl<T: Clone + Eq> Update<T> {
    fn send(&mut self, snapshot: T, avatar_refreshed: bool) {
        if avatar_refreshed || self.last != snapshot {
            self.last = snapshot.clone();
            let _ = self.sender.try_send(snapshot);
        }
    }
}

impl Inner {
    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn operator(&self, repo: &Path, refresh: bool, update: &mut Update<Profile>) {
        let git = |key| github::git(repo, &["config", "--get", key]).filter(|value| !value.is_empty());
        let name = git("user.name");
        let email = git("user.email");
        let path = Path::new("operator.json");
        let cached: Option<Entry<Account>> = self.cache.read(path);
        let publish = |account: Option<&Account>, status, update: &mut Update<Profile>, avatar_refreshed| {
            let login = account.and_then(|account| github::normalize_login(&account.login));
            let avatar = login.as_deref().and_then(|login| self.cache.avatar(login)).map(|(path, _)| path);
            let name = name.as_deref().or_else(|| account.and_then(|account| account.name.as_deref()));
            let mut snapshot = profile(name, email.as_deref(), login, avatar);
            snapshot.github_status = status;
            self.memory().operators.insert(repo.to_owned(), snapshot.clone());
            update.send(snapshot, avatar_refreshed);
        };
        let cached_account = cached.as_ref().map(|entry| &entry.value);
        let cached_status = if cached_account.is_some() { GithubStatus::SignedIn } else { GithubStatus::Checking };
        publish(cached_account, cached_status, update, false);
        let refreshed = if !refresh && cached.as_ref().is_some_and(Entry::fresh) {
            None
        } else {
            match github::current_user(self.runner.as_ref(), repo) {
                Ok(account) => Some(account),
                Err(CommandError::Failed) if cached_account.is_some() => None,
                Err(error) => {
                    let status = match error {
                        CommandError::NotFound => GithubStatus::CliNotFound,
                        CommandError::NotSignedIn => GithubStatus::NotSignedIn,
                        CommandError::Failed => GithubStatus::Unavailable,
                    };
                    publish(None, status, update, false);
                    return;
                }
            }
        };
        if let Some(account) = &refreshed {
            self.cache.save(path, account);
            publish(Some(account), GithubStatus::SignedIn, update, false);
        }
        if let Some(account) = refreshed.as_ref().or(cached_account) {
            let avatar_refreshed = self.refresh_avatar(account, refresh);
            publish(Some(account), GithubStatus::SignedIn, update, avatar_refreshed);
        }
    }

    fn authors(&self, folder: &Path, authors: &[CommitAuthor], update: &mut Update<Vec<Profile>>) {
        let Some(repo) = github::repository(folder) else {
            self.memory().repos.remove(folder);
            let snapshot = self.memory().authors(folder, authors);
            update.send(snapshot, false);
            return;
        };
        let keys: BTreeSet<_> = authors
            .iter()
            .filter(|author| Account::from_noreply(&author.email).is_none())
            .filter_map(|author| github::commit_key(&author.sha))
            .collect();
        let mut pending = Vec::new();
        let mut accounts = HashMap::new();
        for key in keys {
            let entry: Option<Entry<Option<Account>>> = self.cache.read(&Cache::commit_path(&repo, &key));
            if !entry.as_ref().is_some_and(Entry::fresh) {
                pending.push(key.clone());
            }
            if let Some(entry) = entry {
                accounts.insert(key, entry.value);
            }
        }
        self.publish_authors(folder, &repo, authors, &accounts, update, false);
        for batch in pending.chunks(github::BATCH_SIZE) {
            for (key, account) in github::commit_accounts(self.runner.as_ref(), folder, &repo, batch) {
                self.cache.save(&Cache::commit_path(&repo, &key), &account);
                accounts.insert(key, account);
            }
        }
        let avatars = self.publish_authors(folder, &repo, authors, &accounts, update, false);
        // Bound simultaneous downloads for histories containing many unique authors.
        let avatar_refreshed = thread::scope(|scope| {
            let mut workers = Vec::new();
            for chunk in avatars.chunks(avatars.len().div_ceil(4).max(1)) {
                workers.push(scope.spawn(move || {
                    let mut refreshed = false;
                    for account in chunk {
                        refreshed |= self.refresh_avatar(account, false);
                    }
                    refreshed
                }));
            }
            let mut refreshed = false;
            for worker in workers {
                refreshed |= worker.join().unwrap_or_default();
            }
            refreshed
        });
        self.publish_authors(folder, &repo, authors, &accounts, update, avatar_refreshed);
    }

    fn publish_authors(
        &self,
        folder: &Path,
        repo: &Repository,
        authors: &[CommitAuthor],
        accounts: &HashMap<String, Option<Account>>,
        update: &mut Update<Vec<Profile>>,
        avatar_refreshed: bool,
    ) -> Vec<Account> {
        let mut avatars = HashMap::new();
        for author in authors {
            let key = github::commit_key(&author.sha);
            let account = Account::from_noreply(&author.email).or_else(|| accounts.get(key.as_ref()?)?.clone());
            if let Some((login, account)) =
                account.and_then(|account| Some((github::normalize_login(&account.login)?, account)))
            {
                avatars.entry(login).or_insert(account);
            }
        }
        let cached: Vec<_> =
            avatars.keys().map(|login| (login.clone(), self.cache.avatar(login).map(|(path, _)| path))).collect();
        let mut memory = self.memory();
        memory.repos.insert(folder.to_owned(), repo.clone());
        let repo_logins = memory.logins.entry(repo.clone()).or_default();
        for (sha, account) in accounts {
            if let Some(login) = account.as_ref().and_then(|account| github::normalize_login(&account.login)) {
                repo_logins.insert(sha.clone(), login);
            } else {
                repo_logins.remove(sha);
            }
        }
        for (login, path) in cached {
            if let Some(path) = path {
                memory.avatars.insert(login, path);
            } else {
                memory.avatars.remove(&login);
            }
        }
        let snapshot = memory.authors(folder, authors);
        drop(memory);
        update.send(snapshot, avatar_refreshed);
        avatars.into_values().collect()
    }

    fn refresh_avatar(&self, account: &Account, refresh: bool) -> bool {
        let Some(login) = github::normalize_login(&account.login) else { return false };
        if !refresh && self.cache.avatar(&login).is_some_and(|(_, fresh)| fresh) {
            return false;
        }
        github::avatar_png(self.runner.as_ref(), account).and_then(|png| self.cache.save_avatar(&login, &png)).is_some()
    }
}

impl Memory {
    fn authors(&self, repo: &Path, authors: &[CommitAuthor]) -> Vec<Profile> {
        let repo = self.repos.get(repo);
        authors
            .iter()
            .map(|author| {
                let login = repo.and_then(|repo| {
                    Account::from_noreply(&author.email)
                        .map(|account| account.login)
                        .or_else(|| self.logins.get(repo)?.get(&github::commit_key(&author.sha)?).cloned())
                });
                let avatar = login.as_ref().and_then(|login| self.avatars.get(login)).cloned();
                profile(Some(&author.name), Some(&author.email), login, avatar)
            })
            .collect()
    }
}

fn profile(name: Option<&str>, email: Option<&str>, github_login: Option<String>, avatar: Option<PathBuf>) -> Profile {
    let email = email.map(str::trim).filter(|email| !email.is_empty()).map(str::to_owned);
    let name = name.map(str::trim).filter(|name| !name.is_empty()).or(github_login.as_deref()).unwrap_or("Unknown");
    let avatar = avatar.map_or_else(|| initials(name, email.as_deref()), Avatar::Image);
    Profile { name: name.to_owned(), email, github_login, github_status: GithubStatus::default(), avatar }
}

fn initials(name: &str, email: Option<&str>) -> Avatar {
    let mut words = name.split_whitespace();
    let first = words.next().and_then(|word| word.chars().next()).unwrap_or('?');
    let last = words.next_back().and_then(|word| word.chars().next());
    let text = std::iter::once(first).chain(last).flat_map(char::to_uppercase).collect();
    let key = email.map_or_else(|| name.to_owned(), str::to_ascii_lowercase);
    let color_index = sha1_smol::Sha1::from(key.as_bytes()).digest().bytes()[0] % 12;
    Avatar::Initials { text, color_index }
}

#[cfg(test)]
mod tests;
