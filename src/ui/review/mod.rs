//! Review requests at work: an agent's `request_review` call opens the
//! review of the ticket its thread works on (or of one made for it), or
//! updates the one already open, pinned to the commit its branch is at; its
//! thread waits for the answer, which goes to the agent as its next
//! message. Approving work on a branch of its own has the agent squash-merge
//! it and report the commit; work found on its base branch closes its
//! review by itself. The review is read and answered on its own screen
//! ([`screen`]), reached from its ticket.

mod screen;

use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext as _, Context, Entity, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::{ActiveTheme as _, h_flex};

pub use screen::{ReviewScreen, ScreenEvent};

use super::workspace::WorkspaceView;
use crate::reviews::ReviewEvent;
use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::files::WorkspaceInfo;
use ar_repo::git::{Commit, Repo};
use ar_repo::pinned::{self, PinError, Pinned};
use ar_tasks::model::{ReviewCommit, ReviewFile, ReviewItem, ReviewSnapshot, ReviewState, TaskKind};
use ar_tasks::review_threads::Texts;
use ar_tasks::{Actor, Assignee, NewTask, Op, Role, Task, TaskId, ThreadRef};

/// How often open reviews are checked for work that reached its base branch.
const MERGE_CHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// What a pinned branch shows, as a review keeps it.
fn snapshot(pinned: Pinned) -> ReviewSnapshot {
    ReviewSnapshot {
        base: pinned.base,
        head: pinned.head,
        branch: pinned.branch,
        base_branch: pinned.base_branch,
        files: pinned.files.into_iter().map(|(path, blob)| ReviewFile { path, blob }).collect(),
        commits: pinned
            .commits
            .into_iter()
            .map(|commit| ReviewCommit { id: commit.id, subject: commit.subject, time: commit.time })
            .collect(),
        at: crate::clock::now(),
    }
}

fn verified_merge(repo: &Repo, commit: &str, base: Option<&str>) -> Result<Commit, String> {
    let found = repo.resolve(commit).and_then(|id| repo.commit(&id));
    let found = found.map_err(|_| format!("There's no commit {commit} here: give the merged commit's id"))?;
    if repo.resolve(&format!("{}^2", found.id)).is_ok() {
        return Err(format!(
            "{} is a merge commit. Merge the work as one commit with `git merge --squash`, then commit.",
            found.short_id()
        ));
    }
    if let Some(base) = base
        && ![base.to_owned(), format!("refs/remotes/origin/{base}")].iter().any(|tip| repo.is_ancestor(&found.id, tip))
    {
        return Err(format!("{} isn't on {base}: merge the work there first", found.short_id()));
    }
    Ok(found)
}

impl WorkspaceView {
    /// The tasks changed: the reviews follow, and the threads that wait for one.
    pub(crate) fn tasks_changed(&mut self, cx: &mut Context<Self>) {
        let reviews = self.reviews.clone();
        reviews.update(cx, |reviews, cx| reviews.sync(self.tasks.tasks(), cx));
        for runner in self.runners.values().cloned().collect::<Vec<_>>() {
            let awaiting = self.awaits_review(&runner, cx);
            runner.update(cx, |runner, cx| runner.set_awaiting_review(awaiting, cx));
        }
        if let Some(screen) = self.review_screen.clone() {
            let names = self.review_names(screen.read(cx).id);
            screen.update(cx, |screen, cx| screen.set_names(names, cx));
        }
    }

    /// Who said and did things on review `id`, in words.
    fn review_names(&self, id: TaskId) -> Vec<(Actor, String)> {
        let Some(request) = self.tasks.tasks().review(id).and_then(Task::review_request) else { return Vec::new() };
        let said = request.threads.iter().flat_map(|thread| &thread.comments).map(|comment| &comment.by);
        let mut names: Vec<(Actor, String)> = Vec::new();
        for actor in request.timeline.iter().map(|event| &event.by).chain(said) {
            if !names.iter().any(|(named, _)| named == actor) {
                names.push((actor.clone(), self.actor_name(actor)));
            }
        }
        names
    }

    /// Whether `runner`'s agent asked for a review that waits on its reviewer.
    pub(crate) fn awaits_review(&self, runner: &Entity<ThreadRunner>, cx: &App) -> bool {
        let runner = runner.read(cx);
        let thread = ThreadRef { project: runner.cwd().to_path_buf(), id: runner.id().to_owned() };
        let tasks = self.tasks.tasks();
        tasks.all().any(|task| task.awaits_reviewer() && tasks.requester(task.id).as_ref() == Some(&thread))
    }

