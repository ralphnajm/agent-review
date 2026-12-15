//! Finding tasks: by repo, project, assignee, status, parent, creator and text;
//! the board's tasks; and what waits on the operator.

use std::path::PathBuf;

use ar_agents::AgentKind;

use crate::model::{Actor, Assignee, Party, Status, Task, TaskId, ThreadRef};
use crate::review::CodeReview;
use crate::tasks::Tasks;

/// Every review, in the sections the Reviews screen shows, each newest
/// activity first.
#[derive(Debug, Clone, Default)]
pub struct ReviewInbox<'a> {
    /// Open, the reviewers' turn, and the operator is one of them.
    pub waiting_on_you: Vec<&'a CodeReview>,
    /// Open, and waiting on someone else: its author (changes requested) or other reviewers.
    pub waiting_on_others: Vec<&'a CodeReview>,
    /// Ended: approved, merged, answered with a choice, closed or cancelled.
    pub done: Vec<&'a CodeReview>,
}

impl ReviewInbox<'_> {
    /// Every review, section after section.
    pub fn all(&self) -> impl Iterator<Item = &CodeReview> {
        self.waiting_on_you.iter().chain(&self.waiting_on_others).chain(&self.done).copied()
    }
}

/// When a review last had something happen to it, in Unix seconds.
pub fn review_activity(review: &CodeReview) -> i64 {
    review.request.last_activity().map_or(review.updated, |at| at.max(review.updated))
}

/// How long done and cancelled tasks stay on the board, in seconds.
pub const BOARD_KEEPS_CLOSED: i64 = 14 * 24 * 60 * 60;

/// Which tasks to list; every field that's set must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// `Some(None)` lists the tasks with no repo.
    pub repo: Option<Option<PathBuf>>,
    /// `Some(None)` lists the tasks in no project.
    pub project: Option<Option<crate::projects::ProjectId>>,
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
        // A hosted ticket handed to a bot is the bot's, not the operator's it shows in the host.
        match (self, &task.works_for()) {
            (Self::Unassigned, _) => task.assignee == Assignee::Unassigned,
            (Self::Operator, assignee) => assignee.is_operator(),
            (Self::Bot(want), Assignee::Bot { id }) => want == id,
            (Self::Agent(want), _) => task.agent.as_ref().is_some_and(|agent| agent.kind == *want),
            _ => false,
        }
    }
}

impl Filter {
    pub fn matches(&self, task: &Task) -> bool {
        self.repo.as_ref().is_none_or(|repo| task.repo == *repo)
            && self.project.is_none_or(|project| task.project == project)
            && self.assignee.as_ref().is_none_or(|assignee| assignee.matches(task))
            && self.agent.is_none_or(|kind| task.agent.as_ref().is_some_and(|agent| agent.kind == kind))
            && (self.statuses.is_empty() || self.statuses.contains(&task.status))
            && self.parent.is_none_or(|parent| task.parent == Some(parent))
            && self.created_by.as_ref().is_none_or(|actor| task.created_by == *actor)
            && self.text.as_deref().is_none_or(|text| contains_words(task, text))
    }
}

fn contains_words(task: &Task, text: &str) -> bool {
    // Its id as shown (`AH-42`) and as it was written before keys (`t42`).
    let haystack = format!("{} {} {} {}", task.id, task.id.key(), task.title, task.purpose).to_lowercase();
    text.to_lowercase().split_whitespace().all(|word| haystack.contains(word))
}

impl Tasks {
    /// The tasks that match `filter`: most urgent first, then the most
    /// recently changed.
    pub fn list(&self, filter: &Filter) -> Vec<&Task> {
        let mut tasks: Vec<&Task> = self.all().filter(|task| filter.matches(task)).collect();
        sort(&mut tasks);
        tasks
    }

