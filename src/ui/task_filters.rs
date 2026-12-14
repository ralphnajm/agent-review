//! What tasks can be filtered on, for the filter menu, chips and quick
//! filters (`ui::filter`): each field, a task's values in it, the choices
//! the menu offers, and the Tasks section's default quick filters.
//!
//! Tasks have no labels, so there's no Labels field.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use ar_agents::AgentKind;
use ar_tasks::{Actor, Assignee, Host, Party, Priority, Project, ProjectId, Status, Task, TaskId, Tasks, ThreadRef};

use crate::ui::filter::{
    Choice, Field, FilterSet, Kind, Mark, ON, QuickFilter, Subject, Tone, ViewLayout, count_choices,
};
use crate::ui::icons::IconName;

const fn field(key: &'static str, label: &'static str, icon: IconName, kind: Kind, group: u8) -> Field {
    Field { key, label, icon, kind, group }
}

/// The fields, in the menu's order and groups.
pub const FIELDS: [Field; 18] = [
    field("review", "To review", IconName::Eye, Kind::Toggle, 0),
    field("waiting", "Waiting on me", IconName::Inbox, Kind::Toggle, 0),
    field("involves", "Involving me", IconName::User, Kind::Choices, 0),
    field("status", "Status", IconName::CircleDashed, Kind::Choices, 1),
    field("assignee", "Assignee", IconName::User, Kind::Choices, 1),
    field("agent", "Agent and model", IconName::Sparkles, Kind::Choices, 1),
    field("creator", "Creator", IconName::UserPen, Kind::Choices, 1),
    field("priority", "Priority", IconName::SignalHigh, Kind::Choices, 1),
    field("relations", "Relations", IconName::Network, Kind::Choices, 1),
    field("created", "Created", IconName::CalendarPlus, Kind::Dates, 2),
    field("updated", "Updated", IconName::CalendarClock, Kind::Dates, 2),
    field("finished", "Finished", IconName::CalendarCheck, Kind::Dates, 2),
    field("host", "Host", IconName::CloudCheck, Kind::Choices, 3),
    field("project", "Project", IconName::Boxes, Kind::Choices, 3),
    field("repo", "Repo", IconName::Folder, Kind::Choices, 3),
    field("branch", "Branch or workspace", IconName::GitBranch, Kind::Choices, 3),
    field("thread", "Linked thread", IconName::MessageSquare, Kind::Choices, 3),
    field("content", "Content", IconName::TextQuote, Kind::Text, 3),
];

pub fn status_key(status: Status) -> &'static str {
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

/// The value of the Host field: `local` for a ticket that isn't on one.
pub fn host_key(host: Option<Host>) -> &'static str {
    host.map_or("local", Host::key)
}

fn priority_key(priority: Priority) -> &'static str {
    match priority {
        Priority::Urgent => "urgent",
        Priority::High => "high",
        Priority::Normal => "normal",
        Priority::Low => "low",
    }
}

fn agent_key(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
    }
}

/// A linked thread, as filters see it.
#[derive(Debug, Clone, Default)]
pub struct ThreadFacts {
    pub title: String,
    /// Its branch, or else its workspace folder's name.
    pub place: Option<String>,
}

/// What filtering a task needs beyond the task: the other tasks, what
/// waits on the user and for their review, and the threads tasks are linked to.
pub struct Facts<'a> {
    pub tasks: &'a Tasks,
    pub waiting: HashSet<TaskId>,
    /// Tasks waiting for the user's review (`Tasks::to_review_by_operator`).
    to_review: HashSet<TaskId>,
    pub threads: HashMap<ThreadRef, ThreadFacts>,
    /// Tasks an open task waits on.
    blocking: HashSet<TaskId>,
}

impl<'a> Facts<'a> {
    pub fn new(tasks: &'a Tasks, waiting: HashSet<TaskId>, threads: HashMap<ThreadRef, ThreadFacts>) -> Self {
        let blocking =
            tasks.all().filter(|task| task.is_open()).flat_map(|task| task.blocked_by.iter().copied()).collect();
        let to_review = tasks.to_review_by_operator().iter().map(|task| task.id).collect();
        Self { tasks, waiting, to_review, threads, blocking }
    }

    pub fn item<'b>(&'b self, task: &'b Task) -> TaskItem<'b> {
        TaskItem { task, facts: self }
    }
}