    /// The agent of `caller` asks for a review of the work committed on its
    /// branch: its ticket's review is opened, or updated when it has one
    /// open, pinned to the branch's head. What the tool answers.
    pub(crate) fn request_review(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        mut new: NewTask,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let folder = self.thread_folder(caller, cx);
        // A review from a thread that executes a task is on that task; the
        // tasks make a ticket for one from a plain chat.
        let executed = self.tasks.tasks().executed_by(caller).map(|task| task.id);
        if new.parent.is_none() && !matches!(role, Role::Agent { .. }) {
            new.parent = executed;
        }
        // A review shows committed work, pinned; outside a repository it has only its items.
        let info = WorkspaceInfo::of(&folder);
        let pinned = match pinned::pin(&info) {
            Ok(pinned) => Some(pinned),
            Err(PinError::NoCommits) => None,
            Err(err) => return Err(err.to_string()),
        };
        // The files with threads on their lines, as they are now, to tell which are outdated.
        let mut texts = Texts::new();
        if let (Some(pinned), Some(root)) = (&pinned, &info.root) {
            let tasks = self.tasks.tasks();
            let threads = new.parent.or(executed).map_or_default(|ticket| tasks.reviews_of(ticket));
            let threads = threads.iter().filter_map(|review| review.review_request()).flat_map(|r| &r.threads);
            for path in
                threads.filter(|thread| thread.line.is_some() && !thread.old_side).filter_map(|t| t.path.as_ref())
            {
                if !texts.contains_key(path)
                    && let Some(text) = pinned::text(root, &pinned.head, path)
                {
                    texts.insert(path.clone(), text);
                }
            }
        }
        let head = pinned.as_ref().map(|pinned| pinned.head.clone());
        if let TaskKind::Review(request) = &mut new.kind {
            for item in &mut request.items {
                if let ReviewItem::File { path, .. } = item {
                    *path = relative(&folder, path);
                    ar_repo::files::resolve(&folder, path).map_err(|err| format!("{err:#}"))?;
                }
            }
            request.snapshot = pinned.map(snapshot);
        }
        let applied =
            self.apply_task(role, Op::RequestReview { review: new, texts }, cx).map_err(|err| err.to_string())?;
        let id = applied.review.ok_or("The review wasn't made")?;
        // The pinned head outlives its branch: a rebase, a reset or `git gc` leaves the review what it shows.
        if let (Some(head), Some(root)) = (&head, &info.root)
            && let Err(err) = pinned::keep(root, &pinned::head_ref(&id.to_string()), head)
        {
            tracing::warn!("Couldn't keep the head of review {id}: {err:#}");
        }
        let ticket = self.tasks.tasks().get(id).and_then(|review| review.parent);
        let on = ticket.map_or_default(|ticket| format!(" on {ticket}"));
        let wait = "End your turn now: the answer comes as your next message.";
        if applied.created.is_none() {
            let at = head.map_or_default(|head| format!(" It shows your work as of {}.", &head[..head.len().min(7)]));
            return Ok(format!("Review {id}{on} is updated and waits for its reviewer again.{at} {wait}"));
        }
        let attach = Op::Attach { id, thread: caller.clone(), executing: false };
        if let Err(err) = self.apply_task(&Role::App, attach, cx) {
            tracing::warn!("Couldn't attach thread {} to review {id}: {err}", caller.id);
        }
        // A ticket made for the review: the thread now works on it.
        if let Some(ticket) = ticket.filter(|_| executed.is_none())
            && self.tasks.tasks().get(ticket).is_some_and(|ticket| ticket.threads.executing.is_none())
        {
            let attach = Op::Attach { id: ticket, thread: caller.clone(), executing: true };
            if let Err(err) = self.apply_task(&Role::App, attach, cx) {
                tracing::warn!("Couldn't attach thread {} to ticket {ticket}: {err}", caller.id);
            }
        }
        let reviewer = match self.tasks.tasks().get(id).map(|review| &review.assignee) {
            Some(Assignee::Bot { id }) => format!("the bot {id}"),
            _ => "the operator".to_owned(),
        };
        Ok(format!("Review {id} is open for {reviewer}{on}. {wait}"))
    }

