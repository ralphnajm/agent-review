//! Bots' automations at work: their tools, the scheduler that runs them
//! while the app is open, the app events that set them off, and what a run
//! does (a message to the bot, or a task it makes).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use gpui::Context;
use jiff::tz::TimeZone;
use serde_json::Value;

use super::workspace::WorkspaceView;
use crate::clock::now;
use ar_agents::delivery::Origin;
use ar_store::automations::{
    Action, AppEvent, Automation, AutomationAction, AutomationStore, Trigger, check_action, describe_trigger,
    parse_trigger, script_path,
};
use ar_store::bots::Bot;
use ar_tasks::history::Change;
use ar_tasks::{Actor, Applied, NewTask, Op, Role, ThreadRef};

/// Which bots just got paused and which resumed, going from `before` to `now`.
fn pause_changes(before: &HashSet<String>, now: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    let mut newly: Vec<String> = now.difference(before).cloned().collect();
    let mut resumed: Vec<String> = before.difference(now).cloned().collect();
    newly.sort();
    resumed.sort();
    (newly, resumed)
}

/// How often the scheduler looks for automations to run.
const TICK: Duration = Duration::from_secs(20);

impl WorkspaceView {
    pub(super) fn automations_of(&self, bot: &Bot) -> AutomationStore {
        self.bot_store.automations(&bot.id)
    }

    /// Starts the scheduler: every tick, the automations due run, and the
    /// bots' repos are looked at for changed files.
    pub(super) fn start_scheduler(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, Self::tick_automations).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn tick_automations(&mut self, cx: &mut Context<Self>) {
        let (zone, at) = (TimeZone::system(), now());
        self.sync_bot_pauses(cx);
        for bot in self.bots.clone() {
            for automation in self.automations_of(&bot).list() {
                // A paused bot's scripts wait: they stay due, and run once it resumes (not missed).
                if matches!(automation.action, Action::RunScript { .. })
                    && automation.due(at, &zone)
                    && self.bot_paused(&bot, cx)
                {
                    continue;
                }
                // A time that came while the app was closed runs now, saying it's late.
                if automation.due(at, &zone) {
                    self.run_automation(&bot, &automation, automation.late(at, &zone), cx);
                }
            }
        }
        self.watch_files(cx);
        // An open bot's Upcoming says how long until each run.
        if self.open_bot_id.is_some() {
            cx.notify();
        }
    }

    /// Sets off the automations that wait for files changing in their repo.
    fn watch_files(&mut self, cx: &mut Context<Self>) {
        let mut watched: Vec<PathBuf> = Vec::new();
        for bot in &self.bots {
            for automation in self.automations_of(bot).list() {
                if let Trigger::On { event: AppEvent::FilesChanged { repo, .. } } = &automation.trigger
                    && !watched.contains(repo)
                {
                    watched.push(repo.clone());
                }
            }
        }
        let mut folders = Vec::with_capacity(watched.len());
        for repo in watched {
            let folder = self.folder(&repo, cx);
            folders.push(folder.clone());
            let changed: Vec<String> = folder.read(cx).changes.files.iter().map(|file| file.path.clone()).collect();
            let before = self.seen_changes.insert(repo.clone(), changed.clone());
            // The first look only notes what's there.
            let Some(before) = before else { continue };
            for path in changed.iter().filter(|path| !before.contains(path)) {
                self.automation_event(&AppEvent::FilesChanged { repo: repo.clone(), pattern: path.clone() }, None, cx);
            }
        }
        // Folders no automation watches any more go once nothing else uses them.
        self.watched_folders = folders;
    }

    /// Sets off the automations `event` matches: those of the bot `of`, or of every bot.
    pub(super) fn automation_event(&mut self, event: &AppEvent, of: Option<&str>, cx: &mut Context<Self>) {
        let at = now();
        for bot in self.bots.clone() {
            if of.is_some_and(|of| of != bot.id) {
                continue;
            }
            for automation in self.automations_of(&bot).list() {
                if automation.fires_on(event, at) {
                    self.run_automation(&bot, &automation, None, cx);
                }
            }
        }
    }

