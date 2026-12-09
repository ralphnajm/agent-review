//! Review requests at work: an agent's `request_review` call opens the
//! review of the ticket its thread works on (or of the thread's own work,
//! when it works on none), or updates the one already open and records the
//! branch comparison at that point.
//! The thread waits for the answer, which goes to the agent as its next
//! message. Approving work on a branch of its own has the agent squash-merge
//! it and report the commit; work found on its base branch closes its
//! review by itself. The review is read and answered on its own screen
//! ([`screen`]), reached from its ticket or the chat that asked for it.

mod screen;

use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext as _, Context, Entity, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::{ActiveTheme as _, h_flex};

pub use screen::{ReviewScreen, ScreenEvent};

use super::workspace::WorkspaceView;
use crate::reviews::{ReviewEvent, snapshot};
use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::files::WorkspaceInfo;
use ar_repo::git::{Commit, Repo};
use ar_repo::pinned;
use ar_tasks::model::{ReviewItem, ReviewState, ReviewVersion};
use ar_tasks::review_threads::Texts;
use ar_tasks::{Actor, CodeReview, NewReview, Op, Party, ReviewId, ReviewOn, ReviewRef, Role, TaskId, ThreadRef};

/// How often open reviews are checked for work that reached its base branch.
const MERGE_CHECK: std::time::Duration = std::time::Duration::from_secs(60);

fn missing_review_target(repo: Option<&Repo>) -> String {
    let branches = repo.and_then(|repo| repo.review_targets().ok()).unwrap_or_default();
    let example = serde_json::json!({"target": branches.first().map_or("main", String::as_str)});
    let choices =
        if branches.is_empty() { String::new() } else { format!(" Local branches: {}.", branches.join(", ")) };
    format!("request_review requires target for a new review.{choices} Include {example} in the call.")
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
    if let Some(base) = base {
        let local = repo.review_base_branch(Some(base)).map_err(|err| err.to_string())?;
        if !repo.is_ancestor(&found.id, &format!("refs/heads/{local}")) {
            return Err(format!("{} isn't on {local}. Squash-merge the work into {local}.", found.short_id()));
        }
    }
    Ok(found)
}

impl WorkspaceView {
    /// The tasks changed: the reviews follow.
    pub(crate) fn tasks_changed(&mut self, cx: &mut Context<Self>) {
        let reviews = self.reviews.clone();
        reviews.update(cx, |reviews, cx| reviews.sync(self.tasks.tasks(), cx));
        if let Some(screen) = self.review_screen.clone() {
            let (names, parties) = (self.review_names(screen.read(cx).id), self.review_parties());
            screen.update(cx, |screen, cx| screen.set_names(names, parties, cx));
        }
    }

    /// Who can review, in words: the operator, the bots and the people.
    fn review_parties(&self) -> Vec<(Party, String)> {
        let bots = self.bots.iter().map(|bot| Party::Bot { id: bot.id.clone() });
        let people = self.tasks.people().iter().map(|person| Party::Person { id: person.id.clone() });
        let mut parties: Vec<Party> = Vec::new();
        for party in std::iter::once(Party::operator()).chain(bots).chain(people) {
            if !parties.contains(&party) {
                parties.push(party);
            }
        }
        parties.into_iter().map(|party| (party.clone(), self.party_name(&party))).collect()
    }

    /// Who said and did things on review `id`, in words.
    fn review_names(&self, id: ReviewId) -> Vec<(Actor, String)> {
        let Some(request) = self.tasks.tasks().review(id).map(|review| &review.request) else { return Vec::new() };
        let said = request.threads.iter().flat_map(|thread| &thread.comments).map(|comment| &comment.by);
        let mut names: Vec<(Actor, String)> = Vec::new();
        for actor in request.timeline.iter().map(|event| &event.by).chain(said) {
            if !names.iter().any(|(named, _)| named == actor) {
                names.push((actor.clone(), self.actor_name(actor)));
            }
        }
        names
    }

