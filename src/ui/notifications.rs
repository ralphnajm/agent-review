//! Unseen thread activity and desktop notifications. Requests and task
//! updates notify the operator when they need to hear about them. Ordinary
//! turns mark the thread unread for its participants.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use gpui::{App, AppContext as _, Context, IntoElement, Styled as _, Window, div, px};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, WindowExt as _};

use ar_agents::Prompt;
use ar_agents::delivery::{BotNotice, NoticeKind, Origin};
use ar_agents::transcript::{Item, ToolStatus};
use ar_store::threads::Participants;
use ar_tasks::{Actor, Party, ReviewId, Status, Task, TaskId, Tasks, ThreadRef, sync::ThreadEvent};

use super::board::Rail;
use super::workspace::WorkspaceView;
use crate::runner::ThreadRunner;

/// Shows `note` in the window the user is in, for code that has no window of its
/// own at hand; it appears once the update in progress is done.
pub(super) fn toast(note: Notification, cx: &mut App) {
    cx.defer(move |cx| {
        let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else { return };
        let _ = window.update(cx, |_, window, cx| window.push_notification(note, cx));
    });
}

pub(super) fn unread_dot(cx: &App) -> impl IntoElement {
    div().size(px(6.)).flex_none().rounded_full().bg(cx.theme().primary)
}

fn thread_unread(repo: &Path, id: &str) -> bool {
    super::places::store().read(|state| state.unread_threads.get(repo).is_some_and(|ids| ids.contains(id)))
}

fn unread_for_user(participants: Option<&Participants>, unread: bool) -> bool {
    unread && participants.is_some_and(Participants::has_operator)
}

/// What a desktop notification opens when it's clicked.
enum Opens {
    Thread(ThreadRef),
    Task(TaskId),
    Review(ReviewId),
}

/// The tasks waiting on the operator for a request of their own: assigned
/// to them, in review with them as reviewer, or a comment mentioning them.
/// Not those whose thread failed or stopped, which don't notify, unless a
/// comment asks them something too.
pub(super) fn operator_requests(tasks: &Tasks) -> BTreeSet<TaskId> {
    tasks
        .waiting_on_operator(|_| false)
        .iter()
        .filter(|task| !task.idle || task.asked.contains(&Party::operator()))
        .map(|task| task.id)
        .collect()
}

/// The reviews on no ticket that wait on the operator: those on tickets
/// wait through their ticket ([`operator_requests`]).
pub(super) fn operator_reviews(tasks: &Tasks) -> BTreeSet<ReviewId> {
    tasks.thread_reviews_waiting_on_operator().iter().map(|review| review.id).collect()
}

/// The tasks among `now` that weren't among `before`, and so newly wait on the
/// operator, but for those the operator put there themselves (`by_operator`).
pub(super) fn new_requests(
    before: &BTreeSet<TaskId>,
    now: &BTreeSet<TaskId>,
    by_operator: impl Fn(TaskId) -> bool,
) -> Vec<TaskId> {
    now.difference(before).copied().filter(|id| !by_operator(*id)).collect()
}

/// Why `task` waits on the operator, in its notification.
fn task_reason(task: &Task) -> &'static str {
    let asked = task.asked.contains(&Party::operator());
    match task.status {
        Status::Blocked if !task.answered().is_empty() => "Blocked: answered",
        Status::Blocked if asked => "Blocked: waiting on you",
        _ if asked => "Mentioned you",
        Status::InReview => "Waiting for your review",
        _ => "Assigned to you",
    }
}

/// What the agent asks in a prompt, in its notification.
fn prompt_reason(prompt: Option<&Prompt>) -> &'static str {
    match prompt {
        Some(Prompt::Questions { .. }) => "The agent has a question",
        Some(Prompt::Plan { .. }) => "The agent is waiting for plan approval",
        None => "The agent is waiting for permission",
    }
}

