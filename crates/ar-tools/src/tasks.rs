//! The task tools: what agents and bots see of the tasks, the calls they
//! make read into [`Call`]s for the app to carry out, and the tasks written
//! back as text.
//!
//! Agents get the tools for their own task (update it, comment, complete it,
//! make subtasks, read the project's tasks); bots also assign tasks. Moving
//! an agent's task to `in_development` starts its agent. The server lists the tools of its role; the app checks every call
//! against the caller's role itself (`ar_tasks::permissions`), whatever the
//! server lists.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

use ar_agents::AgentKind;
use ar_tasks::history::{Change as Changed, Entry};
use ar_tasks::model::{ReviewItem, ReviewRequest, Verdict};
use ar_tasks::query::{AssigneeFilter, Filter};
use ar_tasks::{
    Actor, AgentChange, AgentSpec, Applied, Assignee, Edit, FileStore, NewTask, Op, Priority, Review, Role, Status,
    Task, TaskId, TaskKind, Tasks, ThreadRef,
};

/// Who the tool server serves, for which tools it lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRole {
    /// An agent working in a thread.
    Agent,
    /// A bot, which plans as tasks and hands them to agents.
    Bot,
}

impl ToolRole {
    pub fn name(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Bot => "bot",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "agent" => Some(Self::Agent),
            "bot" => Some(Self::Bot),
            _ => None,
        }
    }

    /// The task tools of this role.
    pub fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Agent => AGENT_TOOLS,
            Self::Bot => BOT_TOOLS,
        }
    }
}

const AGENT_TOOLS: &[&str] = &[
    "task_get",
    "task_list",
    "task_create",
    "task_update",
    "task_comment",
    "task_add_file",
    "task_complete",
    "task_attach",
    "task_delete",
    "task_restore",
    "request_review",
    "review_list",
    "review_get",
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_watch",
    "thread_answer",
    "thread_permit",
    "thread_plan",
    "thread_continue_with",
    "task_assign",
];
const BOT_TOOLS: &[&str] = &[
    "task_get",
    "task_list",
    "task_create",
    "task_update",
    "task_comment",
    "task_add_file",
    "task_complete",
    "task_attach",
    "task_delete",
    "task_restore",
    "task_assign",
    "request_review",
    "review_list",
    "review_get",
    "automation_create",
    "automation_list",
    "automation_update",
    "automation_pause",
    "automation_delete",
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_watch",
    "thread_answer",
    "thread_permit",
    "thread_plan",
    "thread_continue_with",
];

/// A task tool's call, read; `None` ids mean the caller's own task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Get(Option<TaskId>),
    List {
        filter: Filter,
        mine: bool,
    },
    Create(NewTask),
    Delete {
        id: TaskId,
        with_subtasks: bool,
    },
    Restore {
        id: TaskId,
        with_subtasks: bool,
    },
    /// Changes to one task, applied in order.
    Change {
        id: Option<TaskId>,
        changes: Vec<Change>,
    },
    /// Ask the operator to review work: a new review task.
    Review(NewTask),
    /// Keep a copy of the file at `path` (from the caller's folder, when
    /// relative) with a task, in a comment that embeds it when there's one.
    AddFile {
        id: Option<TaskId>,
        path: PathBuf,
        comment: Option<String>,
    },
    ReviewList(ReviewFilter),
    ReviewGet(TaskId),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewFilter {
    status: Option<ReviewStatus>,
    ticket: Option<TaskId>,
    project: Option<PathBuf>,
    pending_for_operator: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReviewStatus {
    Open,
    Approved,
    ChangesRequested,
}

impl ReviewStatus {
    fn of(task: &Task, request: &ReviewRequest) -> Option<Self> {
        match request.answer.as_ref().map(|answer| &answer.verdict) {
            _ if task.status == Status::Cancelled => None,
            Some(Verdict::Approved) => Some(Self::Approved),
            Some(Verdict::ChangesRequested) => Some(Self::ChangesRequested),
            None if task.is_open() => Some(Self::Open),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes requested",
        }
    }
}

/// One change a call makes to a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Edit(Edit),
    Status {
        status: Status,
        comment: Option<String>,
    },
    Assign {
        assignee: Option<Assignee>,
        agent: AgentChange,
    },
    Parent(Option<TaskId>),
    Block(TaskId),
    Unblock(TaskId),
    /// Link a thread, the caller's when `None`.
    Attach {
        thread: Option<String>,
        executing: bool,
    },
    Detach {
        thread: Option<String>,
    },
    Comment(String),
    Watch(bool),
    Complete(String),
}

impl Change {
    /// The op for task `id`; threads are in `project`, the caller's thread
    /// is `caller`.
    pub fn op(self, id: TaskId, project: &Path, caller: Option<&ThreadRef>) -> Result<Op> {
        let thread = |thread: Option<String>| -> Result<ThreadRef> {
            match thread {
                Some(id) => Ok(ThreadRef { project: project.to_path_buf(), id }),
                None => caller.cloned().context("Say which thread"),
            }
        };
        Ok(match self {
            Self::Edit(edit) => Op::Edit { id, edit },
            Self::Status { status, comment } => Op::SetStatus { id, status, comment },
            Self::Assign { assignee, agent } => Op::Assign { id, assignee, agent },
            Self::Parent(parent) => Op::SetParent { id, parent },
            Self::Block(by) => Op::Block { id, by },
            Self::Unblock(by) => Op::Unblock { id, by },
            Self::Attach { thread: None, executing: true } => {
                Op::PickUp { id, thread: thread(None)?, reported_model: None }
            }
            Self::Attach { thread: linked, executing } => Op::Attach { id, thread: thread(linked)?, executing },
            Self::Detach { thread: linked } => Op::Detach { id, thread: thread(linked)? },
            Self::Comment(text) => Op::Comment { id, text },
            Self::Watch(watch) => Op::SetWatch { id, watch },
            Self::Complete(outcome) => Op::Complete { id, outcome },
        })
    }
}

/// Where task calls are carried out: the tasks as they are, and their changes.
pub trait TaskBase {
    fn tasks(&self) -> &Tasks;
    /// Applies `op` for `role`, all of it or nothing; what it changed, or why not.
    fn apply(&mut self, role: &Role, op: Op) -> std::result::Result<Applied, String>;
    /// Everything that happened to `id`, oldest first.
    fn history(&self, id: TaskId) -> Vec<Entry>;
    /// Where the tasks' files are kept.
    fn files(&self) -> FileStore;
}

/// The tasks of a data layer, changed through task actions: what the app's
/// own book does, without the app (the tool calls' tests use it).
pub struct HubTasks {
    hub: std::sync::Arc<ar_data::Hub>,
    tasks: Tasks,
}

impl HubTasks {
    pub fn new(hub: std::sync::Arc<ar_data::Hub>) -> std::result::Result<Self, ar_data::Error> {
        let tasks = hub.read(ar_tasks::data::load)?;
        Ok(Self { hub, tasks })
    }
}

impl TaskBase for HubTasks {
    fn tasks(&self) -> &Tasks {
        &self.tasks
    }

    fn apply(&mut self, role: &Role, op: Op) -> std::result::Result<Applied, String> {
        let action = ar_tasks::TaskAction::new(role.clone(), op);
        self.hub.apply(&ar_tasks::data::actor(role), &action).map_err(|err| err.to_string())?;
        let (applied, tasks) = action.take().ok_or("The change wasn't made")?;
        self.tasks = tasks;
        Ok(applied)
    }

    fn history(&self, id: TaskId) -> Vec<Entry> {
        self.hub.read(|read| ar_tasks::data::history(read, id)).unwrap_or_default()
    }

    fn files(&self) -> FileStore {
        FileStore::of_hub(&self.hub)
    }
}

/// Carries out `call` by `role`, from the thread `caller`, on `base`: what
/// the tool answers. Asking for a review needs the app's threads; it comes
/// back as it is, for the app to carry out.
pub fn carry_out(
    base: &mut impl TaskBase,
    role: &Role,
    caller: &ThreadRef,
    call: Call,
) -> std::result::Result<std::result::Result<String, String>, Box<Call>> {
    if matches!(call, Call::Review(_)) {
        return Err(Box::new(call));
    }
    Ok(answer(base, role, caller, call))
}