/// A task with its facts, to match against filters.
pub struct TaskItem<'a> {
    pub task: &'a Task,
    facts: &'a Facts<'a>,
}

fn linked(task: &Task) -> impl Iterator<Item = &ThreadRef> {
    task.threads.executing.iter().chain(&task.threads.planner).chain(&task.threads.attached)
}

fn thread_key(thread: &ThreadRef) -> String {
    format!("{}#{}", thread.repo.display(), thread.id)
}

impl Subject for TaskItem<'_> {
    fn values(&self, field: &str) -> Vec<String> {
        let task = self.task;
        let one = |value: &str| vec![value.to_owned()];
        match field {
            "review" if self.facts.to_review.contains(&task.id) => one(ON),
            "waiting" if self.facts.waiting.contains(&task.id) => one(ON),
            "status" => one(status_key(task.status)),
            "involves" => {
                let mut values = Vec::new();
                if task.assignee.is_operator() {
                    values.push("assignee".to_owned());
                }
                if task.watchers.contains(&Party::operator()) {
                    values.push("watching".to_owned());
                }
                if task.created_by == Actor::Operator {
                    values.push("creator".to_owned());
                }
                values
            }
            "assignee" => {
                let mut values = match &task.assignee {
                    Assignee::Unassigned => one("none"),
                    Assignee::Person { .. } if task.assignee.is_operator() => one("me"),
                    Assignee::Person { id } => one(&format!("person:{id}")),
                    Assignee::Bot { id } => vec!["bots".into(), format!("bot:{id}")],
                };
                // Saved filters from before the split still match.
                if task.agent.is_some() {
                    values.push("agents".into());
                }
                values
            }
            "agent" => match &task.agent {
                Some(spec) => {
                    let kind = agent_key(spec.kind);
                    ["any".to_owned(), kind.to_owned()]
                        .into_iter()
                        .chain(spec.model.iter().map(|model| format!("{kind}/{model}")))
                        .collect()
                }
                None => one("none"),
            },
            "creator" => match &task.created_by {
                Actor::Operator => one("me"),
                Actor::Bot { id } => vec!["bots".into(), format!("bot:{id}")],
                Actor::Agent { .. } => one("agents"),
                Actor::App => one("app"),
                Actor::Person { .. } => one("people"),
                Actor::Host { .. } => one("host"),
            },
            "priority" => one(priority_key(task.priority)),
            "host" => one(host_key(task.remote.as_ref().map(|remote| remote.host))),
            "relations" => {
                let tasks = self.facts.tasks;
                let mut values = Vec::new();
                // Waiting on someone, or on other tickets: the Blocked view shows both.
                if task.status == Status::Blocked || !tasks.open_blockers(task.id).is_empty() {
                    values.push("blocked".into());
                }
                if task.is_open() && self.facts.blocking.contains(&task.id) {
                    values.push("blocking".into());
                }
                if tasks.children(task.id).next().is_some() {
                    values.push("parent".into());
                }
                if task.parent.is_some() {
                    values.push("subtask".into());
                }
                values
            }
            "project" => one(&task.project.map_or_else(|| "none".to_owned(), ProjectId::key)),
            "repo" => one(&task.repo.as_ref().map_or_else(|| "none".to_owned(), |path| path.display().to_string())),
            "branch" => linked(task)
                .filter_map(|thread| self.facts.threads.get(thread)?.place.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            "thread" => {
                let threads: Vec<String> = linked(task).map(thread_key).collect();
                if threads.is_empty() {
                    one("none")
                } else {
                    std::iter::once("any".to_owned()).chain(threads).collect()
                }
            }
            _ => Vec::new(),
        }
    }

    fn time(&self, field: &str) -> Option<i64> {
        match field {
            "created" => Some(self.task.created),
            "updated" => Some(self.task.updated),
            // A closed task's last change is when it was closed, give or take a comment.
            "finished" => (!self.task.status.is_open()).then_some(self.task.updated),
            _ => None,
        }
    }

    fn text(&self) -> String {
        format!("{} {} {}", self.task.id, self.task.title, self.task.purpose)
    }
}