    /// The agent of `caller` says the work of `review` is on its base branch
    /// as `commit`: looked up in the repository (it's there, on the base
    /// branch, and one commit rather than a merge), the review is over and
    /// its ticket done. What the tool answers.
    pub(crate) fn report_merge(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        review: TaskId,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let (task, request) = ar_tools::tasks::review_named(self.tasks.tasks(), role, review)?;
        let (id, ticket) = (task.id, task.parent);
        let folder = self.thread_folder(caller, cx);
        let repo = Repo::discover(&folder).map_err(|err| format!("{err:#}"))?;
        let base = request.snapshot.as_ref().and_then(|snapshot| snapshot.base_branch.as_deref());
        let found = verified_merge(&repo, commit, base)?;
        let merged = Op::ReviewMerged { id, commit: found.id.clone(), subject: found.subject.clone() };
        self.apply_task(role, merged, cx).map_err(|err| err.to_string())?;
        let done = ticket.map_or_default(|ticket| format!(" {ticket} is done."));
        Ok(format!("Review {id} is merged as {}: {}.{done}", found.short_id(), found.subject))
    }

    /// The ticket's own thread reports the squash commit, as requested by Merge.
    pub(crate) fn report_work_merge(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        id: TaskId,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if !self
            .tasks
            .tasks()
            .get(id)
            .is_some_and(|task| role.sees(task) && task.threads.executing.as_ref() == Some(caller))
        {
            return Err(format!("This conversation doesn't work on {id}"));
        }
        let folder = self.thread_folder(caller, cx);
        let info = WorkspaceInfo::of(&folder);
        let base = info
            .base_branch
            .as_deref()
            .filter(|base| info.worktree_of.is_some() && info.branch.as_deref().is_some_and(|branch| branch != *base))
            .ok_or("This conversation doesn't have a worktree branch to merge")?;
        let repo = Repo::discover(&folder).map_err(|err| format!("{err:#}"))?;
        let found = verified_merge(&repo, commit, Some(base))?;
        let short = repo.abbreviate(&found.id).map_err(|err| format!("{err:#}"))?;
        if !repo.head().is_some_and(|head| repo.matches_squash(&found.id, &head)) {
            return Err(format!("{short} doesn't squash-merge the worktree branch into {base}"));
        }
        let outcome = format!("Merged into {base} as {short}");
        self.apply_task(&Role::App, Op::WorkMerged { id, outcome: outcome.clone() }, cx)
            .map_err(|err| err.to_string())?;
        Ok(outcome)
    }

