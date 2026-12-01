//! The chat with a coding agent: the conversation, and a message box below it
//! where files and images can be attached. Before the first message the box
//! shows in the middle; sending it moves the box down.

mod composer;
mod export;
mod header;
mod items;
mod links;
mod marks;
mod mention;
mod picker;
mod subagent;
mod tool;
mod tool_diff;

pub use items::activity_orb;
use items::{render_activity, render_item};

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, Context, Entity, FontWeight, ImageSource, IntoElement,
    ParentElement as _, Render, Styled as _, Subscription, Task, Window, div, ease_out_quint, px,
};
use gpui_component::input::{InputEvent, TextareaState};
use gpui_component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::agents;
use crate::clock::now;
use crate::ui::NewThread;
use crate::ui::files::{FilesPanel, Folder};
use crate::ui::sizes::{SizeExt as _, Text};
use crate::ui::workspace::Catalog;
use ar_agents::transcript::{Activity, Item, ToolStatus, Transcript};
use ar_agents::{AgentKind, Attachment, DetectedAgent, Event, ModelOption, PlanStep, Session, StartOptions};
use ar_store::threads::{ThreadMeta, ThreadState, title_from, worktree_name};
use ar_tools::mcp;

/// The width of the conversation and the message box.
const COLUMN: f32 = 760.;
/// The width of the file viewer beside the conversation.
const PANEL_WIDTH: f32 = 420.;
/// The corner radius of the message box.
const COMPOSER_RADIUS: f32 = 10.;
/// The corner radius of a tool call's card.
const TOOL_RADIUS: f32 = 6.;

/// An attachment of the message being written, with its preview if it's an image.
struct Pending {
    attachment: Attachment,
    preview: Option<ImageSource>,
}

/// What every thread shares: the agents, their models, and where the app
/// listens for the tool server it gives them.
#[derive(Clone)]
pub struct SharedContext {
    pub agents: Vec<DetectedAgent>,
    pub catalog: Entity<Catalog>,
    pub app_socket: Option<PathBuf>,
}

/// A thread to show: a new one, or one from an earlier run.
pub struct ThreadInit {
    pub id: String,
    pub meta: Option<ThreadMeta>,
    pub items: Vec<Item>,
    /// The thread's private folder for notes, drafts and intermediate files.
    pub scratch: PathBuf,
}

/// The thread changed in a way worth saving: a message was sent, the agent
/// gave its session id, or a turn ended.
#[derive(Debug, Clone, Copy)]
pub struct SaveThread;

impl gpui::EventEmitter<SaveThread> for ChatView {}

/// The agent moved to another folder, such as a worktree; `None` for the project's.
#[derive(Debug, Clone)]
pub struct MoveWorkspace(pub Option<PathBuf>);

impl gpui::EventEmitter<MoveWorkspace> for ChatView {}

impl gpui::EventEmitter<NewThread> for ChatView {}

