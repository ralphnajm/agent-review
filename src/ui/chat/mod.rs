//! The chat with a coding agent: the conversation, and a message box below it
//! where files and images can be attached. Before the first message the box
//! shows in the middle; sending it moves the box down.

mod attached;
mod cards;
mod composer;
mod export;
mod find;
mod fold;
mod header;
mod history;
mod items;
mod links;
mod marks;
mod mention;
mod picker;
mod prompt;
mod questions;
mod queue;
mod review_card;
mod side;
mod subagent;
mod tool;
mod tool_diff;
mod updates;
mod voice;
mod worked;
mod workspace_picker;

pub use items::activity_orb;
use items::{render_activity, render_carry_on, render_item};
pub(crate) use links::{link_references, open_internal, open_target_here, task_text_links};
pub(super) use picker::effort_label;
pub(crate) use voice::Source as VoiceSource;

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, StyleRefinement,
    Styled as _, Subscription, Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, TextareaState};
use gpui_component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, WindowExt as _, h_flex, v_flex};

use crate::runner::{ContinueWith, ItemsChanged, ItemsPrepended, TRANSCRIPT_PAGE, ThreadRunner};
use crate::ui::copy_button::CopyFeedback;
use crate::ui::files::{FilesPanel, Folder};
use crate::ui::icons::{IconName, icon};
use crate::ui::processes::{LogEvent, ProcessLog, ProcessesSection, SectionEvent};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::Catalog;
use ar_agents::transcript::Transcript;
use ar_agents::{AgentKind, DetectedAgent, ModelOption};
use ar_store::threads::Draft;

/// The width of the conversation and the message box.
const COLUMN: f32 = 760.;
/// How long typing pauses before the message being written is saved.
const DRAFT_PAUSE: Duration = Duration::from_millis(400);
/// The width of the file viewer beside the conversation.
/// The corner radius of the message box.
const COMPOSER_RADIUS: f32 = 10.;
/// The corner radius of a tool call's card.
const TOOL_RADIUS: f32 = 6.;

/// One thread on screen: its [`ThreadRunner`]'s conversation, and the
/// message box.
pub struct ChatView {
    runner: Entity<ThreadRunner>,
    /// The thread's id and scratch pad, which don't change.
    id: String,
    scratch: PathBuf,
    /// The agents known to the runner, indexed by its active choice.
    agents: Vec<DetectedAgent>,
    catalog: Entity<Catalog>,
    cwd: PathBuf,
    /// The folder the thread works in, followed by its file viewer.
    folder: Entity<Folder>,
    panel: Entity<FilesPanel>,
    /// The thread's processes, under its files in the panel (all of it, for a bot's thread).
    processes: Entity<ProcessesSection>,
    /// The process whose log shows in the conversation's place, if one does.
    log: Option<(Entity<ProcessLog>, Subscription)>,
    show_panel: bool,
    /// A review, ticket or document read beside the chat, in the files panel's place.
    side: Option<side::Side>,
    /// Held by the side view's column, to tell whether the keys are in it.
    side_focus: gpui::FocusHandle,
    /// Whether a file shows in the conversation's place, and how many of the
    /// agent's messages there were when it opened, to tell how many came since.
    file_open: bool,
    seen_messages: usize,
    /// The message box takes the keys again once drawn, after a file closed.
    refocus_input: bool,
    /// Whether the plan above the message box is folded away.
    plan_folded: bool,
    input: Entity<TextareaState>,
    /// The `@` picker, while a reference is being typed.
    mention: Option<mention::Mention>,
    /// Where the `@` is of a reference whose picker the user closed.
    mention_dismissed: Option<usize>,
    /// Which of the user's earlier messages the box shows, while stepping
    /// through them with Up and Down.
    history_at: Option<usize>,
    /// The items the user opened or closed, against how they start (see
    /// [`ChatView::is_open`]), such as a tool call's card.
    toggled: std::collections::HashSet<usize>,
    /// The actions the operator took on cards in the agent's messages (see
    /// `cards`), which show as done; those the tasks or the conversation say
    /// are done show so without being here.
    taken_actions: std::collections::HashSet<String>,
    /// The runs of reads and searches the user opened, by their first item.
    unfolded: std::collections::HashSet<usize>,
    /// The turns whose work the user opened, by the place in the whole
    /// conversation of their first item; kept with the app's UI state.
    worked_open: std::collections::BTreeSet<usize>,
    /// Whether the agent was working on a turn when last seen, to show the
    /// turn's work closed once it ends.
    busy: bool,
    /// The tool calls whose whole output the user asked to see.
    full_output: std::collections::HashSet<usize>,
    copy_feedback: Entity<CopyFeedback>,
    /// The questions the agent waits on, answered in the message box's place.
    questionnaire: Option<questions::Questionnaire>,
    /// Answers in progress kept from before, until their questions show.
    saved_answering: Option<ar_store::threads::Answering>,
    /// The requests that went to a bot which the operator chose to answer.
    answer_directly: std::collections::HashSet<String>,
    /// The held questions (from before a restart) put away with Escape, to write a message.
    put_away: std::collections::HashSet<String>,
    folder_observer: Subscription,
    scroller: Entity<MessageScrollerState>,
    find: Option<find::Find>,
    /// Saves the message being written once typing pauses.
    draft_save: Option<Task<()>>,
    /// The workspace, which draws the chip of the thread's task.
    workspace: Option<gpui::WeakEntity<crate::ui::workspace::WorkspaceView>>,
    workspace_picker: Option<Entity<workspace_picker::PickerList>>,
    /// Another agent or model picked in a started chat: the next message sent carries the
    /// thread over to it ([`ThreadRunner::continue_with`]), history included.
    switch_to: Option<ContinueWith>,
    /// Voice input: recording, transcribing, or what went wrong.
    voice: voice::VoiceInput,
    _subscriptions: Vec<Subscription>,
}

