//! A thread at work, whether or not anyone is looking at it: its agent's
//! session, the conversation, the messages on their way to the agent, and
//! the rules the session answers permission requests with.
//!
//! The chat view shows a runner; tasks start runners nobody has open. All
//! that reaches the agent goes through the runner's [`Delivery`]: the
//! user's messages, task messages, comments and review answers, each as soon
//! as the agent can take it in, the waiting ones saved with the thread. The
//! runner reports where its thread stands as [`ThreadEvent`]s, which keep its
//! task in step.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task, WeakEntity};

use crate::agents;
use crate::clock::{now, now_millis};
use crate::reviews::Reviews;
use crate::ui::files::Folder;
use crate::ui::workspace::Catalog;
use ar_agents::decision::{Decision, Reply};
use ar_agents::delivery::{
    BotNotice, Delivery, MessageCard, NoticeBatch, NoticeKind, Origin, PauseNotice, Queued, Steering, Step,
    WorkerRequest,
};
use ar_agents::handoff::{Continuation, HANDOFF_CAP, continuation_prompt};
use ar_agents::policy::ToolPolicy;
use ar_agents::title::TitleRequest;
use ar_agents::transcript::{Activity, Continued, Item, Rewind, ToolStatus, Transcript};
use ar_agents::usage::UsageUpdate;
use ar_agents::{
    AgentKind, Attachment, DetectedAgent, Event, Image, ModelOption, PermissionMode, PlanStep, PromptAnswer, Session,
    StartOptions,
};
use ar_data::Entity as _;
use ar_repo::worktree::{Kept, Landed, Removal};
use ar_store::bots::{BotStore, HANDOFF_REQUEST, bot_prompt, handoff_prompt, needs_rollover, side_prompt};
use ar_store::git_data::{self, GitAction, How, RemovalStatus, WorktreeRemoval};
use ar_store::policy::PolicyStore;
use ar_store::thread_data::{self, ThreadAction, TranscriptAction};
use ar_store::threads::{
    Draft, FirstStart, Participant, Participants, Pause, PausedBy, ThreadMeta, ThreadState, ThreadStore, TitleSource,
    title_from, worktree_name,
};
use ar_tasks::sync::ThreadEvent;
use ar_tools::mcp;
use ar_tools::tasks::ToolRole;

use crate::usage::UsageBook;

/// Paused runners share one pace for automatic recovery, across repos and agents.
#[derive(Default)]
struct LimitResumes {
    paused: Vec<WeakEntity<ThreadRunner>>,
    next: Option<Instant>,
}

impl Global for LimitResumes {}

impl LimitResumes {
    fn resume_next(cx: &mut App) {
        let clock = cx.background_executor().now();
        let resumes = cx.default_global::<Self>();
        if resumes.next.is_some_and(|next| clock < next) {
            return;
        }
        resumes.paused.retain(|runner| runner.upgrade().is_some());
        let now = now();
        let oldest = resumes
            .paused
            .clone()
            .into_iter()
            .filter_map(|runner| {
                let runner = runner.upgrade()?;
                let thread = runner.read(cx);
                let pause = thread.pause.as_ref()?;
                (thread.auto_resumes < MAX_AUTO_RESUMES
                    && thread.ready_after_limit(pause, now, cx)
                    && thread.has_limit_work(pause))
                .then_some((pause.since, runner))
            })
            .min_by_key(|(since, _)| *since);
        if let Some((_, runner)) = oldest {
            cx.default_global::<Self>().next = Some(clock + LIMIT_RESUME_SPACING);
            runner.update(cx, |runner, cx| {
                runner.auto_resumes += 1;
                runner.resume_after_limit(cx);
            });
            cx.spawn(async |cx| {
                cx.background_executor().timer(LIMIT_RESUME_SPACING).await;
                cx.update(Self::resume_next);
            })
            .detach();
        }
    }
}

/// What every thread shares: the agents, their models, where the app
/// listens for the tool server it gives them, and where threads and the
/// repos' rules are kept.
#[derive(Clone)]
pub struct SharedContext {
    pub agents: Vec<DetectedAgent>,
    pub catalog: Entity<Catalog>,
    pub app_socket: Option<PathBuf>,
    pub store: ThreadStore,
    pub policies: PolicyStore,
    pub reviews: Entity<Reviews>,
}

/// A thread to run: a new one, or one from an earlier run.
pub struct ThreadInit {
    pub id: String,
    pub meta: Option<ThreadMeta>,
    /// The newest items of its conversation, from place `offset` on.
    pub items: Vec<Item>,
    pub offset: usize,
    /// The bot whose thread it is: known from the start, since what waits
    /// for the thread's agent may start its session at once.
    pub bot: Option<BotLink>,
}

impl ThreadInit {
    /// A thread that hasn't started.
    pub fn new(id: String) -> Self {
        Self { id, meta: None, items: Vec::new(), offset: 0, bot: None }
    }
}

/// How many of a thread's newest items it opens with, and how many more each
/// scroll to the top brings: a window comfortably past what the chat shows.
pub const TRANSCRIPT_PAGE: usize = 200;

/// The thread changed in a way worth saving: a message was sent, the agent
/// gave its session id, or a turn ended.
#[derive(Debug, Clone, Copy)]
pub struct SaveThread;

/// The agent moved to another folder, such as a worktree; `None` for the repo's.
#[derive(Debug, Clone)]
pub struct MoveWorkspace(pub Option<PathBuf>);

/// Earlier items came in front of the conversation's, this many: the chat
/// keeps its place.
#[derive(Debug, Clone, Copy)]
pub struct ItemsPrepended(pub usize);

/// The conversation changed from this item on (an item past the end means
/// only what the agent is doing changed).
#[derive(Debug, Clone, Copy)]
pub struct ItemsChanged(pub usize);

impl EventEmitter<SaveThread> for ThreadRunner {}
impl EventEmitter<MoveWorkspace> for ThreadRunner {}
impl EventEmitter<ItemsChanged> for ThreadRunner {}
impl EventEmitter<ItemsPrepended> for ThreadRunner {}
impl EventEmitter<ThreadEvent> for ThreadRunner {}

/// One thread: a conversation with one agent, in one repo.
pub struct ThreadRunner {
    id: String,
    created: i64,
    pub agents: Vec<DetectedAgent>,
    /// The agent of the thread, among `agents`; fixed once it has started.
    active: usize,
    /// The model and effort picked for the thread, passed on when its session starts.
    model_choice: Option<String>,
    effort_choice: Option<String>,
    /// The permission mode the running session works in, as started, switched
    /// or as the agent said: brought in line with the app's before each message.
    session_mode: Option<PermissionMode>,
    pub catalog: Entity<Catalog>,
    /// The reviews agents asked for, the thread's among them.
    pub reviews: Entity<Reviews>,
    app_socket: Option<PathBuf>,
    store: ThreadStore,
    policies: PolicyStore,
    /// The rules the repo's sessions answer permission requests with.
    policy: ToolPolicy,
    /// The repo folder.
    cwd: PathBuf,
    /// The folder the thread works in.
    folder: Entity<Folder>,
    /// Whether the user asked to stop the turn, which then ends as stopped.
    stopping: bool,
    /// What the stopped turn's line says when someone other than the user
    /// stopped it, such as "Stopped by Hubie: pausing all work".
    stop_note: Option<String>,
    /// Whether the thread is marked done; a new message reopens it.
    finished_at: Option<i64>,
    /// Whether the thread's first session starts in a new git worktree, which its agent makes.
    pub in_worktree: bool,
    /// The folder the agent's session was started in, when it isn't the
    /// repo's: the session of an agent that carries the thread on starts
    /// in the folder the thread works in, and is resumed there.
    session_folder: Option<PathBuf>,
    /// The first item changed since the thread was last saved.
    unsaved_from: Option<usize>,
    session: Option<Session>,
    pub transcript: Transcript,
    delivery: Delivery,
    /// The user's last message sent in this run of the app, with its files, to retry it.
    last_sent: Option<Queued>,
    /// Where the next session resumes the conversation up to, after messages were taken back.
    resume_at: Option<String>,
    events_task: Option<Task<()>>,
    /// Which of its sessions the thread listens to, counting them: a session
    /// it stopped listening to isn't heard again, even for what it had
    /// already said (its exit, when the thread ended it).
    listening: u64,
    routing_turn: Option<ar_tasks::routing_history::Turn>,
    work_usage: ar_agents::WorkUsage,
    /// The models the agent said the turn ran on, for the task it works on.
    models_used: Vec<String>,
    /// Whether the worktree of a done thread can be removed, once checked.
    worktree_removal: Option<Removal>,
    /// Follows the folder's reads for the removal check, while the thread is done.
    folder_watch: Option<gpui::Subscription>,
    /// The last removal of its worktree asked for, by the user or the app:
    /// what the git connector says of it.
    removal: Entity<crate::data::Live<Option<WorktreeRemoval>>>,
    /// What the record said when last followed, to act on its changes once.
    removal_record: Option<WorktreeRemoval>,
    /// Whether the user asked for that removal in this run of the app: a
    /// failure shows in the conversation.
    removal_asked: bool,
    /// The bot whose thread this is, if it's one's.
    pub bot: Option<BotLink>,
    /// Whether the session was started fresh, rather than resumed.
    fresh_session: bool,
    /// A bot's handoff to its next session, while it writes it: out of the conversation.
    handoff: Option<Handoff>,
    /// Holds delivery between bot turns until the context report arrives or times out.
    rollover_check: Option<Task<()>>,
    /// No handoff starts until another message of the conversation has gone to
    /// the agent: the last one was stopped or refused by the agent's usage
    /// limit, or the session is the fresh one it led to.
    handoff_put_off: bool,
    /// Set by the agent saying its usage limit refused the running turn.
    limit_hit: Option<LimitHit>,
    /// What the agent said about its usage as its limit last refused a turn,
    /// which the app's usage book may not have taken in yet as the pause comes.
    limit_usage: Option<UsageUpdate>,
    /// How much work the agent started goes on outside its turn, as it last
    /// said: it takes up its work again by itself when that ends.
    background_work: usize,
    /// How many times in a row the thread went on by itself after a usage
    /// limit and was refused again; it waits longer each time, and stops at
    /// [`MAX_AUTO_RESUMES`] for the user.
    auto_resumes: u32,
    /// Set while the agent's usage limit holds the thread; it goes on when the limit resets.
    pause: Option<Pause>,
    /// Adds the reset note to the bot's batch or the first message released.
    limit_reset_note: bool,
    /// Whether the conversation shows the error of the usage limit that holds
    /// the thread, or held it until it went on and was refused again: it
    /// shows once, until a turn goes through.
    limit_shown: bool,
    /// Wakes a paused thread every [`LIMIT_TICK`] at most to look at the wall
    /// clock: one long timer would run late after the machine slept.
    resume_timer: Option<Task<()>>,
    pause_notices: Vec<PauseNotice>,
    notice_timer: Option<Task<()>>,
    saved_notices: Option<NoticeBatch>,
    /// Follows the agent's usage while the thread is paused: a fresh read
    /// saying the limit is gone lets it go on at once.
    usage_watch: Option<gpui::Subscription>,
    /// When a paused thread may go on by itself at the earliest, in Unix
    /// seconds: later each time going on by itself was refused again.
    resume_after: i64,
    /// When a paused thread next has its agent's usage read again, in Unix seconds.
    next_usage_read: i64,
    /// Saves what the agent is writing once [`STREAM_SAVE`] has passed since it started
    /// changing; any other save takes its place.
    stream_save: Option<Task<()>>,
    /// Whether its last turn was cut short by the agent or the app ending, such as
    /// the app quitting mid-turn, until something is sent again.
    interrupted: bool,
    /// The continuation to send when the startup scheduler reaches this thread.
    restart_message: Option<String>,
    /// Its name as saved, for when its first message isn't at hand.
    title: Option<String>,
    /// Who named it: until something does, its first message does.
    title_source: TitleSource,
    /// The request for its name is out.
    naming: bool,
    /// The waiting messages and whether they were held, as last saved.
    saved_queue: (Vec<Queued>, bool),
    /// Who its agent works with: who started it, and the operator once they write in it or answer it.
    participants: Participants,
    task_party: Option<Participant>,
    /// The requests its agent waits on that went to its bot rather than the
    /// operator, by request id, with the bot's name. The operator may still
    /// answer them; any other waits on the operator.
    routed: HashMap<String, String>,
}

/// What names a chat from its first turn: its one message and the agent's
/// reply to it, from the conversation's `items` (the whole of it, from item
/// `offset` 0); none when the conversation holds more than the first turn,
/// or no reply yet.
fn first_turn_title_request(items: &[Item], offset: usize) -> Option<TitleRequest> {
    if offset != 0 {
        return None;
    }
    let mut users = items.iter().filter(|item| matches!(item, Item::User { .. }));
    let (Some(Item::User { text, .. }), None) = (users.next(), users.next()) else { return None };
    let reply: Vec<&str> = items
        .iter()
        .filter_map(|item| match item {
            Item::Agent { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.trim().is_empty() || reply.is_empty() {
        return None;
    }
    Some(TitleRequest { user: text.clone(), reply: reply.join("\n\n") })
}

/// What a thread was before it went on with another agent, to go back to if that agent can't start.
struct Handing {
    pause: Option<Pause>,
    active: usize,
    model_choice: Option<String>,
    effort_choice: Option<String>,
    in_worktree: bool,
    session_folder: Option<PathBuf>,
    interrupted: bool,
    restart_message: Option<String>,
    limit_shown: bool,
    /// The session's id, checkpoint, model and effort, as the transcript had them.
    session: (Option<String>, Option<String>, Option<String>, Option<String>),
}

/// What came of asking a thread to go on past a usage limit's pause ([`ThreadRunner::go_on_if_free`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoOn {
    /// No usage limit held it.
    NotPaused,
    /// The limit was gone: it went on.
    WentOn,
    /// The agent's usage says it's still limited: until then, if known.
    Limited { until: Option<i64> },
    /// Someone paused it ([`Pause::label`] says who), until it's resumed or `until`.
    Held { label: String, until: Option<i64> },
}

impl GoOn {
    /// What a tool that asked the thread to go on tells its caller, if anything.
    pub fn answer(self, now: i64) -> Option<String> {
        match self {
            Self::Held { label, until } => Some(format!(
                "It's paused ({label}){}: it and what's sent to it wait until it's resumed (task_resume, or Resume in \
                 the thread).",
                until.map_or_default(|until| format!(
                    " until {} local time (in {})",
                    crate::usage::clock_time(until, now),
                    crate::usage::span(until - now)
                )),
            )),
            Self::NotPaused => None,
            Self::WentOn => Some("Its agent's usage limit had paused it; the limit is gone, so it went on.".into()),
            Self::Limited { until: Some(until) } => Some(format!(
                "It's paused by its agent's usage limit, which resets at {} local time (in {}); it goes on by itself then.",
                crate::usage::clock_time(until, now),
                crate::usage::span(until - now),
            )),
            Self::Limited { until: None } => Some(
                "It's paused by its agent's usage limit; it goes on by itself once the agent's usage says the limit is gone."
                    .into(),
            ),
        }
    }
}

/// Who a thread goes on with, in place of its agent: another agent, or the
/// same one with another model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinueWith {
    pub agent: AgentKind,
    /// One of the agent's models, by id or name; its default when `None`.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Why, when whoever asks says; by default what stopped the thread.
    pub reason: Option<String>,
}

/// The usage limit that refused a turn, as the agent said: when it resets, if it did.
#[derive(Debug, Clone, Copy)]
struct LimitHit {
    until: Option<i64>,
}

/// A bot handing over to its next session: the turn of the session that
/// ends in which it brings its memory up to date and writes the next one's
/// first message. The thread shows as working, and none of the turn joins
/// its conversation.
struct Handoff {
    /// What the bot does in that turn; its last reply is the handoff.
    turn: Transcript,
    /// The user stopped it: the session stays.
    stopped: bool,
}

/// A bot's thread: its sessions start with the bot's instructions and
/// memory, and get the bot's tools.
#[derive(Debug, Clone)]
pub struct BotLink {
    pub store: BotStore,
    pub id: String,
    /// Set for one of the bot's side threads: what it's for.
    pub side: Option<SideOf>,
}

/// What a bot's side thread is for: one ticket's exchanges, reported to the main thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideOf {
    /// The ticket's key (`t42`) and how it's shown (`AH-42`).
    pub ticket: String,
    pub label: String,
    /// The bot's main thread.
    pub main: String,
}

impl BotLink {
    /// What the bot's next session starts with: who it is, its instructions and its memory,
    /// and its last handoff unless the session has it as its first message (`handed_over`).
    fn prompt(&self, handed_over: bool) -> Option<String> {
        let bot = self.store.get(&self.id)?;
        let (memory, cut) = self.store.memory_index(&self.id);
        // A side thread is short-lived: no handoff, its own preamble.
        let checkpoint = self.store.checkpoint(&self.id).filter(|_| !handed_over && self.side.is_none());
        let mut text = bot_prompt(
            &bot,
            &self.store.instructions(&self.id),
            &memory,
            cut,
            checkpoint.as_deref(),
            &self.store.home(&self.id),
        );
        if let Some(side) = &self.side {
            text.push_str(&side_prompt(&side.label, &side.main));
        }
        Some(text)
    }

    /// Notes when the bot's session started, or that it has none.
    fn set_session_started(&self, started: Option<i64>) {
        if self.side.is_some() {
            return;
        }
        if let Some(mut bot) = self.store.get(&self.id) {
            bot.session_started = started;
            if let Err(err) = self.store.save(&bot) {
                tracing::error!("Could not save the bot {}: {err}", self.id);
            }
        }
    }

    fn session_started(&self) -> Option<i64> {
        if self.side.is_some() {
            return None;
        }
        self.store.get(&self.id).and_then(|bot| bot.session_started)
    }

    /// The bot goes on with another agent: its record follows its thread.
    fn set_agent(&self, agent: AgentKind, model: Option<String>, effort: Option<String>) {
        if self.side.is_some() {
            return;
        }
        if let Some(mut bot) = self.store.get(&self.id) {
            (bot.agent, bot.model, bot.effort, bot.session_started) = (agent, model, effort, None);
            if let Err(err) = self.store.save(&bot) {
                tracing::error!("Could not save the bot {}: {err}", self.id);
            }
        }
    }
}

/// How a restored thread's first session starts: as its first message decided
/// when it was saved, a ticket's with no decision kept (saved before they were)
/// in a worktree where its agent can; any other as a new one.
fn restored_start(saved: Option<FirstStart>, first_ticket_message: bool, worktrees: bool) -> FirstStart {
    saved.filter(|_| first_ticket_message).unwrap_or(FirstStart { worktree: first_ticket_message && worktrees })
}

impl ThreadRunner {
    pub fn new(
        app: SharedContext,
        cwd: PathBuf,
        thread: ThreadInit,
        folder: Entity<Folder>,
        policy: ToolPolicy,
        cx: &mut Context<Self>,
    ) -> Self {
        let SharedContext { agents, catalog, app_socket, store, policies, reviews } = app;
        let meta = thread.meta;
        // A thread keeps its own agent; a new one starts with the first enabled.
        let kind = meta.as_ref().map(|meta| meta.agent);
        let active = kind.and_then(|kind| agents.iter().position(|agent| agent.kind == kind)).unwrap_or_default();
        // What a bot's worker asks goes to the bot, as the agent asks again; the operator's questions wait to be answered.
        let for_bot =
            meta.as_ref().is_some_and(|meta| !meta.participants.has_operator() && meta.participants.bot().is_some());
        let restart_message = meta
            .as_ref()
            .filter(|meta| meta.resume_on_start && meta.state == ThreadState::Interrupted && meta.paused.is_none())
            .map(|meta| restart_message(&thread.items, meta.session_id.is_some(), !for_bot));
        let holds = restart_message.is_some() && !for_bot;
        let mut transcript = Transcript::restore_holding(thread.offset, thread.items, holds);
        transcript.session_id = meta.as_ref().and_then(|meta| meta.session_id.clone());
        transcript.checkpoint = meta.as_ref().and_then(|meta| meta.checkpoint.clone());
        transcript.plan = meta.as_ref().map_or_default(|meta| meta.plan.clone());
        // Messages still waiting from before the app stopped go on now, unless a
        // usage limit, or a stopped or failed turn, holds them.
        let stored = crate::data::database().read(|read| thread_data::queue(read, &thread.id)).unwrap_or_else(|err| {
            tracing::error!("Could not read the thread's waiting messages: {err}");
            thread_data::StoredQueue::default()
        });
        let held = stored.held && (!stored.items.is_empty() || stored.notices.is_some());
        let saved_queue = (stored.items.clone(), held);
        let pending = stored.items;
        // A saved ticket whose first message is still queued starts with the ticket profile.
        let first_ticket_message = transcript.session_id.is_none()
            && transcript.offset == 0
            && transcript.items.is_empty()
            && pending.first().is_some_and(|message| message.origin == Origin::Task);
        let first_start = restored_start(
            meta.as_ref().and_then(|meta| meta.first_start),
            first_ticket_message,
            kind.and_then(agents::adapter).is_some_and(ar_agents::Adapter::worktrees),
        );
        let pause = meta
            .as_ref()
            .and_then(|meta| meta.paused.clone())
            .filter(|_| meta.as_ref().is_some_and(|meta| meta.state != ThreadState::Done));
        let agent_enabled = kind.is_some_and(|kind| {
            agents.iter().any(|agent| agent.kind == kind)
                && crate::data::settings().read(|settings| settings.agent_enabled(kind))
        });
        let resume = !pending.is_empty()
            && pause.is_none()
            && !held
            && restart_message.is_none()
            && agent_enabled
            && meta.as_ref().is_some_and(|meta| !matches!(meta.state, ThreadState::Done | ThreadState::Failed));
        let mut delivery = Delivery::restore(pending);
        delivery.set_pause_renderer(render_pause_notices);
        delivery.set_request_filter(worker_request_waits);
        let saved_notices = stored.notices;
        delivery.restore_notices(saved_notices.clone());
        // A chat with no repo has its sessions in a folder of its own.
        let session_folder = meta
            .as_ref()
            .and_then(|meta| meta.session_folder.clone())
            .or_else(|| ar_store::settings::is_no_repo(&cwd).then(|| ar_store::settings::no_repo_folder(&thread.id)));
        let removal = {
            let id = thread.id.clone();
            crate::data::Live::new(&[WorktreeRemoval::KIND], move |read| git_data::removal(read, &id), cx)
        };
        cx.observe(&removal, |this: &mut Self, _, cx| this.on_removal(cx)).detach();
        let mut this = Self {
            id: thread.id,
            created: meta.as_ref().map_or_else(now, |meta| meta.created),
            agents,
            active,
            model_choice: meta.as_ref().and_then(|meta| meta.model.clone()),
            effort_choice: meta.as_ref().and_then(|meta| meta.effort.clone()),
            session_mode: None,
            catalog,
            reviews,
            app_socket,
            store,
            policies,
            policy,
            cwd,
            folder,
            stopping: false,
            stop_note: None,
            finished_at: meta.as_ref().filter(|meta| meta.state == ThreadState::Done).map(ThreadMeta::finished_at),
            in_worktree: first_start.worktree,
            session_folder,
            unsaved_from: None,
            session: None,
            transcript,
            delivery,
            last_sent: None,
            resume_at: None,
            events_task: None,
            listening: 0,
            routing_turn: None,
            work_usage: ar_agents::WorkUsage::default(),
            models_used: Vec::new(),
            worktree_removal: None,
            folder_watch: None,
            removal,
            removal_record: None,
            removal_asked: false,
            bot: thread.bot,
            fresh_session: false,
            handoff: None,
            rollover_check: None,
            handoff_put_off: false,
            limit_hit: None,
            limit_usage: None,
            background_work: 0,
            auto_resumes: 0,
            limit_shown: pause.as_ref().is_some_and(Pause::is_limit),
            pause,
            limit_reset_note: false,
            resume_timer: None,
            pause_notices: Vec::new(),
            notice_timer: None,
            saved_notices,
            usage_watch: None,
            resume_after: 0,
            next_usage_read: 0,
            stream_save: None,
            interrupted: meta.as_ref().is_some_and(|meta| meta.state == ThreadState::Interrupted),
            restart_message,
            saved_queue,
            title: meta.as_ref().map(|meta| meta.title.clone()),
            title_source: meta.as_ref().map_or_default(|meta| meta.title_source),
            naming: false,
            participants: meta.as_ref().map_or_default(|meta| meta.participants.clone()),
            task_party: None,
            routed: HashMap::new(),
        };
        if held || this.restart_message.is_some() {
            let _ = this.delivery.stopped();
        }
        if this.is_done() {
            this.check_worktree(cx);
        }
        if this.pause.is_some() {
            let _ = this.delivery.stopped();
            // Its time may have come while the app was closed: the first tick goes on then.
            this.arm_pause(cx);
        }
        if resume {
            let steps = this.delivery.release();
            this.run(steps, cx);
        }
        this.arm_notice_timer(cx);
        this
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The repo folder the thread works in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The message being written in the thread: its own once it has
    /// started (`started`), the repo's new thread's before.
    pub fn draft(&self, started: bool) -> Option<Draft> {
        let thread = started.then_some(self.id.as_str());
        crate::data::database().read(|read| thread_data::draft(read, &self.cwd, thread)).unwrap_or_else(|err| {
            tracing::error!("Could not read the thread's draft: {err}");
            None
        })
    }

    /// Saves the message being written, through a thread action; once the
    /// thread has started, the new thread's draft it began as is done with.
    pub fn save_draft(&self, started: bool, draft: &Draft) -> Result<(), ar_data::Error> {
        let thread = started.then(|| self.id.clone());
        let action = ThreadAction::SaveDraft { repo: self.cwd.clone(), thread, draft: draft.clone() };
        crate::data::database().apply(&ar_data::Actor::Operator, &action).map(drop)
    }

    /// The thread's private folder for notes, drafts and intermediate files.
    pub fn scratch(&self) -> PathBuf {
        self.store.scratch_dir(&self.cwd, &self.id)
    }

    pub fn folder(&self) -> &Entity<Folder> {
        &self.folder
    }

    pub fn activity(&self) -> Option<Activity> {
        if self.handoff.is_some() {
            return Some(Activity::HandingOver);
        }
        self.transcript.activity()
    }

    pub fn active(&self) -> usize {
        self.active
    }

    /// Offers `agents` instead, while the thread hasn't started: its choice stays if it's still there.
    pub fn set_agents_if_new(&mut self, agents: Vec<DetectedAgent>, cx: &mut Context<Self>) {
        if !self.transcript.items.is_empty() || self.session.is_some() {
            return;
        }
        let kind = self.agent_kind();
        self.active = kind.and_then(|kind| agents.iter().position(|agent| agent.kind == kind)).unwrap_or_default();
        self.agents = agents;
        cx.notify();
    }

    /// Adds those of `agents` the thread doesn't know, such as one turned on
    /// after it started, which it can go on with.
    pub fn know_agents(&mut self, agents: &[DetectedAgent]) {
        for agent in agents {
            if !self.agents.iter().any(|known| known.kind == agent.kind) {
                self.agents.push(agent.clone());
            }
        }
    }

    pub fn agent_kind(&self) -> Option<AgentKind> {
        self.agents.get(self.active).map(|agent| agent.kind)
    }

    /// The model the agent reported, using its picker id when known.
    pub(crate) fn reported_model(&self) -> Option<String> {
        self.transcript.current_model().map(|model| model.id.clone()).or_else(|| self.transcript.model.clone())
    }

    pub fn is_done(&self) -> bool {
        self.finished_at.is_some()
    }

    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }

    /// Whether the session's agent takes a message during a turn, instead
    /// of after it.
    pub fn steers(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.steering() != Steering::BetweenTurns)
    }

    /// Whether the agent is working on a turn.
    pub fn is_busy(&self) -> bool {
        self.transcript.busy
    }

    /// The thread as its repo's list shows it; `None` before its first message.
    pub fn meta(&self, cx: &App) -> Option<ThreadMeta> {
        // Its first message names it; when that isn't at hand, the name it has.
        let title = if self.transcript.offset == 0 && !self.title_source.is_named() {
            self.transcript
                .items
                .iter()
                .find_map(|item| match item {
                    Item::User { text, attachments, .. } => {
                        let first = if text.is_empty() { attachments.join(", ") } else { text.clone() };
                        Some(title_from(&first))
                    }
                    _ => None,
                })
                .or_else(|| self.title.clone())
                // A first message that is still queued.
                .or_else(|| {
                    let first = self.delivery.pending().find(|message| message.origin != Origin::Handoff)?;
                    Some(title_from(&first.text)).filter(|title| !title.is_empty())
                })?
        } else {
            self.title.clone()?
        };
        Some(ThreadMeta {
            id: self.id.clone(),
            agent: self.agent_kind()?,
            title,
            title_source: self.title_source,
            created: self.created,
            updated: now(),
            finished_at: self.finished_at,
            session_id: self.transcript.session_id.clone(),
            model: self.model_choice.clone(),
            effort: self.effort_choice.clone().or_else(|| self.transcript.effort.clone()),
            workspace: Some(self.folder.read(cx).path().to_path_buf()).filter(|folder| *folder != self.cwd),
            session_folder: self.session_folder.clone(),
            branch: self.folder.read(cx).info.branch.clone(),
            state: self.state(),
            resume_on_start: self.restart_message.is_some(),
            plan: self.transcript.plan.clone(),
            checkpoint: self.transcript.checkpoint.clone(),
            paused: self.pause.clone(),
            participants: self.participants.clone(),
            first_start: self.transcript.session_id.is_none().then_some(FirstStart { worktree: self.in_worktree }),
        })
    }

    /// Takes the name a rename gave the thread, kept in the data layer, as its own.
    pub fn set_title(&mut self, title: &str, source: TitleSource) {
        if source.rank() >= self.title_source.rank() {
            self.title = Some(title.to_owned());
            self.title_source = source;
        }
    }

    /// What its first turn made of the chat to ask its agent's CLI for a name
    /// with, when the chat is one the app names: a person's own, or a bot's
    /// with the person, and not a ticket's; with its first line still its
    /// name, and nothing but that turn in it. A chat is asked once: a later
    /// turn, or a restart, doesn't ask again for one that went unnamed.
    fn title_request(&self) -> Option<TitleRequest> {
        let operator = self.participants.is_empty() || self.participants.has_operator();
        if self.title_source.is_named() || self.naming || self.task_party.is_some() || !operator {
            return None;
        }
        first_turn_title_request(&self.transcript.items, self.transcript.offset)
    }

    /// After the chat's first turn, asks its agent's CLI for a short name in
    /// the background; the first line stays its name until one comes, and if
    /// none does.
    fn name_after_first_turn(&mut self, cx: &mut Context<Self>) {
        let (Some(request), Some(agent)) = (self.title_request(), self.agents.get(self.active).cloned()) else {
            return;
        };
        self.naming = true;
        let asked = cx.background_spawn(async move { agents::name_chat(&agent, &request) });
        cx.spawn(async move |this, cx| {
            let name = asked.await;
            let _ = this.update(cx, |this, cx| this.named(name, cx));
        })
        .detach();
    }

    fn named(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        self.naming = false;
        let Some(name) = name else { return };
        let action = ThreadAction::Rename { id: self.id.clone(), title: name, source: TitleSource::Auto };
        match crate::data::database().apply(&ar_data::Actor::App, &action) {
            Ok(applied) if !applied.changes.changes.is_empty() => {
                let stored = crate::data::database().read(|read| read.get::<thread_data::StoredThread>(&self.id));
                if let Ok(Some(stored)) = stored {
                    self.set_title(&stored.meta.title, stored.meta.title_source);
                    cx.notify();
                }
            }
            Ok(_) => tracing::info!("The chat was named already; the automatic name isn't used"),
            // A chat that isn't saved yet has no record to name.
            Err(err) => tracing::info!("Could not name the chat: {err}"),
        }
    }

    /// Who the thread's agent works with.
    pub fn participants(&self) -> &Participants {
        &self.participants
    }

    /// Adds `who` to the thread's participants, saving it when they're new.
    pub fn join(&mut self, who: Participant, cx: &mut Context<Self>) {
        if self.participants.join(who) {
            cx.emit(SaveThread);
        }
    }

    /// Whether the thread works a bot's ticket: it has no `request_review`, and finishes with
    /// `task_complete` for the bot to open the review.
    fn works_for_bot(&self) -> bool {
        matches!(self.task_party, Some(Participant::Bot(_)))
    }

    /// Replaces the task's participant and returns any requests the new assignee needs.
    pub fn set_task_party(
        &mut self,
        party: Option<Participant>,
        cx: &mut Context<Self>,
    ) -> Vec<ar_agents::PermissionRequest> {
        self.task_party.clone_from(&party);
        let Some(party) = party else { return Vec::new() };
        if self.participants.starter() == Some(&party) {
            return Vec::new();
        }
        self.participants = Participants::started_by(party);
        self.routed.clear();
        cx.emit(SaveThread);
        cx.notify();
        self.transcript.requests().cloned().collect()
    }

    /// Where the thread stands.
    pub fn state(&self) -> ThreadState {
        if self.is_done() {
            return ThreadState::Done;
        }
        if self.transcript.busy {
            // A crash while the interrupt is on its way must honor Stop. A bot's handoff
            // isn't a turn of the conversation: cut short, there's nothing to go on with.
            let idle = self.stopping || self.handoff.is_some();
            return if idle { ThreadState::Idle } else { ThreadState::Running };
        }
        if self.pause.is_some() {
            return ThreadState::Paused;
        }
        match self.transcript.items.last() {
            Some(Item::Error { .. }) => ThreadState::Failed,
            Some(Item::Tool(tool)) if tool.status == ToolStatus::Interrupted => ThreadState::Interrupted,
            _ if self.interrupted => ThreadState::Interrupted,
            _ => ThreadState::Idle,
        }
    }

    /// Whether this thread can be archived as done.
    pub fn can_mark_done(&self) -> bool {
        self.bot.is_none() && !self.is_busy() && !self.is_done()
    }

    /// Marks the thread done, archiving it; a new message reopens it.
    pub fn mark_done(&mut self, cx: &mut Context<Self>) {
        if !self.can_mark_done() {
            return;
        }
        self.finished_at = Some(now());
        self.forget_restart();
        self.end_pause(cx);
        cx.emit(SaveThread);
        cx.emit(ThreadEvent::MarkedDone);
        self.check_worktree(cx);
        cx.notify();
    }

    /// Reopens an archived thread without sending a message or starting its agent.
    pub fn reopen(&mut self, cx: &mut Context<Self>) {
        if self.finished_at.take().is_some() {
            self.worktree_removal = None;
            self.folder_watch = None;
            cx.emit(SaveThread);
            cx.notify();
        }
    }

    /// Whether the done thread's worktree can go: its work committed, and
    /// merged or pushed, as the git connector last read its folder; read again now.
    fn check_worktree(&mut self, cx: &mut Context<Self>) {
        let folder = self.folder.clone();
        if folder.read(cx).path() == self.cwd {
            self.worktree_removal = None;
            return;
        }
        self.worktree_removal.clone_from(&folder.read(cx).removal);
        // The removal check follows the folder's reads.
        self.folder_watch = Some(cx.observe(&folder, |this, folder, cx| {
            if this.is_done() {
                this.worktree_removal.clone_from(&folder.read(cx).removal);
                cx.notify();
            }
        }));
        folder.update(cx, Folder::refresh);
    }

    /// Where the done thread's worktree's work landed, when it can be removed.
    pub fn removable_worktree(&self) -> Option<&Landed> {
        match &self.worktree_removal {
            Some(Removal::Safe(landed)) if self.is_done() && !self.removal_pending() => Some(landed),
            _ => None,
        }
    }

    /// Whether a removal of its worktree waits for the git connector.
    fn removal_pending(&self) -> bool {
        self.removal_record.as_ref().is_some_and(|removal| removal.status == RemovalStatus::Pending)
    }

    /// The done thread's worktree, kept because removing it would lose work, and why.
    pub fn kept_worktree(&self, cx: &App) -> Option<(PathBuf, Kept)> {
        let removal = self.removal.read(cx).get().as_ref()?;
        let RemovalStatus::Kept { kept } = removal.status else { return None };
        (self.is_done() && git_data::same_path(&removal.folder, self.folder.read(cx).path()))
            .then(|| (removal.folder.clone(), kept))
    }

    /// Removes the worktree the sidebar's menu found safe to, if the thread
    /// is still done and works in it.
    pub fn remove_checked_worktree(&mut self, folder: &Path, landed: Landed, cx: &mut Context<Self>) {
        if self.is_done() && self.folder.read(cx).path() == folder {
            self.worktree_removal = Some(Removal::Safe(landed));
            self.remove_worktree(cx);
        }
    }

    /// Removes the done thread's worktree, ending its session first: a git
    /// action whose effect the git connector carries out (checking again
    /// first). Once done the thread goes back to the repo's folder (its
    /// branch stays); a failure shows as an error.
    pub fn remove_worktree(&mut self, cx: &mut Context<Self>) {
        if self.removable_worktree().is_some() {
            self.ask_removal(How::Asked, cx);
        }
    }

    /// Removes the done thread's kept worktree all the same, as the user
    /// confirmed: what isn't committed in it is lost; its branch stays.
    pub fn force_remove_worktree(&mut self, cx: &mut Context<Self>) {
        if self.kept_worktree(cx).is_some() {
            self.ask_removal(How::Forced, cx);
        }
    }

    fn ask_removal(&mut self, how: How, cx: &mut Context<Self>) {
        self.end_idle_session();
        self.worktree_removal = None;
        let info = &self.folder.read(cx).info;
        let (folder, branch) = (info.folder.clone(), info.branch.clone());
        let action = GitAction::RemoveWorktree { thread: self.id.clone(), folder, branch, how };
        if let Err(err) = crate::data::database().apply(&ar_data::Actor::Operator, &action) {
            let changed = self.push_error(format!("Couldn't remove the worktree: {err}"));
            self.changed(changed, cx);
            return;
        }
        self.removal_asked = true;
        cx.notify();
    }

    /// Ends the thread's session, which waits for nothing, so its worktree can go.
    fn end_idle_session(&mut self) {
        if self.session.is_some() && !self.is_busy() {
            self.stop_listening();
            self.session = None;
            self.delivery.ended();
        }
    }

    /// Ends the session of a thread whose worktree goes: at once when it
    /// waits, and after its stopped turn when its ticket's done, so the agent
    /// lets go of the folder (a Claude Code session keeps it locked).
    fn end_session_for_removal(&mut self, cx: &mut Context<Self>) {
        if self.stopping && self.session.is_some() {
            self.end_session(cx);
        } else {
            self.end_idle_session();
        }
    }

    /// Follows what the git connector says of the removal of its worktree:
    /// asked, its session ends; done, the thread goes back to its repo's
    /// folder; failed, the user who asked hears why.
    fn on_removal(&mut self, cx: &mut Context<Self>) {
        let Some(removal) = self.removal.read(cx).get().clone() else {
            self.removal_record = None;
            return;
        };
        let here = git_data::same_path(&removal.folder, self.folder.read(cx).path());
        let changed = self.removal_record.as_ref() != Some(&removal);
        self.removal_record = Some(removal.clone());
        if !changed || !here {
            return;
        }
        match &removal.status {
            RemovalStatus::Pending => self.end_session_for_removal(cx),
            RemovalStatus::Done => {
                self.end_session_for_removal(cx);
                cx.emit(MoveWorkspace(None));
                cx.emit(SaveThread);
            }
            RemovalStatus::Failed { message } => {
                if self.removal_asked && !removal.auto {
                    let changed = self.push_error(message.clone());
                    self.changed(changed, cx);
                }
                self.check_worktree(cx);
            }
            RemovalStatus::Kept { .. } => {}
        }
        if removal.status != RemovalStatus::Pending {
            self.removal_asked = false;
        }
        cx.notify();
    }

    /// Makes the thread's worktree again from its branch if the app removed
    /// it as the thread was done, now that its agent runs again: the folder
    /// it's back in, which the thread follows.
    fn restore_worktree(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        let removal = self.removal.read(cx).get().clone()?;
        if removal.status != RemovalStatus::Done || removal.folder.exists() {
            return None;
        }
        let branch = removal.branch.as_deref()?;
        let restored = ar_repo::worktree::restore(&self.cwd, &removal.folder, branch);
        let hub = crate::data::database();
        if let Err(err) = hub.apply(&ar_data::Actor::App, &GitAction::Restored { thread: self.id.clone() }) {
            tracing::error!("Could not record the worktree made again: {err}");
        }
        match restored {
            Ok(()) => {
                tracing::info!(thread = %self.id, folder = %removal.folder.display(), "Made the thread's worktree again");
                cx.emit(MoveWorkspace(Some(removal.folder.clone())));
                Some(removal.folder)
            }
            Err(err) => {
                tracing::warn!(thread = %self.id, "Could not make the thread's worktree again: {err:#}");
                None
            }
        }
    }

    /// The items changed since the thread was last saved, to save now.
    /// The items changed since the thread was last saved, at their places, to save now.
    pub fn take_unsaved(&mut self) -> Vec<(usize, Item)> {
        let Some(first) = self.unsaved_from.take() else { return Vec::new() };
        let offset = self.transcript.offset;
        self.transcript
            .items
            .iter()
            .cloned()
            .enumerate()
            .skip(first)
            .map(|(index, item)| (offset + index, item))
            .collect()
    }

    /// Whether earlier items of the conversation aren't at hand yet.
    pub fn has_earlier(&self) -> bool {
        self.transcript.offset > 0
    }

    /// Brings up to `count` earlier items of the conversation to hand, in
    /// front of the others; how many came. The chat keeps its place
    /// ([`ItemsPrepended`]).
    pub fn load_earlier(&mut self, count: usize, cx: &mut Context<Self>) -> usize {
        let to = self.transcript.offset;
        if to == 0 {
            return 0;
        }
        let from = to.saturating_sub(count);
        let read = crate::data::database().read(|read| thread_data::transcript(read, &self.id, from..to));
        match read {
            Ok(earlier) => {
                let came = earlier.len();
                self.transcript.prepend(earlier);
                if let Some(unsaved) = &mut self.unsaved_from {
                    *unsaved += came;
                }
                cx.emit(ItemsPrepended(came));
                cx.notify();
                came
            }
            Err(err) => {
                tracing::error!("Could not read the thread's earlier messages: {err}");
                0
            }
        }
    }

    /// Brings the whole conversation to hand, such as to search or export it.
    pub fn load_all(&mut self, cx: &mut Context<Self>) {
        let offset = self.transcript.offset;
        self.load_earlier(offset, cx);
    }

    /// Sets the agent's plan, as it gave it through the app's tool.
    pub fn set_plan(&mut self, steps: Vec<PlanStep>, cx: &mut Context<Self>) {
        self.transcript.plan = steps;
        cx.emit(SaveThread);
        cx.notify();
    }

    /// Follows the thread to the workspace `folder`.
    pub fn set_folder(&mut self, folder: Entity<Folder>, cx: &mut Context<Self>) {
        self.folder = folder;
        if self.is_done() {
            self.check_worktree(cx);
        }
        cx.notify();
    }

    /// Moves the thread to `folder`, where its session says it works, if it's
    /// not there yet.
    fn follow_folder(&self, folder: &Path, cx: &mut Context<Self>) {
        let same =
            |a: &Path, b: &Path| a == b || a.canonicalize().is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b));
        if same(folder, self.folder.read(cx).path()) {
            return;
        }
        let repo = same(folder, &self.cwd);
        cx.emit(MoveWorkspace((!repo).then(|| folder.to_path_buf())));
    }

    /// The models the user can pick: the session's, or before it starts, the catalog's.
    pub fn models(&self, cx: &App) -> Vec<ModelOption> {
        if !self.transcript.models.is_empty() {
            return self.transcript.models.clone();
        }
        let kind = self.agent_kind();
        kind.and_then(|kind| self.catalog.read(cx).models.get(&kind).cloned()).unwrap_or_default()
    }

    /// The model the thread uses, or will use once it starts.
    pub fn current_model(&self, cx: &App) -> Option<ModelOption> {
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

    pub fn current_effort(&self, cx: &App) -> Option<String> {
        if self.session.is_some() && self.transcript.effort.is_some() {
            return self.transcript.effort.clone();
        }
        self.effort_choice
            .clone()
            .or_else(|| self.agent_kind().and_then(|kind| self.catalog.read(cx).effort.get(&kind).cloned()))
    }

    pub(crate) fn routing_agent(&self, cx: &App) -> Option<ar_tasks::AgentSpec> {
        let kind = self.agent_kind()?;
        let model = self
            .current_model(cx)
            .map(|model| model.id)
            .or_else(|| self.reported_model())
            .or_else(|| self.model_choice.clone());
        Some(ar_tasks::AgentSpec { kind, model, effort: self.current_effort(cx) })
    }

    pub(crate) fn begin_routing_turn(&mut self, moves_from_review: bool, cx: &mut Context<Self>) {
        if self.routing_turn.is_none()
            && self.transcript.busy
            && let Some(agent) = self.routing_agent(cx)
        {
            let thread = ar_tasks::ThreadRef { repo: self.cwd.clone(), id: self.id.clone() };
            let hub = crate::data::hub(cx);
            let reported = self.transcript.model.as_deref();
            match ar_tasks::routing_history::Turn::begin(&hub, &thread, &agent, reported, moves_from_review) {
                Ok(turn) => self.routing_turn = turn,
                Err(err) => tracing::error!(thread = %self.id, "Could not record the task's turn: {err}"),
            }
        }
    }

    fn finish_routing_turn(&mut self, paused: bool, cx: &mut Context<Self>) {
        let usage = std::mem::take(&mut self.work_usage);
        let models = std::mem::take(&mut self.models_used);
        if let Some(turn) = self.routing_turn.take()
            && let Err(err) = turn.finish(&crate::data::hub(cx), usage, paused, models)
        {
            tracing::error!(thread = %self.id, "Could not record the task's usage: {err}");
        }
    }

    /// Sends the user's message. It goes first: what waited for the agent
    /// (held after a failed or stopped turn) goes after it. False when the
    /// session couldn't start, so the message stays with the user.
    /// `files` go by their paths, which the agent reads itself; `images` (files
    /// kept with the thread) go along with the message.
    pub fn send_user(
        &mut self,
        text: String,
        files: Vec<PathBuf>,
        images: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.join(Participant::Operator, cx);
        // A new message reopens a thread marked done, and goes on past a pause.
        self.finished_at = None;
        self.end_pause(cx);
        let message = Queued {
            id: message_id(),
            text,
            attachments: files,
            images,
            origin: Origin::User,
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let steps = self.delivery.deliver_first(message);
        self.run(steps, cx)
    }

    /// Sends the user's message while a turn runs: at the earliest point the
    /// agent can take it in, joined with the user's message still waiting,
    /// if any. It goes at once when nothing runs.
    pub fn queue_user(&mut self, text: String, files: Vec<PathBuf>, images: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.join(Participant::Operator, cx);
        self.finished_at = None;
        let message = Queued {
            id: message_id(),
            text,
            attachments: files,
            images,
            origin: Origin::User,
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let steps = self.delivery.deliver(message);
        self.run(steps, cx);
    }

    /// The messages waiting for the agent that can still be taken back, in
    /// the order they'll go: the user's joined into one.
    #[cfg(test)]
    pub fn waiting(&self) -> Vec<Queued> {
        self.delivery.waiting()
    }

    /// The user's messages waiting for the agent, as the chat lists them.
    /// What the app delivers itself (task notices, other threads' messages)
    /// waits out of sight, and goes in when the agent can take it.
    pub fn queued(&self) -> Vec<Queued> {
        self.delivery.waiting().into_iter().filter(|message| message.origin.is_user()).collect()
    }

    /// Whether the waiting messages are held, after a failed or stopped turn,
    /// until the user resumes or sends a message.
    pub fn is_held(&self) -> bool {
        self.delivery.is_paused()
    }

    /// Lets what waits go again after a stopped turn held it, as a new
    /// message from the user would: for a message from another thread, which
    /// would otherwise wait for the user. A pause or a failed turn still holds it.
    pub fn release_stopped(&mut self, cx: &mut Context<Self>) {
        let stopped =
            matches!(self.transcript.items.last(), Some(Item::Notice { text }) if text.starts_with("Stopped"));
        if stopped && self.pause.is_none() && !self.transcript.busy && self.delivery.is_paused() {
            let steps = self.delivery.release();
            self.run(steps, cx);
        }
    }

    /// Takes back a waiting review answer.
    pub fn take_waiting(&mut self, id: &str, cx: &mut Context<Self>) -> Option<Queued> {
        let (message, steps) = self.delivery.take(id);
        self.run(steps, cx);
        message
    }

    /// Takes back the user's waiting message, joined into one, such as to
    /// edit it: it leaves the queue until it's sent again.
    pub fn take_user_waiting(&mut self, cx: &mut Context<Self>) -> Option<Queued> {
        let (message, steps) = self.delivery.take_user();
        self.run(steps, cx);
        message
    }

    /// Asks questions, as Claude Code would, for screenshots.
    #[cfg(debug_assertions)]
    pub fn test_prompts(&mut self, cx: &mut Context<Self>) {
        use ar_agents::{Choice, PermissionRequest, Prompt, Question, ToolKind, transcript::Tool};
        let choice = |label: &str, description: &str| Choice { label: label.into(), description: description.into() };
        let prompts = [Prompt::Questions {
            questions: vec![
                Question {
                    question: "Where should the settings move?".into(),
                    header: "Folder".into(),
                    options: vec![choice("~/.config/agent-hub", "The new name"), choice("Keep both", "")],
                    multiple: false,
                },
                Question {
                    question: "Which platforms should I test?".into(),
                    header: "Platforms".into(),
                    options: vec![choice("Linux", ""), choice("macOS", ""), choice("Windows", "")],
                    multiple: true,
                },
            ],
        }];
        for (number, prompt) in prompts.into_iter().enumerate() {
            let tool = "AskUserQuestion";
            let request = PermissionRequest {
                id: format!("test-{number}"),
                tool_call_id: None,
                tool: tool.into(),
                kind: ToolKind::Other,
                summary: String::new(),
                input: "{}".into(),
                always: None,
                prompt: Some(prompt),
            };
            self.transcript.items.push(Item::Tool(Box::new(Tool {
                id: format!("test-{number}"),
                name: tool.into(),
                kind: ToolKind::Other,
                summary: if number == 0 { "Where should the settings move?".into() } else { "The plan".into() },
                status: ToolStatus::Asking(request),
                output: None,
                label: String::new(),
                server: None,
                input: String::new(),
                subagent: None,
                asked: None,
            })));
        }
        let first = self.transcript.items.len() - 2;
        self.changed(first, cx);
    }

    /// Holds two messages, as a stopped turn would, for screenshots.
    #[cfg(debug_assertions)]
    pub fn test_hold(&mut self, cx: &mut Context<Self>) {
        let _ = self.delivery.stopped();
        for text in ["Then run the tests and fix what fails", "Also update the changelog"] {
            let message = Queued {
                id: message_id(),
                text: text.to_owned(),
                attachments: Vec::new(),
                images: Vec::new(),
                origin: Origin::User,
                cards: Vec::new(),
                pauses: Vec::new(),
            };
            self.delivery.deliver(message);
        }
        cx.notify();
    }

    /// Sends what waits again, after a failed or stopped turn held it; after
    /// a usage limit's pause, tells the agent to go on first; after someone's
    /// pause, resumes it.
    pub fn resume(&mut self, cx: &mut Context<Self>) {
        if self.pause.as_ref().is_some_and(|pause| !pause.is_limit()) {
            self.resume_pause(cx);
            return;
        }
        if self.pause.is_some() {
            self.auto_resumes = 0;
            self.resume_after_limit(cx);
            return;
        }
        if self.restart_message.is_some() {
            self.resume_after_restart(cx);
        } else {
            let steps = self.delivery.release();
            self.run(steps, cx);
        }
    }

    /// What holds the thread, while something does: its agent's usage limit, or someone's pause.
    pub fn pause(&self) -> Option<&Pause> {
        self.pause.as_ref()
    }

    /// What the agent said about its usage as its limit paused the thread,
    /// while the limit holds it.
    pub fn limit_usage(&self) -> Option<&UsageUpdate> {
        self.limit_usage.as_ref().filter(|_| self.pause.as_ref().is_some_and(Pause::is_limit))
    }

    /// Holds the thread until its agent's usage limit resets: at `until`, or
    /// when the agent's usage says it has. Someone's pause stays as it is.
    fn pause_for_limit(&mut self, until: Option<i64>, interrupted: bool, cx: &mut Context<Self>) {
        if self.pause.as_ref().is_some_and(|pause| !pause.is_limit()) {
            let steps = self.delivery.stopped();
            self.run(steps, cx);
            return;
        }
        let until = until.or_else(|| {
            let (book, kind) = (UsageBook::global(cx)?, self.agent_kind()?);
            book.read(cx).status(kind)?.limited_until(now())
        });
        // A reset time already past says nothing: the agent's usage is read again instead.
        let until = until.filter(|until| *until > now());
        self.pause = Some(Pause::limit(now(), until, interrupted));
        tracing::info!(thread = %self.id, ?until, "Paused by the agent's usage limit");
        let steps = self.delivery.stopped();
        self.run(steps, cx);
        self.arm_pause(cx);
        cx.emit(SaveThread);
        cx.notify();
    }

    /// Pauses the thread for someone (`by`, such as a bot pausing a ticket's
    /// work): stops its turn if one runs, as Stop does, and holds it and what's
    /// sent to it until it's resumed ([`Self::resume_pause`]) or `until`
    /// comes. It takes the place of a usage limit's pause.
    pub fn pause_for(&mut self, by: PausedBy, until: Option<i64>, cx: &mut Context<Self>) {
        // Cut off before: a turn the app's restart is to pick up again (which stopping drops), or a usage pause's.
        let cut_off = self.interrupted
            || self.restart_message.is_some()
            || self.pause.as_ref().is_some_and(|pause| pause.interrupted);
        let interrupted = self.stop_for(&by.name, by.reason.as_deref(), cx) || cut_off;
        self.end_pause(cx);
        tracing::info!(thread = %self.id, ?until, by = %by.name, "Paused");
        let until = until.filter(|until| *until > now());
        self.pause = Some(Pause { by: Some(by), ..Pause::limit(now(), until, interrupted) });
        let steps = self.delivery.stopped();
        self.run(steps, cx);
        self.arm_pause(cx);
        cx.emit(SaveThread);
        cx.notify();
    }

    /// Ends someone's pause: the turn it cut off goes on (the agent is told
    /// to carry on where it left off), then what waited. Returns whether
    /// someone's pause held it.
    pub fn resume_pause(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(pause) = self.pause.clone().filter(|pause| !pause.is_limit()) else { return false };
        self.end_pause(cx);
        tracing::info!(thread = %self.id, "Pause lifted");
        self.forget_restart();
        let steps = if pause.interrupted {
            self.interrupted = false;
            // On its own, as after a usage limit: what waited goes once that turn has finished.
            self.delivery.deliver_alone(Queued {
                id: message_id(),
                text: RESUME_MESSAGE.to_owned(),
                attachments: Vec::new(),
                images: Vec::new(),
                origin: Origin::App,
                cards: Vec::new(),
                pauses: Vec::new(),
            })
        } else {
            self.delivery.release()
        };
        cx.emit(SaveThread);
        self.run(steps, cx);
        cx.notify();
        true
    }

    /// Starts waiting for the pause to go: for a usage limit, a short tick on
    /// the wall clock, and the agent's usage followed as it's read; for
    /// someone's pause, its time, if it has one.
    fn arm_pause(&mut self, cx: &mut Context<Self>) {
        let Some(pause) = self.pause.clone() else { return };
        if !pause.is_limit() {
            self.resume_after = 0;
            self.next_usage_read = i64::MAX;
            self.usage_watch = None;
            self.resume_timer = None;
            if pause.until.is_some() {
                self.schedule_resume(false, cx);
            }
            return;
        }
        let runner = cx.weak_entity();
        let paused = &mut cx.default_global::<LimitResumes>().paused;
        if !paused.contains(&runner) {
            paused.push(runner);
        }
        // Refused again after going on by itself: longer each time, up to an hour.
        let backoff = if self.auto_resumes > 0 {
            (LIMIT_CHECK << self.auto_resumes.saturating_sub(1).min(4)).min(3600)
        } else {
            0
        };
        self.resume_after = pause.since + backoff;
        // A little after the reset, so the agent has reset it too.
        self.next_usage_read =
            pause.until.map_or(pause.since + LIMIT_CHECK, |until| until + LIMIT_GRACE).max(self.resume_after);
        self.usage_watch =
            UsageBook::global(cx).map(|book| cx.observe(&book, |this: &mut Self, _, cx| this.check_pause(cx)));
        self.schedule_resume(false, cx);
    }

    /// Looks at the pause again within [`LIMIT_TICK`], or sooner when its time
    /// comes sooner. The timer's clock stops while the machine sleeps, the wall
    /// clock doesn't: a short tick finds the limit gone soon after it wakes.
    fn schedule_resume(&mut self, ready: bool, cx: &mut Context<Self>) {
        let Some(pause) = &self.pause else { return };
        // A limit's reset a little later, so the agent has reset it too; someone's time as it is.
        let grace = if pause.is_limit() { LIMIT_GRACE } else { 0 };
        let due =
            self.next_usage_read.min(pause.until.map_or(i64::MAX, |until| (until + grace).max(self.resume_after)));
        let wait = if ready { LIMIT_TICK } else { (due - now()).clamp(1, LIMIT_TICK) };
        let wait = Duration::from_secs(u64::try_from(wait).unwrap_or(1));
        self.resume_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, Self::check_pause);
        }));
    }

    /// Whether the limit that paused the thread is gone at `now`: its reset
    /// time has come and a fresh read of the agent's usage doesn't say
    /// otherwise, or a read since the pause says the agent takes work again.
    fn limit_gone(&self, pause: &Pause, now: i64, cx: &App) -> bool {
        let status = UsageBook::global(cx)
            .and_then(|book| self.agent_kind().and_then(|kind| book.read(cx).status(kind).cloned()))
            .filter(|status| status.read_at > pause.since);
        let still_limited = status.as_ref().is_some_and(|status| status.is_limited(now));
        let takes_work = status.is_some_and(|status| !status.is_limited(now));
        match pause.until {
            Some(until) if now >= until + LIMIT_GRACE => !still_limited,
            // Before its reset time, unless going on early was already refused.
            Some(_) => takes_work && self.auto_resumes == 0,
            None => takes_work,
        }
    }

    fn ready_after_limit(&self, pause: &Pause, now: i64, cx: &App) -> bool {
        pause.is_limit() && now >= self.resume_after && self.agent_enabled() && self.limit_gone(pause, now, cx)
    }

    fn agent_enabled(&self) -> bool {
        self.agent_kind().is_some_and(|kind| crate::data::settings().read(|settings| settings.agent_enabled(kind)))
    }

    fn has_limit_work(&self, pause: &Pause) -> bool {
        (pause.interrupted && self.bot.is_none()) || self.has_queued_limit_work()
    }

    fn has_queued_limit_work(&self) -> bool {
        self.delivery.has_deliverable_notices()
            || self
                .delivery
                .pending()
                .any(|message| message.pauses.is_empty() || render_pause_notices(message.clone()).is_some())
    }

    /// Releases an idle thread when its limit lifts. Work that waited gets a
    /// slot in the shared schedule.
    fn check_pause(&mut self, cx: &mut Context<Self>) {
        let Some(pause) = self.pause.clone() else { return };
        let now = now();
        if !pause.is_limit() {
            // Someone's pause: until it's resumed, or its time comes.
            if pause.until.is_some_and(|until| now >= until) {
                self.resume_pause(cx);
            } else if pause.until.is_some() {
                self.schedule_resume(false, cx);
            }
            return;
        }
        if self.ready_after_limit(&pause, now, cx) {
            if !self.has_limit_work(&pause) {
                self.resume_after_limit(cx);
            } else if self.auto_resumes >= MAX_AUTO_RESUMES {
                // Refused every time: the user goes on when they choose.
                tracing::info!(thread = %self.id, "Waiting for the user after repeated usage limits");
                self.resume_timer = None;
                self.usage_watch = None;
            } else {
                // Inspect all runners once this runner's update has returned.
                cx.defer(LimitResumes::resume_next);
                self.schedule_resume(true, cx);
            }
            return;
        }
        if self.agent_enabled() && now >= self.next_usage_read {
            self.next_usage_read = now + LIMIT_CHECK;
            self.refresh_usage(cx);
        }
        self.schedule_resume(false, cx);
    }

    /// Goes on past a usage limit's pause for someone other than the user,
    /// such as a bot messaging the thread or moving its task into
    /// development: as Resume now does, when the agent's usage says it isn't
    /// limited. Else the usage is read again, and a read saying the limit is
    /// gone lets the thread go on by itself.
    pub fn go_on_if_free(&mut self, cx: &mut Context<Self>) -> GoOn {
        let Some(pause) = self.pause.clone() else { return GoOn::NotPaused };
        let now = now();
        if !pause.is_limit() {
            // Someone paused it: it waits to be resumed, whoever sends it something.
            return GoOn::Held { label: pause.label(), until: pause.until.filter(|until| *until > now) };
        }
        let status = UsageBook::global(cx)
            .and_then(|book| self.agent_kind().and_then(|kind| book.read(cx).status(kind).cloned()))
            // What the agent said as the limit stopped it, or since.
            .filter(|status| status.read_at >= pause.since);
        let limited = status
            .as_ref()
            .map_or_else(|| pause.until.is_none_or(|until| until > now), |status| status.is_limited(now));
        if limited {
            self.refresh_usage(cx);
            let said = status.and_then(|status| status.limited_until(now));
            let until = said.or(pause.until).filter(|until| *until > now);
            return GoOn::Limited { until };
        }
        self.auto_resumes = 0;
        self.resume_after_limit(cx);
        GoOn::WentOn
    }

    /// Has the agent's usage read again.
    fn refresh_usage(&self, cx: &mut Context<Self>) {
        if let Some((book, agent)) = UsageBook::global(cx).zip(self.agent_kind()) {
            book.update(cx, |book, cx| book.refresh(agent, cx));
        }
    }

    /// Continues a cut-off chat turn or releases the messages that waited.
    fn resume_after_limit(&mut self, cx: &mut Context<Self>) {
        let Some(pause) = self.pause.clone().filter(Pause::is_limit) else { return };
        self.end_pause(cx);
        self.go_on_after_limit(&pause, cx);
    }

    /// What [`Self::resume_after_limit`] sends once `pause` is over.
    fn go_on_after_limit(&mut self, pause: &Pause, cx: &mut Context<Self>) {
        let steps = if pause.interrupted && self.bot.is_none() {
            self.delivery.deliver_alone(Queued {
                id: message_id(),
                text: LIMIT_CONTINUE_MESSAGE.to_owned(),
                attachments: Vec::new(),
                images: Vec::new(),
                origin: Origin::App,
                cards: Vec::new(),
                pauses: Vec::new(),
            })
        } else {
            self.limit_reset_note = self.has_queued_limit_work();
            self.delivery.release_after_limit()
        };
        tracing::info!(thread = %self.id, "Usage limit pause lifted");
        cx.emit(SaveThread);
        self.run(steps, cx);
    }

    /// Takes back the line saying the thread went on after its usage limit
    /// reset when the limit refused that at once, with nothing after it but
    /// the limit's error: it didn't go on. Returns where it was.
    fn take_back_going_on(&mut self) -> Option<usize> {
        let items = &self.transcript.items;
        let at = items.iter().rposition(|item| !matches!(item, Item::Error { .. }))?;
        let Item::User { text, origin, .. } = &items[at] else { return None };
        if AppPrompt::of(text, *origin) != Some(AppPrompt::LimitReset) {
            return None;
        }
        self.transcript.items.remove(at);
        // Saved as it went: what's saved from there goes, and what follows it is saved again.
        let truncate = TranscriptAction::Truncate { thread: self.id.clone(), from: self.transcript.offset + at };
        if let Err(err) = crate::data::database().apply(&ar_data::Actor::App, &truncate) {
            tracing::error!("Could not save the thread: {err}");
        }
        if at < self.transcript.items.len() {
            self.unsaved_from = Some(self.unsaved_from.map_or(at, |from| from.min(at)));
        } else if self.unsaved_from.is_some_and(|from| from >= at) {
            self.unsaved_from = None;
        }
        Some(at)
    }

    /// Forgets the pause, such as when the user goes on or the task moved to another agent.
    fn end_pause(&mut self, cx: &mut Context<Self>) {
        if self.pause.take().is_some() {
            let runner = cx.weak_entity();
            cx.default_global::<LimitResumes>().paused.retain(|paused| *paused != runner);
        }
        self.resume_timer = None;
        self.usage_watch = None;
    }

    /// Stops waiting for the usage limit; what waits stays held for the user.
    pub fn cancel_pause(&mut self, cx: &mut Context<Self>) {
        if self.pause.is_some() {
            self.end_pause(cx);
            cx.emit(SaveThread);
            cx.notify();
        }
    }

    /// A test hook for screenshots (debug builds): a turn running.
    #[cfg(debug_assertions)]
    pub fn test_busy(&mut self, cx: &mut Context<Self>) {
        self.transcript.busy = true;
        cx.notify();
    }

    /// Pauses the thread as a usage limit would, for screenshots.
    #[cfg(debug_assertions)]
    pub fn test_pause(&mut self, cx: &mut Context<Self>) {
        let changed = self.push_error("You've hit your session limit · resets 5pm (UTC)".to_owned());
        self.add_hint();
        self.changed(changed, cx);
        self.pause_for_limit(Some(now() + 2 * 3600 + 10 * 60), self.transcript.busy, cx);
    }

    /// The user's last message, with its files when it was sent in this run
    /// of the app, else with its images.
    pub fn last_message(&self) -> Option<Queued> {
        let Item::User { text, images, .. } = &self.transcript.items[self.transcript.last_message_index()?] else {
            return None;
        };
        if let Some(sent) = self.last_sent.as_ref().filter(|sent| &sent.text == text) {
            return Some(sent.clone());
        }
        Some(Queued {
            id: String::new(),
            text: text.clone(),
            attachments: Vec::new(),
            images: images.clone(),
            origin: Origin::User,
            cards: Vec::new(),
            pauses: Vec::new(),
        })
    }

    /// Takes back the user's message at `index` and everything after it, in
    /// the thread and in the agent's conversation, which the next message
    /// resumes from just before it. Ends the session (stopping a turn that
    /// runs) and returns the message, to edit; `None`, changing nothing, when
    /// the agent's conversation can't be taken back to it.
    pub fn rewind(&mut self, index: usize, cx: &mut Context<Self>) -> Option<Queued> {
        let message = match self.transcript.items.get(index) {
            Some(Item::User { text, images, .. }) if self.transcript.rewind_point(index).is_some() => {
                let sent = self.last_sent.as_ref().filter(|sent| &sent.text == text);
                sent.cloned().unwrap_or_else(|| Queued {
                    id: String::new(),
                    text: text.clone(),
                    attachments: Vec::new(),
                    images: images.clone(),
                    origin: Origin::User,
                    cards: Vec::new(),
                    pauses: Vec::new(),
                })
            }
            _ => return None,
        };
        // The agent picks the conversation up again from the rewind point, in a new process.
        self.finish_routing_turn(false, cx);
        self.stop_listening();
        self.session = None;
        self.handoff = None;
        self.stopping = false;
        self.interrupted = false;
        self.forget_restart();
        self.delivery.ended();
        let rewind = self.transcript.rewind(index)?;
        self.resume_at = match rewind {
            Rewind::After(id) => Some(id),
            Rewind::Start => None,
        };
        self.unsaved_from = None;
        let truncate = TranscriptAction::Truncate { thread: self.id.clone(), from: self.transcript.offset + index };
        if let Err(err) = crate::data::database().apply(&ar_data::Actor::Operator, &truncate) {
            tracing::error!("Could not save the thread: {err}");
        }
        cx.emit(ItemsChanged(index));
        cx.emit(SaveThread);
        cx.notify();
        Some(message)
    }

    /// Whether the thread's last turn was cut short, by the app quitting or
    /// its agent ending, and can go on with [`Self::carry_on`].
    pub fn is_interrupted(&self) -> bool {
        self.interrupted && !self.transcript.busy && !self.is_done() && !self.transcript.holds_questions()
    }

    /// Asks the agent to go on with the turn that was cut short, resuming its
    /// session, before what waits.
    pub fn carry_on(&mut self, cx: &mut Context<Self>) {
        if !self.is_interrupted() {
            return;
        }
        if self.restart_message.is_some() {
            self.resume_after_restart(cx);
        } else {
            self.continue_turn(CARRY_ON_MESSAGE.to_owned(), cx);
        }
    }

    /// Gives up the resume after a restart, which something else takes the
    /// place of: the questions that waited for it are cut short.
    fn forget_restart(&mut self) {
        self.restart_message = None;
        self.transcript.drop_held();
    }

    /// Resumes the session interrupted by shutdown before delivering its
    /// queue, once the questions it asked have been answered. Whether it did.
    pub fn resume_after_restart(&mut self, cx: &mut Context<Self>) -> bool {
        let held = self.transcript.held_questions().next().map(|(first, _)| first);
        if let Some(first) = held {
            // Saved as held, for another restart before they're answered.
            self.changed(first, cx);
            cx.emit(SaveThread);
            return false;
        }
        let Some(mut text) = self.restart_message.take() else { return false };
        // Save the old calls as interrupted. Only live requests from the
        // resumed CLI should be actionable or kept for another restart.
        let first = self.transcript.items.iter().position(|item| {
            matches!(item, Item::Tool(tool) if matches!(tool.status, ToolStatus::Interrupted | ToolStatus::Held(_)))
        });
        text.push_str(&held_note(&self.transcript.take_held_decisions()));
        if let Some(first) = first {
            self.changed(first, cx);
        }
        self.continue_turn(text, cx);
        true
    }

    fn continue_turn(&mut self, text: String, cx: &mut Context<Self>) {
        self.interrupted = false;
        let message = Queued {
            id: message_id(),
            text,
            attachments: Vec::new(),
            images: Vec::new(),
            origin: Origin::App,
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let steps = self.delivery.deliver_first(message);
        self.run(steps, cx);
        cx.emit(SaveThread);
    }

    /// Sends the user's last message again, after its turn failed or was
    /// stopped; what waits goes after it.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        if let Some(last) = self.last_message() {
            self.send_user(last.text, last.attachments, last.images, cx);
        }
    }

    /// Sends a message from the app (a task, a comment, a review answer) as
    /// soon as the agent can take it.
    pub fn deliver(&mut self, text: String, origin: Origin, cx: &mut Context<Self>) {
        self.deliver_cards(text, origin, Vec::new(), cx);
    }

    pub fn deliver_cards(&mut self, text: String, origin: Origin, cards: Vec<MessageCard>, cx: &mut Context<Self>) {
        let message = Queued {
            id: message_id(),
            text,
            attachments: Vec::new(),
            images: Vec::new(),
            origin,
            cards,
            pauses: Vec::new(),
        };
        let steps = self.delivery.deliver(message);
        self.run(steps, cx);
        // Held by a usage limit that's gone by now: it goes on with this message rather than at the next tick.
        self.check_pause(cx);
    }

    pub fn has_bot_status(&self, group: &str) -> bool {
        self.delivery.notices().is_some_and(|batch| batch.has_status(group))
    }

    pub fn queue_bot_notice(&mut self, notice: BotNotice, cx: &mut Context<Self>) {
        self.delivery.queue_notice(message_id, notice_clock(), notice);
        self.save_queue();
        self.arm_notice_timer(cx);
    }

    /// Takes persisted feedback into the thread queue before trying the CLI.
    pub fn accept_review_feedback(
        &mut self,
        delivery: &ar_tasks::review_delivery::Incoming,
        card: MessageCard,
        cx: &mut Context<Self>,
    ) -> Result<(), ar_data::Error> {
        use ar_tasks::review_delivery::{Kind, Take};

        let feedback = &delivery.feedback;
        let hub = crate::data::database();
        let repo = self.cwd.clone();
        let thread = self.id.clone();
        if feedback.kind == Kind::Batched {
            let at = notice_clock();
            let id = delivery.id.clone();
            let notice = BotNotice {
                group: feedback.review.to_string(),
                origin: Origin::Task,
                card,
                kind: NoticeKind::ReviewComment,
            };
            let notices = Some(match self.delivery.pending_notices() {
                Some(mut batch) => {
                    batch.push(at, notice.clone());
                    batch
                }
                None => NoticeBatch::new(id.clone(), at, notice.clone()),
            });
            let queue = ThreadAction::SaveNotices { repo, thread, notices: notices.clone() };
            hub.apply(&ar_data::Actor::App, &Take { id: &id, queue: Some(&queue) })?;
            self.saved_notices = notices;
            self.delivery.queue_notice(|| id, at, notice);
            self.arm_notice_timer(cx);
        } else {
            let message = Queued {
                id: delivery.id.clone(),
                text: feedback.text.clone(),
                attachments: Vec::new(),
                images: Vec::new(),
                origin: match feedback.kind {
                    Kind::Round => Origin::ReviewRound,
                    Kind::Quiet => Origin::Quiet,
                    _ => Origin::Task,
                },
                cards: if feedback.kind == Kind::Quiet { Vec::new() } else { vec![card] },
                pauses: Vec::new(),
            };
            let queue = ThreadAction::Enqueue { repo, thread, message: message.clone() };
            hub.apply(&ar_data::Actor::App, &Take { id: &delivery.id, queue: Some(&queue) })?;
            self.saved_queue.0.push(message.clone());
            let steps = self.delivery.deliver(message);
            self.run(steps, cx);
            self.check_pause(cx);
        }
        Ok(())
    }

    fn arm_notice_timer(&mut self, cx: &mut Context<Self>) {
        self.notice_timer = self.delivery.notices().map(|batch| {
            let millis = u64::try_from(batch.deadline().saturating_sub(notice_clock())).unwrap_or(0);
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(millis)).await;
                let _ = this.update(cx, Self::wake_notices);
            })
        });
    }

    fn wake_notices(&mut self, cx: &mut Context<Self>) {
        self.notice_timer = None;
        if self.bot.as_ref().is_some_and(|bot| bot.store.get(&bot.id).is_none()) {
            self.delivery.restore_notices(None);
            self.save_notices();
            return;
        }
        let now = notice_clock();
        if self.delivery.notices().is_some_and(|batch| now < batch.deadline()) {
            self.arm_notice_timer(cx);
            return;
        }
        let steps = self.delivery.wake_notices(now);
        self.run(steps, cx);
        self.check_pause(cx);
    }

    fn save_notices(&mut self) {
        let notices = self.delivery.pending_notices();
        if notices == self.saved_notices {
            return;
        }
        let action =
            ThreadAction::SaveNotices { repo: self.cwd.clone(), thread: self.id.clone(), notices: notices.clone() };
        match crate::data::database().apply(&ar_data::Actor::App, &action) {
            Ok(_) => self.saved_notices = notices,
            Err(err) => tracing::error!("Could not save the thread's waiting notices: {err}"),
        }
    }

    /// Collect near-simultaneous pauses even when the recipient is idle. After
    /// this window, Delivery holds them until it can send a turn.
    pub fn queue_pause_notice(&mut self, group: String, notice: PauseNotice, cx: &mut Context<Self>) {
        if self.bot.is_some() {
            self.queue_bot_notice(
                BotNotice { group, origin: notice.origin, card: notice.card.clone(), kind: NoticeKind::Pause(notice) },
                cx,
            );
            return;
        }
        let first = self.pause_notices.is_empty();
        self.pause_notices.push(notice);
        if first {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = this.update(cx, Self::queue_pause_batches);
            })
            .detach();
        }
    }

    fn queue_pause_batches(&mut self, cx: &mut Context<Self>) {
        let notices = std::mem::take(&mut self.pause_notices);
        if self.bot.as_ref().is_some_and(|bot| bot.store.get(&bot.id).is_none()) {
            return;
        }
        let origin =
            if notices.iter().any(|notice| notice.origin == Origin::Task) { Origin::Task } else { Origin::Thread };
        let message = Queued {
            id: message_id(),
            text: String::new(),
            attachments: Vec::new(),
            images: Vec::new(),
            origin,
            cards: Vec::new(),
            pauses: notices,
        };
        let steps = self.delivery.deliver(message);
        self.run(steps, cx);
        self.check_pause(cx);
    }

    /// Sends a message from the app with `images` (files kept by the app,
    /// such as a task's), which go along as images for the agents that take
    /// them, as the user's do.
    pub fn deliver_images(&mut self, text: String, images: Vec<PathBuf>, origin: Origin, cx: &mut Context<Self>) {
        let message = Queued {
            id: message_id(),
            text,
            attachments: Vec::new(),
            images,
            origin,
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let steps = self.delivery.deliver(message);
        self.run(steps, cx);
    }

    /// Carries out the delivery's steps. False when the session couldn't start.
    fn run(&mut self, steps: Vec<Step>, cx: &mut Context<Self>) -> bool {
        let mut started = true;
        let mut steps: std::collections::VecDeque<Step> = steps.into();
        while let Some(step) = steps.pop_front() {
            match step {
                Step::Start => {
                    let first = match steps.front() {
                        Some(Step::Send(message)) => self.delivery.shown(message).0.text.clone(),
                        _ => String::new(),
                    };
                    if !self.start_session(&first, cx) {
                        started = false;
                        // Queued work waits for another try. A message typed
                        // to start a turn stays in the message box.
                        self.delivery.ended();
                        let _ = self.delivery.stopped();
                        if let Some(Step::Send(message)) = steps.pop_front() {
                            let original = self.delivery.original_message(&message).cloned();
                            self.delivery.finish_notices(false);
                            if let Some(mut message) =
                                original.filter(|message| message.origin != Origin::User || self.limit_reset_note)
                            {
                                if !message.pauses.is_empty() {
                                    message.text.clear();
                                    message.cards.clear();
                                }
                                self.delivery.wait_first(message);
                            }
                        }
                        break;
                    }
                }
                Step::Send(message) => {
                    let sent = self.send_now(&message, cx);
                    self.delivery.finish_notices(sent);
                }
                Step::Steer(message) => {
                    let files = message.attachments.iter().cloned().map(Attachment::Path);
                    let attachments: Vec<Attachment> =
                        files.chain(message.images.iter().map(|path| image(path))).collect();
                    let sent =
                        self.session.as_ref().map(|session| session.steer(&message.id, &message.text, &attachments));
                    if let Some(Err(err)) = &sent {
                        tracing::warn!("Could not send a message into the turn: {err:#}");
                    }
                    // The agent can't take it now: it goes once the turn has finished.
                    if !matches!(sent, Some(Ok(true))) {
                        steps.extend(self.delivery.observe(&Event::Steered { id: message.id, taken: false }));
                    }
                }
                Step::Recall(id) => {
                    // Unless it's given back, it's taken in, and joins the conversation then.
                    if let Some(Err(err)) = self.session.as_ref().map(|session| session.recall(&id)) {
                        tracing::warn!("Could not ask the agent for a message back: {err:#}");
                    }
                }
                Step::Taken(message) => self.taken(message, cx),
            }
        }
        self.save_queue();
        cx.notify();
        started
    }

    /// Shows the message the agent took into its turn, where it took it in.
    fn taken(&mut self, message: Queued, cx: &mut Context<Self>) {
        self.finished_at = None;
        self.interrupted = false;
        self.handoff_put_off = false;
        if message.origin == Origin::User {
            self.last_sent = Some(message.clone());
        }
        let labels = message.attachments.iter().cloned().map(|path| Attachment::Path(path).label()).collect();
        self.transcript.push_steered(message.text, labels, message.images, message.origin, message.cards);
        let changed = self.transcript.items.len() - 1;
        cx.emit(running_event(message.origin));
        self.changed(changed, cx);
        cx.emit(SaveThread);
    }

    fn send_now(&mut self, message: &Queued, cx: &mut Context<Self>) -> bool {
        self.follow_permission_mode();
        if self.session.is_none() {
            return false;
        }
        self.forget_restart();
        let Some(session) = &self.session else { return false };
        self.finished_at = None;
        self.interrupted = false;
        self.handoff_put_off = message.origin == Origin::Handoff;
        if message.origin == Origin::User {
            self.last_sent = self.delivery.original_message(message).cloned();
        }
        // The transcript shows what the user typed, and the updates that went with it apart.
        let (shown, updates) = self.delivery.shown(message);
        let (shown, updates) = (shown.clone(), updates.cloned());
        let files = message.attachments.iter().cloned().map(Attachment::Path);
        let attachments: Vec<Attachment> = files.chain(message.images.iter().map(|path| image(path))).collect();
        let note_reset = self.limit_reset_note && !self.delivery.has_deliverable_notices();
        let sent = if note_reset {
            session.send(&format!("{LIMIT_RESET_NOTE}\n{}", message.text), &attachments)
        } else {
            session.send(&message.text, &attachments)
        };
        if note_reset && sent.is_ok() {
            self.limit_reset_note = false;
        }
        // A turn starting ends any usage pause: the agent takes work again.
        self.end_pause(cx);
        let mut changed = self.transcript.items.len();
        if message.origin == Origin::Handoff {
            // What a bot wrote for its fresh session starts that session's first turn
            // without showing as a message: the (hidden) fresh session item holds it.
            self.transcript.busy = true;
        } else {
            let labels = shown.attachments.iter().cloned().map(|path| Attachment::Path(path).label()).collect();
            // Recovery can include tool inputs the agent needs to reissue requests.
            // Show the short notice alongside the actual request cards.
            let text = if shown.origin == Origin::App && shown.text.starts_with(RESTART_MESSAGE) {
                RESTART_MESSAGE.to_owned()
            } else {
                shown.text
            };
            self.transcript.push_user(text, labels, shown.images, shown.origin, shown.cards);
            if let Some(updates) = updates {
                self.transcript.push_steered(updates.text, Vec::new(), Vec::new(), updates.origin, updates.cards);
            }
        }
        let accepted = sent.is_ok();
        match sent {
            Ok(()) => {
                if message.origin != Origin::Handoff {
                    self.begin_routing_turn(message.origin != Origin::Thread, cx);
                }
                cx.emit(running_event(message.origin));
            }
            Err(err) => {
                self.transcript.busy = false;
                changed = changed.min(self.push_error(format!("{err:#}")));
                // The turn never started: hold what waits, as after a failed turn.
                self.delivery.observe(&Event::TurnFinished { error: Some(String::new()) });
            }
        }
        self.changed(changed, cx);
        cx.emit(SaveThread);
        accepted
    }

    /// Keeps the waiting messages with the thread, and whether they're held,
    /// so a restart doesn't lose them: what changed since the last save, as
    /// thread actions.
    pub fn save_queue(&mut self) {
        self.save_notices();
        let pending: Vec<&Queued> = self.delivery.pending().collect();
        let held = self.delivery.is_paused();
        let (saved, was_held) = &self.saved_queue;
        let mut actions = Vec::new();
        // A message the user's next one joined is saved again, as it is now.
        let kept: Vec<&Queued> = saved.iter().filter(|saved| pending.contains(saved)).collect();
        // What stays keeps its place ahead of what's new; anything else is put in again in order.
        let in_order = pending.iter().zip(&kept).all(|(queued, saved)| queued == saved);
        for saved in saved {
            if !in_order || !kept.contains(&saved) {
                actions.push(ThreadAction::Dequeue { thread: self.id.clone(), message: saved.id.clone() });
            }
        }
        let first_new = if in_order { kept.len() } else { 0 };
        for queued in &pending[first_new..] {
            let message = (*queued).clone();
            actions.push(ThreadAction::Enqueue { repo: self.cwd.clone(), thread: self.id.clone(), message });
        }
        if held != *was_held {
            let thread = self.id.clone();
            actions.push(if held { ThreadAction::Hold { thread } } else { ThreadAction::Release { thread } });
        }
        let hub = crate::data::database();
        for action in actions {
            if let Err(err) = hub.apply(&ar_data::Actor::App, &action) {
                tracing::error!("Could not save the thread's waiting messages: {err}");
                return;
            }
        }
        self.saved_queue = (pending.into_iter().cloned().collect(), held);
    }

    /// Starts the thread's session, or resumes it; `message` is the one it
    /// starts with. Reports why it couldn't.
    fn start_session(&mut self, message: &str, cx: &mut Context<Self>) -> bool {
        let Some(agent) = self.agents.get(self.active).cloned() else { return false };
        // An agent the user turned off doesn't start: what's for it waits.
        if !crate::data::settings().read(|settings| settings.agent_enabled(agent.kind)) {
            let changed =
                self.push_error(format!("{} is disabled. Enable it in Settings > Agents.", agent.kind.name()));
            self.changed(changed, cx);
            return false;
        }
        // A worktree the app removed as the thread was done is made again from its branch.
        let restored = self.restore_worktree(cx);
        // A session that carried the thread on from another agent's runs where the thread
        // works, such as the worktree the first agent made; any other in the repo's folder.
        // A chat with no repo starts in its own folder, made the first time.
        if ar_store::settings::is_no_repo(&self.cwd)
            && let Some(folder) = &self.session_folder
            && let Err(err) = std::fs::create_dir_all(folder)
        {
            tracing::error!("Could not make the chat's folder {}: {err}", folder.display());
        }
        let launch_in = self.session_folder.as_deref().filter(|folder| folder.is_dir()).unwrap_or(&self.cwd);
        // A bot's sessions get the bot's tools, and start knowing who it is; an agent working
        // for a bot gets none to ask for a review: it completes, and the bot opens the review.
        let role = if self.bot.is_some() {
            ToolRole::Bot
        } else if self.works_for_bot() {
            ToolRole::Worker
        } else {
            ToolRole::Agent
        };
        // Its last handoff is the session's first message, or else part of what it starts knowing.
        let handed_over = self.transcript.began_with_handoff();
        let bot_prompt = self.bot.as_ref().and_then(|bot| bot.prompt(handed_over));
        // The app's tools for the agent: the workspace, its changes, and showing files.
        let tools = std::env::current_exe().ok().map(|program| {
            let folder = restored.clone().unwrap_or_else(|| self.folder.read(cx).path().to_path_buf());
            mcp::server_command(&program, &folder, &self.id, role, self.app_socket.as_deref())
        });
        // The scratch pad is the thread's own, outside the repository.
        let scratch = self.store.scratch_dir(&self.cwd, &self.id);
        let _ = std::fs::create_dir_all(&scratch);
        self.fresh_session = self.transcript.session_id.is_none();
        let mut options = StartOptions {
            resume: self.transcript.session_id.clone(),
            model: self.model_choice.clone(),
            effort: self.effort_choice.clone(),
            permission_mode: Some(permission_mode()),
            mcp_servers: tools.into_iter().collect(),
            allowed_tools: mcp::tool_names(role)
                .iter()
                .map(|tool| format!("mcp__{}__{tool}", mcp::SERVER_NAME))
                .collect(),
            system_prompt: Some({
                let folder = self.folder.read(cx);
                let path = restored.as_deref().unwrap_or(launch_in);
                // The git connector may not have read a newly opened or initialized repo yet.
                let info = (!ar_store::settings::is_no_repo(&self.cwd)
                    && (folder.info.root.is_none() || folder.path() != path))
                    .then(|| ar_repo::files::WorkspaceInfo::of(path));
                let context = mcp::session_prompt(info.as_ref().unwrap_or(&folder.info), &scratch, role);
                bot_prompt.map_or(context.clone(), |bot| format!("{context}\n\n{bot}"))
            }),
            // A bot keeps its memory in its home, without asking each time.
            // The bot's own session, and no other (never a worker's or a chat's), gets the bot's key
            // and the shim on its PATH, to call the app from its shell (`agent-hub call`).
            env: crate::bot_keys::session_env(self.bot.as_ref().map(|bot| bot.id.as_str()), self.app_socket.as_deref()),
            extra_dirs: std::iter::once(scratch).chain(self.bot.as_ref().map(|bot| bot.store.home(&bot.id))).collect(),
            worktree: (self.in_worktree && self.transcript.session_id.is_none())
                .then(|| worktree_name(&self.id, message)),
            resume_at: self.resume_at.take(),
            // A ticket's sessions get its agent's helpers for the work.
            ticket: self.task_party.is_some(),
            ..StartOptions::default()
        };
        // Every MCP server of the user's that's on, as they are now, behind the app's
        // gateway: a change reaches a thread at its next session.
        crate::mcp::for_thread(&mut options, &crate::data::hub(cx));
        let Some(adapter) = agents::adapter(agent.kind) else {
            let changed = self.push_error(format!("Agent Hub can't run {} yet", agent.kind.name()));
            self.changed(changed, cx);
            return false;
        };
        match adapter.launch(&agent, launch_in, &options) {
            Ok(session) => {
                // What the user always allows in the repo is answered without asking.
                session.follow_policy(self.policy.clone());
                let events = session.events();
                self.delivery.set_steering(session.steering());
                self.session = Some(session);
                self.session_mode = options.permission_mode;
                self.listening += 1;
                let listening = self.listening;
                self.events_task = Some(cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        // A session the thread ended while following one of its events may
                        // have said more already: none of that is the thread's any more.
                        let heard = this.update(cx, |this, cx| {
                            let heard = this.listening == listening;
                            if heard {
                                this.on_event(event, cx);
                            }
                            heard
                        });
                        if !matches!(heard, Ok(true)) {
                            break;
                        }
                    }
                }));
                true
            }
            Err(err) => {
                let changed = self.push_error(format!("{err:#}"));
                self.changed(changed, cx);
                cx.emit(ThreadEvent::Failed { error: format!("{err:#}") });
                false
            }
        }
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        // The agent answers about its context once it's ready, and after each turn.
        if let Event::WorkspaceChanged { folder } = &event {
            cx.emit(MoveWorkspace(folder.clone()));
        }
        // A session started in a worktree, or resumed in one, works there.
        if let Event::Started { folder: Some(folder), .. } = &event {
            self.follow_folder(folder, cx);
        }
        if let Event::PermissionMode(mode) = event {
            self.session_mode = Some(mode);
        }
        match event {
            Event::BackgroundWork { running } => self.background_work = running,
            // What ran in the background ended with the agent's process.
            Event::Exited { .. } => self.background_work = 0,
            _ => {}
        }
        // What the agent says about its usage goes to the app's book; a limit that refuses the turn pauses it.
        if let Event::Usage(update) = &event {
            if update.is_limited() && self.transcript.busy {
                self.limit_hit = Some(LimitHit { until: update.limited_until });
                self.limit_usage = Some(update.clone());
            }
            if let (Some(book), Some(kind)) = (UsageBook::global(cx), self.agent_kind()) {
                let update = update.clone();
                book.update(cx, |book, cx| book.record(kind, update, cx));
            }
        }
        if let Event::WorkUsage(usage) = event
            && self.routing_turn.is_some()
        {
            self.work_usage.add(usage);
        }
        if let Event::ModelsUsed(models) = &event
            && self.routing_turn.is_some()
        {
            self.models_used.clone_from(models);
        }
        if matches!(event, Event::TurnFinished { .. }) {
            self.refresh_usage(cx);
        }
        if self.handoff.is_some() {
            self.on_handoff_event(event, cx);
            return;
        }
        let limited = match &event {
            Event::TurnFinished { error: Some(_) } if !self.stopping => self.limit_hit.take(),
            Event::TurnFinished { .. } | Event::Exited { .. } => {
                self.limit_hit = None;
                None
            }
            _ => None,
        };
        if matches!(event, Event::TurnFinished { .. } | Event::Exited { .. }) {
            self.finish_routing_turn(limited.is_some(), cx);
        }
        let finished = matches!(event, Event::TurnFinished { error: None }) && !self.stopping;
        if matches!(event, Event::Exited { .. }) {
            self.rollover_check = None;
        }
        if finished
            && self.bot.as_ref().is_some_and(|bot| bot.side.is_none())
            && self.session.is_some()
            && !self.handoff_put_off
            && self.background_work == 0
        {
            // Context may arrive after TurnFinished. Hold the queue before Delivery can
            // start the next turn, so a due handoff goes ahead of what was waiting.
            self.delivery.reserve();
            self.rollover_check = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ROLLOVER_CHECK_WAIT).await;
                let _ = this.update(cx, Self::check_rollover);
            }));
        }
        let steps = self.delivery.observe(&event);
        let thread_event = match &event {
            Event::TurnFinished { .. } if self.stopping => Some(ThreadEvent::Interrupted),
            Event::TurnFinished { error: Some(_) } if limited.is_some() => None,
            Event::TurnFinished { error: Some(error) } => Some(ThreadEvent::Failed { error: error.clone() }),
            Event::Exited { .. } if self.transcript.busy => Some(ThreadEvent::Interrupted),
            _ => None,
        };
        // Once for a session: the agent says it started at each of its turns.
        let started_fresh = matches!(event, Event::Started { .. }) && std::mem::take(&mut self.fresh_session);
        let settled = matches!(event, Event::ContextUsage(_));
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
        // What the agent writes is saved as it comes, a moment at a time.
        let streamed = writes(&event);
        // A turn its agent started by itself (as when its background work ended)
        // is saved as running at once, as one a message starts is.
        let was_busy = self.transcript.busy;
        // A turn the user stopped ends with its own notice and Retry; others cut short can go on.
        let stopped = self.stopping;
        // The usage limit's error shows once: refused again, the turn ends without another.
        let event = match event {
            Event::TurnFinished { error: Some(_) } if limited.is_some() && self.limit_shown => {
                Event::TurnFinished { error: None }
            }
            event => event,
        };
        let changed = match event {
            Event::TurnFinished { .. } | Event::Exited { .. } if std::mem::take(&mut self.stopping) => {
                Some(match self.stop_note.take() {
                    Some(note) => self.transcript.stopped_with(note),
                    None => self.transcript.stopped(),
                })
            }
            event => self.transcript.apply(event),
        };
        let changed = match limited {
            Some(_) => {
                self.limit_shown = true;
                // Refused at once, it didn't go on: the line saying so goes.
                [changed, self.take_back_going_on()].into_iter().flatten().min()
            }
            None if finished => {
                self.limit_shown = false;
                changed
            }
            None => changed,
        };
        // What the agent is doing comes after the items, and changes with every event.
        self.changed(changed.unwrap_or(self.transcript.items.len()), cx);
        if ready && let Some(session) = &self.session {
            let _ = session.request_context_usage();
        }
        let went_on = !was_busy && self.transcript.busy;
        if went_on {
            match self.pause.as_ref().and_then(|pause| pause.by.clone()) {
                // Someone paused it: a turn it starts by itself (its background work ended) stops too.
                Some(by) => {
                    self.stop_for(&by.name, by.reason.as_deref(), cx);
                }
                // Working again, by itself: no usage limit holds it.
                None => self.end_pause(cx),
            }
        }
        if save || went_on {
            self.stream_save = None;
            cx.emit(SaveThread);
        } else if streamed {
            self.save_soon(cx);
        }
        if exited {
            self.session = None;
        }
        if matches!(thread_event, Some(ThreadEvent::Interrupted)) && !stopped {
            self.interrupted = true;
        }
        self.add_hint();
        if started_fresh && let Some(bot) = &self.bot {
            bot.set_session_started(Some(now()));
        }
        if finished {
            // A worktree turn can commit on its own branch or merge into the base checkout.
            if self.folder.read(cx).info.worktree_of.is_some() {
                self.folder.update(cx, Folder::refresh);
            }
            let more_waiting = self.delivery.is_busy()
                || (self.rollover_check.is_some()
                    && (self.delivery.has_ready_notices()
                        || self.delivery.pending().any(|message| {
                            message.pauses.is_empty() || render_pause_notices(message.clone()).is_some()
                        })));
            cx.emit(ThreadEvent::TurnEnded {
                last_reply: self.last_reply(),
                more_waiting,
                background: self.background_work > 0,
            });
            self.name_after_first_turn(cx);
        }
        if let Some(thread_event) = thread_event {
            cx.emit(thread_event);
        }
        if let Some(LimitHit { until }) = limited {
            self.pause_for_limit(until, was_busy, cx);
            // Those watching hear of the pause once, not each time going on is refused again.
            if self.auto_resumes == 0
                && let Some(pause) = self.pause.as_ref().filter(|pause| pause.is_limit())
            {
                cx.emit(ThreadEvent::Paused { since: pause.since });
            }
        } else if finished {
            self.auto_resumes = 0;
        }
        self.run(steps, cx);
        if settled {
            self.check_rollover(cx);
        }
    }

    fn check_rollover(&mut self, cx: &mut Context<Self>) {
        let waiting_for_context = self.rollover_check.take().is_some();
        self.hand_over_if_due(cx);
        if waiting_for_context && self.handoff.is_none() {
            let steps = self.delivery.unreserve();
            self.run(steps, cx);
        }
    }

    /// Has a bot hand over to a fresh session between turns, once its context
    /// or age crosses the limit. The handoff runs ahead of waiting messages,
    /// unless background work is running or a failed or stopped turn holds the queue.
    fn hand_over_if_due(&mut self, cx: &mut Context<Self>) {
        let (Some(bot), Some(session)) = (&self.bot, &self.session) else {
            return;
        };
        if bot.side.is_some() {
            return;
        }
        let quiet = self.handoff.is_none()
            && !self.handoff_put_off
            && !self.transcript.busy
            && !self.stopping
            && !self.is_done()
            && self.pause.is_none()
            && self.background_work == 0
            && self.delivery.is_between_turns();
        let used = self.transcript.context.as_ref().map_or(0, |context| context.used);
        if !quiet || !needs_rollover(used, bot.session_started(), now()) {
            return;
        }
        if let Err(err) = session.send(HANDOFF_REQUEST, &[]) {
            tracing::warn!(bot = %bot.id, "Could not ask the bot to hand over to a fresh session: {err:#}");
            self.handoff_put_off = true;
            return;
        }
        tracing::info!(bot = %bot.id, used, "Bot hands over to a fresh session");
        self.delivery.reserve();
        self.handoff = Some(Handoff { turn: Transcript::default(), stopped: false });
        // The thread shows as working, so what the user sends meanwhile waits.
        self.transcript.busy = true;
        self.changed(self.transcript.items.len(), cx);
    }

    /// Follows the turn in which a bot hands over: none of it joins the
    /// conversation or moves the thread's task. Its last reply is the
    /// handoff, which the fresh session starts with. A turn that fails falls
    /// back to a fresh session from the bot's memory and its last handoff;
    /// one the user stopped, or the usage limit refused, leaves the session
    /// as it was, to hand over after a later turn.
    fn on_handoff_event(&mut self, event: Event, cx: &mut Context<Self>) {
        let Some(handoff) = &mut self.handoff else { return };
        let error = match event {
            // Nobody sees the turn to answer what it asks: it's refused.
            Event::PermissionRequest(request) => {
                tracing::info!(thread = %self.id, tool = %request.tool, "Refused what a bot's handoff asked");
                if let Some(Err(err)) = self.session.as_ref().map(|session| session.answer(&request, false)) {
                    tracing::warn!("Could not refuse what a bot's handoff asked: {err:#}");
                }
                return;
            }
            Event::TurnFinished { error } => error,
            Event::Exited { error } => {
                self.session = None;
                Some(error.unwrap_or_else(|| "The agent has stopped.".to_owned()))
            }
            event => {
                handoff.turn.apply(event);
                return;
            }
        };
        let Some(handoff) = self.handoff.take() else { return };
        let limited = self.limit_hit.take().is_some();
        self.transcript.busy = false;
        if handoff.stopped || limited {
            tracing::info!(thread = %self.id, limited, "Put off the bot's handoff to a fresh session");
            self.handoff_put_off = true;
            if self.session.is_none() {
                self.delivery.ended();
            }
            let steps = self.delivery.unreserve();
            self.changed(self.transcript.items.len(), cx);
            self.run(steps, cx);
            return;
        }
        let written = handoff.turn.last_reply().map(|reply| reply.trim().to_owned());
        match (&error, &written) {
            (None, Some(_)) => {}
            (Some(error), _) => tracing::warn!(thread = %self.id, "The bot's handoff failed: {error}"),
            (None, None) => tracing::warn!(thread = %self.id, "The bot wrote no handoff"),
        }
        self.start_fresh(written.filter(|_| error.is_none()), cx);
    }

    /// Stops following the session's events, before the thread ends it itself.
    fn stop_listening(&mut self) {
        self.rollover_check = None;
        self.events_task = None;
        self.listening += 1;
    }

    /// Saves the thread after [`STREAM_SAVE`], unless a save is already on its way.
    fn save_soon(&mut self, cx: &mut Context<Self>) {
        if self.stream_save.is_some() {
            return;
        }
        self.stream_save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STREAM_SAVE).await;
            let _ = this.update(cx, |this, cx| {
                this.stream_save = None;
                cx.emit(SaveThread);
            });
        }));
    }

    /// Ends a bot's session for a fresh one, marked in the conversation. The
    /// fresh session starts at once with `handoff`, what the bot wrote for it,
    /// as its first message, ahead of what waited meanwhile. Without one (the
    /// bot couldn't write it) it starts with the next message, from the bot's
    /// memory and its last handoff.
    fn start_fresh(&mut self, handoff: Option<String>, cx: &mut Context<Self>) {
        let mut name = String::new();
        if let Some(bot) = &self.bot {
            name = bot.store.get(&bot.id).map_or_default(|bot| bot.name);
            if let Some(handoff) = &handoff
                && let Err(err) = bot.store.set_checkpoint(&bot.id, handoff)
            {
                tracing::error!("Could not save the bot {}'s handoff: {err}", bot.id);
            }
            bot.set_session_started(None);
            tracing::info!(bot = %bot.id, handed_over = handoff.is_some(), "Bot session gave way to a fresh one");
        }
        // The old session's exit isn't news: stop listening before ending it.
        self.stop_listening();
        self.session = None;
        self.delivery.ended();
        self.transcript.busy = false;
        self.transcript.session_id = None;
        // The fresh session's conversation can't go back into the old one's.
        self.transcript.checkpoint = None;
        self.transcript.context = None;
        let at = self.transcript.items.len();
        self.transcript.items.push(Item::FreshSession {
            bot: name,
            handoff: handoff.clone(),
            at: Some(now()),
            continued: None,
        });
        self.changed(at, cx);
        cx.emit(SaveThread);
        if let Some(handoff) = handoff {
            self.delivery.wait_first(Queued {
                id: message_id(),
                text: handoff_prompt(&handoff),
                attachments: Vec::new(),
                images: Vec::new(),
                origin: Origin::Handoff,
                cards: Vec::new(),
                pauses: Vec::new(),
            });
        }
        let steps = self.delivery.unreserve();
        self.run(steps, cx);
    }

    /// Tells the agent, before its next turn and out of the transcript's
    /// sight, what `text` says: as when a chat becomes a bot, it's the bot's
    /// handover. The same hidden first message a fresh session starts from.
    pub fn hand_over(&mut self, text: String, cx: &mut Context<Self>) {
        self.delivery.wait_first(Queued {
            id: message_id(),
            text,
            attachments: Vec::new(),
            images: Vec::new(),
            origin: Origin::Handoff,
            cards: Vec::new(),
            pauses: Vec::new(),
        });
        let steps = self.delivery.unreserve();
        self.run(steps, cx);
    }

    /// The models of `kind` the catalog knows, and the effort it starts with: what the
    /// message box's picker offers for an agent the thread may go on with.
    pub fn catalog_of(&self, kind: AgentKind, cx: &App) -> (Vec<ModelOption>, Option<String>) {
        let catalog = self.catalog.read(cx);
        (catalog.models.get(&kind).cloned().unwrap_or_default(), catalog.effort.get(&kind).cloned())
    }

    /// The model of `kind` named `choice` (its id, the model it runs, or its
    /// name), or without one the model `kind` starts with; `None` when the
    /// agent's models aren't known. Refused when `kind` has no such model.
    pub fn model_of(&self, kind: AgentKind, choice: Option<&str>, cx: &App) -> Result<Option<ModelOption>, String> {
        let catalog = self.catalog.read(cx);
        let mut models = catalog.models.get(&kind).cloned().unwrap_or_default();
        // The thread's own agent may have said its models only in this session.
        if models.is_empty() && self.agent_kind() == Some(kind) {
            models.clone_from(&self.transcript.models);
        }
        let named = |name: &str| {
            let found = models.iter().find(|option| {
                option.id == name || option.model.as_deref() == Some(name) || option.name.eq_ignore_ascii_case(name)
            });
            found.cloned()
        };
        if let Some(choice) = choice {
            return match named(choice) {
                Some(option) => Ok(Some(option)),
                None if models.is_empty() => Ok(None),
                None => {
                    let ids: Vec<&str> = models.iter().map(|option| option.id.as_str()).collect();
                    Err(format!("{} has no model {choice}: use one of {}", kind.name(), ids.join(", ")))
                }
            };
        }
        Ok(catalog.model.get(&kind).and_then(|default| named(default)))
    }

    /// Carries the thread on with another agent or model, in place: the
    /// conversation stays, marked where it changed hands, and the new agent
    /// starts a session of its own in the folder the thread works in, with a
    /// first message the conversation doesn't show ([`continuation_prompt`]):
    /// what the thread is for (`task`, what its ticket asks, if it works on
    /// one), the conversation so far, the plan and the folder's state. The
    /// old session is ended and its usage limit's pause forgotten, so it
    /// never goes on by itself beside the new one. What waited goes after
    /// the handoff. Returns the mark; refused, changing nothing, during a
    /// turn, before the thread's first message, while someone's pause holds
    /// it ([`Self::pause_for`]), or for an agent or model that isn't there.
    /// `ticket_model` is the model it goes on with when `to` names none: the
    /// agent's setup for its ticket's work ([`agents::ticket_model`]), if it
    /// works on one.
    pub fn continue_with(
        &mut self,
        to: &ContinueWith,
        task: Option<&str>,
        ticket_model: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<Continued, String> {
        if self.transcript.is_empty() {
            return Err("The thread hasn't started yet: pick its agent in the message box".into());
        }
        if self.is_done() {
            return Err("The thread is done: send it a message to reopen it first".into());
        }
        if self.transcript.busy {
            return Err("The thread is in a turn: stop it, or wait for the turn to end".into());
        }
        // Someone's pause holds it until it's resumed: another agent doesn't go on in its place.
        if let Some(pause) = self.pause.as_ref().filter(|pause| !pause.is_limit()) {
            return Err(format!(
                "The thread is paused ({}): resume it first (task_resume, or Resume in the thread)",
                pause.label()
            ));
        }
        let name = to.agent.name();
        let Some(index) = self.agents.iter().position(|agent| agent.kind == to.agent) else {
            return Err(format!("{name} isn't one of your agents"));
        };
        if !crate::data::settings().read(|settings| settings.agent_enabled(to.agent)) {
            return Err(format!("{name} is disabled. Enable it in Settings > Agents."));
        }
        if agents::adapter(to.agent).is_none() {
            return Err(format!("Agent Hub can't run {name} yet"));
        }
        let model = self.model_of(to.agent, to.model.as_deref(), cx)?;
        if let (Some(effort), Some(model)) = (&to.effort, &model)
            && !model.efforts.is_empty()
            && !model.efforts.contains(effort)
        {
            return Err(format!("{} takes the efforts {}, not {effort}", model.name, model.efforts.join(", ")));
        }
        // Who worked on it until now: the agent, with its model when the agent stays.
        let previous = self.agent_kind();
        let from = match previous {
            Some(kind) if kind == to.agent => agents::label(kind, self.current_model(cx).as_ref()),
            Some(kind) => kind.name().to_owned(),
            None => "another agent".to_owned(),
        };
        let reason = to.reason.as_deref().map(str::trim).filter(|reason| !reason.is_empty()).map(str::to_owned);
        let reason = reason.or_else(|| {
            let agent = previous.map_or("The agent", AgentKind::name);
            match self.state() {
                ThreadState::Paused => Some(format!("{agent} reached its usage limit")),
                ThreadState::Failed => Some(format!("{agent}'s turn failed")),
                ThreadState::Interrupted => Some(format!("{agent} was interrupted")),
                _ => None,
            }
        });
        // All of the conversation, so the handoff can tell it from its first message.
        self.load_all(cx);
        let (state, works_in) = {
            let folder = self.folder.read(cx);
            (folder_state(&folder.info, &folder.changes), folder.path().to_path_buf())
        };
        let handoff = continuation_prompt(
            &Continuation {
                previous: &from,
                reason: reason.as_deref(),
                task,
                items: &self.transcript.items,
                earlier: self.transcript.offset,
                plan: &self.transcript.plan,
                folder: Some(&state),
            },
            HANDOFF_CAP,
        );
        // What it was, to go back to if the new agent can't start.
        let before = Handing {
            pause: self.pause.clone(),
            active: self.active,
            model_choice: self.model_choice.clone(),
            effort_choice: self.effort_choice.clone(),
            in_worktree: self.in_worktree,
            session_folder: self.session_folder.clone(),
            interrupted: self.interrupted,
            restart_message: self.restart_message.clone(),
            limit_shown: self.limit_shown,
            session: (
                self.transcript.session_id.clone(),
                self.transcript.checkpoint.clone(),
                self.transcript.model.clone(),
                self.transcript.effort.clone(),
            ),
        };
        // The old session ends, asked to finish; its exit isn't news, so stop listening first.
        self.stop_listening();
        if let Some(session) = self.session.take() {
            cx.background_spawn(async move { session.shutdown(SHUTDOWN_GRACE) }).detach();
        }
        self.delivery.ended();
        // Nothing of it goes on later: not its pause, nor a turn to pick up after a restart.
        self.end_pause(cx);
        self.auto_resumes = 0;
        self.limit_shown = false;
        self.limit_hit = None;
        self.background_work = 0;
        self.stopping = false;
        self.interrupted = false;
        self.forget_restart();
        self.handoff = None;
        self.resume_at = None;
        self.session_mode = None;
        self.routed.clear();
        self.transcript.forget_session();
        // The thread is the new agent's from here, in the folder it works in.
        self.active = index;
        self.model_choice = to
            .model
            .as_ref()
            .map(|choice| model.as_ref().map_or(choice.clone(), |model| model.id.clone()))
            .or(ticket_model);
        self.effort_choice.clone_from(&to.effort);
        self.in_worktree = false;
        self.session_folder = Some(works_in).filter(|folder| *folder != self.cwd);
        if let Some(bot) = &self.bot {
            bot.set_agent(to.agent, self.model_choice.clone(), self.effort_choice.clone());
        }
        let mark = Continued { with: agents::label(to.agent, model.as_ref()), from, reason };
        tracing::info!(thread = %self.id, with = %mark.with, from = %mark.from, "The thread goes on with another agent");
        let at = self.transcript.items.len();
        let item = Item::FreshSession {
            bot: String::new(),
            handoff: Some(handoff.clone()),
            at: Some(now()),
            continued: Some(mark.clone()),
        };
        self.transcript.items.push(item);
        self.changed(at, cx);
        cx.emit(SaveThread);
        // The handoff starts the new session at once, ahead of what waited.
        let message = Queued {
            id: message_id(),
            text: handoff,
            attachments: Vec::new(),
            images: Vec::new(),
            origin: Origin::Handoff,
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        let handoff_id = message.id.clone();
        let steps = self.delivery.deliver_first(message);
        if !self.run(steps, cx) {
            return Err(self.hand_back(before, &handoff_id, at, &mark, cx));
        }
        Ok(mark)
    }

    /// The agent a thread was to go on with couldn't start ([`Self::continue_with`]):
    /// the thread goes back to what it was, with the agent it had, its session (to resume
    /// later) and its pause, waiting again as it did; the line saying it changed hands
    /// goes, and the error stays. What to tell whoever asked.
    fn hand_back(
        &mut self,
        before: Handing,
        handoff: &str,
        mark_at: usize,
        mark: &Continued,
        cx: &mut Context<Self>,
    ) -> String {
        let error = self.transcript.items[mark_at..]
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Error { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "it didn't start".to_owned());
        tracing::warn!(thread = %self.id, with = %mark.with, "The agent to go on with couldn't start: {error}");
        // The handoff was for the agent that didn't start.
        let _ = self.delivery.take(handoff);
        if matches!(self.transcript.items.get(mark_at), Some(Item::FreshSession { continued: Some(_), .. })) {
            self.transcript.items.remove(mark_at);
        }
        self.active = before.active;
        self.model_choice = before.model_choice;
        self.effort_choice = before.effort_choice;
        self.in_worktree = before.in_worktree;
        self.session_folder = before.session_folder;
        self.interrupted = before.interrupted;
        self.restart_message = before.restart_message;
        self.limit_shown = before.limit_shown;
        (self.transcript.session_id, self.transcript.checkpoint, self.transcript.model, self.transcript.effort) =
            before.session;
        if let (Some(bot), Some(kind)) = (&self.bot, self.agent_kind()) {
            bot.set_agent(kind, self.model_choice.clone(), self.effort_choice.clone());
        }
        // What waits stays held (the failed start held it), as while the thread waited.
        self.pause = before.pause;
        self.arm_pause(cx);
        self.changed(mark_at, cx);
        self.save_queue();
        cx.emit(SaveThread);
        format!("{} couldn't start, so the thread stays with {} as it was: {error}", mark.with, mark.from)
    }

    /// The agent's last reply in the conversation.
    fn last_reply(&self) -> Option<String> {
        self.transcript.last_reply().map(str::to_owned)
    }

    /// A test hook for screenshots: adds `item` to the conversation as if the agent made it.
    #[cfg(debug_assertions)]
    pub fn push_test_item(&mut self, item: Item, cx: &mut Context<Self>) {
        self.transcript.items.push(item);
        let changed = self.transcript.items.len() - 1;
        self.changed(changed, cx);
    }

    /// Shows `error` in the thread, such as one the user's message ran into.
    pub fn show_error(&mut self, error: String, cx: &mut Context<Self>) {
        let changed = self.push_error(error);
        self.changed(changed, cx);
    }

    fn push_error(&mut self, error: String) -> usize {
        self.transcript.items.push(Item::Error { text: error, hint: None });
        self.transcript.items.len() - 1
    }

    /// Answers the permission request of the tool call at `index`: the
    /// operator does, and joins if the thread is not assigned to a task.
    pub fn answer(&mut self, index: usize, allow: bool, cx: &mut Context<Self>) {
        if self.task_party.is_none() {
            self.join(Participant::Operator, cx);
        }
        self.reply(index, &Reply::Permission(allow), cx);
    }

    /// Answers what the agent asks through the tool call at `index`: its
    /// questions. The operator joins if it is not assigned to a task.
    pub fn answer_prompt(&mut self, index: usize, answer: &PromptAnswer, cx: &mut Context<Self>) {
        if self.task_party.is_none() {
            self.join(Participant::Operator, cx);
        }
        self.reply(index, &Reply::Prompt(answer.clone()), cx);
    }

    /// Passes `reply` on to the agent for the request of the tool call at `index`.
    fn reply(&mut self, index: usize, reply: &Reply, cx: &mut Context<Self>) {
        // Questions from before a restart go to the agent as it resumes, once all are decided.
        if self.transcript.decide_held(index, reply).is_some() {
            self.changed(index, cx);
            cx.emit(SaveThread);
            self.resume_after_restart(cx);
            return;
        }
        let Some(request) = self.transcript.answer(index, reply) else { return };
        self.routed.remove(&request.id);
        let sent = self.session.as_ref().map(|session| match reply {
            Reply::Permission(allow) => session.answer(&request, *allow),
            Reply::Prompt(answer) => session.answer_prompt(&request, answer),
        });
        if let Some(Err(err)) = sent {
            let changed = self.push_error(format!("{err:#}"));
            self.changed(changed, cx);
        }
        self.changed(index, cx);
        cx.emit(SaveThread);
    }

    /// Decides request `id` its agent waits on, from another thread (its
    /// bot's, or the agent's that started it): the operator stays out of it.
    /// Refused when nothing waits on that request any more, or the decision
    /// doesn't fit it.
    pub fn decide(&mut self, id: &str, decision: &Decision, cx: &mut Context<Self>) -> Result<(), String> {
        let gone = || format!("Request {id} doesn't wait any more: it was answered, or its turn ended");
        let (index, request) = self.transcript.asking(id).ok_or_else(gone)?;
        if self.session.is_none() {
            return Err(gone());
        }
        let reply = decision.reply_to(request).map_err(|why| {
            let asks = ar_agents::decision::Asks::of(request);
            format!("{why}: decide it with {}", ar_tools::threads::tool_for(asks))
        })?;
        self.reply(index, &reply, cx);
        Ok(())
    }

    /// Notes that request `id` went to the bot named `bot`, which it waits on.
    pub fn route(&mut self, id: String, bot: String, cx: &mut Context<Self>) {
        let index = self.transcript.asking(&id).map(|(index, _)| index);
        self.routed.insert(id, bot);
        // Its card says so.
        match index {
            Some(index) => self.changed(index, cx),
            None => cx.notify(),
        }
    }

    /// The name of the bot request `id` waits on, if it went to one.
    pub fn waiting_on(&self, id: &str) -> Option<&str> {
        self.routed.get(id).map(String::as_str)
    }

    /// Whether its agent waits on the operator: a request that didn't go to its bot.
    pub fn asks_operator(&self) -> bool {
        self.operator_request().is_some() || self.transcript.holds_questions()
    }

    /// The first request its agent waits on the operator for, if any, and
    /// its item: one that didn't go to its bot.
    pub fn operator_request(&self) -> Option<(usize, &ar_agents::PermissionRequest)> {
        self.transcript.items.iter().enumerate().find_map(|(index, item)| match item {
            Item::Tool(tool) => match &tool.status {
                ToolStatus::Asking(request) if !self.routed.contains_key(&request.id) => Some((index, request)),
                _ => None,
            },
            _ => None,
        })
    }

    /// The bot its agent waits on, by name, when everything it asks went to that bot.
    pub fn waiting_on_bot(&self) -> Option<&str> {
        let mut bots = self.transcript.requests().map(|request| self.waiting_on(&request.id));
        let first = bots.next()??;
        bots.all(|bot| bot == Some(first)).then_some(first)
    }

    /// The rule "Always allow" would add for the tool call at `index`, if it asks.
    pub fn always_rule(&self, index: usize) -> Option<&ar_agents::policy::AllowRule> {
        let Some(Item::Tool(tool)) = self.transcript.items.get(index) else { return None };
        let ToolStatus::Asking(request) = &tool.status else { return None };
        request.always.as_deref()
    }

    /// Allows the tool call at `index`, and from now on what its rule covers in the repo.
    pub fn answer_always(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(rule) = self.always_rule(index).cloned()
            && let Err(err) = self.policies.allow(&self.cwd, &self.policy, rule)
        {
            tracing::error!("Could not save the repo's rules: {err}");
        }
        self.answer(index, true, cx);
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
    /// thread shows as stopped instead; what waits stays until the next message.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.stop_with(None, cx);
    }

    /// Stops the agent's turn for `name` (a bot, or another thread's agent),
    /// as the user's Stop does, its running tools with it; the thread's line
    /// says who stopped it and why. Whether a turn was running to stop.
    pub fn stop_for(&mut self, name: &str, reason: Option<&str>, cx: &mut Context<Self>) -> bool {
        let running = self.transcript.busy && self.session.is_some();
        let note = match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
            Some(reason) => format!("Stopped by {name}: {reason}"),
            None => format!("Stopped by {name}"),
        };
        self.stop_with(Some(note), cx);
        running
    }

    fn stop_with(&mut self, note: Option<String>, cx: &mut Context<Self>) {
        if self.restart_message.is_some() {
            self.forget_restart();
            cx.emit(SaveThread);
            cx.notify();
        }
        if !self.transcript.busy || self.session.is_none() || self.stopping {
            return;
        }
        self.stop_note = note;
        // Nothing of the conversation runs while a bot hands over: that is put off, without a notice.
        if let Some(handoff) = &mut self.handoff {
            if !std::mem::replace(&mut handoff.stopped, true)
                && let Some(Err(err)) = self.session.as_ref().map(Session::interrupt)
            {
                tracing::warn!("Could not stop the bot's handoff: {err:#}");
            }
            return;
        }
        // What the agent keeps until its next point is asked back first, to wait with the rest.
        let steps = self.delivery.stopped();
        self.run(steps, cx);
        let Some(session) = &self.session else { return };
        self.stopping = true;
        let action = ThreadAction::SetState { id: self.id.clone(), state: ThreadState::Idle, at: now() };
        if let Err(err) = crate::data::database().apply(&ar_data::Actor::App, &action) {
            tracing::error!("Could not save that the turn was stopped: {err}");
        }
        if let Err(err) = session.interrupt() {
            let changed = self.push_error(format!("{err:#}"));
            self.changed(changed, cx);
        }
    }

    /// Ends the thread's session for good, such as when its bot is deleted:
    /// what waits stays unsent, and the agent goes through the supervisor's
    /// shutdown in the background (asked to finish, then stopped). Its exit
    /// still reaches the thread, which notes a turn it cut short.
    pub fn end_session(&mut self, cx: &mut Context<Self>) {
        self.rollover_check = None;
        let _ = self.delivery.stopped();
        self.delivery.ended();
        if self.handoff.take().is_some() {
            self.transcript.busy = false;
        }
        if let Some(session) = self.session.take() {
            cx.background_spawn(async move { session.shutdown(SHUTDOWN_GRACE) }).detach();
        }
        cx.notify();
    }

    /// Stops the process group before its chat's files and records are removed.
    /// No exit or delayed save from this session should reach the deleted chat.
    pub fn stop_for_delete(&mut self, cx: &mut Context<Self>) {
        self.stop_listening();
        self.stream_save = None;
        // Session's drop stops the supervised process group synchronously.
        self.session = None;
        let _ = self.delivery.stopped();
        self.delivery.ended();
        self.background_work = 0;
        if self.transcript.busy {
            let first = self.transcript.stopped();
            self.changed(first, cx);
        }
    }

    pub fn set_model(&mut self, id: &str, cx: &mut Context<Self>) {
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

    pub fn set_effort(&mut self, effort: &str, cx: &mut Context<Self>) {
        self.effort_choice = Some(effort.to_owned());
        if let Some(session) = &self.session
            && session.set_effort(effort).is_ok()
        {
            self.transcript.effort = Some(effort.to_owned());
        }
        cx.notify();
    }

    /// Switches the running session to the app's permission mode when it
    /// changed in the settings since, before the next message goes.
    fn follow_permission_mode(&mut self) {
        let mode = permission_mode();
        let Some(session) = self.session.as_ref().filter(|_| self.session_mode != Some(mode)) else { return };
        match session.set_permission_mode(mode) {
            Ok(true) => self.session_mode = Some(mode),
            // The agent can't switch while it runs: its next session starts with it.
            Ok(false) => {}
            Err(err) => tracing::warn!("Couldn't switch the permission mode: {err:#}"),
        }
    }

    /// The agent, model and effort picked for the thread (none for the defaults).
    pub fn choice(&self) -> (Option<AgentKind>, Option<String>, Option<String>) {
        (self.agent_kind(), self.model_choice.clone(), self.effort_choice.clone())
    }

    /// Switches the thread to the agent `kind` with `model` and `effort`,
    /// before its first message, as a task asks.
    pub fn choose(&mut self, kind: AgentKind, model: Option<String>, effort: Option<String>) -> bool {
        let Some(index) = self.agents.iter().position(|agent| agent.kind == kind) else { return false };
        if !self.transcript.items.is_empty() || self.session.is_some() {
            return index == self.active;
        }
        self.active = index;
        self.model_choice = model;
        self.effort_choice = effort;
        true
    }

    /// Switches the thread to another of the agents, before its first message.
    pub fn select_agent(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == self.active || !self.transcript.items.is_empty() || self.session.is_some() {
            return;
        }
        self.active = index;
        self.model_choice = None;
        self.effort_choice = None;
        cx.notify();
    }

    /// Marks the items from `first` on as changed, to save and show.
    fn changed(&mut self, first: usize, cx: &mut Context<Self>) {
        if first < self.transcript.items.len() {
            self.unsaved_from = Some(self.unsaved_from.map_or(first, |from| from.min(first)));
        }
        cx.emit(ItemsChanged(first));
        cx.notify();
    }
}

/// A submitted decision or a restarted session makes the old request unanswerable.
fn worker_request_waits(request: &WorkerRequest) -> bool {
    crate::data::database()
        .read(|read| {
            let Some(thread) = read.get::<thread_data::StoredThread>(&request.thread)? else { return Ok(false) };
            if thread.meta.resume_on_start {
                return Ok(false);
            }
            let items = thread_data::transcript(read, &request.thread, request.index..request.index + 1)?;
            Ok(matches!(items.first(), Some(Item::Tool(tool))
                if matches!(&tool.status, ToolStatus::Asking(ask) if ask.id == request.id)))
        })
        .unwrap_or_else(|err| {
            tracing::error!("Could not check the worker's waiting request: {err}");
            true
        })
}

/// Resolves pauses from the local thread records, which also cover source
/// threads that have not been opened since a restart.
fn render_pause_notices(mut message: Queued) -> Option<Queued> {
    // When the same thread is watched both ways, show the task's label and link.
    message.pauses.sort_by_key(|notice| notice.origin != Origin::Task);
    message.origin = Origin::Thread;
    let prompts = crate::data::database().read(|read| {
        let mut groups: Vec<(AgentKind, Option<i64>, Vec<&PauseNotice>)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for notice in &message.pauses {
            let Some(thread) = read.get::<thread_data::StoredThread>(&notice.thread)? else { continue };
            let Some(pause) = thread.meta.paused.filter(|pause| pause.since == notice.since) else { continue };
            if notice.origin == Origin::Task {
                message.origin = Origin::Task;
            }
            if !seen.insert(&notice.thread) {
                continue;
            }
            if let Some((_, _, notices)) =
                groups.iter_mut().find(|(agent, until, _)| *agent == thread.meta.agent && *until == pause.until)
            {
                notices.push(notice);
            } else {
                groups.push((thread.meta.agent, pause.until, vec![notice]));
            }
        }
        message.cards.clear();
        Ok(groups
            .into_iter()
            .map(|(agent, until, notices)| {
                let when = until
                    .and_then(|until| jiff::Timestamp::from_second(until).ok())
                    .map_or_else(|| "when the limit resets".to_owned(), |until| format!("at {until}"));
                let agent = agent.name();
                let mut labels: Vec<_> = notices.iter().map(|notice| notice.label.as_str()).collect();
                let last = labels.pop().expect("each group starts with one notice");
                let heading = if labels.is_empty() {
                    format!("{last} is paused: {agent}'s usage limit is reached.")
                } else {
                    format!("{} and {last} are paused: {agent}'s usage limit is reached.", labels.join(", "))
                };
                for notice in &notices {
                    let mut card = notice.card.clone();
                    card.text = format!("{agent}'s usage limit is reached. Resumes {when}.");
                    message.cards.push(card);
                }
                let resumes = if notices.len() == 1 { "It goes on by itself" } else { "They go on by themselves" };
                let threads =
                    notices.iter().map(|notice| format!("\"{}\"", notice.thread)).collect::<Vec<_>>().join(", ");
                // The agent with room as they paused, by routing's rules: offered, not taken.
                let offer = notices.iter().find_map(|notice| notice.offer.as_ref());
                match offer {
                    Some(offer) => format!(
                        "{heading} {}. {resumes} {when}, and nothing moves unless you ask: {} has room, \
                         so to go on with it now, use thread_continue_with with a thread from {threads} \
                         and agent \"{}\".",
                        offer.reason,
                        offer.to.name(),
                        offer.to.id()
                    ),
                    None => format!(
                        "{heading} {resumes} {when}. To go on sooner, use thread_continue_with with \
                         a thread from {threads} and an agent that has room (usage_status shows which)."
                    ),
                }
            })
            .collect::<Vec<_>>())
    });
    let prompts = match prompts {
        Ok(prompts) => prompts,
        Err(err) => {
            tracing::error!("Could not check the threads in a usage-limit notice: {err}");
            return None;
        }
    };
    if prompts.is_empty() {
        return None;
    }
    message.text = prompts.join("\n\n");
    Some(message)
}

fn notice_clock() -> i64 {
    i64::try_from(now_millis()).unwrap_or(i64::MAX)
}

fn running_event(origin: Origin) -> ThreadEvent {
    if origin == Origin::Thread { ThreadEvent::Corresponding } else { ThreadEvent::Running }
}

/// The previous process owned its outstanding requests. Ask the resumed
/// session to issue fresh requests so decisions go through the normal live
/// CLI, policy and bot routing again.
fn restart_message(items: &[Item], has_session: bool, hold_questions: bool) -> String {
    let mut message = RESTART_MESSAGE.to_owned();
    let turn = items.iter().rposition(|item| matches!(item, Item::User { .. }));
    if let Some(index) = turn
        && !has_session
        && let Item::User { text, .. } = &items[index]
    {
        // Updates sent with the user's message came to the agent in the same prompt.
        let own = |item: &Item| matches!(item, Item::User { origin: Origin::User, .. });
        let before = index.checked_sub(1).map(|before| &items[before]).filter(|item| own(item) && !own(&items[index]));
        let text = match before {
            Some(Item::User { text: first, .. }) => format!("{first}\n\n{text}"),
            _ => text.clone(),
        };
        let _ = write!(message, "\n\nThe interrupted message was:\n{text}");
    }
    let mut requests = items[turn.map_or(0, |index| index + 1)..]
        .iter()
        .filter_map(|item| match item {
            Item::Tool(tool) => match &tool.status {
                // Questions held for the user's answer aren't asked again.
                ToolStatus::Asking(request)
                    if !(hold_questions && matches!(request.prompt, Some(ar_agents::Prompt::Questions { .. }))) =>
                {
                    Some(request)
                }
                _ => None,
            },
            _ => None,
        })
        .peekable();
    if requests.peek().is_some() {
        message.push_str(
            "\n\nReissue these unanswered requests through your tools before continuing. \
                          They still need a decision.",
        );
        for request in requests {
            let _ = write!(message, "\n- {}: {}", request.tool, request.input);
            if let Some(prompt) = &request.prompt
                && let Ok(json) = serde_json::to_string(prompt)
            {
                let _ = write!(message, "\n  {json}");
            }
        }
    }
    message
}

/// What the user decided on the questions the agent asked before the app
/// restarted, for its resume message: each question with its answer as given,
/// every pick and their own words verbatim, or `null` when they skipped it.
fn held_note(decided: &[ar_agents::transcript::Asked]) -> String {
    if decided.is_empty() {
        return String::new();
    }
    let mut note = String::from(HELD_NOTE);
    for asked in decided {
        for (at, question) in asked.questions.iter().enumerate() {
            let answer = asked.answers.as_ref().and_then(|answers| answers.get(at));
            let _ = write!(
                note,
                "\n- {}: {}",
                serde_json::Value::String(question.question.clone()),
                serde_json::to_string(&answer).unwrap_or_else(|_| "null".into())
            );
        }
    }
    note
}

/// Opens what the user decided on questions that waited through a restart.
const HELD_NOTE: &str = "\n\nWhile Agent Hub was closed, you asked the user these questions with AskUserQuestion, \
     and they have been decided (the answer to each as picked and typed, or null when skipped). Don't ask them again:";

/// A message the app sends for the user to keep the agent going: the
/// conversation shows it as a quiet line rather than a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPrompt {
    /// The usage limit that paused the thread reset.
    LimitReset,
    /// The app restarted while the agent worked.
    Restarted,
    /// The user carried on with a turn that was cut short.
    CarriedOn,
    /// Someone's pause that cut off a turn was lifted.
    Resumed,
}

