//! The chat with a coding agent: the conversation, and a message box below it
//! where files and images can be attached. Before the first message the box
//! shows in the middle; sending it moves the box down.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, ClipboardEntry, Context, Entity, ExternalPaths, FontWeight,
    ImageFormat, ImageSource, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, ease_out_quint, img,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::hover_card::HoverCard;
use gpui_component::input::{InputEvent, Paste, Textarea, TextareaState};
use gpui_component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_component::popover::Popover;
use gpui_component::progress::{Progress, ProgressCircle};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};

use crate::agents;
use crate::clock::now;
use crate::ui::NewThread;
use crate::ui::assets::agent_icon;
use crate::ui::beam::beam;
use crate::ui::files::{FilesPanel, Folder};
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::Catalog;
use ar_agents::transcript::{
    Activity, Item, Tool, ToolStatus, Transcript, pasted_paths, percent_label, relative_paths, tokens_label,
};
use ar_agents::{
    AgentKind, Attachment, ContextKind, ContextUsage, DetectedAgent, Event, Image, ModelOption, PlanStep, Readiness,
    Session, StartOptions, StepStatus, ToolKind,
};
use ar_orbs::{OrbSize, OrbState};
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
                InputEvent::Change => cx.notify(),
                _ => {}
            }
        })];
        input.update(cx, |input, cx| input.focus(window, cx));
        let panel = cx.new(|cx| FilesPanel::new(folder.clone(), cx));
        // Redraw when the models arrive, for the model picker.
        let mut subscriptions = subscriptions;
        subscriptions.push(cx.observe(&catalog, |_, _, cx| cx.notify()));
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
        self.folder = folder;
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
            let changed = self.push_error(format!("Agent Review can't run {} yet", agent.kind.name()));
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

    fn attach_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            if self.attachments.iter().any(|pending| pending.attachment == Attachment::Path(path.clone())) {
                continue;
            }
            let is_image = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.to_ascii_lowercase().as_str()));
            let preview = is_image.then(|| ImageSource::from(path.clone()));
            self.attachments.push(Pending { attachment: Attachment::Path(path), preview });
        }
        cx.notify();
    }

    fn pick_files(cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
        })
        .detach();
    }

    /// Attaches the images and files on the clipboard; leaves other pastes to the message box.
    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        let mut images = Vec::new();
        let mut paths = Vec::new();
        for entry in &item.entries {
            match entry {
                ClipboardEntry::Image(image) => {
                    if let Some(media_type) = media_type(image.format) {
                        images.push((Image { media_type, data: image.bytes.clone() }, Arc::new(image.clone())));
                    }
                }
                ClipboardEntry::ExternalPaths(external) => paths.extend(external.paths().iter().cloned()),
                ClipboardEntry::String(text) => paths.extend(pasted_paths(text.text()).unwrap_or_default()),
            }
        }
        if images.is_empty() && paths.is_empty() {
            return;
        }
        cx.stop_propagation();
        for (image, preview) in images {
            self.attachments.push(Pending { attachment: Attachment::Image(image), preview: Some(preview.into()) });
        }
        self.attach_paths(paths, cx);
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

fn render_item(item: &Item, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> gpui::AnyElement {
    let theme = cx.theme();
    // The conversation reads at the size of the message box.
    let row = div().w_full().max_w(px(COLUMN)).mx_auto().px_4().py_1p5().text(Text::Base, cx);
    match item {
        Item::User { text, attachments } => row
            .child(
                v_flex()
                    .items_end()
                    .gap_1p5()
                    .when(!attachments.is_empty(), |this| {
                        this.child(h_flex().flex_wrap().justify_end().gap_1p5().children(attachments.iter().map(
                            |label| {
                                h_flex()
                                    .gap_1()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border)
                                    .text(Text::Sm, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(icon(IconName::Paperclip, IconSize::Sm))
                                    .child(SharedString::from(label.clone()))
                            },
                        )))
                    })
                    .when(!text.is_empty(), |this| {
                        this.child(
                            div()
                                .max_w(px(600.))
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(theme.secondary)
                                .text_color(theme.secondary_foreground)
                                .child(SharedString::from(text.clone())),
                        )
                    }),
            )
            .into_any_element(),
        Item::Agent { text } => {
            row.child(TextView::markdown(("agent", index), SharedString::from(text.clone()))).into_any_element()
        }
        Item::Tool(tool) => row.child(render_tool(tool, index, cwd, cx, view)).into_any_element(),
        Item::Notice { text } => row
            .child(
                h_flex()
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(icon(IconName::Square, IconSize::Sm))
                    .child(SharedString::from(text.clone())),
            )
            .into_any_element(),
        Item::Error { text: error, hint } => row
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(TOOL_RADIUS))
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .text(Text::Sm, cx)
                    .child(div().pt_0p5().child(icon(IconName::CircleAlert, IconSize::Md).text_color(theme.danger)))
                    .child(v_flex().min_w_0().gap_1().child(SharedString::from(error.clone())).when_some(
                        hint.clone(),
                        |this, hint| {
                            this.child(div().text_color(theme.muted_foreground).child(SharedString::from(hint)))
                        },
                    )),
            )
            .into_any_element(),
    }
}