    /// The agent of `caller` asks for a review of the work committed on its
    /// branch: its ticket's review (or its thread's, when it works on no
    /// ticket) is opened, or updated when it has one open, pinned to the
    /// branch's head. What the tool answers.
    pub(crate) fn request_review(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        mut new: NewReview,
        target: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let folder = self.thread_folder(caller, cx);
        // A review from a thread that executes a task is on that task, else on the thread.
        let executed = self.tasks.tasks().executed_by(caller).map(|task| task.id);
        new.thread.get_or_insert_with(|| caller.clone());
        let on = match new.ticket.or(executed) {
            Some(ticket) => ReviewOn::Ticket { ticket },
            None => ReviewOn::Thread { thread: caller.clone() },
        };
        let info = WorkspaceInfo::of(&folder);
        let current = self.tasks.tasks().review_for_request(&on);
        let stored = current
            .and_then(|review| review.request.snapshot.as_ref())
            .and_then(|snapshot| snapshot.base_branch.as_deref());
        // Older reviews without a branch pair can start following their local default.
        let repo = || info.root.as_ref().and_then(|root| Repo::discover(root).ok());
        let legacy_target = (current.is_some() && stored.or(target).is_none()).then(|| repo()?.main_branch()).flatten();
        let target =
            stored.or(target).or(legacy_target.as_deref()).ok_or_else(|| missing_review_target(repo().as_ref()))?;
        let pinned = pinned::pin(&info, target).map_err(|err| err.to_string())?;
        // The files with threads on their lines, as they are now, to tell which are outdated.
        let mut texts = Texts::new();
        if let Some(root) = &info.root {
            let reviews = self.tasks.tasks().reviews().filter(|review| review.on == on);
            let threads = reviews.flat_map(|review| &review.request.threads);
            for path in threads
                .filter(|thread| thread.lines().is_some_and(ar_tasks::model::LineRange::has_new_side))
                .filter_map(|t| t.path.as_ref())
            {
                if !texts.contains_key(path)
                    && let Some(text) = pinned::text(root, &pinned.head, path)
                {
                    texts.insert(path.clone(), text);
                }
            }
        }
        let head = pinned.head.clone();
        for item in &mut new.request.items {
            if let ReviewItem::File { path, .. } = item {
                *path = relative(&folder, path);
                ar_repo::files::resolve(&folder, path).map_err(|err| format!("{err:#}"))?;
            }
        }
        new.version = Some(ReviewVersion {
            target_tip: pinned.target_tip.clone(),
            merge_base: pinned.base.clone(),
            head: head.clone(),
        });
        new.request.snapshot = Some(snapshot(pinned));
        let applied =
            self.apply_task(role, Op::RequestReview { review: new, texts }, cx).map_err(|err| err.to_string())?;
        let id = applied.review.ok_or("The review wasn't made")?;
        // Keep the snapshot commit available for the review history after a rebase or reset.
        if let Some(root) = &info.root
            && let Err(err) = pinned::keep(root, &pinned::head_ref(&id.to_string()), &head)
        {
            tracing::warn!("Couldn't keep the head of review {id}: {err:#}");
        }
        let review = self.tasks.tasks().review(id).ok_or("The review wasn't made")?;
        let on = review.ticket().map_or_default(|ticket| format!(" on {ticket}"));
        let wait = "End your turn now: the answer comes as your next message.";
        if !applied.review_opened {
            let short = head.get(..7).unwrap_or(&head);
            return Ok(format!(
                "Review {id}{on} is updated and waits for its reviewer again. Snapshot recorded at {short}. {wait}"
            ));
        }
        let reviewers: Vec<String> = review
            .reviewers
            .iter()
            .map(|reviewer| match &reviewer.party {
                Party::Bot { id } => format!("the bot {id}"),
                party @ Party::Person { id } if !party.is_operator() => format!("person:{id}"),
                Party::Person { .. } => "the operator".to_owned(),
            })
            .collect();
        Ok(format!("Review {id} is open for {}{on}. {wait}", reviewers.join(" and ")))
    }

