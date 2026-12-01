//! A bot's automations: what makes it act without being asked, and what
//! it does then. Kept in the bot's folder, run by the app while it runs.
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
//! `on files changed <project> <glob>`.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::durable::{self, Loaded};

const VERSION: u64 = 1;
/// An event-triggered automation runs at most this often, in seconds, so
/// automations can't set each other off in a loop.
pub const EVENT_PAUSE: i64 = 60;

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
    /// Files changed in `project`, matching `pattern` (a glob; `*` and `**`).
    FilesChanged { project: PathBuf, pattern: String },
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
        #[serde(default)]
        project: Option<PathBuf>,
    },
}

/// One run of an automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub at: i64,
    pub automation: String,
    /// What happened, in a few words.
    pub outcome: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u64,
    next: u32,
    items: Vec<Automation>,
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
        // Not twice in the same minute.
        let since = self.last_run.map_or(self.created - 60, |last| last.max(self.created - 60));
        self.next_run(since, zone).is_some_and(|next| next <= now && now - since >= 60)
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
            (
                AppEvent::FilesChanged { project, pattern },
                AppEvent::FilesChanged { project: changed, pattern: path },
            ) => project == changed && glob_matches(pattern, path),
            (wanted, event) => wanted == event,
        }
    }
}

/// A bot's automations, in its folder.
#[derive(Debug, Clone)]
pub struct AutomationStore {
    dir: PathBuf,
}

impl AutomationStore {
    /// The automations of the bot whose folder is `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self) -> File {
        match durable::read_versioned::<File>(&self.dir.join("automations.json"), &[]) {
            Loaded::Read(file) => file,
            Loaded::Missing => File::default(),
            Loaded::SetAside(path) => {
                tracing::warn!("Couldn't read the automations and kept them as {}", path.display());
                File::default()
            }
        }
    }

    fn save(&self, mut file: File) -> std::io::Result<()> {
        file.version = VERSION;
        let json = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
        durable::write_atomic(&self.dir.join("automations.json"), &json)
    }

    pub fn list(&self) -> Vec<Automation> {
        self.file().items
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
        let mut file = self.file();
        file.next += 1;
        let automation = Automation {
            id: format!("a{}", file.next),
            name: name.trim().to_owned(),
            trigger,
            action,
            enabled: true,
            max_runs,
            runs: 0,
            last_run: None,
            created: now,
        };
        file.items.push(automation.clone());
        self.save(file)?;
        Ok(automation)
    }

    /// Changes automation `id`; false when there's none.
    pub fn update(&self, id: &str, change: impl FnOnce(&mut Automation)) -> std::io::Result<bool> {
        let mut file = self.file();
        let Some(automation) = file.items.iter_mut().find(|automation| automation.id == id) else {
            return Ok(false);
        };
        change(automation);
        self.save(file)?;
        Ok(true)
    }

    /// Turns every automation off, such as for a bot brought back from the trash.
    pub fn pause_all(&self) -> std::io::Result<()> {
        let mut file = self.file();
        if file.items.iter().all(|automation| !automation.enabled) {
            return Ok(());
        }
        for automation in &mut file.items {
            automation.enabled = false;
        }
        self.save(file)
    }

    pub fn remove(&self, id: &str) -> std::io::Result<bool> {
        let mut file = self.file();
        let before = file.items.len();
        file.items.retain(|automation| automation.id != id);
        if file.items.len() == before {
            return Ok(false);
        }
        self.save(file)?;
        Ok(true)
    }

    /// Notes that automation `id` ran at `at`, with what happened.
    pub fn record_run(&self, id: &str, at: i64, outcome: &str) -> std::io::Result<()> {
        self.update(id, |automation| {
            automation.runs += 1;
            automation.last_run = Some(at);
        })?;
        let path = self.dir.join("runs.jsonl");
        let mut lines = Vec::new();
        if !path.exists() {
            lines.push(serde_json::to_string(&RunsHeader { version: VERSION }).map_err(std::io::Error::other)?);
        }
        let run = Run { at, automation: id.to_owned(), outcome: outcome.to_owned() };
        lines.push(serde_json::to_string(&run).map_err(std::io::Error::other)?);
        durable::append_lines(&path, &lines)
    }

    /// The last `limit` runs, newest first.
    pub fn runs(&self, limit: usize) -> Vec<Run> {
        let text = std::fs::read_to_string(self.dir.join("runs.jsonl")).unwrap_or_default();
        let mut runs: Vec<Run> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        runs.reverse();
        runs.truncate(limit);
        runs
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
        ["files", "changed", project, pattern] => {
            Ok(AppEvent::FilesChanged { project: PathBuf::from(project), pattern: (*pattern).to_owned() })
        }
        _ => Err(format!(
            "'on {rest}' isn't an event: on worker finished, on task <status>, on review answered, or on files changed <project> <glob>"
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
            AppEvent::FilesChanged { project, pattern } => format!("on files changed {} {pattern}", project.display()),
        },
    }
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

/// The automations of the bot whose folder is `home`.
pub fn store_of(home: &Path) -> AutomationStore {
    AutomationStore::new(home.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc() -> TimeZone {
        TimeZone::UTC
    }

    fn at(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_second()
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
        let dir = tempfile::tempdir().unwrap();
        let store = AutomationStore::new(dir.path().to_path_buf());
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
    fn events_set_off_their_automations_but_not_in_a_loop() {
        let dir = tempfile::tempdir().unwrap();
        let store = AutomationStore::new(dir.path().to_path_buf());
        let trigger = parse_trigger("on files changed /p docs/**", &utc()).unwrap();
        let docs = store.add("docs", trigger, Action::Message { text: "Docs changed".into() }, None, 0).unwrap();
        let changed = |path: &str| AppEvent::FilesChanged { project: "/p".into(), pattern: path.into() };
        assert!(docs.fires_on(&changed("docs/guide/a.md"), 100));
        assert!(!docs.fires_on(&changed("src/a.rs"), 100));
        store.record_run(&docs.id, 100, "Sent").unwrap();
        assert!(!store.get(&docs.id).unwrap().fires_on(&changed("docs/a.md"), 120));
        assert!(store.get(&docs.id).unwrap().fires_on(&changed("docs/a.md"), 200));
    }

    #[test]
    fn globs_match_within_and_across_folders() {
        assert!(glob_matches("src/*.rs", "src/a.rs"));
        assert!(!glob_matches("src/*.rs", "src/ui/a.rs"));
        assert!(glob_matches("src/**/*.rs", "src/ui/a.rs"));
        assert!(glob_matches("src/**/*.rs", "src/a.rs"));
        assert!(glob_matches("**", "anything/at/all"));
    }
}