fn render_tool(tool: &Tool, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> impl IntoElement {
    let theme = cx.theme();
    let (glyph, status, color) = match &tool.status {
        ToolStatus::Asking(_) => (IconName::TriangleAlert, "Asks to run", theme.warning),
        ToolStatus::Running => (IconName::Check, "Running", theme.muted_foreground),
        ToolStatus::Done => (IconName::Check, "Ran", theme.muted_foreground),
        ToolStatus::Failed => (IconName::CircleX, "Failed", theme.danger),
        ToolStatus::Denied => (IconName::Ban, "Denied", theme.muted_foreground),
        ToolStatus::Interrupted => (IconName::CircleX, "Stopped", theme.muted_foreground),
    };
    let asking = matches!(tool.status, ToolStatus::Asking(_));
    let mark = if tool.status == ToolStatus::Running {
        orb(("tool-orb", index), activity_orb(Activity::Tool(tool.kind)).0, OrbSize::Small)
            .tint(theme.primary)
            .into_any_element()
    } else {
        icon(glyph, IconSize::Md).text_color(color).into_any_element()
    };
    v_flex()
        .relative()
        .gap_1p5()
        .px_3()
        .py_2()
        .rounded(px(TOOL_RADIUS))
        .border_1()
        .border_color(if asking { theme.warning } else { theme.border })
        .text(Text::Sm, cx)
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(mark)
                .child(div().flex_none().text_color(color).child(status))
                .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(tool.name.clone())))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(relative_paths(&tool.summary, cwd))),
                ),
        )
        .when(asking, |this| {
            let (allow_view, deny_view) = (view.clone(), view.clone());
            this.child(
                h_flex()
                    .gap_2()
                    .child(Button::new(("allow", index)).label("Allow").primary().small().on_click(move |_, _, cx| {
                        allow_view.update(cx, |this, cx| this.answer(index, true, cx));
                    }))
                    .child(Button::new(("deny", index)).label("Deny").ghost().small().on_click(move |_, _, cx| {
                        deny_view.update(cx, |this, cx| this.answer(index, false, cx));
                    })),
            )
        })
        // The beam draws the eye to a call waiting for the user.
        .child(beam(("tool-beam", index), px(TOOL_RADIUS), asking))
}