    /// The agent of `caller` says the work of `review` is on its base branch
    /// as `commit`: looked up in the repository (it's there, on the base
    /// branch, and one commit rather than a merge), the review is over and
    /// its ticket done. What the tool answers.
    pub(crate) fn report_merge(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        review: ReviewRef,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let review = ar_tools::tasks::review_named(self.tasks.tasks(), review)?;
        let (id, ticket, request) = (review.id, review.ticket(), &review.request);
        let folder = self.thread_folder(caller, cx);
        let repo = Repo::discover(&folder).map_err(|err| format!("{err:#}"))?;
        let branches = request.branches();
        let found = verified_merge(&repo, commit, branches.map(|(_, target)| target))?;
        if let Some((branch, target)) = branches {
            let head = repo.resolve(&format!("refs/heads/{branch}")).map_err(|err| err.to_string())?;
            if !repo.matches_squash(&found.id, &head) {
                return Err(format!("{} doesn't squash-merge {branch} into {target}", found.short_id()));
            }
        }
        let merged = Op::ReviewMerged { id, commit: found.id.clone(), subject: found.subject.clone() };
        self.apply_task(role, merged, cx).map_err(|err| err.to_string())?;
        let done = ticket.map_or_default(|ticket| format!(" {ticket} is done."));
        Ok(format!("Review {id} is merged as {}: {}.{done}", found.short_id(), found.subject))
    }

    /// The ticket's own thread reports the squash commit, as requested by Merge.
    pub(crate) fn report_work_merge(
        &mut self,
        caller: &ThreadRef,
        id: TaskId,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if self.tasks.tasks().get(id).is_none_or(|task| task.threads.executing.as_ref() != Some(caller)) {
            return Err(format!("This conversation doesn't work on {id}"));
        }
        let folder = self.thread_folder(caller, cx);
        let info = WorkspaceInfo::of(&folder);
        let base = info
            .base_branch
            .as_deref()
            .filter(|base| info.worktree_of.is_some() && info.branch.as_deref().is_some_and(|branch| branch != *base))
            .ok_or(format!(
                "This conversation has no worktree branch for Agent Hub to verify: complete {id} with an outcome \
                 saying where the work landed"
            ))?;
        let repo = Repo::discover(&folder).map_err(|err| format!("{err:#}"))?;
        let found = verified_merge(&repo, commit, Some(base))?;
        let short = repo.abbreviate(&found.id).map_err(|err| format!("{err:#}"))?;
        if !repo.head().is_some_and(|head| repo.matches_squash(&found.id, &head)) {
            return Err(format!(
                "{short} doesn't squash-merge the worktree branch into {base}: if you merged it another way or \
                 elsewhere, complete {id} with an outcome saying where it landed"
            ));
        }
        let outcome = format!("Merged into {base} as {short}");
        self.apply_task(&Role::App, Op::WorkMerged { id, outcome: outcome.clone() }, cx)
            .map_err(|err| err.to_string())?;
        Ok(outcome)
    }

