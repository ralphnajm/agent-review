//! A bot's automations: what makes it act without being asked, and what
//! it does then. Kept in the app's data (`automation` entities, by bot, and
//! each bot's runs as a sequence), changed through [`AutomationAction`]s, run
//! by the app's scheduler while it runs.
//!
//! Before the data layer they were files in the bot's folder, imported once
//! (see [`crate::bots::import`]):
//!
//! ```text
//! bots/<id>/
//!   automations.json   { version, next, items: [Automation] }
//!   runs.jsonl         { version }, then one run a line
//! ```
//!
//! A trigger is written the same way by the bot (through its tools) and by
//! the user (in the bot's panel), as one short line:
//! `every 30m`, `every 2h`, `cron 0 9 * * 1-5`, `at 2026-12-02 09:00`,
//! `on worker finished`, `on task done`, `on review answered`,
//! `on files changed <repo folder> <glob>`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use std::sync::{Arc, Mutex, PoisonError};

use ar_data::{Actor as ActorKind, Entity, Hub, Reader, Refused, SeqItem, Tx};

use crate::bots::invalid;
use crate::durable;
use crate::processes::{self, Process, ScriptRun, StartSpec};
use crate::thread_data::ImportError;

const VERSION: u64 = 1;
/// The variable that tells a script which run it is (`ar_tools::keys::RUN_VARIABLE`).
pub const RUN_VARIABLE: &str = "AGENT_HUB_RUN";
/// An event-triggered automation runs at most this often, in seconds, so
/// automations can't set each other off in a loop.
pub const EVENT_PAUSE: i64 = 60;
/// A run this many seconds past its time is late: the scheduler looks every
/// 20 seconds while the app is open, so it came due while the app was closed.
pub const LATE_AFTER: i64 = 120;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Automation {
    /// `a1`, `a2`… within its bot.
    pub id: String,
    pub name: String,
    pub trigger: Trigger,
    pub action: Action,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Stops after this many runs, for a loop.
    #[serde(default)]
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub runs: u32,
    #[serde(default)]
    pub last_run: Option<i64>,
    pub created: i64,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Trigger {
    /// Minute, hour, day of the month, month, day of the week, in the
    /// user's time zone.
    Cron {
        expr: String,
    },
    /// Once, at this time (Unix seconds).
    Once {
        at: i64,
    },
    Every {
        minutes: u32,
    },
    On {
        event: AppEvent,
    },
}

/// Something that happens in the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEvent {
    /// A thread working on one of the bot's tasks ended its turn.
    WorkerFinished,
    /// One of the bot's tasks moved to this status (as the task tools name it).
    TaskStatus { status: String },
    /// A review the bot asked for was answered.
    ReviewAnswered,
    /// Files changed in `repo`, matching `pattern` (a glob; `*` and `**`).
    FilesChanged {
        #[serde(alias = "project")]
        repo: PathBuf,
        pattern: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// A message to the bot.
    Message { text: String },
    /// A task to make, for the bot to plan and hand out.
    CreateTask {
        title: String,
        #[serde(default)]
        purpose: String,
        #[serde(default, alias = "project")]
        repo: Option<PathBuf>,
    },
    /// A script from the bot's home to run, as a process of the bot:
    /// `script` is a path within its `scripts/` folder (see [`script_path`]).
    RunScript {
        script: String,
        #[serde(default)]
        args: Vec<String>,
        /// Stopped, and failed, after this many minutes ([`DEFAULT_TIMEOUT`] when left out).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_minutes: Option<u32>,
    },
}

/// How long a script runs by default, and at most, in minutes.
pub const DEFAULT_TIMEOUT: u32 = 10;
pub const MOST_TIMEOUT: u32 = 60;

/// The path of a script within a bot's `scripts/` folder, from what the
/// bot or user wrote (`check.sh`, or `scripts/check.sh`): never absolute,
/// never up out of the folder.
///
/// # Errors
/// What's wrong with `raw`.
pub fn script_path(raw: &str) -> Result<String, String> {
    use std::path::Component;

    let raw = raw.trim();
    let path = raw.strip_prefix("scripts/").unwrap_or(raw);
    if path.is_empty() || path.ends_with('/') {
        return Err("Name the script, a path within scripts/ such as check.sh".into());
    }
    if path.chars().any(char::is_control) {
        return Err("A script's path can't hold control characters".into());
    }
    if Path::new(path).components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err(format!("'{raw}' must stay within scripts/: no absolute paths, no .. and no ."));
    }
    Ok(path.to_owned())
}

/// Finds the file `name` (see [`script_path`]) of the bot whose home is `home`, to run: it must be
/// an executable file really within `home/scripts` (a link out of it is refused).
///
/// # Errors
/// Why it can't run, in words for the bot.
pub fn resolve_script(home: &Path, name: &str) -> Result<PathBuf, String> {
    let scripts = home.join("scripts").canonicalize().map_err(|_| "The bot has no scripts/ folder".to_owned())?;
    let file = scripts.join(name).canonicalize().map_err(|_| format!("There's no script scripts/{name}"))?;
    if !file.starts_with(&scripts) {
        return Err(format!("scripts/{name} leads out of scripts/"));
    }
    let meta = std::fs::metadata(&file).map_err(|err| format!("Can't read scripts/{name}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("scripts/{name} isn't a file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!("scripts/{name} isn't executable: chmod +x it"));
        }
    }
    Ok(file)
}

/// Whether `action` can be saved: a script has a path within scripts/ and a timeout of 1 to 60 minutes.
///
/// # Errors
/// What's wrong with it.
pub fn check_action(action: &Action) -> Result<(), String> {
    if let Action::RunScript { script, timeout_minutes, .. } = action {
        script_path(script)?;
        if let Some(minutes) = timeout_minutes
            && !(1..=MOST_TIMEOUT).contains(minutes)
        {
            return Err(format!("A script's timeout is 1 to {MOST_TIMEOUT} minutes"));
        }
    }
    Ok(())
}

impl Action {
    /// What a script is called, `scripts/<name>`; none for any other action.
    pub fn script_label(&self) -> Option<String> {
        let Self::RunScript { script, .. } = self else { return None };
        Some(format!("scripts/{}", script_path(script).unwrap_or_else(|_| script.clone())))
    }
}

/// `text` as one word of a shell command line.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// One run of an automation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub at: i64,
    pub automation: String,
    /// What happened, in a few words.
    pub outcome: String,
    /// The process a script ran as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// A script run that hasn't ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// The last lines a script wrote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<String>,
    /// What the bot is still to be told of a script that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    version: u64,
    #[serde(default)]
    next: u32,
    #[serde(default)]
    items: Vec<Automation>,
}

impl SeqItem for Run {
    const KIND: &'static str = "automation_run";
}

/// An automation, with the bot it's of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAutomation {
    pub bot: String,
    #[serde(flatten)]
    pub automation: Automation,
}

impl Entity for StoredAutomation {
    const KIND: &'static str = "automation";
    fn id(&self) -> String {
        format!("{}/{}", self.bot, self.automation.id)
    }
}

/// The number a bot's next automation gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationCounter {
    pub bot: String,
    pub next: u32,
}

impl Entity for AutomationCounter {
    const KIND: &'static str = "automation_counter";
    fn id(&self) -> String {
        self.bot.clone()
    }
}

/// The kinds the automations' views follow.
pub const KINDS: &[&str] = &[StoredAutomation::KIND, <Run as SeqItem>::KIND];

/// Every bot's automations.
pub fn all(read: &Reader<'_>) -> Result<Vec<StoredAutomation>, ar_data::Error> {
    read.all::<StoredAutomation>()
}

/// How many of a bot's latest runs [`recent_runs`] looks through.
const RECENT_RUNS: usize = 200;

/// The newest runs of every automation, newest first and at most `per` each,
/// keyed as their [`StoredAutomation`] (`<bot>/<id>`): from each bot's
/// latest runs, so an automation that hasn't run in a long while may have none.
pub fn recent_runs(read: &Reader<'_>, per: usize) -> Result<HashMap<String, Vec<Run>>, ar_data::Error> {
    let bots: BTreeSet<String> = all(read)?.into_iter().map(|stored| stored.bot).collect();
    let mut recent: HashMap<String, Vec<Run>> = HashMap::new();
    for bot in bots {
        let len = read.seq_len::<Run>(&bot)?;
        for (_, run) in read.seq_range::<Run>(&bot, len.saturating_sub(RECENT_RUNS)..len)?.into_iter().rev() {
            let runs = recent.entry(format!("{bot}/{}", run.automation)).or_default();
            if runs.len() < per {
                runs.push(run);
            }
        }
    }
    Ok(recent)
}

/// The automations of bot `bot`, by id.
pub fn of(read: &Reader<'_>, bot: &str) -> Result<Vec<Automation>, ar_data::Error> {
    let mut automations: Vec<Automation> = read
        .filter::<StoredAutomation>("json_extract(body, '$.bot') = ?2", &[&bot])?
        .into_iter()
        .map(|stored| stored.automation)
        .collect();
    automations.sort_by_key(|automation| (automation.id.len(), automation.id.clone()));
    Ok(automations)
}

/// The changes to automations: by the user, the app's scheduler, or the bot
/// itself (through its tools), for its own.
#[derive(Debug)]
pub enum AutomationAction {
    /// A new automation of `bot`; it gets the bot's next id.
    Add {
        bot: String,
        name: String,
        trigger: Trigger,
        action: Action,
        max_runs: Option<u32>,
        /// When it's made (Unix seconds): its schedule counts from it.
        created: i64,
        made: Mutex<Option<Automation>>,
    },
    /// An automation as it is now (its name, trigger, action, whether it's on).
    Save {
        bot: String,
        automation: Automation,
    },
    Remove {
        bot: String,
        id: String,
    },
    /// It ran at `at`, with what happened.
    RecordRun {
        bot: String,
        id: String,
        at: i64,
        outcome: String,
    },
    /// A script automation runs at `at`: counted, and its script started as
    /// a process of the bot's thread `thread`, in the bot's home `home`.
    RunScript {
        bot: String,
        id: String,
        at: i64,
        thread: String,
        home: PathBuf,
    },
    /// The bot was told of the failure of the script run `process` was.
    Noticed {
        bot: String,
        process: String,
    },
}