    /// The automation events in what changed in the tasks: the bots' tasks
    /// moving, and the reviews they asked for being answered.
    pub(super) fn automation_events_from(&mut self, applied: &Applied, cx: &mut Context<Self>) {
        let mut events = Vec::new();
        for (id, entry) in &applied.entries {
            let Some(task) = self.tasks.tasks().get(*id) else { continue };
            let Actor::Bot { id: bot } = &task.created_by else { continue };
            if let Change::Status { to, .. } = &entry.change {
                events
                    .push((AppEvent::TaskStatus { status: ar_tools::tasks::status_name(*to).to_owned() }, bot.clone()));
            }
        }
        for (id, _, news) in &applied.reviews {
            let Some(review) = self.tasks.tasks().review(*id) else { continue };
            if let (Actor::Bot { id: bot }, ar_tasks::review::ReviewNews::Answered { .. }) = (&review.created_by, news)
            {
                events.push((AppEvent::ReviewAnswered, bot.clone()));
            }
        }
        for (event, bot) in events {
            self.automation_event(&event, Some(&bot), cx);
        }
    }

    /// A thread working on a bot's task ended its turn.
    pub(super) fn worker_finished(&mut self, thread: &ThreadRef, cx: &mut Context<Self>) {
        let bot = match self.tasks.tasks().executed_by(thread).map(|task| &task.created_by) {
            Some(Actor::Bot { id }) => id.clone(),
            _ => return,
        };
        self.automation_event(&AppEvent::WorkerFinished, Some(&bot), cx);
    }

    /// Runs `automation` of `bot` now, and notes the run; `late` is the
    /// time it was set for, when that came while the app was closed.
    pub(super) fn run_automation(
        &mut self,
        bot: &Bot,
        automation: &Automation,
        late: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let (zone, at) = (TimeZone::system(), now());
        if matches!(automation.action, Action::RunScript { .. }) {
            self.run_script(bot, automation, at, cx);
            return;
        }
        let mut outcome = match &automation.action {
            Action::Message { text } => {
                let runner = self.bot_runner(bot, cx);
                let message = automation.run_message(&format!(": {text}"), late, at, &zone);
                runner.update(cx, |runner, cx| runner.deliver(message, Origin::App, cx));
                "Sent".to_owned()
            }
            Action::CreateTask { title, purpose, repo } => {
                let role = Role::Bot { id: bot.id.clone() };
                let new = NewTask {
                    title: title.clone(),
                    purpose: purpose.clone(),
                    // The repo the automation names; a bot belongs to none.
                    repo: repo.clone(),
                    ready: true,
                    ..NewTask::default()
                };
                match self.apply_task(&role, Op::Create(new), cx) {
                    Ok(applied) => {
                        let made = applied.created.map_or_else(String::new, |id| id.to_string());
                        let runner = self.bot_runner(bot, cx);
                        let message = automation.run_message(&format!(" made task {made}: {title}"), late, at, &zone);
                        runner.update(cx, |runner, cx| runner.deliver(message, Origin::App, cx));
                        format!("Made {made}")
                    }
                    Err(err) => format!("Couldn't make the task: {err}"),
                }
            }
            Action::RunScript { .. } => unreachable!("a script's run is started by run_script"),
        };
        if late.is_some() {
            outcome.push_str(", late");
        }
        if let Err(err) = self.automations_of(bot).record_run(&automation.id, at, &outcome) {
            tracing::error!("Could not note the run of {}: {err}", automation.id);
        }
        tracing::info!(bot = %bot.id, automation = %automation.id, %outcome, "Automation ran");
        cx.notify();
    }