impl AppPrompt {
    /// Which of the app's prompts `text` is, if the app sent it (not the user typing the same).
    pub fn of(text: &str, origin: Origin) -> Option<Self> {
        if origin != Origin::App {
            return None;
        }
        match text {
            LEGACY_LIMIT_RESET_MESSAGE | LIMIT_CONTINUE_MESSAGE => Some(Self::LimitReset),
            CARRY_ON_MESSAGE => Some(Self::CarriedOn),
            RESUME_MESSAGE => Some(Self::Resumed),
            // With what the agent is to do again, which the conversation doesn't show.
            text if text.starts_with(RESTART_MESSAGE) => Some(Self::Restarted),
            _ => None,
        }
    }

    /// What the line says happened.
    pub fn label(self) -> &'static str {
        match self {
            Self::LimitReset => "Usage limit reset",
            Self::Restarted => "Agent Hub restarted",
            Self::CarriedOn => "Turn cut short",
            Self::Resumed => "Resumed after a pause",
        }
    }
}

/// What a thread someone paused mid-turn tells its agent as it's resumed.
const RESUME_MESSAGE: &str = "Your work was paused before you finished, and has been resumed now. Carry on where you left off, and re-run any \
     command that was cut off.";

const RESTART_MESSAGE: &str = "Agent Hub restarted while you were working. Carry on from where you left off and re-run any command that was cut off.";