impl AutomationAction {
    pub fn add(bot: &str, name: &str, trigger: Trigger, action: Action, max_runs: Option<u32>, created: i64) -> Self {
        let name = name.trim().to_owned();
        Self::Add { bot: bot.to_owned(), name, trigger, action, max_runs, created, made: Mutex::new(None) }
    }

    /// The automation [`Self::Add`] made, once applied.
    pub fn made(&self) -> Option<Automation> {
        match self {
            Self::Add { made, .. } => made.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            _ => None,
        }
    }

    fn bot(&self) -> &str {
        match self {
            Self::Add { bot, .. }
            | Self::Save { bot, .. }
            | Self::Remove { bot, .. }
            | Self::RecordRun { bot, .. }
            | Self::RunScript { bot, .. }
            | Self::Noticed { bot, .. } => bot,
        }
    }
}

impl ar_data::Action for AutomationAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Add { .. } => "automation.add",
            Self::Save { .. } => "automation.save",
            Self::Remove { .. } => "automation.remove",
            Self::RecordRun { .. } => "automation.record_run",
            Self::RunScript { .. } => "automation.run_script",
            Self::Noticed { .. } => "automation.noticed",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let bot = self.bot();
        let allowed = match tx.actor() {
            ActorKind::Operator | ActorKind::App => true,
            ActorKind::Bot { id } => id == bot,
            _ => false,
        };
        if !allowed {
            return Err(Refused::NotAllowed("A bot changes only its own automations".into()));
        }
        let get = |tx: &Tx<'_>, id: &str| tx.read().get::<StoredAutomation>(&format!("{bot}/{id}")).map_err(invalid);
        match self {
            Self::Add { name, trigger, action, max_runs, created, made, .. } => {
                check_action(action).map_err(Refused::Invalid)?;
                let next = tx.read().get::<AutomationCounter>(bot).map_err(invalid)?.map_or(0, |c| c.next) + 1;
                tx.put(&AutomationCounter { bot: bot.to_owned(), next });
                let automation = Automation {
                    id: format!("a{next}"),
                    name: name.clone(),
                    trigger: trigger.clone(),
                    action: action.clone(),
                    enabled: true,
                    max_runs: *max_runs,
                    runs: 0,
                    last_run: None,
                    created: *created,
                };
                tx.put(&StoredAutomation { bot: bot.to_owned(), automation: automation.clone() });
                *made.lock().unwrap_or_else(PoisonError::into_inner) = Some(automation);
            }
            Self::Save { automation, .. } => {
                check_action(&automation.action).map_err(Refused::Invalid)?;
                let known = get(tx, &automation.id)?.ok_or_else(|| not_found(&automation.id))?;
                // Its runs are the scheduler's to count.
                let automation = Automation {
                    runs: known.automation.runs,
                    last_run: known.automation.last_run,
                    ..automation.clone()
                };
                if automation != known.automation {
                    tx.put(&StoredAutomation { bot: bot.to_owned(), automation });
                }
            }
            Self::Remove { id, .. } => {
                get(tx, id)?.ok_or_else(|| not_found(id))?;
                tx.delete::<StoredAutomation>(&format!("{bot}/{id}"));
            }
            Self::RecordRun { id, at, outcome, .. } => {
                let mut stored = get(tx, id)?.ok_or_else(|| not_found(id))?;
                stored.automation.runs += 1;
                stored.automation.last_run = Some(*at);
                tx.put(&stored);
                let index = tx.read().seq_len::<Run>(bot).map_err(invalid)?;
                let run = Run { at: *at, automation: id.clone(), outcome: outcome.clone(), ..Run::default() };
                tx.put_at(bot, index, &run);
            }
            Self::RunScript { id, at, thread, home, .. } => {
                if !matches!(tx.actor(), ActorKind::Operator | ActorKind::App) {
                    return Err(Refused::NotAllowed("Only the app runs a bot's scripts".into()));
                }
                let mut stored = get(tx, id)?.ok_or_else(|| not_found(id))?;
                let Action::RunScript { script, args, timeout_minutes } = stored.automation.action.clone() else {
                    return Err(Refused::Invalid(format!("Automation {id} doesn't run a script")));
                };
                check_action(&stored.automation.action).map_err(Refused::Invalid)?;
                let name = script_path(&script).map_err(Refused::Invalid)?;
                let label = format!("scripts/{name}");
                let command = std::iter::once(label.as_str())
                    .chain(args.iter().map(String::as_str))
                    .map(quote)
                    .collect::<Vec<_>>()
                    .join(" ");
                let spec = StartSpec {
                    thread: thread.clone(),
                    command,
                    folder: home.clone(),
                    name: Some(label.clone()),
                    // The key and the rest of what a script has are added as it starts, never stored.
                    env: vec![(RUN_VARIABLE.to_owned(), label)],
                    by: format!("bot:{bot}"),
                    script: Some(ScriptRun {
                        bot: bot.to_owned(),
                        automation: id.clone(),
                        script: name,
                        timeout_minutes: timeout_minutes.unwrap_or(DEFAULT_TIMEOUT),
                    }),
                };
                let process = processes::start_in(tx, spec)?;
                stored.automation.runs += 1;
                stored.automation.last_run = Some(*at);
                tx.put(&stored);
                append_script_run(tx, bot, id, *at, &process.id)?;
            }
            Self::Noticed { process, .. } => {
                let len = tx.read().seq_len::<Run>(bot).map_err(invalid)?;
                for (index, mut run) in
                    tx.read().seq_range::<Run>(bot, len.saturating_sub(RECENT_RUNS)..len).map_err(invalid)?
                {
                    if run.process.as_deref() == Some(process.as_str()) && run.notice.is_some() {
                        run.notice = None;
                        tx.put_at(bot, index, &run);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Notes in the bot's runs that a script run as `process` started.
fn append_script_run(tx: &mut Tx<'_>, bot: &str, id: &str, at: i64, process: &str) -> Result<(), Refused> {
    let index = tx.read().seq_len::<Run>(bot).map_err(invalid)?;
    let run = Run {
        at,
        automation: id.to_owned(),
        outcome: "Running".into(),
        process: Some(process.to_owned()),
        running: true,
        ..Run::default()
    };
    tx.put_at(bot, index, &run);
    Ok(())
}

/// A script process started again: another run of its automation.
pub(crate) fn script_restarted(tx: &mut Tx<'_>, process: &Process) -> Result<(), Refused> {
    let Some(script) = &process.script else { return Ok(()) };
    let key = format!("{}/{}", script.bot, script.automation);
    if let Some(mut stored) = tx.read().get::<StoredAutomation>(&key).map_err(invalid)? {
        stored.automation.runs += 1;
        stored.automation.last_run = Some(process.started);
        tx.put(&stored);
    }
    append_script_run(tx, &script.bot, &script.automation, process.started, &process.id)
}

/// How many lines of a script's output a run keeps, and how long each may be.
const OUTPUT_LINES: usize = 5;
const LINE_CHARS: usize = 200;

/// A script process ended (or couldn't start): its run gets how it went, the last
/// lines it wrote (`tail`), and for a failure the notice the bot is still to be told.
pub(crate) fn script_ended(tx: &mut Tx<'_>, process: &Process, tail: &[String]) -> Result<(), Refused> {
    let Some(script) = &process.script else { return Ok(()) };
    let bot = script.bot.as_str();
    let len = tx.read().seq_len::<Run>(bot).map_err(invalid)?;
    let recent = tx.read().seq_range::<Run>(bot, len.saturating_sub(RECENT_RUNS)..len).map_err(invalid)?;
    for (index, mut run) in recent.into_iter().rev() {
        if run.process.as_deref() != Some(process.id.as_str()) || !run.running {
            continue;
        }
        let (outcome, failed) = script_outcome(process);
        let lines: Vec<String> = tail
            .iter()
            .map(|line| line.trim_end().chars().take(LINE_CHARS).collect::<String>())
            .filter(|line| !line.trim().is_empty())
            .collect();
        let skip = lines.len().saturating_sub(OUTPUT_LINES);
        run.output = lines[skip..].to_vec();
        run.running = false;
        run.notice = failed.then(|| failure_notice(&format!("scripts/{}", script.script), &outcome, &run.output));
        run.outcome = outcome;
        tx.put_at(bot, index, &run);
        return Ok(());
    }
    Ok(())
}

/// How a script's process went, in a few words, and whether that's a failure.
fn script_outcome(process: &Process) -> (String, bool) {
    if process.status == processes::Status::Failed {
        let error = process.error.as_deref().unwrap_or("it didn't start");
        return (format!("Failed: couldn't start: {error}"), true);
    }
    match (&process.stopped, process.exit_code, &process.signal) {
        (Some(processes::Stopped::TimedOut { minutes }), ..) => (format!("Failed: timed out after {minutes}m"), true),
        (Some(processes::Stopped::AppQuit), ..) => ("Stopped when Agent Hub quit".into(), false),
        (Some(processes::Stopped::BotPaused), ..) => ("Stopped when its bot was paused".into(), false),
        (Some(processes::Stopped::BotDeleted), ..) => ("Stopped when its bot was deleted".into(), false),
        (Some(_), ..) => ("Stopped".into(), false),
        (None, Some(0), _) => ("Exit 0".into(), false),
        (None, Some(code), _) => (format!("Failed: exit {code}"), true),
        (None, None, signal) => {
            (format!("Failed: ended by {}", signal.as_deref().unwrap_or("a signal").to_lowercase()), true)
        }
    }
}

/// What the bot is told of a failed script: `scripts/x.sh failed: <last lines>`, and why when the lines don't say.
fn failure_notice(label: &str, outcome: &str, output: &[String]) -> String {
    let reason = outcome.strip_prefix("Failed: ").unwrap_or(outcome);
    let lines = output.join("\n");
    if lines.is_empty() {
        format!("{label} failed: {reason}")
    } else if reason.starts_with("timed out") || reason.starts_with("couldn't start") {
        format!("{label} failed: {reason}\n{lines}")
    } else {
        format!("{label} failed: {lines}")
    }
}

/// The failure notices the bots haven't been told yet: bot, process, what to say.
///
/// # Errors
/// When the runs can't be read.
pub fn pending_notices(read: &Reader<'_>) -> Result<Vec<(String, String, String)>, ar_data::Error> {
    let bots: BTreeSet<String> = all(read)?.into_iter().map(|stored| stored.bot).collect();
    let mut found = Vec::new();
    for bot in bots {
        let len = read.seq_len::<Run>(&bot)?;
        for (_, run) in read.seq_range::<Run>(&bot, len.saturating_sub(RECENT_RUNS)..len)? {
            if let (Some(process), Some(notice)) = (run.process, run.notice) {
                found.push((bot.clone(), process, notice));
            }
        }
    }
    Ok(found)
}

fn not_found(id: &str) -> Refused {
    Refused::NotFound(format!("There's no automation {id}"))
}

/// Turns every automation of `bot` off, in an action's transaction (such as
/// a bot brought back from the trash).
pub(crate) fn pause_all(tx: &mut Tx<'_>, bot: &str) -> Result<(), Refused> {
    for automation in of(&tx.read(), bot).map_err(invalid)? {
        if automation.enabled {
            tx.put(&StoredAutomation { bot: bot.to_owned(), automation: Automation { enabled: false, ..automation } });
        }
    }
    Ok(())
}

/// Forgets every automation of `bot`, its runs and its counter, in an action's transaction.
pub(crate) fn forget(tx: &mut Tx<'_>, bot: &str) -> Result<(), Refused> {
    for automation in of(&tx.read(), bot).map_err(invalid)? {
        tx.delete::<StoredAutomation>(&format!("{bot}/{}", automation.id));
    }
    tx.delete::<AutomationCounter>(bot);
    tx.truncate::<Run>(bot, 0);
    Ok(())
}

/// What a bot's folder kept of its automations before the data layer.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyAutomations {
    pub items: Vec<Automation>,
    pub next: u32,
    pub runs: Vec<Run>,
}

/// Reads the automations and runs kept in the bot folder `home`, without
/// changing them; refused when a file is from a newer version.
pub fn read_legacy(home: &Path) -> Result<LegacyAutomations, ImportError> {
    let mut legacy = LegacyAutomations::default();
    let file = home.join("automations.json");
    match std::fs::read(&file) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(value) => {
                let found = durable::version_of(&value);
                if durable::keep_if_newer(&file, found, VERSION) {
                    return Err(ImportError::Newer { path: file, found, supported: VERSION });
                }
                let read: File = serde_json::from_value(value).unwrap_or_default();
                legacy.items = read.items;
                legacy.next = read.next;
            }
            Err(err) => tracing::warn!("Skipped the unreadable {}: {err}", file.display()),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let runs = home.join("runs.jsonl");
    if let Ok(text) = std::fs::read_to_string(&runs) {
        for (number, line) in text.lines().enumerate() {
            if number == 0
                && let Ok(header) = serde_json::from_str::<RunsHeader>(line)
            {
                if durable::keep_if_newer(&runs, header.version, VERSION) {
                    return Err(ImportError::Newer { path: runs, found: header.version, supported: VERSION });
                }
                continue;
            }
            if let Ok(run) = serde_json::from_str::<Run>(line) {
                legacy.runs.push(run);
            }
        }
    }
    Ok(legacy)
}

/// Puts a bot's automations from its folder in the data, in an import's transaction.
pub(crate) fn import(tx: &mut Tx<'_>, bot: &str, legacy: &LegacyAutomations) {
    for automation in &legacy.items {
        tx.put(&StoredAutomation { bot: bot.to_owned(), automation: automation.clone() });
    }
    let highest = legacy.items.iter().filter_map(|a| a.id.strip_prefix('a')?.parse::<u32>().ok()).max().unwrap_or(0);
    tx.put(&AutomationCounter { bot: bot.to_owned(), next: legacy.next.max(highest) });
    for (index, run) in legacy.runs.iter().enumerate() {
        tx.put_at(bot, index, run);
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RunsHeader {
    version: u64,
}

impl Automation {
    /// When it runs next, after `after`, if it runs on time at all.
    pub fn next_run(&self, after: i64, zone: &TimeZone) -> Option<i64> {
        if !self.enabled || self.max_runs.is_some_and(|max| self.runs >= max) {
            return None;
        }
        match &self.trigger {
            Trigger::Once { at } => (self.runs == 0).then_some(*at),
            Trigger::Every { minutes } => {
                let every = i64::from((*minutes).max(1)) * 60;
                Some(self.last_run.map_or(self.created + every, |last| last + every).max(after))
            }
            Trigger::Cron { expr } => Cron::parse(expr).ok()?.next_after(after, zone),
            Trigger::On { .. } => None,
        }
    }

    /// Whether it's time to run at `now`.
    pub fn due(&self, now: i64, zone: &TimeZone) -> bool {
        self.scheduled_for(now, zone).is_some()
    }

    /// When the run due at `now` was set for, if one is due.
    pub fn scheduled_for(&self, now: i64, zone: &TimeZone) -> Option<i64> {
        // Not twice in the same minute.
        let since = self.last_run.map_or(self.created - 60, |last| last.max(self.created - 60));
        self.next_run(since, zone).filter(|next| *next <= now && now - since >= 60)
    }

    /// When the run due at `now` was set for, if it's late: its time came
    /// while the app was closed (or the computer slept), not since the
    /// scheduler last looked.
    pub fn late(&self, now: i64, zone: &TimeZone) -> Option<i64> {
        self.scheduled_for(now, zone).filter(|at| now - at >= LATE_AFTER)
    }

    /// Whether it has no runs left: a one-off that ran, or a loop that ran its count.
    pub fn finished(&self) -> bool {
        self.max_runs.is_some_and(|max| self.runs >= max)
            || (matches!(self.trigger, Trigger::Once { .. }) && self.runs > 0)
    }

    /// How many runs a loop has left, when it has a count.
    pub fn runs_left(&self) -> Option<u32> {
        if matches!(self.trigger, Trigger::Once { .. }) {
            return None;
        }
        self.max_runs.map(|max| max.saturating_sub(self.runs))
    }

    /// What a run at `ran` tells the bot: `Automation a1 (name)` followed by
    /// `what` (`: <message>`, or the task it made), and when it's `late`,
    /// the time it was set for.
    pub fn run_message(&self, what: &str, late: Option<i64>, ran: i64, zone: &TimeZone) -> String {
        let late = late.map_or_else(String::new, |at| format!("\n\n{}.", late_note(at, ran, zone)));
        format!("Automation {} ({}){what}{late}", self.id, self.name)
    }

    /// Whether `event` sets it off at `now`.
    pub fn fires_on(&self, event: &AppEvent, now: i64) -> bool {
        let Trigger::On { event: wanted } = &self.trigger else { return false };
        if !self.enabled || self.max_runs.is_some_and(|max| self.runs >= max) {
            return false;
        }
        if self.last_run.is_some_and(|last| now - last < EVENT_PAUSE) {
            return false;
        }
        match (wanted, event) {
            (AppEvent::FilesChanged { repo, pattern }, AppEvent::FilesChanged { repo: changed, pattern: path }) => {
                repo == changed && glob_matches(pattern, path)
            }
            (wanted, event) => wanted == event,
        }
    }
}

/// A bot's automations, in the app's data.
#[derive(Debug, Clone)]
pub struct AutomationStore {
    hub: Arc<Hub>,
    bot: String,
}

impl AutomationStore {
    /// The automations of the bot `bot`.
    pub fn new(hub: Arc<Hub>, bot: &str) -> Self {
        Self { hub, bot: bot.to_owned() }
    }

    fn apply(&self, action: &AutomationAction) -> std::io::Result<()> {
        self.hub.apply(&ActorKind::App, action).map(drop).map_err(std::io::Error::other)
    }

    pub fn list(&self) -> Vec<Automation> {
        self.hub.read(|read| of(read, &self.bot)).unwrap_or_else(|err| {
            tracing::error!("Could not read the automations of {}: {err}", self.bot);
            Vec::new()
        })
    }

    pub fn get(&self, id: &str) -> Option<Automation> {
        self.list().into_iter().find(|automation| automation.id == id)
    }

    /// Adds an automation; returns it, with its id.
    pub fn add(
        &self,
        name: &str,
        trigger: Trigger,
        action: Action,
        max_runs: Option<u32>,
        now: i64,
    ) -> std::io::Result<Automation> {
        let add = AutomationAction::add(&self.bot, name, trigger, action, max_runs, now);
        self.apply(&add)?;
        add.made().ok_or_else(|| std::io::Error::other("The automation wasn't made"))
    }

    /// Changes automation `id`; false when there's none.
    pub fn update(&self, id: &str, change: impl FnOnce(&mut Automation)) -> std::io::Result<bool> {
        let Some(mut automation) = self.get(id) else { return Ok(false) };
        change(&mut automation);
        self.apply(&AutomationAction::Save { bot: self.bot.clone(), automation })?;
        Ok(true)
    }

    pub fn remove(&self, id: &str) -> std::io::Result<bool> {
        if self.get(id).is_none() {
            return Ok(false);
        }
        self.apply(&AutomationAction::Remove { bot: self.bot.clone(), id: id.to_owned() })?;
        Ok(true)
    }

    /// Notes that automation `id` ran at `at`, with what happened.
    pub fn record_run(&self, id: &str, at: i64, outcome: &str) -> std::io::Result<()> {
        let action =
            AutomationAction::RecordRun { bot: self.bot.clone(), id: id.to_owned(), at, outcome: outcome.to_owned() };
        self.apply(&action)
    }

    /// The last `limit` runs, newest first.
    pub fn runs(&self, limit: usize) -> Vec<Run> {
        self.hub
            .read(|read| {
                let len = read.seq_len::<Run>(&self.bot)?;
                read.seq_range::<Run>(&self.bot, len.saturating_sub(limit)..len)
            })
            .map_or_default(|runs| runs.into_iter().rev().map(|(_, run)| run).collect())
    }
}

/// Reads a trigger as it's written: `every 30m`, `cron 0 9 * * 1-5`,
/// `at 2026-12-02 09:00` (in `zone`), `on task done`, and so on.
pub fn parse_trigger(spec: &str, zone: &TimeZone) -> Result<Trigger, String> {
    let spec = spec.trim();
    let (word, rest) = spec.split_once(char::is_whitespace).map_or((spec, ""), |(word, rest)| (word, rest.trim()));
    match word {
        "every" => {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let unit = rest[digits.len()..].trim();
            let count: u32 =
                digits.parse().map_err(|_| format!("'{spec}': every needs a number, such as every 30m"))?;
            let minutes = match unit {
                "m" | "min" | "minute" | "minutes" => count,
                "h" | "hour" | "hours" => count * 60,
                "d" | "day" | "days" => count * 60 * 24,
                _ => return Err(format!("'{spec}': say minutes, hours or days, such as every 2h")),
            };
            if minutes == 0 {
                return Err("Every needs at least a minute".into());
            }
            Ok(Trigger::Every { minutes })
        }
        "cron" => {
            Cron::parse(rest)?;
            Ok(Trigger::Cron { expr: rest.to_owned() })
        }
        "at" => {
            let civil: DateTime = rest
                .replacen(' ', "T", 1)
                .parse()
                .map_err(|_| format!("'{spec}': give the time as at 2026-12-02 09:00"))?;
            let zoned = civil.to_zoned_datetime(zone.clone()).map_err(|err| err.to_string())?;
            Ok(Trigger::Once { at: zoned.timestamp().as_second() })
        }
        "on" => parse_event(rest).map(|event| Trigger::On { event }),
        _ => Err(format!("'{spec}' isn't a trigger: start it with every, cron, at or on")),
    }
}

fn parse_event(rest: &str) -> Result<AppEvent, String> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    match words.as_slice() {
        ["worker", "finished"] => Ok(AppEvent::WorkerFinished),
        ["review", "answered"] => Ok(AppEvent::ReviewAnswered),
        ["task", status] => Ok(AppEvent::TaskStatus { status: (*status).to_owned() }),
        ["files", "changed", repo, pattern] => {
            Ok(AppEvent::FilesChanged { repo: PathBuf::from(repo), pattern: (*pattern).to_owned() })
        }
        _ => Err(format!(
            "'on {rest}' isn't an event: on worker finished, on task <status>, on review answered, or on files changed <repo folder> <glob>"
        )),
    }
}

/// A trigger as it's written; [`parse_trigger`] reads it back.
pub fn describe_trigger(trigger: &Trigger, zone: &TimeZone) -> String {
    match trigger {
        Trigger::Every { minutes } if minutes % (60 * 24) == 0 => format!("every {}d", minutes / (60 * 24)),
        Trigger::Every { minutes } if minutes % 60 == 0 => format!("every {}h", minutes / 60),
        Trigger::Every { minutes } => format!("every {minutes}m"),
        Trigger::Cron { expr } => format!("cron {expr}"),
        Trigger::Once { at } => Timestamp::from_second(*at).map_or_else(
            |_| "at ?".to_owned(),
            |at| format!("at {}", at.to_zoned_datetime(zone.clone()).strftime("%Y-%m-%d %H:%M")),
        ),
        Trigger::On { event } => match event {
            AppEvent::WorkerFinished => "on worker finished".into(),
            AppEvent::TaskStatus { status } => format!("on task {status}"),
            AppEvent::ReviewAnswered => "on review answered".into(),
            AppEvent::FilesChanged { repo, pattern } => format!("on files changed {} {pattern}", repo.display()),
        },
    }
}

/// A loop or cron trigger in words for the Upcoming list (`Weekdays at
/// 10:00`, `Every 2 hours`); what has no words, such as a cron shape not
/// listed here, stays as [`describe_trigger`] writes it.
pub fn schedule_words(trigger: &Trigger, zone: &TimeZone) -> String {
    match trigger {
        Trigger::Every { minutes } if minutes % (60 * 24) == 0 => plural(minutes / (60 * 24), "day"),
        Trigger::Every { minutes } if minutes % 60 == 0 => plural(minutes / 60, "hour"),
        Trigger::Every { minutes } => plural(u64::from(*minutes), "minute"),
        Trigger::Cron { expr } => cron_words(expr).unwrap_or_else(|| describe_trigger(trigger, zone)),
        _ => describe_trigger(trigger, zone),
    }
}

fn plural(count: impl Into<u64>, unit: &str) -> String {
    match count.into() {
        1 => format!("Every {unit}"),
        count => format!("Every {count} {unit}s"),
    }
}

const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const LONG: [&str; 7] = ["Sundays", "Mondays", "Tuesdays", "Wednesdays", "Thursdays", "Fridays", "Saturdays"];

/// The common cron shapes in words; none for any other.
fn cron_words(expr: &str) -> Option<String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields[..] else { return None };
    if month != "*" {
        return None;
    }
    let step = |text: &str| text.strip_prefix("*/")?.parse::<u8>().ok().filter(|n| *n > 0);
    if (hour, day, month, weekday) == ("*", "*", "*", "*") {
        return step(minute).map(|n| cron_step_words(n, 60, "minute", "hour", |m| format!(":{m:02}")));
    }
    if minute == "0" && (day, weekday) == ("*", "*") {
        return step(hour).map(|n| cron_step_words(n, 24, "hour", "day", |h| format!("{h:02}:00")));
    }
    let time = format!(
        "{:02}:{:02}",
        hour.parse::<u8>().ok().filter(|h| *h < 24)?,
        minute.parse::<u8>().ok().filter(|m| *m < 60)?
    );
    if day != "*" {
        let day: u8 = day.parse().ok().filter(|d| (1..=31).contains(d))?;
        let suffix = match (day % 10, day) {
            (_, 11..=13) => "th",
            (1, _) => "st",
            (2, _) => "nd",
            (3, _) => "rd",
            _ => "th",
        };
        return (weekday == "*").then(|| format!("Monthly on the {day}{suffix} at {time}"));
    }
    let day_of = |text: &str| text.parse::<usize>().ok().filter(|d| *d <= 7).map(|d| d % 7);
    let days = match weekday {
        "*" => return Some(format!("Daily at {time}")),
        "1-5" => return Some(format!("Weekdays at {time}")),
        list => list.split(',').map(day_of).collect::<Option<Vec<usize>>>()?,
    };
    match days[..] {
        [one] => Some(format!("{} at {time}", LONG[one])),
        [0, 6] | [6, 0] => Some(format!("Weekends at {time}")),
        _ => Some(format!("{} at {time}", days.iter().map(|d| NAMES[*d]).collect::<Vec<_>>().join(", "))),
    }
}

fn cron_step_words(step: u8, period: u8, unit: &str, each: &str, time: impl Fn(u8) -> String) -> String {
    if period.is_multiple_of(step) {
        return plural(step, unit);
    }
    let times: Vec<_> = (0..period).step_by(usize::from(step)).map(time).collect();
    match times.as_slice() {
        [only] => format!("At {only} every {each}"),
        [earlier @ .., last] => format!("At {} and {last} every {each}", earlier.join(", ")),
        [] => unreachable!("a cron step always includes zero"),
    }
}

/// An automation as the Upcoming list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upcoming {
    pub automation: Automation,
    /// When it runs next (Unix seconds): a timed one that's on.
    pub next: Option<i64>,
    /// When it runs, in words: `Today 21:35 · in 3h`, `Every 2 hours · next 18:00`,
    /// `When a worker finishes`, `Missed, runs now`.
    pub when: String,
    /// Its time came while the app was closed: it runs on the scheduler's next look.
    pub missed: bool,
}

/// The automations with runs to come, as the Upcoming list shows them: the
/// ones on first, timed ones by their next run and then those waiting for
/// an event, and the paused ones last.
pub fn upcoming(automations: impl IntoIterator<Item = Automation>, now: i64, zone: &TimeZone) -> Vec<Upcoming> {
    upcoming_held(automations, now, zone, false)
}

/// [`upcoming`] for a bot that's `held` (paused): its script automations wait for it to resume,
/// which the list says, and aren't missed.
pub fn upcoming_held(
    automations: impl IntoIterator<Item = Automation>,
    now: i64,
    zone: &TimeZone,
    held: bool,
) -> Vec<Upcoming> {
    let mut list: Vec<Upcoming> = automations
        .into_iter()
        .filter(|automation| !automation.finished())
        .map(|automation| {
            let waiting = held && automation.enabled && matches!(automation.action, Action::RunScript { .. });
            let missed = !waiting && automation.late(now, zone).is_some();
            let next = automation.next_run(now, zone);
            let schedule = match &automation.trigger {
                Trigger::Once { at } if automation.enabled => {
                    format!("{} · {}", at_words(*at, now, zone), in_words(*at - now))
                }
                Trigger::Once { at } => at_words(*at, now, zone),
                Trigger::On { event } => event_words(event),
                trigger => {
                    let every = schedule_words(trigger, zone);
                    match next {
                        Some(next) => format!("{every} · next {}", next_words(next, now, zone)),
                        None => every,
                    }
                }
            };
            let when = if waiting {
                format!("Held while its bot is paused · {schedule}")
            } else if missed {
                "Missed, runs now".to_owned()
            } else if automation.enabled {
                schedule
            } else {
                format!("Paused · {schedule}")
            };
            Upcoming { automation, next, when, missed }
        })
        .collect();
    list.sort_by(|a, b| {
        let key = |item: &Upcoming| (!item.automation.enabled, item.next.is_none(), item.next);
        key(a).cmp(&key(b)).then_with(|| {
            let id = |item: &Upcoming| (item.automation.id.len(), item.automation.id.clone());
            id(a).cmp(&id(b))
        })
    });
    list
}

/// The event a trigger waits for, in words: `When a worker finishes`.
pub fn event_words(event: &AppEvent) -> String {
    match event {
        AppEvent::WorkerFinished => "When a worker finishes".into(),
        AppEvent::TaskStatus { status } => match status.as_str() {
            "done" | "cancelled" | "blocked" => format!("When a task is {status}"),
            status => format!("When a task moves to {}", status.replace('_', " ")),
        },
        AppEvent::ReviewAnswered => "When a review is answered".into(),
        AppEvent::FilesChanged { repo, pattern } => {
            let name =
                repo.file_name().map_or_else(|| repo.display().to_string(), |name| name.to_string_lossy().into_owned());
            if matches!(pattern.as_str(), "*" | "**") {
                format!("When files change in {name}")
            } else {
                format!("When files change in {name} ({pattern})")
            }
        }
    }
}

/// That a run was late: `Scheduled for 21:35, ran at 22:10`, with the days
/// when they differ.
pub fn late_note(scheduled: i64, ran: i64, zone: &TimeZone) -> String {
    let (Ok(scheduled), Ok(ran)) = (Timestamp::from_second(scheduled), Timestamp::from_second(ran)) else {
        return "Ran late".into();
    };
    let (scheduled, ran) = (scheduled.to_zoned_datetime(zone.clone()), ran.to_zoned_datetime(zone.clone()));
    let format = if scheduled.date() == ran.date() { "%H:%M" } else { "%a %-d %b %H:%M" };
    format!("Scheduled for {}, ran at {}", scheduled.strftime(format), ran.strftime(format))
}

/// A time as the list says it, from `now`: `Today 21:35`, `Tomorrow 09:00`,
/// `Thu 09:00` within the week, `10 Dec 09:00` further on.
fn at_words(at: i64, now: i64, zone: &TimeZone) -> String {
    let (Ok(at), Ok(now)) = (Timestamp::from_second(at), Timestamp::from_second(now)) else { return "?".into() };
    let (at, now) = (at.to_zoned_datetime(zone.clone()), now.to_zoned_datetime(zone.clone()));
    let days = (at.date() - now.date()).get_days();
    match days {
        0 => format!("Today {}", at.strftime("%H:%M")),
        1 => format!("Tomorrow {}", at.strftime("%H:%M")),
        -1 => format!("Yesterday {}", at.strftime("%H:%M")),
        2..=6 => at.strftime("%a %H:%M").to_string(),
        _ if at.year() == now.year() => at.strftime("%-d %b %H:%M").to_string(),
        _ => at.strftime("%-d %b %Y %H:%M").to_string(),
    }
}

/// A loop's next run: its time today, else the day too (`tomorrow 09:00`).
fn next_words(at: i64, now: i64, zone: &TimeZone) -> String {
    let words = at_words(at, now, zone);
    match words.strip_prefix("Today ") {
        Some(time) => time.to_owned(),
        None if words.starts_with("Tomorrow ") => words.to_lowercase(),
        None => words,
    }
}

/// How long until something, from seconds: `in 5m`, `in 3h`, `in 2d`, or `now`.
fn in_words(seconds: i64) -> String {
    if seconds <= 0 {
        return "now".into();
    }
    let minutes = (seconds + 59) / 60;
    if minutes < 60 {
        return format!("in {minutes}m");
    }
    let hours = (seconds + 1800) / 3600;
    if hours < 24 {
        return format!("in {hours}h");
    }
    format!("in {}d", (seconds + 43_200) / 86_400)
}

/// A five-field cron line: minute, hour, day of the month, month, day of
/// the week (0 or 7 is Sunday). Fields take `*`, numbers, ranges `a-b`,
/// steps `*/n` or `a-b/n`, and lists of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: Vec<bool>,
    hours: Vec<bool>,
    days: Vec<bool>,
    months: Vec<bool>,
    weekdays: Vec<bool>,
    any_day: bool,
    any_weekday: bool,
}

impl Cron {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields.as_slice() else {
            return Err(format!("'{expr}' needs five fields: minute hour day month weekday"));
        };
        let mut weekdays = field(weekday, 0, 7)?;
        if weekdays[7] {
            weekdays[0] = true;
        }
        Ok(Self {
            minutes: field(minute, 0, 59)?,
            hours: field(hour, 0, 23)?,
            days: field(day, 1, 31)?,
            months: field(month, 1, 12)?,
            weekdays,
            any_day: *day == "*",
            any_weekday: *weekday == "*",
        })
    }

    fn matches(&self, time: &jiff::ZonedDateTime) -> bool {
        let index = |value: i8| usize::try_from(value).unwrap_or(usize::MAX);
        let day = self.days.get(index(time.day())).copied().unwrap_or(false);
        let weekday = self.weekdays.get(index(time.weekday().to_sunday_zero_offset())).copied().unwrap_or(false);
        // As in cron: with both days restricted, either one will do.
        let on_day = match (self.any_day, self.any_weekday) {
            (true, true) => true,
            (false, true) => day,
            (true, false) => weekday,
            (false, false) => day || weekday,
        };
        on_day
            && self.minutes.get(index(time.minute())).copied().unwrap_or(false)
            && self.hours.get(index(time.hour())).copied().unwrap_or(false)
            && self.months.get(index(time.month())).copied().unwrap_or(false)
    }

    /// The first matching minute after `after` (Unix seconds), within a year.
    pub fn next_after(&self, after: i64, zone: &TimeZone) -> Option<i64> {
        let start = Timestamp::from_second(after - after.rem_euclid(60) + 60).ok()?;
        let mut time = start.to_zoned_datetime(zone.clone());
        for _ in 0..(366 * 24 * 60) {
            if self.matches(&time) {
                return Some(time.timestamp().as_second());
            }
            // Whole hours that can't match are skipped at once.
            let hour_ok = self.hours.get(usize::try_from(time.hour()).unwrap_or(0)).copied().unwrap_or(false);
            let step = if hour_ok { 1 } else { 60 - i64::from(time.minute()) };
            time = time.checked_add(jiff::SignedDuration::from_mins(step)).ok()?;
        }
        None
    }
}

