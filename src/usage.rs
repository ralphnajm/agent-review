//! The agents' plan usage in the app: the local copy everything reads (the
//! status bar, Settings, the threads paused by a limit), kept up to date by
//! each turn's updates and by reading every agent's usage in the background.

use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, Global, Task};

use crate::agents;
use crate::clock::now;
use ar_agents::usage::{UsageStatus, UsageUpdate};
use ar_agents::{AgentKind, DetectedAgent};
use ar_store::settings;
use ar_store::usage::{Usage, UsageStore};

/// How often every agent's usage is read again while the app is open.
const REFRESH: Duration = Duration::from_mins(5);
/// How often an agent with no plan data is read on schedule.
const QUIET: Duration = Duration::from_hours(1);
/// How long after a window resets its agent is asked again, so the agent has reset it too.
const AFTER_RESET: i64 = 15;

/// Every agent's usage, as last known; observe it to follow changes.
pub struct UsageBook {
    usage: Usage,
    store: UsageStore,
    agents: Vec<DetectedAgent>,
    /// The agents being read now.
    reading: Vec<AgentKind>,
    /// What went wrong reading each agent last, until a read works.
    errors: Vec<(AgentKind, String)>,
    /// The agents whose CLI doesn't answer usage reads (too old or too new).
    unsupported: Vec<AgentKind>,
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
    /// Starts keeping the usage of `agents`, from what's on disk, and reads it again now.
    pub fn init(agents: Vec<DetectedAgent>, cx: &mut App) -> Entity<Self> {
        let store = UsageStore::new(settings::usage_file());
        let book = cx.new(|cx| {
            let mut book = Self {
                usage: store.load(),
                store,
                agents,
                reading: Vec::new(),
                errors: Vec::new(),
                unsupported: Vec::new(),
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
        self.usage.get(agent)
    }

    /// The agents whose usage the app keeps, in order.
    pub fn agents(&self) -> impl Iterator<Item = AgentKind> + '_ {
        self.agents.iter().map(|agent| agent.kind)
    }

    pub fn is_reading(&self) -> bool {
        !self.reading.is_empty()
    }

    /// Why reading `agent`'s usage failed last, if it did.
    /// Whether the agent's CLI doesn't answer usage reads.
    pub fn is_unsupported(&self, agent: AgentKind) -> bool {
        self.unsupported.contains(&agent)
    }

    pub fn error(&self, agent: AgentKind) -> Option<&str> {
        self.errors.iter().find(|(kind, _)| *kind == agent).map(|(_, error)| error.as_str())
    }

    /// Takes in what `agent` said about its usage, such as during a turn.
    pub fn record(&mut self, agent: AgentKind, update: UsageUpdate, cx: &mut Context<Self>) {
        if self.frozen {
            return;
        }
        self.usage.record(agent, update, now());
        self.errors.retain(|(kind, _)| *kind != agent);
        self.save(cx);
        self.schedule(cx);
        cx.notify();
    }

    /// Writes the usage to disk, off the UI thread.
    fn save(&self, cx: &mut Context<Self>) {
        let (store, usage) = (self.store.clone(), self.usage.clone());
        cx.background_spawn(async move {
            if let Err(err) = store.save(&usage) {
                tracing::error!("Could not save the agents' usage: {err}");
            }
        })
        .detach();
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
                    this.unsupported.retain(|agent| *agent != kind);
                    match read {
                        Ok(Some(update)) => this.record(kind, update, cx),
                        // The CLI didn't answer the read: it doesn't support it.
                        Ok(None) => this.unsupported.push(kind),
                        Err(err) => {
                            tracing::warn!("Couldn't read {}'s usage: {err:#}", kind.name());
                            this.errors.retain(|(agent, _)| *agent != kind);
                            this.errors.push((kind, format!("{err:#}")));
                        }
                    }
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
        let reset = self.usage.all().iter().filter_map(|status| status.next_reset(now)).min();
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
        self.usage.record(agent, update, now());
        self.timer = None;
        cx.notify();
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
