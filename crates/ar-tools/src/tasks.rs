//! The task tools: what agents and bots see of the tasks, the calls they
//! make read into [`Call`]s for the app to carry out, and the tasks written
//! back as text.
//!
//! Agents get the tools for their own task (update it, comment, complete it,
//! make subtasks, read every repo's tasks); bots also assign tasks. Moving
//! an agent's task to `in_development` starts its agent. The server lists the tools of its role; the app checks every call
//! against the caller's role itself (`ar_tasks::permissions`), whatever the
//! server lists.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

use ar_agents::AgentKind;
use ar_tasks::history::{Cause, Change as Changed, Entry, PlanEvent};
use ar_tasks::keys;
use ar_tasks::mentions::{self, Mentionable};
use ar_tasks::model::{
    LineComment, LineRange, ReviewAnswer, ReviewChange, ReviewItem, ReviewReply, ReviewRequest, ReviewState, Verdict,
};
use ar_tasks::plan::{PlanState, PlanVersion};
use ar_tasks::query::{AssigneeFilter, Filter};
use ar_tasks::{
    Actor, AgentChange, AgentSpec, Applied, Assignee, CodeReview, Edit, FileStore, Host, NewHost, NewReview, NewTask,
    Op, Party, Priority, Project, ProjectId, ReviewId, ReviewOn, ReviewRef, Role, Status, Task, TaskId, Tasks,
    ThreadRef,
};

/// Who the tool server serves, for which tools it lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRole {
    /// An agent working in a thread.
    Agent,
    /// An agent working for a bot: an agent's tools without `request_review`,
    /// since the bot opens the review of its work.
    Worker,
    /// A bot, which plans as tasks and hands them to agents.
    Bot,
}

impl ToolRole {
    pub fn name(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Worker => "worker",
            Self::Bot => "bot",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "agent" => Some(Self::Agent),
            "worker" => Some(Self::Worker),
            "bot" => Some(Self::Bot),
            _ => None,
        }
    }

    /// The task tools of this role.
    pub fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Agent => AGENT_TOOLS,
            Self::Worker => WORKER_TOOLS,
            Self::Bot => BOT_TOOLS,
        }
    }
}

const AGENT_TOOLS: &[&str] = &[
    "task_get",
    "task_list",
    "task_create",
    "task_plan",
    "task_update",
    "task_comment",
    "task_add_file",
    "task_complete",
    "task_attach",
    "task_delete",
    "task_restore",
    "task_pause",
    "task_resume",
    "request_review",
    "review_list",
    "review_get",
    "review_comment",
    "review_answer",
    "review_add_reviewer",
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_stop",
    "thread_rename",
    "thread_watch",
    "thread_answer",
    "thread_permit",
    "thread_continue_with",
    "process_start",
    "process_list",
    "process_logs",
    "process_stop",
    "task_assign",
];
/// An agent working for a bot has no `request_review`: it finishes with
/// `task_complete`, and the bot opens the review.
const WORKER_TOOLS: &[&str] = &[
    "task_get",
    "task_list",
    "task_create",
    "task_plan",
    "task_update",
    "task_comment",
    "task_add_file",
    "task_complete",
    "task_attach",
    "task_delete",
    "task_restore",
    "task_pause",
    "task_resume",
    "review_list",
    "review_get",
    "review_comment",
    "review_answer",
    "review_add_reviewer",
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_stop",
    "thread_rename",
    "thread_watch",
    "thread_answer",
    "thread_permit",
    "thread_continue_with",
    "process_start",
    "process_list",
    "process_logs",
    "process_stop",
    "task_assign",
];
const BOT_TOOLS: &[&str] = &[
    "task_get",
    "task_list",
    "task_create",
    "task_plan",
    "task_update",
    "task_comment",
    "task_add_file",
    "task_complete",
    "task_attach",
    "task_delete",
    "task_restore",
    "task_pause",
    "task_resume",
    "task_assign",
    "request_review",
    "review_list",
    "review_get",
    "review_comment",
    "review_answer",
    "review_add_reviewer",
    "automation_create",
    "automation_list",
    "automation_update",
    "automation_pause",
    "automation_delete",
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_stop",
    "thread_rename",
    "thread_watch",
    "thread_answer",
    "thread_permit",
    "thread_continue_with",
    "process_start",
    "process_list",
    "process_logs",
    "process_stop",
    "report_to_main",
    "repo_lock",
    "repo_unlock",
];

/// A task tool's call, read; `None` ids mean the caller's own task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Document(crate::documents::Call),
    Project(crate::projects::Call),
    Get(Option<TaskId>),
    List {
        filter: Filter,
        mine: bool,
        /// A project's name or id, looked up when the call is answered.
        project: Option<String>,
    },
    Create {
        new: NewTask,
        /// A project's name or id, looked up when the call is answered.
        project: Option<String>,
    },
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
    /// Ask for a review of work: its ticket's review, opened or updated.
    Review {
        new: Box<NewReview>,
        target: Option<String>,
        /// The head branch to review in `new.repo`, whatever is checked out there.
        branch: Option<String>,
    },
    /// Keep a copy of the file at `path` (from the caller's folder, when
    /// relative) with a task, in a comment that embeds it when there's one.
    AddFile {
        id: Option<TaskId>,
        path: PathBuf,
        comment: Option<String>,
    },
    ReviewList(ReviewFilter),
    ReviewGet(ReviewRef),
    /// Say something in a review's thread (or start one on a file), or resolve it; or, naming neither, comment
    /// on the review's conversation. A reply opens a resolved thread again.
    ReviewComment {
        review: ReviewRef,
        thread: Option<u64>,
        text: Option<String>,
        resolve: Option<bool>,
        path: Option<String>,
        lines: Option<LineRange>,
        /// Posted to the review's host as the operator, at their request.
        for_operator: bool,
    },
    /// Answer a review: a bot's own answer, or the user's as an agent heard it.
    ReviewAnswer {
        review: ReviewRef,
        answer: ReviewAnswer,
        /// Posted to the review's host as the operator, at their request.
        for_operator: bool,
    },
    /// Ask `party` to review it too, telling them `note`.
    ReviewAddReviewer {
        review: ReviewRef,
        party: Party,
        note: Option<String>,
    },
    /// The work of a review was merged into its base branch as `commit`,
    /// which the app looks up.
    ReviewMerged {
        review: ReviewRef,
        commit: String,
    },
    /// The work of a ticket was squash-merged directly, to be verified by the app.
    WorkMerged {
        id: TaskId,
        commit: String,
    },
    /// Pause the work on a task: stop its thread's turn and hold the thread
    /// until it's resumed, or until `until` (Unix seconds), saying why.
    Pause {
        id: Option<TaskId>,
        reason: Option<String>,
        until: Option<i64>,
    },
    /// Resume the work on a task that was paused.
    Resume {
        id: Option<TaskId>,
    },
    /// Read a task's Plan, write its next version, or decide the one proposed.
    Plan {
        id: Option<TaskId>,
        act: PlanCall,
    },
}

/// What `task_plan` does with a task's Plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanCall {
    /// Read it: version `version`, or the one that matters now.
    Get { version: Option<u32> },
    /// Write its next version.
    Write(String),
    /// Approve version `version` (the one proposed when `None`), or send it back with `note`.
    Decide { version: Option<u32>, approve: bool, note: Option<String> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewFilter {
    status: Option<ReviewStatus>,
    ticket: Option<TaskId>,
    repo: Option<PathBuf>,
    pending_for_operator: bool,
}

/// Where a review stands, as `review_list` filters by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReviewStatus {
    /// Waiting on its reviewer.
    Open,
    /// Open, waiting on its author.
    ChangesRequested,
    Approved,
    Merged,
    Closed,
}

impl ReviewStatus {
    fn of(review: &CodeReview) -> Option<Self> {
        Some(match review.state() {
            ReviewState::WaitingOnReviewer => Self::Open,
            ReviewState::ChangesRequested => Self::ChangesRequested,
            ReviewState::Approved => Self::Approved,
            ReviewState::Merged => Self::Merged,
            ReviewState::Closed | ReviewState::Cancelled => Self::Closed,
            ReviewState::Chose(_) => return None,
        })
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
    /// Put it in the project a name or id says, or take it out of its project (`None`).
    Project(Option<String>),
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
    /// A comment to post on the ticket's host as the operator, at their request.
    CommentForOperator(String),
    Watch(bool),
    Complete(String),
}

impl Change {
    /// The op for task `id`; threads are in `repo`, the caller's thread
    /// is `caller`.
    pub fn op(self, id: TaskId, repo: &Path, caller: Option<&ThreadRef>) -> Result<Op> {
        let thread = |thread: Option<String>| -> Result<ThreadRef> {
            match thread {
                Some(id) => Ok(ThreadRef { repo: repo.to_path_buf(), id }),
                None => caller.cloned().context("Say which thread"),
            }
        };
        Ok(match self {
            Self::Edit(edit) => Op::Edit { id, edit },
            Self::Status { status, comment } => Op::SetStatus { id, status, comment },
            Self::Assign { assignee, agent } => Op::Assign { id, assignee, agent },
            Self::Project(_) => bail!("A project is looked up before the change is made"),
            Self::Parent(parent) => Op::SetParent { id, parent },
            Self::Block(by) => Op::Block { id, by },
            Self::Unblock(by) => Op::Unblock { id, by },
            Self::Attach { thread: None, executing: true } => {
                Op::PickUp { id, thread: thread(None)?, reported_model: None }
            }
            Self::Attach { thread: linked, executing } => Op::Attach { id, thread: thread(linked)?, executing },
            Self::Detach { thread: linked } => Op::Detach { id, thread: thread(linked)? },
            Self::Comment(text) => Op::Comment { id, text },
            Self::CommentForOperator(text) => Op::CommentForOperator { id, text },
            Self::Watch(watch) => Op::SetWatch { id, watch },
            Self::Complete(outcome) => Op::Complete { id, outcome },
        })
    }
}

/// Where task calls are carried out: the tasks as they are, and their changes.
pub trait TaskBase {
    fn hub(&self) -> &ar_data::Hub;
    fn tasks(&self) -> &Tasks;
    /// Applies `op` for `role`, all of it or nothing; what it changed, or why not.
    fn apply(&mut self, role: &Role, op: Op) -> std::result::Result<Applied, String>;
    /// Everything that happened to `id`, oldest first.
    fn history(&self, id: TaskId) -> Vec<Entry>;
    /// Where the tasks' files are kept.
    fn files(&self) -> FileStore;
    /// Whom a comment can mention: the operator and the bots, by their names.
    fn mentionable(&self) -> Vec<Mentionable>;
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
    fn hub(&self) -> &ar_data::Hub {
        &self.hub
    }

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

    fn mentionable(&self) -> Vec<Mentionable> {
        let operator = self.hub.read(ar_tasks::people::all).ok().and_then(|people| people.into_iter().next());
        let mut parties = vec![Mentionable::operator(operator.as_ref().map(|person| person.name.as_str()))];
        let bots = self.hub.read(ar_store::bots::all).unwrap_or_default();
        parties.extend(bots.iter().filter(|bot| bot.deleted.is_none()).map(|bot| Mentionable::bot(&bot.id, &bot.name)));
        parties
    }

    fn files(&self) -> FileStore {
        FileStore::of_hub(&self.hub)
    }
}

/// Carries out `call` by `role`, from the thread `caller` working in `folder`,
/// on `base`: what the tool answers. Review requests and merge reports come
/// back as they are, for the app to carry out with the work's repository.
pub fn carry_out(
    base: &mut impl TaskBase,
    role: &Role,
    caller: &ThreadRef,
    folder: &Path,
    call: Call,
) -> std::result::Result<std::result::Result<String, String>, Box<Call>> {
    if matches!(
        call,
        Call::Review { .. }
            | Call::ReviewMerged { .. }
            | Call::WorkMerged { .. }
            | Call::Pause { .. }
            | Call::Resume { .. }
    ) {
        return Err(Box::new(call));
    }
    let answered = answer(base, role, caller, folder, call);
    let tasks = base.tasks();
    Ok(answered.map(|text| show_keys(tasks, &text)).map_err(|text| show_keys(tasks, &text)))
}

/// `text` with each hosted id in it (`h42`, `q3`), which an answer prints where it holds only an id,
/// shown as the key people know it by (`WW-9514`, `agent-review#123`). Words that merely look
/// like one are left alone: only an id the tasks keep is changed.
pub fn show_keys(tasks: &Tasks, text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, shown: &mut String| {
        let key = word
            .strip_prefix('h')
            .and_then(|digits| digits.parse::<u64>().ok().map(TaskId::hosted))
            .and_then(|id| tasks.get_including_deleted(id).map(Task::key));
        let key = key.or_else(|| {
            let id = word.strip_prefix('q')?.parse::<u64>().ok().map(ReviewId::hosted)?;
            tasks.review(id).map(CodeReview::key)
        });
        shown.push_str(key.as_deref().unwrap_or(word));
        word.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            word.push(c);
        } else {
            flush(&mut word, &mut shown);
            shown.push(c);
        }
    }
    flush(&mut word, &mut shown);
    shown
}

fn answer(
    base: &mut impl TaskBase,
    role: &Role,
    caller: &ThreadRef,
    folder: &Path,
    call: Call,
) -> std::result::Result<String, String> {
    // The task it works on, or the one it plans.
    let own = base.tasks().executed_by(caller).or_else(|| base.tasks().planned_by(caller)).map(|task| task.id);
    let resolve = |id: Option<TaskId>| id.or(own).ok_or_else(|| "You have no task here; give the task's id".to_owned());
    match call {
        Call::Document(request) => document_answer(base, role, own, request),
        Call::Project(request) => crate::projects::answer(base.hub(), role, request),
        Call::Get(id) => {
            let id = resolve(id)?;
            let tasks = base.tasks();
            let Some(task) = tasks.get(id) else {
                // A review that was a task is named by the id it had.
                return Err(match review_named(tasks, ReviewRef::Task(id)) {
                    Ok(review) => format!("{id} is Review {}: read it with review_get", review.id),
                    Err(_) => format!("There's no task {id}"),
                });
            };
            let project = match task.project {
                Some(key) => {
                    base.hub().read(|read| ar_tasks::projects::project(read, key)).map_err(|err| err.to_string())?
                }
                None => None,
            };
            let mut answer = full_in(tasks, task, project.as_ref(), &base.history(id), &base.files());
            answer.push_str(&crate::documents::ticket_links(base.hub(), id)?);
            Ok(answer)
        }
        Call::AddFile { id, path, comment } => {
            let id = resolve(id)?;
            base.tasks().get(id).ok_or(format!("There's no task {id}"))?;
            let path = folder.join(path);
            let store = base.files();
            let file = store
                .add(id, &path, &role.actor(), 0)
                .map_err(|err| format!("Could not keep {} with {id}: {err}", path.display()))?;
            let mentionable = base.mentionable();
            let comment = comment.map(|text| {
                let embed = ar_tasks::files::embed(&file.name, &file.link(), file.is_image());
                mentions::resolve(&format!("{}\n\n{embed}", text.trim_end()), &mentionable)
            });
            if let Err(err) = base.apply(role, Op::AddFiles { id, files: vec![file.clone()], comment }) {
                if let Err(removed) = store.remove(id, &file.id) {
                    tracing::warn!("Could not remove the copy of {} not added to {id}: {removed}", file.name);
                }
                return Err(err);
            }
            let embed = ar_tasks::files::embed(&file.name, &file.link(), file.is_image());
            Ok(format!(
                "Added {} to {id}, kept at {}. Embed it in a text of {id} with {embed}",
                file.name,
                store.path(id, &file).display()
            ))
        }
        Call::List { mut filter, mine, project } => {
            if mine {
                filter.created_by = Some(role.actor());
            }
            if let Some(project) = project {
                filter.project = Some(Some(project_named(base.hub(), &project)?));
            }
            Ok(lines(&base.tasks().list(&filter)))
        }
        Call::Create { mut new, project } => {
            if let Some(project) = project {
                new.project = Some(project_named(base.hub(), &project)?);
            }
            let store = base.files();
            let upload = upload(&store, &new.purpose, folder, None, role)?;
            new.purpose.clone_from(&upload.text);
            new.files.clone_from(&upload.files);
            let created = base.apply(role, Op::Create(new)).map(|applied| applied.created);
            let Some(id) = created.as_ref().ok().copied().flatten() else {
                upload.discard(&store);
                return Err(created.err().unwrap_or_else(|| "The task wasn't made".into()));
            };
            keep(&store, &upload, id);
            let task = base.tasks().get(id).ok_or("The task wasn't made")?;
            let hosted = match &task.remote {
                Some(remote) => format!(
                    "\nIt is in {} (a team issue): it shows here now and gets its key there once {} answers. \
                     Its repo, agent and plan stay here.",
                    remote.host, remote.host
                ),
                None => String::new(),
            };
            Ok(format!("Made {}{hosted}", line(task)))
        }
        Call::Delete { id, with_subtasks } => {
            let on_host = base.tasks().get(id).and_then(|task| task.remote.as_ref()).map(|remote| remote.host);
            base.apply(role, Op::Delete { id, with_subtasks })?;
            Ok(match on_host {
                Some(host) => format!("Deleted {id}; it is archived in {host} too"),
                None => format!("Deleted {id}"),
            })
        }
        Call::Restore { id, with_subtasks } => {
            let applied = base.apply(role, Op::Restore { id, with_subtasks })?;
            let restored = applied.changed().into_iter().filter(|task| base.tasks().get(*task).is_some());
            Ok(format!("Restored {}", restored.map(|task| task.to_string()).collect::<Vec<_>>().join(", ")))
        }
        Call::Change { id, changes } => {
            let id = resolve(id)?;
            let repo = base.tasks().get(id).and_then(|task| task.repo.clone());
            let repo = repo.unwrap_or_else(|| caller.repo.clone());
            // The files its texts link are copied first, so a missing one changes nothing.
            let store = base.files();
            let mut uploads = Vec::new();
            for change in &changes {
                let (Change::Edit(Edit { purpose: Some(text), .. })
                | Change::Comment(text)
                | Change::CommentForOperator(text)
                | Change::Status { comment: Some(text), .. }) = change
                else {
                    uploads.push(None);
                    continue;
                };
                match upload(&store, text, folder, Some(id), role) {
                    Ok(upload) => uploads.push(Some(upload)),
                    Err(err) => {
                        uploads.iter().flatten().for_each(|upload| upload.discard(&store));
                        return Err(err);
                    }
                }
            }
            let assigned = changes
                .iter()
                .any(|change| matches!(change, Change::Assign { assignee: Some(Assignee::Bot { .. }), .. }));
            let mut pending: std::collections::VecDeque<_> = changes.into_iter().zip(uploads).collect();
            while let Some((change, upload)) = pending.pop_front() {
                if let Err(err) = apply_change(base, role, caller, &repo, id, change, upload.as_ref()) {
                    let left = pending.iter().filter_map(|(_, upload)| upload.as_ref());
                    upload.iter().chain(left).for_each(|upload| upload.discard(&store));
                    return Err(err);
                }
                if let Some(upload) = upload {
                    keep(&store, &upload, id);
                }
            }
            let task = base.tasks().get(id).ok_or(format!("There's no task {id}"))?;
            Ok(line(task) + &delegation_note(task, assigned))
        }
        Call::Review { .. } | Call::ReviewMerged { .. } | Call::WorkMerged { .. } => {
            Err("Only the app opens reviews and verifies merges".into())
        }
        Call::Pause { .. } | Call::Resume { .. } => Err("Only the app pauses and resumes work".into()),
        Call::Plan { id, act } => {
            let id = resolve(id)?;
            plan_answer(base, role, caller, id, act)
        }
        Call::ReviewList(filter) => Ok(review_lines(base.tasks(), &filter)),
        Call::ReviewGet(name) => Ok(full_review(review_named(base.tasks(), name)?)),
        Call::ReviewComment { review, thread, mut text, resolve, path, lines, for_operator } => {
            let id = review_named(base.tasks(), review)?.id;
            let texts = review_uploads(base, role, folder, id, text.iter_mut().collect())?;
            let done = review_comment(base, role, id, thread, text, resolve, path, lines, for_operator);
            keep_review_texts(base, id, texts, done.is_ok());
            done
        }
        Call::ReviewAddReviewer { review, party, note } => {
            let id = review_named(base.tasks(), review)?.id;
            base.apply(role, Op::AddReviewer { id, party: party.clone(), note })?;
            let review = base.tasks().review(id).ok_or("The review is gone")?;
            Ok(format!("Review {id} now waits on {}", reviewer_names(review)))
        }
        Call::ReviewAnswer { review, mut answer, for_operator } => {
            let id = review_named(base.tasks(), review)?.id;
            let host = host_note(base.tasks(), id, role, for_operator);
            let mut slots: Vec<&mut String> = answer.comment.iter_mut().collect();
            slots.extend(answer.line_comments.iter_mut().map(|comment| &mut comment.text));
            slots.extend(answer.replies.iter_mut().map(|reply| &mut reply.text));
            let texts = review_uploads(base, role, folder, id, slots)?;
            let op = Op::Answer { id, answer };
            let done = base.apply(role, if for_operator { Op::ForOperator(Box::new(op)) } else { op }).map(|_| ());
            keep_review_texts(base, id, texts, done.is_ok());
            done?;
            let review = base.tasks().review(id).ok_or("The review is gone")?;
            // What its requester is told, which is what to do next when that's the caller.
            Ok(ar_tasks::sync::answer_message(id, &review.request, review.repo.as_deref()) + &host)
        }
    }
}