    /// Starts the script of `automation` as a process of `bot`. The data layer counts the run and
    /// queues the start; the processes connector starts it (off this thread) and its end records how
    /// it went as the run, and for a failure tells the bot (`tell_script_failures`).
    fn run_script(&mut self, bot: &Bot, automation: &Automation, at: i64, cx: &mut Context<Self>) {
        // A paused bot's scripts don't run: this one waits for it to resume, and isn't counted.
        if self.bot_paused(bot, cx) {
            let held = (bot.id.clone(), automation.id.clone());
            if !self.held_runs.contains(&held) {
                tracing::info!(bot = %bot.id, automation = %automation.id, "Held a script run: its bot is paused");
                self.held_runs.push(held);
            }
            cx.notify();
            return;
        }
        let action = AutomationAction::RunScript {
            bot: bot.id.clone(),
            id: automation.id.clone(),
            at,
            thread: bot.thread.clone(),
            home: self.bot_store.home(&bot.id),
        };
        match crate::data::database().apply(&ar_data::Actor::App, &action) {
            Ok(_) => tracing::info!(bot = %bot.id, automation = %automation.id, "Automation started a script"),
            Err(err) => {
                tracing::error!(bot = %bot.id, automation = %automation.id, "Could not start a script: {err}");
                let outcome = format!("Couldn't start: {err}");
                // Over the limit of runs at once: the bot hears of it once a minute, not each time.
                if err.to_string().contains("at once") && crate::bot_keys::limit_notice_due(&bot.id) {
                    self.tell_limit(&bot.id, &err.to_string(), cx);
                }
                if let Err(err) = self.automations_of(bot).record_run(&automation.id, at, &outcome) {
                    tracing::error!("Could not note the run of {}: {err}", automation.id);
                }
            }
        }
        cx.notify();
    }

    /// Whether `bot`'s thread is paused (by its agent's usage limit or by someone).
    fn bot_paused(&mut self, bot: &Bot, cx: &mut Context<Self>) -> bool {
        self.bot_runner(bot, cx).read(cx).pause().is_some()
    }

    /// Follows which bots are paused. Pausing stops the bot's running scripts and holds its key (calls
    /// with it are refused); resuming gives the key back and starts the script runs that waited.
    /// Compares sets of ids, and touches the store only when a bot's pause changed.
    pub(super) fn sync_bot_pauses(&mut self, cx: &mut Context<Self>) {
        let paused: HashSet<String> = self
            .bots
            .iter()
            .filter(|bot| self.runners.get(&bot.thread).is_some_and(|runner| runner.read(cx).pause().is_some()))
            .map(|bot| bot.id.clone())
            .collect();
        let (newly, resumed) = pause_changes(&self.paused_bots, &paused);
        if newly.is_empty() && resumed.is_empty() {
            return;
        }
        self.paused_bots = paused;
        for bot in newly {
            tracing::info!(bot, "A bot is paused: stopping its scripts");
            crate::bot_keys::suspend(&bot);
            Self::stop_scripts(&bot, ar_store::processes::Stopped::BotPaused);
        }
        for bot in resumed {
            tracing::info!(bot, "A bot resumed: its held scripts start");
            crate::bot_keys::resume(&bot);
            let (mine, rest): (Vec<_>, Vec<_>) =
                std::mem::take(&mut self.held_runs).into_iter().partition(|(of, _)| *of == bot);
            self.held_runs = rest;
            let Some(found) = self.bots.iter().find(|found| found.id == bot).cloned() else { continue };
            let at = now();
            for (_, id) in mine {
                if let Some(automation) = self.automations_of(&found).list().into_iter().find(|a| a.id == id) {
                    self.run_script(&found, &automation, at, cx);
                }
            }
        }
        cx.notify();
    }

    /// Stops the running scripts of `bot`, for `why`.
    pub(super) fn stop_scripts(bot: &str, why: ar_store::processes::Stopped) {
        let action = ar_store::processes::ProcessAction::StopScripts { bot: bot.to_owned(), why };
        if let Err(err) = crate::data::database().apply(&ar_data::Actor::App, &action) {
            tracing::error!("Could not stop the scripts of {bot}: {err}");
        }
    }