impl WorkspaceView {
    /// Who takes part in thread `id` of `repo`, as its runner or its saved record has it.
    pub(super) fn thread_participants<'a>(&'a self, repo: &Path, id: &str, cx: &'a App) -> Option<&'a Participants> {
        self.runners
            .get(id)
            .map(|runner| runner.read(cx).participants())
            .or_else(|| self.workspace.thread(repo, id).map(|meta| &meta.participants))
    }

    pub(super) fn thread_unread_for_user(&self, repo: &Path, id: &str, cx: &App) -> bool {
        unread_for_user(self.thread_participants(repo, id, cx), thread_unread(repo, id))
    }

    pub(super) fn conversation_rail_count(&self, cx: &App) -> usize {
        let (chats, bots) = super::places::store().read(|state| {
            let mut chats = 0;
            let mut bots = 0;
            for (repo, ids) in &state.unread_threads {
                for id in ids {
                    if !unread_for_user(self.thread_participants(repo, id, cx), true) {
                        continue;
                    }
                    if self.bot_of_thread(id).is_some() || self.bot_starting(repo, id).is_some() {
                        bots += 1;
                    } else if self.workspace.has_chats(repo) {
                        chats += 1;
                    }
                }
            }
            (chats, bots)
        });
        chats + if bots > 0 { bots } else { self.bots_needing_operator(cx) }
    }

    pub(super) fn visible_chat(&self) -> Option<&gpui::Entity<super::chat::ChatView>> {
        if self.rail() != Rail::Conversations || self.sidebar.history_open {
            return None;
        }
        if !self.bot_side() {
            return self.repo_settings.is_none().then(|| self.active_chat()).flatten();
        }
        if self.bot_form.is_some() || self.bot_settings.is_some() {
            return None;
        }
        let bot = self.open_bot_id.as_ref().and_then(|id| self.bots.iter().find(|bot| &bot.id == id))?;
        self.chats.get(self.open_worker.as_ref().map_or(&bot.thread, |thread| &thread.id))
    }

    fn visible_thread<'a>(&'a self, cx: &'a App) -> Option<&'a ThreadRunner> {
        Some(self.visible_chat()?.read(cx).runner().read(cx))
    }

    pub(super) fn clear_visible_unread(&self, cx: &App) {
        let Some(thread) = self.visible_thread(cx) else { return };
        if thread_unread(thread.cwd(), thread.id()) {
            super::places::store().update(|state| {
                if let Some(ids) = state.unread_threads.get_mut(thread.cwd()) {
                    ids.remove(thread.id());
                    if ids.is_empty() {
                        state.unread_threads.remove(thread.cwd());
                    }
                }
            });
        }
    }

    pub(super) fn thread_prompt(
        &mut self,
        runner: &gpui::Entity<ThreadRunner>,
        index: usize,
        requests: &mut HashMap<usize, String>,
        cx: &mut Context<Self>,
    ) {
        let entity = runner;
        let runner = runner.read(cx);
        let Some(Item::Tool(tool)) = runner.transcript.items.get(index) else {
            requests.retain(|at, _| *at < runner.transcript.items.len());
            return;
        };
        let ToolStatus::Asking(request) = &tool.status else {
            requests.remove(&index);
            return;
        };
        if requests.get(&index) == Some(&request.id) {
            return;
        }
        requests.insert(index, request.id.clone());
        let request = request.clone();
        let thread = ThreadRef { repo: runner.cwd().into(), id: runner.id().into() };
        self.tell_request(entity, &thread, &request, cx);
    }