/// A status's mark, as the board draws it.
pub fn status_mark(status: Status) -> Mark {
    let (glyph, tone) = match status {
        Status::Backlog => (IconName::CircleDashed, Tone::Muted),
        Status::ToDo => (IconName::Circle, Tone::Muted),
        Status::Planning => (IconName::ListChecks, Tone::Accent),
        Status::InDevelopment => (IconName::CircleDot, Tone::Accent),
        Status::Blocked => (IconName::CircleSlash, Tone::Danger),
        Status::InReview => (IconName::Eye, Tone::Warning),
        Status::Done => (IconName::CircleCheck, Tone::Success),
        Status::Cancelled => (IconName::CircleX, Tone::Muted),
    };
    Mark::Icon(glyph, tone)
}

/// What else the menu's choices name: the bots, the agents and the repos.
pub struct Known<'a> {
    /// Bots, as (id, name).
    pub bots: Vec<(&'a str, &'a str)>,
    pub agents: Vec<AgentKind>,
    pub repos: &'a [PathBuf],
    /// The projects tickets are grouped in.
    pub named_projects: &'a [Project],
}

/// The choices of each field, counted over `items` (the tasks the list could show).
pub fn choices(known: &Known, facts: &Facts, items: &[TaskItem]) -> HashMap<&'static str, Vec<Choice>> {
    let icon = |glyph, tone| Mark::Icon(glyph, tone);
    // The bots known, and those tasks name that are gone since, by their id.
    let mut bots: Vec<(String, String)> =
        known.bots.iter().map(|(id, name)| ((*id).to_owned(), (*name).to_owned())).collect();
    for item in items {
        let assigned = match &item.task.assignee {
            Assignee::Bot { id } => Some(id),
            _ => None,
        };
        let made = match &item.task.created_by {
            Actor::Bot { id } => Some(id),
            _ => None,
        };
        for id in assigned.into_iter().chain(made) {
            if !bots.iter().any(|(known, _)| known == id) {
                bots.push((id.clone(), id.clone()));
            }
        }
    }
    let people = |me: &str| {
        let mut list = vec![
            Choice::new("me", me, icon(IconName::User, Tone::Muted)),
            Choice::new("bots", "Any bot", icon(IconName::Bot, Tone::Muted)),
        ];
        list.extend(bots.iter().map(|(id, name)| Choice {
            nested: true,
            ..Choice::new(format!("bot:{id}"), name.clone(), icon(IconName::Bot, Tone::Muted))
        }));
        list.push(Choice::new("agents", "Any agent", icon(IconName::Sparkles, Tone::Muted)));
        list
    };
    let mut assignee = people("Me");
    assignee.insert(1, Choice::new("none", "Unassigned", icon(IconName::CircleDashed, Tone::Muted)));
    let mut creator = people("Me");
    if let Some(old) = assignee.iter_mut().find(|choice| choice.value == "agents") {
        old.label = "With an agent".into();
    }
    creator.push(Choice::new("app", "Agent Hub", icon(IconName::Sparkles, Tone::Muted)));

    let mut kinds: BTreeSet<AgentKind> = known.agents.iter().copied().collect();
    let mut models: BTreeSet<(AgentKind, String)> = BTreeSet::new();
    for item in items {
        if let Some(spec) = &item.task.agent {
            kinds.insert(spec.kind);
            models.extend(spec.model.iter().map(|model| (spec.kind, model.clone())));
        }
    }
    let agent = [
        Choice::new("any", "Any agent", icon(IconName::Sparkles, Tone::Muted)),
        Choice::new("none", "No agent", icon(IconName::CircleDashed, Tone::Muted)),
    ]
    .into_iter()
    .chain(kinds.iter().flat_map(|&kind| {
        let key = agent_key(kind);
        std::iter::once(Choice::new(key, kind.name(), Mark::Agent(kind))).chain(
            models.iter().filter(move |(of, _)| *of == kind).map(move |(_, model)| Choice {
                nested: true,
                ..Choice::new(format!("{key}/{model}"), model.clone(), Mark::None)
            }),
        )
    }))
    .collect();

    let mut repos: BTreeSet<PathBuf> = known.repos.iter().cloned().collect();
    repos.extend(items.iter().filter_map(|item| item.task.repo.clone()));
    let repo = repos
        .iter()
        .map(|path| {
            let name =
                path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into());
            Choice::new(path.display().to_string(), name, icon(IconName::Folder, Tone::Muted))
        })
        .chain([Choice::new("none", "No repo", icon(IconName::FolderX, Tone::Muted))])
        .collect();

    // A project archived since still shows while a ticket is in it.
    let used: HashSet<ProjectId> = items.iter().filter_map(|item| item.task.project).collect();
    let grouped = known
        .named_projects
        .iter()
        .filter(|project| !project.archived || used.contains(&project.id))
        .map(|project| Choice::new(project.id.key(), project.name.clone(), icon(IconName::Boxes, Tone::Muted)))
        .chain([Choice::new("none", "No project", icon(IconName::CircleDashed, Tone::Muted))])
        .collect();

    let places: BTreeSet<String> = facts.threads.values().filter_map(|thread| thread.place.clone()).collect();
    let branch = places
        .into_iter()
        .map(|place| Choice::new(place.clone(), place, icon(IconName::GitBranch, Tone::Muted)))
        .collect();

    let mut threads: Vec<(&ThreadRef, &ThreadFacts)> = facts.threads.iter().collect();
    threads.sort_by(|a, b| a.1.title.cmp(&b.1.title).then(a.0.cmp(b.0)));
    let thread = [
        Choice::new("any", "Has a thread", icon(IconName::MessageSquare, Tone::Muted)),
        Choice::new("none", "No thread", icon(IconName::MessageSquareDashed, Tone::Muted)),
    ]
    .into_iter()
    .chain(threads.into_iter().map(|(thread, facts)| {
        let title = if facts.title.is_empty() { "New thread".to_owned() } else { facts.title.clone() };
        Choice { nested: true, ..Choice::new(thread_key(thread), title, Mark::None) }
    }))
    .collect();

    let mut all: HashMap<&'static str, Vec<Choice>> = HashMap::from([
        (
            "status",
            Status::ALL
                .iter()
                .map(|status| Choice::new(status_key(*status), status.label(), status_mark(*status)))
                .collect(),
        ),
        (
            "involves",
            vec![
                Choice::new("assignee", "Assigned to me", icon(IconName::User, Tone::Muted)),
                Choice::new("watching", "Watching", icon(IconName::Eye, Tone::Muted)),
                Choice::new("creator", "Created by me", icon(IconName::UserPen, Tone::Muted)),
            ],
        ),
        ("assignee", assignee),
        ("agent", agent),
        ("creator", creator),
        (
            "priority",
            [
                (Priority::Urgent, "Urgent", icon(IconName::TriangleAlert, Tone::Danger)),
                (Priority::High, "High", icon(IconName::SignalHigh, Tone::Warning)),
                (Priority::Normal, "Normal", icon(IconName::SignalMedium, Tone::Muted)),
                (Priority::Low, "Low", icon(IconName::SignalLow, Tone::Muted)),
            ]
            .into_iter()
            .map(|(priority, label, mark)| Choice::new(priority_key(priority), label, mark))
            .collect(),
        ),
        (
            "relations",
            vec![
                Choice::new("blocked", "Blocked", icon(IconName::OctagonPause, Tone::Danger)),
                Choice::new("blocking", "Blocking", icon(IconName::TriangleAlert, Tone::Warning)),
                Choice::new("parent", "Has subtasks", icon(IconName::ListTree, Tone::Muted)),
                Choice::new("subtask", "Subtask", icon(IconName::CornerDownRight, Tone::Muted)),
            ],
        ),
        (
            "host",
            vec![
                Choice::new(host_key(None), "Local", icon(IconName::HardDrive, Tone::Muted)),
                Choice::new(host_key(Some(Host::Linear)), Host::Linear.label(), Mark::Host(Host::Linear)),
            ],
        ),
        ("project", grouped),
        ("repo", repo),
        ("branch", branch),
        ("thread", thread),
    ]);
    for (field, list) in &mut all {
        count_choices(field, list, items);
    }
    all
}

