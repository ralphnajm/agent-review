//! The user's repos and the threads in each: conversations with an agent,
//! kept so they can be read again and continued later.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use ar_agents::transcript::Item;
use ar_agents::{AgentKind, PlanStep};
use ar_repo::hash;

use crate::durable;
use crate::thread_data::repo_key;

/// A thread as the repo's list shows it, without its conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMeta {
    pub id: String,
    /// The agent the thread talks to; it doesn't change once the thread has started.
    pub agent: AgentKind,
    /// The chat's name: the first message, shortened, until something names it.
    pub title: String,
    /// Where the title came from.
    #[serde(default, skip_serializing_if = "TitleSource::is_first_line")]
    pub title_source: TitleSource,
    /// When it started and last changed, in Unix seconds.
    pub created: i64,
    pub updated: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// The agent's id for the conversation, to continue it.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The folder the thread works in when it isn't the repo's, such as a
    /// worktree the agent moved to.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    /// The folder its agent's session was started in, when that isn't the
    /// repo's: a session that carries the thread on from another agent's
    /// starts in the folder the thread works in, and is resumed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_folder: Option<PathBuf>,
    /// The branch it last worked on.
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub state: ThreadState,
    /// The app stopped during this turn. Its runner picks it up on the next start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_on_start: bool,
    /// The agent's plan for its work, as last set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanStep>,
    /// The agent's last message the conversation can be rewound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// Set while the thread waits for its agent's usage limit to reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<Pause>,
    /// Who the thread's agent works with, on the other end.
    #[serde(default, skip_serializing_if = "Participants::is_empty")]
    pub participants: Participants,
    /// What a ticket's first message decided about the session it starts
    /// with, kept until the session has: a restart before it starts one
    /// goes on as decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_start: Option<FirstStart>,
}

/// Where a thread's title came from, which decides what may replace it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    /// The first line of its first message, until something names it.
    #[default]
    FirstLine,
    /// The name the app asked its agent's CLI for after the first reply.
    Auto,
    /// Someone renamed it.
    Person,
    /// An agent or bot renamed it.
    Agent,
}

impl TitleSource {
    #[expect(clippy::trivially_copy_pass_by_ref, reason = "serde's skip_serializing_if takes a reference")]
    fn is_first_line(&self) -> bool {
        *self == Self::FirstLine
    }

    /// Whether something named the thread on purpose or already: the app's
    /// own naming leaves such a title alone.
    pub fn is_named(self) -> bool {
        self != Self::FirstLine
    }

    /// How much the title counts: a saved copy of the thread never lowers it.
    pub fn rank(self) -> u8 {
        match self {
            Self::FirstLine => 0,
            Self::Auto => 1,
            Self::Person | Self::Agent => 2,
        }
    }
}

/// The longest a chat's name is, in characters.
pub const MAX_TITLE: usize = 80;

/// `title` as one chat name: on one line, without extra spaces, cut at
/// [`MAX_TITLE`] characters.
pub fn clean_title(title: &str) -> String {
    let one_line = title.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(MAX_TITLE).collect::<String>().trim_end().to_owned()
}

/// How a thread's first session starts: in a new worktree, or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstStart {
    pub worktree: bool,
}

/// Someone on the other end of a thread from its agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Participant {
    /// The user.
    Operator,
    /// A bot, by its id.
    Bot(String),
}

/// A thread's participants: who started it first, then whoever joined it
/// since (the operator, by writing in it or answering it). Empty only in
/// records from before participants were kept, until they're migrated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Participants(Vec<Participant>);