/// What a thread cut short tells its agent when the user carries on.
const CARRY_ON_MESSAGE: &str = "Your last turn was cut short before it finished. Carry on where you left off.";
/// The reset note accompanies the continuation or the first message from the queue.
const LIMIT_RESET_NOTE: &str = "Your usage limit has reset.";
const LIMIT_CONTINUE_MESSAGE: &str =
    "Your last turn was cut short before it finished. Your usage limit has reset. Carry on where you left off.";
const LEGACY_LIMIT_RESET_MESSAGE: &str = "Your usage limit has reset. Carry on where you left off.";
/// How often a paused thread has its agent's usage read again, in seconds.
const LIMIT_CHECK: i64 = 300;
/// How often, at most, a paused thread looks at the wall clock, in seconds.
const LIMIT_TICK: i64 = 30;
/// How many times in a row a thread goes on by itself after a usage limit
/// refuses it again, before it waits for the user.
const MAX_AUTO_RESUMES: u32 = 5;
/// How long after a limit's reset a paused thread goes on, in seconds.
const LIMIT_GRACE: i64 = 15;
/// Minimum time between automatic starts after usage resets.
const LIMIT_RESUME_SPACING: Duration = Duration::from_secs(30);
/// How long what an agent writes may go unsaved: a crash loses at most this much of it.
const STREAM_SAVE: Duration = Duration::from_secs(1);