/// The Tasks section's own views, in the order the tabs show them. A view keeps its own filters
/// and layout; those saved from filters follow them (`ui::filter::quick`).
pub fn default_views() -> Vec<QuickFilter> {
    let view =
        |id: &str, name: &str, filters, layout| QuickFilter { id: id.into(), name: name.into(), filters, layout };
    let toggle = |field: &str, value: &str| {
        let mut filters = FilterSet::default();
        filters.toggle(field, value);
        filters
    };
    // The open tickets the operator is assigned or watching.
    let mut kanban = toggle("involves", "assignee");
    kanban.toggle("involves", "watching");
    kanban.toggle("status", status_key(Status::Done));
    kanban.negate("status");
    vec![
        view(KANBAN, "Kanban", kanban, ViewLayout::Board),
        view("review", "To review", toggle("review", ON), ViewLayout::List),
        view("waiting", "Waiting on me", toggle("waiting", ON), ViewLayout::List),
        view("backlog", "Backlog", toggle("status", status_key(Status::Backlog)), ViewLayout::List),
        view("all", "All tickets", FilterSet::default(), ViewLayout::List),
    ]
}

/// The view the board opens on.
pub const KANBAN: &str = "kanban";

/// The views before any are saved: the board opens on Kanban.
pub fn first_quick_filters() -> ar_store::ui_state::QuickFilters {
    ar_store::ui_state::QuickFilters { items: Vec::new(), active: Some(KANBAN.to_owned()) }
}