impl Participants {
    /// A thread `who` started.
    pub fn started_by(who: Participant) -> Self {
        Self(vec![who])
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Participant> {
        self.0.iter()
    }

    /// Who started the thread.
    pub fn starter(&self) -> Option<&Participant> {
        self.0.first()
    }

    /// Adds `who`, unless they're in it already; whether they weren't.
    pub fn join(&mut self, who: Participant) -> bool {
        let new = !self.0.contains(&who);
        if new {
            self.0.push(who);
        }
        new
    }

    /// Whether the operator is one: what they're asked in the thread is for them.
    pub fn has_operator(&self) -> bool {
        self.0.contains(&Participant::Operator)
    }

    /// The bot among them, if one is: the one its agent's questions go to.
    pub fn bot(&self) -> Option<&str> {
        self.0.iter().find_map(|who| match who {
            Participant::Bot(id) => Some(id.as_str()),
            Participant::Operator => None,
        })
    }
}

/// A paused thread: its agent's usage limit stopped it, and it goes on by
/// itself once the limit resets; or someone paused it (`by`: a bot, an agent
/// or the user, pausing a ticket's work), and it waits until it's resumed or
/// its `until` comes. Either way what's sent to it waits meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// When it paused, in Unix seconds.
    pub since: i64,
    /// When it goes on: the limit's reset, if the agent said (else the app
    /// checks the agent's usage); for someone's pause, the time they gave,
    /// if any (else when it's resumed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    /// The pause cut off a turn. Older versions only saved pauses after failed turns.
    #[serde(default = "paused_turn")]
    pub interrupted: bool,
    /// Who paused it and why, when someone did rather than its agent's usage limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<PausedBy>,
}

/// Who paused a thread, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedBy {
    /// Their name as the thread shows it, such as a bot's.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn paused_turn() -> bool {
    true
}

impl Pause {
    /// A pause of its agent's usage limit.
    pub fn limit(since: i64, until: Option<i64>, interrupted: bool) -> Self {
        Self { since, until, interrupted, by: None }
    }

    /// Whether its agent's usage limit holds it, rather than someone.
    pub fn is_limit(&self) -> bool {
        self.by.is_none()
    }

    /// What holds it, in a few words: "Paused by Hubie: pausing all work",
    /// or "Paused: usage limit".
    pub fn label(&self) -> String {
        match &self.by {
            None => "Paused: usage limit".to_owned(),
            Some(PausedBy { name, reason: Some(reason) }) => format!("Paused by {name}: {reason}"),
            Some(PausedBy { name, reason: None }) => format!("Paused by {name}"),
        }
    }
}

impl ThreadMeta {
    pub fn finished_at(&self) -> i64 {
        self.finished_at.unwrap_or(self.updated)
    }

    /// Where the saved thread stands at `now`, when no runner follows it: a
    /// usage pause holds only while its agent's limit does. `limited` is what
    /// a read of the agent's usage since the pause says, if there's one; else
    /// the pause holds until its reset time, when it said one. Someone's
    /// pause holds until its time, if it has one, whatever the usage says.
    pub fn state_now(&self, limited: Option<bool>, now: i64) -> ThreadState {
        if self.state != ThreadState::Paused {
            return self.state;
        }
        let held = match (limited, &self.paused) {
            (_, Some(pause)) if !pause.is_limit() => pause.until.is_none_or(|until| until > now),
            (Some(limited), _) => limited,
            (None, Some(Pause { until: Some(until), .. })) => *until > now,
            (None, _) => true,
        };
        if held { ThreadState::Paused } else { ThreadState::Idle }
    }
}

/// Where a thread stands: what its agent is doing. A review it asked for
/// is its own thing, with its own state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    /// The agent is working on a request.
    Running,
    /// Waiting for the user.
    #[default]
    Idle,
    /// The agent stopped before finishing, such as when the app quit.
    Interrupted,
    /// The agent's turn ended with an error.
    Failed,
    /// The agent's usage limit stopped it; it goes on when the limit resets.
    Paused,
    /// Marked done: archived, out of the repo's active list.
    Done,
}

impl ThreadState {
    /// Whether the thread waits on the user to look at it.
    pub fn needs_user(self) -> bool {
        matches!(self, Self::Interrupted | Self::Failed)
    }
}