/// What a review comment or answer says of where it went, for a pull request from GitHub: the
/// operator's own are sent, and a bot's or agent's stay in Agent Hub unless posted for the operator.
fn host_note(tasks: &Tasks, id: ReviewId, role: &Role, for_operator: bool) -> String {
    if !tasks.review(id).is_some_and(CodeReview::on_github) {
        return String::new();
    }
    if for_operator || *role == Role::Operator {
        " It was posted on GitHub as the operator.".into()
    } else {
        " It stays in Agent Hub, not on GitHub: set for_operator only when the operator asked you to post it there."
            .into()
    }
}

/// Comments on review `id` as `review_comment` says, with `text` already uploaded.
#[allow(clippy::too_many_arguments)]
fn review_comment(
    base: &mut impl TaskBase,
    role: &Role,
    id: ReviewId,
    thread: Option<u64>,
    text: Option<String>,
    resolve: Option<bool>,
    path: Option<String>,
    lines: Option<LineRange>,
    for_operator: bool,
) -> std::result::Result<String, String> {
    let wrap = |op: Op| if for_operator { Op::ForOperator(Box::new(op)) } else { op };
    let host = host_note(base.tasks(), id, role, for_operator);
    if thread.is_none() && path.as_deref().is_none_or(|path| path.trim().is_empty()) {
        base.apply(role, wrap(Op::ReviewComment { id, thread, text, resolve, path, lines, code: None }))?;
        return Ok(format!("Commented on review {id}{host}"));
    }
    let said = text.as_deref().is_some_and(|text| !text.trim().is_empty());
    // A reply to a resolved thread opens it again: say so.
    let resolved = |tasks: &Tasks| {
        let request = &tasks.review(id)?.request;
        thread.and_then(|thread| request.thread(thread)).map(|thread| thread.resolved)
    };
    let before = resolved(base.tasks());
    base.apply(role, wrap(Op::ReviewComment { id, thread, text, resolve, path, lines, code: None }))?;
    let changed = before.is_some() && resolved(base.tasks()) != before;
    let request = &base.tasks().review(id).ok_or("The review is gone")?.request;
    // A new thread is the last one.
    let thread = thread.or_else(|| request.threads.last().map(|thread| thread.id)).unwrap_or_default();
    let state = request.thread(thread).map_or("open", thread_state);
    Ok(match (said, resolve.is_some() || changed) {
        (true, true) => format!("Said in thread {thread} of review {id}, now {state}{host}"),
        (true, false) => format!("Said in thread {thread} of review {id}{host}"),
        (false, _) => format!("Thread {thread} of review {id} is {state}{host}"),
    })
}

/// Copies the local files the `texts` of review `id` link, for the review's home
/// ([`FileStore::review_home`]: its ticket's folder, else one of its own), and
/// rewrites their links. A missing file refuses the call with nothing changed.
fn review_uploads(
    base: &mut impl TaskBase,
    role: &Role,
    folder: &Path,
    id: ReviewId,
    texts: Vec<&mut String>,
) -> std::result::Result<Vec<ar_tasks::files::Upload>, String> {
    let store = base.files();
    let home = store.review_home(base.tasks().review(id).ok_or("The review is gone")?);
    let mut uploads: Vec<ar_tasks::files::Upload> = Vec::new();
    for text in texts {
        match store.upload_in(text, folder, Some(&home), &role.actor(), 0) {
            Ok(upload) => {
                text.clone_from(&upload.text);
                uploads.push(upload);
            }
            Err(err) => {
                for upload in &uploads {
                    upload.discard(&store);
                }
                return Err(format!("{err}; nothing was changed"));
            }
        }
    }
    Ok(uploads)
}

/// Keeps the files of `uploads` with review `id` once its texts are saved, or drops them.
fn keep_review_texts(base: &mut impl TaskBase, id: ReviewId, uploads: Vec<ar_tasks::files::Upload>, saved: bool) {
    let store = base.files();
    let home = base.tasks().review(id).map(|review| store.review_home(review));
    for upload in uploads {
        match home.as_deref().filter(|_| saved) {
            Some(home) => {
                if let Err(err) = upload.keep_in(&store, home) {
                    tracing::warn!("Could not keep the files of a text of {id}: {err}");
                }
            }
            None => upload.discard(&store),
        }
    }
}

/// The project a tool's argument names (its name or id), or why there's none.
fn project_named(hub: &ar_data::Hub, text: &str) -> std::result::Result<ProjectId, String> {
    crate::projects::named(hub, text)
}

/// What a document tool answers. Editing a ticket's plan is writing a version of its Plan, which
/// the ticket's rules decide on and the app follows as any plan written.
fn document_answer(
    base: &mut impl TaskBase,
    role: &Role,
    own: Option<TaskId>,
    request: crate::documents::Call,
) -> std::result::Result<String, String> {
    if let crate::documents::Call::DocUpdate { key, text, note } = &request {
        let found = base.hub().read(|read| ar_tasks::documents::plan_of(read, *key)).map_err(|err| err.to_string())?;
        if let Some(plan) = found {
            let (id, text, note) = (plan.task, text.clone(), note.clone());
            base.apply(role, Op::WritePlan { id, text, note })?;
            let version = base.tasks().plan(id).and_then(|plan| plan.latest()).map_or(0, |version| version.n);
            return Ok(format!("{{\n  \"key\": \"{key}\",\n  \"version\": {version}\n}}"));
        }
    }
    crate::documents::answer(base.hub(), role, own, request)
}

/// What `task_plan` answers for `act` on task `id`'s Plan, by `role` from `caller`.
fn plan_answer(
    base: &mut impl TaskBase,
    role: &Role,
    caller: &ThreadRef,
    id: TaskId,
    act: PlanCall,
) -> std::result::Result<String, String> {
    let task = base.tasks().get(id).ok_or(format!("There's no task {id}"))?;
    let assignee = assignee_name(&task.assignee);
    match act {
        PlanCall::Get { version } => {
            let Some(plan) = base.tasks().plan(id) else {
                return Ok(format!("{id} has no plan yet. Write one with task_plan (plan)."));
            };
            let shown = match version {
                Some(n) => plan.version(n).ok_or(format!("{id}'s plan has no version {n}"))?,
                None => plan.current().ok_or(format!("{id} has no plan yet"))?,
            };
            let document = plan.document.map_or_default(|key| format!(", {key}"));
            let mut text = format!(
                "Plan of {id} ({}){document}, {}\n\n{}",
                task.title,
                plan_version_line(shown),
                shown.text.trim()
            );
            if plan.versions.len() > 1 {
                text.push_str("\n\nVersions:");
                for version in &plan.versions {
                    let _ = write!(text, "\n- {}", plan_version_line(version));
                }
            }
            Ok(text)
        }
        PlanCall::Write(text) => {
            base.apply(role, Op::WritePlan { id, text, note: None })?;
            let plan = base.tasks().plan(id).ok_or("The plan wasn't written")?;
            let written = plan.latest().ok_or("The plan wasn't written")?;
            if written.state == PlanState::Approved {
                return Ok(format!("Wrote version {} of {id}'s plan, approved as you wrote it.", written.n));
            }
            let working = base.tasks().executed_by(caller).is_some_and(|task| task.id == id)
                || base.tasks().get(id).is_some_and(|task| task.threads.planner.as_ref() == Some(caller));
            let wait =
                if working { " End your turn now: you'll get a message when it's approved or sent back." } else { "" };
            Ok(format!("Proposed version {} of {id}'s plan: it waits on {assignee} to approve it.{wait}", written.n))
        }
        PlanCall::Decide { version, approve, note } => {
            let decided = match version {
                Some(n) => n,
                None => base
                    .tasks()
                    .plan(id)
                    .and_then(ar_tasks::plan::Plan::proposed)
                    .map(|version| version.n)
                    .ok_or(format!("No version of {id}'s plan waits on approval: give its version"))?,
            };
            let planning = base.tasks().get(id).is_some_and(Task::in_plan_flow);
            base.apply(role, Op::DecidePlan { id, version: Some(decided), approve, note })?;
            Ok(match (approve, planning) {
                (true, true) => format!(
                    "Approved version {decided} of {id}'s plan: it moves to to_do. Move it to in_development when it should be built."
                ),
                (false, true) => {
                    format!(
                        "Sent back version {decided} of {id}'s plan: its planner hears what you said and writes the next version."
                    )
                }
                (true, false) => {
                    format!("Approved version {decided} of {id}'s plan. Whoever works on it goes on with it.")
                }
                (false, false) => {
                    format!("Sent back version {decided} of {id}'s plan: its author hears what you said.")
                }
            })
        }
    }
}

/// A version of a Plan in a line: its number, where it stands, and by whom.
fn plan_version_line(version: &PlanVersion) -> String {
    let by = actor_name(&version.author);
    let mut line = format!("version {}: {} (written by {by})", version.n, version.state.label().to_lowercase());
    if let Some(decided) = &version.decided
        && decided.by != version.author
    {
        let how = if decided.approved { "approved" } else { "sent back" };
        let _ = write!(line, ", {how} by {}", actor_name(&decided.by));
    }
    if let Some(note) = version.decided.as_ref().and_then(|decided| decided.note.as_deref()) {
        let _ = write!(line, ": {note}");
    }
    line
}

/// `text`, written by `role` from `folder` for task `id` (`None`
/// for one being made), with the local files it links copied to be kept
/// with the task ([`FileStore::upload`]).
fn upload(
    store: &FileStore,
    text: &str,
    folder: &Path,
    id: Option<TaskId>,
    role: &Role,
) -> std::result::Result<ar_tasks::files::Upload, String> {
    store.upload(text, folder, id, &role.actor(), 0).map_err(|err| format!("{err}; nothing was changed"))
}

/// Keeps the files of `upload`, whose text task `id` now has.
fn keep(store: &FileStore, upload: &ar_tasks::files::Upload, id: TaskId) {
    if let Err(err) = upload.keep(store, id) {
        tracing::warn!("Could not keep the files of a text of {id}: {err}");
    }
}

/// Applies `change` to task `id`, with its text as `upload` made it, and
/// the files that keeps.
fn apply_change(
    base: &mut impl TaskBase,
    role: &Role,
    caller: &ThreadRef,
    repo: &Path,
    id: TaskId,
    change: Change,
    upload: Option<&ar_tasks::files::Upload>,
) -> std::result::Result<(), String> {
    let files = upload.map_or_else(Vec::new, |upload| upload.files.clone());
    // Plain `@name`s become mentions of the parties they name.
    let mentionable = base.mentionable();
    let said = |upload: &ar_tasks::files::Upload| mentions::resolve(&upload.text, &mentionable);
    let op = match (change, upload) {
        (Change::Project(name), _) => {
            let project = name.map(|name| project_named(base.hub(), &name)).transpose()?;
            Op::Edit { id, edit: Edit { project: Some(project), ..Edit::default() } }
        }
        (Change::Edit(mut edit), Some(upload)) => {
            edit.purpose = Some(upload.text.clone());
            base.apply(role, Op::Edit { id, edit })?;
            if files.is_empty() {
                return Ok(());
            }
            Op::AddFiles { id, files, comment: None }
        }
        // The comment says why the status changed; the files it shows are kept after.
        (Change::Status { status, .. }, Some(upload)) => {
            base.apply(role, Op::SetStatus { id, status, comment: Some(said(upload)) })
                .map_err(|err| blocking_hint(err, status, &mentionable))?;
            if files.is_empty() {
                return Ok(());
            }
            Op::AddFiles { id, files, comment: None }
        }
        (Change::Comment(_), Some(upload)) if files.is_empty() => Op::Comment { id, text: said(upload) },
        (Change::Comment(_), Some(upload)) => Op::AddFiles { id, files, comment: Some(said(upload)) },
        (Change::CommentForOperator(_), Some(upload)) => {
            if !files.is_empty() {
                base.apply(role, Op::AddFiles { id, files, comment: None })?;
            }
            Op::CommentForOperator { id, text: said(upload) }
        }
        (change, _) => change.op(id, repo, Some(caller)).map_err(|err| format!("{err:#}"))?,
    };
    let blocking = matches!(op, Op::SetStatus { status: Status::Blocked, .. });
    base.apply(role, op)
        .map(drop)
        .map_err(|err| if blocking { blocking_hint(err, Status::Blocked, &mentionable) } else { err })
}

/// `err`, refusing to block a task, with how to mention whom it waits on.
fn blocking_hint(err: String, status: Status, mentionable: &[Mentionable]) -> String {
    if status == Status::Blocked && err.contains("mention") {
        format!("{err}. {}", mentions::how_to_mention(mentionable))
    } else {
        err
    }
}

/// The review `name` names (its id, or a task id it had when reviews were
/// tasks).
pub fn review_named(tasks: &Tasks, name: ReviewRef) -> std::result::Result<&CodeReview, String> {
    tasks.review_named(name).ok_or(format!("There's no review {name}"))
}

fn thread_state(thread: &ar_tasks::model::CommentThread) -> &'static str {
    match (thread.resolved, thread.outdated) {
        (true, _) => "resolved",
        (false, true) => "outdated",
        (false, false) => "open",
    }
}

/// `arguments` with each key of an item on a host (`WW-9514`, `agent-review#123`), or one a
/// ticket had, named by its stored id, which [`parse`] reads. Keys it doesn't find stay as they
/// are, for `parse` to refuse. Looked up through the store's remote key index.
pub fn resolve_keys(read: &ar_data::Reader<'_>, tool: &str, arguments: &Value) -> Value {
    let mut resolved = arguments.clone();
    let Some(object) = resolved.as_object_mut() else { return resolved };
    let review_tool = tool.starts_with("review_");
    for (name, value) in object.iter_mut() {
        let is_review = name == "review" || (name == "id" && review_tool);
        let is_task = !is_review && matches!(name.as_str(), "id" | "parent" | "ticket" | "blocked_by");
        if !is_review && !is_task {
            continue;
        }
        let name_of = |text: &str| -> Option<Value> {
            let key = if is_review {
                keys::resolve_review(read, text).ok().flatten()?.key()
            } else {
                keys::resolve_task(read, text).ok().flatten()?.key()
            };
            Some(Value::String(key))
        };
        match value {
            Value::Array(items) => {
                for item in items {
                    if let Some(found) = item.as_str().and_then(name_of) {
                        *item = found;
                    }
                }
            }
            value => {
                if let Some(found) = value.as_str().and_then(name_of) {
                    *value = found;
                }
            }
        }
    }
    resolved
}