    /// Tells `bot` it hit a limit of its scripts (the caller keeps this to once a minute).
    pub(super) fn tell_limit(&mut self, bot: &str, text: &str, cx: &mut Context<Self>) {
        let notice = ar_agents::delivery::BotNotice {
            group: "script limits".into(),
            origin: Origin::App,
            card: ar_agents::delivery::MessageCard {
                title: "Your scripts hit a limit".into(),
                text: text.to_owned(),
                source: None,
            },
            kind: ar_agents::delivery::NoticeKind::Message(format!("Your scripts hit a limit: {text}")),
        };
        self.queue_bot_notice(bot, notice, cx);
    }

    /// Tells each bot of the scripts that failed (a non-zero exit, a timeout, a start that failed),
    /// once: the notice is noted as told in the data, so none comes twice, nor is lost to a restart.
    pub(super) fn tell_script_failures(&mut self, cx: &mut Context<Self>) {
        let hub = crate::data::database();
        let pending = hub.read(ar_store::automations::pending_notices).unwrap_or_default();
        for (bot, process, text) in pending {
            let Some(found) = self.bots.iter().find(|found| found.id == bot).cloned() else { continue };
            let label = text.split(" failed").next().unwrap_or_default().to_owned();
            let notice = ar_agents::delivery::BotNotice {
                group: format!("script: {label}"),
                origin: Origin::App,
                card: ar_agents::delivery::MessageCard {
                    title: format!("{label} failed"),
                    text: text.clone(),
                    source: None,
                },
                kind: ar_agents::delivery::NoticeKind::Message(text),
            };
            self.queue_bot_notice(&bot, notice, cx);
            let told = AutomationAction::Noticed { bot: found.id, process };
            if let Err(err) = hub.apply(&ar_data::Actor::App, &told) {
                tracing::error!("Could not note a script's failure as told: {err}");
            }
        }
    }

