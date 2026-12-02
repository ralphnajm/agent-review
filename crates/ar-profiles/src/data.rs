//! People in the data layer: who the operator is in each project and who
//! made each commit, as the profile connector (git config and the GitHub CLI,
//! on the sync engine) last resolved them. The app asks
//! ([`ProfileAction::Ask`]) and the views follow the entities; avatars stay
//! image files in the cache, which the profiles name.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError, Trigger};
use ar_data::{Action, Actor, Effect, Entity, Error, Reader, Refused, Tx};

use crate::{CommitAuthor, Lookup, Profile, Profiles};

/// The connector's name.
pub const CONNECTOR: &str = "github-profile";
/// How often the operators' profiles are looked up again (the GitHub account
/// and picture are kept a day in the cache).
const REFRESH: Duration = Duration::from_hours(1);

/// Who the operator is in a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorProfile {
    pub project: PathBuf,
    pub profile: Profile,
}

impl Entity for OperatorProfile {
    const KIND: &'static str = "operator_profile";
    fn id(&self) -> String {
        self.project.display().to_string()
    }
}

/// Who made a commit of a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorProfile {
    pub project: PathBuf,
    pub sha: String,
    pub profile: Profile,
}

impl Entity for AuthorProfile {
    const KIND: &'static str = "author_profile";
    fn id(&self) -> String {
        format!("{}@{}", self.project.display(), self.sha)
    }
}

/// What's asked of the connector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Ask {
    /// The operator in the project; `refresh` looks the GitHub account up again now.
    Operator { refresh: bool },
    /// Who made these commits.
    Authors { authors: Vec<CommitAuthor> },
}

/// Something asked of the connector, until it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRequest {
    pub project: PathBuf,
    pub ask: Ask,
    /// When it was asked (Unix seconds); an answer started before it doesn't count.
    pub at: i64,
}

impl Entity for ProfileRequest {
    const KIND: &'static str = "profile_request";
    fn id(&self) -> String {
        request_id(&self.project, &self.ask)
    }
}

fn request_id(project: &Path, ask: &Ask) -> String {
    let what = match ask {
        Ask::Operator { .. } => "operator",
        Ask::Authors { .. } => "authors",
    };
    format!("{what}:{}", project.display())
}

/// What's waiting to be answered.
pub fn requests(read: &Reader<'_>) -> Result<Vec<ProfileRequest>, Error> {
    read.all::<ProfileRequest>()
}

/// The operator's profile in every project looked up.
pub fn operators(read: &Reader<'_>) -> Result<Vec<OperatorProfile>, Error> {
    read.all::<OperatorProfile>()
}

/// The commit authors of `project` resolved so far.
pub fn authors(read: &Reader<'_>, project: &Path) -> Result<Vec<AuthorProfile>, Error> {
    let project = project.display().to_string();
    read.filter::<AuthorProfile>("json_extract(body, '$.project') = ?2", &[&project])
}

/// The changes to profiles.
#[derive(Debug, Clone)]
pub enum ProfileAction {
    /// Asks the connector for `ask` in `project`.
    Ask { project: PathBuf, ask: Ask },
    /// The operator in `project`, as resolved for a request at `asked_at`.
    Operator { project: PathBuf, profile: Profile, asked_at: i64 },
    /// The authors of commits of `project`, by commit.
    Authors { project: PathBuf, profiles: Vec<(String, Profile)>, asked_at: i64 },
}

impl Action for ProfileAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "profile.ask",
            Self::Operator { .. } => "profile.operator",
            Self::Authors { .. } => "profile.authors",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let connector = matches!(tx.actor(), Actor::Connector { name } if name == CONNECTOR);
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        if !matches!(self, Self::Ask { .. }) && !connector {
            return Err(Refused::NotAllowed("Only the profile connector resolves profiles".into()));
        }
        match self {
            Self::Ask { project, ask } => {
                if !matches!(tx.actor(), Actor::Operator | Actor::App) {
                    return Err(Refused::NotAllowed("Only the app asks for profiles".into()));
                }
                tx.put(&ProfileRequest { project: project.clone(), ask: ask.clone(), at: tx.now() });
            }
            Self::Operator { project, profile, asked_at } => {
                let entity = OperatorProfile { project: project.clone(), profile: profile.clone() };
                if tx.read().get::<OperatorProfile>(&entity.id()).map_err(invalid)?.as_ref() != Some(&entity) {
                    tx.put(&entity);
                }
                retire(tx, &request_id(project, &Ask::Operator { refresh: false }), *asked_at)?;
            }
            Self::Authors { project, profiles, asked_at } => {
                for (sha, profile) in profiles {
                    let entity = AuthorProfile { project: project.clone(), sha: sha.clone(), profile: profile.clone() };
                    if tx.read().get::<AuthorProfile>(&entity.id()).map_err(invalid)?.as_ref() != Some(&entity) {
                        tx.put(&entity);
                    }
                }
                retire(tx, &request_id(project, &Ask::Authors { authors: Vec::new() }), *asked_at)?;
            }
        }
        Ok(())
    }
}