    pub(super) fn tell_request(
        &mut self,
        runner: &gpui::Entity<ThreadRunner>,
        thread: &ThreadRef,
        request: &ar_agents::PermissionRequest,
        cx: &mut Context<Self>,
    ) {
        let reason = prompt_reason(request.prompt.as_ref());
        // A ticket's plan is kept on the ticket as it's asked about.
        self.plan_requested(thread, request, cx);
        let bot_thread = self.route_request(runner, thread, request, cx);
        self.mark_unread(thread, cx);
        if bot_thread.is_none() && !self.thread_visible(thread, cx) {
            let title = self.thread_title(thread);
            self.desktop_notify(title, reason.to_owned(), Opens::Thread(thread.clone()), cx);
        }
        self.thread_asking(thread, bot_thread.as_deref(), cx);
    }

    /// Marks `thread` unread when its turn ended, failed or stopped
    /// unexpectedly; that's no desktop notification.
    pub(super) fn thread_event_unread(&mut self, thread: &ThreadRef, event: &ThreadEvent, cx: &mut Context<Self>) {
        let unread = match event {
            ThreadEvent::TurnEnded { .. } | ThreadEvent::Failed { .. } => true,
            ThreadEvent::Interrupted => self
                .runners
                .get(&thread.id)
                .is_some_and(|runner| matches!(runner.read(cx).transcript.items.last(), Some(Item::Error { .. }))),
            _ => false,
        };
        if unread {
            self.mark_unread(thread, cx);
        }
    }

    /// Tells the operator the agent of `thread` stopped without completing
    /// its task: the thread is unread, and the task newly needs them.
    pub(super) fn notify_stalled(&mut self, thread: &ThreadRef, cx: &mut Context<Self>) {
        self.mark_unread(thread, cx);
        let Some(task) = self.tasks.tasks().executed_by(thread) else { return };
        self.notify_task(task.id, "The agent stopped without completing it", cx);
    }

    pub(super) fn notify_task(&mut self, id: TaskId, reason: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(task) = self.tasks.tasks().get(id)
            && !self.task_visible(id)
        {
            self.desktop_notify(format!("{id}: {}", task.title), reason.into(), Opens::Task(id), cx);
        }
    }

    /// Tells the operator about review `id` with `reason`, unless they're looking at it.
    pub(super) fn notify_review(&mut self, id: ReviewId, reason: impl Into<String>, cx: &mut Context<Self>) {
        let beside = self.visible_chat().and_then(|chat| chat.read(cx).review().cloned());
        let shown = self.review_screen.iter().chain(beside.iter()).any(|screen| screen.read(cx).id == id);
        if let Some(review) = self.tasks.tasks().review(id)
            && !shown
        {
            let title = format!("Review {id}: {}", review.title);
            self.desktop_notify(title, reason.into(), Opens::Review(id), cx);
        }
    }

    /// Why review `id` waits on the operator, when someone asked them: who
    /// added them as a reviewer, and what they said.
    fn asked_to_review(&self, id: ReviewId) -> Option<String> {
        let review = self.tasks.tasks().review(id)?;
        let reviewer = review.reviewer(&Party::operator())?;
        let by = self.actor_name(reviewer.added_by.as_ref()?);
        Some(match &reviewer.note {
            Some(note) => format!("{by} asks you to review: {note}"),
            None => format!("{by} asks you to review"),
        })
    }

    fn thread_visible(&self, thread: &ThreadRef, cx: &App) -> bool {
        self.visible_thread(cx).is_some_and(|runner| runner.cwd() == thread.repo && runner.id() == thread.id)
    }

    /// Records new activity for participating operators when the thread is out of view.
    fn mark_unread(&self, thread: &ThreadRef, cx: &mut Context<Self>) {
        if self.thread_visible(thread, cx)
            || !unread_for_user(self.thread_participants(&thread.repo, &thread.id, cx), true)
        {
            return;
        }
        super::places::store().update(|state| {
            state.unread_threads.entry(thread.repo.clone()).or_default().insert(thread.id.clone());
        });
        cx.notify();
    }

    fn thread_title(&self, thread: &ThreadRef) -> String {
        self.workspace
            .thread(&thread.repo, &thread.id)
            .map_or_else(|| "Agent Hub".to_owned(), |meta| meta.title.clone())
    }

