//! The agents' plan usage in the app: kept in the data layer
//! (`ar_data::usage`), which everything reads (the status bar, Settings, the
//! threads paused by a limit), and kept up to date by each turn's updates and
//! by the agents' connectors on the sync engine ([`crate::connectors`]).

use std::collections::BTreeSet;
use std::path::Path;

use gpui::{App, AppContext as _, Context, Entity, Global};

use crate::clock::now;
use crate::connectors::AgentConnector;
use crate::data::{self, Live};
use ar_agents::usage::{UsageStatus, UsageUpdate};
use ar_agents::{AgentKind, DetectedAgent, Readiness};
use ar_tasks::routing::Vendor;

use crate::ui::workspace::Catalog;
use ar_data::usage::{self as stored, AgentUsage, ResetAttempt, UsageAction};
use ar_data::{Actor, Hub};
use ar_store::settings;
use ar_store::usage::UsageStore;

/// Every agent's usage, as last known; observe it to follow changes.
pub struct UsageBook {
    /// The usage as the data layer has it, copied from its live query as it changes.
    usage: Vec<AgentUsage>,
    agents: Vec<DetectedAgent>,
    /// The live query the copy comes from, kept running.
    _usage: Entity<Live<Vec<AgentUsage>>>,
    /// Made-up usage for screenshots, which reads don't change.
    frozen: bool,
    /// Whether the sync engine was started with the agents' connectors.
    engine_started: bool,
    expanded_resets: BTreeSet<AgentKind>,
}

struct GlobalBook(Entity<UsageBook>);

impl Global for GlobalBook {}

impl UsageBook {
    /// Starts keeping the usage of `agents`, from the data layer, and has
    /// their connectors read it again now.
    pub fn init(agents: Vec<DetectedAgent>, cx: &mut App) -> Entity<Self> {
        import(&data::hub(cx), &settings::usage_file(), &settings::data_dir());
        let book = Self::new_global(cx);
        book.update(cx, |book, cx| book.set_agents(agents, cx));
        book
    }

    /// The app's book, following the data layer, without the agents' connectors: for tests.
    #[cfg(test)]
    pub fn init_without_connectors(cx: &mut App) -> Entity<Self> {
        Self::new_global(cx)
    }

    fn new_global(cx: &mut App) -> Entity<Self> {
        let usage = Live::new(&[<AgentUsage as ar_data::Entity>::KIND], stored::all, cx);
        let book = cx.new(|cx| {
            cx.observe(&usage, |this: &mut Self, usage, cx| {
                if !this.frozen {
                    this.usage.clone_from(usage.read(cx).get());
                    cx.notify();
                }
            })
            .detach();
            Self {
                usage: usage.read(cx).get().clone(),
                agents: Vec::new(),
                _usage: usage.clone(),
                frozen: false,
                engine_started: false,
                expanded_resets: BTreeSet::new(),
            }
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

    /// Whether the agent's CLI doesn't answer usage reads.
    pub fn is_unsupported(&self, agent: AgentKind) -> bool {
        self.usage(agent).is_some_and(|usage| usage.unsupported)
    }

    /// Until when new tickets don't start on `agent`, after a thread moved
    /// away from it at its limit, if they don't.
    pub fn cooldown_until(&self, agent: AgentKind) -> Option<i64> {
        self.usage(agent).and_then(|usage| usage.cooldown_until)
    }

    /// Keeps new tickets off `agent` until `until` (Unix seconds).
    pub fn cool_down(&mut self, agent: AgentKind, until: i64, cx: &mut Context<Self>) {
        if !self.frozen {
            data::apply(Actor::App, UsageAction::Cooldown { agent, until }, cx);
        }
    }

    /// Why reading `agent`'s usage failed last, if it did.
    pub fn error(&self, agent: AgentKind) -> Option<&str> {
        self.usage(agent).and_then(|usage| usage.error.as_deref())
    }

    pub fn reset_attempt(&self, agent: AgentKind) -> Option<&ResetAttempt> {
        self.usage(agent).and_then(|usage| usage.reset_attempt.as_ref())
    }

    pub fn resets_expanded(&self, agent: AgentKind) -> bool {
        self.expanded_resets.contains(&agent)
    }

    pub fn toggle_resets(&mut self, agent: AgentKind, cx: &mut Context<Self>) {
        if !self.expanded_resets.remove(&agent) {
            self.expanded_resets.insert(agent);
        }
        cx.notify();
    }

    /// Takes in what `agent` said about its usage, such as during a turn.
    pub fn record(&mut self, agent: AgentKind, update: UsageUpdate, cx: &mut Context<Self>) {
        if !self.frozen {
            data::apply(Actor::Connector { name: stored::key(agent) }, UsageAction::Record { agent, update }, cx);
        }
    }

    /// Keeps the usage of `agents` only, the ones the user has on: the sync
    /// engine runs their connectors, which read their usage at once.
    pub fn set_agents(&mut self, agents: Vec<DetectedAgent>, cx: &mut Context<Self>) {
        let kinds = |agents: &[DetectedAgent]| agents.iter().map(|agent| agent.kind).collect::<Vec<_>>();
        // The engine runs from the start, with no agents too: the app's own connectors (git) are on it.
        if kinds(&agents) != kinds(&self.agents) || !self.engine_started {
            self.engine_started = true;
            let connectors = agents.clone();
            data::run_connectors(move || AgentConnector::all(connectors), cx);
        }
        self.agents = agents;
        cx.notify();
    }

    /// Asks the connector to read this agent's usage in the background.
    pub fn refresh(&mut self, agent: AgentKind, cx: &mut Context<Self>) {
        if self.frozen {
            return;
        }
        data::apply(Actor::App, UsageAction::Refresh { agent }, cx);
    }

    /// Shows `update` as `agent`'s usage, without saving it, for screenshots.
    #[cfg(debug_assertions)]
    fn test_status(&mut self, agent: AgentKind, update: UsageUpdate, cx: &mut Context<Self>) {
        let mut usage = self.usage(agent).cloned().unwrap_or_else(|| AgentUsage::new(agent));
        usage.status.apply(update, now());
        self.usage.retain(|known| known.status.agent != agent);
        self.usage.push(usage);
        self.usage.sort_by_key(|usage| usage.status.agent);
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

/// The agents of `kinds` (those on) a ticket naming none can be routed to:
/// those not signed out or too old as `catalog` has them, with their usage
/// and cooldown as the app's usage book has them.
pub fn vendors(kinds: impl IntoIterator<Item = AgentKind>, catalog: &Catalog, cx: &App) -> Vec<Vendor> {
    let book = UsageBook::global(cx);
    let book = book.as_ref().map(|book| book.read(cx));
    kinds
        .into_iter()
        .filter(|kind| {
            !matches!(catalog.readiness.get(kind), Some(Readiness::SignedOut { .. } | Readiness::Unsupported { .. }))
        })
        .map(|agent| Vendor {
            agent,
            usage: book.and_then(|book| book.status(agent)).cloned(),
            cooldown_until: book.and_then(|book| book.cooldown_until(agent)),
        })
        .collect()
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
