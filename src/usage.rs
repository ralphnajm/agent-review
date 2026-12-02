//! The agents' plan usage in the app: kept in the data layer
//! (`ar_data::usage`), which everything reads (the status bar, Settings, the
//! threads paused by a limit), and kept up to date by each turn's updates and
//! by reading every agent's usage in the background.

use std::path::Path;
use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, Global, Task};

use crate::agents;
use crate::clock::now;
use crate::data::{self, Live};
use ar_agents::usage::{UsageStatus, UsageUpdate};
use ar_agents::{AgentKind, DetectedAgent};
use ar_data::usage::{self as stored, AgentUsage, UsageAction};
use ar_data::{Actor, Hub};
use ar_store::settings;
use ar_store::usage::UsageStore;

/// How often every agent's usage is read again while the app is open.
const REFRESH: Duration = Duration::from_mins(5);
/// How often an agent with no plan data is read on schedule.
const QUIET: Duration = Duration::from_hours(1);
/// How long after a window resets its agent is asked again, so the agent has reset it too.
const AFTER_RESET: i64 = 15;

/// Every agent's usage, as last known; observe it to follow changes.
pub struct UsageBook {
    /// The usage as the data layer has it, copied from the data layer's live query as it changes.
    usage: Vec<AgentUsage>,
    _live: Entity<Live<Vec<AgentUsage>>>,
    agents: Vec<DetectedAgent>,
    /// The agents being read now.
    reading: Vec<AgentKind>,
    /// The agents with no plan data (such as signed in with an API key), and
    /// when their usage is read again on schedule: hourly, not every few minutes.
    quiet_until: Vec<(AgentKind, i64)>,
    /// Reads every agent again at the next refresh, or reset.
    timer: Option<Task<()>>,
    /// Made-up usage for screenshots, which reads don't change.
    frozen: bool,
}

struct GlobalBook(Entity<UsageBook>);

impl Global for GlobalBook {}

impl UsageBook {
    /// Starts keeping the usage of `agents`, from the data layer, and reads it again now.
    pub fn init(agents: Vec<DetectedAgent>, cx: &mut App) -> Entity<Self> {
        import(&data::hub(cx), &settings::usage_file(), &settings::data_dir());
        let live = Live::new(&[<AgentUsage as ar_data::Entity>::KIND], stored::all, cx);
        let book = cx.new(|cx| {
            cx.observe(&live, |this: &mut Self, live, cx| {
                if this.frozen {
                    return;
                }
                this.usage = live.read(cx).get().clone();
                this.schedule(cx);
                cx.notify();
            })
            .detach();
            let mut book = Self {
                usage: live.read(cx).get().clone(),
                _live: live.clone(),
                agents,
                reading: Vec::new(),
                quiet_until: Vec::new(),
                timer: None,
                frozen: false,
            };
            book.refresh(cx);
            book
        });
        cx.set_global(GlobalBook(book.clone()));
        book
    }