    /// The tasks changed: those that newly wait on the operator, for a request
    /// of their own and not of the operator's making, each get a notification,
    /// unless the user is looking at it. Once each: those waiting as the app
    /// starts are where it begins.
    pub(super) fn notify_task_requests(&mut self, cx: &mut Context<Self>) {
        let reviews = operator_reviews(self.tasks.tasks());
        if reviews != self.operator_reviews {
            let new: Vec<ReviewId> = reviews.difference(&self.operator_reviews).copied().collect();
            self.operator_reviews = reviews;
            for id in new {
                let reason = self.asked_to_review(id).unwrap_or_else(|| "Review requested".to_owned());
                self.notify_review(id, reason, cx);
            }
        }
        let now = operator_requests(self.tasks.tasks());
        if now == self.operator_requests {
            return;
        }
        let new = new_requests(&self.operator_requests, &now, |id| {
            // Who changed it last: the operator needs no telling of what they did.
            self.tasks.history(id).last().is_some_and(|entry| entry.actor == Actor::Operator)
        });
        self.operator_requests = now;
        for id in new {
            if self.task_visible(id) {
                continue;
            }
            let Some(task) = self.tasks.tasks().get(id) else { continue };
            let title = format!("{id}: {}", task.title);
            let reason = match self.open_review_of(id) {
                Some(review) => self.asked_to_review(review).unwrap_or_else(|| "Review requested".to_owned()),
                None => task_reason(task).to_owned(),
            };
            self.desktop_notify(title, reason, Opens::Task(id), cx);
        }
    }

    /// Tells each bot of the tickets newly assigned to it by someone else, as
    /// the operator is of theirs: from what the tasks hold, whichever way
    /// they came to.
    pub(super) fn notify_bot_assignments(&mut self, cx: &mut Context<Self>) {
        let now = ar_tasks::sync::bot_assignments(self.tasks.tasks());
        if now == self.bot_assignments {
            return;
        }
        let new = ar_tasks::sync::new_bot_assignments(&self.bot_assignments, &now, |id| self.tasks.history(id));
        self.bot_assignments = now;
        for (id, bot, by) in new {
            let Some(task) = self.tasks.tasks().get(id) else { continue };
            let by = match &by {
                Actor::Bot { id } => self.bot_name(id),
                Actor::Operator => "the operator".to_owned(),
                Actor::Person { id } => self.party_name(&Party::Person { id: id.clone() }),
                Actor::Agent { thread } => format!("the agent of thread {}", thread.id),
                Actor::App => "Agent Hub".to_owned(),
                Actor::Host { host } => host.label().to_owned(),
            };
            let text = ar_tasks::sync::assigned_notice(task, &by);
            let card = self.task_card(id, text.clone());
            let notice =
                BotNotice { group: id.to_string(), origin: Origin::Task, card, kind: NoticeKind::Assigned(text) };
            self.queue_bot_notice(&bot, notice, cx);
        }
    }

    /// Whether the user is looking at task `id`'s page.
    fn task_visible(&self, id: TaskId) -> bool {
        self.rail() == Rail::Tasks && self.task_page_open() == Some(id)
    }