fn answer(
    base: &mut impl TaskBase,
    role: &Role,
    caller: &ThreadRef,
    call: Call,
) -> std::result::Result<String, String> {
    let own = base.tasks().executed_by(caller).map(|task| task.id);
    let resolve = |id: Option<TaskId>| id.or(own).ok_or_else(|| "You have no task here; give the task's id".to_owned());
    match call {
        Call::Get(id) => {
            let id = resolve(id)?;
            let tasks = base.tasks();
            let task = tasks.get(id).filter(|task| role.sees(task)).ok_or(format!("There's no task {id}"))?;
            Ok(full(tasks, task, &base.history(id), &base.files()))
        }
        Call::AddFile { id, path, comment } => {
            let id = resolve(id)?;
            base.tasks().get(id).filter(|task| role.sees(task)).ok_or(format!("There's no task {id}"))?;
            let path = if path.is_absolute() { path } else { caller.project.join(path) };
            let store = base.files();
            let file = store
                .add(id, &path, &role.actor(), 0)
                .map_err(|err| format!("Could not keep {} with {id}: {err}", path.display()))?;
            let comment = comment.map(|text| {
                let embed = ar_tasks::files::embed(&file.name, &file.link(), file.is_image());
                format!("{}\n\n{embed}", text.trim_end())
            });
            if let Err(err) = base.apply(role, Op::AddFiles { id, files: vec![file.clone()], comment }) {
                if let Err(removed) = store.remove(id, &file.id) {
                    tracing::warn!("Could not remove the copy of {} not added to {id}: {removed}", file.name);
                }
                return Err(err);
            }
            Ok(format!("Added {} to {id}, kept at {}", file.name, store.path(id, &file).display()))
        }
        Call::List { mut filter, mine } => {
            if mine {
                filter.created_by = Some(role.actor());
            }
            Ok(lines(&base.tasks().list(role, &filter)))
        }
        Call::Create(new) => {
            let applied = base.apply(role, Op::Create(new))?;
            let task = applied.created.and_then(|id| base.tasks().get(id)).ok_or("The task wasn't made")?;
            Ok(format!("Made {}", line(task)))
        }
        Call::Delete { id, with_subtasks } => {
            base.apply(role, Op::Delete { id, with_subtasks })?;
            Ok(format!("Deleted {id}"))
        }
        Call::Restore { id, with_subtasks } => {
            let applied = base.apply(role, Op::Restore { id, with_subtasks })?;
            let restored = applied.changed().into_iter().filter(|task| base.tasks().get(*task).is_some());
            Ok(format!("Restored {}", restored.map(|task| task.to_string()).collect::<Vec<_>>().join(", ")))
        }
        Call::Change { id, changes } => {
            let id = resolve(id)?;
            let project = base.tasks().get(id).and_then(|task| task.project.clone());
            let project = project.unwrap_or_else(|| caller.project.clone());
            for change in changes {
                let op = change.op(id, &project, Some(caller)).map_err(|err| format!("{err:#}"))?;
                base.apply(role, op)?;
            }
            let task = base.tasks().get(id).ok_or(format!("There's no task {id}"))?;
            Ok(line(task))
        }
        Call::Review(_) => Err("Only the app opens reviews".into()),
        Call::ReviewList(filter) => Ok(review_lines(base.tasks(), role, &filter)),
        Call::ReviewGet(id) => {
            let tasks = base.tasks();
            let Some(task) = tasks.get(id).filter(|task| role.sees(task)) else {
                return Err(format!("There's no review {id}"));
            };
            let TaskKind::Review(request) = &task.kind else { return Err(format!("There's no review {id}")) };
            Ok(full_review(tasks, task, request))
        }
    }
}

/// Reads the call of task tool `tool` with `arguments`.
pub fn parse(tool: &str, arguments: &Value) -> Result<Call> {
    let args = Args(arguments);
    let id = args.task("id")?;
    Ok(match tool {
        "task_get" => Call::Get(id),
        "task_delete" => Call::Delete {
            id: id.context("id is missing")?,
            with_subtasks: args.flag("with_subtasks").unwrap_or(false),
        },
        "task_restore" => Call::Restore {
            id: id.context("id is missing")?,
            with_subtasks: args.flag("with_subtasks").unwrap_or(false),
        },
        "task_list" => {
            let statuses = match arguments.get("status") {
                Some(Value::Array(statuses)) => statuses.iter().map(status).collect::<Result<_>>()?,
                Some(one @ Value::String(_)) => vec![status(one)?],
                _ => Vec::new(),
            };
            let filter = Filter {
                project: args.text("project").map(|project| Some(PathBuf::from(project))),
                assignee: args.text("assignee").map(assignee_filter).transpose()?,
                agent: args.text("agent").map(agent_kind).transpose()?,
                statuses,
                parent: args.task("parent")?,
                created_by: None,
                text: args.text("text").map(str::to_owned),
            };
            Call::List { filter, mine: args.flag("mine").unwrap_or(false) }
        }
        "task_create" => {
            let (assignee, agent) = assignment(&args)?;
            Call::Create(NewTask {
                title: args.text("title").context("title is missing")?.to_owned(),
                purpose: args.text("purpose").unwrap_or_default().to_owned(),
                project: args.text("project").map(PathBuf::from),
                assignee: assignee.unwrap_or_default(),
                agent: match agent {
                    AgentChange::Set(agent) => agent,
                    AgentChange::Keep => None,
                },
                priority: args.text("priority").map_or(Ok(Priority::Normal), priority)?,
                parent: args.task("parent")?,
                blocked_by: args.tasks("blocked_by")?,
                review: args.text("review").map(review).transpose()?,
                ready: args.flag("ready").unwrap_or(true),
                watch: args.watch()?.unwrap_or(false),
                ..NewTask::default()
            })
        }
        "task_update" => {
            let mut changes = Vec::new();
            let edit = Edit {
                title: args.text("title").map(str::to_owned),
                purpose: arguments.get("purpose").and_then(Value::as_str).map(str::to_owned),
                priority: args.text("priority").map(priority).transpose()?,
                outcome: arguments.get("outcome").and_then(Value::as_str).map(|o| Some(o.to_owned())),
                ..Edit::default()
            };
            if edit != Edit::default() {
                changes.push(Change::Edit(edit));
            }
            if arguments.get("parent").is_some() {
                changes.push(Change::Parent(args.task("parent")?));
            }
            changes.extend(args.tasks("add_blocked_by")?.into_iter().map(Change::Block));
            changes.extend(args.tasks("remove_blocked_by")?.into_iter().map(Change::Unblock));
            changes.extend(args.watch()?.map(Change::Watch));
            let comment = args.text("comment").map(str::to_owned);
            match arguments.get("status") {
                Some(value) => changes.push(Change::Status { status: status(value)?, comment }),
                None => changes.extend(comment.map(Change::Comment)),
            }
            if changes.is_empty() {
                bail!("Nothing to change: give a field to set");
            }
            Call::Change { id, changes }
        }
        "task_assign" => {
            let (assignee, agent) = assignment(&args)?;
            if assignee.is_none() && agent == AgentChange::Keep {
                bail!("Give an assignee or an agent to change");
            }
            Call::Change { id: Some(id.context("id is missing")?), changes: vec![Change::Assign { assignee, agent }] }
        }
        "task_attach" => {
            let thread = args.text("thread").map(str::to_owned);
            let change = if args.flag("detach").unwrap_or(false) {
                Change::Detach { thread }
            } else {
                Change::Attach { thread, executing: args.flag("executing").unwrap_or(false) }
            };
            Call::Change { id: Some(id.context("id is missing")?), changes: vec![change] }
        }
        "task_comment" => {
            let text = args.text("text").context("text is missing")?.to_owned();
            Call::Change { id, changes: vec![Change::Comment(text)] }
        }
        "task_add_file" => Call::AddFile {
            id,
            path: PathBuf::from(args.text("path").context("path is missing")?),
            comment: args.text("comment").map(str::to_owned),
        },
        "task_complete" => {
            let outcome = args.text("outcome").context("outcome is missing")?.to_owned();
            Call::Change { id, changes: vec![Change::Complete(outcome)] }
        }
        "request_review" => {
            let request = ReviewRequest {
                summary: args.text("summary").context("summary is missing")?.to_owned(),
                items: review_items(arguments.get("items"))?,
                previous: args.task("previous_review_id")?,
                ..ReviewRequest::default()
            };
            Call::Review(NewTask {
                title: args.text("title").context("title is missing")?.to_owned(),
                kind: TaskKind::Review(request),
                assignee: Assignee::Operator,
                ready: true,
                ..NewTask::default()
            })
        }
        "review_list" => Call::ReviewList(ReviewFilter {
            status: serde_json::from_value(arguments["status"].clone())
                .context("status is open, approved or changes_requested")?,
            ticket: args.task("ticket")?,
            project: args.text("project").map(PathBuf::from),
            pending_for_operator: args.flag("pending_for_operator").unwrap_or(false),
        }),
        "review_get" => Call::ReviewGet(id.context("id is missing")?),
        other => bail!("Unknown tool {other}"),
    })
}