/// Bound the wait for agents whose context report is late or missing.
const ROLLOVER_CHECK_WAIT: Duration = Duration::from_secs(1);

/// Whether `event` is the agent writing: its reply or its thinking, its own or a subagent's.
fn writes(event: &Event) -> bool {
    match event {
        Event::TextStarted | Event::TextDelta(_) | Event::ThinkingStarted | Event::ThinkingDelta(_) => true,
        Event::Subagent { event, .. } => writes(event),
        _ => false,
    }
}

/// How long an agent whose session ends for good has to finish, as when the app quits.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The folder a thread works in, as the agent that carries it on reads it:
/// where, its branch, and what git says of it (the changes not committed,
/// with how many lines each adds and removes, and the commits since its
/// base), as the app last read them.
fn folder_state(info: &ar_repo::files::WorkspaceInfo, changes: &ar_repo::files::Changes) -> String {
    let mut text = info.folder.display().to_string();
    if let Some(main) = &info.worktree_of {
        let _ = write!(text, ", a git worktree of {}", main.display());
    }
    if let Some(branch) = &info.branch {
        let _ = write!(text, ", on the branch {branch}");
    }
    if info.root.is_none() {
        text.push_str("\nIt isn't in a git repository.");
        return text;
    }
    if changes.files.is_empty() {
        text.push_str("\n\ngit status: nothing uncommitted, as Agent Hub last read it.");
    } else {
        let _ = write!(
            text,
            "\n\ngit status and diff stat against HEAD, as Agent Hub last read them ({} files not committed):",
            changes.files.len()
        );
        for file in &changes.files {
            let _ = write!(text, "\n{} {} | +{} -{}", file.kind.letter(), file.path, file.additions, file.deletions);
        }
    }
    if !changes.commits.is_empty() {
        let base = info.base_branch.as_deref().unwrap_or("its base");
        let _ = write!(text, "\n\nCommits since {base}, newest first:");
        for commit in &changes.commits {
            let _ = write!(text, "\n{} {}", commit.short_id(), commit.subject);
        }
    }
    text
}

