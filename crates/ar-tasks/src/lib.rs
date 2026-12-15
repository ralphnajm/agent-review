//! Tasks: things to do for the operator, for bots, or for agents in threads,
//! tracked by status across threads (a kanban), with their history.
//!
//! A task is done by working on it in threads: one executing thread drives
//! it, others are attached for context. The per-thread plan (`set_plan`)
//! stays the checklist inside a thread; tasks are the unit across threads.
//!
//! - [`model`]: what a task is, and what a review shows.
//! - [`review`]: a code review, its own entity attached to a ticket or a thread.
//! - [`tasks`]: every change as an [`Op`](tasks::Op), keeping the status rules.
//! - [`permissions`]: who may do what.
//! - [`query`]: finding tasks, the board, what waits on the operator.
//! - [`history`]: what happened to a task.
//! - [`mentions`]: the parties a comment mentions, asking them to respond.
//! - [`people`]: the people tasks are for and watched by.
//! - [`plan`]: a ticket's Plan, a document kept in versions and approved by its assignee.
//! - [`files`]: the files kept with tasks, and how their text embeds them.
//! - [`projects`]: groups of tickets with a lead, a status and dates.
//! - [`project_updates`]: a written update on a project with a health, the latest giving the project's.
//! - [`data`]: the tasks in the data layer, changed by [`TaskAction`]s.
//! - [`review_threads`]: a review's comment threads through its updates.
//! - [`reviews`]: reviewed marks and review drafts in the data layer.
//! - [`legacy`]: the tasks folder from before the data layer, imported once.
//! - [`legacy_reviews`]: reviews as they were kept when they were tasks.
//! - [`hosted`]: what a host's connector pulled, stored as hosted tickets, comments and people.
//! - [`sync`]: keeping tasks and their threads in step.
//! - [`routing`]: the agent a task that names none starts with.
//! - [`routing_history`]: what ran on each task and how the work turned out.
//! - [`widgets`]: cards in agents' messages, bound to the tickets and reviews they name.

pub mod connection;
pub mod data;
pub mod documents;
pub mod files;
pub mod history;
pub mod hosted;
pub mod hosted_keys;
pub mod keys;
pub mod legacy;
pub mod legacy_reviews;
pub mod mentions;
pub mod model;
pub mod participants;
pub mod people;
pub mod permissions;
pub mod plan;
pub mod project_updates;
pub mod projects;
pub mod query;
pub mod remote;
pub mod review;
pub mod review_delivery;
pub mod review_git;
pub mod review_threads;
pub mod reviews;
pub mod routing;
pub mod routing_history;
pub mod sync;
pub mod tasks;
pub mod trash;
pub mod widgets;

#[cfg(test)]
mod data_tests;
#[cfg(test)]
mod plan_document_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod tests;

pub use connection::{Connection, ConnectionAction, LearnPlanning, unmapped_planning};
pub use data::TaskAction;
pub use files::FileStore;
pub use hosted::{HostedAction, Pulled};
pub use model::{
    Actor, AgentSpec, Assignee, OPERATOR, Party, Priority, Ran, Status, Task, TaskFile, TaskId, ThreadRef,
};
pub use permissions::Role;
pub use project_updates::{Health, ProjectUpdate, ProjectUpdateAction, ProjectUpdateId};
pub use projects::{NewProject, Project, ProjectAction, ProjectEdit, ProjectId, ProjectStatus};
pub use query::{ReviewInbox, review_activity};
pub use remote::{Account, Host, Remote, RemoteId};
pub use review::{CodeReview, NewReview, ReviewId, ReviewOn, ReviewRef, ReviewStatus, Reviewer};
pub use tasks::{AgentChange, Applied, Edit, NewHost, NewTask, Op, Refused, Tasks};