/// The items of a `request_review` call.
fn review_items(items: Option<&Value>) -> Result<Vec<ReviewItem>> {
    let Some(items) = items else { return Ok(Vec::new()) };
    let items = items.as_array().context("items is a list")?;
    items
        .iter()
        .map(|item| {
            let args = Args(item);
            let text = |key: &str| args.text(key).with_context(|| format!("an item's {key} is missing"));
            Ok(match args.text("type").unwrap_or("file") {
                kind @ ("file" | "diff") => ReviewItem::File {
                    path: text("path")?.to_owned(),
                    line: item.get("line").and_then(Value::as_u64).and_then(|line| u32::try_from(line).ok()),
                    diff: kind == "diff",
                    version: None,
                },
                "link" => ReviewItem::Link { url: text("url")?.to_owned() },
                "text" => ReviewItem::Text { text: text("text")?.to_owned() },
                "output" => ReviewItem::Output {
                    command: text("command")?.to_owned(),
                    output: item.get("output").and_then(Value::as_str).unwrap_or_default().to_owned(),
                },
                other => bail!("{other} isn't an item type: use file, diff, link, text or output"),
            })
        })
        .collect()
}

/// The arguments of a call.
struct Args<'a>(&'a Value);

impl Args<'_> {
    fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.0.get(key).and_then(Value::as_bool)
    }

    fn watch(&self) -> Result<Option<bool>> {
        self.0.get("watch").map(|value| value.as_bool().context("watch must be true or false")).transpose()
    }

    fn task(&self, key: &str) -> Result<Option<TaskId>> {
        self.text(key).map(|id| id.parse().map_err(|err: String| anyhow!(err))).transpose()
    }

    fn tasks(&self, key: &str) -> Result<Vec<TaskId>> {
        match self.0.get(key) {
            Some(Value::Array(ids)) => ids
                .iter()
                .map(|id| {
                    id.as_str().context("task ids are strings, such as t42")?.parse().map_err(|e: String| anyhow!(e))
                })
                .collect(),
            Some(Value::String(id)) => Ok(vec![id.parse().map_err(|e: String| anyhow!(e))?]),
            _ => Ok(Vec::new()),
        }
    }
}

fn status(value: &Value) -> Result<Status> {
    let name = value.as_str().context("a status is a string")?;
    // Its name before it was renamed.
    if name == "in_progress" {
        return Ok(Status::InDevelopment);
    }
    Status::ALL
        .into_iter()
        .find(|status| status_name(*status) == name)
        .with_context(|| format!("{name} isn't a status: use {}", Status::ALL.map(status_name).join(", ")))
}

pub fn status_name(status: Status) -> &'static str {
    match status {
        Status::Backlog => "backlog",
        Status::ToDo => "to_do",
        Status::InDevelopment => "in_development",
        Status::InReview => "in_review",
        Status::Blocked => "blocked",
        Status::Done => "done",
        Status::Cancelled => "cancelled",
    }
}

fn priority(name: &str) -> Result<Priority> {
    Ok(match name {
        "urgent" => Priority::Urgent,
        "high" => Priority::High,
        "normal" => Priority::Normal,
        "low" => Priority::Low,
        other => bail!("{other} isn't a priority: use urgent, high, normal or low"),
    })
}

pub(crate) fn agent_kind(name: &str) -> Result<AgentKind> {
    AgentKind::ALL
        .into_iter()
        .find(|kind| {
            serde_json::to_value(kind).ok().and_then(|v| v.as_str().map(str::to_owned)).as_deref() == Some(name)
        })
        .with_context(|| format!("{name} isn't an agent: use claude or codex"))
}

fn party(text: &str) -> Option<Assignee> {
    match text {
        "operator" => Some(Assignee::Operator),
        "unassigned" => Some(Assignee::Unassigned),
        _ => text.strip_prefix("bot:").filter(|id| !id.is_empty()).map(|id| Assignee::Bot { id: id.into() }),
    }
}

fn agent_spec(text: &str) -> Result<AgentSpec> {
    let mut parts = text.splitn(3, ':');
    let kind = agent_kind(parts.next().unwrap_or_default())?;
    let part = |part: Option<&str>| part.filter(|text| !text.is_empty()).map(str::to_owned);
    Ok(AgentSpec { kind, model: part(parts.next()), effort: part(parts.next()) })
}

/// Accepts the old agent-in-assignee spelling as an agent working for the caller.
fn assignment(args: &Args<'_>) -> Result<(Option<Assignee>, AgentChange)> {
    let mut agent = match args.0.get("agent") {
        None => AgentChange::Keep,
        Some(Value::Null) => AgentChange::Set(None),
        Some(value) => {
            let text = value.as_str().context("agent is claude, codex or null")?;
            AgentChange::Set(if text == "none" { None } else { Some(agent_spec(text)?) })
        }
    };
    let mut assignee = args.text("assignee").and_then(party);
    if let Some(text) = args.text("assignee").filter(|_| assignee.is_none()) {
        if agent != AgentChange::Keep {
            bail!("Give a party as assignee when specifying agent");
        }
        agent = AgentChange::Set(Some(agent_spec(text)?));
        assignee = Some(Assignee::Unassigned);
    }
    if let AgentChange::Set(Some(spec)) = &mut agent {
        if let Some(model) = args.text("model") {
            spec.model = Some(model.to_owned());
        }
        if let Some(effort) = args.text("effort") {
            spec.effort = Some(effort.to_owned());
        }
    } else if args.text("model").is_some() || args.text("effort").is_some() {
        bail!("Specify an agent with model or effort");
    }
    Ok((assignee, agent))
}

fn assignee_filter(text: &str) -> Result<AssigneeFilter> {
    Ok(match party(text) {
        Some(Assignee::Operator) => AssigneeFilter::Operator,
        Some(Assignee::Unassigned) => AssigneeFilter::Unassigned,
        Some(Assignee::Bot { id }) => AssigneeFilter::Bot(id),
        None => AssigneeFilter::Agent(agent_spec(text)?.kind),
    })
}

fn review(text: &str) -> Result<Review> {
    Ok(match text {
        "none" => Review::None,
        "operator" => Review::Operator,
        _ => {
            Review::Bot { id: text.strip_prefix("bot:").context("review is none, operator or bot:<name>")?.to_owned() }
        }
    })
}

/// A task in a line: id, status, priority when not normal, title, assignee.
pub fn line(task: &Task) -> String {
    let priority = match task.priority {
        Priority::Normal => String::new(),
        other => format!(", {}", priority_name(other)),
    };
    // Its agent stopped without completing it, with nothing running.
    let idle = if task.idle { ", agent idle" } else { "" };
    let mut assignment = assignee_name(&task.assignee);
    if let Some(spec) = &task.agent {
        let _ = write!(assignment, " · {}", spec.kind.name());
        for part in [&spec.model, &spec.effort].into_iter().flatten() {
            let _ = write!(assignment, ", {part}");
        }
    }
    format!("{} [{}{priority}{idle}] {} ({assignment})", task.id, status_name(task.status), task.title)
}

/// Tasks, a line each.
pub fn lines(tasks: &[&Task]) -> String {
    if tasks.is_empty() {
        return "No tasks.".to_owned();
    }
    tasks.iter().map(|task| line(task)).collect::<Vec<_>>().join("\n")
}