pub fn asks_for_blocked(set: &FilterSet) -> bool {
    asks_for(set, "relations", "blocked")
}

/// Whether `set` asks for cancelled tasks or looks for open blockers across all statuses.
pub fn shows_cancelled(set: &FilterSet) -> bool {
    asks_for(set, "status", "cancelled") || asks_for_blocked(set)
}

fn asks_for(set: &FilterSet, field: &str, value: &str) -> bool {
    set.clauses.iter().any(|clause| clause.field == field && !clause.negate && clause.values.iter().any(|v| v == value))
}

/// A name for pinned filters: their chips' words, shortened.
pub fn pin_name(set: &FilterSet, choices: &HashMap<&'static str, Vec<Choice>>) -> String {
    let parts: Vec<String> = set
        .clauses
        .iter()
        .filter_map(|clause| {
            let field = FIELDS.iter().find(|field| field.key == clause.field)?;
            if field.kind == Kind::Toggle {
                return Some(field.label.to_owned());
            }
            let shown = choices.get(field.key).map_or(&[][..], Vec::as_slice);
            Some(crate::ui::filter::chips::values_text(field, clause, shown))
        })
        .collect();
    let name = parts.join(", ");
    if name.chars().count() > 40 { format!("{}…", name.chars().take(39).collect::<String>()) } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::filter::{Clock, matches};
    use ar_tasks::{NewTask, Op, Role};

    fn tasks() -> Tasks {
        let mut tasks = Tasks::new(Vec::new(), 1);
        let mut create = |new: NewTask| tasks.apply(&Role::Operator, Op::Create(new), 100).unwrap().created.unwrap();
        let repo = Some(PathBuf::from("/work/demo"));
        let mine = create(NewTask {
            title: "Write the export".into(),
            repo: repo.clone(),
            assignee: Assignee::operator(),
            ready: true,
            ..NewTask::default()
        });
        create(NewTask {
            title: "Review the sync".into(),
            assignee: Assignee::Bot { id: "worker-owner".into() },
            agent: Some(ar_tasks::AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None }),
            priority: Priority::Urgent,
            parent: Some(mine),
            ..NewTask::default()
        });
        create(NewTask {
            title: "Nightly report".into(),
            repo,
            assignee: Assignee::Bot { id: "nightly".into() },
            ..NewTask::default()
        });
        tasks
    }

    fn found(tasks: &Tasks, facts: &Facts, set: &FilterSet) -> Vec<u64> {
        let clock = Clock { now: 200, zone: jiff::tz::TimeZone::UTC };
        tasks.all().filter(|task| matches(set, &FIELDS, &facts.item(task), &clock)).map(|task| task.id.0).collect()
    }

    fn set(pairs: &[(&str, &str)]) -> FilterSet {
        let mut set = FilterSet::default();
        for (field, value) in pairs {
            set.toggle(field, value);
        }
        set
    }

    #[test]
    fn tasks_filter_by_host() {
        let mut tasks = tasks();
        let hosted: Vec<TaskId> = tasks.all().map(|task| task.id).take(1).collect();
        assert_eq!(hosted.len(), 1);
        let facts = Facts::new(&tasks, HashSet::new(), HashMap::new());
        assert_eq!(found(&tasks, &facts, &set(&[("host", "local")])), [1, 2, 3]);
        assert_eq!(found(&tasks, &facts, &set(&[("host", "linear")])), Vec::<u64>::new());
        let mut remote = ar_tasks::Remote::new(Host::Linear, "work");
        remote.key = Some("WW-1".into());
        tasks = Tasks::new(
            tasks.all().cloned().map(|mut task| {
                if task.id == hosted[0] {
                    task.remote = Some(remote.clone());
                }
                task
            }),
            4,
        );
        let facts = Facts::new(&tasks, HashSet::new(), HashMap::new());
        assert_eq!(found(&tasks, &facts, &set(&[("host", "linear")])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("host", "local")])), [2, 3]);
    }

    #[test]
    fn tasks_match_on_people_agents_and_relations() {
        let tasks = tasks();
        let facts = Facts::new(&tasks, HashSet::from([TaskId(1)]), HashMap::new());
        assert_eq!(found(&tasks, &facts, &set(&[("assignee", "me")])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("assignee", "bots")])), [2, 3]);
        assert_eq!(found(&tasks, &facts, &set(&[("assignee", "bot:nightly"), ("assignee", "me")])), [1, 3]);
        assert_eq!(found(&tasks, &facts, &set(&[("assignee", "bot:worker-owner"), ("agent", "any")])), [2]);
        assert_eq!(found(&tasks, &facts, &set(&[("agent", "claude/opus")])), [2]);
        assert_eq!(found(&tasks, &facts, &set(&[("agent", "claude")])), [2]);
        assert_eq!(found(&tasks, &facts, &set(&[("priority", "urgent")])), [2]);
        assert_eq!(found(&tasks, &facts, &set(&[("relations", "parent")])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("relations", "subtask")])), [2]);
        assert_eq!(found(&tasks, &facts, &set(&[("waiting", ON)])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("repo", "none")])), [2]);
        assert_eq!(found(&tasks, &facts, &set(&[("repo", "/work/demo"), ("creator", "me")])), [1, 3]);
        assert_eq!(found(&tasks, &facts, &set(&[("content", "export")])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("thread", "none")])), [1, 2, 3]);
        let mut not_mine = set(&[("assignee", "me")]);
        not_mine.negate("assignee");
        assert_eq!(found(&tasks, &facts, &not_mine), [2, 3]);
    }

    #[test]
    fn blocked_and_blocking_follow_open_blockers() {
        let mut tasks = Tasks::default();
        for title in ["Open blocker", "Done blocker", "Cancelled blocker"] {
            let new = NewTask { title: title.into(), ..NewTask::default() };
            tasks.apply(&Role::Operator, Op::Create(new), 100).unwrap();
        }
        let new = NewTask {
            title: "Ship it".into(),
            blocked_by: vec![TaskId(1), TaskId(2), TaskId(3)],
            ready: true,
            ..NewTask::default()
        };
        tasks.apply(&Role::Operator, Op::Create(new), 150).unwrap();
        let set_status = |tasks: &mut Tasks, id, status| {
            tasks.apply(&Role::Operator, Op::SetStatus { id: TaskId(id), status, comment: None }, 151).unwrap();
        };
        set_status(&mut tasks, 2, Status::Done);
        set_status(&mut tasks, 3, Status::Cancelled);
        set_status(&mut tasks, 4, Status::Cancelled);
        let blocked = set(&[("relations", "blocked")]);
        let facts = Facts::new(&tasks, HashSet::new(), HashMap::new());
        assert_eq!(found(&tasks, &facts, &blocked), [4]);
        assert!(shows_cancelled(&blocked));
        assert_eq!(tasks.open_blockers(TaskId(4)), [TaskId(1)]);
        set_status(&mut tasks, 4, Status::Backlog);
        let facts = Facts::new(&tasks, HashSet::new(), HashMap::new());
        assert_eq!(found(&tasks, &facts, &blocked), [4]);
        assert_eq!(found(&tasks, &facts, &set(&[("relations", "blocking")])), [1]);
        set_status(&mut tasks, 1, Status::Done);
        let facts = Facts::new(&tasks, HashSet::new(), HashMap::new());
        assert_eq!(found(&tasks, &facts, &blocked), Vec::<u64>::new());
    }

    #[test]
    fn linked_threads_give_branches() {
        let mut tasks = tasks();
        let thread = ThreadRef { repo: "/work/demo".into(), id: "t-1".into() };
        tasks
            .apply(&Role::Operator, Op::Attach { id: TaskId(1), thread: thread.clone(), executing: false }, 150)
            .unwrap();
        let threads = HashMap::from([(
            thread.clone(),
            ThreadFacts { title: "Export".into(), place: Some("feature/export".into()) },
        )]);
        let facts = Facts::new(&tasks, HashSet::new(), threads);
        assert_eq!(found(&tasks, &facts, &set(&[("branch", "feature/export")])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("thread", "any")])), [1]);
        assert_eq!(found(&tasks, &facts, &set(&[("thread", &thread_key(&thread))])), [1]);
        let items: Vec<_> = tasks.all().map(|task| facts.item(task)).collect();
        let known = Known { bots: vec![], agents: vec![AgentKind::Codex], repos: &[], named_projects: &[] };
        let choices = choices(&known, &facts, &items);
        let count =
            |field: &str, value: &str| choices[field].iter().find(|choice| choice.value == value).unwrap().count;
        assert_eq!(
            (count("assignee", "bot:nightly"), count("assignee", "bots"), count("branch", "feature/export")),
            (1, 2, 1)
        );
        assert!(choices["agent"].iter().any(|choice| choice.value == "claude/opus" && choice.nested));
        // A bot no longer configured still shows, by its id.
        assert!(choices["assignee"].iter().any(|choice| choice.value == "bot:nightly" && choice.label == "nightly"));
        assert!(choices["agent"].iter().any(|choice| choice.value == "codex"));
        assert_eq!(pin_name(&set(&[("assignee", "me"), ("waiting", ON)]), &choices), "Me, Waiting on me");
    }

    fn view(id: &str) -> FilterSet {
        default_views().into_iter().find(|quick| quick.id == id).unwrap().filters
    }

    #[test]
    fn kanban_is_what_i_am_assigned_or_watching_and_still_open() {
        let mut tasks = tasks();
        let mut create = |title: &str, assignee: Assignee, status: Status, watchers: Vec<Party>| {
            let new = NewTask { title: title.into(), assignee, watchers, ready: true, ..NewTask::default() };
            let id = tasks.apply(&Role::Operator, Op::Create(new), 100).unwrap().created.unwrap();
            tasks.apply(&Role::Operator, Op::SetStatus { id, status, comment: None }, 101).unwrap();
        };
        let bot = || Assignee::Bot { id: "nightly".into() };
        create("Shipped", Assignee::operator(), Status::Done, vec![]); // 4
        create("Dropped", Assignee::operator(), Status::Cancelled, vec![]); // 5
        create("Check my fix", Assignee::operator(), Status::InReview, vec![]); // 6
        create("The bot's, which I follow", bot(), Status::InDevelopment, vec![Party::operator()]); // 7
        create("The bot's, done, which I followed", bot(), Status::Done, vec![Party::operator()]); // 8
        create("Nobody's backlog", Assignee::Unassigned, Status::Backlog, vec![]); // 9
        // Tickets the operator makes are ones they watch; these they don't.
        for id in [2, 3, 9] {
            tasks
                .apply(&Role::Operator, Op::SetWatcher { id: TaskId(id), party: Party::operator(), watch: false }, 102)
                .unwrap();
        }
        let facts = Facts::new(&tasks, HashSet::new(), HashMap::new());
        // Not done; cancelled ones the board leaves out unless asked for.
        assert_eq!(found(&tasks, &facts, &view(KANBAN)), [1, 5, 6, 7]);
        assert!(!shows_cancelled(&view(KANBAN)));
        assert_eq!(found(&tasks, &facts, &view("backlog")), [2, 3, 9]);
        assert_eq!(found(&tasks, &facts, &view("all")).len(), 9);
        let facts = Facts::new(&tasks, HashSet::from([TaskId(2)]), HashMap::new());
        assert_eq!(found(&tasks, &facts, &view("waiting")), [2]);
    }

    #[test]
    fn views_are_the_apps_five_with_their_layouts() {
        let views = default_views();
        let named: Vec<(&str, ViewLayout)> = views.iter().map(|view| (view.id.as_str(), view.layout)).collect();
        assert_eq!(
            named,
            [
                ("kanban", ViewLayout::Board),
                ("review", ViewLayout::List),
                ("waiting", ViewLayout::List),
                ("backlog", ViewLayout::List),
                ("all", ViewLayout::List),
            ]
        );
        assert_eq!(first_quick_filters().active.as_deref(), Some("kanban"));
        assert!(!shows_cancelled(&set(&[("status", "done")])));
        assert!(shows_cancelled(&set(&[("status", "cancelled")])));
    }
}