/// One thread: a conversation with one agent, in one project.
pub struct ChatView {
    id: String,
    created: i64,
    agents: Vec<DetectedAgent>,
    /// The agent of the thread, among `agents`; fixed once it has started.
    active: usize,
    /// The model and effort picked for the thread, passed on when its session starts.
    model_choice: Option<String>,
    effort_choice: Option<String>,
    catalog: Entity<Catalog>,
    /// Where the app listens for the tool server it gives the agent, if it does.
    app_socket: Option<PathBuf>,
    /// Whether the thread was empty when it opened, so the message box starts in the middle.
    opened_empty: bool,
    cwd: PathBuf,
    /// The folder the thread works in, followed by its file viewer.
    folder: Entity<Folder>,
    panel: Entity<FilesPanel>,
    show_panel: bool,
    /// Whether the plan above the message box is folded away.
    plan_folded: bool,
    /// Whether the user asked to stop the turn, which then ends as stopped.
    stopping: bool,
    /// Whether the thread is marked done; a new message reopens it.
    done: bool,
    /// Whether a new thread starts in a new git worktree, which its agent makes.
    in_worktree: bool,
    /// The first item changed since the thread was last saved.
    unsaved_from: Option<usize>,
    scratch: PathBuf,
    attachments: Vec<Pending>,
    session: Option<Session>,
    transcript: Transcript,
    input: Entity<TextareaState>,
    /// The `@` picker, while a reference is being typed.
    mention: Option<mention::Mention>,
    /// Where the `@` is of a reference whose picker the user closed.
    mention_dismissed: Option<usize>,
    /// The items the user opened or closed, against how they start (see
    /// [`ChatView::is_open`]), such as a tool call's card.
    toggled: std::collections::HashSet<usize>,
    /// The tool calls whose whole output the user asked to see.
    full_output: std::collections::HashSet<usize>,
    /// What was just copied, such as a message, to show it did; and the task
    /// that forgets it after a moment.
    copied: Option<(String, Task<()>)>,
    folder_observer: Subscription,
    scroller: Entity<MessageScrollerState>,
    events_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ChatView {
    pub fn new(
        app: SharedContext,
        cwd: PathBuf,
        thread: ThreadInit,
        folder: Entity<Folder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let SharedContext { agents, catalog, app_socket } = app;
        let meta = thread.meta;
        let active =
            meta.as_ref().and_then(|meta| agents.iter().position(|agent| agent.kind == meta.agent)).unwrap_or_default();
        let placeholder = match agents.get(active) {
            Some(agent) => format!("Message {}", agent.kind.name()),
            None => String::new(),
        };
        let input =
            cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 12).submit_on_enter(true).placeholder(placeholder));
        let mut transcript = Transcript::restore(thread.items);
        transcript.session_id = meta.as_ref().and_then(|meta| meta.session_id.clone());
        transcript.plan = meta.as_ref().map_or_default(|meta| meta.plan.clone());
        // The conversation's items, then what the agent is doing.
        let count = transcript.items.len() + 1;
        let scroller = cx.new(|cx| MessageScrollerState::new(count, cx));
        let subscriptions = vec![cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            match event {
                InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
                // The send button follows whether there's something to send.
                InputEvent::Change => {
                    this.update_mention(cx);
                    cx.notify();
                }
                _ => {}
            }
        })];
        input.update(cx, |input, cx| input.focus(window, cx));
        // A test hook for screenshots, which can't type.
        #[cfg(debug_assertions)]
        if let Ok(message) = std::env::var("AR_TEST_MESSAGE")
            && transcript.items.is_empty()
        {
            cx.defer_in(window, move |this, window, cx| this.test_message(&message, window, cx));
        }
        let panel = cx.new(|cx| FilesPanel::new(folder.clone(), cx));
        // The workspace's files, for links to them and the `@` picker.
        folder.update(cx, Folder::index);
        let folder_observer = cx.observe(&folder, |this, _, cx| this.folder_changed(cx));
        // Redraw when the models arrive, for the model picker, and search
        // again when the commands do, for an open picker.
        let mut subscriptions = subscriptions;
        subscriptions.push(cx.observe(&catalog, |this, _, cx| {
            this.offers_changed(cx);
            cx.notify();
        }));
        Self {
            id: thread.id,
            created: meta.as_ref().map_or_else(now, |meta| meta.created),
            agents,
            active,
            model_choice: meta.as_ref().and_then(|meta| meta.model.clone()),
            effort_choice: meta.as_ref().and_then(|meta| meta.effort.clone()),
            catalog,
            app_socket,
            opened_empty: transcript.items.is_empty(),
            cwd,
            folder,
            panel,
            show_panel: false,
            plan_folded: false,
            stopping: false,
            done: meta.as_ref().is_some_and(|meta| meta.state == ThreadState::Done),
            in_worktree: false,
            unsaved_from: None,
            scratch: thread.scratch,
            attachments: Vec::new(),
            session: None,
            transcript,
            input,
            mention: None,
            mention_dismissed: None,
            toggled: std::collections::HashSet::new(),
            full_output: std::collections::HashSet::new(),
            copied: None,
            folder_observer,
            scroller,
            events_task: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The project folder the thread works in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn activity(&self) -> Option<Activity> {
        self.transcript.activity()
    }

    pub fn agent_kind(&self) -> Option<AgentKind> {
        self.agents.get(self.active).map(|agent| agent.kind)
    }

    /// The thread as its project's list shows it; `None` before its first message.
    pub fn meta(&self, cx: &App) -> Option<ThreadMeta> {
        let first = self.transcript.items.iter().find_map(|item| match item {
            Item::User { text, attachments } => {
                Some(if text.is_empty() { attachments.join(", ") } else { text.clone() })
            }
            _ => None,
        })?;
        Some(ThreadMeta {
            id: self.id.clone(),
            agent: self.agent_kind()?,
            title: title_from(&first),
            created: self.created,
            updated: now(),
            session_id: self.transcript.session_id.clone(),
            model: self.model_choice.clone(),
            effort: self.effort_choice.clone().or_else(|| self.transcript.effort.clone()),
            workspace: Some(self.folder.read(cx).path().to_path_buf()).filter(|folder| *folder != self.cwd),
            branch: self.folder.read(cx).info.branch.clone(),
            state: self.state(),
            plan: self.transcript.plan.clone(),
        })
    }

    /// Where the thread stands.
    pub fn state(&self) -> ThreadState {
        if self.done {
            return ThreadState::Done;
        }
        if self.transcript.busy {
            return ThreadState::Running;
        }
        match self.transcript.items.last() {
            Some(Item::Error { .. }) => ThreadState::Failed,
            Some(Item::Tool(tool)) if tool.status == ToolStatus::Interrupted => ThreadState::Interrupted,
            _ => ThreadState::Idle,
        }
    }

    /// The agent's plan for its work.
    pub fn plan(&self) -> &[PlanStep] {
        &self.transcript.plan
    }

    /// Marks the thread done, archiving it; a new message reopens it.
    pub fn mark_done(&mut self, cx: &mut Context<Self>) {
        if self.transcript.busy {
            return;
        }
        self.done = true;
        cx.emit(SaveThread);
        cx.notify();
    }

    /// The items changed since the thread was last saved, to save now.
    pub fn take_unsaved(&mut self) -> Vec<(usize, Item)> {
        let Some(first) = self.unsaved_from.take() else { return Vec::new() };
        self.transcript.items.iter().cloned().enumerate().skip(first).collect()
    }

    /// Sets the agent's plan, as it gave it through the app's tool.
    pub fn set_plan(&mut self, steps: Vec<PlanStep>, cx: &mut Context<Self>) {
        self.transcript.plan = steps;
        cx.emit(SaveThread);
        cx.notify();
    }

    /// Opens `path` in the file viewer, scrolled to `line`.
    pub fn reveal(&mut self, path: String, line: Option<u32>, cx: &mut Context<Self>) {
        self.show_panel = true;
        self.panel.update(cx, |panel, cx| panel.reveal(path, line, cx));
        cx.notify();
    }

    /// The folder the thread works in.
    pub fn workspace(&self, cx: &App) -> PathBuf {
        self.folder.read(cx).path().to_path_buf()
    }

    /// The branch the thread works on.
    pub fn branch(&self, cx: &App) -> Option<String> {
        self.folder.read(cx).info.branch.clone()
    }

    /// Follows the thread to the workspace `folder`.
    /// Moves the thread to `folder`, where its session says it works, if it's
    /// not there yet.
    fn follow_folder(&self, folder: &Path, cx: &mut Context<Self>) {
        let same =
            |a: &Path, b: &Path| a == b || a.canonicalize().is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b));
        if same(folder, self.folder.read(cx).path()) {
            return;
        }
        let project = same(folder, &self.cwd);
        cx.emit(MoveWorkspace((!project).then(|| folder.to_path_buf())));
    }

    pub fn set_folder(&mut self, folder: Entity<Folder>, cx: &mut Context<Self>) {
        self.panel.update(cx, |panel, cx| panel.set_folder(folder.clone(), cx));
        self.folder_observer = cx.observe(&folder, |this, _, cx| this.folder_changed(cx));
        self.folder = folder;
        self.folder_changed(cx);
        cx.notify();
    }

    /// The workspace changed: its files are read again when they changed,
    /// for links to them and the `@` picker.
    fn folder_changed(&mut self, cx: &mut Context<Self>) {
        self.folder.update(cx, Folder::index);
        self.files_read(cx);
        cx.notify();
    }

    /// The models the user can pick: the session's, or before it starts, the catalog's.
    fn models(&self, cx: &App) -> Vec<ModelOption> {
        if !self.transcript.models.is_empty() {
            return self.transcript.models.clone();
        }
        let kind = self.agent_kind();
        kind.and_then(|kind| self.catalog.read(cx).models.get(&kind).cloned()).unwrap_or_default()
    }

    /// The model the thread uses, or will use once it starts.
    fn current_model(&self, cx: &App) -> Option<ModelOption> {
        if self.session.is_some() && self.transcript.model.is_some() {
            return self.transcript.current_model().cloned();
        }
        let models = self.models(cx);
        if let Some(choice) = &self.model_choice {
            return models.into_iter().find(|option| &option.id == choice);
        }
        let default = self.agent_kind().and_then(|kind| self.catalog.read(cx).model.get(&kind).cloned())?;
        models.into_iter().find(|option| option.model.as_deref() == Some(default.as_str()) || option.id == default)
    }

    fn current_effort(&self, cx: &App) -> Option<String> {
        if self.session.is_some() && self.transcript.effort.is_some() {
            return self.transcript.effort.clone();
        }
        self.effort_choice
            .clone()
            .or_else(|| self.agent_kind().and_then(|kind| self.catalog.read(cx).effort.get(&kind).cloned()))
    }

    fn can_send(&self, cx: &App) -> bool {
        let empty = self.input.read(cx).value().trim().is_empty() && self.attachments.is_empty();
        !empty && !self.transcript.busy && !self.agents.is_empty()
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_send(cx) {
            return;
        }
        let text = self.input.read(cx).value().trim().to_owned();
        // A new message reopens a thread marked done.
        self.done = false;
        if self.session.is_none() && !self.start_session(&text, cx) {
            return;
        }
        let Some(session) = &self.session else { return };
        let attachments: Vec<Attachment> = self.attachments.drain(..).map(|pending| pending.attachment).collect();
        let sent = session.send(&text, &attachments);
        self.transcript.push_user(text, attachments.iter().map(Attachment::label).collect());
        let mut changed = self.transcript.items.len() - 1;
        if let Err(err) = sent {
            self.transcript.busy = false;
            changed = changed.min(self.push_error(format!("{err:#}")));
        }
        self.input.update(cx, |input, cx| input.clean(window, cx));
        self.changed(changed, cx);
        cx.emit(SaveThread);
    }

    /// Starts the session with the thread's agent, continuing the thread's
    /// earlier session if it has one; reports why it couldn't.
    /// Starts the thread's session, or resumes it; `message` is the one it
    /// starts with.
    fn start_session(&mut self, message: &str, cx: &mut Context<Self>) -> bool {
        let Some(agent) = self.agents.get(self.active) else { return false };
        // The app's tools for the agent: the workspace, its changes, and showing files.
        let tools = std::env::current_exe().ok().map(|program| {
            let folder = self.folder.read(cx).path().to_path_buf();
            mcp::server_command(&program, &folder, &self.id, self.app_socket.as_deref())
        });
        // The scratch pad is the thread's own, outside the repository.
        let _ = std::fs::create_dir_all(&self.scratch);
        let options = StartOptions {
            resume: self.transcript.session_id.clone(),
            model: self.model_choice.clone(),
            effort: self.effort_choice.clone(),
            mcp_servers: tools.map(|tools| (mcp::SERVER_NAME.to_owned(), tools)).into_iter().collect(),
            allowed_tools: mcp::TOOLS.iter().map(|tool| format!("mcp__{}__{tool}", mcp::SERVER_NAME)).collect(),
            system_prompt: Some(mcp::session_prompt(&self.folder.read(cx).info, &self.scratch)),
            extra_dirs: vec![self.scratch.clone()],
            worktree: (self.in_worktree && self.transcript.session_id.is_none())
                .then(|| worktree_name(&self.id, message)),
        };
        let Some(adapter) = agents::adapter(agent.kind) else {
            let changed = self.push_error(format!("Agent Hub can't run {} yet", agent.kind.name()));
            self.changed(changed, cx);
            return false;
        };
        match adapter.launch(agent, &self.cwd, &options) {
            Ok(session) => {
                let events = session.events();
                self.session = Some(session);
                self.events_task = Some(cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        let updated = this.update(cx, |this, cx| {
                            // The agent answers about its context once it's ready, and after each turn.
                            if let Event::WorkspaceChanged { folder } = &event {
                                cx.emit(MoveWorkspace(folder.clone()));
                            }
                            // A session started in a worktree, or resumed in one, works there.
                            if let Event::Started { folder: Some(folder), .. } = &event {
                                this.follow_folder(folder, cx);
                            }
                            // The agent's process ended; the next message resumes its session.
                            let exited = matches!(event, Event::Exited { .. });
                            let ready = matches!(event, Event::Models(_) | Event::TurnFinished { .. });
                            // Saved as it goes: a crash loses at most what the agent is writing.
                            let save = matches!(
                                event,
                                Event::Started { .. }
                                    | Event::TurnFinished { .. }
                                    | Event::Exited { .. }
                                    | Event::ToolCall { .. }
                                    | Event::ToolResult { .. }
                                    | Event::PermissionRequest(_)
                                    | Event::Plan(_)
                            );
                            let changed = match event {
                                Event::TurnFinished { .. } if std::mem::take(&mut this.stopping) => {
                                    Some(this.transcript.stopped())
                                }
                                event => this.transcript.apply(event),
                            };
                            // What the agent is doing comes after the items, and changes with every event.
                            this.changed(changed.unwrap_or(this.transcript.items.len()), cx);
                            if ready && let Some(session) = &this.session {
                                let _ = session.request_context_usage();
                            }
                            if save {
                                cx.emit(SaveThread);
                            }
                            if exited {
                                this.session = None;
                            }
                            this.add_hint();
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                }));
                true
            }
            Err(err) => {
                let changed = self.push_error(format!("{err:#}"));
                self.changed(changed, cx);
                false
            }
        }
    }

    fn push_error(&mut self, error: String) -> usize {
        self.transcript.items.push(Item::Error { text: error, hint: None });
        self.transcript.items.len() - 1
    }

    fn answer(&mut self, index: usize, allow: bool, cx: &mut Context<Self>) {
        let Some(request) = self.transcript.answer(index, allow) else { return };
        if let Some(session) = &self.session
            && let Err(err) = session.answer(&request, allow)
        {
            let changed = self.push_error(format!("{err:#}"));
            self.changed(changed, cx);
        }
        self.changed(index, cx);
    }

    /// Adds what to do to the latest error the agent reported, if its adapter knows.
    fn add_hint(&mut self) {
        let adapter = self.agent_kind().and_then(agents::adapter);
        if let (Some(adapter), Some(Item::Error { text, hint: hint @ None })) =
            (adapter, self.transcript.items.last_mut())
        {
            *hint = adapter.hint(text);
        }
    }

    /// Stops the agent's turn. The agent ends it with an error, which the
    /// thread shows as stopped instead.
    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        match session.interrupt() {
            Ok(()) => self.stopping = true,
            Err(err) => {
                let changed = self.push_error(format!("{err:#}"));
                self.changed(changed, cx);
            }
        }
    }

    fn set_model(&mut self, id: &str, cx: &mut Context<Self>) {
        self.model_choice = Some(id.to_owned());
        if let Some(session) = &self.session
            && session.set_model(id).is_ok()
        {
            let option = self.transcript.models.iter().find(|option| option.id == id);
            self.transcript.model =
                Some(option.and_then(|option| option.model.clone()).unwrap_or_else(|| id.to_owned()));
        }
        cx.notify();
    }

    fn set_effort(&mut self, effort: &str, cx: &mut Context<Self>) {
        self.effort_choice = Some(effort.to_owned());
        if let Some(session) = &self.session
            && session.set_effort(effort).is_ok()
        {
            self.transcript.effort = Some(effort.to_owned());
        }
        cx.notify();
    }

    /// Switches the thread to another of the agents, before its first message.
    fn select_agent(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == self.active || !self.transcript.items.is_empty() || self.session.is_some() {
            return;
        }
        self.active = index;
        self.model_choice = None;
        self.effort_choice = None;
        cx.notify();
    }

    /// Shows the items from `first` on, which were added or changed.
    fn changed(&mut self, first: usize, cx: &mut Context<Self>) {
        if first < self.transcript.items.len() {
            self.unsaved_from = Some(self.unsaved_from.map_or(first, |from| from.min(first)));
        }
        // The items, then what the agent is doing.
        let count = self.transcript.items.len() + 1;
        self.scroller.update(cx, |scroller, cx| {
            let known = scroller.item_count();
            if known < count {
                scroller.append(count - known, cx);
            }
            scroller.remeasure_items(first.min(known)..known.min(count), cx);
        });
        cx.notify();
    }
}