fn review_lines(tasks: &Tasks, role: &Role, filter: &ReviewFilter) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| i64::try_from(time.as_secs()).unwrap_or(i64::MAX));
    let mut reviews: Vec<_> = tasks
        .all()
        .filter_map(|task| match &task.kind {
            TaskKind::Review(request) if role.sees(task) => Some((task, request)),
            _ => None,
        })
        .filter(|(task, request)| {
            let status = ReviewStatus::of(task, request);
            filter.ticket.is_none_or(|ticket| task.parent == Some(ticket))
                && filter.project.as_ref().is_none_or(|project| task.project.as_ref() == Some(project))
                && filter.status.is_none_or(|wanted| status == Some(wanted))
                && (!filter.pending_for_operator
                    || (status == Some(ReviewStatus::Open) && task.assignee == Assignee::Operator))
        })
        .collect();
    reviews.sort_by_key(|(task, _)| std::cmp::Reverse((task.created, task.id)));
    if reviews.is_empty() {
        return "No reviews.".into();
    }
    reviews
        .into_iter()
        .map(|(task, request)| {
            let age = ar_store::threads::relative_time(now, task.created);
            let count = open_review_comments(task, request).len();
            format!("{} · {age} · {count} open comments", review_heading(tasks, task, request))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn review_heading(tasks: &Tasks, task: &Task, request: &ReviewRequest) -> String {
    let ticket = task.parent.map_or_else(|| "none".into(), |id| id.to_string());
    let status = ReviewStatus::of(task, request).map_or_else(
        || match request.answer.as_ref().map(|answer| &answer.verdict) {
            Some(Verdict::Chose(choice)) if task.status != Status::Cancelled => format!("chose {choice}"),
            _ => task.status.label().to_lowercase(),
        },
        |status| status.label().into(),
    );
    format!("Review {} · Ticket {ticket} · {} [{status}] · Round {}", task.id, task.title, tasks.review_round(task.id))
}

/// Comments already shared with the requester. The operator's draft stays private.
fn open_review_comments<'a>(task: &Task, request: &'a ReviewRequest) -> &'a [ar_tasks::model::LineComment] {
    match ReviewStatus::of(task, request) {
        Some(ReviewStatus::Open) => &request.carried,
        Some(ReviewStatus::ChangesRequested) => request.answer.as_ref().map_or(&[], |answer| &answer.line_comments),
        _ => &[],
    }
}

fn full_review(tasks: &Tasks, task: &Task, request: &ReviewRequest) -> String {
    let mut text = review_heading(tasks, task, request);
    if let Some(previous) = request.previous {
        let _ = write!(text, "\nFollows Review {previous}");
    }
    let _ = write!(text, "\n\nSummary:\n{}", request.summary);
    if !request.items.is_empty() {
        text.push_str("\n\nItems:");
        for item in &request.items {
            match item {
                ReviewItem::File { path, line, diff, .. } => {
                    let kind = if *diff { "Diff" } else { "File" };
                    let line = line.map_or_else(String::new, |line| format!(":{line}"));
                    let _ = write!(text, "\n- {kind}: {path}{line}");
                }
                ReviewItem::Link { url } => {
                    let _ = write!(text, "\n- Link: {url}");
                }
                ReviewItem::Text { text: note } => {
                    let _ = write!(text, "\n- Note: {note}");
                }
                ReviewItem::Output { command, output } => {
                    let _ = write!(text, "\n- Output of {command}:\n{output}");
                }
            }
        }
    }
    if let Some(answer) = &request.answer {
        let _ = write!(text, "\n\nAnswer:\n{}", ar_tasks::sync::answer_message(task.id, answer));
    } else {
        text.push_str("\n\nAnswer: none");
        let carried = open_review_comments(task, request);
        if !carried.is_empty() {
            text.push_str("\n\nOpen comments from earlier rounds:");
            for comment in carried {
                let source = comment.from.map_or_else(String::new, |id| format!(" (Review {id})"));
                let _ = write!(text, "\n- {}{source}: {}", comment.place(), comment.text);
            }
        }
    }
    text
}

/// A task in full, with its last `history` entries; its files, and the
/// links to them in its text, by their paths in `files`.
pub fn full(tasks: &Tasks, task: &Task, history: &[Entry], files: &FileStore) -> String {
    let dir = files.task_dir(task.id);
    let mut text = line(task);
    let project = task.project.as_ref().map_or_else(|| "none".to_owned(), |p| p.display().to_string());
    let _ = write!(text, "\nProject: {project}\nCreated by: {}", actor_name(&task.created_by));
    if !task.watchers.is_empty() {
        let _ = write!(text, "\nWatched by: {}", task.watchers.iter().map(actor_name).collect::<Vec<_>>().join(", "));
    }
    if task.review != Review::None {
        let _ = write!(text, "\nReviewed by: {}", review_name(&task.review));
    }
    if let Some(parent) = task.parent.and_then(|id| tasks.get(id)) {
        let _ = write!(text, "\nPart of: {}", line(parent));
    }
    for by in task.blocked_by.iter().filter_map(|id| tasks.get(*id)) {
        let _ = write!(text, "\nWaits for: {}", line(by));
    }
    let children: Vec<&Task> = tasks.children(task.id).collect();
    if !children.is_empty() {
        text.push_str("\nSubtasks:");
        for child in children {
            let _ = write!(text, "\n- {}", line(child));
        }
    }
    if let Some(thread) = &task.threads.executing {
        let _ = write!(text, "\nWorked on in thread {}", thread.id);
    }
    for thread in &task.threads.attached {
        let _ = write!(text, "\nAttached thread {}", thread.id);
    }
    if let Some(reason) = &task.blocked_reason {
        let _ = write!(text, "\nBlocked: {reason}");
    }
    if !task.purpose.trim().is_empty() {
        let _ = write!(text, "\n\n{}", ar_tasks::files::absolute(task.purpose.trim(), &dir));
    }
    if !task.files.is_empty() {
        text.push_str("\n\nFiles:");
        for file in &task.files {
            let size = ar_tasks::files::size_label(file.size);
            let by = actor_name(&file.added_by);
            let path = files.path(task.id, file);
            let _ = write!(text, "\n- {} ({}, {size}, added by {by}): {}", file.name, file.media_type, path.display());
        }
    }
    if let TaskKind::Review(request) = &task.kind {
        if let Some(previous) = request.previous {
            let _ = write!(text, "\nFollow-up of review {previous}");
        }
        if !request.summary.trim().is_empty() {
            let _ = write!(text, "\n\n{}", request.summary.trim());
        }
        for path in request.files() {
            let _ = write!(text, "\nFile: {path}");
        }
        if let Some(answer) = &request.answer {
            let _ = write!(text, "\n\n{}", ar_tasks::sync::answer_message(task.id, answer));
        }
    }
    if let Some(outcome) = &task.outcome {
        let _ = write!(text, "\n\nOutcome: {outcome}");
    }
    let shown: Vec<String> = history.iter().rev().take(20).rev().filter_map(|entry| entry_line(entry, &dir)).collect();
    if !shown.is_empty() {
        let _ = write!(text, "\n\nHistory:\n{}", shown.join("\n"));
    }
    text
}

/// An entry of a task's history in a line, its comment linking the task's
/// files by their paths from `dir`, the task's folder.
fn entry_line(entry: &Entry, dir: &Path) -> Option<String> {
    let who = actor_name(&entry.actor);
    let what = match &entry.change {
        Changed::Created => "created it".to_owned(),
        Changed::Deleted => "deleted it".to_owned(),
        Changed::Restored => "restored it".to_owned(),
        Changed::Status { from, to, .. } => format!("moved it from {} to {}", status_name(*from), status_name(*to)),
        Changed::Comment { text } => format!("commented: {}", ar_tasks::files::absolute(text, dir)),
        Changed::Watching { watch: true } => "started watching it".to_owned(),
        Changed::Watching { watch: false } => "stopped watching it".to_owned(),
        Changed::FileAdded { name, .. } => format!("added the file {name}"),
        Changed::FileRemoved { name, .. } => format!("removed the file {name}"),
        Changed::Started { thread } => format!("started it in thread {}", thread.id),
        Changed::Set { field, to, .. } => {
            format!("set {} to {to}", serde_json::to_string(field).ok()?.trim_matches('"'))
        }
        Changed::Linked { thread, .. } => format!("linked thread {}", thread.id),
        Changed::Unlinked { thread } => format!("unlinked thread {}", thread.id),
        Changed::Answered { verdict } => format!("answered: {verdict:?}"),
        Changed::Continued { with, reason: Some(reason) } => format!("continued with {with}: {reason}"),
        Changed::Continued { with, reason: None } => format!("continued with {with}"),
    };
    Some(format!("- {who} {what}"))
}

fn priority_name(priority: Priority) -> &'static str {
    match priority {
        Priority::Urgent => "urgent",
        Priority::High => "high",
        Priority::Normal => "normal",
        Priority::Low => "low",
    }
}