impl ChatView {
    /// What shows above the message box before the first message.
    fn render_welcome(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let agent = self.agents.get(self.active);
        let name = agent.map_or("the agent", |agent| agent.kind.name());
        v_flex()
            .items_center()
            .gap_2()
            .when_some(agent, |this, agent| {
                this.child(
                    div()
                        .size_12()
                        .mb_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(theme.secondary)
                        .child(agent_icon(agent.kind).size(IconSize::Xl.px())),
                )
            })
            .child(
                div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(format!("Start a chat with {name}"))),
            )
            .child(
                div()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child("Ask it to inspect code, explain output or make a change."),
            )
    }

    /// The agent's plan, above the message box: its steps and how far along it is.
    fn render_plan(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let plan = &self.transcript.plan;
        if plan.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let done = plan.iter().filter(|step| step.status == StepStatus::Done).count();
        let header = h_flex()
            .id("plan-header")
            .gap_2()
            .cursor_pointer()
            .text(Text::Sm, cx)
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan_folded = !this.plan_folded;
                cx.notify();
            }))
            .child(icon(IconName::ListChecks, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().font_weight(FontWeight::MEDIUM).child("Plan"))
            .child(div().text_color(theme.muted_foreground).child(SharedString::from(format!("{done}/{}", plan.len()))))
            .child(div().flex_1())
            .child(
                icon(if self.plan_folded { IconName::ChevronUp } else { IconName::ChevronDown }, IconSize::Sm)
                    .text_color(theme.muted_foreground),
            );
        let steps = v_flex().gap_1().children(plan.iter().map(|step| {
            let (glyph, color) = match step.status {
                StepStatus::Pending => (IconName::Circle, theme.muted_foreground),
                StepStatus::InProgress => (IconName::CircleDot, theme.primary),
                StepStatus::Done => (IconName::CircleCheck, theme.success),
            };
            h_flex()
                .gap_2()
                .text(Text::Sm, cx)
                .when(step.status == StepStatus::Done, |this| this.text_color(theme.muted_foreground))
                .child(icon(glyph, IconSize::Sm).text_color(color))
                .child(SharedString::from(step.text.clone()))
        }));
        Some(
            v_flex()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.border)
                .child(header)
                .when(!self.plan_folded, |this| this.child(steps)),
        )
    }

    /// Why the thread's agent can't be used, and what to do, if it can't.
    fn render_readiness(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let agent = self.agents.get(self.active)?;
        let name = agent.kind.name();
        let message = match self.catalog.read(cx).readiness.get(&agent.kind)? {
            Readiness::Ready | Readiness::Unknown(_) => return None,
            Readiness::SignedOut { command } => {
                format!("{name} isn't signed in. Run `{command}` in a terminal, then send your message.")
            }
            Readiness::Unsupported { version, minimum } => {
                format!(
                    "{name} {version} is too old for Agent Review, which needs {minimum} or newer. Update it, then reopen the app."
                )
            }
        };
        let theme = cx.theme();
        Some(
            h_flex()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.warning)
                .text(Text::Sm, cx)
                .child(icon(IconName::TriangleAlert, IconSize::Md).text_color(theme.warning))
                .child(SharedString::from(message)),
        )
    }

    /// The message box: the attachments, the text, and its buttons, with
    /// where the agent works below it.
    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let attachments =
            h_flex().flex_wrap().gap_2().children(self.attachments.iter().enumerate().map(|(index, pending)| {
                let remove = Button::new(("remove-attachment", index))
                    .icon(icon(IconName::X, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Remove")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.attachments.remove(index);
                        cx.notify();
                    }));
                let thumbnail = match &pending.preview {
                    Some(preview) => img(preview.clone()).size_8().rounded_sm().into_any_element(),
                    None => icon(IconName::File, IconSize::Md).text_color(theme.muted_foreground).into_any_element(),
                };
                h_flex()
                    .gap_1p5()
                    .pl_1p5()
                    .pr_0p5()
                    .py_1()
                    .max_w(px(220.))
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text(Text::Sm, cx)
                    .child(thumbnail)
                    .child(div().min_w_0().truncate().child(SharedString::from(pending.attachment.label())))
                    .child(remove)
            }));

        // Before its first message, a thread can start in a worktree of its own.
        let can_branch = self.transcript.items.is_empty()
            && self.transcript.session_id.is_none()
            && self.agent_kind().and_then(agents::adapter).is_some_and(ar_agents::Adapter::worktrees);
        let worktree = can_branch.then(|| {
            Button::new("worktree")
                .icon(icon(IconName::GitBranch, IconSize::Md))
                .label("Worktree")
                .ghost()
                .rounded_full()
                .selected(self.in_worktree)
                .tooltip(if self.in_worktree { "Works in a new worktree" } else { "Work in a new worktree" })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.in_worktree = !this.in_worktree;
                    cx.notify();
                }))
        });
        let toolbar = h_flex()
            .justify_between()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("attach")
                            .icon(icon(IconName::Plus, IconSize::Lg))
                            .ghost()
                            .rounded_full()
                            .tooltip("Attach files")
                            .on_click(cx.listener(|_, _, _, cx| Self::pick_files(cx))),
                    )
                    .children(worktree),
            )
            .child(h_flex().gap_1().children(self.render_model_picker(cx)).children(self.render_context(cx)).child(
                // While the agent works, the send button stops it.
                if self.transcript.busy && self.session.is_some() {
                    Button::new("stop")
                        .icon(icon(IconName::Square, IconSize::Md))
                        .primary()
                        .rounded_full()
                        .tooltip("Stop")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                } else {
                    Button::new("send")
                        .icon(icon(IconName::ArrowUp, IconSize::Lg))
                        .primary()
                        .rounded_full()
                        .tooltip("Send")
                        .disabled(!self.can_send(cx))
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                },
            ));

        v_flex()
            .w_full()
            .max_w(px(COLUMN))
            .mx_auto()
            .px_4()
            .pb_3()
            .gap_1p5()
            .children(self.render_readiness(cx))
            .children(self.render_plan(cx))
            .child(
                v_flex()
                    .id("composer")
                    .relative()
                    .gap_1()
                    .p_2()
                    .rounded(px(COMPOSER_RADIUS))
                    .border_1()
                    .border_color(theme.input)
                    .bg(theme.muted)
                    .capture_action(cx.listener(Self::paste))
                    .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().ring))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.attach_paths(paths.paths().to_vec(), cx);
                    }))
                    .when(!self.attachments.is_empty(), |this| this.child(attachments))
                    .child(Textarea::new(&self.input).appearance(false).large())
                    .child(toolbar)
                    // The beam runs around the box while the agent works.
                    .child(beam("composer-beam", px(COMPOSER_RADIUS), self.transcript.busy)),
            )
    }
}