/// Forgets the request `id`, unless it was asked again after `asked_at`.
fn retire(tx: &mut Tx<'_>, id: &str, asked_at: i64) -> Result<(), Refused> {
    let request = tx.read().get::<ProfileRequest>(id).map_err(|err| Refused::Invalid(err.to_string()))?;
    if request.is_some_and(|request| request.at <= asked_at) {
        tx.delete::<ProfileRequest>(id);
    }
    Ok(())
}

/// Waits for a lookup to settle: its last snapshot. The lookup's worker ends
/// once git and the GitHub CLI have answered, or failed.
fn settle<T>(lookup: Lookup<T>) -> T {
    let mut last = lookup.initial;
    while let Ok(next) = lookup.updates.recv_blocking() {
        last = next;
    }
    last
}

/// Git config and the GitHub CLI, as the sync engine's connector: it answers
/// the app's requests and looks the operators up again every hour.
pub struct ProfileConnector {
    profiles: Profiles,
    /// When the operators were last looked up on schedule (Unix seconds).
    last_round: std::cell::Cell<i64>,
}

impl ProfileConnector {
    pub fn new(profiles: Profiles) -> Self {
        Self { profiles, last_round: std::cell::Cell::new(0) }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX))
}

impl Connector for ProfileConnector {
    fn name(&self) -> &str {
        CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(REFRESH),
            triggers: vec![Trigger::Change(ProfileRequest::KIND)],
            ..Schedule::default()
        }
    }

    /// Whether GitHub answers shows in the profiles themselves (their status).
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let started = now();
        let mut requests = ctx.read(requests)?;
        // On schedule, every operator known is looked up again.
        if started - self.last_round.get() >= i64::try_from(REFRESH.as_secs()).unwrap_or(i64::MAX) {
            self.last_round.set(started);
            for known in ctx.read(operators)? {
                if !requests.iter().any(|request| request.project == known.project) {
                    let ask = Ask::Operator { refresh: false };
                    requests.push(ProfileRequest { project: known.project, ask, at: started });
                }
            }
        }
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        for request in requests {
            if ctx.is_stopping() {
                break;
            }
            let project = request.project.clone();
            match request.ask {
                Ask::Operator { refresh } => {
                    let lookup = if refresh {
                        self.profiles.refresh_operator(&project)
                    } else {
                        self.profiles.operator(&project)
                    };
                    let profile = settle(lookup);
                    actions.push(Box::new(ProfileAction::Operator { project, profile, asked_at: started }));
                }
                Ask::Authors { authors } => {
                    let profiles = settle(self.profiles.resolve_authors(&project, &authors));
                    let profiles = authors.into_iter().map(|author| author.sha).zip(profiles).collect();
                    actions.push(Box::new(ProfileAction::Authors { project, profiles, asked_at: started }));
                }
            }
        }
        Ok(actions)
    }

    fn push(&self, _effect: &Effect, _ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        Ok(Outcome::Done)
    }
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;
    use crate::{Avatar, GithubStatus};

    fn person(name: &str) -> Profile {
        Profile {
            name: name.into(),
            email: None,
            github_login: None,
            github_status: GithubStatus::NotSignedIn,
            avatar: Avatar::Initials { text: name[..1].into(), color_index: 1 },
        }
    }

    #[test]
    fn what_the_app_asks_the_connector_answers_and_the_views_read() {
        let hub = Hub::in_memory().unwrap();
        let project = PathBuf::from("/p");
        let ask = |ask| ProfileAction::Ask { project: project.clone(), ask };
        hub.apply(&Actor::App, &ask(Ask::Operator { refresh: false })).unwrap();
        let author = CommitAuthor { sha: "abc".into(), name: "Sam".into(), email: String::new() };
        hub.apply(&Actor::App, &ask(Ask::Authors { authors: vec![author] })).unwrap();
        let asked = hub.read(requests).unwrap();
        assert_eq!(asked.len(), 2);
        let connector = Actor::Connector { name: CONNECTOR.into() };
        let answer =
            ProfileAction::Operator { project: project.clone(), profile: person("Ada"), asked_at: asked[0].at };
        // Only the connector answers.
        assert!(hub.apply(&Actor::App, &answer).is_err());
        hub.apply(&connector, &answer).unwrap();
        let authors = ProfileAction::Authors {
            project: project.clone(),
            profiles: vec![("abc".into(), person("Sam"))],
            asked_at: asked[0].at,
        };
        hub.apply(&connector, &authors).unwrap();
        assert_eq!(hub.read(operators).unwrap()[0].profile.name, "Ada");
        assert_eq!(hub.read(|read| super::authors(read, &project)).unwrap()[0].sha, "abc");
        assert_eq!(hub.read(requests).unwrap(), []);
    }
}