    /// The app's book, once [`Self::init`] made it.
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalBook>().map(|global| global.0.clone())
    }

    /// What's known of `agent`'s usage.
    pub fn status(&self, agent: AgentKind) -> Option<&UsageStatus> {
        self.usage(agent).map(|usage| &usage.status)
    }

    fn usage(&self, agent: AgentKind) -> Option<&AgentUsage> {
        self.usage.iter().find(|usage| usage.status.agent == agent)
    }

    /// The agents whose usage the app keeps, in order.
    pub fn agents(&self) -> impl Iterator<Item = AgentKind> + '_ {
        self.agents.iter().map(|agent| agent.kind)
    }

    pub fn is_reading(&self) -> bool {
        !self.reading.is_empty()
    }

    /// Whether the agent's CLI doesn't answer usage reads.
    pub fn is_unsupported(&self, agent: AgentKind) -> bool {
        self.usage(agent).is_some_and(|usage| usage.unsupported)
    }

    /// Why reading `agent`'s usage failed last, if it did.
    pub fn error(&self, agent: AgentKind) -> Option<&str> {
        self.usage(agent).and_then(|usage| usage.error.as_deref())
    }

    /// Takes in what `agent` said about its usage, such as during a turn.
    pub fn record(&mut self, agent: AgentKind, update: UsageUpdate, cx: &mut Context<Self>) {
        self.write(agent, UsageAction::Record { agent, update }, cx);
    }

    /// Writes `action` to the data layer, for `agent`'s connector; the book
    /// hears it back through its live query.
    fn write(&self, agent: AgentKind, action: UsageAction, cx: &mut Context<Self>) {
        if self.frozen {
            return;
        }
        data::apply(Actor::Connector { name: stored::key(agent) }, action, cx);
    }

    /// Keeps the usage of `agents` only: the ones the user has on.
    pub fn set_agents(&mut self, agents: Vec<DetectedAgent>, cx: &mut Context<Self>) {
        let added = agents.iter().any(|agent| !self.agents.iter().any(|known| known.kind == agent.kind));
        self.agents = agents;
        if added {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// Reads every agent's usage again, in the background (the user asked).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.read(true, cx);
    }

    /// Reads the agents' usage that's due: those with no plan data only hourly.
    fn refresh_due(&mut self, cx: &mut Context<Self>) {
        self.read(false, cx);
    }

    fn read(&mut self, all: bool, cx: &mut Context<Self>) {
        let now = now();
        for agent in self.agents.clone() {
            if self.reading.contains(&agent.kind) {
                continue;
            }
            let quiet = self.quiet_until.iter().any(|(kind, until)| *kind == agent.kind && *until > now);
            if quiet && !all {
                continue;
            }
            let Some(adapter) = agents::adapter(agent.kind) else { continue };
            self.reading.push(agent.kind);
            cx.spawn(async move |this, cx| {
                let kind = agent.kind;
                let read = cx.background_spawn(async move { adapter.usage(&agent) }).await;
                let _ = this.update(cx, |this, cx| {
                    this.reading.retain(|reading| *reading != kind);
                    // No plan data, or no answer at all: read again on schedule only hourly.
                    let no_data =
                        matches!(&read, Ok(None)) || matches!(&read, Ok(Some(update)) if update.windows.is_empty());
                    this.quiet_until.retain(|(agent, _)| *agent != kind);
                    if no_data {
                        this.quiet_until.push((kind, now + QUIET.as_secs().cast_signed()));
                    }
                    let action = match read {
                        Ok(Some(update)) => UsageAction::Record { agent: kind, update },
                        // The CLI didn't answer the read: it doesn't support it.
                        Ok(None) => UsageAction::Unsupported { agent: kind },
                        Err(err) => {
                            tracing::warn!("Couldn't read {}'s usage: {err:#}", kind.name());
                            UsageAction::ReadFailed { agent: kind, error: format!("{err:#}") }
                        }
                    };
                    this.write(kind, action, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        self.schedule(cx);
        cx.notify();
    }

    /// Reads again at the next refresh, or just after a window resets if that's sooner.
    fn schedule(&mut self, cx: &mut Context<Self>) {
        let now = now();
        let reset = self.usage.iter().filter_map(|usage| usage.status.next_reset(now)).min();
        let refresh = i64::try_from(REFRESH.as_secs()).unwrap_or(i64::MAX);
        let wait = reset.map_or(refresh, |reset| (reset - now + AFTER_RESET).clamp(1, refresh));
        let wait = Duration::from_secs(u64::try_from(wait).unwrap_or(1));
        self.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, Self::refresh_due);
        }));
    }

    /// Shows `update` as `agent`'s usage, without saving it, for screenshots.
    #[cfg(debug_assertions)]
    fn test_status(&mut self, agent: AgentKind, update: UsageUpdate, cx: &mut Context<Self>) {
        let mut usage = self.usage(agent).cloned().unwrap_or(AgentUsage {
            status: UsageStatus::new(agent),
            error: None,
            unsupported: false,
        });
        usage.status.apply(update, now());
        self.usage.retain(|known| known.status.agent != agent);
        self.usage.push(usage);
        self.usage.sort_by_key(|usage| usage.status.agent);
        self.timer = None;
        cx.notify();
    }
}

/// Brings in the usage `file` (`usage.json`) kept, once, after copying it to
/// `backup-<date>/` in `data_dir`; the file itself is left as it was.
fn import(hub: &Hub, file: &Path, data_dir: &Path) {
    if hub.read(stored::imported).unwrap_or(true) {
        return;
    }
    if file.exists() {
        let date =
            jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d").to_string();
        let backup = data_dir.join(format!("backup-{date}"));
        let copied = std::fs::create_dir_all(&backup).and_then(|()| std::fs::copy(file, backup.join("usage.json")));
        if let Err(err) = copied {
            tracing::error!("Could not back up {}, so it's not imported: {err}", file.display());
            return;
        }
    }
    let statuses = UsageStore::new(file.to_path_buf()).load().all().to_vec();
    match hub.apply(&Actor::App, &UsageAction::Import(statuses)) {
        Ok(_) => tracing::info!("Imported the agents' usage into the data layer"),
        Err(err) => tracing::error!("Could not import the agents' usage: {err}"),
    }
}

/// Made-up usage for screenshots: Claude Code with room, Codex limited.
#[cfg(debug_assertions)]
pub fn test_usage(cx: &mut App) {
    use ar_agents::usage::{Credits, UsageWindow};
    let Some(book) = UsageBook::global(cx) else { return };
    let now = now();
    let window = |id: &str, label: &str, used, reset| UsageWindow {
        id: id.into(),
        label: label.into(),
        used_percent: used,
        resets_at: Some(now + reset),
    };
    let claude = UsageUpdate {
        plan: Some("team".into()),
        windows: vec![
            window("five_hour", "5-hour", 44., 2 * 3600 + 10 * 60),
            window("seven_day", "Weekly", 31., 3 * 86_400 + 4 * 3600),
            window("model:Fable", "Weekly Fable", 22., 3 * 86_400 + 4 * 3600),
        ],
        complete: true,
        limited: Some(false),
        credits: Some(Credits {
            enabled: true,
            used: Some(10.97),
            limit: Some(20.),
            currency: Some("USD".into()),
            used_percent: Some(54.85),
            ..Credits::default()
        }),
        ..UsageUpdate::default()
    };
    let codex = UsageUpdate {
        plan: Some("team".into()),
        windows: vec![window("primary", "5-hour", 100., 47 * 60), window("secondary", "Weekly", 26., 5 * 86_400)],
        complete: true,
        limited: Some(true),
        reason: Some("Your workspace is out of credits.".into()),
        ..UsageUpdate::default()
    };
    book.update(cx, |book, cx| {
        book.test_status(AgentKind::Claude, claude, cx);
        book.test_status(AgentKind::Codex, codex, cx);
        book.frozen = true;
    });
}

/// When `at` (Unix seconds) is, in the user's time zone, as briefly as
/// `now` allows: `16:40` today, `Thu 16:40` this week, `Dec 3 16:40` after.
pub fn clock_time(at: i64, now: i64) -> String {
    let zone = jiff::tz::TimeZone::system();
    let (Ok(stamp), Ok(today)) = (jiff::Timestamp::from_second(at), jiff::Timestamp::from_second(now)) else {
        return String::new();
    };
    let (stamp, today) = (stamp.to_zoned_datetime(zone.clone()), today.to_zoned_datetime(zone));
    let format = if stamp.date() == today.date() {
        "%H:%M"
    } else if (at - now).abs() < 6 * 86_400 {
        "%a %H:%M"
    } else {
        "%b %-d %H:%M"
    };
    stamp.strftime(format).to_string()
}

/// A span of `seconds` in words: `2h 10m`, `3d 4h`, `5m`, `<1m`.
pub fn span(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => "<1m".to_owned(),
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, minutes) => format!("{hours}h {minutes}m"),
        (days, hours, _) => format!("{days}d {hours}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_json_is_imported_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("usage.json");
        let mut usage = ar_store::usage::Usage::default();
        usage.record(AgentKind::Claude, UsageUpdate { plan: Some("team".into()), ..UsageUpdate::default() }, 10);
        UsageStore::new(file.clone()).save(&usage).unwrap();
        let before = std::fs::read(&file).unwrap();
        let hub = Hub::in_memory().unwrap();
        import(&hub, &file, dir.path());
        let all = hub.read(stored::all).unwrap();
        assert_eq!(all[0].status.plan.as_deref(), Some("team"));
        assert_eq!(std::fs::read(&file).unwrap(), before);
        let backups: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|entry| entry.path()).collect();
        assert!(backups.iter().any(|path| path.join("usage.json").is_file()));
        // A later change to the file isn't imported again.
        std::fs::remove_file(&file).unwrap();
        import(&hub, &file, dir.path());
        assert_eq!(hub.read(stored::all).unwrap().len(), 1);
    }

    #[test]
    fn spans_read_briefly() {
        assert_eq!(span(30), "<1m");
        assert_eq!(span(5 * 60), "5m");
        assert_eq!(span(2 * 3600 + 10 * 60 + 5), "2h 10m");
        assert_eq!(span(3 * 86_400 + 4 * 3600), "3d 4h");
        assert_eq!(span(-10), "<1m");
    }

    #[test]
    fn times_today_show_only_the_clock() {
        let now = 1_796_131_652;
        assert_eq!(clock_time(now, now).len(), 5);
        assert!(clock_time(now + 3 * 86_400, now).contains(' '));
    }
}