impl ChatView {
    /// The model and effort, which open a picker of the agent, its models and their effort.
    fn render_model_picker(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let agent = self.agents.get(self.active)?;
        let model = self.current_model(cx)?;
        let effort = self.current_effort(cx);
        let theme = cx.theme();
        let trigger = Button::new("model").ghost().child(
            h_flex()
                .gap_1p5()
                .child(agent_icon(agent.kind).size(IconSize::Md.px()))
                .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(model.name.clone())))
                .when_some(effort, |this, effort| {
                    this.child(div().text_color(theme.muted_foreground).child(effort_label(&effort)))
                })
                .child(icon(IconName::ChevronDown, IconSize::Sm).text_color(theme.muted_foreground)),
        );
        let view = cx.entity();
        Some(Popover::new("model-picker").anchor(gpui::Anchor::BottomRight).trigger(trigger).content(
            move |_, _, cx| {
                let this = view.read(cx);
                let theme = cx.theme();
                let current_model = this.current_model(cx);
                let current = current_model.as_ref().map(|model| model.id.clone());
                let efforts = current_model.map_or_default(|model| model.efforts);
                let chosen_effort = this.current_effort(cx);
                let models = this.models(cx);
                let heading =
                    |text: &'static str| div().text(Text::Sm, cx).text_color(theme.muted_foreground).child(text);
                let started = !this.transcript.items.is_empty();
                // The agents as tabs, when there's more than one to pick from.
                let tabs = (this.agents.len() > 1).then(|| {
                    h_flex().gap_1().children(this.agents.iter().enumerate().map(|(index, agent)| {
                        let view = view.clone();
                        Button::new(("agent-tab", index))
                            .ghost()
                            .small()
                            .rounded_full()
                            .selected(index == this.active)
                            .disabled(started && index != this.active)
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(agent_icon(agent.kind).size(IconSize::Sm.px()))
                                    .child(agent.kind.name()),
                            )
                            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.select_agent(index, cx)))
                    }))
                });
                let models = v_flex().id("models").max_h(px(240.)).overflow_y_scroll().gap_0p5().children(
                    models.iter().enumerate().map(|(index, option)| {
                        let (view, id) = (view.clone(), option.id.clone());
                        let selected = current.as_deref() == Some(option.id.as_str());
                        Button::new(("model-option", index))
                            .ghost()
                            .w_full()
                            .selected(selected)
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .child(SharedString::from(option.name.clone()))
                                    .when(selected, |this| this.child(icon(IconName::Check, IconSize::Md))),
                            )
                            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.set_model(&id, cx)))
                    }),
                );
                let effort_pills = (!efforts.is_empty()).then(|| {
                    h_flex().gap_1().children(efforts.iter().enumerate().map(|(index, effort)| {
                        let (view, level) = (view.clone(), effort.clone());
                        Button::new(("effort", index))
                            .outline()
                            .small()
                            .rounded_full()
                            .selected(chosen_effort.as_deref() == Some(level.as_str()))
                            .label(effort_label(effort))
                            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.set_effort(&level, cx)))
                    }))
                });
                v_flex()
                    .w(px(300.))
                    .gap_3()
                    .children(tabs)
                    .child(v_flex().gap_1().child(heading("Model")).child(models))
                    .when_some(effort_pills, |this, pills| {
                        this.child(v_flex().gap_1p5().child(heading("Effort")).child(pills))
                    })
            },
        ))
    }

    /// How full the context window is, as a ring with the breakdown on hover.
    fn render_context(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let usage = self.transcript.context.clone()?;
        if usage.max == 0 {
            return None;
        }
        let theme = cx.theme();
        #[allow(clippy::cast_precision_loss)]
        let percent = usage.used as f32 * 100. / usage.max as f32;
        let ring = div()
            .id("context-ring")
            .size_8()
            .flex()
            .items_center()
            .justify_center()
            .child(ProgressCircle::new("context-progress").value(percent).color(theme.primary).small());
        Some(
            HoverCard::new("context")
                .anchor(gpui::Anchor::BottomRight)
                .trigger(ring)
                .content(move |_, _, cx| context_breakdown(&usage, percent, cx)),
        )
    }
}

