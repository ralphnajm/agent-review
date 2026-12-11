//! Bots' automations at work: their tools, the scheduler that runs them
//! while the app is open, the app events that set them off, and what a run
//! does (a message to the bot, or a task it makes).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use gpui::Context;
use jiff::tz::TimeZone;
use serde_json::Value;

use super::workspace::WorkspaceView;
use crate::clock::now;
use ar_agents::delivery::Origin;
use ar_store::automations::{Action, AppEvent, Automation, AutomationStore, Trigger, describe_trigger, parse_trigger};
use ar_store::bots::Bot;
use ar_tasks::history::Change;
use ar_tasks::{Actor, Applied, NewTask, Op, Role, ThreadRef};

/// How often the scheduler looks for automations to run.
const TICK: Duration = Duration::from_secs(20);

impl WorkspaceView {
    pub(super) fn automations_of(&self, bot: &Bot) -> AutomationStore {
        self.bot_store.automations(&bot.id)
    }

    /// Starts the scheduler: every tick, the automations due run, and the
    /// bots' projects are looked at for changed files.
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
        for bot in self.bots.clone() {
            for automation in self.automations_of(&bot).list() {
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

    /// Sets off the automations that wait for files changing in their project.
    fn watch_files(&mut self, cx: &mut Context<Self>) {
        let mut watched: Vec<PathBuf> = Vec::new();
        for bot in &self.bots {
            for automation in self.automations_of(bot).list() {
                if let Trigger::On { event: AppEvent::FilesChanged { project, .. } } = &automation.trigger
                    && !watched.contains(project)
                {
                    watched.push(project.clone());
                }
            }
        }
        let mut folders = Vec::with_capacity(watched.len());
        for project in watched {
            let folder = self.folder(&project, cx);
            folders.push(folder.clone());
            let changed: Vec<String> = folder.read(cx).changes.files.iter().map(|file| file.path.clone()).collect();
            let before = self.seen_changes.insert(project.clone(), changed.clone());
            // The first look only notes what's there.
            let Some(before) = before else { continue };
            for path in changed.iter().filter(|path| !before.contains(path)) {
                self.automation_event(
                    &AppEvent::FilesChanged { project: project.clone(), pattern: path.clone() },
                    None,
                    cx,
                );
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
                // TODO(AH-239): drop the `project` fallback one release after the rename; like the
                // tools', it's read as `repo` only when it's an absolute path.
                let repo = Some(field("repo"))
                    .filter(|repo| !repo.is_empty())
                    .or_else(|| Some(field("project")).filter(|path| std::path::Path::new(path).is_absolute()))
                    .map(PathBuf::from);
                return Ok(Some(Action::CreateTask { title, purpose: field("purpose"), repo }));
            }
            Ok(text("message").map(|text| Action::Message { text: text.to_owned() }).or_else(|| current.cloned()))
        };
        let max_runs = arguments.get("max_runs").and_then(Value::as_u64).and_then(|runs| u32::try_from(runs).ok());
        match tool {
            "automation_create" => {
                let name = text("name").ok_or("Give it a name")?;
                let trigger = parse_trigger(text("trigger").ok_or("Say when it runs")?, &zone)?;
                let action = action(None)?.ok_or("Say what it does: a message, or a task")?;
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

/// What changed in each project last time the bots' file watchers looked.
pub type SeenChanges = HashMap<PathBuf, Vec<String>>;
