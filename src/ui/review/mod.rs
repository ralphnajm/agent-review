//! Review requests at work: an agent's `request_review` call opens the
//! review of the ticket its thread works on (or of the thread's own work,
//! when it works on none), or updates the one already open and records the
//! branch comparison at that point.
//! The thread waits for the answer, which goes to the agent as its next
//! message. Approving work on a branch of its own has the agent squash-merge
//! it and report the commit, which the git connector checks; work it finds
//! on its base branch closes its review by itself. Nothing here runs git:
//! it records what's asked, and follows what the connector found
//! (`ar_tasks::review_git`). The review is read and answered on its own screen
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
use crate::reviews::ReviewEvent;
use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::model::{ReviewItem, ReviewState};
use ar_tasks::review_git::{self, ClaimOutcome, Claimed, MergeClaim, PinAsk, ReviewGitAction};
use ar_tasks::review_threads::Texts;
use ar_tasks::{Actor, CodeReview, NewReview, Op, Party, ReviewId, ReviewOn, ReviewRef, Role, TaskId, ThreadRef};

/// What `request_review` answers a new review that names no target, with
/// the repository's local `branches` (its default first) to choose from.
fn missing_review_target(branches: &[String]) -> String {
    let example = serde_json::json!({"target": branches.first().map_or("main", String::as_str)});
    let choices =
        if branches.is_empty() { String::new() } else { format!(" Local branches: {}.", branches.join(", ")) };
    format!("request_review requires target for a new review.{choices} Include {example} in the call.")
}

/// The branch a request for review `current` (none for a new one) pins its
/// work against, given the `asked` one. A pinned review keeps the branch it
/// merges into. One not pinned yet, or whose pin failed, is asked again: the
/// branch asked for now, else the one its last request named. A new review
/// names it. Older reviews without one follow the repository's default, as
/// the connector reads it.
fn pin_target(current: Option<&CodeReview>, asked: Option<&str>) -> Option<String> {
    let Some(request) = current.map(|review| &review.request) else { return asked.map(str::to_owned) };
    let pinned = request.snapshot.as_ref().filter(|_| !request.unpinned());
    match pinned {
        Some(snapshot) => snapshot.base_branch.as_deref().or(asked).map(str::to_owned),
        None => asked.map(str::to_owned).or_else(|| request.pin.as_ref().and_then(|pin| pin.target.clone())),
    }
}

/// The branch a request names to review, and the repo it's in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Head {
    repo: PathBuf,
    branch: String,
}

/// What a request for review names as its head: `repo` and `branch` as asked, else
/// what review `stored` (its repo and branch) keeps, which a later request never
/// swaps for a folder's checkout. None when it names none, so the review follows
/// the branch checked out in the caller's (or its ticket agent's) folder. A branch
/// without a repo is in the ticket's (`ticket_repo`), else the caller's own (`own`).
/// Why it can't be, in plain words, otherwise. `branches` lists a repo's local
/// branches, when they're known.
fn resolve_head(
    asked: (Option<&Path>, Option<&str>),
    stored: Option<(&Path, &str)>,
    ticket_repo: Option<&Path>,
    own: &Path,
    known: &[PathBuf],
    branches: impl Fn(&Path) -> Vec<String>,
) -> Result<Option<Head>, String> {
    let (repo, branch) = asked;
    if repo.is_none() && branch.is_none() {
        return Ok(stored.map(|(repo, branch)| Head { repo: repo.to_path_buf(), branch: branch.to_owned() }));
    }
    let Some(branch) = branch.or(stored.map(|(_, branch)| branch)) else {
        let repo = repo.map_or_default(|repo| format!(" in {}", repo.display()));
        return Err(format!("Name the branch to review{repo} with branch"));
    };
    let repo = repo.or(stored.map(|(repo, _)| repo)).or(ticket_repo).unwrap_or(own);
    if let Some((was, _)) = stored.filter(|(was, _)| *was != repo) {
        return Err(format!("This review is of {}: ask for a new one to review {}", was.display(), repo.display()));
    }
    if !known.iter().any(|known| known == repo) {
        let list = if known.is_empty() {
            String::new()
        } else {
            format!(
                " Its repos: {}.",
                known.iter().map(|repo| repo.display().to_string()).collect::<Vec<_>>().join(", ")
            )
        };
        return Err(format!(
            "Agent Hub doesn't know the repo {}: give repo with a folder it knows.{list}",
            repo.display()
        ));
    }
    let local = branches(repo);
    if !local.is_empty() && !local.iter().any(|name| name == branch) {
        return Err(format!("There's no branch {branch} in {}. Local branches: {}.", repo.display(), local.join(", ")));
    }
    Ok(Some(Head { repo: repo.to_path_buf(), branch: branch.to_owned() }))
}