fn assignee_name(assignee: &Assignee) -> String {
    match assignee {
        Assignee::Unassigned => "unassigned".into(),
        Assignee::Operator => "the operator".into(),
        Assignee::Bot { id } => format!("bot:{id}"),
    }
}

fn review_name(review: &Review) -> String {
    match review {
        Review::None => "nobody".into(),
        Review::Operator => "the operator".into(),
        Review::Bot { id } => format!("bot:{id}"),
    }
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "the operator".into(),
        Actor::Bot { id } => format!("bot:{id}"),
        Actor::Agent { thread } => format!("the agent of thread {}", thread.id),
        Actor::App => "Agent Hub".into(),
    }
}

/// The definitions of `role`'s task tools, for `tools/list`.
pub fn definitions(role: ToolRole) -> Vec<Value> {
    let id = |what: &str| json!({ "type": "string", "description": what });
    let own = "The task's id, such as t42; your own task (the one this conversation works on) when left out.";
    let assignee = "Who owns the task: operator (the person using Agent Hub), bot:<name> or unassigned.";
    let agent = json!({
        "type": ["string", "null"],
        "description": "Agent working for the assignee: claude or codex. Set to null to remove it."
    });
    let model = id("Optional model for the agent.");
    let effort = id("Optional effort for the agent.");
    let statuses = Status::ALL.map(status_name);
    let mut tools = vec![
        json!({
            "name": "task_get",
            "description": "Reads a task in full: what to do, who it's for, where it stands, what it's part of and waits for, its subtasks, threads, files (by their paths), outcome and recent history with comments. Use it to read your own task again, or a task someone mentions by id. Write a ticket's id, such as t42, in chat to link to it.",
            "inputSchema": { "type": "object", "properties": { "id": id(own) } },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "task_list",
            "description": "Lists the tasks the operator and the agents track in Agent Hub, a line each, most urgent first. Use it to see what's planned or already being done before you start something or make a task, so work isn't done twice.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "array", "items": { "type": "string", "enum": statuses }, "description": "Only these statuses." },
                    "assignee": id(assignee),
                    "agent": id("Only tasks using this agent: claude or codex."),
                    "parent": id("Only the subtasks of this task."),
                    "text": id("Words that must all appear in the title or purpose."),
                    "project": id("Only this project's tasks, by its folder."),
                    "mine": { "type": "boolean", "description": "Only the tasks you created." },
                },
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "task_create",
            "description": match role {
                ToolRole::Agent => "Makes a task in Agent Hub's task list. Use it for a separate piece of work that should be done apart from yours (by another agent, or by the operator, such as a decision or an account only they have), as a subtask of your own task unless you give it another parent; or, when you have no task, for something you noticed that's out of your scope, such as a bug, for the operator to triage. Don't use it for the steps of your own work: that's set_plan.",
                ToolRole::Bot => "Makes a task: one piece of work for the operator or a bot, optionally with an agent, with what to do and why. Use it to plan work by giving subtasks a parent and recording dependencies with blocked_by. Move a task to in_development when it's ready to start.",
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": id("What to do, in a few words."),
                    "purpose": id("What to do and why, and when it's done (markdown). The agent that does it reads only this, so say everything it needs."),
                    "assignee": id(assignee),
                    "agent": agent,
                    "model": model,
                    "effort": effort,
                    "priority": { "type": "string", "enum": ["urgent", "high", "normal", "low"] },
                    "parent": id("The task it's part of."),
                    "blocked_by": { "type": "array", "items": { "type": "string" }, "description": "Tasks that must be done first, such as [\"t3\"]." },
                    "ready": { "type": "boolean", "description": "Ready to start (to do) rather than in the backlog; true by default." },
                    "watch": { "type": "boolean", "default": false, "description": "For bots and task threads. Watch only if you need to act when it changes. Set true to subscribe to status notices and operator comments." },
                    "project": id("The project's folder; your own project by default."),
                    "review": id("Who reviews the result: operator, none or bot:<name>; by default the assignee if an agent does the work."),
                },
                "required": ["title"],
            },
        }),
        json!({
            "name": "task_update",
            "description": "Changes a task's details, dependencies or status, or starts or stops watching it. Use it to keep the task current and to start work. Moving a task with an agent to in_development starts that agent on behalf of the assignee, in a thread of its own (a worktree when its agent can make one). Moving it to in_development again has its thread go on if a usage limit paused it and the agent's usage says the limit is gone; until then the answer says when it resets. Give a reason when blocking a task. Finish your own work with task_complete.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id(own),
                    "status": { "type": "string", "enum": statuses },
                    "comment": id("Why it changed, or a note on it."),
                    "title": id("A new title."),
                    "purpose": id("A new purpose."),
                    "priority": { "type": "string", "enum": ["urgent", "high", "normal", "low"] },
                    "outcome": id("What the work ended with so far."),
                    "parent": id("The task it's part of."),
                    "add_blocked_by": { "type": "array", "items": { "type": "string" } },
                    "remove_blocked_by": { "type": "array", "items": { "type": "string" } },
                    "watch": { "type": "boolean", "description": "For bots and task threads. Watch only if you need to act when it changes. Set true to subscribe or false to unsubscribe. Notices you receive as the assigned bot, reviewer or coordinating thread follow your role." },
                },
            },
        }),
        json!({
            "name": "task_comment",
            "description": "Adds a comment to a task's history for the operator (the person using Agent Hub) to read. Comments are between people and agents: the operator's comments come to the agents working on or waiting on the task, but other agents never get yours, so reach another agent with thread_send instead. Use it to tell the operator something about a task: a finding, a question, a change of plan.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": id(own), "text": id("The comment.") },
                "required": ["text"],
            },
        }),
        json!({
            "name": "task_add_file",
            "description": "Attaches a file to a task: Agent Hub keeps a copy with the task, which the operator sees on its page (an image shows as one) and task_get lists by its path. With a comment, it's posted as a comment showing the file; without, the file is only listed. Use it to show the operator a screenshot, a report or a log, or to hand another task's agent a file it needs. To link a thread instead, use task_attach.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id(own),
                    "path": id("The file to attach: an absolute path, or one relative to the folder you work in."),
                    "comment": id("A comment to post with the file, which shows it (markdown)."),
                },
                "required": ["path"],
            },
        }),
        json!({
            "name": "task_complete",
            "description": "Completes a task with a short summary of its outcome: what was done, where (branch, files), and anything left. It's then done, or in review when someone reviews it. Ending your turn doesn't complete your task: it stays in development, and whoever runs it hears that you stopped. Use it when the work of your task is finished, as the last thing you do (or request_review, when the operator should look at it first). While you wait for something running in the background, such as a test run, just end your turn: you're woken when it ends.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": id(own), "outcome": id("What came of it, in a few sentences.") },
                "required": ["outcome"],
            },
        }),
        json!({
            "name": "task_attach",
            "description": match role {
                ToolRole::Agent => "Links this conversation to a task for context, or unlinks it with detach. Use it with executing: true and no thread to pick up an open ticket. It moves to In development and this conversation works on it. Finish with task_complete.",
                ToolRole::Bot => "Links a thread to a task for context, or unlinks it with detach. Use it with executing: true and no thread to pick up an open ticket in this conversation and move it to In development. Give a thread with executing: true to link another thread as the one working on the task.",
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id("The task's id, such as t42."),
                    "thread": id("The thread's id; this conversation's when left out."),
                    "executing": { "type": "boolean", "description": "Pick up the task in this conversation when thread is omitted. Only bots can name another executing thread." },
                    "detach": { "type": "boolean", "description": "Unlinks the thread instead." },
                },
                "required": ["id"],
            },
        }),
    ];
    tools.push(json!({
        "name": "task_delete",
        "description": "Removes a task from the task list and keeps its history. Use it when a task was filed by mistake, duplicates another task, or is no longer needed. Linked threads stay in place and keep running, and task_restore brings it back. Subtasks stay as separate tasks unless you explicitly include them. Tasks that waited for it no longer do, and never start by themselves.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": id("The task's id, such as t42."),
                "with_subtasks": { "type": "boolean", "description": "Also deletes every descendant. Defaults to false." }
            },
            "required": ["id"],
        },
    }));
    tools.push(json!({
        "name": "task_restore",
        "description": "Brings back a deleted task, with its history and linked threads. Use it when a task was deleted by mistake. Its subtasks deleted with it come back too when you include them.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": id("The deleted task's id, such as t42."),
                "with_subtasks": { "type": "boolean", "description": "Also restores the subtasks deleted together with it. Defaults to false." }
            },
            "required": ["id"],
        },
    }));
    tools.push(json!({
        "name": "request_review",
        "description": "Asks the operator to review your work in Agent Hub, as a pull request: they see everything your branch or worktree changed since it left the main branch (uncommitted changes included; only those when you work on the main branch), in path order, with your summary and your other items (links, text, command output), and answer Approve, or Request changes with comments on any lines of the files, on whole files and on the review as a whole. The review belongs to the task you work on, or to a ticket made for it (which your conversation then works on) when you have none. It returns at once with the review's id: end your turn after calling it. The answer comes as your next message: \"Review t12: approved\", or \"Review t12: changes requested\" followed by each comment with its file and line. Once you've addressed requested changes, ask again with previous_review_id set to that review: the operator then sees what changed since they marked files viewed and the comments still open. Use it when work the operator should look at is ready, before it goes further, rather than asking in your reply.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": id("What to review, in a few words."),
                "summary": id("What you did and why, what to look at first, and anything you're unsure of (markdown)."),
                "items": {
                    "type": "array",
                    "description": "What to look at, most important first.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "type": { "type": "string", "enum": ["file", "diff", "link", "text", "output"], "description": "file: a file of the folder you work in (with its changes highlighted, if it changed); diff: the same, opened on its changes; link: a URL; text: a note; output: a command and what it printed." },
                            "path": id("For file and diff: the path, relative to the folder you work in."),
                            "line": { "type": "integer", "minimum": 1, "description": "For file and diff: the line to open it at." },
                            "url": id("For link."),
                            "text": id("For text."),
                            "command": id("For output: the command run."),
                            "output": id("For output: what it printed."),
                        },
                        "required": ["type"],
                    },
                },
                "previous_review_id": id("The review this one follows up on, such as t12, once you've addressed the changes it asked for."),
            },
            "required": ["title", "summary"],
        },
    }));
    tools.push(json!({
        "name": "review_list",
        "description": "Lists reviews you can see, newest first, with their ticket, title, status, round, age and open comment count. Use it to find a review or see what is pending for the operator. Write Review t12 in chat to link to that review, and a bare ticket id to link to its ticket.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "status": { "type": "string", "enum": ["open", "approved", "changes_requested"] },
                "ticket": id("Only reviews on this ticket, such as t42."),
                "project": id("Only this project's reviews, by its folder."),
                "pending_for_operator": { "type": "boolean", "description": "Only open reviews waiting for the operator." },
            },
        },
        "annotations": { "readOnlyHint": true },
    }));
    tools.push(json!({
        "name": "review_get",
        "description": "Reads the ticket, summary, items, status, answer and comments with file and line, including open comments carried over from earlier rounds. Use it to read a review by id. Write Review t12 in chat to link to it, or use a Markdown link like [Review t12](agent-hub://review/t12).",
        "inputSchema": {
            "type": "object",
            "properties": { "id": id("The review's id, such as t12.") },
            "required": ["id"],
        },
        "annotations": { "readOnlyHint": true },
    }));
    tools.extend(crate::threads::definitions());
    tools.push(json!({
        "name": "task_assign",
        "description": "Changes the assignee or the agent working for them. Omit a field to keep its current value. Use it to give a task an agent before moving it to in_development.",
        "inputSchema": {
            "type": "object",
            "properties": { "id": id("The task's id."), "assignee": id(assignee), "agent": agent, "model": model, "effort": effort },
            "required": ["id"],
            "anyOf": [{ "required": ["assignee"] }, { "required": ["agent"] }],
        },
    }));
    if role == ToolRole::Bot {
        tools.extend(automation_definitions());
    }
    tools
}