/// Reads the call of task tool `tool` with `arguments`.
pub fn parse(tool: &str, arguments: &Value) -> Result<Call> {
    if crate::documents::NAMES.contains(&tool) {
        return Ok(Call::Document(crate::documents::parse(tool, arguments)?));
    }
    if crate::projects::NAMES.contains(&tool) {
        return Ok(Call::Project(crate::projects::parse(tool, arguments)?));
    }
    let args = Args(arguments);
    // A review's id is a review id rather than a task's.
    let id = if tool == "review_get" { None } else { args.task("id")? };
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
                repo: args.repo().map(|repo| Some(PathBuf::from(repo))),
                project: None,
                assignee: args.text("assignee").map(assignee_filter).transpose()?,
                agent: args.text("agent").map(agent_kind).transpose()?,
                statuses,
                parent: args.task("parent")?,
                created_by: None,
                text: args.text("text").map(str::to_owned),
            };
            Call::List { filter, mine: args.flag("mine").unwrap_or(false), project: args.project() }
        }
        "task_create" => {
            let (assignee, agent) = assignment(&args)?;
            let new = NewTask {
                title: args.text("title").context("title is missing")?.to_owned(),
                purpose: args.text("purpose").unwrap_or_default().to_owned(),
                repo: args.repo().map(PathBuf::from),
                assignee: assignee.unwrap_or_default(),
                agent: match agent {
                    AgentChange::Set(agent) => agent,
                    AgentChange::Keep => None,
                },
                planner: planner_spec(&args)?.flatten(),
                strongest: args.flag("strongest").unwrap_or(false),
                priority: args.text("priority").map_or(Ok(Priority::Normal), priority)?,
                parent: args.task("parent")?,
                blocked_by: args.tasks("blocked_by")?,
                // Deprecated: who the finished work went to now watches it.
                watchers: args.text("review").map(review).transpose()?.into_iter().flatten().collect(),
                ready: args.flag("ready").unwrap_or(true),
                watch: args.watch()?.unwrap_or(false),
                plan: arguments.get("plan").and_then(Value::as_str).map(str::to_owned),
                host: new_host(&args)?,
                ..NewTask::default()
            };
            Call::Create { new, project: args.project() }
        }
        "task_update" => {
            let mut changes = Vec::new();
            let edit = Edit {
                title: args.text("title").map(str::to_owned),
                purpose: arguments.get("purpose").and_then(Value::as_str).map(str::to_owned),
                priority: args.text("priority").map(priority).transpose()?,
                outcome: arguments.get("outcome").and_then(Value::as_str).map(|o| Some(o.to_owned())),
                repo: match arguments.get("repo") {
                    None => None,
                    Some(Value::Null) => Some(None),
                    Some(value) => Some(Some(PathBuf::from(
                        value
                            .as_str()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .context("repo must name a folder")?,
                    ))),
                },
                strongest: args.flag("strongest"),
                planner: planner_spec(&args)?,
                project: None,
            };
            if edit != Edit::default() {
                changes.push(Change::Edit(edit));
            }
            changes.extend(args.project_change()?);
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
            let change = if args.flag("for_operator").unwrap_or(false) {
                Change::CommentForOperator(text)
            } else {
                Change::Comment(text)
            };
            Call::Change { id, changes: vec![change] }
        }
        "task_pause" => {
            Call::Pause { id, reason: args.text("reason").map(str::to_owned), until: pause_until(arguments, now())? }
        }
        "task_resume" => Call::Resume { id },
        "task_plan" => {
            let version = match arguments.get("version") {
                None | Some(Value::Null) => None,
                Some(version) => Some(
                    version
                        .as_u64()
                        .and_then(|version| u32::try_from(version).ok())
                        .filter(|version| *version > 0)
                        .context("version is a version's number, such as 2")?,
                ),
            };
            let text = arguments.get("plan").and_then(Value::as_str).filter(|text| !text.trim().is_empty());
            let act = match (text, args.text("decision")) {
                (Some(_), Some(_)) => bail!("Write a plan or decide one, not both"),
                (Some(text), None) => PlanCall::Write(text.to_owned()),
                (None, Some(decision)) => PlanCall::Decide {
                    version,
                    approve: match decision {
                        "approve" => true,
                        "reject" => false,
                        _ => bail!("decision is approve or reject"),
                    },
                    note: args.text("note").map(str::to_owned),
                },
                (None, None) => PlanCall::Get { version },
            };
            Call::Plan { id, act }
        }
        "task_add_file" => Call::AddFile {
            id,
            path: PathBuf::from(args.text("path").context("path is missing")?),
            comment: args.text("comment").map(str::to_owned),
        },
        "task_complete" => {
            if let Some(commit) = args.text("commit") {
                if arguments.get("outcome").is_some() {
                    bail!("Give the squash commit or an outcome");
                }
                return Ok(Call::WorkMerged { id: id.context("id is missing")?, commit: commit.to_owned() });
            }
            let outcome = args.text("outcome").context("outcome is missing")?.to_owned();
            Call::Change { id, changes: vec![Change::Complete(outcome)] }
        }
        "request_review" => {
            let request = ReviewRequest {
                summary: args.text("summary").context("summary is missing")?.to_owned(),
                items: review_items(arguments.get("items"))?,
                ..ReviewRequest::default()
            };
            let target = arguments
                .get("target")
                .map(|target| target.as_str().filter(|target| !target.is_empty()).context("target must name a branch"))
                .transpose()?
                .map(str::to_owned);
            if arguments.get("reviewer").is_some() {
                bail!(
                    "A review waits on whom the work is for (its ticket's assignee, or whoever started this thread), \
                     not on whom you pick: leave out reviewer. They can add reviewers with review_add_reviewer."
                );
            }
            let branch = arguments
                .get("branch")
                .map(|branch| {
                    branch
                        .as_str()
                        .map(str::trim)
                        .filter(|branch| !branch.is_empty())
                        .context("branch must name a branch")
                })
                .transpose()?
                .map(str::to_owned);
            Call::Review {
                new: Box::new(NewReview {
                    title: args.text("title").context("title is missing")?.to_owned(),
                    ticket: args.task("ticket")?,
                    repo: args.repo().map(PathBuf::from),
                    request,
                    ..NewReview::default()
                }),
                target,
                branch,
            }
        }
        "review_list" => Call::ReviewList(ReviewFilter {
            status: serde_json::from_value(arguments["status"].clone())
                .context("status is open, changes_requested, approved, merged or closed")?,
            ticket: args.task("ticket")?,
            repo: args.repo().map(PathBuf::from),
            pending_for_operator: args.flag("pending_for_operator").unwrap_or(false),
        }),
        "review_get" => Call::ReviewGet(args.review("id")?),
        "review_comment" => Call::ReviewComment {
            review: args.review("review")?,
            thread: arguments.get("thread").and_then(Value::as_u64),
            text: args.text("text").map(str::to_owned),
            resolve: args.flag("resolve"),
            path: args.text("path").map(str::to_owned),
            lines: lines_of(arguments)?,
            for_operator: args.flag("for_operator").unwrap_or(false),
        },
        "review_add_reviewer" => Call::ReviewAddReviewer {
            review: args.review("review")?,
            party: args
                .text("reviewer")
                .and_then(party)
                .and_then(|reviewer| reviewer.party())
                .context("reviewer is operator, bot:<id> or person:<id>")?,
            note: args.text("note").map(str::to_owned),
        },
        "review_answer" => {
            let review = args.review("review")?;
            let verdict = match args.text("verdict").context("verdict is missing")? {
                "comment" => Verdict::Commented,
                "approve" => Verdict::Approved,
                "request_changes" => Verdict::ChangesRequested,
                "close" => Verdict::Closed,
                "merged" => {
                    let commit = args.text("commit").context("commit is missing: the commit the work was merged as")?;
                    return Ok(Call::ReviewMerged { review, commit: commit.to_owned() });
                }
                other => bail!("{other} isn't a verdict: use comment, approve, request_changes, close or merged"),
            };
            let comments = match arguments.get("comments") {
                Some(comments) => comments.as_array().context("comments is a list")?.as_slice(),
                None => &[],
            };
            let mut line_comments = Vec::new();
            let mut replies = Vec::new();
            for entry in comments {
                let args = Args(entry);
                let text = args.text("text").context("a comment's text is missing")?.to_owned();
                let path = args.text("path");
                let lines = lines_of(entry)?;
                if let Some(thread) = entry.get("thread") {
                    let thread =
                        thread.as_u64().filter(|thread| *thread > 0).context("a reply needs a thread number")?;
                    if path.is_some() || lines.is_some() {
                        bail!("a reply names its thread without a path or line");
                    }
                    replies.push(ReviewReply { thread, text, resolve: args.flag("resolve").unwrap_or(false) });
                } else {
                    if path.is_none() && lines.is_some() {
                        bail!("a line comment needs a path");
                    }
                    line_comments.push(LineComment::on(path.unwrap_or_default().to_owned(), lines, text, None));
                }
            }
            let comment = args.text("note").map(str::to_owned);
            let for_operator = args.flag("for_operator").unwrap_or(false);
            Call::ReviewAnswer {
                review,
                answer: ReviewAnswer { verdict, comment, line_comments, replies },
                for_operator,
            }
        }
        other => bail!("Unknown tool {other}"),
    })
}

/// The lines a comment names, as GitHub's API does: `line` on `side`
/// (`RIGHT`, the new side, unless it's `LEFT`, the old), from `start_line`
/// on `start_side` (`side` unless given) for a range.
fn lines_of(arguments: &Value) -> Result<Option<LineRange>> {
    let number = |key: &str| arguments.get(key).and_then(Value::as_u64).and_then(|line| u32::try_from(line).ok());
    let old_side = |key: &str| match Args(arguments).text(key).map(str::to_ascii_uppercase).as_deref() {
        None => Ok(None),
        Some("LEFT") => Ok(Some(true)),
        Some("RIGHT") => Ok(Some(false)),
        Some(other) => bail!("{key} is LEFT (the old side) or RIGHT (the new side), not {other}"),
    };
    let side = old_side("side")?.unwrap_or(false);
    let start_side = old_side("start_side")?.unwrap_or(side);
    let Some(line) = number("line") else {
        if number("start_line").is_some() {
            bail!("line is missing: the last line of the range from start_line");
        }
        return Ok(None);
    };
    Ok(Some(match number("start_line") {
        Some(start_line) => LineRange::new(start_side, start_line, side, line),
        None => LineRange::one(side, line),
    }))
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

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// When a pause ends, as `task_pause` gives it at `now` (Unix seconds): `until`, a
/// time (RFC 3339, or a local date and time such as 2026-12-10T18:00), or
/// `minutes` from now; `None` for a pause until it's resumed.
fn pause_until(arguments: &Value, now: i64) -> Result<Option<i64>> {
    let args = Args(arguments);
    let until = args.text("until");
    let minutes = arguments.get("minutes");
    match (until, minutes) {
        (Some(_), Some(_)) => bail!("Give until or minutes, not both"),
        (None, None | Some(Value::Null)) => Ok(None),
        (None, Some(minutes)) => {
            let minutes =
                minutes.as_u64().filter(|minutes| *minutes > 0).context("minutes is a whole number, such as 90")?;
            Ok(Some(now.saturating_add(i64::try_from(minutes.saturating_mul(60)).unwrap_or(i64::MAX))))
        }
        (Some(text), _) => {
            let at = text
                .parse::<jiff::Timestamp>()
                .or_else(|_| {
                    let local: jiff::civil::DateTime = text.parse()?;
                    local.to_zoned_datetime(jiff::tz::TimeZone::system()).map(|zoned| zoned.timestamp())
                })
                .map(jiff::Timestamp::as_second)
                .with_context(|| {
                    format!("until is a time such as 2026-12-10T18:00 (local) or 2026-12-10T17:00:00Z, not {text}")
                })?;
            if at <= now {
                bail!("until is past: give a later time, or leave it out to pause until task_resume");
            }
            Ok(Some(at))
        }
    }
}

/// The arguments of a call.
struct Args<'a>(&'a Value);