    /// Pins what the reviews from before reviews were pinned showed (found
    /// in their repositories from the versions they recorded), then closes
    /// the reviews whose work is on its base branch. In the background, as
    /// the app starts and every minute after.
    pub(crate) fn follow_review_branches(&mut self, cx: &mut Context<Self>) {
        self.recover_reviews(cx);
        cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, Self::close_merged_reviews).is_err() {
                    break;
                }
                cx.background_executor().timer(MERGE_CHECK).await;
            }
        })
        .detach();
    }

    fn recover_reviews(&mut self, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        let unpinned: Vec<_> = tasks
            .all()
            .filter_map(|task| {
                let request = task.review_request().filter(|request| request.snapshot.is_none())?;
                let blobs: Vec<(String, String)> = request
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ReviewItem::File { path, version: Some(version), .. } => Some((path.clone(), version.clone())),
                        _ => None,
                    })
                    .collect();
                let folder = match tasks.requester(task.id) {
                    Some(thread) => self.thread_folder(&thread, cx),
                    None => task.project.clone()?,
                };
                (!blobs.is_empty()).then_some((task.id, folder, blobs, task.created))
            })
            .collect();
        if unpinned.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    let mut found = Vec::new();
                    for (id, folder, blobs, asked) in unpinned {
                        let info = WorkspaceInfo::of(&folder);
                        match pinned::recover(&info, &blobs, asked, &format!("Review {id}")) {
                            Ok(Some(pinned)) => {
                                if let Some(root) = &info.root
                                    && let Err(err) =
                                        pinned::keep(root, &pinned::head_ref(&id.to_string()), &pinned.head)
                                {
                                    tracing::warn!("Couldn't keep the head of review {id}: {err:#}");
                                }
                                found.push((id, pinned));
                            }
                            Ok(None) => tracing::info!("What review {id} showed isn't in its repository anymore"),
                            Err(err) => tracing::warn!("Couldn't recover what review {id} showed: {err:#}"),
                        }
                    }
                    found
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                for (id, pinned) in found {
                    tracing::info!("Pinned review {id} to {} against {}", pinned.head, pinned.base);
                    if let Err(err) = this.apply_task(&Role::App, Op::PinReview { id, snapshot: snapshot(pinned) }, cx)
                    {
                        tracing::warn!("Couldn't pin review {id}: {err}");
                    }
                }
                this.close_merged_reviews(cx);
            });
        })
        .detach();
    }

    /// Closes the reviews whose pinned work reached its base branch: the
    /// review follows the branch, whoever merged it.
    fn close_merged_reviews(&mut self, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        let waiting: Vec<_> = tasks
            .all()
            .filter_map(|task| {
                let request = task.review_request().filter(|request| request.merged.is_none())?;
                let open = task.review_state().is_some_and(|state| state.is_open());
                let (_, base_branch) = request.merges().filter(|_| open || request.awaits_merge())?;
                let snapshot = request.snapshot.as_ref()?;
                let root = task.project.clone()?;
                Some((task.id, root, snapshot.base.clone(), snapshot.head.clone(), base_branch.to_owned()))
            })
            .collect();
        if waiting.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let landed = cx
                .background_spawn(async move {
                    let landed = waiting.into_iter().filter_map(|(id, root, base, head, base_branch)| {
                        Some((id, pinned::landed(&root, &base, &head, &base_branch)?))
                    });
                    landed.collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                for (id, commit) in landed {
                    tracing::info!("The work of review {id} is on its base branch as {}", commit.id);
                    let merged = Op::ReviewMerged { id, commit: commit.id, subject: commit.subject };
                    if let Err(err) = this.apply_task(&Role::App, merged, cx) {
                        tracing::warn!("Couldn't close the merged review {id}: {err}");
                    }
                }
            });
        })
        .detach();
    }

    /// The folder `thread` works in: its worktree, or its project's.
    pub(super) fn thread_folder(&self, thread: &ThreadRef, cx: &App) -> PathBuf {
        if let Some(runner) = self.runners.get(&thread.id) {
            return runner.read(cx).folder().read(cx).path().to_path_buf();
        }
        self.workspace
            .thread(&thread.project, &thread.id)
            .and_then(|meta| meta.workspace.clone())
            .filter(|folder| folder.is_dir())
            .unwrap_or_else(|| thread.project.clone())
    }

    /// The operator answered a review, or said something in one of its threads.
    pub(crate) fn answer_review(&mut self, event: &ReviewEvent, cx: &mut Context<Self>) {
        match event {
            ReviewEvent::Answer { id, answer } => match self.tasks.answer(*id, answer.clone()) {
                Ok(applied) => self.applied_task(&applied, cx),
                Err(err) => tracing::error!("Couldn't answer review {id}: {err}"),
            },
            ReviewEvent::Comment { id, thread, text, resolve } => {
                let (thread, text, resolve) = (Some(*thread), text.clone(), *resolve);
                let comment = Op::ReviewComment { id: *id, thread, text, resolve, path: None, line: None };
                if let Err(err) = self.apply_task(&Role::Operator, comment, cx) {
                    tracing::error!("Couldn't comment on review {id}: {err}");
                }
            }
        }
    }

    /// Opens review `id` on its own screen, in the main area, over what's
    /// shown; Back returns to it.
    pub(crate) fn open_review(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        // By its own id, or that of a follow-up that's part of it now.
        let Some(review) = tasks.review(id) else { return };
        let (id, ticket) = (review.id, review.parent);
        let thread = tasks.requester(id);
        let project = review.project.clone();
        let title = thread
            .as_ref()
            .and_then(|thread| self.workspace.thread(&thread.project, &thread.id))
            .map(|meta| meta.title.clone());
        let folder = match (&thread, project) {
            (Some(thread), _) => self.thread_folder(thread, cx),
            (None, Some(project)) => project,
            (None, None) => return,
        };
        let folder = self.folder(&folder, cx);
        let thread = thread.map(|thread| (thread, title.unwrap_or_else(|| "The thread".to_owned())));
        let reviews = self.reviews.clone();
        let names = self.review_names(id);
        let screen = cx.new(|cx| {
            let mut screen = ReviewScreen::new(id, ticket, thread, reviews, &folder, window, cx);
            screen.set_names(names, cx);
            screen
        });
        self.review_events =
            Some(cx.subscribe_in(&screen, window, |this, _, event: &ScreenEvent, window, cx| match event {
                ScreenEvent::Close => this.close_review(window, cx),
                ScreenEvent::OpenThread(thread) => {
                    this.close_review(window, cx);
                    this.show_rail(super::board::Rail::Conversations, cx);
                    this.open_thread(&thread.project, &thread.id, window, cx);
                }
                ScreenEvent::OpenTask(task) => {
                    this.close_review(window, cx);
                    this.select_task(*task, window, cx);
                }
            }));
        screen.update(cx, |screen, cx| screen.focus(window, cx));
        self.review_screen = Some(screen);
        cx.notify();
    }

    /// Closes the review screen, back to what it covered.
    pub(crate) fn close_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.review_screen.take().is_some() {
            self.review_events = None;
            if self.rail() == super::board::Rail::Tasks && self.task_page_open().is_some() {
                self.focus_board(window, cx);
            }
            cx.notify();
        }
    }

    /// The open review that waits on task `id`, if any: its own, or its subtask's.
    pub(crate) fn open_review_of(&self, id: TaskId) -> Option<TaskId> {
        let tasks = self.tasks.tasks();
        match tasks.get(id) {
            Some(task) if task.is_review() => task.is_open().then_some(id),
            None => tasks.review(id).filter(|review| review.is_open()).map(|review| review.id),
            Some(_) => tasks.open_review_of(id).map(|review| review.id),
        }
    }
}