    /// The tasks the board shows at `now`: open ones, and those closed in
    /// the last two weeks.
    pub fn on_board<'a>(&'a self, filter: &Filter, now: i64) -> Vec<&'a Task> {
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
        let counted: Vec<Status> =
            self.children(id).map(|task| task.status).filter(|status| *status != Status::Cancelled).collect();
        (counted.iter().filter(|status| **status == Status::Done).count(), counted.len())
    }

    /// What waits on the operator: their own open tasks (but for those an
    /// agent is at work on), their finished work in review, and the tickets
    /// with a review requested of them (the reviews themselves are reached
    /// through their ticket), tasks a comment mentioned them in that they
    /// haven't answered (blocked waiting on them, or not), their blocked
    /// tasks no agent works on that were answered, for them to move on, and
    /// tasks whose thread needs them (`thread_needs_user`: failed,
    /// interrupted). A code
    /// review follows its reviewer even when the ticket belongs to someone
    /// else. Watching a task doesn't make it wait on them, nor does a task of
    /// theirs blocked waiting on someone else.
    pub fn waiting_on_operator(&self, thread_needs_user: impl Fn(&ThreadRef) -> bool) -> Vec<&Task> {
        let mut tasks: Vec<&Task> = self
            .all()
            .filter(|task| task.is_open())
            .filter(|task| {
                // Theirs, or nobody's: unassigned work comes back to them too.
                let mine = task.works_for().is_operator() || task.works_for() == Assignee::Unassigned;
                let at_work = task.status == Status::InDevelopment && task.threads.executing.is_some();
                let theirs = task.works_for().is_operator()
                    && !matches!(task.status, Status::Backlog | Status::Planning | Status::InReview | Status::Blocked)
                    && !at_work
                    && (!task.has_agent() || task.idle || task.status == Status::ToDo);
                let to_review = self.awaits_operator_review(task);
                let thread = mine && task.threads.executing.as_ref().is_some_and(&thread_needs_user);
                let asked = task.asked.contains(&Party::operator());
                let answered = mine && !task.answered().is_empty() && task.threads.executing.is_none();
                theirs || to_review || thread || asked || answered
            })
            .collect();
        sort(&mut tasks);
        tasks
    }

    /// What waits for the operator's review: open tickets with a review
    /// requested of them, and their finished work in review with none asked
    /// for (unassigned work comes back to them too).
    pub fn to_review_by_operator(&self) -> Vec<&Task> {
        let mut tasks: Vec<&Task> =
            self.all().filter(|task| task.is_open() && self.awaits_operator_review(task)).collect();
        sort(&mut tasks);
        tasks
    }

    /// Whether `task` waits for the operator's review: a review of it
    /// waits on them (one that waits on its author, changes requested,
    /// waits on nobody here), or it's their work in review and its agent
    /// asked for no review, which would be what's waiting.
    fn awaits_operator_review(&self, task: &Task) -> bool {
        let mine = task.works_for().is_operator() || task.works_for() == Assignee::Unassigned;
        match self.open_review_of(task.id) {
            Some(review) => review.awaits_operator(),
            None => task.status == Status::InReview && mine,
        }
    }

    /// Every review there is to see, by who it waits on, newest activity first.
    pub fn review_inbox(&self) -> ReviewInbox<'_> {
        let mut inbox = ReviewInbox::default();
        for review in self.reviews().filter(|review| review.request.hosted.as_ref().is_none_or(|pr| pr.in_scope)) {
            if review.awaits_operator() {
                inbox.waiting_on_you.push(review);
            } else if review.is_open() {
                inbox.waiting_on_others.push(review);
            } else {
                inbox.done.push(review);
            }
        }
        for section in [&mut inbox.waiting_on_you, &mut inbox.waiting_on_others, &mut inbox.done] {
            section.sort_by_key(|review| std::cmp::Reverse((review_activity(review), review.id)));
        }
        inbox
    }

    /// The reviews on a thread rather than a ticket that wait on the
    /// operator (those on tickets wait through their ticket), newest first.
    pub fn thread_reviews_waiting_on_operator(&self) -> Vec<&CodeReview> {
        let mut reviews: Vec<&CodeReview> =
            self.reviews().filter(|review| review.ticket().is_none() && review.awaits_operator()).collect();
        reviews.reverse();
        reviews
    }
}

pub(crate) fn sort(tasks: &mut [&Task]) {
    tasks.sort_by(|a, b| a.priority.cmp(&b.priority).then(b.updated.cmp(&a.updated)).then(b.id.cmp(&a.id)));
}