impl Args<'_> {
    fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
    }

    /// The repo's folder.
    fn repo(&self) -> Option<&str> {
        self.text("repo")
    }

    /// The project's name or id, looked up when the call is answered.
    fn project(&self) -> Option<String> {
        self.text("project").map(str::to_owned)
    }

    /// The `project` argument of an update: a name or id to put the task in, or `null` to take it
    /// out of its project.
    fn project_change(&self) -> Result<Option<Change>> {
        Ok(match self.0.get("project") {
            None => None,
            Some(Value::Null) => Some(Change::Project(None)),
            Some(_) => Some(Change::Project(Some(
                self.project()
                    .context("project is a project's name or id, such as P-3, or null to leave its project")?,
            ))),
        })
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.0.get(key).and_then(Value::as_bool)
    }

    fn watch(&self) -> Result<Option<bool>> {
        self.0.get("watch").map(|value| value.as_bool().context("watch must be true or false")).transpose()
    }

    /// The review `key` names, by its id or a task id it had.
    fn review(&self, key: &str) -> Result<ReviewRef> {
        let id = self.text(key).with_context(|| format!("{key} is missing"))?;
        id.parse().map_err(|err: String| anyhow!(err))
    }

    fn task(&self, key: &str) -> Result<Option<TaskId>> {
        self.text(key).map(|id| id.parse().map_err(|err: String| anyhow!(err))).transpose()
    }

    fn tasks(&self, key: &str) -> Result<Vec<TaskId>> {
        match self.0.get(key) {
            Some(Value::Array(ids)) => ids
                .iter()
                .map(|id| {
                    id.as_str().context("task ids are strings, such as AH-42")?.parse().map_err(|e: String| anyhow!(e))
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
        Status::Planning => "planning",
        Status::InDevelopment => "in_development",
        Status::Blocked => "blocked",
        Status::InReview => "in_review",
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

/// An assignee as tools write it: operator, unassigned, bot:<id> or bot:<name> (resolved to its id when stored) or person:<id>.
fn party(text: &str) -> Option<Assignee> {
    let named = |prefix: &str| text.strip_prefix(prefix).filter(|id| !id.is_empty()).map(str::to_owned);
    match text {
        "operator" => Some(Assignee::operator()),
        "unassigned" => Some(Assignee::Unassigned),
        _ => {
            named("bot:").map(|id| Assignee::Bot { id }).or_else(|| named("person:").map(|id| Assignee::Person { id }))
        }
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
        Some(value) => match value.as_str().context("agent is claude, codex or null")? {
            "none" => AgentChange::Set(None),
            text => AgentChange::Set(Some(agent_spec(text)?)),
        },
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
        bail!("Name an agent (claude or codex) with model or effort");
    }
    Ok((assignee, agent))
}

/// Where `task_create` makes the ticket: here, or on a host with its team.
fn new_host(args: &Args<'_>) -> Result<Option<Box<NewHost>>> {
    match args.text("host") {
        None | Some("local") => {
            if args.text("team").is_some() {
                bail!("team goes with host linear: a local ticket has no team");
            }
            Ok(None)
        }
        Some("linear") => Ok(Some(Box::new(NewHost {
            host: Some(Host::Linear),
            team: args.text("team").unwrap_or_default().to_owned(),
            ..NewHost::default()
        }))),
        Some(other) => bail!("host is local or linear, not {other}"),
    }
}

/// What `task_assign` adds when a bot was given a ticket on a host.
fn delegation_note(task: &Task, assigned: bool) -> String {
    match (&task.delegate, &task.remote) {
        (Some(bot), Some(remote)) if assigned => format!(
            "\nStored as the delegate ({}): {} shows the operator as the assignee.",
            party_name(bot),
            remote.host
        ),
        _ => String::new(),
    }
}

/// The `planner` of a create or update: none when it isn't mentioned, `Some(None)` for null
/// (the planner Settings names), or the agent with its `planner_model`.
#[allow(clippy::option_option)]
fn planner_spec(args: &Args<'_>) -> Result<Option<Option<AgentSpec>>> {
    let spec = match args.0.get("planner") {
        None => {
            if args.text("planner_model").is_some() {
                bail!("Name a planner (claude or codex) with planner_model");
            }
            return Ok(None);
        }
        Some(Value::Null) => return Ok(Some(None)),
        Some(value) => match value.as_str().context("planner is claude, codex or null")? {
            "none" => return Ok(Some(None)),
            text => agent_spec(text)?,
        },
    };
    Ok(Some(Some(AgentSpec { model: args.text("planner_model").map(str::to_owned), ..spec })))
}

fn assignee_filter(text: &str) -> Result<AssigneeFilter> {
    Ok(match party(text) {
        Some(assignee) if assignee.is_operator() => AssigneeFilter::Operator,
        Some(Assignee::Unassigned) => AssigneeFilter::Unassigned,
        Some(Assignee::Bot { id }) => AssigneeFilter::Bot(id),
        Some(Assignee::Person { id }) => bail!("Only the operator's tasks can be listed by person, not {id}'s"),
        None => AssigneeFilter::Agent(agent_spec(text)?.kind),
    })
}

/// The deprecated `review` of `task_create`: who then watches the task (none for nobody).
fn review(text: &str) -> Result<Option<Party>> {
    if text == "none" {
        return Ok(None);
    }
    party(text)
        .and_then(|assignee| assignee.party())
        .map(Some)
        .context("review is none, operator or bot:<name>; it adds a watcher")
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
    if let Some(delegate) = &task.delegate {
        let _ = write!(assignment, ", delegated to {}", party_name(delegate));
    }
    if let Some(spec) = &task.agent {
        let _ = write!(assignment, " · {}", spec.kind.name());
        for part in [&spec.model, &spec.effort].into_iter().flatten() {
            let _ = write!(assignment, ", {part}");
        }
    }
    if task.strongest {
        assignment.push_str(", strongest model");
    }
    let waiting = if !task.answered().is_empty() {
        format!(", answered by {}", mentions::plain_list(task.answered()))
    } else if task.waiting_on().is_empty() {
        String::new()
    } else {
        format!(", waiting on {}", mentions::plain_list(task.waiting_on()))
    };
    format!("{} [{}{waiting}{priority}{idle}] {} ({assignment})", task.key(), status_name(task.status), task.title)
}

/// Tasks, a line each.
pub fn lines(tasks: &[&Task]) -> String {
    if tasks.is_empty() {
        return "No tasks.".to_owned();
    }
    tasks.iter().map(|task| line(task)).collect::<Vec<_>>().join("\n")
}

fn review_lines(tasks: &Tasks, filter: &ReviewFilter) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| i64::try_from(time.as_secs()).unwrap_or(i64::MAX));
    let mut reviews: Vec<&CodeReview> = tasks
        .reviews()
        .filter(|review| {
            filter.ticket.is_none_or(|ticket| review.ticket() == Some(ticket))
                && filter.repo.as_ref().is_none_or(|repo| review.repo.as_ref() == Some(repo))
                && filter.status.is_none_or(|wanted| ReviewStatus::of(review) == Some(wanted))
                && (!filter.pending_for_operator || review.awaits_operator())
        })
        .collect();
    reviews.sort_by_key(|review| std::cmp::Reverse((review.created, review.id)));
    if reviews.is_empty() {
        return "No reviews.".into();
    }
    reviews
        .into_iter()
        .map(|review| {
            let updated = ar_store::threads::relative_time(now, review.updated);
            let open = review.request.open_threads().count();
            let threads = if open == 1 { "1 open thread".to_owned() } else { format!("{open} open threads") };
            format!(
                "{} · reviewers: {} · {threads} · updated {updated}",
                review_heading(review),
                reviewer_names(review)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn review_heading(review: &CodeReview) -> String {
    let on = match &review.on {
        ReviewOn::Ticket { ticket } => format!("Ticket {ticket}"),
        ReviewOn::Thread { thread } => format!("Thread {}", thread.id),
        ReviewOn::Unlinked => "Unlinked".to_owned(),
    };
    let state = match review.state() {
        ReviewState::WaitingOnReviewer => "open".to_owned(),
        ReviewState::Chose(choice) => format!("chose {choice}"),
        other => other.label().to_lowercase(),
    };
    format!("Review {} · {on} · {} [{state}]", review.key(), review.title)
}

/// A review in full: what it asks, the work it shows, its threads with
/// their replies and where they stand, and what happened to it. The
/// reviewer's comments not sent yet stay private.
fn full_review(review: &CodeReview) -> String {
    let request = &review.request;
    let mut text = review_heading(review);
    if !request.aliases.is_empty() {
        let aliases: Vec<String> = request.aliases.iter().map(ToString::to_string).collect();
        let _ = write!(text, "\nAlso named {}", aliases.join(", "));
    }
    if let Some(snapshot) = &request.snapshot {
        let short = |id: &str| id.get(..7).unwrap_or(id).to_owned();
        let branch = match (&snapshot.branch, &snapshot.base_branch) {
            (Some(branch), Some(base)) if branch != base => format!("{branch} into {base}, "),
            (Some(branch), _) => format!("{branch}, "),
            _ => String::new(),
        };
        let _ = write!(
            text,
            "\nLast requested comparison: {branch}{} against {}",
            short(&snapshot.head),
            short(&snapshot.base)
        );
    }
    text.push_str("\nReviewers:");
    for reviewer in &review.reviewers {
        let _ = write!(text, "\n- {}", party_name(&reviewer.party));
        if let Some(by) = &reviewer.added_by {
            let _ = write!(text, ", added by {}", actor_name(by));
        }
        if let Some(note) = &reviewer.note {
            let _ = write!(text, ": {note}");
        }
    }
    if let Some(merged) = &request.merged {
        let _ = write!(text, "\nMerged as {}: {}", merged.short_id(), merged.subject);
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
    if request.threads.is_empty() {
        text.push_str("\n\nThreads: none");
    } else {
        text.push_str("\n\nThreads:");
        for thread in &request.threads {
            let _ = write!(text, "\n- Thread {} · {} [{}]", thread.id, thread.place(), thread_state(thread));
            // Across both sides of the diff, neither version of the file has all its lines.
            text.push_str(&thread.excerpt_block("    "));
            for comment in &thread.comments {
                let _ =
                    write!(text, "\n    {}: {}", actor_name(&comment.by), comment.text.trim().replace('\n', "\n    "));
            }
        }
    }
    text.push_str("\n\nHistory:");
    for event in &request.timeline {
        let who = actor_name(&event.by);
        let what = match &event.what {
            ReviewChange::Requested { .. } => "asked for it".to_owned(),
            ReviewChange::Updated { .. } => "updated the work and asked again".to_owned(),
            ReviewChange::Submitted { verdict, comment, .. } => {
                let said = comment.as_deref().map_or_default(|comment| format!(": {comment}"));
                // An agent doesn't review: it wrote down what the user said in its conversation.
                let recorded = if matches!(event.by, Actor::Agent { .. }) { " for the user, in chat" } else { "" };
                format!("answered{recorded}, {}{said}", verdict.label())
            }
            ReviewChange::Commented { thread } => format!("started thread {thread}"),
            ReviewChange::Comment { text, .. } => format!("commented: {}", text.trim().replace('\n', "\n    ")),
            ReviewChange::Resolved { thread } => format!("resolved thread {thread}"),
            ReviewChange::Reopened { thread } => format!("reopened thread {thread}"),
            ReviewChange::Merged { commit, subject } => {
                format!("merged it as {}: {subject}", commit.get(..7).unwrap_or(commit))
            }
            ReviewChange::ReviewerAdded { party, note } => {
                let said = note.as_deref().map_or_default(|note| format!(": {note}"));
                format!("asked {} to review it too{said}", party_name(party))
            }
            ReviewChange::Cancelled => "cancelled it".to_owned(),
        };
        let _ = write!(text, "\n- {who} {what}");
        if let Some(version) = event.version() {
            let _ = write!(
                text,
                " (Unix time {}, head {}, target tip {}, merge base {})",
                event.at, version.head, version.target_tip, version.merge_base
            );
        }
    }
    text
}

/// A task in full, with its last `history` entries and every comment; its files, and the
/// links to them in its text, by their paths in `files`.
pub fn full(tasks: &Tasks, task: &Task, history: &[Entry], files: &FileStore) -> String {
    full_in(tasks, task, None, history, files)
}

/// [`full`], naming the `project` the task is in (its id alone when that isn't given).
fn full_in(tasks: &Tasks, task: &Task, project: Option<&Project>, history: &[Entry], files: &FileStore) -> String {
    let dir = files.task_dir(task.id);
    let mut text = line(task);
    let repo = task.repo.as_ref().map_or_else(|| "none".to_owned(), |p| p.display().to_string());
    let _ = write!(text, "\nRepo: {repo}");
    if let Some(key) = task.project {
        let _ = match project {
            Some(project) => write!(text, "\nProject: {} ({key})", project.name),
            None => write!(text, "\nProject: {key}"),
        };
    }
    let _ = write!(text, "\nCreated by: {}", actor_name(&task.created_by));
    if !task.watchers.is_empty() {
        let _ = write!(text, "\nWatched by: {}", task.watchers.iter().map(party_name).collect::<Vec<_>>().join(", "));
    }
    if let Some(remote) = &task.remote {
        let key = remote.key.as_deref().map_or_else(|| "waiting for its key".to_owned(), str::to_owned);
        let _ = write!(text, "\nHost: {} ({key})", remote.host);
    }
    if let Some(delegate) = &task.delegate {
        let _ = write!(
            text,
            "\nDelegate: {} (kept here: its host shows the operator as the assignee)",
            party_name(delegate)
        );
    }
    if task.goes_to_assignee() {
        let _ = write!(
            text,
            "\nFinished work waits in review on: {} ({})",
            assignee_name(&task.works_for()),
            if task.remote.is_some() { "the party it works for" } else { "the assignee" }
        );
    }
    if task.agent.is_none() {
        text.push_str("\nAgent: default agent at start");
    }
    if let Some(ran) = &task.ran {
        let models = if ran.models.is_empty() { String::new() } else { format!(" on {}", ran.models.join(", ")) };
        let effort = ran.effort.as_ref().map_or_else(String::new, |effort| format!(" at {effort} effort"));
        let _ = write!(text, "\nRan: {}{models}{effort}", ran.agent.name());
    }
    if let Some(parent) = task.parent.and_then(|id| tasks.get(id)) {
        let _ = write!(text, "\nPart of: {}", line(parent));
    }
    let back = task.unblocks_to.map_or("its status", status_name);
    if !task.answered().is_empty() {
        let who = mentions::plain_list(task.answered());
        let _ = write!(text, "\nBlocked, answered by: {who}; its owner moves it back to {back}");
    } else if !task.waiting_on().is_empty() {
        let who = mentions::plain_list(task.waiting_on());
        let _ = write!(text, "\nBlocked, waiting on: {who}; its owner moves it back to {back} once they answer");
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
    if let Some(plan) = tasks.plan(task.id) {
        let shown = [plan.approved(), plan.proposed()].into_iter().flatten().map(plan_version_line);
        let document = plan.document.map_or_default(|key| format!(" {key}"));
        let _ = write!(text, "\nPlan{document}: {} (read it with task_plan)", shown.collect::<Vec<_>>().join("; "));
    }
    if let Some(review) = tasks.review_of(task.id) {
        let _ = write!(text, "\nReview: {}", review_heading(review));
    }
    if let Some(outcome) = &task.outcome {
        let _ = write!(text, "\n\nOutcome: {outcome}");
    }
    // The last 20 entries, and every comment before them: comments are part of what to do.
    let recent = history.len().saturating_sub(20);
    let shown: Vec<String> = history
        .iter()
        .enumerate()
        .filter(|(at, entry)| *at >= recent || matches!(entry.change, Changed::Comment { .. }))
        .filter_map(|(_, entry)| entry_line(entry, &dir))
        .collect();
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
        Changed::Status { to: Status::Blocked, cause: Some(Cause::WaitingOn { parties }), .. } => {
            format!("blocked it: waiting on {}", mentions::plain_list(parties))
        }
        // Only in older history: an answer no longer moves it.
        Changed::Status { to, cause: Some(Cause::Responded { party }), .. } => {
            format!("responded as {}; back to {}", mentions::plain_name(party), status_name(*to))
        }
        Changed::Status { from, to, .. } => format!("moved it from {} to {}", status_name(*from), status_name(*to)),
        Changed::LegacyBlocked { from, .. } => format!("marked it blocked from {}", status_name(*from)),
        Changed::Comment { text, .. } => {
            format!("commented: {}", ar_tasks::files::absolute(&mentions::plain(text), dir))
        }
        Changed::Watching { watch: true, party: None } => "started watching it".to_owned(),
        Changed::Watching { watch: false, party: None } => "stopped watching it".to_owned(),
        Changed::Watching { watch: true, party: Some(party) } => format!("added {} as a watcher", party_name(party)),
        Changed::Watching { watch: false, party: Some(party) } => format!("removed {} as a watcher", party_name(party)),
        Changed::FileAdded { name, .. } => format!("added the file {name}"),
        Changed::FileRemoved { name, .. } => format!("removed the file {name}"),
        Changed::Started { thread } => format!("started it in thread {}", thread.id),
        Changed::Set { field: ar_tasks::history::Field::Documents, .. } => "changed the linked documents".into(),
        Changed::Set { field: ar_tasks::history::Field::Project, to, .. } => match to.as_str() {
            Some(key) => format!(
                "put it in project {}",
                key.parse::<ProjectId>().map_or_else(|_| key.to_owned(), |id| id.to_string())
            ),
            None => "took it out of its project".into(),
        },
        Changed::Set { field, to, .. } => {
            format!("set {} to {to}", serde_json::to_string(field).ok()?.trim_matches('"'))
        }
        Changed::Linked { thread, .. } => format!("linked thread {}", thread.id),
        Changed::Unlinked { thread } => format!("unlinked thread {}", thread.id),
        Changed::Continued { with, reason: Some(reason) } => format!("continued with {with}: {reason}"),
        Changed::Continued { with, reason: None } => format!("continued with {with}"),
        Changed::Plan { version, event } => match event {
            PlanEvent::Proposed => format!("proposed version {version} of the plan"),
            PlanEvent::Written => format!("wrote version {version} of the plan, approved"),
            PlanEvent::Approved => format!("approved version {version} of the plan"),
            PlanEvent::Rejected { note: Some(note) } => format!("sent back version {version} of the plan: {note}"),
            PlanEvent::Rejected { note: None } => format!("sent back version {version} of the plan"),
        },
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
    assignee.party().map_or_else(|| "unassigned".into(), |party| party_name(&party))
}

/// Whom `review` waits on, by name.
fn reviewer_names(review: &CodeReview) -> String {
    let names: Vec<String> = review.reviewers.iter().map(|reviewer| party_name(&reviewer.party)).collect();
    if names.is_empty() { "nobody".to_owned() } else { names.join(", ") }
}

fn party_name(party: &Party) -> String {
    match party {
        Party::Person { .. } if party.is_operator() => "the operator".into(),
        Party::Person { id } => format!("person:{id}"),
        Party::Bot { id } => format!("bot:{id}"),
    }
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "the operator".into(),
        Actor::Bot { id } => format!("bot:{id}"),
        Actor::Agent { thread } => format!("the agent of thread {}", thread.id),
        Actor::App => "Agent Hub".into(),
        Actor::Person { id } => format!("person:{id}"),
        Actor::Host { host } => host.label().into(),
    }
}

/// The definitions of `role`'s task tools, for `tools/list`.
pub fn definitions(role: ToolRole) -> Vec<Value> {
    let id = |what: &str| json!({ "type": "string", "description": what });
    let side_property = |what: &str| json!({ "type": "string", "enum": ["LEFT", "RIGHT"], "description": what });
    let own = "The task's id, such as AH-42; your own task (the one this conversation works on) when left out.";
    let assignee = "Who owns the task, and whom its finished work waits on in review: operator (the person using Agent Hub), bot:<id> (a bot's name works too) or unassigned.";
    let agent = json!({
        "type": ["string", "null"],
        "description": "Agent working for the assignee: claude or codex. Omit on create, or set to null, to use the default agent at start."
    });
    let model = id(
        "Optional model for the agent, used as given. Left out, the agent runs its own defaults for a ticket: Claude Code runs Sonnet, and Codex its recommended model. A ticket's plan is written by its planner (see planner), not by this agent.",
    );
    let planner = json!({
        "type": ["string", "null"],
        "description": "Agent that plans the ticket when it moves to planning: claude or codex. Omit or null to use the planner set in Agent Hub's settings (Claude Code on Sonnet by default). planner_model names its model."
    });
    let planner_model = id("Optional model of the planner, used as given; needs planner.");
    let effort = id("Optional effort for the agent, used as given; the agent's own default when left out.");
    let strongest = |what: &str| json!({ "type": "boolean", "description": format!("{what}: Fable 5.2 on Claude Code, Astra on Codex, at the agent's default effort. They cost much more: use it only for work that's genuinely hard or ambiguous. A model given wins.") });
    let statuses = Status::ALL.map(status_name);
    let embeds = |text: &str| {
        format!(
            "To show a screenshot or file in {text}, link it with Markdown where it belongs, as ![after](shots/after.png) or [log](/tmp/run.log), by an absolute path or one relative to the folder you work in: Agent Hub keeps a copy with the task."
        )
    };
    let mut tools = vec![
        json!({
            "name": "task_get",
            "description": "Reads a task in full: what to do, who it's for, where it stands, what it's part of and waits for, its subtasks, threads, files (by their paths), linked documents, outcome, recent history and every comment. Use it to read your own task again, or a task someone mentions by id. Write a ticket's id, such as AH-42, in chat to link to it.",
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
                    "repo": id("Only this repo's tasks, by its folder."),
                    "project": id("Only the tasks in this project, by its name or id (P-3); project_list shows them."),
                    "mine": { "type": "boolean", "description": "Only the tasks you created." },
                },
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "task_create",
            "description": match role {
                ToolRole::Agent | ToolRole::Worker => "Makes a task in Agent Hub's task list. Use it for a separate piece of work that should be done apart from yours (by another agent, or by the operator, such as a decision or an account only they have), as a subtask of your own task unless you give it another parent; or, when you have no task, for something you noticed that's out of your scope, such as a bug, for the operator to triage. Don't use it for the steps of your own work: that's set_steps.",
                ToolRole::Bot => "Makes a task: one piece of work for the operator or a bot, with what to do and why, and for work an agent does, its agent (claude or codex, or omit it to use the default). Use it to plan work by giving subtasks a parent and recording dependencies with blocked_by. Move a task to in_development when it's ready to start.",
            }.to_owned() + " " + &embeds("its purpose"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": id("What to do, in a few words."),
                    "purpose": id("What to do and why, and when it's done (markdown). The agent that does it reads only this, so say everything it needs."),
                    "assignee": id(assignee),
                    "agent": agent,
                    "model": model,
                    "effort": effort,
                    "planner": planner,
                    "planner_model": planner_model,
                    "strongest": strongest("Run the agent's strongest model"),
                    "priority": { "type": "string", "enum": ["urgent", "high", "normal", "low"] },
                    "parent": id("The task it's part of."),
                    "blocked_by": { "type": "array", "items": { "type": "string" }, "description": "Tasks this task waits for, such as [\"AH-3\"]." },
                    "ready": { "type": "boolean", "description": "Ready to start (to do) rather than in the backlog; true by default." },
                    "watch": { "type": "boolean", "default": false, "description": "For bots and task threads. Watch only if you need to act when it changes. Set true to subscribe to status notices and comments (a task thread hears the operator's)." },
                    "repo": id(match role {
                        ToolRole::Agent | ToolRole::Worker => "The folder of the repo to file this in. Defaults to your own repo.",
                        ToolRole::Bot => "The repo's folder; none by default.",
                    }),
                    "project": id("The project it's part of, by its name or id (P-3); project_list shows them. A project is not a repo: give a repo's folder as repo."),
                    "review": id("Deprecated: an agent's finished work goes to the task's assignee, waiting in review on them. A party given here (operator or bot:<name>) is added as a watcher instead; none adds nobody."),
                    "host": { "type": "string", "enum": ["local", "linear"], "default": "local", "description": "Where the ticket lives: local (default), or linear to make it a Linear issue, which replaces creating it through the Linear MCP: it appears here at once and gets its key (WW-9514) when Linear answers. It needs Linear connected in Settings → Integrations; its repo, agent and plan stay local. Its parent must be a Linear ticket too. A bot given as assignee is kept here as the delegate, and Linear shows the operator." },
                    "team": id("With host linear: the Linear team's key (WW), name or id; it may be left out when only one team is on."),
                    "plan": id("The ticket's Plan (markdown), when you already know how the work should go: the approach and its steps. Written by the ticket's assignee (or the operator) it's approved at once, and its agent builds it when the ticket moves to in_development; anyone else's waits on the assignee's approval. Leave it out to plan later (move the ticket to planning) or to have the agent build from the purpose."),
                },
                "required": ["title"],
            },
        }),
        json!({
            "name": "task_plan",
            "description": "Reads, writes or decides a ticket's Plan: a Markdown document on the ticket, kept in versions, that says how the work goes. A ticket's agent builds the approved version and never plans. With plan, it writes the next version: approved as written when you're the ticket's assignee (or the operator), else proposed, waiting on the assignee, who hears of it. When you're the ticket's planner (it was moved to planning and you were started to plan it), writing a version blocks the ticket on its owner: end your turn; what they say comes back to you as a message, which you answer with the next version. With decision, the assignee (or the operator) approves the proposed version (or the one given), which moves a ticket in planning to to_do, or sends it back (reject) with a note saying what to change, which goes to its planner. With neither, it reads the plan (the version that matters now, or the one given) and its versions. Use it to give a ticket its plan when you know how the work should go, and to decide a plan your ticket's planner wrote.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id(own),
                    "plan": id("The plan's next version, in full (markdown)."),
                    "decision": { "type": "string", "enum": ["approve", "reject"], "description": "Approve the proposed version, or send it back (reject) with a note. Only the ticket's assignee (or the operator) decides." },
                    "version": { "type": "integer", "description": "The version to read or decide; the one that matters now (the proposed one, else the approved one) when left out." },
                    "note": id("With reject, what to change; with approve, anything to keep in mind."),
                },
            },
        }),
        json!({
            "name": "task_update",
            "description": "Changes a task's details, dependencies or status, or starts or stops watching it. Use it to keep the task current and to start work. Moving a task to in_development starts its assigned agent on behalf of the assignee, in a thread of its own (a worktree when its agent can make one). A task without an agent uses the default agent. Moving a task to planning starts its planner, a separate agent that reads the code and writes the ticket's plan (see task_plan), then blocks the ticket on its owner; approving the plan moves it to to_do, and in_development builds it: its agent never plans. A ticket can go to in_development with no plan at all, and its agent builds from the purpose. Moving it to in_development again has its thread go on if a usage limit paused it and the agent's usage says the limit is gone; until then the answer says when it resets. Record dependencies on other tasks with add_blocked_by and explain why in a comment. A task can start with open blockers. When a task needs a response from someone (the operator, or a bot) that should be on record, such as a decision, access or an answer only a person can give, move it to blocked with a comment that mentions them, written @you for the operator or @ and a bot's name or id (@hubie), and asks what it needs: they hear of it. The first of them to answer in a comment is shown on it, which stays blocked: its owner and the thread working on it (which keeps its session) get the answer as a message, and its owner moves it back to the status it had once the work can go on (whoever answered may move it back too, when their answer settles it). For a quick question to your bot, use thread_send instead. A ticket's status is usually its owner's to move: its assignee's, or the agent's working on it for them. Anyone may still move it when it makes sense, such as when your answer to a blocked ticket's question settles it and you move it back; otherwise, on a ticket that isn't yours, comment or @-mention its owner rather than moving it. Nothing moves a ticket on its own but its code review and its own agent's work. Anyone can still read, comment on and change any ticket's fields, and reopen a closed one. Finish your own work with task_complete. ".to_owned() + &embeds("a new purpose or comment"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id(own),
                    "status": { "type": "string", "enum": statuses },
                    "comment": id("Why it changed, or a note on it. Moving it to blocked needs one that mentions whom it waits on (@you, @hubie) and asks them."),
                    "title": id("A new title."),
                    "purpose": id("A new purpose."),
                    "repo": { "type": ["string", "null"], "description": "Move the task to this repo folder, or clear its repo with null." },
                    "project": { "type": ["string", "null"], "description": "Put the task in this project, by its name or id (P-3), or take it out of its project with null. A project is not a repo: give a repo's folder as repo." },
                    "priority": { "type": "string", "enum": ["urgent", "high", "normal", "low"] },
                    "planner": planner,
                    "planner_model": planner_model,
                    "strongest": strongest("Whether it runs its agent's strongest model, from its next start"),
                    "outcome": id("What the work ended with so far."),
                    "parent": id("The task it's part of."),
                    "add_blocked_by": { "type": "array", "items": { "type": "string" } },
                    "remove_blocked_by": { "type": "array", "items": { "type": "string" } },
                    "watch": { "type": "boolean", "description": "For bots and task threads. Watch only if you need to act when it changes. Set true to subscribe or false to unsubscribe. Notices you receive as the assigned bot or the coordinating thread follow your role." },
                },
            },
        }),
        json!({
            "name": "task_comment",
            "description": "Adds a comment to a task's history for the operator (the person using Agent Hub) to read. Comments are between people and agents: a ticket's agent starts with the comments already on it, and while it works gets those of the operator and of the bot the ticket is assigned to; the agents waiting on the task get the operator's, and the people and bots watching it hear everyone's. Other comments (an agent's, another bot's) reach no agent, so reach another agent with thread_send instead. Use it to tell the operator something about a task: a finding, a question, a change of plan. Mention someone with @ and their name to ask them: @you for the operator, or a bot by its name or id (@hubie); they hear of it, and when the task is blocked waiting on them, their comment answers it: its owner hears the answer and moves it on, unless they move it back themselves when their answer settles it. On a ticket synced with Linear, your comment stays in Agent Hub: it isn't posted there. Set for_operator to true only when the operator asked you to post the comment on the ticket in Linear; it then appears there as the operator and here as yours with a mark saying so. ".to_owned() + &embeds("the text"),
            "inputSchema": {
                "type": "object",
                "properties": { "id": id(own), "text": id("The comment."), "for_operator": { "type": "boolean", "description": "Post the comment on the ticket in Linear as the operator. Only when the operator asked for it; otherwise leave it out. No effect on a ticket that isn't in Linear." } },
                "required": ["text"],
            },
        }),
        json!({
            "name": "task_add_file",
            "description": "Attaches a file to a task: Agent Hub keeps a copy with the task, which the operator sees on its page (an image shows as one) and task_get lists by its path. With a comment, it's posted as a comment showing the file; without, the file is only listed. Use it to show the operator a screenshot, a report or a log, or to hand another task's agent a file it needs. To link a thread instead, use task_attach. Its answer gives the Markdown that embeds the file, to place it in a later text of the task.",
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
            "description": "Completes a task with a short summary of its outcome: what was done, where (branch, files), and anything left. When someone else is its assignee (task_get says who), it's then in review, waiting on them; otherwise it's done. Complete your own task, the one you work on: a ticket's status is usually its owner's to move: its assignee's, or the agent's working on it for them. Anyone may still move it when it makes sense, such as when your answer to a blocked ticket's question settles it and you move it back; otherwise, on a ticket that isn't yours, comment or @-mention its owner rather than moving it. Nothing moves a ticket on its own but its code review and its own agent's work. Its owner, or the review integration, moves a task in review to done. While it's in review, the operator's comments on it come to you as messages: answer them with task_comment, and if they ask for more, do it and call task_complete again. When the operator tells you to skip the review, merge the work yourself where they say and complete the ticket: with an outcome saying where it landed, or, for a squash merge of your worktree's branch into its base, its id and the squash commit instead, which Agent Hub verifies. Ending your turn doesn't complete your task: it stays in development, and whoever runs it hears that you stopped. Use it when the work of your task is finished, as the last thing you do (or request_review, when the operator should look at it first). If you work for a bot, you have no request_review: complete when the work is committed on its branch and name the branch in outcome; the bot opens the review and passes on what comes back, and if it asks for changes, do them and complete again. While you wait for something running in the background, such as a test run, just end your turn: you're woken when it ends.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id(own),
                    "outcome": id("What came of it, in a few sentences."),
                    "commit": id("The squash commit on the base branch, when merging directly at the operator's request."),
                },
                "oneOf": [
                    { "required": ["outcome"] },
                    { "required": ["id", "commit"], "not": { "required": ["outcome"] } },
                ],
            },
        }),
        json!({
            "name": "task_attach",
            "description": match role {
                ToolRole::Agent | ToolRole::Worker => "Links this conversation to a task for context, or unlinks it with detach. Use it with executing: true and no thread to pick up an open ticket. It moves to In development and this conversation works on it. Finish with task_complete.",
                ToolRole::Bot => "Links a thread to a task for context, or unlinks it with detach. Use it with executing: true and no thread to pick up an open ticket in this conversation and move it to In development. Give a thread with executing: true to link another thread as the one working on the task.",
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id("The task's id, such as AH-42."),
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
        "description": format!("Moves a task and its history to Recently deleted for {} days before permanent removal. Use it when a task was filed by mistake, duplicates another task, or is no longer needed. Linked threads stay in place and keep running, and task_restore brings it back from Recently deleted. Subtasks stay as separate tasks unless you explicitly include them. Tasks that waited for it no longer do, and never start by themselves.", ar_tasks::trash::TRASH_DAYS),
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": id("The task's id, such as AH-42."),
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
                "id": id("The deleted task's id, such as AH-42."),
                "with_subtasks": { "type": "boolean", "description": "Also restores the subtasks deleted together with it. Defaults to false." }
            },
            "required": ["id"],
        },
    }));
    tools.push(json!({
        "name": "task_pause",
        "description": "Pauses the work on a task: its thread's agent is stopped now, mid-turn, its running tools killed (as thread_stop does), and it doesn't go on, whatever is sent to it or however the task moves, until task_resume, the user's Resume, or the time you give. The task stays in its status; its card shows it paused. Nothing is lost: the worktree, commits and conversation stay. Use it when the user asks to pause or hold work (\"pause everything\"), rather than a message, which only reaches a thread after its turn ends. A usage limit's pause gives way to it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": id(own),
                "reason": id("Why, in a few words, for the thread's line and the task's card, such as \"pausing all work\"."),
                "until": id("When it goes on by itself: a time such as 2026-12-10T18:00 (local) or with its offset. Left out (with minutes), it waits for task_resume."),
                "minutes": { "type": "integer", "minimum": 1, "description": "Or how many minutes from now it goes on by itself." },
            },
        },
    }));
    tools.push(json!({
        "name": "task_resume",
        "description": "Resumes the work on a task paused with task_pause: its thread's agent is told to carry on where it left off (when the pause cut off its turn), then gets what was sent to it meanwhile. Use it once the reason for the pause is gone, or when the user asks to go on.",
        "inputSchema": {
            "type": "object",
            "properties": { "id": id(own) },
        },
    }));
    if role != ToolRole::Worker {
        tools.push(json!({
        "name": "request_review",
        "description": "Use it to open or update the code review of your ticket's work (or of this thread's, when you have no ticket), like a pull request. Commit your work on its branch, fetch the target branch if needed, and rebase onto the latest target before requesting review. On the first request, set target to the branch to merge into, such as main. Updates keep the stored target and can omit it; after a failed pin, give the target again. Each request records the target tip, merge base, head and time. The review compares the committed head branch to the target from their shared ancestor and shows new commits as the head moves. It answers at once with the review's id while Agent Hub pins the diff at the head's last commit; if that fails, you hear why in a message. To review a branch of any repo Agent Hub knows, with or without a ticket (a bot from a folder that isn't a repo, say), give repo and branch: the review is of that branch against target, and it's on the ticket when you give one, else on this thread. Call again to ask the reviewers to look again. Give one update of a few lines summarizing the round without repeating each thread. It waits on whom your work is for: your ticket's assignee, or, without a ticket, whoever started this thread; a bot asking about its own ticket's work goes to the operator. You don't pick the reviewer and can't add reviewers to your own review. If you work for a bot you don't call this: finish with task_complete and the bot opens the review. As a bot, give ticket to open or update the review of the work of a ticket an agent worked on for you (its branch is the one that agent's folder has checked out); whoever asks again becomes the one who hears the answers. End your turn after calling. The answer comes as your next message, with comments or instructions for squash-merging approved work. ".to_owned() + &embeds("its summary"),
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": id("What to review, in a few words."),
                "summary": id("What you did and why, what to look at first, and anything you're unsure of (markdown). For an update, summarize the round in a few lines without repeating each thread."),
                "target": id("The branch to merge into, such as main. Required for a new review. Updates keep the original target."),
                "repo": id("The folder of a repo Agent Hub knows, to review a branch of it: give it with branch. No ticket, worktree or checkout is needed, and your own folder doesn't matter. Updates keep it."),
                "branch": id("The head branch to review, compared with target in repo. The review reads this branch, never what a folder has checked out. Updates keep it."),
                "ticket": id("The ticket whose work to review, such as AH-42, when it isn't the one you work on: a bot names the ticket its agent finished. The review shows the branch that ticket's agent works on."),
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
            },
            "required": ["title", "summary"],
        },
    }));
    }
    tools.push(json!({
        "name": "review_list",
        "description": "Lists reviews in all repos, newest first, with their ticket (or the thread that asked, when there's none), title, state (open: waiting on its reviewers; changes requested: waiting on its author; approved, merged, closed), reviewers, open threads and last update. A ticket has one review, which stays open through updates. Use it to find a review or see what is pending for the operator. Write CR-12 in chat to link to that review, and a ticket's id, such as AH-42, to link to its ticket.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "status": { "type": "string", "enum": ["open", "changes_requested", "approved", "merged", "closed"] },
                "ticket": id("Only reviews on this ticket, such as AH-42."),
                "repo": id("Only this repo's reviews, by its folder."),
                "pending_for_operator": { "type": "boolean", "description": "Only open reviews waiting for the operator: the operator is one of their reviewers." },
            },
        },
        "annotations": { "readOnlyHint": true },
    }));
    tools.push(json!({
        "name": "review_get",
        "description": "Reads a review: its ticket, state, reviewers (whom it waits on, who added them and what they said), the commits it shows, summary and items, every comment thread (its number, file and line, whether it's open, resolved or outdated, and what was said in it, replies included), and what happened to it in order (asked, updated, answered, commented on its conversation, merged). For each recorded request, the history lists the head, target tip, merge base and time. Use it to read a review by id. Write CR-12 in chat to link to it, or use a Markdown link like [the login review](agent-hub://review/CR-12).",
        "inputSchema": {
            "type": "object",
            "properties": { "id": id("The review's id, such as CR-12 (a task id it had before reviews had their own, such as t12, names it too).") },
            "required": ["id"],
        },
        "annotations": { "readOnlyHint": true },
    }));
    tools.push(json!({
        "name": "review_comment",
        "description": "Comments on a review. Without a thread or path, it posts a comment on the review's conversation, as on a pull request's: to its author, its reviewers and its ticket's assignee and watchers; such a comment isn't a thread, so it isn't resolved, and it's answered with another comment. With a thread, it replies in that comment thread (on a file, or what came with an answer), or resolves it; with a path and no thread, it starts a thread on that file and line. For feedback, collect it and submit it with review_answer; separate comments are batched before delivery. Any bot or conversation agent can use it. Use it as the author to resolve a thread with resolve: true and no text after making the change as asked. Reply in one or two sentences only to explain why you took a different approach, disagree, ask a question, or say how you read an ambiguous comment. A reply to a resolved thread opens it again. On a pull request from GitHub, what you write stays in Agent Hub; set for_operator only when the operator asked you to post it on GitHub, for example \"review this PR for me, then post your comments\": it then goes as the operator, and resolving a thread there needs it too. No effect on a review that isn't from GitHub. What you say doesn't change who the review waits on: after changing the work, commit and call request_review again. ".to_owned() + &embeds("a comment"),
        "inputSchema": {
            "type": "object",
            "properties": {
                "review": id("The review's id, such as CR-12 (a task id it had before reviews had their own, such as t12, names it too)."),
                "thread": { "type": "integer", "minimum": 1, "description": "The thread's number, as the review's answer and review_get give it. Leave out to comment on the review's conversation, or, with a path, to start a thread on a file." },
                "text": id("What to say (markdown)."),
                "resolve": { "type": "boolean", "description": "With a thread, true resolves it. Omit text when you made the change as asked. A reply alone opens a resolved thread again." },
                "for_operator": { "type": "boolean", "description": "Post it on the pull request in GitHub as the operator. Only when the operator asked for it; otherwise leave it out. No effect on a review that isn't from GitHub." },
                "path": id("For a new thread on a file: its path."),
                "line": { "type": "integer", "minimum": 1, "description": "For a new thread on a file: the line, or the last line of a range." },
                "side": side_property("The side of the diff that line is on: RIGHT (the default) for an added or unchanged line, numbered in the file as it is, or LEFT for a removed line, numbered as it was."),
                "start_line": { "type": "integer", "minimum": 1, "description": "For a range of lines: its first line, numbered on start_side." },
                "start_side": side_property("The side start_line is on, when it isn't side's: a range from a removed line (LEFT) to an added line (RIGHT) covers the lines between them as a unified diff shows them."),
            },
            "required": ["review"],
        },
    }));
    tools.push(json!({
        "name": "review_answer",
        "description": "Use it to submit one review round with every finding in comments and an optional summary in note. As a reviewer bot, use one call with comment, approve or request_changes. When relaying the user's chat feedback, collect it into one review_answer call with comments so the author hears it in one turn. As an agent in a conversation, record an answer only when the user gave it in this conversation (approve when they approved the work or told you to merge it, request_changes when they asked for changes, close when the work is dropped or replaced), with their words quoted in note. As the author, use review_comment to resolve threads without text when you make the requested change. Leave a brief reply only when you have something to discuss. Use request_review for one short update on the round. As a bot, you hear the operator's answer to a review you requested as a message: hand what needs doing to your agent (thread_send), and when it completes again call request_review with the ticket. After you squash-merged an approved review's branch into its base branch as one commit (or the user told you to merge it without a review), report it with verdict merged and the commit: the review is then over and its ticket done. Until Agent Hub has pinned the diff of the last request_review, approve and merged return an error saying so: try again once it's pinned. Unless the user told you to merge without a review, don't merge work whose conflict resolution the reviewer hasn't seen: rebase, commit and call request_review again instead. On a pull request from GitHub, your answer stays in Agent Hub; set for_operator only when the operator asked you to post it on GitHub, for example \"review this PR for me, then post your comments\": the whole round then goes as one review from the operator. Merging and closing a pull request is the operator's alone. No effect on a review that isn't from GitHub. ".to_owned() + &embeds("its note and comments"),
        "inputSchema": {
            "type": "object",
            "properties": {
                "review": id("The review's id, such as CR-12 (a task id it had before reviews had their own, such as t12, names it too)."),
                "verdict": { "type": "string", "enum": ["comment", "approve", "request_changes", "close", "merged"] },
                "note": id("What goes with the answer. Recording the user's answer: their words, quoted. Closing: why."),
                "commit": id("For merged: the id of the one commit the work became on the base branch."),
                "for_operator": { "type": "boolean", "description": "Post the round on the pull request in GitHub as the operator, as one review. Only when the operator asked for it; otherwise leave it out. No effect on a review that isn't from GitHub." },
                "comments": {
                    "type": "array",
                    "description": "All feedback in this round. Give a path for a file or line comment, a thread number for a reply, or just text for the review as a whole.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": id("The file's path."),
                            "thread": { "type": "integer", "minimum": 1, "description": "An existing thread to reply to." },
                            "resolve": { "type": "boolean", "description": "Resolve the thread when the reply is submitted." },
                            "line": { "type": "integer", "minimum": 1, "description": "The line, or the last line of a range; leave out for the whole file." },
                            "side": side_property("The side of the diff that line is on: RIGHT (the default) for an added or unchanged line, numbered in the file as it is, or LEFT for a removed line, numbered as it was."),
                            "start_line": { "type": "integer", "minimum": 1, "description": "For a range of lines: its first line, numbered on start_side." },
                            "start_side": side_property("The side start_line is on, when it isn't side's: a range from a removed line (LEFT) to an added line (RIGHT) covers the lines between them as a unified diff shows them."),
                            "text": id("The comment (markdown)."),
                        },
                        "required": ["text"],
                    },
                },
            },
            "required": ["review", "verdict"],
        },
    }));
    tools.push(json!({
        "name": "review_add_reviewer",
        "description": "Asks someone else to review a review too, like adding a reviewer to a pull request: it then waits on them as well, and they hear of it with your note (the operator finds it among what needs them). A review starts out waiting on whom its work is for. Use it when they want another look, such as a bot deciding the operator should review its worker's work. Its author can't add reviewers to its own review. Anyone can still read, comment on and answer any review.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "review": id("The review's id, such as CR-12."),
                "reviewer": id("Whom to add: operator, bot:<id> (or its name) or person:<id>."),
                "note": id("What to tell them: why they should look, and at what."),
            },
            "required": ["review", "reviewer"],
        },
    }));
    tools.extend(crate::threads::definitions());
    tools.extend(crate::processes::definitions());
    tools.push(json!({
        "name": "task_assign",
        "description": "Use it to change the assignee or the agent working for them. On a Linear ticket the assignee is who has it in Linear (a teammate, or the operator); a bot given there is stored as the ticket's delegate, kept here, while Linear shows the operator as the assignee. Omit a field to keep its current value. Name claude or codex, or set agent to null to use the default agent at start. A model or effort you give is used as it is.",
        "inputSchema": {
            "type": "object",
            "properties": { "id": id("The task's id."), "assignee": id(assignee), "agent": agent, "model": model, "effort": effort },
            "required": ["id"],
            "anyOf": [{ "required": ["assignee"] }, { "required": ["agent"] }],
        },
    }));
    if role == ToolRole::Bot {
        tools.extend(crate::threads::side_definitions());
        tools.extend(automation_definitions());
    }
    tools
}