#[cfg(debug_assertions)]
impl WorkspaceView {
    /// A test hook for screenshots: `AR_TEST_REVIEW="title|summary|path:line,path"`
    /// makes the open thread's agent ask for a review of those files and
    /// opens it. With `AR_TEST_FOLLOW_UP=1` the operator first requests
    /// changes with a comment on the first file's line and marks the second
    /// file viewed, and the agent asks again: the same review, updated.
    pub(crate) fn test_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use ar_tasks::model::{LineComment, ReviewAnswer, ReviewRequest, Verdict};
        let Ok(spec) = std::env::var("AR_TEST_REVIEW") else { return };
        let Some(project) = self.workspace.active().map(Path::to_path_buf) else { return };
        let Some(id) = self.open.get(&project).cloned() else { return };
        let Some(runner) = self.runners.get(&id).cloned() else { return };
        let caller = ThreadRef { project: project.clone(), id: id.clone() };
        let mut parts = spec.splitn(3, '|');
        let (title, summary) = (parts.next().unwrap_or("Review"), parts.next().unwrap_or_default());
        let items: Vec<ReviewItem> = parts
            .next()
            .unwrap_or_default()
            .split(',')
            .filter(|item| !item.is_empty())
            .map(|item| {
                let (path, line) = item.split_once(':').map_or((item, None), |(p, l)| (p, l.parse().ok()));
                ReviewItem::File { path: path.to_owned(), line, diff: false, version: None }
            })
            .collect();
        let role = Role::Agent { thread: caller.clone() };
        let review = || NewTask {
            title: title.to_owned(),
            kind: TaskKind::Review(ReviewRequest {
                summary: summary.to_owned(),
                items: items.clone(),
                ..ReviewRequest::default()
            }),
            assignee: Assignee::Operator,
            ready: true,
            ..NewTask::default()
        };
        if std::env::var("AR_TEST_FOLLOW_UP").is_ok_and(|value| value == "1") {
            let Ok(text) = self.request_review(&role, &caller, review(), cx) else { return };
            let Some(first) = crate::reviews::review_id(&text) else { return };
            Self::push_test_review(&runner, &text, cx);
            let folder = runner.read(cx).folder().read(cx).path().to_path_buf();
            if let Some(ReviewItem::File { path, .. }) = items.get(1) {
                self.reviews.update(cx, |reviews, cx| {
                    let pinned = reviews.versions(first, &folder).into_iter().find(|(file, _)| file == path);
                    if let Some((_, Some(blob))) = pinned {
                        reviews.set_reviewed(first, path, blob, true, cx);
                    }
                });
            }
            let comment = items.first().and_then(|item| match item {
                ReviewItem::File { path, line, .. } => Some(LineComment {
                    path: path.clone(),
                    line: line.or(Some(1)),
                    end_line: None,
                    old_side: false,
                    text: "Handle the empty list here too.".to_owned(),
                    code: None,
                    from: None,
                }),
                _ => None,
            });
            let answer = ReviewAnswer {
                verdict: Verdict::ChangesRequested,
                comment: Some("Close; one case is missing.".to_owned()),
                line_comments: comment.into_iter().collect(),
            };
            self.answer_review(&ReviewEvent::Answer { id: first, answer }, cx);
        }
        match self.request_review(&role, &caller, review(), cx) {
            Ok(text) => {
                Self::push_test_review(&runner, &text, cx);
                if let Some(id) = crate::reviews::review_id(&text) {
                    self.open_review(id, window, cx);
                }
            }
            Err(err) => tracing::warn!("The test review wasn't made: {err}"),
        }
        // `AR_TEST_TASKS=1`: the Tasks view instead, with the ticket and its review marker on the board.
        if std::env::var_os("AR_TEST_TASKS").is_some() {
            self.close_review(window, cx);
            self.show_rail(super::board::Rail::Tasks, cx);
        }
    }

    fn push_test_review(runner: &Entity<ThreadRunner>, output: &str, cx: &mut Context<Self>) {
        use ar_agents::transcript::{Item, Tool, ToolStatus};
        let tool = Tool {
            id: format!("test-review-{}", crate::clock::now_millis()),
            name: format!("mcp__{}__request_review", ar_tools::mcp::SERVER_NAME),
            kind: ar_agents::ToolKind::Other,
            summary: String::new(),
            status: ToolStatus::Done,
            output: Some(output.to_owned()),
            label: "request_review".to_owned(),
            server: Some(ar_tools::mcp::SERVER_NAME.to_owned()),
            input: "{}".to_owned(),
            subagent: None,
            asked: None,
        };
        runner.update(cx, |runner, cx| runner.push_test_item(Item::Tool(Box::new(tool)), cx));
    }
}