/// The repos and their threads, and which repo is open: one of them,
/// or the operator's chats with no repo ([`crate::settings::no_repo_dir`]).
#[derive(Debug, Default)]
pub struct Workspace {
    repos: Vec<PathBuf>,
    active: Option<PathBuf>,
    /// Where the chats with no repo are kept, like a repo's but not one.
    no_repo: PathBuf,
    /// Each repo's threads by its key ([`crate::thread_data::repo_key`]),
    /// most recently changed first, as the data layer has them.
    threads: HashMap<String, Vec<ThreadMeta>>,
}

impl Workspace {
    /// The `repos`, with `last` open if it's one of them (or no repo's
    /// chats), or else the first.
    pub fn new(repos: Vec<PathBuf>, last: Option<PathBuf>) -> Self {
        let no_repo = crate::settings::no_repo_dir();
        let active = last.filter(|last| repos.contains(last) || *last == no_repo).or_else(|| repos.first().cloned());
        Self { repos, active, no_repo, threads: HashMap::new() }
    }

    pub fn repos(&self) -> &[PathBuf] {
        &self.repos
    }

    /// Where the operator's chats with no repo are kept.
    pub fn no_repo(&self) -> &Path {
        &self.no_repo
    }

    /// Whether `repo` holds the operator's chats: a repo, or no repo's.
    pub fn has_chats(&self, repo: &Path) -> bool {
        repo == self.no_repo || self.repos.iter().any(|p| p == repo)
    }

    /// Every place the operator's chats are kept: the repos, then no repo's.
    pub fn chat_repos(&self) -> impl Iterator<Item = &Path> {
        self.repos.iter().map(PathBuf::as_path).chain(std::iter::once(self.no_repo.as_path()))
    }

    pub fn active(&self) -> Option<&Path> {
        self.active.as_deref()
    }

    /// Adds `repo` and opens it; returns whether it's new.
    pub fn add_repo(&mut self, repo: PathBuf) -> bool {
        let added = !self.repos.contains(&repo);
        if added {
            self.repos.push(repo.clone());
        }
        self.active = Some(repo);
        added
    }

    /// Removes `repo` from the list, opening the next one if it was open.
    /// Its threads stay on disk.
    pub fn remove_repo(&mut self, repo: &Path) {
        let Some(index) = self.repos.iter().position(|p| p == repo) else { return };
        self.repos.remove(index);
        if self.active.as_deref() == Some(repo) {
            self.active = self.repos.get(index).or_else(|| self.repos.last()).cloned();
        }
    }

    /// Opens `repo`, if it's one of the repos or no repo's.
    pub fn select(&mut self, repo: &Path) {
        if self.has_chats(repo) {
            self.active = Some(repo.to_path_buf());
        }
    }

    pub fn threads(&self, repo: &Path) -> &[ThreadMeta] {
        self.threads.get(&repo_key(repo)).map_or(&[], Vec::as_slice)
    }

    /// Every repo's threads, as the data layer has them now.
    pub fn set_all(&mut self, threads: impl IntoIterator<Item = crate::thread_data::StoredThread>) {
        self.threads.clear();
        for thread in threads {
            self.threads.entry(thread.repo_key).or_default().push(thread.meta);
        }
        for threads in self.threads.values_mut() {
            sort(threads);
        }
    }

    /// Adds `thread` to `repo`, or updates it if it's there.
    pub fn save_thread(&mut self, repo: &Path, thread: ThreadMeta) {
        let threads = self.threads.entry(repo_key(repo)).or_default();
        match threads.iter_mut().find(|t| t.id == thread.id) {
            Some(existing) => *existing = thread,
            None => threads.push(thread),
        }
        sort(threads);
    }

    /// Every repo's threads.
    pub fn all_threads(&self) -> impl Iterator<Item = &ThreadMeta> {
        self.threads.values().flatten()
    }

    pub fn thread(&self, repo: &Path, id: &str) -> Option<&ThreadMeta> {
        self.threads(repo).iter().find(|thread| thread.id == id)
    }

    pub fn remove_thread(&mut self, repo: &Path, id: &str) {
        if let Some(threads) = self.threads.get_mut(&repo_key(repo)) {
            threads.retain(|thread| thread.id != id);
        }
    }
}

