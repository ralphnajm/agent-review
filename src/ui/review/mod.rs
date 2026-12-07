//! Review requests at work: an agent's `request_review` call becomes a
//! review task for the operator, on the ticket the asking thread works on
//! (or one made for it), its thread waits for the answer, and the
//! operator's answer goes to the agent as its next message. The review is
//! answered on its own screen ([`screen`]), reached from its ticket.

mod screen;

use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext as _, Context, Entity, Hsla, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
};
use gpui_component::{ActiveTheme as _, h_flex};

pub use screen::{ReviewScreen, ScreenEvent};

use super::workspace::WorkspaceView;
use crate::reviews::ReviewEvent;
use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::model::{ReviewItem, TaskKind, Verdict};
use ar_tasks::{NewTask, Op, Role, Status, Task, TaskId, ThreadRef};

impl WorkspaceView {
    /// The tasks changed: the reviews follow, and the threads that wait for one.
    pub(crate) fn tasks_changed(&mut self, cx: &mut Context<Self>) {
        let reviews = self.reviews.clone();
        reviews.update(cx, |reviews, cx| reviews.sync(self.tasks.tasks(), cx));
        for runner in self.runners.values().cloned().collect::<Vec<_>>() {
            let awaiting = self.awaits_review(&runner, cx);
            runner.update(cx, |runner, cx| runner.set_awaiting_review(awaiting, cx));
        }
    }

    /// Whether `runner`'s agent asked for a review that isn't answered yet.
    pub(crate) fn awaits_review(&self, runner: &Entity<ThreadRunner>, cx: &App) -> bool {
        let runner = runner.read(cx);
        let thread = ThreadRef { project: runner.cwd().to_path_buf(), id: runner.id().to_owned() };
        let tasks = self.tasks.tasks();
        tasks.all().any(|task| {
            task.is_open()
                && matches!(task.kind, TaskKind::Review(_))
                && tasks.requester(task.id).as_ref() == Some(&thread)
        })
    }

    /// The agent of `caller` asks for a review: a review task for the
    /// operator, with the versions of its files kept to compare later ones
    /// with, attached to the thread. What the tool answers.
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
        if let TaskKind::Review(request) = &mut new.kind {
            for item in &mut request.items {
                if let ReviewItem::File { path, version, .. } = item {
                    *path = relative(&folder, path);
                    ar_repo::files::resolve(&folder, path).map_err(|err| format!("{err:#}"))?;
                    *version = self.reviews.read(cx).keep_version(&folder, path);
                }
            }
        }
        let applied = self.apply_task(role, Op::Create(new), cx).map_err(|err| err.to_string())?;
        let id = applied.created.ok_or("The review wasn't made")?;
        let attach = Op::Attach { id, thread: caller.clone(), executing: false };
        if let Err(err) = self.apply_task(&Role::App, attach, cx) {
            tracing::warn!("Couldn't attach thread {} to review {id}: {err}", caller.id);
        }
        let ticket = self.tasks.tasks().get(id).and_then(|review| review.parent);
        // A ticket made for the review: the thread now works on it.
        if let Some(ticket) = ticket.filter(|_| executed.is_none())
            && self.tasks.tasks().get(ticket).is_some_and(|ticket| ticket.threads.executing.is_none())
        {
            let attach = Op::Attach { id: ticket, thread: caller.clone(), executing: true };
            if let Err(err) = self.apply_task(&Role::App, attach, cx) {
                tracing::warn!("Couldn't attach thread {} to ticket {ticket}: {err}", caller.id);
            }
        }
        let on = ticket.map_or_default(|ticket| format!(" on {ticket}"));
        Ok(format!(
            "Review {id} is open for the operator{on}. End your turn now: their answer comes as your next message."
        ))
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

    /// The operator answered a review in a chat.
    pub(crate) fn answer_review(&mut self, event: &ReviewEvent, cx: &mut Context<Self>) {
        match self.tasks.answer(event.id, event.answer.clone()) {
            Ok(applied) => self.applied_task(&applied, cx),
            Err(err) => tracing::error!("Couldn't answer review {}: {err}", event.id),
        }
    }