/// Where review `task` stands, as a chip. Only a review waiting on the
/// operator stands out; one whose author is at work on requested changes,
/// and those that are over, are quiet.
pub(crate) fn status_chip(task: &Task, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let state = task.review_state().unwrap_or(ReviewState::Closed);
    let waits_on_you = state == ReviewState::WaitingOnReviewer && task.assignee == Assignee::Operator;
    let glyph = match state {
        ReviewState::WaitingOnReviewer => IconName::Eye,
        ReviewState::ChangesRequested => IconName::MessageSquare,
        ReviewState::Approved | ReviewState::Chose(_) => IconName::CircleCheck,
        ReviewState::Merged => IconName::GitMerge,
        ReviewState::Cancelled | ReviewState::Closed => IconName::CircleX,
    };
    let color: Hsla = if waits_on_you { theme.primary } else { theme.muted_foreground };
    let label: SharedString = state.label().into();
    h_flex()
        .id(SharedString::from(format!("review-state-{}", task.id)))
        .role(gpui::Role::Status)
        .aria_label(label.clone())
        .flex_none()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(color.opacity(0.4))
        .text(Text::Xs, cx)
        .text_color(color)
        .child(icon(glyph, IconSize::Sm))
        .child(label)
}

/// A review in a few words, beside where it stands: its open threads and
/// when something last happened to it.
pub(crate) fn facts(task: &Task, now: i64) -> String {
    let Some(request) = task.review_request() else { return String::new() };
    let mut facts = Vec::new();
    // A finished review says how its work was merged rather than what stayed open in it.
    let open = if task.is_open() { request.open_threads().count() } else { 0 };
    match open {
        0 => {}
        1 => facts.push("1 open thread".to_owned()),
        open => facts.push(format!("{open} open threads")),
    }
    if let Some(merge) = &request.merged {
        facts.push(format!("merged as {}", merge.short_id()));
    }
    let updated = request.last_activity().unwrap_or(task.created);
    facts.push(format!("updated {}", ar_store::threads::relative_time(now, updated)));
    facts.join(" · ")
}

/// `path` relative to `folder`, as agents may give it absolute or with `./`.
fn relative(folder: &Path, path: &str) -> String {
    let path = Path::new(path.trim());
    let path = path.strip_prefix(folder).unwrap_or(path);
    let path = path.strip_prefix("./").unwrap_or(path);
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_to_the_folder() {
        let folder = Path::new("/work/app");
        assert_eq!(relative(folder, "/work/app/src/a.rs"), "src/a.rs");
        assert_eq!(relative(folder, "./src/a.rs"), "src/a.rs");
        assert_eq!(relative(folder, "src/a.rs"), "src/a.rs");
    }
}