/// The bot's tools for its automations: what makes it act without being asked.
fn automation_definitions() -> Vec<Value> {
    let text = |what: &str| json!({ "type": "string", "description": what });
    let trigger = "When it runs, as one line: every 30m, every 2h or every 1d; cron <minute> <hour> <day> <month> <weekday> in the user's time zone (cron 0 9 * * 1-5 is weekdays at 9:00); at 2026-12-02 09:00 for once; or on an event: on worker finished (a thread working on one of your tasks ended its turn), on task <status> (one of your tasks moved to it, such as on task done), on review answered, on files changed <project folder> <glob>.";
    let what = json!({
        "message": text("What you're told when it runs: a reminder of what to do then."),
        "task": {
            "type": "object",
            "description": "A task to make when it runs, instead of or besides the message: title, purpose and project.",
            "properties": { "title": text("What to do, in a few words."), "purpose": text("What to do and why."), "project": text("The project's folder.") },
            "required": ["title"],
        },
    });
    let mut create = serde_json::Map::new();
    create.insert("name".into(), text("A name for it, in a few words."));
    create.insert("trigger".into(), text(trigger));
    create.insert(
        "max_runs".into(),
        json!({ "type": "integer", "minimum": 1, "description": "Stop after this many runs, for a loop." }),
    );
    if let Value::Object(more) = what.clone() {
        create.extend(more);
    }
    let mut update = create.clone();
    update.insert("id".into(), text("The automation's id, such as a2."));
    vec![
        json!({
            "name": "automation_create",
            "description": "Makes an automation: a message to yourself, or a task, at set times, on a loop, or when something happens in Agent Hub. It runs while Agent Hub is open. Use it for work that recurs or that waits for an event, instead of remembering to check.",
            "inputSchema": { "type": "object", "properties": create, "required": ["name", "trigger"] },
        }),
        json!({
            "name": "automation_list",
            "description": "Lists your automations: id, name, trigger, whether it's on, how often it ran and when it runs next. Use it to see what's set up before you make another.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "automation_update",
            "description": "Changes an automation: its name, trigger, message, task or number of runs. Fields left out stay as they are. Use it when what or when should change, rather than making a second one.",
            "inputSchema": { "type": "object", "properties": update, "required": ["id"] },
        }),
        json!({
            "name": "automation_pause",
            "description": "Pauses an automation, or resumes it. Use it when it shouldn't run for a while but will be needed again.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": text("The automation's id."), "paused": { "type": "boolean" } },
                "required": ["id", "paused"],
            },
        }),
        json!({
            "name": "automation_delete",
            "description": "Deletes an automation for good. Use it when it's no longer needed.",
            "inputSchema": { "type": "object", "properties": { "id": text("The automation's id.") }, "required": ["id"] },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_lookups_filter_visible_reviews_and_read_each_round() {
        use ar_tasks::model::{LineComment, ReviewAnswer};
        let dir = tempfile::tempdir().unwrap();
        let hub = std::sync::Arc::new(ar_data::Hub::open(&dir.path().join("hub.db")).unwrap());
        let caller = ThreadRef { project: dir.path().join("project"), id: "session".into() };
        let other_project = dir.path().join("other");
        let mut base = HubTasks::new(hub).unwrap();
        let operator = Role::Operator;
        let create = |base: &mut HubTasks, title: &str, project: &Path, previous| {
            let Call::Review(mut new) = parse(
                "request_review",
                &json!({
                    "title": title, "summary": "Check the redirect", "previous_review_id": previous,
                    "items": [
                        {"type": "diff", "path": "login.rs", "line": 2},
                        {"type": "link", "url": "https://example.com"},
                        {"type": "text", "text": "Remember the redirect"},
                        {"type": "output", "command": "cargo test", "output": "passed"}
                    ]
                }),
            )
            .unwrap() else {
                panic!("a review request")
            };
            new.project = Some(project.to_owned());
            base.apply(&operator, Op::Create(new)).unwrap().created.unwrap()
        };
        let first = create(&mut base, "First pass", &caller.project, None);
        let ticket = base.tasks().get(first).unwrap().parent.unwrap();
        let comment = LineComment {
            path: "login.rs".into(),
            line: Some(2),
            end_line: Some(4),
            old_side: false,
            text: "Cover the redirect".into(),
            from: None,
        };
        let answer = ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Please add coverage".into()),
            line_comments: vec![comment],
        };
        base.apply(&operator, Op::Answer { id: first, answer }).unwrap();
        let next = create(&mut base, "Follow-up", &caller.project, Some(first));
        let hidden = create(&mut base, "Other project", &other_project, None);
        let agent = Role::Agent { thread: caller.clone() };
        let bot = Role::Bot { id: "planner".into(), projects: vec![caller.project.clone(), other_project.clone()] };
        let call = |base: &mut HubTasks, role, tool, args| {
            carry_out(base, role, &caller, parse(tool, &args).unwrap()).unwrap()
        };

        let pending = json!({"pending_for_operator": true, "ticket": ticket});
        let list = call(&mut base, &agent, "review_list", pending).unwrap();
        assert!(list.starts_with(&format!("Review {next} · Ticket {ticket} · Follow-up [open] · Round 2")), "{list}");
        assert!(list.ends_with("1 open comments") && list.lines().count() == 1, "{list}");
        let detail = call(&mut base, &agent, "review_get", json!({"id": next})).unwrap();
        for expected in [
            "Check the redirect",
            "Diff: login.rs:2",
            "Link: https://example.com",
            "Note: Remember the redirect",
            "Output of cargo test:\npassed",
            "Open comments from earlier rounds",
            &format!("login.rs:2-4 (Review {first}): Cover the redirect"),
        ] {
            assert!(detail.contains(expected), "{detail}");
        }
        let changes = call(&mut base, &bot, "review_list", json!({"status": "changes_requested"})).unwrap();
        assert!(changes.starts_with(&format!("Review {first}")) && changes.lines().count() == 1, "{changes}");
        let detail = call(&mut base, &bot, "review_get", json!({"id": first})).unwrap();
        assert!(
            detail.contains("Please add coverage") && detail.contains("login.rs:2-4: Cover the redirect"),
            "{detail}"
        );
        let on_project = json!({"project": other_project, "status": "open"});
        assert_eq!(call(&mut base, &agent, "review_list", on_project.clone()).unwrap(), "No reviews.");
        assert!(call(&mut base, &bot, "review_list", on_project).unwrap().starts_with(&format!("Review {hidden}")));
        for id in [ticket, hidden, TaskId(u64::MAX)] {
            assert_eq!(
                call(&mut base, &agent, "review_get", json!({"id": id})),
                Err(format!("There's no review {id}"))
            );
        }

        let answer = ReviewAnswer { verdict: Verdict::Approved, comment: None, line_comments: Vec::new() };
        base.apply(&operator, Op::Answer { id: next, answer }).unwrap();
        let list = call(&mut base, &agent, "review_list", json!({"status": "approved"})).unwrap();
        assert!(
            list.starts_with(&format!("Review {next}"))
                && list.contains("[approved]")
                && list.ends_with("0 open comments"),
            "{list}"
        );
        assert_eq!(
            call(&mut base, &agent, "review_list", json!({"pending_for_operator": true})).unwrap(),
            "No reviews."
        );
        assert!(parse("review_list", &json!({"status": "done"})).is_err());
        assert!(parse("review_get", &json!({})).is_err());
    }

    #[test]
    fn reads_calls() {
        let call = parse(
            "task_create",
            &json!({"title": "Split the module", "assignee": "claude:opus", "blocked_by": ["t2"], "priority": "high"}),
        )
        .unwrap();
        let Call::Create(new) = call else { panic!("a new task") };
        assert_eq!(new.title, "Split the module");
        assert_eq!(new.assignee, Assignee::Unassigned);
        assert_eq!(new.agent, Some(AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None }));
        assert_eq!((new.blocked_by, new.priority, new.ready), (vec![TaskId(2)], Priority::High, true));

        let call = parse("task_update", &json!({"status": "blocked", "comment": "Needs a key"})).unwrap();
        assert_eq!(
            call,
            Call::Change {
                id: None,
                changes: vec![Change::Status { status: Status::Blocked, comment: Some("Needs a key".into()) }]
            }
        );
        let call = parse("task_complete", &json!({"id": "t4", "outcome": "Done on fix-login"})).unwrap();
        assert_eq!(
            call,
            Call::Change { id: Some(TaskId(4)), changes: vec![Change::Complete("Done on fix-login".into())] }
        );
        assert_eq!(parse("task_get", &json!({})).unwrap(), Call::Get(None));
        let Call::List { filter, .. } =
            parse("task_list", &json!({"status": ["to_do"], "assignee": "operator"})).unwrap()
        else {
            panic!("a list")
        };
        assert_eq!((filter.statuses, filter.assignee), (vec![Status::ToDo], Some(AssigneeFilter::Operator)));

        assert!(parse("task_update", &json!({})).is_err());
        assert!(
            parse("task_update", &json!({"status": "finished"})).unwrap_err().to_string().contains("isn't a status")
        );
        assert!(parse("task_create", &json!({"title": "x", "assignee": "gpt"})).is_err());
        assert!(parse("task_start", &json!({"id": "t1"})).is_err());
        let old_name = parse("task_update", &json!({"id": "t1", "status": "in_progress"})).unwrap();
        assert_eq!(
            old_name,
            Call::Change {
                id: Some(TaskId(1)),
                changes: vec![Change::Status { status: Status::InDevelopment, comment: None }]
            }
        );
        assert!(parse("task_delete", &json!({})).is_err());
        assert_eq!(
            parse("task_delete", &json!({"id": "t4"})).unwrap(),
            Call::Delete { id: TaskId(4), with_subtasks: false }
        );
        assert_eq!(
            parse("task_delete", &json!({"id": "t4", "with_subtasks": true})).unwrap(),
            Call::Delete { id: TaskId(4), with_subtasks: true }
        );
        assert!(parse("task_restore", &json!({})).is_err());
        assert_eq!(
            parse("task_restore", &json!({"id": "t4", "with_subtasks": true})).unwrap(),
            Call::Restore { id: TaskId(4), with_subtasks: true }
        );

        let call = parse(
            "request_review",
            &json!({
                "title": "Login fix",
                "summary": "Fixed the redirect.",
                "items": [{"type": "diff", "path": "src/login.rs", "line": 42}, {"type": "link", "url": "http://localhost:3000"}],
                "previous_review_id": "t12",
            }),
        )
        .unwrap();
        let Call::Review(new) = call else { panic!("a review") };
        assert_eq!(new.assignee, Assignee::Operator);
        let TaskKind::Review(request) = new.kind else { panic!("a review") };
        assert_eq!(request.previous, Some(TaskId(12)));
        assert_eq!(
            request.items,
            [
                ReviewItem::File { path: "src/login.rs".into(), line: Some(42), diff: true, version: None },
                ReviewItem::Link { url: "http://localhost:3000".into() }
            ]
        );
        assert!(parse("request_review", &json!({"title": "x"})).is_err());
        assert!(parse("request_review", &json!({"title": "x", "summary": "y", "items": [{"type": "pdf"}]})).is_err());
    }

    #[test]
    fn changes_become_ops_in_the_callers_project() {
        let caller = ThreadRef { project: "/p".into(), id: "a".into() };
        let op =
            Change::Attach { thread: None, executing: false }.op(TaskId(3), Path::new("/p"), Some(&caller)).unwrap();
        assert_eq!(op, Op::Attach { id: TaskId(3), thread: caller.clone(), executing: false });
        let op =
            Change::Attach { thread: None, executing: true }.op(TaskId(3), Path::new("/p"), Some(&caller)).unwrap();
        assert_eq!(op, Op::PickUp { id: TaskId(3), thread: caller, reported_model: None });
        let op = Change::Detach { thread: Some("b".into()) }.op(TaskId(3), Path::new("/p"), None).unwrap();
        assert_eq!(op, Op::Detach { id: TaskId(3), thread: ThreadRef { project: "/p".into(), id: "b".into() } });
    }

    #[test]
    fn task_attach_picks_up_work_in_the_calling_conversation() {
        use ar_store::thread_data::ThreadAction;
        use ar_store::threads::{ThreadMeta, ThreadState};

        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let caller = ThreadRef { project: "/p".into(), id: "caller".into() };
        let worker = ThreadRef { project: caller.project.clone(), id: "worker".into() };
        for thread in [&caller, &worker] {
            let meta: ThreadMeta = serde_json::from_value(json!({
                "id": thread.id, "agent": "claude", "title": thread.id,
                "state": "running", "model": "opus", "created": 1, "updated": 1
            }))
            .unwrap();
            let action = ThreadAction::Create { project: thread.project.clone(), meta };
            hub.apply(&ar_data::Actor::App, &action).unwrap();
        }
        let mut base = HubTasks::new(hub.clone()).unwrap();
        let role = Role::Agent { thread: caller.clone() };
        let call =
            |base: &mut HubTasks, tool, args| carry_out(base, &role, &caller, parse(tool, &args).unwrap()).unwrap();
        let new = NewTask {
            title: "Work here".into(),
            project: Some(caller.project.clone()),
            ready: true,
            ..NewTask::default()
        };
        let id = base.apply(&Role::Operator, Op::Create(new)).unwrap().created.unwrap();

        let denied =
            call(&mut base, "task_attach", json!({"id": id, "thread": worker.id, "executing": true})).unwrap_err();
        assert!(denied.contains("only their own thread"), "{denied}");
        assert_eq!(base.tasks().get(id).unwrap().status, Status::ToDo);
        assert!(base.tasks().get(id).unwrap().threads.executing.is_none());
        base.apply(&Role::App, Op::Attach { id, thread: worker.clone(), executing: true }).unwrap();

        let pickup = json!({"id": id, "executing": true});
        let conflict = call(&mut base, "task_attach", pickup.clone()).unwrap_err();
        assert!(conflict.contains("still working"), "{conflict}");
        assert_eq!(base.tasks().get(id).unwrap().threads.executing.as_ref(), Some(&worker));

        let stop = ThreadAction::SetState { id: worker.id, state: ThreadState::Idle, at: 2 };
        hub.apply(&ar_data::Actor::App, &stop).unwrap();
        let answer = call(&mut base, "task_attach", pickup).unwrap();
        assert!(answer.contains("in_development"), "{answer}");
        let task = base.tasks().get(id).unwrap();
        assert_eq!(task.threads.executing.as_ref(), Some(&caller));
        assert_eq!(task.assignee, Assignee::Operator);
        assert_eq!(task.review, Review::Operator);
        assert_eq!(task.agent, Some(AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None }));

        let answer = call(&mut base, "task_complete", json!({"outcome": "Finished here"})).unwrap();
        assert!(answer.contains("in_review"), "{answer}");
        let task = base.tasks().get(id).unwrap();
        assert_eq!(task.threads.executing.as_ref(), Some(&caller));
        assert_eq!(task.outcome.as_deref(), Some("Finished here"));
    }

    #[test]
    fn assignment_accepts_separate_fields_and_legacy_agents() {
        let spec = AgentSpec { kind: AgentKind::Codex, model: Some("gpt".into()), effort: Some("high".into()) };
        for (fields, party, agent) in [
            (
                json!({"assignee": "bot:planner", "agent": "codex", "model": "gpt", "effort": "high"}),
                Some(Assignee::Bot { id: "planner".into() }),
                AgentChange::Set(Some(spec.clone())),
            ),
            (json!({"assignee": "codex:gpt:high"}), Some(Assignee::Unassigned), AgentChange::Set(Some(spec))),
            (json!({"agent": null}), None, AgentChange::Set(None)),
        ] {
            let mut fields = fields;
            fields["id"] = json!("t1");
            assert_eq!(
                parse("task_assign", &fields).unwrap(),
                Call::Change { id: Some(TaskId(1)), changes: vec![Change::Assign { assignee: party, agent }] }
            );
        }
    }

    #[test]
    fn each_role_lists_its_tools_and_says_when_to_use_them() {
        for role in [ToolRole::Agent, ToolRole::Bot] {
            let names: Vec<String> =
                definitions(role).iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect();
            let mut expected: Vec<&str> = role.tools().to_vec();
            expected.sort_unstable();
            let mut listed: Vec<&str> = names.iter().map(String::as_str).collect();
            listed.sort_unstable();
            assert_eq!(listed, expected);
            for tool in definitions(role) {
                assert!(tool["description"].as_str().unwrap().contains("Use it"), "{}", tool["name"]);
            }
        }
        assert!(ToolRole::Bot.tools().iter().chain(ToolRole::Agent.tools()).all(|tool| *tool != "task_start"));
        assert_eq!(ToolRole::parse("bot"), Some(ToolRole::Bot));
    }

    #[test]
    fn writes_tasks_as_text() {
        let mut tasks = Tasks::default();
        let role = Role::Operator;
        let new = |title: &str| NewTask { title: title.into(), ready: true, ..NewTask::default() };
        let parent = tasks.apply(&role, Op::Create(new("Ship search")), 1).unwrap().created.unwrap();
        let child =
            NewTask { parent: Some(parent), priority: Priority::High, purpose: "Wire it up.".into(), ..new("UI") };
        let child = tasks.apply(&role, Op::Create(child), 1).unwrap().created.unwrap();
        let applied = tasks.apply(&role, Op::Comment { id: child, text: "Use the box".into() }, 2).unwrap();
        let history: Vec<Entry> = applied.entries.into_iter().map(|(_, entry)| entry).collect();
        let store = FileStore::new("/data/tasks");
        let text = full(&tasks, tasks.get(child).unwrap(), &history, &store);
        assert!(text.starts_with("t2 [to_do, high] UI (unassigned)"), "{text}");
        assert!(text.contains("Part of: t1 [to_do] Ship search"), "{text}");
        assert!(text.contains("Wire it up.") && text.contains("- the operator commented: Use the box"), "{text}");
        let all: Vec<&Task> = tasks.all().collect();
        assert_eq!(lines(&all).lines().count(), 2);
        assert_eq!(lines(&[]), "No tasks.");
    }

    /// `task_add_file` end to end on a data layer: the copy, the record, the
    /// comment showing it, and `task_get` giving its path.
    #[test]
    fn an_agent_adds_a_file_to_its_task() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join("shots")).unwrap();
        std::fs::write(project.join("shots/after.png"), b"png").unwrap();
        let hub = std::sync::Arc::new(ar_data::Hub::open(&dir.path().join("hub.db")).unwrap());
        let mut base = HubTasks::new(hub.clone()).unwrap();
        let caller = ThreadRef { project: project.clone(), id: "worker".into() };
        let new = NewTask {
            title: "Fix the layout".into(),
            project: Some(project.clone()),
            agent: Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None }),
            ready: true,
            ..NewTask::default()
        };
        let id = base.apply(&Role::Operator, Op::Create(new)).unwrap().created.unwrap();
        base.apply(&Role::Operator, Op::Start { id, thread: caller.clone() }).unwrap();
        let agent = Role::Agent { thread: caller.clone() };
        let call = |base: &mut HubTasks, tool: &str, arguments: Value| {
            let call = parse(tool, &arguments).unwrap();
            carry_out(base, &agent, &caller, call).unwrap()
        };

        // From the folder it works in, onto its own task, in a comment.
        let answer = call(&mut base, "task_add_file", json!({"path": "shots/after.png", "comment": "Fixed:"})).unwrap();
        let task = base.tasks().get(id).unwrap().clone();
        let kept = base.files().path(id, &task.files[0]);
        assert_eq!(answer, format!("Added after.png to {id}, kept at {}", kept.display()));
        assert_eq!(std::fs::read(&kept).unwrap(), b"png");
        assert_eq!(task.files[0].added_by, agent.actor());
        let comment = base.history(id).into_iter().find_map(|entry| match entry.change {
            Changed::Comment { text } => Some(text),
            _ => None,
        });
        assert_eq!(comment.unwrap(), format!("Fixed:\n\n![after.png](<{}>)", task.files[0].link()));

        // task_get lists it, and links it from the comment, by its path.
        let text = call(&mut base, "task_get", json!({})).unwrap();
        assert!(
            text.contains(&format!(
                "Files:\n- after.png (image/png, 3 B, added by the agent of thread worker): {}",
                kept.display()
            )),
            "{text}"
        );
        assert!(text.contains(&format!("commented: Fixed:\n\n![after.png](<{}>)", kept.display())), "{text}");

        // Without a comment it's only listed; a missing file adds nothing.
        std::fs::write(dir.path().join("log.txt"), b"log").unwrap();
        let log = dir.path().join("log.txt").display().to_string();
        call(&mut base, "task_add_file", json!({"id": id.to_string(), "path": log})).unwrap();
        assert_eq!(base.tasks().get(id).unwrap().files.len(), 2);
        assert!(call(&mut base, "task_add_file", json!({"path": "nope.png"})).is_err());
        assert!(parse("task_add_file", &json!({})).is_err());
        assert_eq!(base.tasks().get(id).unwrap().files.len(), 2);
    }
}