    /// Shows a desktop notification, if the settings have them, which opens
    /// what it's about when clicked.
    fn desktop_notify(&mut self, title: String, reason: String, opens: Opens, cx: &mut Context<Self>) {
        if !super::settings::store().read(|settings| settings.general.desktop_notifications) {
            return;
        }
        tracing::info!("Desktop notification: {title}: {reason}");
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let opened = cx.background_spawn(desktop_notification(title, reason)).await;
            if opened {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| match opens {
                        Opens::Thread(thread) => this.open_notification(thread, window, cx),
                        Opens::Task(id) => {
                            // A ticket with a review requested opens on the review.
                            match this.open_review_of(id) {
                                Some(review) => this.show_review(review, window, cx),
                                None => this.select_task(id, window, cx),
                            }
                            cx.activate(true);
                            window.activate_window();
                        }
                        Opens::Review(id) => {
                            this.show_review(id, window, cx);
                            cx.activate(true);
                            window.activate_window();
                        }
                    });
                });
            }
        })
        .detach();
    }

    fn open_notification(&mut self, thread: ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_linked_thread(thread, window, cx) {
            cx.activate(true);
            window.activate_window();
        }
    }

    pub(crate) fn open_linked_thread(
        &mut self,
        thread: ThreadRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.rail() == Rail::Conversations
            && self.bot_side()
            && let Some(bot) = self.bot_starting(&thread.repo, &thread.id)
        {
            let id = bot.id.clone();
            self.open_bot_worker(&id, thread, window, cx);
        } else if let Some(bot) = self.bot_of_thread(&thread.id) {
            let id = bot.id.clone();
            self.open_bot(&id, window, cx);
        } else if self.workspace.has_chats(&thread.repo) {
            self.open_thread(&thread.repo, &thread.id, window, cx);
        } else if let Some(bot) = self.bot_starting(&thread.repo, &thread.id) {
            let id = bot.id.clone();
            self.open_bot_worker(&id, thread, window, cx);
        } else {
            return false;
        }
        true
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn desktop_notification(title: String, reason: String) -> bool {
    use notify_rust::{Hint, Notification, get_capabilities};

    let actions = get_capabilities().is_ok_and(|caps| caps.iter().any(|cap| cap == "actions"));
    let mut notification = Notification::new();
    notification
        .appname("Agent Hub")
        .summary(&title)
        .body(&reason)
        .icon("io.github.ralphnajm.AgentHub")
        .hint(Hint::DesktopEntry("io.github.ralphnajm.AgentHub".into()));
    if actions {
        notification.action("default", "Open thread");
    }
    match notification.show_async().await {
        Ok(handle) if actions => {
            let opened = std::sync::atomic::AtomicBool::new(false);
            handle
                .wait_for_action_async(|action| {
                    opened.store(action.is_default_action(), std::sync::atomic::Ordering::Relaxed);
                })
                .await;
            opened.into_inner()
        }
        Ok(_) => false,
        Err(err) => {
            tracing::debug!("Couldn't show desktop notification: {err}");
            false
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
async fn desktop_notification(title: String, reason: String) -> bool {
    // The native notification APIs wait for user input synchronously.
    let (send, receive) = async_channel::bounded(1);
    let started = std::thread::Builder::new().name("desktop-notification".into()).spawn(move || {
        let opened = match notify_rust::Notification::new().appname("Agent Hub").summary(&title).body(&reason).show() {
            Ok(handle) => {
                let mut opened = false;
                let result = handle.wait_for_response(|action: &notify_rust::NotificationResponse| {
                    opened = action.is_default_action();
                });
                if let Err(err) = result {
                    tracing::debug!("Couldn't receive desktop notification action: {err}");
                }
                opened
            }
            Err(err) => {
                tracing::debug!("Couldn't show desktop notification: {err}");
                false
            }
        };
        let _ = send.try_send(opened);
    });
    started.is_ok() && receive.recv().await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ar_agents::AgentKind;
    use ar_store::threads::Participant;
    use ar_tasks::{Assignee, NewTask, Op, Role};

    use super::*;

    fn worker() -> ThreadRef {
        ThreadRef { repo: PathBuf::from("/work/app"), id: "worker".into() }
    }

    fn create(tasks: &mut Tasks, role: &Role, title: &str, assignee: Assignee) -> TaskId {
        let new =
            NewTask { title: title.into(), repo: Some(worker().repo), assignee, ready: true, ..NewTask::default() };
        tasks.apply(role, Op::Create(new), 1).unwrap().created.unwrap()
    }

    #[test]
    fn only_threads_the_operator_participates_in_are_unread_for_them() {
        let chat = Participants::started_by(Participant::Operator);
        let mut bot_home = chat.clone();
        let bot = Participant::Bot("hubie".into());
        bot_home.join(bot.clone());
        let mut worker = Participants::started_by(bot);

        assert!(unread_for_user(Some(&chat), true));
        assert!(unread_for_user(Some(&bot_home), true));
        assert!(!unread_for_user(Some(&worker), true));
        worker.join(Participant::Operator);
        assert!(unread_for_user(Some(&worker), true));
        assert!(!unread_for_user(Some(&worker), false));
        assert!(!unread_for_user(None, true));
    }

    #[test]
    fn only_a_participating_operator_is_asked_in_a_thread() {
        let chat = Participants::started_by(Participant::Operator);
        let mut for_bot = Participants::started_by(Participant::Bot("hubie".into()));
        assert!(chat.has_operator());
        // A bot's worker asks its bot, until the operator writes in it or answers it.
        assert!(!for_bot.has_operator());
        assert_eq!(for_bot.bot(), Some("hubie"));
        for_bot.join(Participant::Operator);
        assert!(for_bot.has_operator());
        assert_eq!(prompt_reason(None), "The agent is waiting for permission");
    }

    #[test]
    fn a_task_notifies_once_when_it_newly_waits_on_the_operator() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "hubie".into() };
        let new = NewTask {
            title: "Work".into(),
            repo: Some(worker().repo),
            agent: Some(ar_tasks::AgentSpec { kind: AgentKind::Claude, model: None, effort: None }),
            ..NewTask::default()
        };
        let work = tasks.apply(&Role::Operator, Op::Create(new), 1).unwrap().created.unwrap();
        tasks.apply(&Role::App, Op::Start { id: work, thread: worker() }, 2).unwrap();
        let before = operator_requests(&tasks);
        assert!(before.is_empty());
        // Its thread failing waits on the operator in the app, but isn't a request to notify.
        assert_eq!(tasks.waiting_on_operator(|_| true).len(), 1);

        // The agent hands its work in for the operator's review; a bot gives them a task.
        let agent = Role::Agent { thread: worker() };
        tasks.apply(&agent, Op::SetStatus { id: work, status: Status::InReview, comment: None }, 3).unwrap();
        let theirs = create(&mut tasks, &bot, "For you", Assignee::operator());
        let now = operator_requests(&tasks);
        assert_eq!(new_requests(&before, &now, |_| false), [work, theirs]);
        assert_eq!(task_reason(tasks.get(work).unwrap()), "Waiting for your review");
        assert_eq!(task_reason(tasks.get(theirs).unwrap()), "Assigned to you");
        // Drawn again, or the app restarted with them waiting: nothing new.
        assert_eq!(new_requests(&now, &operator_requests(&tasks), |_| false), []);

        // What the operator did themselves isn't news to them.
        let mine = create(&mut tasks, &Role::Operator, "Mine", Assignee::operator());
        assert_eq!(new_requests(&now, &operator_requests(&tasks), |id| id == mine), []);
    }

    #[test]
    fn a_mention_notifies_even_when_the_agent_is_idle() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "hubie".into() };
        let work = create(&mut tasks, &bot, "Work", Assignee::Bot { id: "hubie".into() });
        tasks.apply(&Role::App, Op::SetIdle { id: work, idle: true }, 2).unwrap();
        let before = operator_requests(&tasks);
        let text = format!("Which key, {}?", ar_tasks::mentions::link(&Party::operator(), "You"));
        tasks.apply(&bot, Op::Comment { id: work, text }, 3).unwrap();
        let now = operator_requests(&tasks);
        assert_eq!(new_requests(&before, &now, |_| false), [work]);
        assert_eq!(task_reason(tasks.get(work).unwrap()), "Mentioned you");
    }
}