/// How close to the top of the items at hand the chat brings the earlier ones.
const EARLIER_MARGIN: usize = 30;

impl ChatView {
    pub fn new(runner: Entity<ThreadRunner>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (id, scratch) = (runner.read(cx).id().to_owned(), runner.read(cx).scratch());
        let (agents, catalog, cwd, folder, active, count) = {
            let thread = runner.read(cx);
            (
                thread.agents.clone(),
                thread.catalog.clone(),
                thread.cwd().to_path_buf(),
                thread.folder().clone(),
                thread.active(),
                // The conversation's items, then what the agent is doing.
                thread.transcript.items.len() + 1,
            )
        };
        let busy = runner.read(cx).is_busy();
        let worked_open =
            crate::ui::places::store().read(|state| state.worked_open.get(&id).cloned()).unwrap_or_default();
        let placeholder = match agents.get(active) {
            Some(agent) => format!("Message {}", agent.kind.name()),
            None => String::new(),
        };
        let input =
            cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 12).submit_on_enter(true).placeholder(placeholder));
        let scroller = cx.new(|cx| MessageScrollerState::new(count, cx));
        // Where the conversation is scrolled to is kept; at its end, nothing is.
        let keep_scroll = cx.observe(&scroller, |this: &mut Self, scroller, cx| {
            let anchor = this.scroll_anchor(cx).unwrap_or_default();
            crate::ui::places::store().scrolled(ar_store::ui_state::chat_view(&this.id), anchor);
            // Near the top of what's at hand, the earlier items come.
            if scroller.read(cx).logical_scroll_top().item_ix < EARLIER_MARGIN && this.runner.read(cx).has_earlier() {
                let runner = this.runner.clone();
                cx.defer(move |cx| {
                    runner.update(cx, |runner, cx| runner.load_earlier(TRANSCRIPT_PAGE, cx));
                });
            }
        });
        let mut subscriptions = vec![cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            match event {
                InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
                // The send button follows whether there's something to send.
                InputEvent::Change => {
                    this.update_mention(cx);
                    this.draft_changed(cx);
                    cx.notify();
                }
                _ => {}
            }
        })];
        subscriptions.push(keep_scroll);
        subscriptions.push(cx.subscribe(&runner, |this, _, ItemsChanged(first): &ItemsChanged, cx| {
            this.changed(*first, cx);
        }));
        subscriptions.push(cx.subscribe(&runner, |this, _, ItemsPrepended(count): &ItemsPrepended, cx| {
            this.prepended(*count, cx);
        }));
        // The message box names the thread's agent, also when it's switched before the first message.
        subscriptions.push(cx.observe_in(&runner, window, |this, runner, window, cx| {
            // The thread may have gone on with an agent turned on after it started.
            this.agents.clone_from(&runner.read(cx).agents);
            this.refresh_placeholder(window, cx);
            this.busy_changed(cx);
            cx.notify();
        }));
        input.update(cx, |input, cx| input.focus(window, cx));
        // The message being written when the thread was last open.
        cx.defer_in(window, |this: &mut Self, window, cx| {
            this.restore_draft(window, cx);
            this.restore_scroll(cx);
        });
        #[cfg(debug_assertions)]
        let empty = count == 1;
        // A test hook for screenshots, which can't type.
        #[cfg(debug_assertions)]
        if let Ok(message) = std::env::var("AR_TEST_MESSAGE")
            && empty
        {
            cx.defer_in(window, move |this, window, cx| this.test_message(&message, window, cx));
        }
        // Another, for the waiting messages: two held, as after a stopped turn.
        #[cfg(debug_assertions)]
        if std::env::var_os("AR_TEST_HELD").is_some() && !empty {
            runner.update(cx, ThreadRunner::test_hold);
        }
        // And for going on with a thread cut short, as its Continue does.
        #[cfg(debug_assertions)]
        if std::env::var_os("AR_TEST_CARRY_ON").is_some() && !empty {
            runner.update(cx, ThreadRunner::carry_on);
        }
        // And for a thread its agent's usage limit paused.
        #[cfg(debug_assertions)]
        if std::env::var_os("AR_TEST_PAUSED").is_some() && !empty {
            runner.update(cx, ThreadRunner::test_pause);
        }
        // And for a turn running, as seen from a file open in the conversation's place.
        #[cfg(debug_assertions)]
        if std::env::var_os("AR_TEST_BUSY").is_some() && !empty {
            runner.update(cx, ThreadRunner::test_busy);
        }
        // And for what the agent asks: a question and a plan.
        #[cfg(debug_assertions)]
        if std::env::var_os("AR_TEST_PROMPT").is_some() && !empty {
            runner.update(cx, ThreadRunner::test_prompts);
        }
        let panel = cx.new(|cx| FilesPanel::new(folder.clone(), cwd.clone(), cx));
        subscriptions.push(cx.observe(&panel, |this: &mut Self, panel, cx| {
            let open = panel.read(cx).has_open();
            if open != this.file_open {
                this.file_open = open;
                if open {
                    this.log = None;
                    this.seen_messages = this.agent_messages(cx);
                } else {
                    this.refocus_input = true;
                }
            }
            cx.notify();
        }));
        let in_column = runner.read(cx).bot.is_some();
        let processes = cx.new(|cx| ProcessesSection::new(id.clone(), in_column, cx));
        subscriptions.push(cx.subscribe_in(&processes, window, |this, _, SectionEvent::Open(process), window, cx| {
            this.open_log(process.clone(), window, cx);
        }));
        // The workspace's files, for links to them and the `@` picker.
        folder.update(cx, Folder::index);
        let folder_observer = cx.observe(&folder, |this, _, cx| this.folder_changed(cx));
        // Redraw when the models arrive, for the model picker, and search
        // again when the commands do, for an open picker.
        subscriptions.push(cx.observe(&catalog, |this, _, cx| {
            this.offers_changed(cx);
            cx.notify();
        }));
        Self {
            runner,
            id,
            scratch,
            agents,
            catalog,
            cwd,
            folder,
            panel,
            processes,
            log: None,
            show_panel: false,
            side: None,
            side_focus: cx.focus_handle(),
            file_open: false,
            seen_messages: 0,
            refocus_input: false,
            plan_folded: false,
            input,
            mention: None,
            mention_dismissed: None,
            history_at: None,
            toggled: std::collections::HashSet::new(),
            taken_actions: std::collections::HashSet::new(),
            unfolded: std::collections::HashSet::new(),
            worked_open,
            busy,
            full_output: std::collections::HashSet::new(),
            copy_feedback: CopyFeedback::new(cx),
            questionnaire: None,
            saved_answering: None,
            answer_directly: std::collections::HashSet::new(),
            put_away: std::collections::HashSet::new(),
            folder_observer,
            scroller,
            find: None,
            draft_save: None,
            workspace: None,
            workspace_picker: None,
            switch_to: None,
            voice: voice::VoiceInput::default(),
            _subscriptions: subscriptions,
        }
    }

    /// Where the conversation is scrolled to, while it's scrolled up from its
    /// end: the item's place in the whole conversation.
    pub fn scroll_anchor(&self, cx: &App) -> Option<ar_store::ui_state::Anchor> {
        let scroller = self.scroller.read(cx);
        let offset = self.transcript(cx).offset;
        // Not following the end is known at once; being scrolled up only once laid out.
        (!scroller.is_following_tail()).then(|| {
            let top = scroller.logical_scroll_top();
            ar_store::ui_state::Anchor { item: offset + top.item_ix, offset: f32::from(top.offset_in_item) }
        })
    }

    /// Earlier items came in front of those at hand: the list keeps its place,
    /// and what was noted by item follows them.
    fn prepended(&mut self, count: usize, cx: &mut Context<Self>) {
        let shift = |set: &mut std::collections::HashSet<usize>| {
            *set = set.drain().map(|index| index + count).collect();
        };
        shift(&mut self.toggled);
        shift(&mut self.unfolded);
        shift(&mut self.full_output);
        self.scroller.update(cx, |scroller, cx| {
            scroller.prepend(count, cx);
        });
        cx.notify();
    }

    /// Scrolls the conversation back to where it was when the thread was last
    /// open, bringing the items before it to hand if they aren't.
    fn restore_scroll(&mut self, cx: &mut Context<Self>) {
        let Some(anchor) = crate::ui::places::store().anchor(&ar_store::ui_state::chat_view(&self.id)) else { return };
        let at_hand = self.transcript(cx).offset;
        if anchor.item < at_hand {
            let wanted = at_hand - anchor.item + EARLIER_MARGIN;
            self.runner.update(cx, |runner, cx| runner.load_earlier(wanted, cx));
        }
        let item = anchor.item.saturating_sub(self.transcript(cx).offset);
        let offset = gpui::ListOffset { item_ix: item, offset_in_item: px(anchor.offset) };
        self.scroller.update(cx, |scroller, cx| {
            if item < scroller.item_count() {
                scroller.scroll_to_offset(offset, cx);
            }
        });
    }

    /// Puts back the message being written when the thread was last open.
    pub(super) fn restore_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let started = self.thread(cx).meta(cx).is_some();
        let Some(draft) = self.thread(cx).draft(started) else { return };
        self.restore_answering(draft.answering);
        if !self.box_is_empty(cx) {
            return;
        }
        self.set_message(draft.text, &draft.attachments, &draft.images, window, cx);
    }

    /// Writes `text` in the message box, as typing would (a test hook).
    #[cfg(debug_assertions)]
    pub(super) fn test_draft(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        self.draft_changed(cx);
    }

    /// Saves the message being written, once typing pauses.
    pub(super) fn draft_changed(&mut self, cx: &mut Context<Self>) {
        self.draft_save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_PAUSE).await;
            let _ = this.update(cx, Self::save_draft);
        }));
    }

    fn save_draft(&mut self, cx: &mut Context<Self>) {
        let (text, images) = attached::message(&self.input.read(cx).content());
        let draft = Draft { text, images, answering: self.answering(cx), ..Draft::default() };
        let started = self.thread(cx).meta(cx).is_some();
        if let Err(err) = self.thread(cx).save_draft(started, &draft) {
            tracing::error!("Could not keep the message being written: {err}");
        }
    }

    /// Takes what's written in the message box, leaving it empty, for the
    /// new chat to go on in another repo.
    pub fn take_draft(&mut self, cx: &mut Context<Self>) -> Draft {
        self.draft_save = None;
        let (text, images) = attached::message(&self.input.read(cx).content());
        Draft { text, images, ..Draft::default() }
    }

    pub fn set_workspace(&mut self, workspace: gpui::WeakEntity<crate::ui::workspace::WorkspaceView>) {
        self.workspace = Some(workspace);
    }

    pub fn runner(&self) -> &Entity<ThreadRunner> {
        &self.runner
    }

    /// The thread, for reading.
    fn thread<'a>(&self, cx: &'a App) -> &'a ThreadRunner {
        self.runner.read(cx)
    }

    /// The thread's transcript.
    fn transcript<'a>(&self, cx: &'a App) -> &'a Transcript {
        &self.thread(cx).transcript
    }

    fn agent_kind(&self, cx: &App) -> Option<AgentKind> {
        self.thread(cx).agent_kind()
    }

    /// The agent of the thread, among `agents`.
    fn active(&self, cx: &App) -> usize {
        self.thread(cx).active()
    }

    fn set_panel_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.show_panel != open {
            self.show_panel = open;
            cx.notify();
        }
    }

    /// Dragging the right column narrower than it goes closes it: what's read
    /// beside the chat, else the files.
    fn hide_panel(&mut self, cx: &mut Context<Self>) {
        if self.side.is_some() {
            self.close_side(cx);
        } else {
            self.set_panel_open(false, cx);
        }
    }

    /// The file viewer's place, while it or a file is shown.
    pub fn files_place(&self, cx: &App) -> Option<ar_store::ui_state::FileViewer> {
        (self.show_panel || self.file_open).then(|| self.panel.read(cx).place(!self.show_panel))
    }

    /// How many messages the agent wrote in the conversation.
    fn agent_messages(&self, cx: &App) -> usize {
        self.transcript(cx)
            .items
            .iter()
            .filter(|item| matches!(item, ar_agents::transcript::Item::Agent { .. }))
            .count()
    }

    /// What happens in the conversation while a file shows in its place, as
    /// a pill that goes back to it: the agent working, or its new messages.
    fn render_chat_pill(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let theme = cx.theme().clone();
        let busy = self.transcript(cx).busy;
        let new = self.agent_messages(cx).saturating_sub(self.seen_messages);
        let (glyph, label) = if busy {
            (None, "Agent is working".to_owned())
        } else if new > 0 {
            let label = if new == 1 { "1 new message".to_owned() } else { format!("{new} new messages") };
            (Some(IconName::MessageSquare), label)
        } else {
            return None;
        };
        let panel = self.panel.clone();
        let animate = window.is_window_active() && super::settings::prefs(cx).animations;
        Some(
            h_flex()
                .id("chat-pill")
                .flex_none()
                .h_7()
                .px_2p5()
                .gap_1p5()
                .rounded_full()
                .cursor_pointer()
                .bg(theme.primary.opacity(0.15))
                .hover(|style| style.bg(theme.primary.opacity(0.25)))
                .text_color(theme.primary)
                .text(Text::Sm, cx)
                .on_click(move |_, _, cx| panel.update(cx, FilesPanel::close))
                .map(|pill| match glyph {
                    Some(glyph) => pill.child(icon(glyph, IconSize::Sm)),
                    None if animate => pill.child(div().size(px(8.)).rounded_full().bg(theme.primary).with_animation(
                        "chat-pill-working",
                        Animation::new(Duration::from_millis(1200)).repeat(),
                        |dot, delta| dot.opacity(0.35 + 0.65 * (1. - (delta * 2. - 1.).abs())),
                    )),
                    None => pill.child(div().size(px(8.)).rounded_full().bg(theme.primary)),
                })
                .child(SharedString::from(label))
                .into_any_element(),
        )
    }

    /// Shows the file viewer at `place`.
    pub fn show_files_at(&mut self, place: &ar_store::ui_state::FileViewer, cx: &mut Context<Self>) {
        self.set_panel_open(!place.panel_hidden, cx);
        self.panel.update(cx, |panel, cx| panel.go_to(place, cx));
        cx.notify();
    }

    /// Links to images preview them directly. Other links keep their line in the file viewer.
    fn open_link(&mut self, path: String, line: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        let absolute = self.folder.read(cx).path().join(&path);
        if super::attachments::is_image(&absolute) && absolute.is_file() {
            super::lightbox::open_file(&absolute, &[], window, cx);
        } else {
            self.reveal(path, line, cx);
        }
    }

    /// Opens `path` in the file viewer, scrolled to `line`.
    pub fn reveal(&mut self, path: String, line: Option<u32>, cx: &mut Context<Self>) {
        self.set_panel_open(true, cx);
        self.panel.update(cx, |panel, cx| panel.reveal(path, line, cx));
        cx.notify();
    }

    /// Shows what its agent waits on the operator for, if anything: scrolled
    /// to, with the keys in the questionnaire when it asks questions.
    pub fn show_operator_request(&mut self, cx: &mut Context<Self>) {
        let Some((index, request)) = self.runner.read(cx).operator_request() else { return };
        let questions = matches!(request.prompt, Some(ar_agents::Prompt::Questions { .. }));
        self.scroller.update(cx, |scroller, cx| {
            if index < scroller.item_count() {
                scroller.scroll_to_item(index, cx);
            }
        });
        // The questionnaire, in the message box's place, takes the keys once drawn.
        self.refocus_input |= questions;
        cx.notify();
    }

    fn review_event(&mut self, event: &crate::ui::review::ScreenEvent, window: &mut Window, cx: &mut Context<Self>) {
        use crate::ui::review::ScreenEvent;
        let Some(side::Side::Review { screen, .. }) = self.side.take() else { return };
        let id = screen.read(cx).id;
        let workspace = self.workspace.as_ref().and_then(gpui::WeakEntity::upgrade);
        cx.notify();
        match event {
            ScreenEvent::Close => self.focus_input(window, cx),
            ScreenEvent::OpenFull => {
                if let Some(workspace) = workspace {
                    let window_handle = window.window_handle();
                    // After this update: the workspace is drawing the chat.
                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            workspace.update(cx, |workspace, cx| workspace.open_review(id, window, cx));
                        });
                    });
                }
            }
            event => {
                if let Some(workspace) = workspace {
                    let event = event.clone();
                    let window_handle = window.window_handle();
                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            workspace.update(cx, |workspace, cx| workspace.follow_review_event(&event, window, cx));
                        });
                    });
                }
            }
        }
    }

    /// The workspace folder the thread works in.
    pub fn folder(&self) -> &Entity<Folder> {
        &self.folder
    }

    /// Follows the thread to the workspace `folder`.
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

    fn mark_done(&mut self, cx: &mut Context<Self>) {
        self.runner.update(cx, ThreadRunner::mark_done);
    }

    /// The agent the picker shows: the one picked to go on with, or the thread's.
    fn shown_agent(&self, cx: &App) -> Option<AgentKind> {
        self.switch_to.as_ref().map(|to| to.agent).or_else(|| self.agent_kind(cx))
    }

    /// An existing thread can switch to any agent currently enabled in the workspace.
    fn picker_agents<'a>(&'a self, cx: &'a App) -> &'a [DetectedAgent] {
        if self.transcript(cx).items.is_empty() {
            return &self.agents;
        }
        self.workspace
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
            .map_or(self.agents.as_slice(), |workspace| workspace.read(cx).enabled_agents())
    }

    fn current_model(&self, cx: &App) -> Option<ModelOption> {
        match &self.switch_to {
            Some(to) => {
                let thread = self.thread(cx);
                thread
                    .model_of(to.agent, to.model.as_deref(), cx)
                    .ok()
                    .flatten()
                    .or_else(|| self.models(cx).first().cloned())
            }
            None => self.thread(cx).current_model(cx),
        }
    }

    fn current_effort(&self, cx: &App) -> Option<String> {
        let Some(to) = &self.switch_to else { return self.thread(cx).current_effort(cx) };
        let efforts = self.current_model(cx).map_or_default(|model| model.efforts);
        to.effort
            .clone()
            .or_else(|| self.thread(cx).catalog_of(to.agent, cx).1)
            .filter(|effort| efforts.contains(effort))
    }

    fn models(&self, cx: &App) -> Vec<ModelOption> {
        match &self.switch_to {
            Some(to) => self.thread(cx).catalog_of(to.agent, cx).0,
            None => self.thread(cx).models(cx),
        }
    }

    fn can_send(&self, cx: &App) -> bool {
        !self.thread(cx).is_done() && !self.box_is_empty(cx) && !self.agents.is_empty() && self.agent_enabled(cx)
    }

    /// Whether the thread's agent is on; one the user turned off keeps its threads readable but takes no messages.
    pub(super) fn agent_enabled(&self, cx: &App) -> bool {
        self.shown_agent(cx)
            .is_none_or(|kind| crate::ui::settings::store().read(|settings| settings.agent_enabled(kind)))
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_send(cx) {
            return;
        }
        // The files it names are in its text; its images go along with it.
        let (text, images) = attached::message(&self.input.read(cx).content());
        let text = text.trim().to_owned();
        // The operator's next new chat starts where this one does.
        let thread = self.thread(cx);
        if thread.meta(cx).is_none() && thread.bot.is_none() {
            crate::ui::workspace::WorkspaceView::note_pick(&self.cwd, thread.in_worktree);
        }
        // Another agent picked: the thread goes on with it first, then the message follows the handoff.
        if let Some(to) = self.switch_to.clone() {
            self.submit_switched(to, text, images, window, cx);
            return;
        }
        // While a turn runs, the message goes at the earliest point the agent can take it in.
        let busy = self.transcript(cx).busy && self.thread(cx).has_session();
        if busy {
            self.runner.update(cx, |runner, cx| runner.queue_user(text, Vec::new(), images, cx));
            self.input.update(cx, |input, cx| input.clean(window, cx));
        } else if self.runner.update(cx, |runner, cx| runner.send_user(text, Vec::new(), images, cx)) {
            self.input.update(cx, |input, cx| input.clean(window, cx));
        }
    }

    /// Sends `text` after the thread went on with `to`; the pick stays, with why, when it can't.
    fn submit_switched(
        &mut self,
        to: ContinueWith,
        text: String,
        images: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.clone() else { return };
        let (view, thread) = (cx.entity(), ar_tasks::ThreadRef { repo: self.cwd.clone(), id: self.id.clone() });
        // After this event: the workspace draws this chat again as the thread changes hands.
        window.defer(cx, move |window, cx| {
            let done = workspace
                .update(cx, |workspace, cx| workspace.continue_thread(&thread, &to, &ar_tasks::Role::Operator, cx));
            match done {
                Ok(Ok(_)) => view.update(cx, |this, cx| {
                    this.switch_to = None;
                    this.refresh_placeholder(window, cx);
                    this.runner.update(cx, |runner, cx| runner.queue_user(text, Vec::new(), images, cx));
                    this.input.update(cx, |input, cx| input.clean(window, cx));
                    cx.notify();
                }),
                Ok(Err(err)) => window.push_notification(Notification::error(err), cx),
                Err(_) => {}
            }
        });
    }

    fn answer(&mut self, index: usize, allow: bool, cx: &mut Context<Self>) {
        self.runner.update(cx, |runner, cx| runner.answer(index, allow, cx));
    }

    fn answer_always(&mut self, index: usize, cx: &mut Context<Self>) {
        self.runner.update(cx, |runner, cx| runner.answer_always(index, cx));
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.runner.update(cx, ThreadRunner::stop);
    }

    fn set_model(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(to) = &mut self.switch_to {
            to.model = Some(id.to_owned());
            to.effort = None;
            cx.notify();
            return;
        }
        self.runner.update(cx, |runner, cx| runner.set_model(id, cx));
    }

    fn set_effort(&mut self, effort: &str, cx: &mut Context<Self>) {
        if let Some(to) = &mut self.switch_to {
            to.effort = Some(effort.to_owned());
            cx.notify();
            return;
        }
        self.runner.update(cx, |runner, cx| runner.set_effort(effort, cx));
    }

    /// Picks the agent in the model picker: the thread's own before it starts; after, the one
    /// the next message carries the thread over to (the thread's own again clears it).
    fn select_agent(&mut self, kind: AgentKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.transcript(cx).items.is_empty() {
            if let Some(index) = self.agents.iter().position(|agent| agent.kind == kind) {
                self.runner.update(cx, |runner, cx| runner.select_agent(index, cx));
            }
            return;
        }
        self.switch_to = (Some(kind) != self.agent_kind(cx)).then_some(ContinueWith {
            agent: kind,
            model: None,
            effort: None,
            reason: None,
        });
        self.refresh_placeholder(window, cx);
        cx.notify();
    }

    /// The message box names the agent the next message goes to: the one picked to go on with, or the thread's.
    fn refresh_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = self.shown_agent(cx).map_or_default(|kind| format!("Message {}", kind.name()));
        self.input.update(cx, |input, cx| input.set_placeholder(placeholder, window, cx));
    }

    /// Shows the items from `first` on, which were added or changed.
    fn changed(&mut self, first: usize, cx: &mut Context<Self>) {
        // The items, then what the agent is doing.
        let items = &self.transcript(cx).items;
        let count = items.len() + 1;
        // A call that joins a run of reads changes how the run's first row looks.
        let first = fold::run_at(items, first).map_or(first, |run| run.start.min(first));
        // So does one that joins the turn's work, or ends it.
        let first = self.worked_start(first, cx).unwrap_or(first);
        // The agent's words or a thought sit closer to what follows them in the turn.
        let items = &self.transcript(cx).items;
        let first = match first.checked_sub(1).and_then(|before| items.get(before)) {
            Some(ar_agents::transcript::Item::Agent { .. } | ar_agents::transcript::Item::Thinking { .. }) => first - 1,
            _ => first,
        };
        if self.scroller.read(cx).item_count() > count {
            // The turns opened among the items taken back are forgotten.
            let end = self.transcript(cx).offset + count - 1;
            if !self.worked_open.split_off(&end).is_empty() {
                self.save_worked_open();
            }
        }
        self.scroller.update(cx, |scroller, cx| {
            let known = scroller.item_count();
            if known < count {
                scroller.append(count - known, cx);
            } else if known > count {
                // Items were taken back.
                scroller.reset(count, cx);
                scroller.scroll_to_end(cx);
                return;
            }
            scroller.remeasure_items(first.min(known)..known.min(count), cx);
        });
        self.update_find_documents(first, false, cx);
        cx.notify();
    }

    /// Where the run of work starts that a change at `index` changes: the run
    /// it's in, or the run before it that it ends (the agent's words after a
    /// run end it, and give it its time).
    fn worked_start(&self, index: usize, cx: &App) -> Option<usize> {
        let transcript = self.transcript(cx);
        let at = |index| worked::worked_at(&transcript.items, index, transcript.busy).map(|worked| worked.range.start);
        at(index).into_iter().chain(index.checked_sub(1).and_then(at)).min()
    }

    /// The turn that ended shows its work closed, without its latest step.
    fn busy_changed(&mut self, cx: &mut Context<Self>) {
        let busy = self.thread(cx).is_busy();
        if std::mem::replace(&mut self.busy, busy) == busy {
            return;
        }
        let items = &self.transcript(cx).items;
        let last = items.len().saturating_sub(1);
        // The last run of work, which ran until now.
        let start = items
            .iter()
            .rposition(|item| matches!(item, ar_agents::transcript::Item::Tool(_)))
            .and_then(|tool| worked::worked_at(items, tool, true))
            .map_or(last, |worked| worked.range.start);
        let count = items.len() + 1;
        self.scroller.update(cx, |scroller, cx| {
            let known = scroller.item_count().min(count);
            scroller.remeasure_items(start.min(known)..known, cx);
        });
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        // The agent's questions show in the message box's place while they wait.
        self.sync_questionnaire(window, cx);
        if std::mem::take(&mut self.refocus_input)
            && self.find.is_none()
            && !self.thread(cx).is_done()
            && !self.focus_questionnaire(window, cx)
        {
            self.input.update(cx, |input, cx| input.focus(window, cx));
        }
        // A file opened from the viewer shows in the conversation's place; the
        // conversation, its scroll and the message being written stay as they are.
        let pill = if self.file_open { self.render_chat_pill(window, cx) } else { None };
        let file =
            if self.file_open { self.panel.update(cx, |panel, cx| panel.render_file(pill, window, cx)) } else { None };
        let body = if let Some((log, _)) = &self.log {
            log.clone().into_any_element()
        } else if let Some(file) = file {
            file
        } else if self.agents.is_empty() && !self.thread(cx).is_done() {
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
            let started = !self.transcript(cx).items.is_empty();
            let above = if started {
                let view = cx.entity();
                let cwd = self.cwd.clone();
                let scroller = MessageScroller::new("transcript", self.scroller.clone(), move |index, _, cx| {
                    let transcript = &view.read(cx).runner.read(cx).transcript;
                    match transcript.items.get(index).cloned() {
                        Some(item) => render_item(&item, index, &cwd, cx, &view),
                        None if view.read(cx).runner.read(cx).is_interrupted() => render_carry_on(&view, cx),
                        None => {
                            let runner = view.read(cx).runner.read(cx);
                            let shown = items::running_row_shown(&runner.transcript.items);
                            render_activity(runner.activity(), runner.waiting_on_bot(), shown, cx)
                        }
                    }
                })
                // Items keep the space after them themselves, so a folded one takes none.
                .with_row_style(StyleRefinement::default().pb(px(0.)))
                // Clear of the pill of a bot's tasks, centered over the message box too.
                .when(self.has_running_tasks(cx), |scroller| {
                    scroller.with_jump_button_style(StyleRefinement::default().mb(px(36.)))
                });
                v_flex().child(div().flex_1().min_h_0().child(scroller))
            } else {
                v_flex().justify_end().items_center().pb_6().child(self.render_welcome(cx))
            };
            let space_below = Self::composer_space(started, self.is_recording(), window, cx);
            let find = self.render_find(cx);
            v_flex()
                .flex_1()
                .min_h_0()
                .children(find)
                .child(above.flex_1().min_h_0())
                .child(self.render_composer(window, cx))
                .child(space_below)
                .into_any_element()
        };

        // A bot's own thread has no repo, so no files beside it (its processes are in its column).
        // A review read beside the chat takes the place of that column.
        let side = self.side.is_some().then(|| self.side.as_ref().map(|side| self.render_side(side, cx))).flatten();
        let split = (side.is_some() || (self.show_panel && self.runner.read(cx).bot.is_none())).then(|| {
            use crate::ui::resize_handle::{Split, workspace_width};
            use ar_store::ui_state::Pane;

            if side.is_some() {
                Split::panel(Pane::ChatSide, px(560.), workspace_width(window, cx), window, cx)
            } else {
                Split::panel(Pane::ChatPanel, px(420.), workspace_width(window, cx), window, cx)
            }
        });
        let border = theme.border;
        v_flex().size_full().bg(theme.background).text_color(theme.foreground).child(
            h_flex()
                .relative()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(body))
                .when_some(split, |row, split| {
                    let handle = split.handle(window, cx, Some(Self::hide_panel));
                    if let Some(side) = side {
                        return row
                            .child(
                                div()
                                    .w(split.width)
                                    .flex_none()
                                    .h_full()
                                    .flex()
                                    .border_l_1()
                                    .border_color(border)
                                    .child(side),
                            )
                            .child(handle);
                    }
                    let column = v_flex()
                        .w(split.width)
                        .flex_none()
                        .h_full()
                        .child(div().flex_1().min_h_0().child(self.panel.clone()))
                        .child(self.processes.clone());
                    row.child(column).child(handle)
                }),
        )
    }
}