/// The bot's tools for its automations: what makes it act without being asked.
fn automation_definitions() -> Vec<Value> {
    let text = |what: &str| json!({ "type": "string", "description": what });
    let trigger = "When it runs, as one line: every 30m, every 2h or every 1d; cron <minute> <hour> <day> <month> <weekday> in the user's time zone (cron 0 9 * * 1-5 is weekdays at 9:00); at 2026-12-02 09:00 for once; or on an event: on worker finished (a thread working on one of your tasks ended its turn), on task <status> (one of your tasks moved to it, such as on task done), on review answered, on files changed <repo folder> <glob>.";
    let what = json!({
        "message": text("What you're told when it runs: a reminder of what to do then."),
        "task": {
            "type": "object",
            "description": "A task to make when it runs, instead of or besides the message: title, purpose and repo.",
            "properties": { "title": text("What to do, in a few words."), "purpose": text("What to do and why."), "repo": text("The repo's folder.") },
            "required": ["title"],
        },
        "script": {
            "type": "object",
            "description": "A script of yours to run when it runs, instead of a message or task: an executable file in the scripts/ folder of your home (any language, by its shebang: bash, python, …). It runs with your home as its working folder and your key in the environment, so it can call Agent Hub with agent-hub call <tool> '<json>' and tell you with agent-hub notify '<text>', with no turn of yours. It shows among your processes, with its log and Stop. A success says nothing unless the script notifies you; a non-zero exit or a timeout sends you one notice with its last lines.",
            "properties": {
                "path": text("The file within scripts/, such as check-codex.sh or sub/sweep.py. Never absolute, never with .."),
                "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments for it, each passed as it is." },
                "timeout_minutes": { "type": "integer", "minimum": 1, "maximum": 60, "description": "Stopped, and failed, after this long; 10 when left out." },
            },
            "required": ["path"],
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
            "description": "Makes an automation: a message to yourself, a task, or a script of yours to run (script), at set times, on a loop, or when something happens in Agent Hub. It runs while Agent Hub is open; a time that comes while it's closed runs at its next start, saying it's late. Use it for work that recurs or that waits for an event, instead of remembering to check. For a check that's a few lines of logic (is Codex still limited? is a review still waiting?), write a script in scripts/ and run it with script: it costs no turn, and wakes you only when it calls agent-hub notify or fails.",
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
            "description": "Changes an automation: its name, trigger, message, task, script or number of runs. Fields left out stay as they are. Use it when what or when should change, rather than making a second one.",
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

    /// Stores bot `id`, which tickets then may be assigned to.
    fn store_bot(hub: &ar_data::Hub, id: &str) {
        let bot: ar_store::bots::Bot = serde_json::from_value(json!({
            "version": 3, "id": id, "name": id, "agent": "claude", "thread": id, "created": 1
        }))
        .unwrap();
        hub.apply(&ar_data::Actor::App, &ar_store::bots::BotAction::Create(bot)).unwrap();
    }

    /// A data layer with a ticket's review asked for by the agent in `caller`, which works on it.
    fn base_with_review() -> (tempfile::TempDir, HubTasks, ThreadRef, ReviewId) {
        let dir = tempfile::tempdir().unwrap();
        let hub = std::sync::Arc::new(ar_data::Hub::open(&dir.path().join("hub.db")).unwrap());
        let caller = ThreadRef { repo: dir.path().join("repo"), id: "session".into() };
        let mut base = HubTasks::new(hub).unwrap();
        let work = NewTask {
            title: "Login".into(),
            repo: Some(caller.repo.clone()),
            agent: Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None }),
            ready: true,
            ..NewTask::default()
        };
        let work = base.apply(&Role::Operator, Op::Create(work)).unwrap().created.unwrap();
        base.apply(&Role::Operator, Op::Start { id: work, thread: caller.clone() }).unwrap();
        let review = ask_for_review(&mut base, &Role::Agent { thread: caller.clone() }, "First pass", &caller.repo);
        (dir, base, caller, review)
    }

    /// `role` asks for a review of work in `repo`: from a chat of its own, if not an agent's.
    fn ask_for_review(base: &mut HubTasks, role: &Role, title: &str, repo: &Path) -> ReviewId {
        let Call::Review { mut new, .. } = parse(
            "request_review",
            &json!({
                "title": title, "summary": "Check the redirect",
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
        new.repo = Some(repo.to_owned());
        new.thread = Some(ThreadRef { repo: repo.to_owned(), id: format!("chat {title}") });
        base.apply(role, Op::RequestReview { review: *new, texts: std::collections::BTreeMap::default() })
            .unwrap()
            .review
            .unwrap()
    }

    fn changes_requested(base: &mut HubTasks, review: ReviewId) {
        let comment = LineComment {
            path: "login.rs".into(),
            line: Some(2),
            end_line: Some(4),
            old_side: false,
            start_old_side: None,
            text: "Cover the redirect".into(),
            code: None,
            from: None,
        };
        let answer = ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Please add coverage".into()),
            line_comments: vec![comment],
            replies: Vec::new(),
        };
        base.apply(&Role::Operator, Op::Answer { id: review, answer }).unwrap();
    }

    // By value, to take a `json!` as it is written.
    #[allow(clippy::needless_pass_by_value)]
    fn call(base: &mut HubTasks, role: &Role, caller: &ThreadRef, tool: &str, args: Value) -> Result<String, String> {
        carry_out(base, role, caller, &caller.repo, parse(tool, &args).unwrap()).unwrap()
    }

    #[test]
    fn pausing_a_tasks_work_reads_why_and_until_when() {
        let pause = parse("task_pause", &json!({"id": "t4", "reason": " pausing all work "})).unwrap();
        assert_eq!(pause, Call::Pause { id: Some(TaskId(4)), reason: Some("pausing all work".into()), until: None });
        assert_eq!(parse("task_resume", &json!({})).unwrap(), Call::Resume { id: None });
        assert_eq!(pause_until(&json!({"minutes": 90}), 1_000).unwrap(), Some(1_000 + 90 * 60));
        assert_eq!(
            pause_until(&json!({"until": "2100-01-01T00:00:00Z"}), 1_000).unwrap(),
            Some(jiff::Timestamp::from_second(4_102_444_800).unwrap().as_second())
        );
        // A local time is the machine's.
        assert!(pause_until(&json!({"until": "2100-01-01T18:00"}), 1_000).unwrap().is_some());
        assert!(pause_until(&json!({"until": "2000-01-01T00:00:00Z"}), 1_000_000_000_000).is_err());
        assert!(pause_until(&json!({"until": "soon"}), 0).is_err());
        assert!(pause_until(&json!({"until": "2100-01-01T00:00:00Z", "minutes": 5}), 0).is_err());
    }

    #[test]
    fn review_lookups_list_every_repos_reviews_and_read_their_threads() {
        let (dir, mut base, caller, review) = base_with_review();
        let other_repo = dir.path().join("other");
        let ticket = base.tasks().review(review).unwrap().ticket().unwrap();
        let agent = Role::Agent { thread: caller.clone() };
        let bot = Role::Bot { id: "planner".into() };

        let pending = json!({"pending_for_operator": true, "ticket": ticket});
        let list = call(&mut base, &agent, &caller, "review_list", pending.clone()).unwrap();
        assert!(
            list.starts_with(&format!(
                "Review {review} · Ticket {ticket} · First pass [open] · reviewers: the operator · 0 open threads"
            )),
            "{list}"
        );
        assert!(!list.contains("Round") && list.lines().count() == 1, "{list}");

        changes_requested(&mut base, review);
        // Waiting on its author, it's no longer pending for the operator.
        assert_eq!(call(&mut base, &agent, &caller, "review_list", pending.clone()).unwrap(), "No reviews.");
        let changes = call(&mut base, &bot, &caller, "review_list", json!({"status": "changes_requested"})).unwrap();
        assert!(
            changes.contains("[changes requested] · reviewers: the operator · 1 open thread")
                && changes.lines().count() == 1,
            "{changes}"
        );
        let detail = call(&mut base, &agent, &caller, "review_get", json!({"id": review})).unwrap();
        for expected in [
            "Check the redirect",
            "Diff: login.rs:2",
            "Link: https://example.com",
            "Note: Remember the redirect",
            "Output of cargo test:\npassed",
            "- Thread 1 · login.rs:2-4 [open]\n    the operator: Cover the redirect",
            "- the operator answered, changes requested: Please add coverage",
        ] {
            assert!(detail.contains(expected), "{detail}");
        }
        assert!(!detail.to_lowercase().contains("round"), "{detail}");

        // Asking again is the same review, pending again.
        assert_eq!(ask_for_review(&mut base, &agent, "Follow-up", &caller.repo), review);
        let list = call(&mut base, &agent, &caller, "review_list", pending).unwrap();
        assert!(list.starts_with(&format!("Review {review} · Ticket {ticket} · First pass [open]")), "{list}");

        // Every repo's reviews are listed and read, by bots and agents alike.
        let elsewhere = ask_for_review(&mut base, &Role::Operator, "Other repo", &other_repo);
        let on_repo = json!({"repo": other_repo, "status": "open"});
        for role in [&agent, &bot] {
            let seen = call(&mut base, role, &caller, "review_list", on_repo.clone()).unwrap();
            assert!(seen.starts_with(&format!("Review {elsewhere}")) && seen.lines().count() == 1, "{seen}");
            let all = call(&mut base, role, &caller, "review_list", json!({"status": "open"})).unwrap();
            assert!(all.contains(&format!("Review {review}")) && all.contains(&format!("Review {elsewhere}")), "{all}");
            let detail = call(&mut base, role, &caller, "review_get", json!({"id": elsewhere})).unwrap();
            assert!(detail.contains("Other repo"), "{detail}");
        }
        // A ticket's id doesn't name its review, nor does its old form.
        assert!(parse("review_get", &json!({"id": ticket.to_string()})).is_err());
        for (id, shown) in [(ticket.key(), ticket.key()), ("r999".into(), "CR-999".into())] {
            assert_eq!(
                call(&mut base, &agent, &caller, "review_get", json!({"id": id})),
                Err(format!("There's no review {shown}"))
            );
        }
        assert!(parse("review_get", &json!({"id": "x1"})).is_err());

        let answer =
            ReviewAnswer { verdict: Verdict::Approved, comment: None, line_comments: Vec::new(), replies: Vec::new() };
        base.apply(&Role::Operator, Op::Answer { id: review, answer }).unwrap();
        let list = call(&mut base, &agent, &caller, "review_list", json!({"status": "approved"})).unwrap();
        assert!(list.starts_with(&format!("Review {review}")) && list.contains("[approved]"), "{list}");
        assert!(parse("review_list", &json!({"status": "done"})).is_err());
        assert!(parse("review_get", &json!({})).is_err());
    }

    #[test]
    fn an_agent_replies_in_a_reviews_threads_and_resolves_them() {
        let (_dir, mut base, caller, review) = base_with_review();
        let agent = Role::Agent { thread: caller.clone() };
        changes_requested(&mut base, review);

        let reply = json!({
            "review": review, "thread": 1, "resolve": true,
            "text": "I covered the fallback instead because the redirect already has a test."
        });
        assert_eq!(
            call(&mut base, &agent, &caller, "review_comment", reply).unwrap(),
            format!("Said in thread 1 of review {review}, now resolved")
        );
        let request = base.tasks().review(review).unwrap().request.clone();
        let thread = request.thread(1).unwrap();
        assert!(thread.resolved);
        assert_eq!(thread.comments[1].text, "I covered the fallback instead because the redirect already has a test.");
        assert_eq!(thread.comments[1].by, Actor::Agent { thread: caller.clone() });
        assert!(request.open_threads().next().is_none());

        // Opening it again takes a reply, not a flag.
        let reopen = json!({"review": review, "thread": 1, "resolve": false});
        assert!(call(&mut base, &agent, &caller, "review_comment", reopen).is_err());
        // Replying opens it again; it starts a thread of its own on a line, and reads them back.
        let reply = json!({"review": review, "thread": 1, "text": "Do you want a separate test for logout?"});
        assert_eq!(
            call(&mut base, &agent, &caller, "review_comment", reply).unwrap(),
            format!("Said in thread 1 of review {review}, now open")
        );
        let new = json!({"review": review, "text": "Should this move?", "path": "login.rs", "line": 9});
        assert_eq!(
            call(&mut base, &agent, &caller, "review_comment", new).unwrap(),
            format!("Said in thread 2 of review {review}")
        );
        let detail = call(&mut base, &agent, &caller, "review_get", json!({"id": review})).unwrap();
        for expected in [
            "- Thread 1 · login.rs:2-4 [open]\n    the operator: Cover the redirect\n    the agent of thread session: I covered the fallback instead because the redirect already has a test.\n    the agent of thread session: Do you want a separate test for logout?",
            "- Thread 2 · login.rs:9 [open]\n    the agent of thread session: Should this move?",
            "- the agent of thread session resolved thread 1",
            "- the agent of thread session reopened thread 1",
        ] {
            assert!(detail.contains(expected), "{detail}");
        }
        // What isn't there is said, not made up.
        let missing = json!({"review": review, "thread": 9, "text": "?"});
        let refused = call(&mut base, &agent, &caller, "review_comment", missing).unwrap_err();
        assert!(refused.contains("has no thread 9"), "{refused}");
        assert!(parse("review_comment", &json!({"thread": 1})).is_err());
    }

    #[test]
    fn a_comment_can_start_on_a_removed_line_and_end_on_an_added_one() {
        let (_dir, mut base, caller, review) = base_with_review();
        let agent = Role::Agent { thread: caller.clone() };
        let across = json!({
            "review": review, "text": "Both of these?", "path": "login.rs",
            "start_line": 45, "start_side": "LEFT", "line": 894, "side": "RIGHT"
        });
        call(&mut base, &agent, &caller, "review_comment", across).unwrap();
        let thread = base.tasks().review(review).unwrap().request.threads.last().unwrap().clone();
        assert_eq!(thread.lines(), Some(LineRange::new(true, 45, false, 894)));
        // The side of a range's start is its end's unless said; one line has one side.
        let Call::ReviewComment { lines, .. } =
            parse("review_comment", &json!({"review": "r1", "path": "a", "start_line": 9, "line": 3, "side": "left"}))
                .unwrap()
        else {
            panic!("a comment")
        };
        assert_eq!(lines, Some(LineRange::new(true, 3, true, 9)));
        let Call::ReviewComment { lines, .. } =
            parse("review_comment", &json!({"review": "r1", "path": "a", "line": 3, "start_side": "LEFT"})).unwrap()
        else {
            panic!("a comment")
        };
        assert_eq!(lines, Some(LineRange::one(false, 3)));
        assert!(parse("review_comment", &json!({"review": "r1", "path": "a", "line": 3, "side": "UP"})).is_err());
        assert!(parse("review_comment", &json!({"review": "r1", "path": "a", "start_line": 3})).is_err());

        // review_get shows a range across both sides with the lines it was written on.
        let comment = LineComment::on(
            "login.rs".into(),
            Some(LineRange::new(true, 2, false, 3)),
            "One check?".into(),
            Some("-if a {}\n-if b {}\n+if a || b {}".into()),
        );
        let answer = ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: None,
            line_comments: vec![comment],
            replies: Vec::new(),
        };
        base.apply(&Role::Operator, Op::Answer { id: review, answer }).unwrap();
        let detail = call(&mut base, &agent, &caller, "review_get", json!({"id": review})).unwrap();
        let expected = "- Thread 2 · login.rs:L2–R3 [open]\n    ```diff\n    -if a {}\n    -if b {}\n    +if a || b {}\n    \
                        ```\n    the operator: One check?";
        assert!(detail.contains(expected), "{detail}");
        assert!(detail.contains("- Thread 1 · login.rs:L45–R894 [open]\n    the agent"), "{detail}");
    }

    #[test]
    fn a_comment_without_a_thread_is_posted_on_the_reviews_conversation() {
        let (_dir, mut base, caller, review) = base_with_review();
        let agent = Role::Agent { thread: caller.clone() };
        let comment = json!({"review": review, "text": "Kept the old table: it's shared"});
        assert_eq!(
            call(&mut base, &agent, &caller, "review_comment", comment).unwrap(),
            format!("Commented on review {review}")
        );
        let request = &base.tasks().review(review).unwrap().request;
        assert_eq!(request.threads, Vec::new(), "no thread to resolve");
        let detail = call(&mut base, &agent, &caller, "review_get", json!({"id": review})).unwrap();
        assert!(
            detail.contains("- the agent of thread session commented: Kept the old table: it's shared"),
            "{detail}"
        );
        assert!(call(&mut base, &agent, &caller, "review_comment", json!({"review": review})).is_err());
    }

    #[test]
    fn a_bot_can_answer_any_review() {
        let (_dir, mut base, caller, _) = base_with_review();
        let bot = Role::Bot { id: "reviewer".into() };
        let worker = ThreadRef { repo: caller.repo.clone(), id: "worker".into() };
        let agent = Role::Agent { thread: worker.clone() };
        let review = ask_for_review(&mut base, &agent, "Search", &caller.repo);
        assert!(base.tasks().review(review).unwrap().awaits_operator());

        let comment = json!({"review": review, "verdict": "comment", "note": "Checking the search"});
        call(&mut base, &bot, &caller, "review_answer", comment).unwrap();
        assert_eq!(base.tasks().review(review).unwrap().state(), ReviewState::WaitingOnReviewer);
        let changes = json!({
            "review": review, "verdict": "request_changes", "note": "Nearly",
            "comments": [{"path": "search.rs", "line": 3, "text": "Name it"}]
        });
        let told = call(&mut base, &bot, &caller, "review_answer", changes).unwrap();
        assert!(told.starts_with(&format!("Review {review}: changes requested\n\nNearly")), "{told}");
        assert!(told.contains("- search.rs:3 (thread 1): Name it"), "{told}");
        let resolve = json!({"review": review, "thread": 1, "resolve": true});
        assert_eq!(
            call(&mut base, &agent, &worker, "review_comment", resolve).unwrap(),
            format!("Thread 1 of review {review} is resolved")
        );
        let thread = base.tasks().review(review).unwrap().request.thread(1).unwrap();
        assert!(thread.resolved);
        assert_eq!(thread.comments.len(), 1);
        let round = json!({
            "review": review, "verdict": "approve", "note": "The search is ready",
            "comments": [{"text": "Good across all files"}, {"thread": 1, "text": "Thanks", "resolve": true}]
        });
        let told = call(&mut base, &bot, &caller, "review_answer", round).unwrap();
        assert_eq!(
            told,
            format!(
                "Review {review}: approved\n\nThe search is ready\n\n- the review (thread 2): Good across all files\n- search.rs:3 (thread 1): Thanks"
            )
        );
        let thread = base.tasks().review(review).unwrap().request.thread(1).unwrap();
        assert!(thread.resolved);
        assert_eq!(thread.comments.last().unwrap().by, Actor::Bot { id: "reviewer".into() });
        assert_eq!(base.tasks().review(review).unwrap().state(), ReviewState::Approved);
    }

    #[test]
    fn a_bots_worker_cant_ask_for_review_and_its_bot_opens_it_for_the_operator() {
        let (_dir, mut base, caller, _) = base_with_review();
        store_bot(base.hub(), "hubie");
        let work = NewTask {
            title: "Search".into(),
            repo: Some(caller.repo.clone()),
            assignee: Assignee::Bot { id: "hubie".into() },
            agent: Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None }),
            ready: true,
            ..NewTask::default()
        };
        let work = base.apply(&Role::Bot { id: "hubie".into() }, Op::Create(work)).unwrap().created.unwrap();
        let worker = ThreadRef { repo: caller.repo.clone(), id: "worker".into() };
        base.apply(&Role::Bot { id: "hubie".into() }, Op::Start { id: work, thread: worker.clone() }).unwrap();
        let agent = Role::Agent { thread: worker.clone() };

        // The worker can't pick its reviewer, and has no review to ask for: it completes.
        let picked = json!({"title": "Search", "summary": "Ready", "reviewer": "operator"});
        assert!(parse("request_review", &picked).unwrap_err().to_string().contains("leave out reviewer"));
        let asked = Op::RequestReview {
            review: NewReview { title: "Search".into(), ..NewReview::default() },
            texts: std::collections::BTreeMap::default(),
        };
        let refused = format!("{:?}", base.apply(&agent, asked).unwrap_err());
        assert!(
            refused.contains("You work for hubie: finish with task_complete; hubie opens the review."),
            "{refused}"
        );

        // Its bot opens the review of the ticket's work, by the ticket: it's pending for the operator.
        let bot = Role::Bot { id: "hubie".into() };
        let Call::Review { mut new, .. } =
            parse("request_review", &json!({"title": "Search", "summary": "Ready", "target": "main", "ticket": work}))
                .unwrap()
        else {
            panic!("a review request")
        };
        assert_eq!(new.ticket, Some(work));
        new.repo = Some(caller.repo.clone());
        new.thread = Some(caller.clone());
        let opened = Op::RequestReview { review: *new, texts: std::collections::BTreeMap::default() };
        let review = base.apply(&bot, opened).unwrap().review.unwrap();
        assert!(base.tasks().review(review).unwrap().awaits_operator());
        assert_eq!(base.tasks().requester(review), Some(caller.clone()));
        let pending = json!({"pending_for_operator": true, "ticket": work});
        let list = call(&mut base, &agent, &worker, "review_list", pending).unwrap();
        assert!(list.contains(&review.to_string()), "{list}");
        // The worker can't add reviewers to it either.
        store_bot(base.hub(), "other");
        let add = json!({"review": review, "reviewer": "bot:other"});
        let refused =
            carry_out(&mut base, &agent, &worker, &worker.repo, parse("review_add_reviewer", &add).unwrap()).unwrap();
        assert!(refused.unwrap_err().contains("is yours"));
        assert!(parse("review_add_reviewer", &json!({"review": review, "reviewer": "unassigned"})).is_err());
    }

    #[test]
    fn an_agent_records_the_users_answer_from_its_conversation() {
        let (_dir, mut base, caller, review) = base_with_review();
        let agent = Role::Agent { thread: caller.clone() };
        // Not on its own account.
        let unsaid = json!({"review": review, "verdict": "approve"});
        let refused = call(&mut base, &agent, &caller, "review_answer", unsaid).unwrap_err();
        assert!(refused.contains("record the user's answer only when they gave it"), "{refused}");

        let said = json!({"review": review, "verdict": "approve", "note": "\"Ok you can commit to main\""});
        let told = call(&mut base, &agent, &caller, "review_answer", said).unwrap();
        assert!(told.starts_with(&format!("Review {review}: approved")), "{told}");
        assert_eq!(base.tasks().review(review).unwrap().state(), ReviewState::Approved);
        let detail = call(&mut base, &agent, &caller, "review_get", json!({"id": review})).unwrap();
        let line =
            "- the agent of thread session answered for the user, in chat, approved: \"Ok you can commit to main\"";
        assert!(detail.contains(line), "{detail}");

        // Closing says why.
        let second = ask_for_review(&mut base, &Role::Operator, "Another", &caller.repo);
        let close = json!({"review": second, "verdict": "close", "note": "\"Drop it\": replaced by t9"});
        let told = call(&mut base, &agent, &caller, "review_answer", close).unwrap();
        assert_eq!(told, format!("Review {second}: closed\n\n\"Drop it\": replaced by t9"));
        assert_eq!(base.tasks().review(second).unwrap().state(), ReviewState::Closed);
        // A merge is the app's to look up in the repository.
        let merged = parse("review_answer", &json!({"review": review, "verdict": "merged", "commit": "abc1234"}));
        assert_eq!(merged.unwrap(), Call::ReviewMerged { review: review.into(), commit: "abc1234".into() });
        assert!(parse("review_answer", &json!({"review": review, "verdict": "merged"})).is_err());
        assert!(parse("review_answer", &json!({"review": review, "verdict": "lgtm"})).is_err());
    }

    #[test]
    fn a_ticket_is_made_on_linear_with_host_and_team() {
        let made = |fields: Value| match parse("task_create", &fields).unwrap() {
            Call::Create { new, .. } => new,
            other => panic!("{other:?}"),
        };
        assert_eq!(made(json!({"title": "x"})).host, None);
        assert_eq!(made(json!({"title": "x", "host": "local"})).host, None);
        let on = made(json!({"title": "x", "host": "linear", "team": "WW"})).host.unwrap();
        assert_eq!((on.host, on.team.as_str()), (Some(Host::Linear), "WW"));
        // The team may be left out: the data layer takes the only team that's on.
        assert_eq!(made(json!({"title": "x", "host": "linear"})).host.unwrap().team, "");
        assert!(parse("task_create", &json!({"title": "x", "host": "jira"})).is_err());
        assert!(parse("task_create", &json!({"title": "x", "team": "WW"})).is_err());
    }

    #[test]
    fn a_hosted_ticket_shows_its_host_its_delegate_and_who_its_work_waits_on() {
        let mut task: Task = serde_json::from_value(json!({
            "id": "t1", "title": "Fix", "created_by": {"type": "operator"}, "created": 1, "updated": 1,
            "assignee": {"type": "person", "id": "operator"},
            "delegate": {"type": "bot", "id": "hubie"},
            "agent": {"kind": "claude"},
            "remote": {"host": "linear", "connection": "linear", "id": "i-1", "key": "WW-9"},
        }))
        .unwrap();
        task.id = TaskId(1);
        let text = full_in(&Tasks::default(), &task, None, &[], &FileStore::new(PathBuf::from("/nonexistent")));
        assert!(text.starts_with("WW-9 ["), "{text}");
        assert!(text.contains("delegated to bot:hubie"), "{text}");
        assert!(text.contains("Host: Linear (WW-9)\nDelegate: bot:hubie"), "{text}");
        assert!(text.contains("Finished work waits in review on: bot:hubie (the party it works for)"), "{text}");
    }

    #[test]
    fn reads_calls() {
        let call = parse(
            "task_create",
            &json!({"title": "Split the module", "assignee": "claude:opus", "blocked_by": ["t2"], "priority": "high"}),
        )
        .unwrap();
        let Call::Create { new, .. } = call else { panic!("a new task") };
        assert_eq!(new.title, "Split the module");
        assert_eq!(new.assignee, Assignee::Unassigned);
        assert_eq!(new.agent, Some(AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None }));
        assert_eq!((new.blocked_by, new.priority, new.ready), (vec![TaskId(2)], Priority::High, true));

        let call = parse("task_update", &json!({"add_blocked_by": ["t2"], "comment": "Needs a key"})).unwrap();
        assert_eq!(
            call,
            Call::Change { id: None, changes: vec![Change::Block(TaskId(2)), Change::Comment("Needs a key".into())] }
        );
        let call = parse("task_comment", &json!({"id": "t4", "text": "Post it", "for_operator": true})).unwrap();
        assert_eq!(
            call,
            Call::Change { id: Some(TaskId(4)), changes: vec![Change::CommentForOperator("Post it".into())] }
        );
        let Call::ReviewComment { for_operator, .. } =
            parse("review_comment", &json!({"review": "q1", "text": "Post it", "for_operator": true})).unwrap()
        else {
            panic!("a review comment")
        };
        assert!(for_operator);
        let Call::ReviewComment { for_operator, .. } =
            parse("review_comment", &json!({"review": "q1", "text": "Local"})).unwrap()
        else {
            panic!("a review comment")
        };
        assert!(!for_operator);
        let Call::ReviewAnswer { for_operator, .. } =
            parse("review_answer", &json!({"review": "q1", "verdict": "comment", "note": "x", "for_operator": true}))
                .unwrap()
        else {
            panic!("a review answer")
        };
        assert!(for_operator);
        let tools = definitions(ToolRole::Bot);
        for name in ["review_comment", "review_answer"] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            assert_eq!(tool["inputSchema"]["properties"]["for_operator"]["type"], "boolean");
            let description = tool["description"].as_str().unwrap();
            assert!(description.contains("for_operator") && description.contains("GitHub"), "{name}");
        }
        let call = parse("task_comment", &json!({"id": "t4", "text": "Local"})).unwrap();
        assert_eq!(call, Call::Change { id: Some(TaskId(4)), changes: vec![Change::Comment("Local".into())] });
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
            }),
        )
        .unwrap();
        let Call::Review { new, target, .. } = call else { panic!("a review") };
        assert_eq!((target, new.ticket, new.thread), (None, None, None));
        assert_eq!(
            new.request.items,
            [
                ReviewItem::File { path: "src/login.rs".into(), line: Some(42), diff: true, version: None },
                ReviewItem::Link { url: "http://localhost:3000".into() }
            ]
        );
        assert!(parse("request_review", &json!({"title": "x"})).is_err());
        let Call::Review { new, branch, .. } = parse(
            "request_review",
            &json!({"title": "x", "summary": "y", "target": "main", "repo": "/work/wg", "branch": "polish"}),
        )
        .unwrap() else {
            panic!("a review")
        };
        assert_eq!((new.repo, branch), (Some("/work/wg".into()), Some("polish".to_owned())));
        let empty = parse("request_review", &json!({"title": "x", "summary": "y", "branch": " "}));
        assert!(empty.unwrap_err().to_string().contains("branch must name a branch"));
        assert!(parse("request_review", &json!({"title": "x", "summary": "y", "items": [{"type": "pdf"}]})).is_err());
    }

    #[test]
    fn changes_become_ops_in_the_callers_repo() {
        let caller = ThreadRef { repo: "/p".into(), id: "a".into() };
        let op =
            Change::Attach { thread: None, executing: false }.op(TaskId(3), Path::new("/p"), Some(&caller)).unwrap();
        assert_eq!(op, Op::Attach { id: TaskId(3), thread: caller.clone(), executing: false });
        let op =
            Change::Attach { thread: None, executing: true }.op(TaskId(3), Path::new("/p"), Some(&caller)).unwrap();
        assert_eq!(op, Op::PickUp { id: TaskId(3), thread: caller, reported_model: None });
        let op = Change::Detach { thread: Some("b".into()) }.op(TaskId(3), Path::new("/p"), None).unwrap();
        assert_eq!(op, Op::Detach { id: TaskId(3), thread: ThreadRef { repo: "/p".into(), id: "b".into() } });
    }

    #[test]
    fn task_attach_picks_up_work_in_the_calling_conversation() {
        use ar_store::thread_data::ThreadAction;
        use ar_store::threads::{ThreadMeta, ThreadState};

        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let caller = ThreadRef { repo: "/p".into(), id: "caller".into() };
        let worker = ThreadRef { repo: caller.repo.clone(), id: "worker".into() };
        for thread in [&caller, &worker] {
            let meta: ThreadMeta = serde_json::from_value(json!({
                "id": thread.id, "agent": "claude", "title": thread.id,
                "state": "running", "model": "opus", "created": 1, "updated": 1
            }))
            .unwrap();
            let action = ThreadAction::Create { repo: thread.repo.clone(), meta };
            hub.apply(&ar_data::Actor::App, &action).unwrap();
        }
        let mut base = HubTasks::new(hub.clone()).unwrap();
        let role = Role::Agent { thread: caller.clone() };
        let call = |base: &mut HubTasks, tool, args| {
            carry_out(base, &role, &caller, &caller.repo, parse(tool, &args).unwrap()).unwrap()
        };
        let new =
            NewTask { title: "Work here".into(), repo: Some(caller.repo.clone()), ready: true, ..NewTask::default() };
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
        assert_eq!(task.assignee, Assignee::operator());
        assert!(task.goes_to_assignee());
        assert_eq!(task.agent, Some(AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None }));

        let answer = call(&mut base, "task_complete", json!({"outcome": "Finished here"})).unwrap();
        assert!(answer.contains("in_review"), "{answer}");
        let task = base.tasks().get(id).unwrap();
        assert_eq!(task.threads.executing.as_ref(), Some(&caller));
        assert_eq!(task.outcome.as_deref(), Some("Finished here"));
        assert_eq!(task.status, Status::InReview);

        // Anyone may finish it, as in Linear: a bot moves the operator's ticket to done.
        let (bot, home) =
            (Role::Bot { id: "hubie".into() }, ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() });
        let done = parse("task_update", &json!({"id": id, "status": "done"})).unwrap();
        carry_out(&mut base, &bot, &home, &home.repo, done).unwrap().unwrap();
        assert_eq!(base.tasks().get(id).unwrap().status, Status::Done);
    }

    #[test]
    fn bots_and_agents_read_comment_on_and_update_tickets_in_any_repo() {
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let mut base = HubTasks::new(hub).unwrap();
        let ticket = |base: &mut HubTasks, repo: &str| {
            let new = NewTask { title: "Fix the login".into(), repo: Some(repo.into()), ..NewTask::default() };
            base.apply(&Role::Operator, Op::Create(new)).unwrap().created.unwrap()
        };
        let (wg, other) = (ticket(&mut base, "/work/wg"), ticket(&mut base, "/work/other"));
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() };
        let worker = ThreadRef { repo: "/work/app".into(), id: "worker".into() };
        let bot = Role::Bot { id: "hubie".into() };
        let agent = Role::Agent { thread: worker.clone() };
        for (role, caller, id) in [(&bot, &home, wg), (&agent, &worker, other)] {
            let got = call(&mut base, role, caller, "task_get", json!({"id": id})).unwrap();
            assert!(got.contains("Fix the login"), "{got}");
            call(&mut base, role, caller, "task_comment", json!({"id": id, "text": "On it"})).unwrap();
            let update = json!({"id": id, "priority": "high", "status": "backlog", "comment": "Waiting on access"});
            call(&mut base, role, caller, "task_update", update).unwrap();
            let task = base.tasks().get(id).unwrap();
            assert_eq!((task.status, task.priority), (Status::Backlog, Priority::High));
            let listed = call(&mut base, role, caller, "task_list", json!({})).unwrap();
            assert!(listed.contains(&wg.to_string()) && listed.contains(&other.to_string()), "{listed}");
        }
        // A bot's new task is in no repo unless it names one.
        let made = call(&mut base, &bot, &home, "task_create", json!({"title": "Plan"})).unwrap();
        let id = base.tasks().all().max_by_key(|task| task.id).unwrap().id;
        assert!(made.contains(&id.to_string()) && base.tasks().get(id).unwrap().repo.is_none(), "{made}");
        call(&mut base, &bot, &home, "task_create", json!({"title": "Fix there", "repo": "/work/wg"})).unwrap();
        let id = base.tasks().all().max_by_key(|task| task.id).unwrap().id;
        assert_eq!(base.tasks().get(id).unwrap().repo, Some(PathBuf::from("/work/wg")));
    }

    #[test]
    fn project_means_a_project_and_repo_a_folder() {
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let mut base = HubTasks::new(hub).unwrap();
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() };
        let bot = Role::Bot { id: "hubie".into() };
        let mut run = |tool: &str, args: Value| {
            carry_out(&mut base, &bot, &home, &home.repo, parse(tool, &args).unwrap()).unwrap()
        };
        let made =
            run("project_create", json!({"name": "Website", "lead": "operator", "target": "2027-03-31"})).unwrap();
        assert!(made.starts_with("Made P-1 [backlog, lead operator, target 2027-03-31] Website"), "{made}");
        // By name, in any case, or by id.
        let first =
            run("task_create", json!({"title": "Pricing page", "project": "website", "repo": "/work/wg"})).unwrap();
        let id: TaskId = first.split_whitespace().nth(1).unwrap().parse().unwrap();
        let second = run("task_create", json!({"title": "Contact form", "project": "P-1"})).unwrap();
        let other: TaskId = second.split_whitespace().nth(1).unwrap().parse().unwrap();
        let plain = run("task_create", json!({"title": "Unrelated"})).unwrap();
        let plain: TaskId = plain.split_whitespace().nth(1).unwrap().parse().unwrap();
        let listed = run("task_list", json!({"project": "Website"})).unwrap();
        assert!(listed.contains(&id.to_string()) && listed.contains(&other.to_string()), "{listed}");
        assert!(!listed.contains(&plain.to_string()), "{listed}");
        let got = run("task_get", json!({"id": id.to_string()})).unwrap();
        assert!(got.contains("Repo: /work/wg\nProject: Website (P-1)"), "{got}");
        // Out of the project and into it again, by id.
        run("task_update", json!({"id": other.to_string(), "project": null})).unwrap();
        run("task_update", json!({"id": plain.to_string(), "project": "p1"})).unwrap();
        let listed = run("task_list", json!({"project": "P-1"})).unwrap();
        assert!(listed.contains(&plain.to_string()) && !listed.contains(&other.to_string()), "{listed}");
        // Only `repo` is a folder: a path given as `project` is an unknown project, and changes nothing.
        let err = run("task_create", json!({"title": "Old name", "project": "/work/wg"})).unwrap_err();
        assert!(err.contains("No project \"/work/wg\""), "{err}");
        let err = run("task_update", json!({"id": id.to_string(), "project": "/work/old"})).unwrap_err();
        assert!(err.contains("No project"), "{err}");
        assert!(run("task_list", json!({"project": "/work/wg"})).is_err());
        assert_eq!(base.tasks().get(id).unwrap().repo, Some(PathBuf::from("/work/wg")));
        assert!(parse("task_update", &json!({"id": id.to_string(), "project": ""})).is_err());
    }

    #[test]
    fn the_project_tools_read_and_change_projects() {
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let mut base = HubTasks::new(hub).unwrap();
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() };
        let bot = Role::Bot { id: "hubie".into() };
        let mut run = |tool: &str, args: Value| {
            carry_out(&mut base, &bot, &home, &home.repo, parse(tool, &args).unwrap()).unwrap()
        };
        assert_eq!(run("project_list", json!({})).unwrap(), "No projects.");
        run("project_create", json!({"name": "Website", "description": "Relaunch", "status": "started"})).unwrap();
        run("project_create", json!({"name": "Docs", "lead": "bot:hubie"})).unwrap();
        assert!(run("project_create", json!({"name": "website"})).unwrap_err().contains("already a project"));
        assert!(run("project_create", json!({"name": "Odd", "status": "soon"})).unwrap_err().contains("status is"));
        assert!(
            run("project_create", json!({"name": "Odd", "target": "next week"})).unwrap_err().contains("2027-01-15")
        );
        assert!(run("project_create", json!({"name": "Odd", "lead": "someone"})).unwrap_err().contains("lead is"));
        let listed = run("project_list", json!({})).unwrap();
        let lines: Vec<&str> = listed.lines().collect();
        assert_eq!(lines.len(), 2, "{listed}");
        assert!(lines[0].starts_with("P-1 [started] Website (0 tickets, 0 done)"), "{listed}");
        assert!(lines[1].starts_with("P-2 [backlog, lead bot:hubie] Docs"), "{listed}");
        assert_eq!(run("project_list", json!({"search": "DOC"})).unwrap().lines().count(), 1);
        let updated = run(
            "project_update",
            json!({"project": "docs", "status": "paused", "lead": null, "start": "2027-01-04", "target": "2027-02-01"}),
        )
        .unwrap();
        assert!(updated.contains("Status: Paused\nLead: none\nStart: 2027-01-04\nTarget: 2027-02-01"), "{updated}");
        assert!(run("project_update", json!({"project": "docs"})).unwrap_err().contains("Nothing to change"));
        assert!(run("project_get", json!({"project": "P-9"})).unwrap_err().contains("No project"));
        run("project_update", json!({"project": "Docs", "archived": true})).unwrap();
        assert_eq!(run("project_list", json!({})).unwrap().lines().count(), 1);
        let all = run("project_list", json!({"include_archived": true})).unwrap();
        assert!(all.contains("archived"), "{all}");
        let got = run("project_get", json!({"project": "website"})).unwrap();
        assert!(got.contains("Relaunch") && got.ends_with("No tickets."), "{got}");
        run("task_create", json!({"title": "Pricing page", "project": "Website"})).unwrap();
        let got = run("project_get", json!({"project": "P-1"})).unwrap();
        assert!(got.contains("Tickets:\nAH-1 ") && got.contains("Pricing page"), "{got}");
        assert!(run("project_list", json!({})).unwrap().contains("(1 tickets, 0 done)"));
    }

    #[test]
    fn the_project_update_tools_post_edit_list_and_delete_updates() {
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let mut base = HubTasks::new(hub).unwrap();
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() };
        let bot = Role::Bot { id: "hubie".into() };
        let mut run_as = |role: &Role, tool: &str, args: Value| {
            carry_out(&mut base, role, &home, &home.repo, parse(tool, &args).unwrap()).unwrap()
        };
        run_as(&Role::Operator, "project_create", json!({"name": "Website"})).unwrap();
        assert_eq!(run_as(&bot, "project_update_list", json!({"project": "website"})).unwrap(), "No updates on P-1.");
        assert!(run_as(&bot, "project_get", json!({"project": "P-1"})).unwrap().contains("\nHealth: none"));

        let posted = run_as(
            &Role::Operator,
            "project_update_post",
            json!({"project": "Website", "body": "Design is done", "health": "on_track"}),
        )
        .unwrap();
        assert!(posted.starts_with("Posted PU-1 on P-1 [on_track, operator, "), "{posted}");
        let err = run_as(&bot, "project_update_post", json!({"project": "P-1", "body": "x", "health": "fine"}));
        assert_eq!(err.unwrap_err(), "health is on_track, at_risk, off_track, not \"fine\"");
        assert!(
            run_as(&bot, "project_update_post", json!({"project": "P-1", "body": " ", "health": "at_risk"}))
                .unwrap_err()
                .contains("needs something written")
        );
        run_as(&bot, "project_update_post", json!({"project": "P-1", "body": "Slipping", "health": "At risk"}))
            .unwrap();

        let got = run_as(&bot, "project_get", json!({"project": "P-1"})).unwrap();
        assert!(got.contains("Health: at_risk (PU-2, bot:hubie, "), "{got}");
        assert!(got.contains("Latest update PU-2:\nSlipping"), "{got}");
        assert!(run_as(&bot, "project_list", json!({})).unwrap().starts_with("P-1 [backlog, at_risk] Website"));
        let listed = run_as(&bot, "project_update_list", json!({"project": "P-1"})).unwrap();
        assert!(listed.starts_with("PU-2 on P-1 [at_risk, bot:hubie, "), "{listed}");
        assert!(listed.contains("Slipping\n\nPU-1 on P-1 [on_track, operator, "), "{listed}");
        let one = run_as(&bot, "project_update_list", json!({"project": "P-1", "limit": 1})).unwrap();
        assert!(!one.contains("PU-1"), "{one}");

        // A bot edits the operator's update, and the latest update's health is the project's.
        let edited = run_as(&bot, "project_update_edit", json!({"update": "pu-1", "body": "Design and copy done"}));
        assert!(edited.unwrap().contains("PU-1 on P-1 [on_track, operator, "), "edited");
        run_as(&bot, "project_update_edit", json!({"update": "PU-2", "health": "off_track"})).unwrap();
        assert!(run_as(&bot, "project_get", json!({"project": "P-1"})).unwrap().contains("Health: off_track"));
        assert!(
            run_as(&bot, "project_update_edit", json!({"update": "PU-2"})).unwrap_err().contains("Nothing to change")
        );
        assert!(
            run_as(&bot, "project_update_edit", json!({"update": "PU-9", "body": "x"}))
                .unwrap_err()
                .contains("No project update PU-9")
        );

        assert_eq!(run_as(&bot, "project_update_delete", json!({"update": "PU-2"})).unwrap(), "Deleted PU-2");
        assert!(run_as(&bot, "project_get", json!({"project": "P-1"})).unwrap().contains("Health: on_track (PU-1"));
        run_as(&Role::Operator, "project_update_delete", json!({"update": "PU-1"})).unwrap();
        assert!(run_as(&bot, "project_get", json!({"project": "P-1"})).unwrap().contains("\nHealth: none"));
    }

    #[test]
    fn the_task_tools_use_the_default_agent_when_the_assignment_is_omitted_or_cleared() {
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let mut base = HubTasks::new(hub).unwrap();
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() };
        let bot = Role::Bot { id: "hubie".into() };
        let mut call =
            |tool, args| carry_out(&mut base, &bot, &home, &home.repo, parse(tool, &args).unwrap()).unwrap().unwrap();
        let made = call("task_create", json!({"title": "Fix the login", "repo": "/p", "strongest": true}));
        let id: TaskId = made.split_whitespace().nth(1).unwrap().parse().unwrap();
        let read = call("task_get", json!({"id": id}));
        assert!(read.contains("Agent: default agent at start"), "{read}");
        call("task_assign", json!({"id": id, "agent": "codex", "model": "gpt", "effort": "high"}));
        let read = call("task_get", json!({"id": id}));
        assert!(read.contains("Codex, gpt, high, strongest model"), "{read}");
        call("task_assign", json!({"id": id, "agent": null}));
        call("task_update", json!({"id": id, "status": "in_development"}));
        let thread = ThreadRef { repo: "/p".into(), id: "worker".into() };
        base.apply(&Role::App, Op::Start { id, thread }).unwrap();
        let task = base.tasks().get(id).unwrap();
        assert_eq!(task.agent.as_ref().unwrap().kind, AgentKind::Claude);
        assert!(task.strongest && task.goes_to_assignee());
        assert!(parse("task_create", &json!({"title": "x", "agent": "any"})).is_err());
    }

    /// `review`, deprecated, still reads: the party becomes a watcher.
    #[test]
    fn the_old_review_param_adds_a_watcher() {
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        store_bot(&hub, "planner");
        let mut base = HubTasks::new(hub).unwrap();
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "hubie".into() };
        let bot = Role::Bot { id: "hubie".into() };
        let mut create = |args: Value| {
            let made =
                carry_out(&mut base, &bot, &home, &home.repo, parse("task_create", &args).unwrap()).unwrap().unwrap();
            let id: TaskId = made.split_whitespace().nth(1).unwrap().parse().unwrap();
            (base.tasks().get(id).unwrap().watchers.clone(), id)
        };
        let (watchers, id) = create(json!({"title": "Fix", "repo": "/p", "review": "bot:planner"}));
        assert_eq!(watchers, [Party::Bot { id: "planner".into() }]);
        let (watchers, _) = create(json!({"title": "Plain", "repo": "/p", "review": "none"}));
        assert_eq!(watchers, []);
        let (watchers, _) = create(json!({"title": "Mine", "repo": "/p", "review": "operator", "watch": true}));
        assert_eq!(watchers, [Party::Bot { id: "hubie".into() }, Party::operator()]);
        let text = carry_out(&mut base, &bot, &home, &home.repo, parse("task_get", &json!({"id": id})).unwrap())
            .unwrap()
            .unwrap();
        assert!(text.contains("Watched by: bot:planner"), "{text}");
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
        for role in [ToolRole::Agent, ToolRole::Worker, ToolRole::Bot] {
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
        // An agent working for a bot finishes with task_complete: the bot opens the review.
        assert_eq!(ToolRole::parse("worker"), Some(ToolRole::Worker));
        assert!(ToolRole::Worker.tools().contains(&"task_complete"));
        assert!(!ToolRole::Worker.tools().contains(&"request_review"));
        assert!(
            ToolRole::Agent.tools().contains(&"request_review") && ToolRole::Bot.tools().contains(&"request_review")
        );
        let mut worker: Vec<&str> = ToolRole::Worker.tools().to_vec();
        worker.push("request_review");
        worker.sort_unstable();
        let mut agent: Vec<&str> = ToolRole::Agent.tools().to_vec();
        agent.sort_unstable();
        assert_eq!(worker, agent);
    }

    #[test]
    fn task_plan_reads_writes_or_decides() {
        let plan = |fields: Value| parse("task_plan", &fields);
        let act = |fields: Value| match plan(fields).unwrap() {
            Call::Plan { act, .. } => act,
            call => panic!("{call:?}"),
        };
        assert_eq!(act(json!({"id": "t1"})), PlanCall::Get { version: None });
        assert_eq!(act(json!({"id": "t1", "version": 2})), PlanCall::Get { version: Some(2) });
        assert_eq!(act(json!({"id": "t1", "plan": "1. Do it"})), PlanCall::Write("1. Do it".into()));
        assert_eq!(
            act(json!({"id": "t1", "decision": "reject", "note": "Smaller"})),
            PlanCall::Decide { version: None, approve: false, note: Some("Smaller".into()) }
        );
        assert!(plan(json!({"id": "t1", "plan": "x", "decision": "approve"})).is_err());
        assert!(plan(json!({"id": "t1", "decision": "maybe"})).is_err());
        assert!(plan(json!({"id": "t1", "version": 0})).is_err());
    }

    #[test]
    fn a_ticket_names_its_planner_apart_from_its_agent() {
        let claude =
            |model: Option<&str>| AgentSpec { kind: AgentKind::Claude, model: model.map(str::to_owned), effort: None };
        let created = |fields: Value| match parse("task_create", &fields).unwrap() {
            Call::Create { new, .. } => new.planner,
            call => panic!("{call:?}"),
        };
        let updated = |fields: Value| match parse("task_update", &fields).unwrap() {
            Call::Change { changes, .. } => changes.into_iter().find_map(|change| match change {
                Change::Edit(edit) => edit.planner,
                _ => None,
            }),
            call => panic!("{call:?}"),
        };
        // At creation, with its model; and none by default (Settings' planner).
        assert_eq!(
            created(json!({"title": "T", "planner": "claude", "planner_model": "opus"})),
            Some(claude(Some("opus")))
        );
        assert_eq!(created(json!({"title": "T"})), None);
        // On update: set, cleared with null, or not mentioned (no change at all).
        assert_eq!(updated(json!({"id": "t1", "planner": "claude"})), Some(Some(claude(None))));
        assert_eq!(updated(json!({"id": "t1", "planner": null})), Some(None));
        assert_eq!(updated(json!({"id": "t1", "priority": "high"})), None);
        // A model needs a planner to belong to.
        assert!(parse("task_update", &json!({"id": "t1", "planner_model": "opus"})).is_err());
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
        assert!(text.starts_with("AH-2 [to_do, high] UI (unassigned)"), "{text}");
        assert!(text.contains("Part of: AH-1 [to_do] Ship search"), "{text}");
        assert!(text.contains("Wire it up.") && text.contains("- the operator commented: Use the box"), "{text}");
        let all: Vec<&Task> = tasks.all().collect();
        assert_eq!(lines(&all).lines().count(), 2);
        assert_eq!(lines(&[]), "No tasks.");
        // Its comments stay past the last 20 entries, which the rest of its history keeps to.
        let watch = |watch| Entry {
            at: 3,
            actor: Actor::Operator,
            change: Changed::Watching { watch, party: Some(Party::Bot { id: "hubie".into() }) },
        };
        let older = [watch(true)].into_iter().chain(history).chain((0..20).map(|n| watch(n % 2 == 0)));
        let text = full(&tasks, tasks.get(child).unwrap(), &older.collect::<Vec<_>>(), &store);
        assert!(text.contains("- the operator commented: Use the box"), "{text}");
        assert_eq!(text.matches("as a watcher").count(), 20, "{text}");
    }

    /// `task_add_file` end to end on a data layer: the copy, the record, the
    /// comment showing it, and `task_get` giving its path.
    #[test]
    fn an_agent_adds_a_file_from_its_worktree_to_its_task() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let worktree = dir.path().join("worktree");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir_all(worktree.join("shots")).unwrap();
        std::fs::write(worktree.join("shots/after.png"), b"png").unwrap();
        let hub = std::sync::Arc::new(ar_data::Hub::open(&dir.path().join("hub.db")).unwrap());
        let mut base = HubTasks::new(hub.clone()).unwrap();
        let caller = ThreadRef { repo: repo.clone(), id: "worker".into() };
        let new = NewTask {
            title: "Fix the layout".into(),
            repo: Some(repo.clone()),
            agent: Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None }),
            ready: true,
            ..NewTask::default()
        };
        let id = base.apply(&Role::Operator, Op::Create(new)).unwrap().created.unwrap();
        base.apply(&Role::Operator, Op::Start { id, thread: caller.clone() }).unwrap();
        let agent = Role::Agent { thread: caller.clone() };
        let call = |base: &mut HubTasks, tool: &str, arguments: Value| {
            let call = parse(tool, &arguments).unwrap();
            carry_out(base, &agent, &caller, &worktree, call).unwrap()
        };

        // From the folder it works in, onto its own task, in a comment.
        let answer = call(&mut base, "task_add_file", json!({"path": "shots/after.png", "comment": "Fixed:"})).unwrap();
        let task = base.tasks().get(id).unwrap().clone();
        let kept = base.files().path(id, &task.files[0]);
        let embed = format!("![after.png](<{}>)", task.files[0].link());
        assert_eq!(
            answer,
            format!("Added after.png to {id}, kept at {}. Embed it in a text of {id} with {embed}", kept.display())
        );
        assert_eq!(std::fs::read(&kept).unwrap(), b"png");
        assert_eq!(task.files[0].added_by, agent.actor());
        let comment = base.history(id).into_iter().find_map(|entry| match entry.change {
            Changed::Comment { text, .. } => Some(text),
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
        let err = call(&mut base, "task_add_file", json!({"path": "nope.png"})).unwrap_err();
        assert!(err.contains(&worktree.join("nope.png").display().to_string()), "{err}");
        assert!(parse("task_add_file", &json!({})).is_err());
        assert_eq!(base.tasks().get(id).unwrap().files.len(), 2);
    }

    /// `review_comment` and `review_answer` keep the files their texts link with the review's
    /// ticket and link them as a task's comments do; a missing file changes nothing.
    #[test]
    fn an_agent_embeds_local_files_in_its_review_texts() {
        let (_dir, mut base, caller, review) = base_with_review();
        let ticket = base.tasks().review(review).unwrap().ticket().unwrap();
        let agent = Role::Agent { thread: caller.clone() };
        std::fs::create_dir_all(caller.repo.join("shots")).unwrap();
        std::fs::write(caller.repo.join("shots/one.png"), b"one").unwrap();
        std::fs::write(caller.repo.join("shots/two.png"), b"two").unwrap();
        let said = |base: &HubTasks| -> Vec<String> {
            let request = &base.tasks().review(review).unwrap().request;
            let events = request.timeline.iter().filter_map(|event| match &event.what {
                ReviewChange::Comment { text, .. } => Some(text.clone()),
                ReviewChange::Submitted { comment, .. } => comment.clone(),
                _ => None,
            });
            let threads = request.threads.iter().flat_map(|thread| thread.comments.iter().map(|c| c.text.clone()));
            events.chain(threads).collect()
        };
        let home = base.files().task_dir(ticket);
        let linked = |text: &str| {
            let embed = ar_tasks::files::embeds(text).pop().expect("a stored link");
            let path = ar_tasks::files::resolve(&home, &embed.link);
            (embed, path)
        };

        let comment = json!({"review": review, "text": "Look: ![](shots/one.png)"});
        call(&mut base, &agent, &caller, "review_comment", comment).unwrap();
        let text = said(&base).pop().unwrap();
        assert!(text.starts_with("Look: ![one.png](<files/"), "{text}");
        let (embed, path) = linked(&text);
        assert!(embed.image);
        assert_eq!(std::fs::read(path).unwrap(), b"one");

        let answer = json!({
            "review": review,
            "verdict": "request_changes",
            "note": "See ![two](shots/two.png)",
            "comments": [{"path": "login.rs", "line": 2, "text": "Here: ![](shots/one.png)"}],
        });
        call(&mut base, &agent, &caller, "review_answer", answer).unwrap();
        let all = said(&base);
        for text in &all[all.len() - 2..] {
            assert!(!text.contains("shots/"), "{text}");
            assert_eq!(std::fs::read(linked(text).1).unwrap().len(), 3);
        }

        // A missing file refuses the call with nothing changed.
        let before = base.tasks().review(review).unwrap().clone();
        let comment = json!({"review": review, "text": "![ok](shots/one.png) ![gone](shots/gone.png)"});
        let err = call(&mut base, &agent, &caller, "review_comment", comment).unwrap_err();
        assert!(err.contains("shots/gone.png") && err.contains("nothing was changed"), "{err}");
        let answer = json!({"review": review, "verdict": "comment", "note": "![gone](shots/gone.png)"});
        assert!(call(&mut base, &agent, &caller, "review_answer", answer).is_err());
        assert_eq!(base.tasks().review(review).unwrap(), &before);
        let drafts = base.files().root().join("drafts");
        assert!(!drafts.exists() || std::fs::read_dir(&drafts).unwrap().count() == 0);
    }

    /// Texts an agent writes with Markdown links to local files: `task_create`,
    /// `task_update` and `task_comment` keep the files and link them where they are.
    #[test]
    fn an_agent_embeds_local_files_in_its_texts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("shots")).unwrap();
        std::fs::write(repo.join("shots/before.png"), b"before").unwrap();
        std::fs::write(repo.join("shots/after.png"), b"after").unwrap();
        let hub = std::sync::Arc::new(ar_data::Hub::open(&dir.path().join("hub.db")).unwrap());
        let mut base = HubTasks::new(hub).unwrap();
        let caller = ThreadRef { repo: repo.clone(), id: "worker".into() };
        let agent = Role::Agent { thread: caller.clone() };
        let comments = |base: &HubTasks, id| -> Vec<String> {
            base.history(id)
                .into_iter()
                .filter_map(|entry| match entry.change {
                    Changed::Comment { text, .. } => Some(text),
                    _ => None,
                })
                .collect()
        };

        // A purpose through task_create.
        let purpose = "The header overlaps:\n\n![](shots/before.png)\n\nSee `![x](shots/after.png)`.";
        let made =
            call(&mut base, &agent, &caller, "task_create", json!({"title": "Header", "purpose": purpose})).unwrap();
        let id = base.tasks().list(&Filter::default())[0].id;
        assert!(made.starts_with("Made"), "{made}");
        let task = base.tasks().get(id).unwrap().clone();
        assert_eq!(task.files.len(), 1);
        let shot = &task.files[0];
        assert_eq!((shot.name.as_str(), &shot.added_by), ("before.png", &agent.actor()));
        assert_eq!(
            task.purpose,
            format!("The header overlaps:\n\n![before.png](<{}>)\n\nSee `![x](shots/after.png)`.", shot.link())
        );
        assert_eq!(std::fs::read(base.files().path(id, shot)).unwrap(), b"before");

        // A comment with two images between paragraphs, each where it was written.
        let text = "Before:\n\n![before](shots/before.png)\n\nAfter:\n\n![after](<shots/after.png>)\n\nDone, see https://example.com.";
        call(&mut base, &agent, &caller, "task_comment", json!({"id": id.to_string(), "text": text})).unwrap();
        let task = base.tasks().get(id).unwrap().clone();
        assert_eq!(task.files.len(), 3);
        let comment = comments(&base, id).pop().unwrap();
        let expected = format!(
            "Before:\n\n![before](<{}>)\n\nAfter:\n\n![after](<{}>)\n\nDone, see https://example.com.",
            task.files[1].link(),
            task.files[2].link()
        );
        assert_eq!(comment, expected);

        // A new purpose through task_update, linking its own file as task_get gives it.
        let own = base.files().path(id, &task.files[0]);
        let purpose = format!("Now: ![after](shots/after.png) and before: ![b]({})", own.display());
        call(&mut base, &agent, &caller, "task_update", json!({"id": id.to_string(), "purpose": purpose})).unwrap();
        let task = base.tasks().get(id).unwrap().clone();
        assert_eq!(task.files.len(), 4);
        assert_eq!(
            task.purpose,
            format!("Now: ![after](<{}>) and before: ![b](<{}>)", task.files[3].link(), task.files[0].link())
        );

        // A missing file posts nothing, the purpose and comment of the same call included.
        let missing =
            json!({"id": id.to_string(), "purpose": "![a](shots/after.png)", "comment": "![gone](shots/gone.png)"});
        let err = call(&mut base, &agent, &caller, "task_update", missing).unwrap_err();
        assert!(err.contains("shots/gone.png") && err.contains("nothing was changed"), "{err}");
        let err = call(&mut base, &agent, &caller, "task_create", json!({"title": "No", "purpose": "![](nope.png)"}))
            .unwrap_err();
        assert!(err.contains("nope.png"), "{err}");
        assert_eq!(base.tasks().get(id).unwrap(), &task);
        assert_eq!(comments(&base, id).len(), 1);
        assert_eq!(base.tasks().list(&Filter::default()).len(), 1);
        let drafts = base.files().root().join("drafts");
        assert!(!drafts.exists() || std::fs::read_dir(&drafts).unwrap().count() == 0);

        // A comment with a status change, and other changes, is rewritten as one on its own is.
        let update = json!({"id": id.to_string(), "status": "to_do", "title": "Header, again", "comment": "Back: ![](shots/before.png)"});
        call(&mut base, &agent, &caller, "task_update", update).unwrap();
        let task = base.tasks().get(id).unwrap().clone();
        assert_eq!((task.status, task.title.as_str(), task.files.len()), (Status::ToDo, "Header, again", 5));
        assert_eq!(std::fs::read(base.files().path(id, &task.files[4])).unwrap(), b"before");
        let comment = comments(&base, id).pop().unwrap();
        assert_eq!(comment, format!("Back: ![before.png](<{}>)", task.files[4].link()));
        // A new dependency and a comment with the reason.
        let blocker = base
            .apply(&Role::Operator, Op::Create(NewTask { title: "Access".into(), ..NewTask::default() }))
            .unwrap()
            .created
            .unwrap();
        let block =
            json!({"id": id.to_string(), "add_blocked_by": [blocker], "comment": "Needs [the log](shots/after.png)"});
        call(&mut base, &agent, &caller, "task_update", block).unwrap();
        let task = base.tasks().get(id).unwrap().clone();
        assert_eq!(task.files.len(), 6);
        assert_eq!(task.blocked_by, [blocker]);
        assert_eq!(comments(&base, id).pop(), Some(format!("Needs [the log](<{}>)", task.files[5].link())));
        assert!(!drafts.exists() || std::fs::read_dir(&drafts).unwrap().count() == 0);
    }
    #[test]
    fn hosted_ids_in_an_answer_show_as_their_keys_and_other_words_stay() {
        let mut hosted: Task = serde_json::from_value(json!({
            "id": "h1", "title": "Hosted", "created_by": {"type": "operator"}, "created": 1, "updated": 1,
            "remote": {"host": "linear", "connection": "work", "key": "WW-9514"},
        }))
        .unwrap();
        hosted.aliases.push("AH-155".into());
        let tasks = Tasks::new([hosted], 1);
        assert_eq!(
            show_keys(&tasks, "Deleted h1; h2 and ah1, h1x and q1."),
            "Deleted WW-9514; h2 and ah1, h1x and q1."
        );
    }
}