/// An id for a message on its way to the agent.
fn message_id() -> String {
    ar_store::threads::new_thread_id(now_millis())
}

/// The image file at `path`, to send along with a message; its path, which
/// the agent can read itself, when it can't be read or isn't an image it takes.
fn image(path: &Path) -> Attachment {
    let extension = path.extension().and_then(|ext| ext.to_str()).map(str::to_ascii_lowercase);
    let media_type = match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => return Attachment::Path(path.to_path_buf()),
    };
    match std::fs::read(path) {
        Ok(data) => Attachment::Image(Image { media_type, data }),
        Err(err) => {
            tracing::warn!("Could not read the image {}: {err}", path.display());
            Attachment::Path(path.to_path_buf())
        }
    }
}

/// What every agent may do without asking, as the settings say.
fn permission_mode() -> PermissionMode {
    crate::data::settings().read(|settings| settings.permission_mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asking(name: &str, prompt: Option<ar_agents::Prompt>) -> Item {
        let mut tool = ar_agents::transcript::Tool::started(ar_agents::ToolCall {
            id: "t".into(),
            name: name.into(),
            label: name.into(),
            server: None,
            kind: ar_agents::ToolKind::Other,
            summary: String::new(),
            input: "{}".into(),
        });
        tool.status = ToolStatus::Asking(ar_agents::PermissionRequest {
            id: format!("req-{name}"),
            tool_call_id: None,
            tool: name.into(),
            kind: ar_agents::ToolKind::Other,
            summary: String::new(),
            input: "{}".into(),
            always: None,
            prompt,
        });
        Item::Tool(Box::new(tool))
    }

    #[test]
    fn a_restart_does_not_ask_again_the_questions_held_for_the_user() {
        let question = ar_agents::Question {
            question: "Which color?".into(),
            header: "Color".into(),
            options: Vec::new(),
            multiple: false,
        };
        let items = [
            Item::User {
                text: "go".into(),
                attachments: Vec::new(),
                images: Vec::new(),
                rewind: None,
                origin: Origin::User,
                cards: Vec::new(),
                at: None,
            },
            asking("AskUserQuestion", Some(ar_agents::Prompt::Questions { questions: vec![question.clone()] })),
            asking("Bash", None),
        ];
        // Held, the questions aren't reissued (the agent asking them again was met with a decline
        // for the user who couldn't tell it from the card above); approvals still are.
        let held = restart_message(&items, true, true);
        assert!(held.contains("Bash:") && !held.contains("AskUserQuestion"), "{held}");
        let all = restart_message(&items, true, false);
        assert!(all.contains("Bash:") && all.contains("AskUserQuestion:"), "{all}");
    }

    #[test]
    fn what_the_user_decided_on_held_questions_goes_to_the_agent_verbatim() {
        use ar_agents::transcript::Asked;
        let ask = |text: &str| ar_agents::Question {
            question: text.into(),
            header: String::new(),
            options: Vec::new(),
            multiple: true,
        };
        assert_eq!(held_note(&[]), "");
        let note = held_note(&[Asked {
            questions: vec![ask("Which platforms?"), ask("Which \"color\"?")],
            answers: Some(vec![
                ar_agents::Answer { picked: vec!["Linux".into(), "macOS".into()], typed: " FreeBSD, \"BeOS\" ".into() },
                ar_agents::Answer::default(),
            ]),
        }]);
        assert!(note.starts_with(HELD_NOTE), "{note}");
        assert!(
            note.contains(r#"- "Which platforms?": {"picked":["Linux","macOS"],"typed":" FreeBSD, \"BeOS\" "}"#),
            "{note}"
        );
        let skipped = held_note(&[Asked { questions: vec![ask("Which?")], answers: None }]);
        assert!(skipped.ends_with(r#"- "Which?": null"#), "{skipped}");
    }

    #[test]
    fn a_restored_first_message_starts_as_it_was_decided() {
        let kept = FirstStart { worktree: false };
        // No worktree survives the restart.
        assert_eq!(restored_start(Some(kept), true, true), kept);
        // A record from before the decision was kept starts as a new ticket does.
        assert_eq!(restored_start(None, true, true), FirstStart { worktree: true });
        assert_eq!(restored_start(None, true, false), FirstStart { worktree: false });
        // Not a ticket's first message: nothing to start specially.
        assert_eq!(restored_start(Some(kept), false, true), kept);
        assert_eq!(restored_start(Some(FirstStart { worktree: true }), false, true), kept);
    }

    fn said(who: &str, text: &str) -> Item {
        let mut transcript = Transcript::default();
        if who == "user" {
            transcript.push_user(text.into(), Vec::new(), Vec::new(), Origin::User, Vec::new());
        } else {
            transcript.apply(Event::TextDelta(text.into()));
        }
        transcript.items.remove(0)
    }

    #[test]
    fn a_chats_first_turn_makes_the_request_for_its_name() {
        let first =
            [said("user", "Fix the login bug"), said("agent", "Check the cookie."), said("agent", "Then retry.")];
        let request = first_turn_title_request(&first, 0).unwrap();
        assert_eq!(request.user, "Fix the login bug");
        assert_eq!(request.reply, "Check the cookie.\n\nThen retry.");
        // Once: after a second message the chat has had its turn, and isn't asked again.
        let second = [first.as_slice(), &[said("user", "And then?"), said("agent", "Done.")]].concat();
        assert_eq!(first_turn_title_request(&second, 0), None);
        // Nor one whose earlier messages aren't at hand.
        assert_eq!(first_turn_title_request(&first, 40), None);
        // Nothing to name it from yet: no reply, or no words.
        assert_eq!(first_turn_title_request(&first[..1], 0), None);
        assert_eq!(first_turn_title_request(&[said("user", "  "), said("agent", "Hi")], 0), None);
        assert_eq!(first_turn_title_request(&[said("user", "Hi"), said("agent", " ")], 0), None);
    }

    #[test]
    fn what_the_agent_writes_is_saved_as_it_streams() {
        assert!(writes(&Event::TextDelta("Hel".into())));
        assert!(writes(&Event::ThinkingDelta("Hmm".into())));
        let nested = Event::Subagent { tool_call_id: "t".into(), event: Box::new(Event::TextDelta("x".into())) };
        assert!(writes(&nested));
        assert!(!writes(&Event::TurnFinished { error: None }));
    }

    fn pause_source(label: &str) -> (Queued, ThreadMeta) {
        let since = 1_796_144_000;
        let thread = ar_store::threads::new_thread_id(now_millis());
        let meta = serde_json::from_value(serde_json::json!({
            "id": thread,
            "agent": AgentKind::Codex,
            "title": label,
            "created": since,
            "updated": since,
            "state": "paused",
            "paused": {"since": since, "until": 1_796_144_400},
        }))
        .unwrap();
        let card = MessageCard { title: label.into(), text: String::new(), source: None };
        let pause = PauseNotice { origin: Origin::Task, thread, since, label: label.into(), card, offer: None };
        let queued = Queued {
            id: message_id(),
            text: String::new(),
            attachments: Vec::new(),
            images: Vec::new(),
            origin: Origin::Task,
            cards: Vec::new(),
            pauses: vec![pause],
        };
        (queued, meta)
    }

    fn busy_bot() -> Delivery {
        let mut delivery = Delivery::default();
        delivery.set_pause_renderer(render_pause_notices);
        let turn = Queued {
            id: message_id(),
            text: "Already working".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            origin: Origin::User,
            cards: Vec::new(),
            pauses: Vec::new(),
        };
        assert!(matches!(delivery.deliver(turn).as_slice(), [Step::Start, Step::Send(_)]));
        delivery
    }

    #[test]
    fn a_pause_queued_while_a_bot_is_busy_is_dropped_if_the_worker_resumed() {
        let hub = crate::data::database();
        let repo = PathBuf::from("/test/pause-notices");
        let (notice, mut meta) = pause_source("t86");
        hub.apply(&ar_data::Actor::App, &ThreadAction::Create { repo: repo.clone(), meta: meta.clone() }).unwrap();
        let mut delivery = busy_bot();
        assert_eq!(delivery.deliver(notice), []);
        assert_eq!(delivery.pending().count(), 1);
        meta.paused = None;
        meta.state = ThreadState::Running;
        hub.apply(&ar_data::Actor::App, &ThreadAction::Save { repo, meta }).unwrap();

        assert_eq!(delivery.observe(&Event::TurnFinished { error: None }), []);
        assert!(delivery.is_free());
    }

    #[test]
    fn the_bot_gets_one_notice_for_workers_waiting_on_the_same_limit() {
        let hub = crate::data::database();
        let mut delivery = busy_bot();
        let mut threads = Vec::new();
        for label in ["t86", "t123", "t129", "t131"] {
            let (notice, meta) = pause_source(label);
            threads.push(meta.id.clone());
            let repo = PathBuf::from("/test/pause-notices");
            hub.apply(&ar_data::Actor::App, &ThreadAction::Create { repo, meta }).unwrap();
            assert_eq!(delivery.deliver(notice), []);
            if label == "t86" {
                assert_eq!(
                    delivery.deliver(Queued {
                        id: message_id(),
                        text: "The docs are ready".into(),
                        attachments: Vec::new(),
                        images: Vec::new(),
                        origin: Origin::Task,
                        cards: Vec::new(),
                        pauses: Vec::new(),
                    }),
                    []
                );
            }
        }

        let steps = delivery.observe(&Event::TurnFinished { error: None });
        let [Step::Send(notice)] = steps.as_slice() else { panic!("expected one notice, got {steps:?}") };
        assert!(notice.text.starts_with("t86, t123, t129 and t131 are paused: Codex's usage limit is reached."));
        assert!(notice.text.contains("2026-12-01T17:00:00Z"));
        assert!(notice.text.contains("thread_continue_with") && notice.text.contains("usage_status"));
        assert!(threads.iter().all(|thread| notice.text.contains(thread)));
        assert_eq!(notice.cards.len(), 4);
        assert_eq!(delivery.pending().count(), 1);
        assert!(matches!(
            delivery.observe(&Event::TurnFinished { error: None }).as_slice(),
            [Step::Send(message)] if message.text == "The docs are ready"
        ));
    }

    #[test]
    fn the_bot_hears_of_the_agent_with_room_it_may_continue_with() {
        let hub = crate::data::database();
        let mut delivery = busy_bot();
        let (mut notice, meta) = pause_source("t209");
        let thread = meta.id.clone();
        hub.apply(&ar_data::Actor::App, &ThreadAction::Create { repo: PathBuf::from("/test/pause-offers"), meta })
            .unwrap();
        notice.pauses[0].offer = Some(ar_agents::delivery::LimitOffer {
            to: AgentKind::Claude,
            reason: "Codex hit its 5-hour limit (resets 14:30)".into(),
        });
        assert_eq!(delivery.deliver(notice), []);

        let steps = delivery.observe(&Event::TurnFinished { error: None });
        let [Step::Send(notice)] = steps.as_slice() else { panic!("expected the notice, got {steps:?}") };
        assert!(
            notice.text.starts_with(
                "t209 is paused: Codex's usage limit is reached. Codex hit its 5-hour limit (resets 14:30). \
                 It goes on by itself"
            ),
            "{}",
            notice.text
        );
        assert!(notice.text.contains("nothing moves unless you ask: Claude Code has room"), "{}", notice.text);
        assert!(
            notice.text.contains(&format!("thread_continue_with with a thread from \"{thread}\" and agent \"claude\""))
        );
    }
}

/// A bot's thread run against `scripts/fake-claude.py`, the stand-in for
/// Claude Code that the UI checks use: a message with `fills` makes it
/// report just over 150,000 tokens, so it hands over to a fresh session.
#[cfg(all(test, unix))]
mod handoff_tests {

    use gpui::TestAppContext;

    use ar_store::bots::NewBot;

    use super::*;

    /// What the stand-in writes when asked to hand over.
    const HANDOFF: &str = "Carry on: watch the index.";

    struct Bench {
        cx: TestAppContext,
        runner: Entity<ThreadRunner>,
        bots: BotStore,
        _dir: tempfile::TempDir,
    }

    impl Bench {
        /// The thread of a bot named Keeper, before its first message.
        fn new() -> Self {
            Self::opened(None)
        }

        /// The thread of a bot named Keeper as the app opens it: with
        /// `waiting`, a message that waited for its agent since the app's
        /// last run.
        fn opened(waiting: Option<&str>) -> Self {
            let cx = TestAppContext::single();
            let dir = tempfile::tempdir().unwrap();
            // The bot is this test's own; the settings are every test's.
            let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
            crate::data::settings().update(|settings| settings.agents = vec![AgentKind::Claude, AgentKind::Codex]);
            let bots = BotStore::new(hub.clone(), dir.path().join("bots"), dir.path().join("trash"));
            let new = NewBot { name: "Keeper".into(), ..NewBot::default() };
            let thread = ar_store::threads::new_thread_id(now_millis());
            let bot = bots.create(&new, AgentKind::Claude, thread, now()).unwrap();
            let home = bots.home(&bot.id);
            let claude = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-claude.py");
            let runner = cx.update(|cx| {
                let app = SharedContext {
                    agents: vec![DetectedAgent { kind: AgentKind::Claude, path: claude, version: None }],
                    catalog: cx.new(|_| Catalog::default()),
                    app_socket: None,
                    store: ThreadStore::new(dir.path().join("threads")),
                    policies: PolicyStore::new(hub),
                    reviews: cx.new(Reviews::new),
                };
                let folder = cx.new(|cx| Folder::new(&home, cx));
                let link = BotLink { store: bots.clone(), id: bot.id.clone(), side: None };
                let mut init = ThreadInit { bot: Some(link), ..ThreadInit::new(bot.thread.clone()) };
                if let Some(text) = waiting {
                    let message = Queued {
                        id: message_id(),
                        text: text.to_owned(),
                        attachments: Vec::new(),
                        images: Vec::new(),
                        origin: Origin::User,
                        cards: Vec::new(),
                        pauses: Vec::new(),
                    };
                    let enqueue = ThreadAction::Enqueue { repo: home.clone(), thread: bot.thread.clone(), message };
                    crate::data::database().apply(&ar_data::Actor::App, &enqueue).unwrap();
                    let meta = serde_json::json!({
                        "id": bot.thread, "agent": AgentKind::Claude, "title": "Keeper", "created": 0, "updated": 0,
                    });
                    init.meta = Some(serde_json::from_value(meta).unwrap());
                }
                cx.new(|cx| ThreadRunner::new(app, home.clone(), init, folder, ToolPolicy::default(), cx))
            });
            Self { cx, runner, bots, _dir: dir }
        }

        fn read<R>(&self, read: impl FnOnce(&ThreadRunner) -> R) -> R {
            self.runner.read_with(&self.cx, |runner, _| read(runner))
        }

        fn update<R>(&mut self, update: impl FnOnce(&mut ThreadRunner, &mut Context<ThreadRunner>) -> R) -> R {
            self.runner.update(&mut self.cx, update)
        }

        fn send(&mut self, text: &str) {
            assert!(self.update(|runner, cx| runner.send_user(text.to_owned(), Vec::new(), Vec::new(), cx)));
        }

        /// Follows the session until `done`, which `what` names.
        #[track_caller]
        fn wait(&mut self, what: &str, done: impl Fn(&ThreadRunner) -> bool) {
            let (send, receive) = async_channel::bounded(1);
            let _changes = self.cx.update(|cx| {
                let send = send.clone();
                cx.observe(&self.runner, move |_, _| {
                    let _ = send.try_send(());
                })
            });
            let executor = self.cx.executor();
            let deadline = executor.timer(Duration::from_secs(30));
            let _timeout = executor.spawn(async move {
                deadline.await;
                send.close();
            });
            // The fake CLI runs outside GPUI's executor and wakes it with its next event.
            executor.allow_parking();
            let reached = self.cx.foreground_executor().block_test(async {
                while !self.read(&done) {
                    if receive.recv().await.is_err() {
                        return false;
                    }
                }
                true
            });
            executor.forbid_parking();
            assert!(reached, "waited too long for {what}: {:#?}", self.read(|runner| runner.transcript.items.clone()));
        }

        /// The conversation, a line an item: who, and what they said.
        fn lines(&self) -> Vec<String> {
            self.read(|runner| {
                let line = |item: &Item| match item {
                    Item::User { text, origin, .. } => format!("{origin:?}: {text}"),
                    Item::Agent { text, .. } => format!("Agent: {text}"),
                    Item::FreshSession { continued: Some(continued), .. } => continued.label(),
                    Item::FreshSession { bot, handoff, .. } => format!("Fresh session of {bot}: {handoff:?}"),
                    Item::Notice { text } => format!("Notice: {text}"),
                    Item::Error { text, .. } => format!("Error: {text}"),
                    Item::Tool(_) | Item::Thinking { .. } | Item::Compacted { .. } => "Other".to_owned(),
                };
                runner.transcript.items.iter().map(line).collect()
            })
        }

        fn session_id(&self) -> Option<String> {
            self.read(|runner| runner.transcript.session_id.clone())
        }
    }

    #[test]
    fn a_message_that_waited_for_a_bot_starts_its_session_as_the_bot() {
        // The app opens the bot's thread with a message still waiting from its last run:
        // the session it starts at once is the bot's, with its role in what it's told.
        let mut bench = Bench::opened(Some("whoami"));
        bench.wait("the bot's reply", |runner| answered(runner, "I am"));
        assert_eq!(bench.lines(), ["User: whoami", "Agent: I am Keeper."]);
    }

    /// Whether the agent replied to a message holding `text`, and is done.
    fn answered(runner: &ThreadRunner, text: &str) -> bool {
        let replied = |item: &Item| matches!(item, Item::Agent { text: reply, .. } if reply.contains(text));
        !runner.transcript.busy && runner.transcript.items.iter().any(replied)
    }

    #[test]
    fn a_bots_full_session_hands_over_to_a_fresh_one_out_of_sight() {
        let mut bench = Bench::new();
        bench.send("the cache fills gradually");
        bench.wait("the handoff to start", |runner| runner.activity() == Some(Activity::HandingOver));
        let first_session = bench.session_id().expect("the first session said its id");
        assert_eq!(bench.lines(), ["User: the cache fills gradually", "Agent: OK: the cache fills gradually"]);
        // The thread shows as working, but it isn't a turn to go on with after a restart.
        assert!(bench.read(|runner| runner.is_busy() && runner.state() == ThreadState::Idle));

        // What's sent meanwhile waits, without being held, for the fresh session.
        bench.update(|runner, cx| {
            runner.queue_user("and the tests?".into(), Vec::new(), Vec::new(), cx);
            runner.deliver("t1 (Index the docs) is done".into(), Origin::Task, cx);
        });
        let waiting: Vec<String> =
            bench.read(|runner| runner.waiting().into_iter().map(|queued| queued.text).collect());
        assert_eq!(waiting, ["and the tests?", "t1 (Index the docs) is done"]);
        assert!(!bench.read(ThreadRunner::is_held));

        bench.wait("the fresh session to answer what waited", |runner| answered(runner, "and the tests?"));
        let lines = bench.lines();
        // Neither the request nor the bot's reply to it is in the conversation: one mark is.
        assert!(
            !lines.iter().any(|line| line.contains("give way") || line == &format!("Agent: {HANDOFF}")),
            "{lines:#?}"
        );
        assert_eq!(lines[2], format!("Fresh session of Keeper: Some({HANDOFF:?})"));
        assert_eq!(lines.iter().filter(|line| line.starts_with("Fresh session")).count(), 1);
        assert!(!lines.iter().any(|line| line.starts_with("Notice") || line.starts_with("Error")), "{lines:#?}");
        // The fresh session is another one, and the handoff was its first message, not shown as one.
        let fresh_session = bench.session_id().expect("the fresh session said its id");
        assert_ne!(fresh_session, first_session);
        let first_reply =
            format!("Agent: OK: {}", handoff_prompt(HANDOFF).split_whitespace().collect::<Vec<_>>().join(" "));
        assert_eq!(lines[3], first_reply);
        // What was sent during the handoff reached the fresh session, after the handoff.
        assert_eq!(lines[4..6], ["User: and the tests?", "Task: t1 (Index the docs) is done"]);
        assert_eq!(lines[6], "Agent: OK: and the tests? t1 (Index the docs) is done");
        assert_eq!(lines.len(), 7);
        assert!(bench.read(|runner| runner.waiting().is_empty() && !runner.is_held()));
        // The handoff is kept for a session that starts without one, and this one doesn't hand over again.
        let bot = bench.read(|runner| runner.bot.clone()).unwrap();
        assert_eq!(bench.bots.checkpoint(&bot.id).as_deref(), Some(HANDOFF));
        assert!(bot.session_started().is_some());
        assert!(bench.read(|runner| runner.activity().is_none() && runner.transcript.began_with_handoff()));
        // The fresh session can still look up what the one before was told, as thread_read gives it.
        let found = bench.read(|runner| {
            let read = ar_tools::conversation::Read { last: 10, before: None, query: Some("CACHE fills".into()) };
            ar_tools::conversation::read(&runner.transcript.items, &read, true)
        });
        assert!(found.starts_with("2 messages hold"), "{found}");
        assert!(found.contains(", earlier session] the cache fills gradually"), "{found}");
        let page = bench.read(|runner| {
            let read = ar_tools::conversation::Read { last: 10, before: None, query: None };
            ar_tools::conversation::read(&runner.transcript.items, &read, true)
        });
        assert!(page.contains("— Your session ended here at "), "{page}");
        assert!(page.contains("#3 [handoff to the fresh session, "), "{page}");
    }

    /// Has the thread's agent refused its turn for its usage limit, which
    /// resets in an hour, and the thread paused for it.
    fn hit_the_limit(bench: &mut Bench) {
        bench.send("hit the limit");
        bench.wait("the pause", |runner| runner.pause().is_some());
        let until = bench.read(|runner| runner.pause().and_then(|pause| pause.until)).expect("the reset time");
        assert!(until > now() + 3000, "{until}");
        assert_eq!(bench.read(ThreadRunner::state), ThreadState::Paused);
    }

    /// Whether the thread went on after the limit: the app's line, the agent's reply.
    fn went_on(runner: &ThreadRunner) -> bool {
        runner.pause().is_none() && answered(runner, "Back at it.")
    }

    #[test]
    fn a_pause_goes_on_within_a_tick_of_its_reset_even_after_the_machine_slept() {
        let mut bench = Bench::new();
        bench.update(|runner, _| runner.bot = None);
        hit_the_limit(&mut bench);
        // The machine sleeps past the reset: the wall clock moves on, the timers' clock doesn't.
        bench.update(|runner, _| {
            let pause = runner.pause.as_mut().unwrap();
            pause.since -= 4 * 3600;
            pause.until = Some(now() - 60);
        });
        bench.cx.executor().advance_clock(Duration::from_secs(LIMIT_TICK.unsigned_abs()));
        bench.wait("the thread to go on", went_on);
        let lines = bench.lines();
        assert_eq!(
            lines[lines.len() - 2..],
            [format!("App: {LIMIT_CONTINUE_MESSAGE}"), "Agent: Back at it.".to_owned()]
        );
        // The line says when it went on.
        let at = bench.read(|runner| match &runner.transcript.items[runner.transcript.items.len() - 2] {
            Item::User { text, origin, at, .. } => {
                assert_eq!(AppPrompt::of(text, *origin), Some(AppPrompt::LimitReset));
                *at
            }
            item => panic!("{item:?}"),
        });
        assert!(at.is_some_and(|at| (now() - at).abs() < 60), "{at:?}");
    }

    #[test]
    fn idle_threads_and_bots_clear_the_pause_without_sending_a_turn() {
        for bot in [false, true] {
            let mut bench = Bench::new();
            if !bot {
                bench.update(|runner, _| runner.bot = None);
            }
            bench.send("hello");
            bench.wait("the first reply", |runner| answered(runner, "OK: hello"));
            let before = bench.lines();
            bench.update(|runner, cx| {
                runner.pause_for_limit(Some(now() + 60), false, cx);
                runner.pause.as_mut().unwrap().until = Some(now() - LIMIT_GRACE);
                runner.check_pause(cx);
            });
            assert_eq!(bench.read(ThreadRunner::state), ThreadState::Idle);
            assert_eq!(bench.lines(), before);
            bench.send("real work");
            bench.wait("the next real reply", |runner| answered(runner, "OK: real work"));
            assert_eq!(&bench.lines()[before.len()..], ["User: real work", "Agent: OK: real work"]);
        }
    }

    #[test]
    fn three_threads_resume_oldest_first_thirty_seconds_apart() {
        let mut bench = Bench::new();
        let runners: Vec<_> = (0..3)
            .map(|_| {
                let runner = &bench.runner;
                bench.cx.update(|cx| {
                    let source = runner.read(cx);
                    let app = SharedContext {
                        agents: source.agents.clone(),
                        catalog: source.catalog.clone(),
                        app_socket: None,
                        store: source.store.clone(),
                        policies: source.policies.clone(),
                        reviews: source.reviews.clone(),
                    };
                    let cwd = source.cwd.clone();
                    let folder = source.folder.clone();
                    cx.new(|cx| {
                        let init = ThreadInit::new(message_id());
                        ThreadRunner::new(app, cwd, init, folder, ToolPolicy::default(), cx)
                    })
                })
            })
            .collect();
        let reset = now() - LIMIT_GRACE;
        // Arm in reverse order. The first runner to check must let the oldest start.
        for (index, runner) in [1_i64, 2, 3].into_iter().zip(&runners).rev() {
            runner.update(&mut bench.cx, |runner, cx| {
                runner.pause_for_limit(Some(now() + 60), true, cx);
                let pause = runner.pause.as_mut().unwrap();
                pause.since = reset + index - 30;
                pause.until = Some(reset);
            });
        }
        let resumed = |cx: &TestAppContext| {
            runners.iter().map(|runner| runner.read_with(cx, |runner, _| runner.pause().is_none())).collect::<Vec<_>>()
        };
        runners[2].update(&mut bench.cx, ThreadRunner::check_pause);
        bench.cx.run_until_parked();
        assert_eq!(resumed(&bench.cx), [true, false, false]);
        for expected in [[true, true, false], [true, true, true]] {
            let before = resumed(&bench.cx);
            bench.cx.executor().advance_clock(LIMIT_RESUME_SPACING.checked_sub(Duration::from_secs(1)).unwrap());
            assert_eq!(resumed(&bench.cx), before);
            bench.cx.executor().advance_clock(Duration::from_secs(1));
            assert_eq!(resumed(&bench.cx), expected);
        }
        for runner in runners {
            bench.runner = runner;
            bench.wait("one continuation to finish", went_on);
            assert_eq!(bench.lines().iter().filter(|line| line.contains(LIMIT_RESET_NOTE)).count(), 1);
        }
    }

    #[test]
    fn a_fresh_read_of_the_agents_usage_saying_it_takes_work_ends_a_pause() {
        let mut bench = Bench::new();
        bench.update(|runner, _| runner.bot = None);
        let book = bench.cx.update(|cx| {
            crate::data::use_hub(std::sync::Arc::new(ar_data::Hub::in_memory().unwrap()), cx);
            UsageBook::init_without_connectors(cx)
        });
        hit_the_limit(&mut bench);
        // Pausing doesn't wait for the CLI's rejected usage report to reach the book.
        // Finish that write and its notifications before recording newer usage.
        bench.cx.run_until_parked();
        assert!(book.read_with(&bench.cx, |book, _| {
            book.status(AgentKind::Claude).is_some_and(|status| status.is_limited(now()))
        }));
        bench.update(|runner, _| runner.pause.as_mut().unwrap().since -= 60);
        // The agent's usage, read again, says it's no longer limited: an hour before the reset it gave.
        let update = UsageUpdate { limited: Some(false), ..Default::default() };
        book.update(&mut bench.cx, |book, cx| book.record(AgentKind::Claude, update, cx));
        // The usage observation alone clears the pause, without advancing the clock.
        bench.cx.run_until_parked();
        assert!(bench.read(|runner| runner.pause().is_none()), "fresh usage did not clear the pause");
        bench.wait("the thread to go on", went_on);
    }

    #[test]
    fn a_message_to_a_thread_paused_by_a_limit_since_gone_goes_at_once() {
        let mut bench = Bench::new();
        bench.update(|runner, _| runner.bot = None);
        hit_the_limit(&mut bench);
        // The reset has passed, and no tick has come since.
        bench.update(|runner, cx| {
            let pause = runner.pause.as_mut().unwrap();
            pause.since -= 4 * 3600;
            pause.until = Some(now() - 60);
            runner.deliver("Reply from thread x: the index is ready".into(), Origin::Thread, cx);
        });
        bench.wait("the message to reach the agent", |runner| answered(runner, "the index is ready"));
        let lines = bench.lines();
        assert!(lines.contains(&format!("App: {LIMIT_CONTINUE_MESSAGE}")), "{lines:#?}");
        assert!(bench.read(|runner| runner.pause().is_none() && runner.waiting().is_empty()));
    }

    #[test]
    fn a_bot_has_a_paused_thread_go_on_only_once_its_limit_is_gone() {
        let mut bench = Bench::new();
        bench.update(|runner, _| runner.bot = None);
        hit_the_limit(&mut bench);
        // Still limited: it says until when, and stays paused.
        let until = bench.read(|runner| runner.pause().and_then(|pause| pause.until));
        assert_eq!(bench.update(ThreadRunner::go_on_if_free), GoOn::Limited { until });
        let answer = GoOn::Limited { until }.answer(until.unwrap() - 2 * 3600 - 600).unwrap();
        assert!(answer.contains("resets at") && answer.contains("(in 2h 10m)"), "{answer}");
        assert!(bench.read(|runner| runner.pause().is_some()));
        // The reset has passed: it goes on, as with Resume now.
        bench.update(|runner, _| {
            let pause = runner.pause.as_mut().unwrap();
            pause.until = Some(now() - 1);
        });
        assert_eq!(bench.update(ThreadRunner::go_on_if_free), GoOn::WentOn);
        bench.wait("the thread to go on", went_on);
        assert_eq!(bench.update(ThreadRunner::go_on_if_free), GoOn::NotPaused);
    }

    #[test]
    fn a_message_to_a_thread_still_paused_by_a_limit_waits() {
        let mut bench = Bench::new();
        hit_the_limit(&mut bench);
        bench.update(|runner, cx| runner.deliver("Reply from thread x: noted".into(), Origin::Thread, cx));
        bench.cx.run_until_parked();
        assert!(bench.read(|runner| runner.pause().is_some() && runner.waiting().len() == 1));
    }

    #[test]
    fn a_paused_bot_receives_its_waiting_notice_batch_with_the_reset_note() {
        let mut bench = Bench::new();
        hit_the_limit(&mut bench);
        let before = bench.lines();
        let notices = ["The index is ready, count this notice", "The build is fixed"];
        bench.update(|runner, cx| {
            runner.deliver("The checker is ready".into(), Origin::Thread, cx);
            for text in notices {
                runner.queue_bot_notice(
                    BotNotice {
                        group: text.into(),
                        origin: Origin::Task,
                        card: MessageCard { title: "Worker update".into(), text: text.into(), source: None },
                        kind: NoticeKind::Comment,
                    },
                    cx,
                );
            }
        });
        bench.cx.run_until_parked();
        assert_eq!(bench.lines(), before);
        assert!(bench.read(|runner| {
            runner.pause().is_some()
                && !runner.is_busy()
                && runner.queued().is_empty()
                && runner.delivery.has_deliverable_notices()
                && !runner.delivery.has_ready_notices()
        }));
        // A reset makes the waiting batch eligible for the scheduled start,
        // even before its quiet-period timer expires.
        bench.update(|runner, cx| {
            let pause = runner.pause.as_mut().unwrap();
            pause.since -= 4 * 3600;
            pause.until = Some(now() - 60);
            runner.check_pause(cx);
        });
        bench.wait("the pending batch", |runner| {
            runner.pause().is_none() && answered(runner, "Reset noted with: Updates")
        });
        let lines = bench.lines();
        let after = &lines[before.len()..];
        assert_eq!(after.len(), 4, "{lines:#?}");
        assert_eq!(after[0], "Thread: The checker is ready");
        assert_eq!(after[1], "Agent: OK: The checker is ready");
        assert!(after[2].starts_with("Task: Updates"), "{lines:#?}");
        assert!(after[3].starts_with("Agent: Reset noted with:"), "{lines:#?}");
        for notice in notices {
            assert!(after[2..].iter().all(|line| line.matches(notice).count() == 1), "{lines:#?}");
        }
        assert!(bench.read(|runner| runner.delivery.pending_notices().is_none()));
    }

    #[test]
    fn a_spend_limit_pauses_until_its_reset_and_shows_once() {
        let mut bench = Bench::new();
        bench.update(|runner, _| runner.bot = None);
        bench.send("spend limit");
        bench.wait("the pause", |runner| runner.pause().is_some() && !runner.is_busy());
        // Until the reset the limit gives (an hour away, as the stand-in has it).
        let until = bench.read(|runner| runner.pause().and_then(|pause| pause.until)).expect("the reset time");
        assert!((until - now() - 3600).abs() < 60, "{until}");
        let lines = bench.lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[1].starts_with("Error: You've hit your individual spend limit"), "{lines:#?}");
        // Going on before the reset is refused again: no other error, and no line saying it went on.
        bench.update(ThreadRunner::resume);
        assert!(bench.read(|runner| runner.pause().is_none()));
        bench.wait("the refusal", |runner| runner.pause().is_some() && !runner.is_busy());
        assert_eq!(bench.lines(), lines);
        assert_eq!(bench.read(|runner| runner.pause().and_then(|pause| pause.until)), Some(until));
    }

    #[test]
    fn a_handoff_that_fails_falls_back_to_a_fresh_session_from_memory() {
        let mut bench = Bench::new();
        bench.send("the cache fills badly");
        let fresh = |runner: &ThreadRunner| matches!(runner.transcript.items.last(), Some(Item::FreshSession { .. }));
        bench.wait("the fallback to a fresh session", fresh);
        let first_session = bench.read(|runner| {
            // Nothing to retry and nothing stopped: the old session is gone, quietly.
            assert!(!runner.is_busy() && !runner.has_session() && !runner.is_held());
            assert_eq!(runner.state(), ThreadState::Idle);
            runner.transcript.session_id.clone()
        });
        assert_eq!(first_session, None);
        assert_eq!(
            bench.lines(),
            ["User: the cache fills badly", "Agent: OK: the cache fills badly", "Fresh session of Keeper: None"]
        );
        // The next message starts the fresh session.
        bench.send("still there?");
        bench.wait("the fresh session's reply", |runner| answered(runner, "OK: still there?"));
        assert!(bench.session_id().is_some());
        assert_eq!(bench.lines().len(), 5);
    }

    #[test]
    fn stopping_a_handoff_keeps_the_session_without_a_notice() {
        let mut bench = Bench::new();
        bench.send("the cache fills until stopped");
        bench.wait("the handoff to start", |runner| runner.activity() == Some(Activity::HandingOver));
        let session = bench.session_id().expect("the first session said its id");
        bench.update(|runner, cx| {
            runner.queue_user("never mind".into(), Vec::new(), Vec::new(), cx);
            runner.stop(cx);
        });
        // The reply can be followed immediately by the next handoff, which waits for Stop too.
        bench.wait("the next handoff after the queued reply", |runner| {
            runner.activity() == Some(Activity::HandingOver) && runner.transcript.last_reply() == Some("OK: never mind")
        });
        // What waited goes to the session that stays; nothing says a turn was stopped.
        assert_eq!(bench.session_id(), Some(session));
        assert_eq!(
            bench.lines(),
            [
                "User: the cache fills until stopped",
                "Agent: OK: the cache fills until stopped",
                "User: never mind",
                "Agent: OK: never mind"
            ]
        );
    }
}

/// A thread run against the stand-ins for both agents (`scripts/fake-codex.py`
/// and `scripts/fake-claude.py`), carried on from one to the other. Each
/// answers the handoff with who it takes over from and what that agent said
/// last, which it leaves as it is.
#[cfg(all(test, unix))]
mod continue_tests {
    use std::time::{Duration, Instant};

    use gpui::TestAppContext;

    use super::*;

    struct Bench {
        cx: TestAppContext,
        runner: Entity<ThreadRunner>,
        catalog: Entity<Catalog>,
        /// Where the thread works.
        folder: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Bench {
        /// A thread of a repo on `first`, before its first message, which
        /// works in the repo's folder `inside` (the repo itself for "").
        fn new(first: AgentKind, inside: &str) -> Self {
            let cx = TestAppContext::single();
            let dir = tempfile::tempdir().unwrap();
            let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
            // The settings are every test's: both agents are on in all of them.
            crate::data::settings().update(|settings| settings.agents = vec![AgentKind::Claude, AgentKind::Codex]);
            let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
            let repo = dir.path().join("demo");
            let works_in = repo.join(inside);
            std::fs::create_dir_all(&works_in).unwrap();
            let agents = vec![
                DetectedAgent { kind: AgentKind::Claude, path: scripts.join("fake-claude.py"), version: None },
                DetectedAgent { kind: AgentKind::Codex, path: scripts.join("fake-codex.py"), version: None },
            ];
            let active = agents.iter().position(|agent| agent.kind == first).unwrap();
            let (runner, catalog) = cx.update(|cx| {
                let catalog = cx.new(|_| Catalog::default());
                let app = SharedContext {
                    agents,
                    catalog: catalog.clone(),
                    app_socket: None,
                    store: ThreadStore::new(dir.path().join("threads")),
                    policies: PolicyStore::new(hub),
                    reviews: cx.new(Reviews::new),
                };
                let folder = cx.new(|cx| Folder::new(&works_in, cx));
                let init = ThreadInit::new(ar_store::threads::new_thread_id(now_millis()));
                let runner = cx.new(|cx| ThreadRunner::new(app, repo.clone(), init, folder, ToolPolicy::default(), cx));
                runner.update(cx, |runner, cx| runner.select_agent(active, cx));
                (runner, catalog)
            });
            Self { cx, runner, catalog, folder: works_in, _dir: dir }
        }

        fn read<R>(&self, read: impl FnOnce(&ThreadRunner) -> R) -> R {
            self.runner.read_with(&self.cx, |runner, _| read(runner))
        }

        fn meta(&self) -> ThreadMeta {
            self.runner.read_with(&self.cx, ThreadRunner::meta).unwrap()
        }

        fn send(&mut self, text: &str) {
            let sent = self
                .runner
                .update(&mut self.cx, |runner, cx| runner.send_user(text.to_owned(), Vec::new(), Vec::new(), cx));
            assert!(sent);
        }

        fn continue_with(&mut self, to: &ContinueWith, task: Option<&str>) -> Result<Continued, String> {
            self.runner.update(&mut self.cx, |runner, cx| runner.continue_with(to, task, None, cx))
        }

        /// Follows the session until `done`, which `what` names.
        #[track_caller]
        fn wait(&mut self, what: &str, done: impl Fn(&ThreadRunner) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                self.cx.run_until_parked();
                if self.read(&done) {
                    return;
                }
                let items = self.read(|runner| runner.transcript.items.clone());
                assert!(Instant::now() < deadline, "waited too long for {what}: {items:#?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// The conversation, a line an item: who, and what they said.
        fn lines(&self) -> Vec<String> {
            self.read(|runner| {
                let line = |item: &Item| match item {
                    Item::User { text, origin, .. } => format!("{origin:?}: {text}"),
                    Item::Agent { text, .. } => format!("Agent: {text}"),
                    Item::FreshSession { continued: Some(continued), .. } => continued.label(),
                    Item::Error { text, .. } => format!("Error: {text}"),
                    _ => "Other".to_owned(),
                };
                runner.transcript.items.iter().map(line).collect()
            })
        }

        fn session_id(&self) -> Option<String> {
            self.read(|runner| runner.transcript.session_id.clone())
        }

        /// What the agent that went on last was told, which the mark keeps.
        fn handoff(&self) -> String {
            self.read(|runner| {
                let handoff = runner.transcript.items.iter().rev().find_map(|item| match item {
                    Item::FreshSession { handoff, continued: Some(_), .. } => handoff.clone(),
                    _ => None,
                });
                handoff.expect("a handoff")
            })
        }
    }

    /// Whether the agent replied with `text`, and is done.
    fn answered(runner: &ThreadRunner, text: &str) -> bool {
        let replied = |item: &Item| matches!(item, Item::Agent { text: reply, .. } if reply.contains(text));
        !runner.transcript.busy && runner.transcript.items.iter().any(replied)
    }

    fn to(agent: AgentKind) -> ContinueWith {
        ContinueWith { agent, model: None, effort: None, reason: None }
    }

    #[test]
    fn a_thread_paused_at_a_limit_goes_on_with_another_agent() {
        let mut bench = Bench::new(AgentKind::Codex, "");
        bench.send("write the notes");
        bench.wait("Codex's reply", |runner| answered(runner, "OK: write the notes"));
        let codex_session = bench.session_id();
        assert!(codex_session.is_some());
        bench.send("hit the limit");
        bench.wait("the pause", |runner| runner.pause().is_some() && !runner.transcript.busy);
        assert_eq!(bench.read(ThreadRunner::state), ThreadState::Paused);

        let mark = bench.continue_with(&to(AgentKind::Claude), Some("Task t1: Keep the notes")).unwrap();
        assert_eq!(mark.label(), "Continued with Claude Code · Codex reached its usage limit");
        // The pause is over for good: nothing of Codex's goes on by itself later.
        assert!(bench.read(|runner| runner.pause().is_none() && runner.resume_timer.is_none()));
        assert_eq!(bench.read(ThreadRunner::agent_kind), Some(AgentKind::Claude));
        bench.wait("Claude's reply", |runner| answered(runner, "Carrying on after Codex"));

        // The same thread: the conversation stays, then the mark, and Claude going on
        // without redoing what's done. What it was told isn't part of the conversation.
        let lines = bench.lines();
        assert_eq!(lines[..3], ["User: write the notes", "Agent: OK: write the notes", "User: hit the limit"]);
        let marked = lines.iter().position(|line| *line == mark.label()).expect("the mark");
        let handoff = bench.handoff();
        assert!(handoff.starts_with("Agent Hub: you're continuing work that Codex started"), "{handoff}");
        for part in [
            "Codex reached its usage limit",
            "Task t1: Keep the notes",
            "User: write the notes",
            "Codex: OK: write the notes",
            "User: hit the limit",
            &bench.folder.display().to_string(),
        ] {
            assert!(handoff.contains(part), "the handoff lacks {part:?}: {handoff}");
        }
        assert_eq!(lines[marked + 1], "Agent: Carrying on after Codex. Already done, not redone: OK: write the notes");
        assert_eq!(lines.len(), marked + 2);
        assert!(!lines.iter().any(|line| line.contains(LIMIT_RESET_NOTE)));

        // A session of Claude's own, and the thread's record says so.
        let session = bench.session_id();
        assert!(session.is_some() && session != codex_session, "{session:?}");
        let meta = bench.meta();
        assert_eq!((meta.agent, meta.paused, meta.session_folder), (AgentKind::Claude, None, None));
        assert_eq!(meta.session_id, session);

        // It carries on as any thread does.
        bench.send("and the index");
        bench.wait("the next reply", |runner| answered(runner, "OK: and the index"));
        assert_eq!(bench.session_id(), session);
    }

    #[test]
    fn the_agent_that_goes_on_works_where_the_thread_does() {
        // The thread works in a folder of its own, such as the worktree its first agent made.
        let mut bench = Bench::new(AgentKind::Codex, ".codex/worktrees/notes");
        bench.send("hello");
        bench.wait("Codex's reply", |runner| answered(runner, "OK: hello"));
        let mark = bench.continue_with(&to(AgentKind::Claude), None).unwrap();
        // Nothing stopped the thread: the mark only says who goes on.
        assert_eq!(mark.label(), "Continued with Claude Code");
        bench.wait("Claude's reply", |runner| answered(runner, "Carrying on after Codex"));
        bench.send("whereami");
        let folder = bench.folder.display().to_string();
        bench.wait("where Claude runs", |runner| answered(runner, &format!("I am in {folder}.")));
        // Kept with the thread, so a later session resumes there too.
        assert_eq!(bench.meta().session_folder, Some(bench.folder.clone()));
    }

    #[test]
    fn a_chat_with_no_repo_has_its_sessions_in_a_folder_of_its_own() {
        let cx = TestAppContext::single();
        let dir = tempfile::tempdir().unwrap();
        let hub = std::sync::Arc::new(ar_data::Hub::in_memory().unwrap());
        let (no_repo, id) = (ar_store::settings::no_repo_dir(), ar_store::threads::new_thread_id(now_millis()));
        let own = ar_store::settings::no_repo_folder(&id);
        let runner = cx.update(|cx| {
            let app = SharedContext {
                agents: Vec::new(),
                catalog: cx.new(|_| Catalog::default()),
                app_socket: None,
                store: ThreadStore::new(dir.path().join("threads")),
                policies: PolicyStore::new(hub),
                reviews: cx.new(Reviews::new),
            };
            let folder = cx.new(|cx| Folder::new(&own, cx));
            cx.new(|cx| ThreadRunner::new(app, no_repo.clone(), ThreadInit::new(id), folder, ToolPolicy::default(), cx))
        });
        // Kept under no repo's chats, it works and starts its sessions in its own folder.
        let (cwd, session_folder) =
            runner.read_with(&cx, |runner, _| (runner.cwd().to_path_buf(), runner.session_folder.clone()));
        assert_eq!((cwd, session_folder), (no_repo, Some(own)));
    }

    #[test]
    fn a_ticket_goes_on_with_the_agents_setup_for_its_work_unless_a_model_is_named() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        bench.send("draft it");
        bench.wait("Claude's reply", |runner| answered(runner, "OK: draft it"));
        let go_on = |bench: &mut Bench, to: &ContinueWith| {
            let setup = Some("sonnet".to_owned());
            bench.runner.update(&mut bench.cx, |runner, cx| runner.continue_with(to, None, setup, cx)).unwrap();
            bench.wait("the handoff's reply", |runner| !runner.transcript.busy);
            bench.read(|runner| runner.model_choice.clone())
        };
        assert_eq!(go_on(&mut bench, &to(AgentKind::Claude)).as_deref(), Some("sonnet"));
        let named = ContinueWith { model: Some("sonnet".into()), ..to(AgentKind::Claude) };
        assert_eq!(go_on(&mut bench, &named).as_deref(), Some("sonnet"));
    }

    #[test]
    fn a_thread_goes_on_the_other_way_and_with_another_model() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        bench.send("draft it");
        bench.wait("Claude's reply", |runner| answered(runner, "OK: draft it"));
        let claude_session = bench.session_id();
        let codex = ContinueWith { reason: Some(" Codex knows the build ".into()), ..to(AgentKind::Codex) };
        let mark = bench.continue_with(&codex, None).unwrap();
        assert_eq!(mark.label(), "Continued with Codex · Codex knows the build");
        let reply = "Carrying on after Claude Code. Already done, not redone: OK: draft it";
        bench.wait("Codex's reply", |runner| answered(runner, reply));
        let codex_session = bench.session_id();
        assert!(codex_session.is_some() && codex_session != claude_session);
        assert_eq!(bench.meta().agent, AgentKind::Codex);

        // The same agent with another of its models: a session of its own too.
        let astra =
            ContinueWith { model: Some("GPT-6.2-Astra".into()), effort: Some("high".into()), ..to(AgentKind::Codex) };
        let mark = bench.continue_with(&astra, None).unwrap();
        assert_eq!((mark.with.as_str(), mark.from.as_str()), ("Codex GPT-6.2-Astra", "Codex GPT-6.2-Sol"));
        bench.wait("the other model's reply", |runner| answered(runner, "Carrying on after Codex GPT-6.2-Sol."));
        assert!(bench.session_id().is_some() && bench.session_id() != codex_session);
        assert_eq!(bench.read(|runner| runner.transcript.model.clone()).as_deref(), Some("gpt-6.2-astra"));
        let meta = bench.meta();
        assert_eq!((meta.model.as_deref(), meta.effort.as_deref()), (Some("gpt-6.2-astra"), Some("high")));
        // What Claude said is still Claude's in what the next agent is told.
        let handoff = bench.handoff();
        assert!(handoff.contains("Claude Code: OK: draft it"), "{handoff}");
    }

    #[test]
    fn a_thread_whose_agent_goes_on_by_itself_is_running_and_saved_so() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        // Every save, as the state it saved.
        let saved = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _saves = bench.cx.update(|cx| {
            let saved = saved.clone();
            cx.subscribe(&bench.runner, move |runner, _: &SaveThread, cx| {
                saved.borrow_mut().push(runner.read(cx).state());
            })
        });
        bench.send("run the background job");
        // The job ends and the agent takes up its work with no message.
        bench.wait("the agent to go on by itself and finish", |runner| answered(runner, "step 30."));
        assert_eq!(bench.read(ThreadRunner::state), ThreadState::Idle);
        // Its first turn ended idle with the job running; the turn it took by itself was
        // saved as running as soon as it started, and idle again once it ended.
        let saved = saved.borrow();
        let first_ended = saved.iter().position(|state| *state == ThreadState::Idle).expect("an idle save");
        let after = &saved[first_ended..];
        let went_on = after.iter().position(|state| *state == ThreadState::Running);
        assert!(went_on.is_some(), "saved as running when it went on: {saved:?}");
        assert!(after[..went_on.unwrap_or(0)].iter().all(|state| *state == ThreadState::Idle), "{saved:?}");
        assert_eq!(saved.last(), Some(&ThreadState::Idle));
    }

    #[test]
    fn a_usage_pause_ends_when_the_agent_starts_a_turn() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        let saved = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _saves = bench.cx.update(|cx| {
            let saved = saved.clone();
            cx.subscribe(&bench.runner, move |runner, _: &SaveThread, cx| {
                let runner = runner.read(cx);
                saved.borrow_mut().push((runner.state(), runner.meta(cx).and_then(|meta| meta.paused).is_some()));
            })
        });
        bench.send("run the background job");
        // A usage limit pauses it with its job running, until a reset hours away.
        bench.runner.update(&mut bench.cx, ThreadRunner::test_pause);
        // The limit lifts early (a reset the user applied) and the agent goes on by
        // itself as its job ends: no longer paused, running, then idle.
        bench.wait("the agent to go on by itself and finish", |runner| answered(runner, "step 30."));
        assert_eq!(bench.read(ThreadRunner::state), ThreadState::Idle);
        assert!(bench.read(|runner| runner.pause().is_none()));
        assert!(bench.meta().paused.is_none());
        let saved = saved.borrow();
        let paused = saved.iter().position(|(state, _)| *state == ThreadState::Paused).expect("saved paused");
        let after = &saved[paused..];
        let went_on = after.iter().position(|(state, _)| *state == ThreadState::Running).expect("then running");
        assert!(!after[went_on].1, "saved without its pause as it went on: {saved:?}");
        assert_eq!(saved.last(), Some(&(ThreadState::Idle, false)));
    }

    #[test]
    fn a_thread_only_goes_on_between_turns_with_an_agent_and_model_that_are_there() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        // Nothing to carry on yet.
        assert!(bench.continue_with(&to(AgentKind::Codex), None).unwrap_err().contains("hasn't started"));
        bench.send("go slow");
        bench.wait("the turn", |runner| runner.transcript.busy && runner.transcript.session_id.is_some());
        assert!(bench.continue_with(&to(AgentKind::Codex), None).unwrap_err().contains("in a turn"));
        bench.runner.update(&mut bench.cx, ThreadRunner::stop);
        bench.wait("the turn to stop", |runner| !runner.transcript.busy);
        let session = bench.session_id();

        // A model the agent doesn't have, and an effort the model doesn't take.
        let sol = ModelOption {
            id: "gpt-6.2-sol".into(),
            model: None,
            name: "GPT-6.2-Sol".into(),
            efforts: vec!["low".into(), "high".into()],
        };
        bench.catalog.update(&mut bench.cx, |catalog, _| {
            catalog.models.insert(AgentKind::Codex, vec![sol]);
        });
        let unknown = ContinueWith { model: Some("gpt-1".into()), ..to(AgentKind::Codex) };
        assert!(bench.continue_with(&unknown, None).unwrap_err().contains("has no model gpt-1"));
        let effort =
            ContinueWith { model: Some("gpt-6.2-sol".into()), effort: Some("max".into()), ..to(AgentKind::Codex) };
        assert!(bench.continue_with(&effort, None).unwrap_err().contains("not max"));
        // Refused, the thread is as it was.
        assert_eq!(bench.session_id(), session);
        assert_eq!(bench.read(ThreadRunner::agent_kind), Some(AgentKind::Claude));
        assert!(!bench.lines().iter().any(|line| line.starts_with("Continued with")));
    }

    #[test]
    fn the_folder_reads_as_git_says() {
        use ar_repo::files::{Changes, FileChange, WorkspaceInfo};
        let mut info = WorkspaceInfo {
            folder: "/work/demo/.codex/worktrees/notes".into(),
            root: Some("/work/demo/.codex/worktrees/notes".into()),
            worktree_of: Some("/work/demo".into()),
            branch: Some("notes".into()),
            base_branch: Some("main".into()),
        };
        let clean = folder_state(&info, &Changes::default());
        assert_eq!(
            clean,
            "/work/demo/.codex/worktrees/notes, a git worktree of /work/demo, on the branch notes\n\n\
             git status: nothing uncommitted, as Agent Hub last read it."
        );
        let mut changes = Changes::default();
        changes.files.push(FileChange {
            path: "NOTES.md".into(),
            kind: ar_repo::changes::ChangeKind::Modified,
            additions: 12,
            deletions: 3,
        });
        let dirty = folder_state(&info, &changes);
        assert!(dirty.contains("(1 files not committed):\nM NOTES.md | +12 -3"), "{dirty}");
        info.root = None;
        assert!(folder_state(&info, &changes).ends_with("It isn't in a git repository."));
    }

    /// The thread's line for a stopped turn, if its last item is one.
    fn stop_line(runner: &ThreadRunner) -> Option<String> {
        match runner.transcript.items.last() {
            Some(Item::Notice { text }) if text.starts_with("Stopped") => Some(text.clone()),
            _ => None,
        }
    }

    fn hubie(reason: &str) -> PausedBy {
        PausedBy { name: "Hubie".into(), reason: Some(reason.into()) }
    }

    #[test]
    fn another_thread_stops_a_running_turn_as_the_users_stop_does() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        bench.send("go slow");
        bench.wait("the slow turn", |runner| {
            runner.transcript.busy && runner.transcript.items.iter().any(|item| matches!(item, Item::Agent { .. }))
        });
        let stopped =
            bench.runner.update(&mut bench.cx, |runner, cx| runner.stop_for("Hubie", Some("pausing all work"), cx));
        assert!(stopped);
        bench.wait("the turn to stop", |runner| !runner.transcript.busy);
        assert_eq!(bench.read(stop_line).as_deref(), Some("Stopped by Hubie: pausing all work"));
        assert_eq!(bench.read(ThreadRunner::state), ThreadState::Idle);
        // It never got to the end of its slow reply.
        let said = bench.read(|runner| {
            runner
                .transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::Agent { text, .. } if text.contains("step 39.")))
        });
        assert!(!said);
        // Nothing runs to stop now.
        assert!(!bench.runner.update(&mut bench.cx, |runner, cx| runner.stop_for("Hubie", None, cx)));

        // What waits is held, as after Stop, until a message from another thread lets it go.
        bench.runner.update(&mut bench.cx, |runner, cx| {
            runner.deliver("after the stop".into(), Origin::Thread, cx);
            assert!(runner.is_held() && !runner.transcript.busy);
            runner.release_stopped(cx);
        });
        bench.wait("the next turn", |runner| answered(runner, "OK: after the stop"));
        // The session went on: the stop ended a turn, not the conversation.
        assert!(bench.session_id().is_some());
    }

    #[test]
    fn a_paused_ticket_thread_waits_until_it_is_resumed() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        bench.send("go slow");
        bench.wait("the slow turn", |runner| runner.transcript.busy && runner.transcript.session_id.is_some());
        bench.runner.update(&mut bench.cx, |runner, cx| runner.pause_for(hubie("pausing all work"), None, cx));
        bench.wait("the turn to stop", |runner| !runner.transcript.busy);
        assert_eq!(bench.read(stop_line).as_deref(), Some("Stopped by Hubie: pausing all work"));
        assert_eq!(bench.read(ThreadRunner::state), ThreadState::Paused);
        let saved = bench.meta().paused.expect("saved paused");
        assert_eq!(
            (saved.label(), saved.interrupted, saved.until),
            ("Paused by Hubie: pausing all work".into(), true, None)
        );

        // Its task moving into development again, or a message, doesn't start it: they wait.
        let go_on = bench.runner.update(&mut bench.cx, |runner, cx| {
            runner.deliver("Task t1 is in development again.".into(), Origin::Task, cx);
            runner.deliver("Are you there?".into(), Origin::Thread, cx);
            runner.release_stopped(cx);
            runner.check_pause(cx);
            runner.go_on_if_free(cx)
        });
        assert!(matches!(go_on, GoOn::Held { ref label, until: None } if label == "Paused by Hubie: pausing all work"));
        assert!(go_on.answer(now()).unwrap().contains("task_resume"));
        // Time passes, and nothing goes to the agent.
        std::thread::sleep(Duration::from_millis(300));
        bench.cx.run_until_parked();
        assert!(bench.read(|runner| !runner.transcript.busy && runner.pause().is_some()));
        assert!(
            !bench.lines().iter().any(|line| line.contains("Are you there?") || line.contains("in development again"))
        );
        assert_eq!(bench.read(|runner| runner.delivery.pending().count()), 2);

        // Resumed, its agent carries on where it left off, then gets what waited.
        assert!(bench.runner.update(&mut bench.cx, ThreadRunner::resume_pause));
        bench.wait("the agent to carry on", |runner| answered(runner, "OK: Your work was paused"));
        bench.wait("what waited", |runner| answered(runner, "Are you there?"));
        assert!(bench.read(|runner| runner.pause().is_none()));
        assert!(bench.meta().paused.is_none());
        assert_eq!(
            bench.read(|runner| runner
                .transcript
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::User { text, origin, .. } => AppPrompt::of(text, *origin),
                    _ => None,
                })
                .collect::<Vec<_>>()),
            [AppPrompt::Resumed]
        );
        // Nothing to resume now.
        assert!(!bench.runner.update(&mut bench.cx, ThreadRunner::resume_pause));
    }

    #[test]
    fn a_pause_with_a_time_goes_on_once_it_comes_and_a_usage_limit_doesnt_replace_it() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        bench.send("write the notes");
        bench.wait("the reply", |runner| answered(runner, "OK: write the notes"));
        // Paused between turns: nothing was cut off.
        let until = now() + 3600;
        bench.runner.update(&mut bench.cx, |runner, cx| {
            runner.pause_for(hubie("waiting on the release"), Some(until), cx);
            // A usage limit coming meanwhile leaves it as it is.
            runner.pause_for_limit(Some(until + 60), false, cx);
            runner.deliver("Then add the changelog.".into(), Origin::Task, cx);
        });
        let pause = bench.read(|runner| runner.pause().cloned()).unwrap();
        assert_eq!((pause.until, pause.interrupted, pause.is_limit()), (Some(until), false, false));
        assert!(bench.read(|runner| runner.resume_timer.is_some()));
        // Its time comes (as the timer finds it).
        bench.runner.update(&mut bench.cx, |runner, cx| {
            runner.pause.as_mut().unwrap().until = Some(now());
            runner.check_pause(cx);
        });
        bench.wait("what waited", |runner| answered(runner, "OK: Then add the changelog."));
        assert!(bench.read(|runner| runner.pause().is_none()));
        // Not cut off, so not told to carry on.
        assert!(!bench.lines().iter().any(|line| line.contains("Your work was paused")));
    }

    /// Whether the agent ever got to the end of its slow reply.
    fn finished_slowly(runner: &ThreadRunner) -> bool {
        runner.transcript.items.iter().any(|item| matches!(item, Item::Agent { text, .. } if text.contains("step 39.")))
    }

    #[test]
    fn a_codex_ticket_paused_and_resumed_before_codex_stops_carries_on() {
        let mut bench = Bench::new(AgentKind::Codex, "");
        bench.send("go slow");
        bench.wait("the slow turn", |runner| {
            runner.transcript.busy && runner.transcript.items.iter().any(|item| matches!(item, Item::Agent { .. }))
        });
        // Paused and resumed at once, before Codex answers the interrupt.
        let resumed = bench.runner.update(&mut bench.cx, |runner, cx| {
            runner.pause_for(hubie("pausing all work"), None, cx);
            runner.deliver("Then add the changelog.".into(), Origin::Task, cx);
            runner.resume_pause(cx)
        });
        assert!(resumed);
        // The interrupted turn's end doesn't hold it again: the agent carries on, then gets what waited.
        bench.wait("the agent to carry on", |runner| answered(runner, "OK: Your work was paused"));
        bench.wait("what waited", |runner| answered(runner, "OK: Then add the changelog."));
        assert!(bench.read(|runner| runner.pause().is_none() && !runner.is_held()));
        assert!(!bench.read(finished_slowly));
        // The stop's line, then the agent told to carry on.
        let (stopped, carried_on) = bench.read(|runner| {
            let items = &runner.transcript.items;
            let at = |which: &dyn Fn(&Item) -> bool| items.iter().position(which);
            (
                at(&|item| matches!(item, Item::Notice { text } if text == "Stopped by Hubie: pausing all work")),
                at(&|item| matches!(item, Item::User { text, .. } if text.starts_with("Your work was paused"))),
            )
        });
        assert!(
            stopped.is_some_and(|stopped| carried_on.is_some_and(|carried| stopped < carried)),
            "{:#?}",
            bench.lines()
        );
        // Nothing left to resume.
        assert!(!bench.runner.update(&mut bench.cx, ThreadRunner::resume_pause));
    }

    #[test]
    fn a_stop_right_after_a_message_is_sent_stops_its_turn() {
        // Codex says a turn's id only once it has started; Claude Code takes the stop after the message.
        for agent in [AgentKind::Codex, AgentKind::Claude] {
            let mut bench = Bench::new(agent, "");
            let stopped = bench.runner.update(&mut bench.cx, |runner, cx| {
                assert!(runner.send_user("go slow".into(), Vec::new(), Vec::new(), cx));
                runner.stop_for("Hubie", Some("pausing all work"), cx)
            });
            assert!(stopped, "{agent:?}");
            bench.wait("the turn to stop", |runner| !runner.transcript.busy);
            assert_eq!(bench.read(stop_line).as_deref(), Some("Stopped by Hubie: pausing all work"), "{agent:?}");
            assert!(!bench.read(finished_slowly), "{agent:?} went on after the stop");
            // The session goes on with the next message.
            bench.send("after the stop");
            bench.wait("the next turn", |runner| answered(runner, "OK: after the stop"));
        }
    }

    #[test]
    fn a_thread_someone_paused_doesnt_go_on_with_another_agent() {
        let mut bench = Bench::new(AgentKind::Claude, "");
        bench.send("go slow");
        bench.wait("the slow turn", |runner| runner.transcript.busy && runner.transcript.session_id.is_some());
        bench.runner.update(&mut bench.cx, |runner, cx| runner.pause_for(hubie("pausing all work"), None, cx));
        bench.wait("the turn to stop", |runner| !runner.transcript.busy);
        let session = bench.session_id();
        // Refused, changing nothing: the hold stays until it's resumed.
        let err = bench.continue_with(&to(AgentKind::Codex), None).unwrap_err();
        assert!(err.contains("Paused by Hubie: pausing all work") && err.contains("task_resume"), "{err}");
        let pause = bench.read(|runner| runner.pause().cloned()).expect("still paused");
        assert!(!pause.is_limit() && pause.interrupted);
        assert_eq!(bench.meta().agent, AgentKind::Claude);
        assert_eq!(bench.session_id(), session);
        assert!(!bench.lines().iter().any(|line| line.starts_with("Continued with")));
        // Resumed, it goes on with its own agent.
        assert!(bench.runner.update(&mut bench.cx, ThreadRunner::resume_pause));
        bench.wait("the agent to carry on", |runner| answered(runner, "OK: Your work was paused"));
    }

    #[test]
    fn an_agent_that_cant_start_leaves_the_thread_waiting_as_it_was() {
        let mut bench = Bench::new(AgentKind::Codex, "");
        bench.send("write the notes");
        bench.wait("Codex's reply", |runner| answered(runner, "OK: write the notes"));
        let codex_session = bench.session_id();
        bench.send("hit the limit");
        bench.wait("the pause", |runner| runner.pause().is_some() && !runner.transcript.busy);
        let paused = bench.read(|runner| runner.pause().cloned()).unwrap();
        bench.runner.update(&mut bench.cx, |runner, cx| {
            runner.deliver("Then add the changelog.".into(), Origin::Task, cx);
        });
        // Claude Code's program is gone: it can't be started.
        let gone = bench.folder.join("no-such-claude");
        bench.runner.update(&mut bench.cx, |runner, _| {
            runner.agents.iter_mut().find(|agent| agent.kind == AgentKind::Claude).unwrap().path = gone;
        });
        let err = bench.continue_with(&to(AgentKind::Claude), None).unwrap_err();
        assert!(err.starts_with("Claude Code couldn't start, so the thread stays with Codex as it was: "), "{err}");
        // Still Codex's, waiting for its limit with what waited, to resume its own session.
        assert_eq!(bench.read(|runner| runner.pause().cloned()), Some(paused));
        assert!(bench.read(|runner| runner.resume_timer.is_some()));
        let meta = bench.meta();
        assert_eq!((meta.agent, meta.state), (AgentKind::Codex, ThreadState::Paused));
        assert!(meta.paused.is_some());
        assert_eq!(bench.session_id(), codex_session);
        let waiting: Vec<(Origin, String)> =
            bench.read(|runner| runner.delivery.pending().map(|queued| (queued.origin, queued.text.clone())).collect());
        assert_eq!(waiting, [(Origin::Task, "Then add the changelog.".to_owned())]);
        assert!(bench.read(ThreadRunner::is_held));
        // No line says it changed hands; the error says why it didn't.
        let lines = bench.lines();
        assert!(!lines.iter().any(|line| line.starts_with("Continued with")), "{lines:#?}");
        assert!(lines.last().is_some_and(|line| line.starts_with("Error: ")), "{lines:#?}");
    }
}