impl ChatView {
    /// The folder the thread works in: its worktree, or its repo.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The thread's processes, for a bot's column to list.
    pub fn processes(&self) -> &Entity<ProcessesSection> {
        &self.processes
    }

    /// Shows process `id`'s log in the conversation's place, closing a file shown there.
    fn open_log(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.log.as_ref().is_some_and(|(log, _)| log.read(cx).id() == id) {
            return;
        }
        if self.file_open {
            self.panel.update(cx, FilesPanel::close);
        }
        let log = cx.new(|cx| ProcessLog::new(id, window, cx));
        let closed = cx.subscribe(&log, |this, _, LogEvent::Close, cx| {
            this.log = None;
            this.refocus_input = true;
            cx.notify();
        });
        self.log = Some((log, closed));
        cx.notify();
    }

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

/// Writes `image` to `folder`, named by its contents, and returns its path.
fn save_image(folder: &Path, image: &ar_agents::Image) -> std::io::Result<PathBuf> {
    let extension = image.media_type.strip_prefix("image/").unwrap_or("png").replace("jpeg", "jpg");
    let path = folder.join(format!("{}.{extension}", ar_repo::hash::hex(&image.data)));
    if !path.exists() {
        std::fs::create_dir_all(folder)?;
        std::fs::write(&path, &image.data)?;
    }
    Ok(path)
}