fn sort(threads: &mut [ThreadMeta]) {
    threads.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
}

/// A new thread id, unique on this machine: the time, the process and a counter.
pub fn new_thread_id(now_millis: u128) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{now_millis:x}-{:x}-{count:x}", std::process::id())
}

/// A name for the git worktree of the thread `id`, from its first message:
/// a few of its words and a part of the id, so it reads well as a folder and
/// a branch and doesn't clash with another thread's.
pub fn worktree_name(id: &str, message: &str) -> String {
    const MAX: usize = 32;
    let mut name = String::new();
    for word in message.split(|c: char| !c.is_ascii_alphanumeric()).filter(|word| !word.is_empty()) {
        if name.len() + word.len() + 1 > MAX {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&word.to_ascii_lowercase());
    }
    if name.is_empty() {
        name.push_str("thread");
    }
    // The end of the id's time part changes with every thread.
    let time = id.split('-').next().unwrap_or(id);
    let tail = &time[time.len().saturating_sub(6)..];
    format!("{name}-{tail}")
}

/// A thread's title from its first message: the first line, cut at a word
/// within 60 characters.
pub fn title_from(message: &str) -> String {
    const MAX: usize = 60;
    let line = message.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    if line.chars().count() <= MAX {
        return line.to_owned();
    }
    let cut: String = line.chars().take(MAX).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head).trim_end();
    format!("{cut}…")
}

/// How long ago `then` was, the short way: now, 5m, 3h, 2d, 6w, then years.
pub fn relative_time(now: i64, then: i64) -> String {
    let seconds = (now - then).max(0);
    match seconds {
        0..60 => "now".to_owned(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        86_400..1_209_600 => format!("{}d", seconds / 86_400),
        1_209_600..31_536_000 => format!("{}w", seconds / 604_800),
        _ => format!("{}y", seconds / 31_536_000),
    }
}

/// Where each repo's threads keep their scratch pad folders, and where
/// the files from before the data layer are, which [`crate::thread_data`]
/// imports once and nothing writes again: per repo, an index of the
/// threads, and for each thread a log (`<id>.jsonl`) of its record and its
/// conversation, or before logs `<id>.json`.
///
/// A log's first line is its version; every other line is the thread's
/// record or one item of the conversation at its position, the latest line
/// winning.
#[derive(Debug, Clone)]
pub struct ThreadStore {
    dir: PathBuf,
}

/// The current versions of the index, of thread logs and of their queues.
/// A message being written and not sent yet: its text (with its `@path`
/// chips as written), the files attached, and its images as files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Draft {
    pub version: u64,
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub images: Vec<PathBuf>,
    /// The answers given so far to the questions the agent waits on, while
    /// the user works through them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answering: Option<Answering>,
}

impl Draft {
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty() && self.images.is_empty() && self.answering.is_none()
    }
}

/// Answers in progress to the agent's questions, one question at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answering {
    /// The questions, by their text: what the answers are for, also once the
    /// agent asks them again (as it does after a restart, under a new request).
    pub questions: Vec<String>,
    /// The question on screen.
    pub at: usize,
    /// For each question, what's picked and written so far.
    pub answers: Vec<AnswerDraft>,
}

/// What's picked and written so far for one question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnswerDraft {
    /// The options picked, by their place among the question's options.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub picked: Vec<usize>,
    /// The user's own answer, as written so far.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub typed: String,
    /// Whether their own answer is picked: one written for a question that
    /// takes one answer stays, unpicked, when an option is picked instead.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
}

pub(crate) const INDEX_VERSION: u64 = 1;
pub(crate) const LOG_VERSION: u64 = 1;
pub(crate) const QUEUE_VERSION: u64 = 1;
pub(crate) const DRAFT_VERSION: u64 = 1;

/// One line of a thread's log.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meta: Option<ThreadMeta>,
    /// The position of `value` in the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Item>,
}

