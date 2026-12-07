//! Finding tasks: by project, assignee, status, parent, creator and text;
//! the board's tasks; and what waits on the operator.

use std::path::PathBuf;

use ar_agents::AgentKind;

use crate::model::{Actor, Assignee, Review, Status, Task, TaskId, ThreadRef};
use crate::permissions::Role;
use crate::tasks::Tasks;

/// How long done and cancelled tasks stay on the board, in seconds.
pub const BOARD_KEEPS_CLOSED: i64 = 14 * 24 * 60 * 60;

/// Which tasks to list; every field that's set must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// `Some(None)` lists the tasks with no project.
    pub project: Option<Option<PathBuf>>,
    pub assignee: Option<AssigneeFilter>,
    pub agent: Option<AgentKind>,
    /// Any of these; all statuses when empty.
    pub statuses: Vec<Status>,
    pub parent: Option<TaskId>,
    pub created_by: Option<Actor>,
    /// Words that must all appear in the title or purpose, ignoring case.
    pub text: Option<String>,
}

/// Who the listed tasks are for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssigneeFilter {
    Unassigned,
    Operator,
    Bot(String),
    /// Any model of this agent.
    Agent(AgentKind),
}

impl AssigneeFilter {
    fn matches(&self, task: &Task) -> bool {
        match (self, &task.assignee) {
            (Self::Unassigned, Assignee::Unassigned) | (Self::Operator, Assignee::Operator) => true,
            (Self::Bot(want), Assignee::Bot { id }) => want == id,
            (Self::Agent(want), _) => task.agent.as_ref().is_some_and(|agent| agent.kind == *want),
            _ => false,
        }
    }
}

impl Filter {
    pub fn matches(&self, task: &Task) -> bool {
        self.project.as_ref().is_none_or(|project| task.project == *project)
            && self.assignee.as_ref().is_none_or(|assignee| assignee.matches(task))
            && self.agent.is_none_or(|kind| task.agent.as_ref().is_some_and(|agent| agent.kind == kind))
            && (self.statuses.is_empty() || self.statuses.contains(&task.status))
            && self.parent.is_none_or(|parent| task.parent == Some(parent))
            && self.created_by.as_ref().is_none_or(|actor| task.created_by == *actor)
            && self.text.as_deref().is_none_or(|text| contains_words(task, text))
    }
}

fn contains_words(task: &Task, text: &str) -> bool {
    let haystack = format!("{} {} {}", task.id, task.title, task.purpose).to_lowercase();
    text.to_lowercase().split_whitespace().all(|word| haystack.contains(word))
}

impl Tasks {
    /// The tasks `role` sees that match `filter`: most urgent first, then
    /// the most recently changed.
    pub fn list(&self, role: &Role, filter: &Filter) -> Vec<&Task> {
        let mut tasks: Vec<&Task> = self.all().filter(|task| role.sees(task) && filter.matches(task)).collect();
        sort(&mut tasks);
        tasks
    }

    /// The tasks the board shows at `now`: open ones, and those closed in
    /// the last two weeks.
    pub fn on_board<'a>(&'a self, filter: &'a Filter, now: i64) -> Vec<&'a Task> {
        let mut tasks: Vec<&Task> = self
            .all()
            .filter(|task| task.is_open() || now - task.updated <= BOARD_KEEPS_CLOSED)
            .filter(|task| filter.matches(task))
            .collect();
        sort(&mut tasks);
        tasks
    }

    /// How many of `id`'s subtasks are done, of those not cancelled.
    pub fn progress(&self, id: TaskId) -> (usize, usize) {
        let counted: Vec<Status> = self
            .children(id)
            .filter(|task| !task.is_review())
            .map(|task| task.status)
            .filter(|status| *status != Status::Cancelled)
            .collect();
        (counted.iter().filter(|status| **status == Status::Done).count(), counted.len())
    }

    /// What waits on the operator: their own open tasks (but for those an
    /// agent is at work on), work they review, and the tickets with a review
    /// requested of them (the reviews themselves are reached through their
    /// ticket), tasks blocked by hand that no bot looks after, and tasks
    /// whose thread needs them (`thread_needs_user`: failed, interrupted).
    /// A bot's work never does: neither one assigned to a bot nor one a bot
    /// reviews, whoever made it. What its agent asks goes to the bot.
    pub fn waiting_on_operator(&self, thread_needs_user: impl Fn(&ThreadRef) -> bool) -> Vec<&Task> {
        let mut tasks: Vec<&Task> = self
            .all()
            .filter(|task| task.is_open() && !task.is_review())
            .filter(|task| {
                let bots = matches!(task.assignee, Assignee::Bot { .. }) || matches!(task.review, Review::Bot { .. });
                let at_work = task.status == Status::InDevelopment && task.threads.executing.is_some();
                let theirs = task.assignee == Assignee::Operator
                    && task.status != Status::Backlog
                    && !at_work
                    && !(task.status == Status::InReview && bots)
                    && (task.agent.is_none() || task.idle || matches!(task.status, Status::ToDo | Status::Blocked));
                // A review that waits on its author (changes requested) waits on nobody here.
                let review_requested = !bots
                    && self
                        .children(task.id)
                        .any(|child| child.awaits_reviewer() && child.assignee == Assignee::Operator);
                // Work nobody else reviews comes back to the operator too,
                // unless it waits for a review its agent asked for: that
                // review is what's waiting.
                let to_review = review_requested
                    || task.status == Status::InReview
                        && (task.review == Review::Operator
                            || (task.review == Review::None && !matches!(task.assignee, Assignee::Bot { .. })))
                        && self.open_review_of(task.id).is_none();
                let stuck = task.status == Status::Blocked
                    && task.blocked_reason.is_some()
                    && !matches!(task.assignee, Assignee::Bot { .. });
                let thread = !matches!(task.assignee, Assignee::Bot { .. })
                    && task.threads.executing.as_ref().is_some_and(&thread_needs_user);
                theirs || to_review || stuck || thread
            })
            .collect();
        sort(&mut tasks);
        tasks
    }
}

pub(crate) fn sort(tasks: &mut [&Task]) {
    tasks.sort_by(|a, b| a.priority.cmp(&b.priority).then(b.updated.cmp(&a.updated)).then(b.id.cmp(&a.id)));
}