/// One cron field as the values it allows, `0..=max` by index.
fn field(text: &str, min: u8, max: u8) -> Result<Vec<bool>, String> {
    let mut allowed = vec![false; usize::from(max) + 1];
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u8>().map_err(|_| format!("'{part}': bad step"))?),
            None => (part, 1),
        };
        if step == 0 {
            return Err(format!("'{part}': a step can't be 0"));
        }
        let (from, to) = if range == "*" {
            (min, max)
        } else if let Some((from, to)) = range.split_once('-') {
            (
                from.parse().map_err(|_| format!("'{part}': bad range"))?,
                to.parse().map_err(|_| format!("'{part}': bad range"))?,
            )
        } else {
            let value: u8 = range.parse().map_err(|_| format!("'{part}' isn't a number"))?;
            (value, if part.contains('/') { max } else { value })
        };
        if from < min || to > max || from > to {
            return Err(format!("'{part}' is outside {min}-{max}"));
        }
        for value in (from..=to).step_by(usize::from(step)) {
            allowed[usize::from(value)] = true;
        }
    }
    Ok(allowed)
}

/// Whether `path` matches `pattern`: `*` within a folder, `**` across folders.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    fn go(pattern: &[u8], path: &[u8]) -> bool {
        match pattern {
            [] => path.is_empty(),
            [b'*', b'*', b'/', rest @ ..] => {
                (0..=path.len()).any(|at| (at == 0 || path[at - 1] == b'/') && go(rest, &path[at..]))
            }
            [b'*', b'*', rest @ ..] => (0..=path.len()).any(|at| go(rest, &path[at..])),
            [b'*', rest @ ..] => {
                (0..=path.len()).take_while(|at| *at == 0 || path[at - 1] != b'/').any(|at| go(rest, &path[at..]))
            }
            [first, rest @ ..] => path.first() == Some(first) && go(rest, &path[1..]),
        }
    }
    go(pattern.as_bytes(), path.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processes::ProcessAction;

    fn utc() -> TimeZone {
        TimeZone::UTC
    }

    fn at(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_second()
    }

    #[test]
    fn schedules_read_in_words() {
        let words = |trigger: &str| schedule_words(&parse_trigger(trigger, &utc()).unwrap(), &utc());
        for (spec, expected) in [
            ("cron 30 9 * * *", "Daily at 09:30"),
            ("cron 0 10 * * 1-5", "Weekdays at 10:00"),
            ("cron 0 10 * * 0,6", "Weekends at 10:00"),
            ("cron 0 10 * * 6,0", "Weekends at 10:00"),
            ("cron 0 8 * * 1", "Mondays at 08:00"),
            ("cron 0 8 * * 7", "Sundays at 08:00"),
            ("cron 0 8 * * 1,3", "Mon, Wed at 08:00"),
            ("cron 15 7 1 * *", "Monthly on the 1st at 07:15"),
            ("cron 15 7 22 * *", "Monthly on the 22nd at 07:15"),
            ("cron 15 7 13 * *", "Monthly on the 13th at 07:15"),
            ("cron */15 * * * *", "Every 15 minutes"),
            ("cron 0 */3 * * *", "Every 3 hours"),
            ("cron */35 * * * *", "At :00 and :35 every hour"),
            ("cron */60 * * * *", "Every 60 minutes"),
            ("cron */61 * * * *", "At :00 every hour"),
            ("cron 0 */7 * * *", "At 00:00, 07:00, 14:00 and 21:00 every day"),
            ("cron 0 */25 * * *", "At 00:00 every day"),
            ("cron 0 9 * 6 *", "cron 0 9 * 6 *"),
            ("cron 0 9-17 * * 1-5", "cron 0 9-17 * * 1-5"),
            ("every 2h", "Every 2 hours"),
            ("every 1h", "Every hour"),
            ("every 30m", "Every 30 minutes"),
            ("every 3d", "Every 3 days"),
        ] {
            assert_eq!(words(spec), expected, "{spec}");
        }
    }

    #[test]
    fn triggers_read_and_write_back() {
        for spec in [
            "every 30m",
            "every 2h",
            "every 1d",
            "cron 0 9 * * 1-5",
            "at 2026-12-02 09:00",
            "on worker finished",
            "on task done",
            "on review answered",
            "on files changed /p src/**/*.rs",
        ] {
            let trigger = parse_trigger(spec, &utc()).unwrap();
            assert_eq!(describe_trigger(&trigger, &utc()), spec);
        }
        assert!(parse_trigger("every", &utc()).is_err());
        assert!(parse_trigger("cron 61 * * * *", &utc()).is_err());
        assert!(parse_trigger("sometimes", &utc()).is_err());
    }

    #[test]
    fn cron_finds_the_next_minute_it_allows() {
        let weekdays_at_nine = Cron::parse("0 9 * * 1-5").unwrap();
        // 2026-12-04 is a Friday: the next is Monday the 7th.
        assert_eq!(weekdays_at_nine.next_after(at("2026-12-04T09:00:00Z"), &utc()), Some(at("2026-12-07T09:00:00Z")));
        let every_quarter = Cron::parse("*/15 * * * *").unwrap();
        assert_eq!(every_quarter.next_after(at("2026-12-04T10:07:30Z"), &utc()), Some(at("2026-12-04T10:15:00Z")));
        let sundays = Cron::parse("30 8 * * 7").unwrap();
        assert_eq!(sundays.next_after(at("2026-12-04T00:00:00Z"), &utc()), Some(at("2026-12-06T08:30:00Z")));
    }

    #[test]
    fn automations_run_when_due_and_stop_at_their_limit() {
        let store = AutomationStore::new(Arc::new(Hub::in_memory().unwrap()), "keeper");
        let start = at("2026-12-04T10:00:00Z");
        let message = Action::Message { text: "Check the docs".into() };
        let looped = store.add("loop", Trigger::Every { minutes: 10 }, message.clone(), Some(2), start).unwrap();
        assert_eq!(looped.id, "a1");
        assert!(!looped.due(start + 5 * 60, &utc()));
        assert!(looped.due(start + 10 * 60, &utc()));
        store.record_run("a1", start + 10 * 60, "Sent").unwrap();
        let looped = store.get("a1").unwrap();
        assert!(!looped.due(start + 15 * 60, &utc()));
        assert!(looped.due(start + 20 * 60, &utc()));
        store.record_run("a1", start + 20 * 60, "Sent").unwrap();
        assert!(!store.get("a1").unwrap().due(start + 60 * 60, &utc()), "it ran its two runs");
        assert_eq!(store.runs(10).len(), 2);

        let once = store.add("once", Trigger::Once { at: start + 3600 }, message.clone(), None, start).unwrap();
        assert!(!once.due(start + 3599, &utc()) && once.due(start + 3600, &utc()));
        store.update(&once.id, |once| once.enabled = false).unwrap();
        assert!(!store.get(&once.id).unwrap().due(start + 3600, &utc()));
        assert!(store.remove(&once.id).unwrap());
        assert_eq!(store.list().len(), 1);
    }

    #[test]
    fn recent_runs_are_the_newest_of_each_automation() {
        let hub = Arc::new(Hub::in_memory().unwrap());
        let store = AutomationStore::new(hub.clone(), "keeper");
        let message = || Action::Message { text: "Hi".into() };
        let one = store.add("one", Trigger::Every { minutes: 60 }, message(), None, 0).unwrap();
        let two = store.add("two", Trigger::Every { minutes: 60 }, message(), None, 0).unwrap();
        for at in 1..=5 {
            store.record_run(&one.id, at * 100, "Sent").unwrap();
        }
        store.record_run(&two.id, 50, "Sent, late").unwrap();
        let recent = hub.read(|read| recent_runs(read, 3)).unwrap();
        let ats = |key: &str| recent[key].iter().map(|run| run.at).collect::<Vec<_>>();
        assert_eq!(ats(&format!("keeper/{}", one.id)), [500, 400, 300]);
        assert_eq!(ats(&format!("keeper/{}", two.id)), [50]);
        assert_eq!(recent[&format!("keeper/{}", two.id)][0].outcome, "Sent, late");
    }

    #[test]
    fn events_set_off_their_automations_but_not_in_a_loop() {
        let store = AutomationStore::new(Arc::new(Hub::in_memory().unwrap()), "keeper");
        let trigger = parse_trigger("on files changed /p docs/**", &utc()).unwrap();
        let docs = store.add("docs", trigger, Action::Message { text: "Docs changed".into() }, None, 0).unwrap();
        let changed = |path: &str| AppEvent::FilesChanged { repo: "/p".into(), pattern: path.into() };
        assert!(docs.fires_on(&changed("docs/guide/a.md"), 100));
        assert!(!docs.fires_on(&changed("src/a.rs"), 100));
        store.record_run(&docs.id, 100, "Sent").unwrap();
        assert!(!store.get(&docs.id).unwrap().fires_on(&changed("docs/a.md"), 120));
        assert!(store.get(&docs.id).unwrap().fires_on(&changed("docs/a.md"), 200));
    }

    #[test]
    fn a_one_off_missed_while_closed_runs_late_and_says_so() {
        let store = AutomationStore::new(Arc::new(Hub::in_memory().unwrap()), "keeper");
        let made = at("2026-12-08T12:00:00Z");
        let trigger = parse_trigger("at 2026-12-08 21:35", &utc()).unwrap();
        let once =
            store.add("Ship it", trigger, Action::Message { text: "Check the release".into() }, None, made).unwrap();
        // On time: the scheduler looks within 20 seconds; nothing late.
        let on_time = at("2026-12-08T21:35:15Z");
        assert_eq!(once.scheduled_for(on_time, &utc()), Some(at("2026-12-08T21:35:00Z")));
        assert_eq!(once.late(on_time, &utc()), None);
        assert!(!once.run_message(": Check the release", None, on_time, &utc()).contains("Scheduled"));
        // Agent Hub was closed at 21:35 and opens at 22:10: it runs then, late.
        let opened = at("2026-12-08T22:10:00Z");
        assert!(once.due(opened, &utc()));
        let late = once.late(opened, &utc());
        assert_eq!(late, Some(at("2026-12-08T21:35:00Z")));
        assert_eq!(upcoming([once.clone()], opened, &utc())[0].when, "Missed, runs now");
        assert_eq!(
            once.run_message(": Check the release", late, opened, &utc()),
            "Automation a1 (Ship it): Check the release\n\nScheduled for 21:35, ran at 22:10."
        );
        // Days apart, the note names them.
        assert_eq!(
            late_note(at("2026-12-07T21:35:00Z"), opened, &utc()),
            "Scheduled for Mon 7 Dec 21:35, ran at Tue 8 Dec 22:10"
        );
        // Once run, it's done: not due again, and no longer upcoming.
        store.record_run(&once.id, opened, "Sent late").unwrap();
        let ran = store.get(&once.id).unwrap();
        assert!(ran.finished() && !ran.due(opened + 3600, &utc()));
        assert_eq!(upcoming([ran], opened, &utc()), Vec::new());
    }

    #[test]
    fn a_loop_that_missed_its_runs_runs_once_late() {
        let start = at("2026-12-08T08:00:00Z");
        let mut looped = Automation {
            id: "a2".into(),
            name: "Check in".into(),
            trigger: Trigger::Every { minutes: 120 },
            action: Action::Message { text: "Look around".into() },
            enabled: true,
            max_runs: Some(5),
            runs: 1,
            last_run: Some(start),
            created: start,
        };
        // Due at 10:00; the app opened at 15:00.
        let opened = at("2026-12-08T15:00:00Z");
        assert_eq!(looped.late(opened, &utc()), Some(at("2026-12-08T10:00:00Z")));
        looped.runs = 2;
        looped.last_run = Some(opened);
        assert_eq!(looped.late(opened + 60, &utc()), None);
        assert_eq!(looped.runs_left(), Some(3));
    }

    #[test]
    fn upcoming_lists_timed_by_next_run_then_events_then_paused() {
        let now = at("2026-12-08T18:35:00Z");
        let automation = |id: &str, trigger: &str, enabled: bool| Automation {
            id: id.into(),
            name: id.into(),
            trigger: parse_trigger(trigger, &utc()).unwrap(),
            action: Action::Message { text: "Go".into() },
            enabled,
            max_runs: None,
            runs: 0,
            last_run: None,
            created: at("2026-12-08T17:00:00Z"),
        };
        let list = upcoming(
            [
                automation("a1", "on worker finished", true),
                automation("a2", "at 2026-12-08 21:35", true),
                automation("a3", "every 2h", true),
                automation("a4", "every 30m", false),
                automation("a5", "at 2026-12-09 09:00", true),
                automation("a6", "on task in_review", true),
            ],
            now,
            &utc(),
        );
        let shown: Vec<(&str, &str)> =
            list.iter().map(|item| (item.automation.id.as_str(), item.when.as_str())).collect();
        assert_eq!(
            shown,
            [
                ("a3", "Every 2 hours · next 19:00"),
                ("a2", "Today 21:35 · in 3h"),
                ("a5", "Tomorrow 09:00 · in 14h"),
                ("a1", "When a worker finishes"),
                ("a6", "When a task moves to in review"),
                ("a4", "Paused · Every 30 minutes"),
            ]
        );
        assert_eq!(
            event_words(&AppEvent::FilesChanged { repo: "/work/demo".into(), pattern: "docs/**".into() }),
            "When files change in demo (docs/**)"
        );
        assert_eq!(event_words(&AppEvent::TaskStatus { status: "done".into() }), "When a task is done");
    }

    #[test]
    fn globs_match_within_and_across_folders() {
        assert!(glob_matches("src/*.rs", "src/a.rs"));
        assert!(!glob_matches("src/*.rs", "src/ui/a.rs"));
        assert!(glob_matches("src/**/*.rs", "src/ui/a.rs"));
        assert!(glob_matches("src/**/*.rs", "src/a.rs"));
        assert!(glob_matches("**", "anything/at/all"));
    }

    fn script(name: &str, args: &[&str]) -> Action {
        Action::RunScript {
            script: name.into(),
            args: args.iter().map(ToString::to_string).collect(),
            timeout_minutes: None,
        }
    }

    /// A hub with bot `bob`'s automation `a1` running `action` on a loop.
    fn hub_with(action: Action) -> Hub {
        let hub = Hub::in_memory().unwrap();
        let add = AutomationAction::add("bob", "Check", Trigger::Every { minutes: 30 }, action, None, 1);
        hub.apply(&ActorKind::App, &add).unwrap();
        hub
    }

    fn run_script(hub: &Hub) -> String {
        let action = AutomationAction::RunScript {
            bot: "bob".into(),
            id: "a1".into(),
            at: 100,
            thread: "bob-thread".into(),
            home: PathBuf::from("/home/bob"),
        };
        hub.apply(&ActorKind::App, &action).unwrap();
        hub.read(processes::all).unwrap().last().unwrap().id.clone()
    }

    fn connector() -> ActorKind {
        ActorKind::Connector { name: processes::CONNECTOR.into() }
    }

    fn exited(hub: &Hub, id: &str, run: u32, code: Option<i32>, tail: &[&str]) {
        let action = ProcessAction::Exited {
            id: id.into(),
            run,
            code,
            signal: None,
            tail: tail.iter().map(ToString::to_string).collect(),
        };
        hub.apply(&connector(), &action).unwrap();
    }

    fn started(hub: &Hub, id: &str, run: u32) {
        hub.apply(&connector(), &ProcessAction::Started { id: id.into(), run, pid: 9 }).unwrap();
    }

    fn runs(hub: &Hub) -> Vec<Run> {
        hub.read(|read| Ok(recent_runs(read, 10)?.remove("bob/a1").unwrap_or_default())).unwrap()
    }

    fn process_of(hub: &Hub, id: &str) -> Process {
        hub.read(|read| processes::get(read, id)).unwrap().unwrap()
    }

    #[test]
    fn a_script_action_reads_and_writes_as_before_and_old_shapes_still_read() {
        let action = script("check.sh", &["--fast"]);
        let json = serde_json::to_value(&action).unwrap();
        assert_eq!(json, serde_json::json!({"type": "run_script", "script": "check.sh", "args": ["--fast"]}));
        assert_eq!(serde_json::from_value::<Action>(json).unwrap(), action);
        let bare: Action = serde_json::from_str(r#"{"type":"run_script","script":"a/b.py"}"#).unwrap();
        assert_eq!(bare, Action::RunScript { script: "a/b.py".into(), args: Vec::new(), timeout_minutes: None });
        let timed = Action::RunScript { script: "x".into(), args: Vec::new(), timeout_minutes: Some(30) };
        assert_eq!(serde_json::from_value::<Action>(serde_json::to_value(&timed).unwrap()).unwrap(), timed);
        // A run and a process written before scripts have no new fields, and write none.
        let old: Run = serde_json::from_str(r#"{"at":5,"automation":"a1","outcome":"Sent"}"#).unwrap();
        assert_eq!(old, Run { at: 5, automation: "a1".into(), outcome: "Sent".into(), ..Run::default() });
        assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"at":5,"automation":"a1","outcome":"Sent"}"#);
        let process: Process = serde_json::from_value(serde_json::json!({
            "id": "p1", "thread": "t", "command": "x", "folder": "/f", "status": "running", "started": 1, "run": 1
        }))
        .unwrap();
        assert_eq!(process.script, None);
    }

    #[test]
    fn a_script_stays_within_scripts() {
        assert_eq!(script_path("check.sh").as_deref(), Ok("check.sh"));
        assert_eq!(script_path(" scripts/sub/check.py ").as_deref(), Ok("sub/check.py"));
        for bad in
            ["", "scripts/", "/etc/passwd", "../x.sh", "a/../../x", "scripts/../x", "a/..", "./x", "a\nb", "dir/"]
        {
            assert!(script_path(bad).is_err(), "{bad:?}");
        }
        assert!(check_action(&Action::Message { text: "x".into() }).is_ok());
        assert!(check_action(&script("../x", &[])).is_err());
        for (minutes, ok) in [(0, false), (1, true), (60, true), (61, false)] {
            let action = Action::RunScript { script: "x".into(), args: Vec::new(), timeout_minutes: Some(minutes) };
            assert_eq!(check_action(&action).is_ok(), ok, "{minutes}");
        }
        // Saving one refuses what the tools would have.
        let hub = Hub::in_memory().unwrap();
        let add = AutomationAction::add("bob", "x", Trigger::Every { minutes: 5 }, script("/bin/sh", &[]), None, 1);
        assert!(hub.apply(&ActorKind::App, &add).is_err());
        let hub = hub_with(script("ok.sh", &[]));
        let mut automation = hub.read(|read| of(read, "bob")).unwrap().remove(0);
        automation.action = script("../x", &[]);
        assert!(hub.apply(&ActorKind::App, &AutomationAction::Save { bot: "bob".into(), automation }).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_an_executable_file_really_within_scripts_runs() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let outside = dir.path().join("outside.sh");
        std::fs::create_dir_all(home.join("scripts/sub")).unwrap();
        for file in [home.join("scripts/ok.sh"), home.join("scripts/sub/in.sh"), outside.clone()] {
            std::fs::write(&file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(home.join("scripts/plain.txt"), "x").unwrap();
        symlink(&outside, home.join("scripts/escape.sh")).unwrap();
        symlink(dir.path(), home.join("scripts/up")).unwrap();
        symlink(home.join("scripts/sub/in.sh"), home.join("scripts/alias.sh")).unwrap();
        let scripts = home.join("scripts").canonicalize().unwrap();
        assert_eq!(resolve_script(&home, "ok.sh").unwrap(), scripts.join("ok.sh"));
        assert!(resolve_script(&home, "sub/in.sh").is_ok());
        // A link that stays inside is fine; one that leaves, by the file or by a folder, isn't.
        assert!(resolve_script(&home, "alias.sh").is_ok());
        assert!(resolve_script(&home, "escape.sh").unwrap_err().contains("leads out"));
        assert!(resolve_script(&home, "up/outside.sh").unwrap_err().contains("leads out"));
        assert!(resolve_script(&home, "plain.txt").unwrap_err().contains("executable"));
        assert!(resolve_script(&home, "sub").unwrap_err().contains("isn't"));
        assert!(resolve_script(&home, "missing.sh").unwrap_err().contains("no script"));
        assert!(resolve_script(dir.path(), "ok.sh").unwrap_err().contains("scripts/"));
    }

    #[cfg(unix)]
    #[test]
    fn arguments_reach_the_script_whole_whatever_they_hold() {
        let args = ["plain", "two words", "it's", "\"double\"", "$HOME `date` ; rm -rf /", "", "-n"];
        let line = args.iter().map(|arg| quote(arg)).collect::<Vec<_>>().join(" ");
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("for a in {line}; do printf '[%s]' \"$a\"; done")])
            .output()
            .unwrap();
        let expected: String = args.iter().map(|arg| ["[", arg, "]"].concat()).collect();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }

    #[test]
    fn a_run_is_a_process_of_the_bot_whose_outcome_is_the_runs() {
        let hub = hub_with(script("check.sh", &["a b", "it's"]));
        let id = run_script(&hub);
        let process = process_of(&hub, &id);
        assert_eq!(
            (process.thread.as_str(), process.name.as_deref(), process.by.as_str()),
            ("bob-thread", Some("scripts/check.sh"), "bot:bob")
        );
        assert_eq!(process.command, r"'scripts/check.sh' 'a b' 'it'\''s'");
        assert_eq!(process.folder, Path::new("/home/bob"));
        // Only which run it is: the key is added as it starts, never kept.
        assert_eq!(process.env, [(RUN_VARIABLE.to_owned(), "scripts/check.sh".to_owned())]);
        let effects = hub.pending_effects(processes::CONNECTOR).unwrap();
        assert_eq!(effects[0].kind, processes::START);
        let automation = hub.read(|read| of(read, "bob")).unwrap().remove(0);
        assert_eq!((automation.runs, automation.last_run), (1, Some(100)));
        assert_eq!(runs(&hub)[0].outcome, "Running");
        started(&hub, &id, 1);
        exited(&hub, &id, 1, Some(0), &["all good"]);
        let run = runs(&hub).remove(0);
        assert_eq!((run.outcome.as_str(), run.running, run.notice), ("Exit 0", false, None));
        assert_eq!(run.output, ["all good"]);
        // Nothing is told of a success.
        assert_eq!(hub.read(pending_notices).unwrap().len(), 0);
    }

    #[test]
    fn a_failure_keeps_the_last_lines_and_tells_the_bot_once() {
        let hub = hub_with(script("sub/bad.sh", &[]));
        let id = run_script(&hub);
        started(&hub, &id, 1);
        let lines: Vec<String> = (1..=8).map(|n| format!("line {n}")).collect();
        let tail: Vec<&str> = lines.iter().map(String::as_str).collect();
        exited(&hub, &id, 1, Some(3), &tail);
        let run = runs(&hub).remove(0);
        assert_eq!(run.outcome, "Failed: exit 3");
        assert_eq!(run.output, ["line 4", "line 5", "line 6", "line 7", "line 8"]);
        let notices = hub.read(pending_notices).unwrap();
        let text = "scripts/sub/bad.sh failed: line 4\nline 5\nline 6\nline 7\nline 8";
        assert_eq!(notices, [("bob".to_owned(), id.clone(), text.to_owned())]);
        hub.apply(&ActorKind::App, &AutomationAction::Noticed { bot: "bob".into(), process: id }).unwrap();
        assert_eq!(hub.read(pending_notices).unwrap().len(), 0);
        assert_eq!(runs(&hub).remove(0).outcome, "Failed: exit 3");
        // Without output the notice says why.
        let id = run_script(&hub);
        started(&hub, &id, 1);
        exited(&hub, &id, 1, Some(2), &[]);
        assert_eq!(hub.read(pending_notices).unwrap()[0].2, "scripts/sub/bad.sh failed: exit 2");
    }

    #[test]
    fn a_timeout_stops_the_run_that_runs_and_counts_as_failed() {
        let hub = hub_with(Action::RunScript { script: "slow.sh".into(), args: Vec::new(), timeout_minutes: Some(3) });
        let id = run_script(&hub);
        let timed_out = ProcessAction::TimedOut { id: id.clone(), run: 1 };
        // Only the connector says so, and not before it runs.
        assert!(hub.apply(&ActorKind::App, &timed_out).is_err());
        hub.apply(&connector(), &timed_out).unwrap();
        assert_eq!(process_of(&hub, &id).status, processes::Status::Starting);
        started(&hub, &id, 1);
        hub.apply(&connector(), &timed_out).unwrap();
        assert_eq!(process_of(&hub, &id).status, processes::Status::Stopping);
        assert_eq!(hub.pending_effects(processes::CONNECTOR).unwrap().last().unwrap().kind, processes::STOP);
        exited(&hub, &id, 1, None, &["still going"]);
        let run = runs(&hub).remove(0);
        assert_eq!(run.outcome, "Failed: timed out after 3m");
        assert_eq!(run.notice.as_deref(), Some("scripts/slow.sh failed: timed out after 3m\nstill going"));
        // A timeout of the run before, heard late, never stops the run restarted since.
        hub.apply(&ActorKind::Operator, &ProcessAction::Restart { id: id.clone() }).unwrap();
        started(&hub, &id, 2);
        hub.apply(&connector(), &timed_out).unwrap();
        assert_eq!(process_of(&hub, &id).status, processes::Status::Running);
    }

    #[test]
    fn stops_and_restarts_and_start_failures_are_recorded_too() {
        let hub = hub_with(script("check.sh", &[]));
        let id = run_script(&hub);
        started(&hub, &id, 1);
        hub.apply(&ActorKind::Operator, &ProcessAction::Stop { id: id.clone() }).unwrap();
        exited(&hub, &id, 1, None, &[]);
        let run = runs(&hub).remove(0);
        assert_eq!((run.outcome.as_str(), run.notice), ("Stopped", None));
        // Starting it again is another run of the automation.
        hub.apply(&ActorKind::Operator, &ProcessAction::Restart { id: id.clone() }).unwrap();
        let all = runs(&hub);
        assert_eq!((all.len(), all[0].outcome.as_str(), all[0].running), (2, "Running", true));
        assert_eq!(hub.read(|read| of(read, "bob")).unwrap()[0].runs, 2);
        let failed = ProcessAction::Failed { id: id.clone(), run: 2, message: "isn't executable".into() };
        hub.apply(&connector(), &failed).unwrap();
        let run = runs(&hub).remove(0);
        assert_eq!(run.outcome, "Failed: couldn't start: isn't executable");
        assert!(run.notice.is_some());
        // The app quitting while one runs is no failure.
        let id = run_script(&hub);
        started(&hub, &id, 1);
        hub.apply(&ActorKind::App, &ProcessAction::AppQuit).unwrap();
        assert_eq!(runs(&hub).remove(0).outcome, "Stopped when Agent Hub quit");
        exited(&hub, &id, 1, None, &[]);
        assert_eq!(runs(&hub).remove(0).outcome, "Stopped when Agent Hub quit");
        // Only the app runs scripts.
        let by_bot = AutomationAction::RunScript {
            bot: "bob".into(),
            id: "a1".into(),
            at: 1,
            thread: "t".into(),
            home: PathBuf::from("/h"),
        };
        assert!(hub.apply(&ActorKind::Bot { id: "bob".into() }, &by_bot).is_err());
    }
    #[test]
    fn five_runs_of_a_script_at_once_is_the_limit_and_a_refused_run_isnt_counted() {
        let hub = hub_with(script("check.sh", &[]));
        let ids: Vec<String> = (0..processes::RUNS_AT_ONCE).map(|_| run_script(&hub)).collect();
        let again = AutomationAction::RunScript {
            bot: "bob".into(),
            id: "a1".into(),
            at: 200,
            thread: "bob-thread".into(),
            home: PathBuf::from("/home/bob"),
        };
        let err = hub.apply(&ActorKind::App, &again).unwrap_err().to_string();
        assert!(err.contains("5 times at once"), "{err}");
        assert_eq!(hub.read(|read| of(read, "bob")).unwrap()[0].runs, 5);
        // One that ends makes room; a restart of an ended one counts too.
        started(&hub, &ids[0], 1);
        exited(&hub, &ids[0], 1, Some(0), &[]);
        hub.apply(&ActorKind::App, &again).unwrap();
        let restart = ProcessAction::Restart { id: ids[0].clone() };
        assert!(hub.apply(&ActorKind::Operator, &restart).is_err());
    }

    #[test]
    fn pausing_or_deleting_a_bot_stops_its_scripts_and_only_those() {
        let hub = hub_with(script("check.sh", &[]));
        let add = AutomationAction::add("amy", "Other", Trigger::Every { minutes: 30 }, script("o.sh", &[]), None, 1);
        hub.apply(&ActorKind::App, &add).unwrap();
        let mine = run_script(&hub);
        started(&hub, &mine, 1);
        let plain = ProcessAction::Start {
            thread: "bob-thread".into(),
            command: "sleep 9".into(),
            folder: PathBuf::from("/home/bob"),
            name: None,
            env: Vec::new(),
        };
        hub.apply(&ActorKind::App, &plain).unwrap();
        let other = AutomationAction::RunScript {
            bot: "amy".into(),
            id: "a1".into(),
            at: 100,
            thread: "amy-thread".into(),
            home: PathBuf::from("/home/amy"),
        };
        hub.apply(&ActorKind::App, &other).unwrap();
        let stop = |why| ProcessAction::StopScripts { bot: "bob".into(), why };
        // Only the app may.
        assert!(hub.apply(&ActorKind::Bot { id: "bob".into() }, &stop(processes::Stopped::BotPaused)).is_err());
        hub.apply(&ActorKind::App, &stop(processes::Stopped::BotPaused)).unwrap();
        assert_eq!(process_of(&hub, &mine).status, processes::Status::Stopping);
        // Its other processes, and another bot's script, are left alone.
        let all = hub.read(processes::all).unwrap();
        let status = |thread: &str| all.iter().find(|p| p.thread == thread && p.script.is_none()).map(|p| p.status);
        assert_eq!(status("bob-thread"), Some(processes::Status::Starting));
        let amy = all.iter().find(|p| p.thread == "amy-thread").unwrap();
        assert_eq!(amy.status, processes::Status::Starting);
        // It ended: a stop for a pause is no failure, so the bot is told nothing.
        exited(&hub, &mine, 1, None, &["half done"]);
        let run = runs(&hub).remove(0);
        assert_eq!((run.outcome.as_str(), run.notice), ("Stopped when its bot was paused", None));
        assert_eq!(hub.read(pending_notices).unwrap(), Vec::new());
        // Deleting says so.
        let again = run_script(&hub);
        started(&hub, &again, 1);
        hub.apply(&ActorKind::App, &stop(processes::Stopped::BotDeleted)).unwrap();
        exited(&hub, &again, 1, None, &[]);
        assert_eq!(runs(&hub).remove(0).outcome, "Stopped when its bot was deleted");
        // One that hadn't started ends at once.
        let waiting = run_script(&hub);
        hub.apply(&ActorKind::App, &stop(processes::Stopped::BotPaused)).unwrap();
        assert_eq!(process_of(&hub, &waiting).status, processes::Status::Exited);
    }
    #[test]
    fn a_paused_bots_script_is_held_not_missed() {
        let mut due = Automation {
            id: "a1".into(),
            name: "Check".into(),
            trigger: Trigger::Every { minutes: 30 },
            action: script("x.sh", &[]),
            enabled: true,
            max_runs: None,
            runs: 0,
            last_run: Some(0),
            created: 0,
        };
        let now = 3 * 3600;
        assert_eq!(upcoming_held([due.clone()], now, &utc(), false)[0].when, "Missed, runs now");
        let held = &upcoming_held([due.clone()], now, &utc(), true)[0];
        assert!(held.when.starts_with("Held while its bot is paused · Every 30 minutes"), "{}", held.when);
        assert!(!held.missed);
        // Only scripts wait: a message still shows as missed.
        due.action = Action::Message { text: "hi".into() };
        assert!(upcoming_held([due], now, &utc(), true)[0].missed);
    }
}