impl ThreadStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The thread's private folder for notes, drafts and intermediate files.
    pub fn scratch_dir(&self, repo: &Path, id: &str) -> PathBuf {
        self.repo_dir(repo).join(format!("{}.scratch", safe_id(id)))
    }

    pub(crate) fn repo_dir(&self, repo: &Path) -> PathBuf {
        self.dir.join(hash::hex(repo.as_os_str().as_encoded_bytes()))
    }
}

/// `id` without anything that could leave its folder; ids come from [`new_thread_id`].
pub(crate) fn safe_id(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect()
}

/// What a thread's log holds.
#[derive(Debug, Default)]
pub(crate) struct Log {
    pub meta: Option<ThreadMeta>,
    pub items: Vec<Item>,
    /// The lines that couldn't be read, as they are.
    pub unreadable: Vec<String>,
    /// Its version, when it's newer than this build reads.
    pub newer: Option<u64>,
}

/// The latest thread record in the log at `path` (logs kept one before the
/// data layer), and the log's version when it's newer than this build reads.
pub(crate) fn log_meta(path: &Path) -> (Option<ThreadMeta>, Option<u64>) {
    let log = read_log(path);
    (log.meta, log.newer)
}

/// Reads a thread's log: its latest record and its conversation. Lines that
/// can't be read, such as one cut off by a crash, are skipped and kept
/// aside; a log from a newer version of the app is only noted as that.
pub(crate) fn read_log(path: &Path) -> Log {
    let Ok(text) = std::fs::read_to_string(path) else { return Log::default() };
    let (mut meta, mut items, mut unreadable) = (None, Vec::<Item>::new(), Vec::new());
    for (number, text) in text.lines().filter(|line| !line.trim().is_empty()).enumerate() {
        let Ok(line) = serde_json::from_str::<Line>(text) else {
            unreadable.push(text.to_owned());
            continue;
        };
        if number == 0
            && let Some(version) = line.version
            && durable::keep_if_newer(path, version, LOG_VERSION)
        {
            return Log { newer: Some(version), ..Log::default() };
        }
        if let Some(record) = line.meta {
            meta = Some(record);
        }
        if let (Some(index), Some(value)) = (line.item, line.value) {
            match index.cmp(&items.len()) {
                std::cmp::Ordering::Less => items[index] = value,
                // After a gap (lost lines), what follows still goes on the end.
                std::cmp::Ordering::Equal | std::cmp::Ordering::Greater => items.push(value),
            }
        }
    }
    Log { meta, items, unreadable, newer: None }
}