    /// Opens review `id` on its own screen, in the main area, over what's
    /// shown; Back returns to it.
    pub(crate) fn open_review(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let tasks = self.tasks.tasks();
        let Some(review) = tasks.get(id).filter(|task| task.is_review()) else { return };
        let ticket = review.parent;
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
        let screen = cx.new(|cx| ReviewScreen::new(id, ticket, thread, reviews, &folder, window, cx));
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
            Some(_) => tasks.open_review_of(id).map(|review| review.id),
            None => None,
        }
    }
}

#[cfg(debug_assertions)]
impl WorkspaceView {
    /// A test hook for screenshots: `AR_TEST_REVIEW="title|summary|path:line,path"`
    /// makes the open thread's agent ask for a review of those files and
    /// opens it. With `AR_TEST_FOLLOW_UP=1` the operator first answers one
    /// with changes requested and a comment on the first file's line, and
    /// marks the second file reviewed; the review then follows up on it.
    pub(crate) fn test_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use ar_tasks::model::{LineComment, ReviewAnswer, ReviewRequest};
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
        let review = |previous| NewTask {
            title: title.to_owned(),
            kind: TaskKind::Review(ReviewRequest {
                summary: summary.to_owned(),
                items: items.clone(),
                previous,
                ..ReviewRequest::default()
            }),
            assignee: ar_tasks::Assignee::Operator,
            ready: true,
            ..NewTask::default()
        };
        // `AR_TEST_PREVIOUS=t2`: it follows up on that review.
        let mut previous = std::env::var("AR_TEST_PREVIOUS").ok().and_then(|id| id.parse().ok());
        if std::env::var("AR_TEST_FOLLOW_UP").is_ok_and(|value| value == "1") {
            let Ok(text) = self.request_review(&role, &caller, review(None), cx) else { return };
            let Some(first) = crate::reviews::review_id(&text) else { return };
            Self::push_test_review(&runner, &text, cx);
            let folder = runner.read(cx).folder().read(cx).path().to_path_buf();
            if let Some(ReviewItem::File { path, .. }) = items.get(1) {
                self.reviews.update(cx, |reviews, cx| reviews.set_reviewed(first, &folder, path, true, cx));
            }
            let comment = items.first().and_then(|item| match item {
                ReviewItem::File { path, line, .. } => Some(LineComment {
                    path: path.clone(),
                    line: line.or(Some(1)),
                    end_line: None,
                    old_side: false,
                    text: "Handle the empty list here too.".to_owned(),
                    from: None,
                }),
                _ => None,
            });
            let answer = ReviewAnswer {
                verdict: Verdict::ChangesRequested,
                comment: Some("Close; one case is missing.".to_owned()),
                line_comments: comment.into_iter().collect(),
            };
            self.answer_review(&ReviewEvent { id: first, answer }, cx);
            previous = Some(first);
        }
        match self.request_review(&role, &caller, review(previous), cx) {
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

/// Where review `task` stands, as a chip: open, approved, changes
/// requested, or cancelled.
pub(crate) fn status_chip(task: &Task, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let answer = match &task.kind {
        TaskKind::Review(request) => request.answer.as_ref().map(|answer| &answer.verdict),
        TaskKind::Work => None,
    };
    let (glyph, label, color): (IconName, SharedString, Hsla) = match (task.status, answer) {
        (Status::Cancelled, _) => (IconName::CircleX, "Cancelled".into(), theme.muted_foreground),
        (_, Some(Verdict::Approved)) => (IconName::CircleCheck, "Approved".into(), theme.success),
        (_, Some(Verdict::ChangesRequested)) => (IconName::MessageSquare, "Changes requested".into(), theme.warning),
        (_, Some(Verdict::Chose(choice))) => (IconName::CircleCheck, choice.clone().into(), theme.success),
        _ => (IconName::Eye, "Open".into(), theme.primary),
    };
    h_flex()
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