    /// Follows reviews whose work reaches their target branch.
    pub(crate) fn follow_review_branches(cx: &mut Context<Self>) {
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

    /// Closes the reviews whose current work reached its target branch: the
    /// review follows the branch, whoever merged it.
    fn close_merged_reviews(&mut self, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        let waiting: Vec<_> = tasks
            .reviews()
            .filter_map(|review| {
                let request = Some(&review.request).filter(|request| request.merged.is_none())?;
                let open = review.state().is_open();
                let (branch, base_branch) = request.merges().filter(|_| open || request.awaits_merge())?;
                let snapshot = request.snapshot.as_ref()?;
                let root = review.project.clone()?;
                Some((review.id, root, snapshot.base.clone(), branch.to_owned(), base_branch.to_owned()))
            })
            .collect();
        if waiting.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let landed = cx
                .background_spawn(async move {
                    let landed = waiting.into_iter().filter_map(|(id, root, base, branch, target)| {
                        Some((id, pinned::branch_landed(&root, &branch, &target, &base)?))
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
    pub(crate) fn answer_review(&mut self, event: &ReviewEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ReviewEvent::Answer { id, answer } => match self.tasks.answer(*id, answer.clone()) {
                Ok(applied) => {
                    self.reviews.update(cx, |reviews, cx| reviews.submitted(*id, cx));
                    self.applied_task(&applied, cx);
                    if let Some(screen) = self.review_screen.clone().filter(|screen| screen.read(cx).id == *id) {
                        if answer.verdict == ar_tasks::model::Verdict::Commented {
                            screen.update(cx, |screen, cx| screen.submitted(window, cx));
                        } else {
                            self.close_review(window, cx);
                        }
                    }
                }
                Err(err) => {
                    use gpui_component::{WindowExt as _, notification::Notification};
                    window.push_notification(Notification::error(err.to_string()), cx);
                }
            },
            ReviewEvent::Comment { id, thread, text, resolve } => {
                let (thread, text, resolve) = (Some(*thread), text.clone(), *resolve);
                let comment = Op::ReviewComment { id: *id, thread, text, resolve, path: None, lines: None, code: None };
                if let Err(err) = self.apply_task(&Role::Operator, comment, cx) {
                    tracing::error!("Couldn't comment on review {id}: {err}");
                }
            }
            ReviewEvent::Single { id, comment } => {
                let overall = comment.path.is_empty();
                let op = Op::ReviewComment {
                    id: *id,
                    thread: None,
                    text: Some(comment.text.clone()),
                    resolve: None,
                    path: (!overall).then(|| comment.path.clone()),
                    lines: comment.lines(),
                    code: comment.code.clone(),
                };
                match self.apply_task(&Role::Operator, op, cx) {
                    Ok(_) if overall => self.reviews.update(cx, |reviews, cx| reviews.set_overall(*id, "", cx)),
                    Ok(_) => {}
                    Err(err) => tracing::error!("Couldn't comment on review {id}: {err}"),
                }
            }
            ReviewEvent::AddReviewer { id, party } => {
                let add = Op::AddReviewer { id: *id, party: party.clone(), note: None };
                if let Err(err) = self.apply_task(&Role::Operator, add, cx) {
                    tracing::error!("Couldn't add a reviewer to review {id}: {err}");
                }
            }
        }
    }

    /// Opens review `id` on its own screen, in the main area, over what's
    /// shown; Back returns to it.
    pub(crate) fn open_review(&mut self, name: impl Into<ReviewRef>, window: &mut Window, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        // By its id, or a task id it had when reviews were tasks.
        let Some(review) = tasks.review_named(name.into()) else { return };
        let (id, ticket) = (review.id, review.ticket());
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
        let (names, parties) = (self.review_names(id), self.review_parties());
        let screen = cx.new(|cx| {
            let mut screen = ReviewScreen::new(id, ticket, thread, reviews, &folder, window, cx);
            screen.set_names(names, parties, cx);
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

    /// The open review of ticket `id`, if any.
    pub(crate) fn open_review_of(&self, id: TaskId) -> Option<ReviewId> {
        self.tasks.tasks().open_review_of(id).map(|review| review.id)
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
        let target = Repo::discover(&self.thread_folder(&caller, cx)).ok().and_then(|repo| repo.main_branch());
        let review = || NewReview {
            title: title.to_owned(),
            request: ReviewRequest { summary: summary.to_owned(), items: items.clone(), ..ReviewRequest::default() },
            ..NewReview::default()
        };
        if std::env::var("AR_TEST_FOLLOW_UP").is_ok_and(|value| value == "1") {
            let Ok(text) = self.request_review(&role, &caller, review(), target.as_deref(), cx) else { return };
            let named = crate::reviews::review_id(&text).and_then(|name| self.tasks.tasks().review_named(name));
            let Some(first) = named.map(|review| review.id) else { return };
            Self::push_test_review(&runner, &text, cx);
            if let Some(ReviewItem::File { path, .. }) = items.get(1) {
                self.reviews.update(cx, |reviews, cx| {
                    let pinned = reviews.versions(first).iter().find(|file| &file.path == path);
                    if let Some(file) = pinned {
                        reviews.set_reviewed(first, path, file.blob.clone(), true, cx);
                    }
                });
            }
            let comment = items.first().and_then(|item| match item {
                ReviewItem::File { path, line, .. } => Some(LineComment {
                    path: path.clone(),
                    line: line.or(Some(1)),
                    end_line: None,
                    old_side: false,
                    start_old_side: None,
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
                replies: Vec::new(),
            };
            self.answer_review(&ReviewEvent::Answer { id: first, answer }, window, cx);
        }
        match self.request_review(&role, &caller, review(), target.as_deref(), cx) {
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

/// Where `review` stands, as a chip. Only a review waiting on the
/// operator stands out; one whose author is at work on requested changes,
/// and those that are over, are quiet.
pub(crate) fn status_chip(review: &CodeReview, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let state = review.state();
    let waits_on_you = review.awaits_operator();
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
        .id(SharedString::from(format!("review-state-{}", review.id)))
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

/// Where a review stands, as the rows that link it show it: one
/// pull-request icon coloured by its state, the only signal of it.
pub(crate) fn state_icon(review: &CodeReview, cx: &App) -> (IconName, Hsla) {
    let theme = cx.theme();
    if review.request.merged.is_some() {
        return (IconName::GitMerge, theme.success);
    }
    match review.state() {
        ReviewState::WaitingOnReviewer => (IconName::GitPullRequest, theme.info),
        ReviewState::ChangesRequested => (IconName::GitPullRequestArrow, theme.warning),
        ReviewState::Approved | ReviewState::Chose(_) => (IconName::GitPullRequest, theme.success),
        ReviewState::Merged => (IconName::GitMerge, theme.success),
        ReviewState::Cancelled | ReviewState::Closed => (IconName::GitPullRequestClosed, theme.muted_foreground),
    }
}

/// Where a review stands, in a word or two: waiting on you, when it does.
pub(crate) fn state_words(review: &CodeReview) -> String {
    if review.request.merged.is_some() {
        ReviewState::Merged.label()
    } else if review.awaits_operator() {
        "Waiting on you".to_owned()
    } else {
        review.state().label()
    }
}

/// A review in a few words, beside where it stands: its open threads and
/// when something last happened to it.
pub(crate) fn facts(review: &CodeReview, now: i64) -> String {
    let request = &review.request;
    let mut facts = Vec::new();
    // A finished review says how it ended rather than what stayed open in it.
    let open = if review.is_open() { request.open_threads().count() } else { 0 };
    match open {
        0 => {}
        1 => facts.push("1 open thread".to_owned()),
        open => facts.push(format!("{open} open threads")),
    }
    let updated = request.last_activity().unwrap_or(review.created);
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

    fn review(reviewer: Party) -> CodeReview {
        CodeReview {
            id: ReviewId(4),
            title: "Check the greeting".to_owned(),
            project: None,
            on: ReviewOn::Ticket { ticket: TaskId(1) },
            reviewers: vec![ar_tasks::Reviewer::first(reviewer)],
            requester: None,
            created_by: Actor::Operator,
            status: ar_tasks::ReviewStatus::Open,
            request: ar_tasks::model::ReviewRequest::default(),
            created: 1_000,
            updated: 1_000,
        }
    }

    #[test]
    fn a_review_says_where_it_stands_once() {
        let mine = review(Party::operator());
        assert_eq!(state_words(&mine), "Waiting on you");
        assert_eq!(facts(&mine, 1_000 + 4 * 60), "updated 4m");
        let bots = review(Party::Bot { id: "hubie".to_owned() });
        assert_eq!(state_words(&bots), "Review requested");
        let mut merged = mine;
        merged.status = ar_tasks::ReviewStatus::Closed;
        merged.request.merged =
            Some(ar_tasks::model::MergeCommit { commit: "abc1234def".to_owned(), subject: String::new(), at: 1_000 });
        assert_eq!(state_words(&merged), "Merged");
    }
}