impl Render for ChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let body = if self.agents.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(div().text(Text::Lg, cx).font_weight(FontWeight::SEMIBOLD).child("No coding agents found"))
                .child(
                    div().text_color(theme.muted_foreground).child("Install Claude Code, then open Agent Hub again."),
                )
                .into_any_element()
        } else {
            // The conversation above the message box. Before the first message
            // a space below the box as tall as the conversation keeps it in the
            // middle; it shrinks away once the conversation starts.
            let started = !self.transcript.items.is_empty();
            let above = if started {
                let view = cx.entity();
                let cwd = self.cwd.clone();
                let scroller = MessageScroller::new("transcript", self.scroller.clone(), move |index, _, cx| {
                    let transcript = &view.read(cx).transcript;
                    match transcript.items.get(index).cloned() {
                        Some(item) => render_item(&item, index, &cwd, cx, &view),
                        None => render_activity(transcript.activity(), cx),
                    }
                });
                v_flex().child(div().flex_1().min_h_0().child(scroller))
            } else {
                v_flex().justify_end().items_center().pb_6().child(self.render_welcome(cx))
            };
            let space_below = div().flex_basis(px(0.)).flex_grow(1.);
            // A thread opened with its conversation starts with the box at the bottom.
            let space_below = if started && !self.opened_empty {
                div().into_any_element()
            } else if started {
                space_below
                    .with_animation(
                        "composer-moves-down",
                        Animation::new(Duration::from_millis(450)).with_easing(ease_out_quint()),
                        |space, delta| space.flex_grow(1. - delta),
                    )
                    .into_any_element()
            } else {
                space_below.into_any_element()
            };
            v_flex()
                .flex_1()
                .min_h_0()
                .child(above.flex_1().min_h_0())
                .child(self.render_composer(cx))
                .child(space_below)
                .into_any_element()
        };

        let panel = self.show_panel.then(|| div().w(px(PANEL_WIDTH)).flex_none().h_full().child(self.panel.clone()));
        v_flex().size_full().bg(theme.background).text_color(theme.foreground).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(body))
                .children(panel),
        )
    }
}

impl ChatView {
    /// Whether the item at `index` is open: as it starts (`opens`), unless
    /// the user toggled it.
    pub(super) fn is_open(&self, index: usize, opens: bool) -> bool {
        opens != self.toggled.contains(&index)
    }

    /// Opens or closes the item at `index`.
    pub(super) fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.toggled.remove(&index) {
            self.toggled.insert(index);
        }
        self.remeasure(index, cx);
    }

    /// Shows the whole output of the tool call at `index`.
    pub(super) fn show_full_output(&mut self, index: usize, cx: &mut Context<Self>) {
        self.full_output.insert(index);
        self.remeasure(index, cx);
    }

    pub(super) fn shows_full_output(&self, index: usize) -> bool {
        self.full_output.contains(&index)
    }

    /// Redraws the item at `index`, whose height changed but not its content.
    fn remeasure(&mut self, index: usize, cx: &mut Context<Self>) {
        self.scroller.update(cx, |scroller, cx| scroller.remeasure_items(index..index + 1, cx));
        cx.notify();
    }
}