/// The context window's use, by category.
fn context_breakdown(usage: &ContextUsage, percent: f32, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let row = |name: String, value: String| {
        h_flex()
            .justify_between()
            .gap_6()
            .child(SharedString::from(name))
            .child(div().text_color(theme.muted_foreground).child(SharedString::from(value)))
    };
    let mut counted: Vec<_> =
        usage.categories.iter().filter(|c| c.kind != ContextKind::Deferred && c.tokens > 0).collect();
    counted.sort_by_key(|category| std::cmp::Reverse(category.tokens));
    let deferred: Vec<_> =
        usage.categories.iter().filter(|c| c.kind == ContextKind::Deferred && c.tokens > 0).collect();
    v_flex()
        .w(px(280.))
        .gap_2()
        .text(Text::Sm, cx)
        .child(
            h_flex()
                .justify_between()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Context"))
                .child(SharedString::from(format!("{}/{}", tokens_label(usage.used), tokens_label(usage.max)))),
        )
        .child(Progress::new("context-bar").value(percent).color(theme.primary))
        .child(
            v_flex()
                .gap_1()
                .children(counted.into_iter().map(|c| row(c.name.clone(), percent_label(c.tokens, usage.max)))),
        )
        .when(!deferred.is_empty(), |this| {
            this.child(div().h(px(1.)).bg(theme.border)).child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child("Loaded when needed, not counted as used."),
                    )
                    .children(deferred.into_iter().map(|c| row(c.name.clone(), tokens_label(c.tokens)))),
            )
        })
}