/// The conversation of a thread kept before logs (`<id>.json`, all its items at once).
pub(crate) fn read_v0(path: &Path) -> Option<Vec<Item>> {
    #[derive(Deserialize)]
    struct V0 {
        items: Vec<Item>,
    }
    serde_json::from_slice::<V0>(&std::fs::read(path).ok()?).ok().map(|v0| v0.items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_stopped_agent_waits_on_the_user() {
        use ThreadState::{Done, Failed, Idle, Interrupted, Paused, Running};
        let waiting: Vec<_> =
            [Running, Idle, Interrupted, Failed, Paused, Done].into_iter().filter(|state| state.needs_user()).collect();
        assert_eq!(waiting, [Interrupted, Failed]);
        // A thread has no review state: a review is its own thing.
        assert!(serde_json::from_str::<ThreadState>("\"needs_review\"").is_err());
    }

    #[test]
    fn a_saved_pause_holds_only_while_the_agents_limit_does() {
        let paused = ThreadMeta {
            state: ThreadState::Paused,
            paused: Some(Pause::limit(100, Some(1_000), true)),
            ..meta("p", 100)
        };
        // No read of the agent's usage since: until its reset time.
        assert_eq!(paused.state_now(None, 500), ThreadState::Paused);
        assert_eq!(paused.state_now(None, 1_000), ThreadState::Idle);
        // Its usage says the limit is gone early, as after a reset the user applied: not paused.
        assert_eq!(paused.state_now(Some(false), 500), ThreadState::Idle);
        assert_eq!(paused.state_now(Some(true), 2_000), ThreadState::Paused);
        // A pause with no reset time holds until the usage says otherwise.
        let open = ThreadMeta { paused: Some(Pause::limit(100, None, true)), ..paused.clone() };
        assert_eq!(open.state_now(None, 9_999), ThreadState::Paused);
        assert_eq!(open.state_now(Some(false), 9_999), ThreadState::Idle);
        // Other states are as saved.
        let running = ThreadMeta { state: ThreadState::Running, ..paused };
        assert_eq!(running.state_now(Some(true), 500), ThreadState::Running);
    }

    #[test]
    fn someones_pause_holds_until_resumed_or_its_time_whatever_the_usage() {
        let by = PausedBy { name: "Hubie".into(), reason: Some("pausing all work".into()) };
        let pause = Pause { since: 100, until: None, interrupted: true, by: Some(by) };
        assert_eq!(pause.label(), "Paused by Hubie: pausing all work");
        let paused = ThreadMeta { state: ThreadState::Paused, paused: Some(pause.clone()), ..meta("p", 100) };
        assert_eq!(paused.state_now(Some(false), 9_999), ThreadState::Paused);
        assert_eq!(paused.state_now(None, 9_999), ThreadState::Paused);
        let timed = ThreadMeta { paused: Some(Pause { until: Some(1_000), ..pause.clone() }), ..paused };
        assert_eq!(timed.state_now(Some(true), 999), ThreadState::Paused);
        assert_eq!(timed.state_now(Some(true), 1_000), ThreadState::Idle);
        // On a ticket's wait for an agent, its time ends only that pause: the wait goes on.
        // Saved, and read back by older records' rules: a usage pause has no `by`.
        let saved: Pause = serde_json::from_str(r#"{"since":5,"interrupted":false}"#).unwrap();
        assert!(saved.is_limit());
        assert_eq!(saved.label(), "Paused: usage limit");
    }

    #[test]
    fn worktree_names_are_short_safe_and_distinct() {
        let id = "18d3f2a9b1c-1f-0";
        assert_eq!(worktree_name(id, "Fix the login page's error (again)!"), "fix-the-login-page-s-error-again-2a9b1c");
        assert_eq!(worktree_name(id, "日本 ✨"), "thread-2a9b1c");
        let long = worktree_name(id, "Refactor the whole settings storage layer into versioned files");
        assert_eq!(long, "refactor-the-whole-settings-2a9b1c");
    }

    fn meta(id: &str, updated: i64) -> ThreadMeta {
        ThreadMeta {
            id: id.into(),
            agent: AgentKind::Claude,
            title: id.into(),
            title_source: TitleSource::default(),
            created: 0,
            updated,
            finished_at: None,
            session_id: None,
            model: None,
            effort: None,
            workspace: None,
            session_folder: None,
            branch: None,
            state: ThreadState::Idle,
            plan: Vec::new(),
            checkpoint: None,
            resume_on_start: false,
            paused: None,
            participants: Participants::default(),
            first_start: None,
        }
    }

    #[test]
    fn a_first_start_is_kept_and_a_thread_saved_without_one_has_none() {
        let mut thread = meta("t", 1);
        thread.first_start = Some(FirstStart { worktree: false });
        let back: ThreadMeta = serde_json::from_str(&serde_json::to_string(&thread).unwrap()).unwrap();
        assert_eq!(back, thread);
        let plain = serde_json::to_string(&meta("t", 1)).unwrap();
        assert!(!plain.contains("first_start"));
        assert_eq!(serde_json::from_str::<ThreadMeta>(&plain).unwrap().first_start, None);
    }

    #[test]
    fn opens_the_last_repo_and_keeps_one_open() {
        let (a, b, c) = (PathBuf::from("/a"), PathBuf::from("/b"), PathBuf::from("/c"));
        let mut workspace = Workspace::new(vec![a.clone(), b.clone()], Some(b.clone()));
        assert_eq!(workspace.active(), Some(b.as_path()));
        assert_eq!(Workspace::new(vec![a.clone()], Some(c.clone())).active(), Some(a.as_path()));

        assert!(workspace.add_repo(c.clone()));
        assert!(!workspace.add_repo(c.clone()));
        assert_eq!(workspace.active(), Some(c.as_path()));
        workspace.select(&a);
        assert_eq!(workspace.active(), Some(a.as_path()));
        workspace.select(Path::new("/elsewhere"));
        assert_eq!(workspace.active(), Some(a.as_path()));

        workspace.remove_repo(&a);
        assert_eq!(workspace.repos(), [b.clone(), c.clone()]);
        assert_eq!(workspace.active(), Some(b.as_path()));
        workspace.remove_repo(&c);
        workspace.remove_repo(&b);
        assert_eq!(workspace.active(), None);
    }

    #[test]
    fn chats_with_no_repo_have_a_place_of_their_own() {
        let (a, no_repo) = (PathBuf::from("/a"), crate::settings::no_repo_dir());
        let mut workspace = Workspace::new(vec![a.clone()], Some(no_repo.clone()));
        // Open last, no repo's chats open again; they aren't a repo.
        assert_eq!(workspace.active(), Some(no_repo.as_path()));
        assert_eq!(workspace.repos(), std::slice::from_ref(&a));
        assert!(workspace.has_chats(&no_repo) && workspace.has_chats(&a));
        assert!(!workspace.has_chats(Path::new("/elsewhere")));
        assert_eq!(workspace.chat_repos().collect::<Vec<_>>(), [a.as_path(), no_repo.as_path()]);
        workspace.select(&a);
        workspace.select(&no_repo);
        assert_eq!(workspace.active(), Some(no_repo.as_path()));
        // A chat with no repo is stored like any other, under no repo's key.
        let stored = crate::thread_data::StoredThread { repo_key: repo_key(&no_repo), meta: meta("loose", 1) };
        workspace.set_all(vec![stored]);
        assert_eq!(workspace.threads(&no_repo).len(), 1);
        assert_eq!(workspace.threads(&a), []);
        assert!(crate::settings::is_no_repo(&no_repo) && !crate::settings::is_no_repo(&a));
        assert_eq!(crate::settings::no_repo_folder("loose"), no_repo.join("loose"));
    }

    #[test]
    fn lists_threads_most_recent_first() {
        let repo = PathBuf::from("/a");
        let mut workspace = Workspace::new(vec![repo.clone()], None);
        let key = repo_key(&repo);
        let stored = |meta| crate::thread_data::StoredThread { repo_key: key.clone(), meta };
        workspace.set_all(vec![stored(meta("old", 1)), stored(meta("new", 5))]);
        workspace.save_thread(&repo, meta("newest", 9));
        workspace.save_thread(&repo, ThreadMeta { title: "renamed".into(), ..meta("old", 10) });
        let ids: Vec<_> = workspace.threads(&repo).iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["old", "newest", "new"]);
        assert_eq!(workspace.thread(&repo, "old").unwrap().title, "renamed");
        assert_eq!(workspace.threads(Path::new("/b")), []);
    }

    #[test]
    fn titles_and_times_are_short() {
        assert_eq!(title_from("\n  Fix the login bug  \nmore detail"), "Fix the login bug");
        let long = "Refactor the review panel so that comments are grouped by file and sorted by line";
        let title = title_from(long);
        assert!(title.ends_with('…') && title.chars().count() <= 61, "{title}");
        assert_eq!(title, "Refactor the review panel so that comments are grouped by…");
        assert_eq!(title_from(""), "");

        assert_eq!(relative_time(100, 100), "now");
        assert_eq!(relative_time(100, 200), "now");
        assert_eq!(relative_time(400, 100), "5m");
        assert_eq!(relative_time(3 * 3_600 + 5, 0), "3h");
        assert_eq!(relative_time(2 * 86_400, 0), "2d");
        assert_eq!(relative_time(21 * 86_400, 0), "3w");
        assert_eq!(relative_time(800 * 86_400, 0), "2y");
        assert_ne!(new_thread_id(1), new_thread_id(1));
    }
}