impl WorkspaceView {
    /// The tasks changed: the reviews follow.
    pub(crate) fn tasks_changed(&mut self, cx: &mut Context<Self>) {
        let reviews = self.reviews.clone();
        reviews.update(cx, |reviews, cx| reviews.sync(self.tasks.tasks(), cx));
        let beside: Vec<_> = self.chats.values().filter_map(|chat| chat.read(cx).review().cloned()).collect();
        for screen in self.review_screen.iter().cloned().chain(beside) {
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
    /// ticket) is opened, or updated when it has one open, and the git
    /// connector pins the branch's head for it once that's recorded (see
    /// `ar_tasks::review_git`), telling the agent if it can't. What the tool
    /// answers, at once.
    pub(crate) fn request_review(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        mut new: NewReview,
        target: Option<&str>,
        branch: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        new.thread.get_or_insert_with(|| caller.clone());
        // A review from a thread that executes a task is on that task, else on the thread.
        let executed = self.tasks.tasks().executed_by(caller).map(|task| task.id);
        let ticket = new.ticket.or(executed);
        let on = match ticket {
            Some(ticket) => ReviewOn::Ticket { ticket },
            None => ReviewOn::Thread { thread: caller.clone() },
        };
        let current = self.tasks.tasks().review_for_request(&on);
        // A named branch is read from its repo: no folder's checkout, ticket or worktree needed.
        let stored =
            current.and_then(|review| Some((review.repo.as_deref()?, review.request.pin.as_ref()?.branch.as_deref()?)));
        let ticket_repo = ticket.and_then(|ticket| self.tasks.tasks().get(ticket)?.repo.clone());
        let hub = crate::data::hub(cx);
        let local_branches = |repo: &Path| {
            hub.read(|read| ar_store::git_data::state(read, repo))
                .ok()
                .flatten()
                .map_or_else(Vec::new, |state| state.branches)
        };
        let head = resolve_head(
            (new.repo.as_deref(), branch),
            stored,
            ticket_repo.as_deref(),
            &caller.repo,
            self.workspace.repos(),
            local_branches,
        )?;
        new.repo = head.as_ref().map(|head| head.repo.clone());
        // Otherwise a bot asks about the work its agent did on a ticket: the branch is the one
        // that agent's folder has checked out.
        let worked_on = match new.ticket.filter(|ticket| head.is_none() && Some(*ticket) != executed) {
            Some(ticket) => {
                let agent = self.tasks.tasks().get(ticket).and_then(|task| task.threads.executing.clone());
                Some(agent.ok_or_else(|| format!("No agent works on {ticket}, so there's no branch of it to review"))?)
            }
            None => None,
        };
        let folder = match &head {
            Some(head) => head.repo.clone(),
            None => self.thread_folder(worked_on.as_ref().unwrap_or(caller), cx),
        };
        let target = pin_target(current, target);
        let target = target.as_deref();
        // The folder as git was last read there.
        let state = crate::data::hub(cx).read(|read| ar_store::git_data::state(read, &folder)).ok().flatten();
        if current.is_none() && target.is_none() {
            return Err(missing_review_target(state.as_ref().map_or(&[], |state| &state.branches)));
        }
        for item in &mut new.request.items {
            if let ReviewItem::File { path, .. } = item {
                *path = relative(&folder, path);
                ar_repo::files::resolve(&folder, path).map_err(|err| format!("{err:#}"))?;
            }
        }
        // The files its texts link are copied first, so a missing one changes nothing.
        let store = ar_tasks::FileStore::app();
        let home = match ticket {
            Some(ticket) => Some(store.task_dir(ticket)),
            None => current.map(|review| store.review_home(review)),
        };
        let from = self.thread_folder(caller, cx);
        let mut uploads = Vec::new();
        let mut slots = vec![&mut new.request.summary];
        slots.extend(new.request.items.iter_mut().filter_map(|item| match item {
            ReviewItem::Text { text } => Some(text),
            _ => None,
        }));
        for slot in slots {
            match store.upload_in(slot, &from, home.as_deref(), &role.actor(), 0) {
                Ok(upload) => {
                    slot.clone_from(&upload.text);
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
        let named = head.map(|head| head.branch);
        new.pin = Some(PinAsk {
            folder: folder.clone(),
            target: target.map(str::to_owned),
            branch: named.clone(),
            threads: 0,
            ask: 0,
        });
        let op = Op::RequestReview { review: new, texts: Texts::new() };
        let applied = match self.apply_task(role, op, cx) {
            Ok(applied) => applied,
            Err(err) => {
                for upload in &uploads {
                    upload.discard(&store);
                }
                return Err(err.to_string());
            }
        };
        let id = applied.review.ok_or("The review wasn't made")?;
        let review = self.tasks.tasks().review(id).ok_or("The review wasn't made")?;
        let home = store.review_home(review);
        for upload in &uploads {
            if let Err(err) = upload.keep_in(&store, &home) {
                tracing::warn!("Could not keep the files of a text of {id}: {err}");
            }
        }
        let on = review.ticket().map_or_default(|ticket| format!(" on {ticket}"));
        let wait = "End your turn now: the answer comes as your next message.";
        let named = named.or_else(|| state.and_then(|state| state.info.branch));
        let branch = named.map_or_default(|branch| format!(" of {branch}"));
        let pinning = format!(
            "Agent Hub is pinning the diff{branch} at its last commit now; if it can't, you'll hear why in a message."
        );
        if !applied.review_opened {
            return Ok(format!("Review {id}{on} is updated and waits for its reviewer again. {wait} {pinning}"));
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
        Ok(format!("Review {id} is open for {}{on}. {wait} {pinning}", reviewers.join(" and ")))
    }

    /// The agent of `caller` says the work of `review` is on its base branch
    /// as `commit`: its claim is recorded, and the git connector checks it
    /// (it's there, on the base branch, and squash-merges the work's branch);
    /// then the review is over and its ticket done, or the agent hears why
    /// not. What the tool answers, at once.
    pub(crate) fn report_merge(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        review: ReviewRef,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let review = ar_tools::tasks::review_named(self.tasks.tasks(), review)?;
        if review.remote.is_some() {
            return Err(format!("{} is a read-only hosted review", review.key()));
        }
        let (id, request) = (review.id, &review.request);
        if let Some(merged) = &request.merged {
            // Agent Hub can see the commit on the base branch, and close the review
            // as merged, before its agent says it merged it: its word is still
            // checked, as any claim is, and hears it went through.
            let claimed = commit.trim();
            if claimed.len() < 7 || !merged.commit.starts_with(claimed) {
                return Err(format!("Review {id} is already merged as {}", merged.short_id()));
            }
        } else if !review.is_open() && !request.awaits_merge() {
            return Err(format!("Review {id} is {}", review.state().label().to_lowercase()));
        } else if let Some(reason) = request.unpinned_merge_reason(id) {
            // Nothing to check the merge against until it's pinned: said now, not after a check that can't come.
            return Err(reason);
        }
        let commit = commit.trim();
        if commit.is_empty() {
            return Err("Say which commit it was merged as".into());
        }
        let into = request.branches().map_or_default(|(branch, target)| format!(" {branch} into {target}"));
        let of = Claimed::Review { review: id };
        self.claim_merge(role, caller, of, commit, cx)?;
        Ok(format!(
            "Agent Hub is checking that {commit} squash-merges{into}: review {id} closes as merged once it does, \
             and you'll hear in a message if it doesn't."
        ))
    }

    /// The ticket's own thread reports the squash commit of its worktree's
    /// branch, as requested by Merge: the git connector checks it, then the
    /// ticket is done, or the agent hears why not.
    pub(crate) fn report_work_merge(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        id: TaskId,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if self.tasks.tasks().get(id).is_none_or(|task| task.threads.executing.as_ref() != Some(caller)) {
            return Err(format!("This conversation doesn't work on {id}"));
        }
        // Refused now, as recording it would be once checked: a ticket with a review merges through it.
        if let Some(reason) = self.tasks.tasks().work_merge_refusal(id) {
            return Err(reason);
        }
        let commit = commit.trim();
        self.claim_merge(role, caller, Claimed::Work { task: id }, commit, cx)?;
        Ok(format!(
            "Agent Hub is checking that {commit} squash-merges this worktree's branch: {id} is done once it does, \
             and you'll hear in a message if it doesn't."
        ))
    }

    /// Records `caller`'s word that it merged `of` as `commit`, for the git connector to check.
    fn claim_merge(
        &mut self,
        role: &Role,
        caller: &ThreadRef,
        of: Claimed,
        commit: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let claim = MergeClaim {
            id: uuid::Uuid::new_v4().to_string(),
            of,
            commit: commit.to_owned(),
            by: role.actor(),
            thread: caller.clone(),
            folder: self.thread_folder(caller, cx),
            at: 0,
            outcome: None,
        };
        let actor = ar_tasks::data::actor(role);
        crate::data::hub(cx).apply(&actor, &ReviewGitAction::Claim(claim.clone())).map_err(|err| err.to_string())?;
        // The tool answers once it's checked.
        self.claimed = Some(claim.id);
        Ok(())
    }

    /// The tool call waiting on the check of claim `id`, to answer it.
    fn merge_answer(&mut self, id: &str) -> Option<async_channel::Sender<ar_tools::ipc::Response>> {
        let index = self.merge_answers.iter().position(|(claim, _)| claim == id)?;
        Some(self.merge_answers.remove(index).1)
    }

    /// Follows what the git connector found of the reviews' work (see
    /// `ar_tasks::review_git`): a merge claim it checked is carried out, or its
    /// agent hears why not; work it found on its base branch, whoever merged
    /// it, closes its review as merged. No git here, and no polling: this
    /// runs as the connector's data changes, and at the start, for what was
    /// checked while the app was closed.
    pub(crate) fn follow_review_git(&mut self, book: &review_git::Book, cx: &mut Context<Self>) {
        for claim in book.claims.iter().filter(|claim| claim.outcome.is_some()) {
            let ticket = match &claim.of {
                Claimed::Review { review } => self.tasks.tasks().review(*review).and_then(CodeReview::ticket),
                Claimed::Work { .. } => None,
            };
            // Settled with what it records, in one write: only one pass carries it out.
            let Ok(settled) = self.tasks.settle_claim(&claim.id) else { continue };
            if let Ok((applied, _)) = &settled.result {
                self.applied_task(applied, cx);
            }
            let answer = self.merge_answer(&claim.id);
            let answered = match (settled.result, claim.outcome.clone(), &claim.of) {
                (Err(message), ..) => Err(message),
                (Ok(_), Some(ClaimOutcome::Verified { commit, short, subject, .. }), Claimed::Review { review }) => {
                    tracing::info!("The merge of review {review} as {commit} is verified");
                    Ok(merged_answer(*review, &short, &subject, ticket))
                }
                (Ok(_), Some(ClaimOutcome::Verified { short, base, .. }), Claimed::Work { .. }) => {
                    Ok(format!("Merged into {base} as {short}"))
                }
                (Ok(_), ..) => continue,
            };
            match (answered, answer) {
                (Ok(text), Some(answer)) => {
                    let _ = answer.try_send(ar_tools::ipc::Response::Text { text });
                }
                (Err(message), Some(answer)) => {
                    let _ = answer.try_send(ar_tools::ipc::Response::Error { message });
                }
                (Ok(_), None) => {}
                // The call answered before the check: its agent hears in a message.
                (Err(message), None) => match &claim.of {
                    Claimed::Review { review } => {
                        let text = format!("Agent Hub couldn't verify the merge of review {review}: {message}");
                        self.deliver_review(&claim.thread, *review, text, cx);
                    }
                    Claimed::Work { task } => {
                        let text = format!("Agent Hub couldn't verify the merge of {task}: {message}");
                        self.deliver(&claim.thread, *task, text, cx);
                    }
                },
            }
        }
        for (id, landed) in review_git::found_merges(self.tasks.tasks(), book) {
            tracing::info!("The work of review {id} is on its base branch as {}", landed.commit);
            let merged = Op::ReviewMerged { id, commit: landed.commit, subject: landed.subject };
            if let Err(err) = self.apply_task(&Role::App, merged, cx) {
                tracing::warn!("Couldn't close the merged review {id}: {err}");
            }
        }
    }

    /// The folder `thread` works in: its worktree, or its repo's.
    pub(super) fn thread_folder(&self, thread: &ThreadRef, cx: &App) -> PathBuf {
        if let Some(runner) = self.runners.get(&thread.id) {
            return runner.read(cx).folder().read(cx).path().to_path_buf();
        }
        self.workspace
            .thread(&thread.repo, &thread.id)
            .and_then(|meta| meta.workspace.clone())
            .filter(|folder| folder.is_dir())
            .unwrap_or_else(|| thread.repo.clone())
    }

    /// The operator answered a review, or said something in one of its threads.
    pub(crate) fn answer_review(&mut self, event: &ReviewEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ReviewEvent::Answer { id, answer } => match self.tasks.answer(*id, answer.clone()) {
                Ok(applied) => {
                    use ar_tasks::model::Verdict;
                    use gpui_component::{WindowExt as _, notification::Notification};
                    self.reviews.update(cx, |reviews, cx| reviews.submitted(*id, cx));
                    self.applied_task(&applied, cx);
                    let done = match &answer.verdict {
                        Verdict::Approved => Some(format!("Approved {id}")),
                        Verdict::ChangesRequested => Some(format!("Requested changes on {id}")),
                        Verdict::Merge => Some(format!("Merged {id}")),
                        Verdict::Closed => Some(format!("Closed {id}")),
                        Verdict::Chose(choice) => Some(format!("Answered {id}: {choice}")),
                        Verdict::Commented => None,
                    };
                    // Said where the answer leaves the review in place: the Reviews screen.
                    let beside = self.rail() == super::board::Rail::Reviews && self.sidebar.review == Some(id.0);
                    if let Some(done) = done.filter(|_| beside) {
                        window.push_notification(Notification::success(done), cx);
                    }
                    // A plain comment (not offered in the UI) keeps the screen open.
                    let showing = self.review_screen.as_ref().is_some_and(|screen| screen.read(cx).id == *id);
                    if showing && answer.verdict != Verdict::Commented {
                        self.close_review(window, cx);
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

    /// A screen for review `name`, not shown yet; none when there's none such.
    pub(crate) fn new_review_screen(
        &mut self,
        name: impl Into<ReviewRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ReviewScreen>> {
        let tasks = self.tasks.tasks();
        // By its id, or a task id it had when reviews were tasks.
        let review = tasks.review_named(name.into())?;
        let id = review.id;
        let thread = tasks.requester(id);
        let repo = review.repo.clone();
        let title = thread
            .as_ref()
            .and_then(|thread| self.workspace.thread(&thread.repo, &thread.id))
            .map(|meta| meta.title.clone());
        let folder = match (&thread, repo) {
            (_, Some(repo)) if review.remote.is_some() => repo,
            (Some(thread), _) => self.thread_folder(thread, cx),
            (None, Some(repo)) => repo,
            (None, None) => return None,
        };
        let folder = self.folder(&folder, cx);
        let thread = thread.map(|thread| (thread, title.unwrap_or_else(|| "The thread".to_owned())));
        let reviews = self.reviews.clone();
        let (names, parties) = (self.review_names(id), self.review_parties());
        Some(cx.new(|cx| {
            let mut screen = ReviewScreen::new(id, thread, reviews, &folder, window, cx);
            screen.set_names(names, parties, cx);
            screen
        }))
    }

    /// Goes where a review beside a chat asked to: its thread or its ticket.
    pub(crate) fn follow_review_event(&mut self, event: &ScreenEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ScreenEvent::OpenThread(thread) => {
                self.show_rail(super::board::Rail::Conversations, cx);
                self.open_thread(&thread.repo, &thread.id, window, cx);
            }
            ScreenEvent::OpenTask(task) => self.select_task(*task, window, cx),
            ScreenEvent::Close | ScreenEvent::OpenFull => {}
        }
    }

    /// Opens review `id` on its own screen, in the main area, over what's
    /// shown; Back returns to it.
    pub(crate) fn open_review(&mut self, name: impl Into<ReviewRef>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(screen) = self.new_review_screen(name, window, cx) else { return };
        self.review_events =
            Some(cx.subscribe_in(&screen, window, |this, _, event: &ScreenEvent, window, cx| match event {
                ScreenEvent::Close | ScreenEvent::OpenFull => this.close_review(window, cx),
                event => {
                    this.close_review(window, cx);
                    this.follow_review_event(event, window, cx);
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
        let Some(repo) = self.workspace.active().map(Path::to_path_buf) else { return };
        let Some(id) = self.open.get(&repo).cloned() else { return };
        let Some(runner) = self.runners.get(&id).cloned() else { return };
        let caller = ThreadRef { repo: repo.clone(), id: id.clone() };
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
        // The repository's default branch, as the git connector last read the
        // folder; `main` before its first read, as the app starts.
        let folder = self.thread_folder(&caller, cx);
        let state = crate::data::hub(cx).read(|read| ar_store::git_data::state(read, &folder)).ok().flatten();
        let target = state.and_then(|state| state.branches.into_iter().next()).unwrap_or_else(|| "main".to_owned());
        let review = || NewReview {
            title: title.to_owned(),
            request: ReviewRequest { summary: summary.to_owned(), items: items.clone(), ..ReviewRequest::default() },
            ..NewReview::default()
        };
        if std::env::var("AR_TEST_FOLLOW_UP").is_ok_and(|value| value == "1") {
            let Ok(text) = self.request_review(&role, &caller, review(), Some(&target), None, cx) else { return };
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
        match self.request_review(&role, &caller, review(), Some(&target), None, cx) {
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
    let label: SharedString = review.state_label().into();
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
    } else if review.is_open() && review.request.pin_error().is_some() {
        "Couldn't pin the diff".to_owned()
    } else if review.is_open() && review.request.unpinned() {
        "Pinning the diff…".to_owned()
    } else if review.awaits_operator() {
        "Waiting on you".to_owned()
    } else {
        review.state_label()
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

/// What an agent hears once its merge of `review` is in.
fn merged_answer(review: ReviewId, short: &str, subject: &str, ticket: Option<TaskId>) -> String {
    let done = ticket.map_or_default(|ticket| format!(" {ticket} is done."));
    format!("Review {review} is merged as {short}: {subject}.{done}")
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
    fn a_review_names_its_head_by_repo_and_branch_in_plain_errors() {
        let (wg, home) = (PathBuf::from("/work/wg"), Path::new("/home/genie"));
        let known = [wg.clone(), PathBuf::from("/work/other")];
        let branches = |_: &Path| vec!["main".to_owned(), "polish".to_owned()];
        let head = |repo: Option<&Path>, branch, stored, ticket_repo| {
            resolve_head((repo, branch), stored, ticket_repo, home, &known, branches)
        };
        let of = |branch: &str| Some(Head { repo: wg.clone(), branch: branch.into() });
        // Both given: from a home that isn't a repo.
        assert_eq!(head(Some(&wg), Some("polish"), None, None), Ok(of("polish")));
        // Neither: the folder's checkout, as before.
        assert_eq!(head(None, None, None, None), Ok(None));
        // An update keeps what was stored, whoever asks and whatever their folder has checked out.
        assert_eq!(head(None, None, Some((&wg, "polish")), None), Ok(of("polish")));
        // A branch alone is in its ticket's repo.
        assert_eq!(head(None, Some("polish"), None, Some(&wg)), Ok(of("polish")));
        // Errors.
        let err = |result: Result<Option<Head>, String>| result.unwrap_err();
        assert!(
            err(head(Some(Path::new("/nowhere")), Some("polish"), None, None))
                .contains("doesn't know the repo /nowhere")
        );
        assert!(err(head(Some(&wg), Some("gone"), None, None)).contains("There's no branch gone in /work/wg"));
        assert!(err(head(None, Some("polish"), None, None)).contains("doesn't know the repo /home/genie"));
        assert!(err(head(Some(&wg), None, None, None)).contains("Name the branch to review in /work/wg"));
        let other = PathBuf::from("/work/other");
        assert!(err(head(Some(&other), None, Some((&wg, "polish")), None)).contains("This review is of /work/wg"));
    }

    #[test]
    fn paths_are_relative_to_the_folder() {
        let folder = Path::new("/work/app");
        assert_eq!(relative(folder, "/work/app/src/a.rs"), "src/a.rs");
        assert_eq!(relative(folder, "./src/a.rs"), "src/a.rs");
        assert_eq!(relative(folder, "src/a.rs"), "src/a.rs");
    }

    #[test]
    fn a_request_pins_against_the_target_asked_for_until_its_review_is_pinned() {
        use ar_tasks::model::{PinState, ReviewSnapshot};
        let mut review = review(Party::operator());
        // New: the one asked for.
        assert_eq!(pin_target(None, Some("release")).as_deref(), Some("release"));
        // Its pin failed: asked again, the one asked for now, else the one asked for before.
        let failed = PinState {
            ask: 1,
            target: Some("nowhere".into()),
            branch: None,
            error: Some("No branch".into()),
            pinned: false,
        };
        review.request.pin = Some(failed);
        assert_eq!(pin_target(Some(&review), Some("release")).as_deref(), Some("release"));
        assert_eq!(pin_target(Some(&review), None).as_deref(), Some("nowhere"));
        // Even with what an older request pinned kept (or a legacy pin to the default branch).
        let snapshot = ReviewSnapshot {
            branch: Some("work".into()),
            base_branch: Some("main".into()),
            ..ReviewSnapshot::default()
        };
        review.request.snapshot = Some(snapshot);
        assert_eq!(pin_target(Some(&review), Some("release")).as_deref(), Some("release"));
        // Pinned, an update keeps the branch it merges into.
        review.request.pin =
            Some(PinState { ask: 1, target: Some("main".into()), branch: None, pinned: true, error: None });
        assert_eq!(pin_target(Some(&review), Some("release")).as_deref(), Some("main"));
        review.request.pin = None;
        assert_eq!(pin_target(Some(&review), None).as_deref(), Some("main"));
    }

    fn review(reviewer: Party) -> CodeReview {
        CodeReview {
            remote: None,
            id: ReviewId(4),
            title: "Check the greeting".to_owned(),
            repo: None,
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