impl ChatView {
    /// The thread's workspace and branch, and the file viewer's toggle.
    /// The thread's part of the window's top bar: its title, where it works,
    /// its agent and model, and its actions.
    pub fn render_header(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let folder = self.folder.read(cx);
        let info = folder.info.clone();
        let changed = folder.changes.files.len();
        let worktree_of =
            info.worktree_of.as_ref().and_then(|main| main.file_name()).map(|name| name.to_string_lossy().into_owned());
        let title: SharedString = self.meta(cx).map_or_else(|| "New thread".into(), |meta| meta.title.into());
        // The agent, or its orb while it works, and the model.
        let agent = self.agent_kind().map(|kind| {
            let mark = match self.activity() {
                Some(activity) => {
                    orb("header-orb", activity_orb(activity).0, OrbSize::Small).tint(theme.primary).into_any_element()
                }
                None => agent_icon(kind).size(IconSize::Md.px()).into_any_element(),
            };
            let model =
                self.current_model(cx).map_or_else(|| SharedString::from(kind.name()), |model| model.name.into());
            h_flex().flex_none().gap_1p5().child(mark).child(model)
        });
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .pr_2()
            .gap_3()
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .child(
                div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(theme.foreground).child(title),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_1p5()
                    .child(icon(IconName::Folder, IconSize::Sm))
                    .child(SharedString::from(info.name()))
                    .when_some(worktree_of, |this, main| this.child(SharedString::from(format!("worktree of {main}")))),
            )
            .when_some(info.branch.clone(), |this, branch| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_1p5()
                        .child(icon(IconName::GitBranch, IconSize::Sm))
                        .child(SharedString::from(branch)),
                )
            })
            .child(div().flex_1())
            .children(agent)
            .when(self.done, |this| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(icon(IconName::Archive, IconSize::Sm))
                        .child("Done. A new message reopens it."),
                )
            })
            .when(!self.done && !self.transcript.items.is_empty() && !self.transcript.busy, |this| {
                this.child(
                    Button::new("mark-done")
                        .icon(icon(IconName::CircleCheck, IconSize::Md))
                        .ghost()
                        .small()
                        .tooltip("Mark done")
                        .on_click(cx.listener(|this, _, _, cx| this.mark_done(cx))),
                )
            })
            .child(
                Button::new("new-thread")
                    .icon(icon(IconName::SquarePen, IconSize::Md))
                    .ghost()
                    .small()
                    .tooltip_with_action("New thread", &NewThread, None)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(NewThread))),
            )
            .child(
                Button::new("toggle-files")
                    .icon(icon(IconName::PanelRight, IconSize::Md))
                    .when(changed > 0, |this| this.label(SharedString::from(changed.to_string())))
                    .ghost()
                    .small()
                    .selected(self.show_panel)
                    .tooltip(if self.show_panel { "Hide files" } else { "Show files and changes" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_panel = !this.show_panel;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}

/// An effort level the short way.
fn effort_label(effort: &str) -> SharedString {
    match effort {
        "low" => "Low".into(),
        "medium" => "Med".into(),
        "high" => "High".into(),
        "xhigh" => "XHigh".into(),
        "max" => "Max".into(),
        other => SharedString::from(other.to_owned()),
    }
}

/// What the agent is doing, where its reply's text will appear.
fn render_activity(activity: Option<Activity>, cx: &App) -> gpui::AnyElement {
    let Some(activity) = activity else { return div().into_any_element() };
    let (state, label) = activity_orb(activity);
    h_flex()
        .w_full()
        .max_w(px(COLUMN))
        .mx_auto()
        .px_4()
        .py_1p5()
        .gap_2()
        .text_color(cx.theme().muted_foreground)
        .child(orb("activity-orb", state, OrbSize::Small).tint(cx.theme().primary))
        .child(label)
        .into_any_element()
}

/// The orb and the word for what the agent is doing.
pub fn activity_orb(activity: Activity) -> (OrbState, &'static str) {
    match activity {
        Activity::Starting => (OrbState::Connecting, "Starting"),
        Activity::Thinking => (OrbState::Solving, "Thinking"),
        Activity::Writing => (OrbState::Composing, "Writing"),
        Activity::Waiting => (OrbState::Breathing, "Waiting for you"),
        Activity::Tool(ToolKind::Read) => (OrbState::Searching, "Reading"),
        Activity::Tool(ToolKind::Search) => (OrbState::Searching, "Searching"),
        Activity::Tool(ToolKind::Edit) => (OrbState::Shaping, "Editing"),
        Activity::Tool(ToolKind::Run) => (OrbState::Working, "Running"),
        Activity::Tool(ToolKind::Delegate) => (OrbState::Weaving, "Delegating"),
        Activity::Tool(ToolKind::Other) => (OrbState::Working, "Working"),
    }
}

/// The media type agents know an image of `format` by, if they accept it.
fn media_type(format: ImageFormat) -> Option<&'static str> {
    let media_type = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::Webp => "image/webp",
        _ => return None,
    };
    debug_assert!(Image::MEDIA_TYPES.contains(&media_type));
    Some(media_type)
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
                    div()
                        .text_color(theme.muted_foreground)
                        .child("Install Claude Code, then open Agent Review again."),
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