    /// Carries out the automation tool `tool` for `bot`; what the tool answers.
    pub(super) fn automation_tool(
        &mut self,
        bot: &Bot,
        tool: &str,
        arguments: &Value,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let store = self.automations_of(bot);
        let zone = TimeZone::system();
        let text =
            |key: &str| arguments.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
        let id = || text("id").ok_or("Give the automation's id, such as a2");
        let failed = |err: std::io::Error| format!("Couldn't save the automations: {err}");
        let action = |current: Option<&Action>| -> Result<Option<Action>, String> {
            if let Some(task) = arguments.get("task").filter(|task| task.is_object()) {
                let field = |key: &str| task.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_owned();
                let title = field("title");
                if title.is_empty() {
                    return Err("A task needs a title".into());
                }
                let repo = Some(field("repo")).filter(|repo| !repo.is_empty()).map(PathBuf::from);
                return Ok(Some(Action::CreateTask { title, purpose: field("purpose"), repo }));
            }
            if let Some(script) = arguments.get("script").filter(|script| script.is_object()) {
                let path = script.get("path").and_then(Value::as_str).unwrap_or_default();
                let args = match script.get("args") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(args)) => args
                        .iter()
                        .map(|arg| arg.as_str().map(str::to_owned).ok_or("A script's args are strings"))
                        .collect::<Result<_, _>>()?,
                    Some(_) => return Err("A script's args are a list of strings".into()),
                };
                let timeout_minutes = match script.get("timeout_minutes") {
                    None | Some(Value::Null) => None,
                    Some(minutes) => Some(
                        minutes
                            .as_u64()
                            .and_then(|minutes| u32::try_from(minutes).ok())
                            .ok_or("A script's timeout_minutes is a whole number of minutes")?,
                    ),
                };
                let action = Action::RunScript { script: script_path(path)?, args, timeout_minutes };
                check_action(&action)?;
                return Ok(Some(action));
            }
            Ok(text("message").map(|text| Action::Message { text: text.to_owned() }).or_else(|| current.cloned()))
        };
        let max_runs = arguments.get("max_runs").and_then(Value::as_u64).and_then(|runs| u32::try_from(runs).ok());
        match tool {
            "automation_create" => {
                let name = text("name").ok_or("Give it a name")?;
                let trigger = parse_trigger(text("trigger").ok_or("Say when it runs")?, &zone)?;
                let action = action(None)?.ok_or("Say what it does: a message, a task or a script")?;
                let made = store.add(name, trigger, action, max_runs, now()).map_err(failed)?;
                cx.notify();
                Ok(format!("Made {}", line(&made, &zone)))
            }
            "automation_list" => {
                let list = store.list();
                if list.is_empty() {
                    return Ok("No automations".into());
                }
                Ok(list.iter().map(|automation| line(automation, &zone)).collect::<Vec<_>>().join("\n"))
            }
            "automation_update" => {
                let id = id()?;
                let current = store.get(id).ok_or(format!("There's no automation {id}"))?;
                let trigger = text("trigger").map(|spec| parse_trigger(spec, &zone)).transpose()?;
                let action = action(Some(&current.action))?;
                let name = text("name").map(str::to_owned);
                store
                    .update(id, |automation| {
                        if let Some(name) = name {
                            automation.name = name;
                        }
                        if let Some(trigger) = trigger {
                            automation.trigger = trigger;
                        }
                        if let Some(action) = action {
                            automation.action = action;
                        }
                        if max_runs.is_some() {
                            automation.max_runs = max_runs;
                        }
                    })
                    .map_err(failed)?;
                cx.notify();
                Ok(format!("Changed {}", line(&store.get(id).unwrap_or(current), &zone)))
            }
            "automation_pause" => {
                let id = id()?;
                let paused = arguments.get("paused").and_then(Value::as_bool).unwrap_or(true);
                if !store.update(id, |automation| automation.enabled = !paused).map_err(failed)? {
                    return Err(format!("There's no automation {id}"));
                }
                cx.notify();
                Ok(format!("{} {id}", if paused { "Paused" } else { "Resumed" }))
            }
            "automation_delete" => {
                let id = id()?;
                if !store.remove(id).map_err(failed)? {
                    return Err(format!("There's no automation {id}"));
                }
                cx.notify();
                Ok(format!("Deleted {id}"))
            }
            _ => Err(format!("There's no tool {tool}")),
        }
    }
}

/// An automation in a line, for the bot.
fn line(automation: &Automation, zone: &TimeZone) -> String {
    let next = automation
        .next_run(now(), zone)
        .and_then(|at| jiff::Timestamp::from_second(at).ok())
        .map_or_default(|at| format!(", next {}", at.to_zoned_datetime(zone.clone()).strftime("%Y-%m-%d %H:%M")));
    let what = match &automation.action {
        Action::Message { text } => format!("message: {text}"),
        Action::CreateTask { title, .. } => format!("task: {title}"),
        Action::RunScript { args, .. } => {
            let label = automation.action.script_label().unwrap_or_default();
            format!("script: {}", std::iter::once(label).chain(args.iter().cloned()).collect::<Vec<_>>().join(" "))
        }
    };
    format!(
        "{} {}: {}, {}{}, ran {}{}{}",
        automation.id,
        automation.name,
        describe_trigger(&automation.trigger, zone),
        what,
        if automation.enabled { "" } else { " (paused)" },
        automation.runs,
        automation.max_runs.map_or_else(String::new, |max| format!(" of {max}")),
        next,
    )
}

/// What changed in each repo last time the bots' file watchers looked.
pub type SeenChanges = HashMap<PathBuf, Vec<String>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn only_the_bots_whose_pause_changed_are_stopped_or_resumed() {
        assert_eq!(pause_changes(&set(&[]), &set(&[])), (vec![], vec![]));
        assert_eq!(pause_changes(&set(&["a"]), &set(&["a"])), (vec![], vec![]));
        let (newly, resumed) = pause_changes(&set(&["a", "b"]), &set(&["b", "c"]));
        assert_eq!((newly, resumed), (vec!["c".to_owned()], vec!["a".to_owned()]));
    }
}
