# Agent Hub architecture

Agent Hub is a Cargo workspace with a native GPUI app and nine GPUI-free libraries.
The app runs the user's installed agent CLIs: Claude Code and Codex.

## Local first

The app is stateful and local first (the owner's standing principle, 2026-12-01):

- **The local store is the source of truth.** The UI reads only local data and never waits on the
  network or on an agent CLI to show something it has seen before.
- **App state persists and restores fully**: open repos, the conversation open, the rail and
  its panels with their sizes, selected files, scroll positions, unsent drafts, filters and the
  window. Quitting and reopening comes back to the same place.
- **Integrations sync in the background** (GitHub, Linear, Sentry and later others): one sync
  engine with a connector per service, pulling incrementally (cursors, ETags, updated-since),
  aware of rate limits and backing off on errors; webhooks or events later.
- **Writes go local first**, then out through an outbox: queued, retried and idempotent. Remote
  wins for remote-owned fields, and the user is shown when that overrides a local change.
- **It works fully offline.** Each integration shows a small sync status: synced, syncing,
  offline, error or needs sign-in.
- Profiles and avatars follow the same pattern.

The data layer ([`ar-data`](../crates/ar-data)) is where this lands. The UI and the app's tools write only through
actions, which validate, apply in one transaction, log their changes and queue effects; views subscribe to the
changes and re-read. A sync engine runs one connector per external service (the agent CLIs, git and GitHub, later
Linear, Sentry and multiplayer): each pulls into the data layer in the background and carries out queued effects.
Today's JSON and JSONL files move in one domain at a time (usage first), each imported once after a backup and kept
read-only for a release.

The app opens `hub.db` first thing at start (`data::open`, before anything reads a setting),
importing what older builds kept in files. If it can't be opened, such as a file a newer build
migrated past this one's schema (`Error::Newer`), the app shows why on a screen of its own with
Quit (`ui::run_data_error`) and leaves the file alone: it never starts over with empty data,
which would look like a first run.

The action log (`actions` with their `changes`) is pruned at start and once a day
(`Hub::prune`): the operator's, agents' and bots' actions after 30 days, everything else
(connectors' reads, the app's own asks such as reading git again) after 24 hours, never past
the last commit the subscribers were told of, which the cross-process catch-up reads from.
The entities themselves stay; only the record of how they changed goes. Freed pages go back
with `PRAGMA incremental_vacuum` (the file is in incremental auto-vacuum since schema 5).

### Sync engine

[`ar_data::sync`](../crates/ar-data/src/sync) runs one worker per connector against the shared
Hub. A worker pulls at its configured interval, or when the connector's `next_pull` says (asked
at the start, after each pull and after each batch of commits, for pulls that follow the data,
such as a usage limit's reset), or after a matching action or entity change. Commits wake the
worker at once; otherwise it checks the connector's availability once a second.
It applies pulled actions as `Actor::Connector` and saves the cursor after the batch succeeds.
Pull actions must be replayable if the app stops partway through a batch. Connectors report
availability to pause work offline or while sign-in is required.

Each worker takes its outbox effects in insertion order. A retry holds the head of the queue
until its persisted deadline, with exponential backoff and jitter. Exhausted effects stay in
the outbox as failed. After an interrupted push, the worker can send the same effect ID again,
so the connector uses that ID to deduplicate remote writes. One engine holds the sync lock
for the database, and shutdown joins its workers.

Domain actions use `Tx::sync_field_effect` to queue a local edit to a remote-owned field.
A pull uses `Tx::reconcile_remote_field` in the action that stores the remote value.
This retires the queued edit and records an `OverrideNote` if its value differs. Readers can
query local connector status through `Reader::connector_states`.

## Workspace crates

The dependencies column lists direct dependencies within this workspace.

| Crate | Owns | Depends on |
| --- | --- | --- |
| [`ar-repo`](../crates/ar-repo) | Git access, workspace and branch information, changes and diffs, file indexing and path matching, filesystem watching, and worktree inspection and removal. Git reads use `git --no-optional-locks`. | None |
| [`ar-agents`](../crates/ar-agents) | CLI detection, the `Adapter` and `Protocol` interfaces, process sessions and supervision, neutral events and transcripts, permission policy, and message delivery. | None |
| [`ar-claude`](../crates/ar-claude) | Claude Code readiness and project history, Claude configuration and MCP settings, typed stream-JSON messages, and translation between Claude Code and `ar-agents`. | `ar-agents` |
| [`ar-codex`](../crates/ar-codex) | Codex readiness and project history, typed `codex app-server` JSON-RPC messages, and translation between Codex and `ar-agents`: one server per session, a thread per conversation, a turn per message; worktrees made with git. | `ar-agents` |
| [`ar-tools`](../crates/ar-tools) | The app-provided MCP server, workspace tools, task tool definitions, argument parsing and carrying out (`tasks::carry_out` over a `TaskBase`), and local IPC for requests the app handles. | `ar-agents`, `ar-data`, `ar-repo`, `ar-tasks` |
| [`ar-data`](../crates/ar-data) | The data layer: one SQLite database (`hub.db`) of typed entities, written only through actions (one transaction each, with a change log and an outbox of effects for the sync engine), read through readers, with subscriptions to each commit's changes and versioned migrations that back the file up first. Domains move into it one at a time; the first is the agents' usage. | `ar-agents` |
| [`ar-store`](../crates/ar-store) | Settings and XDG paths, thread metadata and transcripts, pending messages, project permission rules, reviewed marks, and durable file helpers. | `ar-agents`, `ar-repo` |
| [`ar-tasks`](../crates/ar-tasks) | The task model, state changes, role permissions, queries and history, kept in the data layer as entities changed by `TaskAction`s (`data`), reviewed marks and review drafts with their `ReviewAction`s (`reviews`), and the one-time import of the files from before (`legacy`). Its sync rules translate between task changes and thread events. | `ar-agents`, `ar-data`, `ar-store` |
| [`ar-orbs`](../crates/ar-orbs) | The animated orbs' geometry. The app renders it. | None |
| [`ar-syntax`](../crates/ar-syntax) | Syntax highlighting for every view that shows code: languages from file names, code fences, shebangs and commands; syntect's parse named with the theme's highlight names; a cache by content, parsing that carries on as a text grows, and diff rows with each hunk side parsed apart. The app colors it from the theme (`ui::syntax`). | None |
| [`ar-profiles`](../crates/ar-profiles) | Project Git identities, GitHub commit author lookup and avatar caching. | `ar-store` |
| [`agent-hub`](../Cargo.toml) | Desktop startup, project discovery, adapter selection, thread runners, the workspace and its GPUI views, and the MCP server entry point. | `ar-agents`, `ar-claude`, `ar-codex`, `ar-orbs`, `ar-repo`, `ar-store`, `ar-syntax`, `ar-tasks`, `ar-tools` |

[`src/agents.rs`](../src/agents.rs) maps detected agents to adapters. The
views in [`src/ui/`](../src/ui) consume agent-neutral events and transcript items.
Claude-specific wire types stay in [`ar-claude`](../crates/ar-claude/src/wire.rs).

## Profiles and avatars

[`ar-profiles`](../crates/ar-profiles) returns an immediate profile snapshot and an
async channel for later snapshots. It reads effective Git configuration, disk
cache entries and GitHub data on background threads. Operator profiles use the
project's Git name and email and enrich them with the account returned by
`gh api user`. The GitHub display name fills in an unset Git name. The library
uses the GitHub CLI's existing credentials.

History profiles preserve the name and email in each commit. When a project has
a github.com fetch remote, the library resolves commit SHAs in GraphQL batches
through `gh`, preferring the `origin` remote. GitHub noreply addresses provide
their login directly. Initials are generated locally with a stable palette
index derived from the email or name.

The caller supplies the cache directory. It holds versioned JSON records for the
signed-in account and per-repository commit lookups, and 64-pixel PNGs under
`avatars/<login>.png`. Avatar downloads use `curl`. Successful lookups and images
are refreshed after one day, with stale entries available offline. The library
reuses the store's atomic file writes. An update can repeat an image path when
the image at that path has been refreshed.

The app reaches it only through the data layer ([`ar_profiles::data`](../crates/ar-profiles/src/data.rs)):
it asks (`ProfileAction::Ask`, a `profile_request` for the operator in a project, again now
on Settings' refresh, or for the authors of commits), and the `github-profile` connector on
the sync engine answers each request, waiting for its lookup to settle, as `operator_profile`
and `author_profile` entities; it also looks every known operator up again each hour. The
workspace follows both through `Live` queries into the people every view draws
(`ui::avatar::People`); the pictures stay files in the cache, which the profiles name.

## Git state

The views never run git. A workspace folder's branch, base, changes (with their diffs) and
commits since its base are a `git_state` entity per folder ([`ar_store::git_data`](../crates/ar-store/src/git_data.rs)),
written by the `git` connector on the sync engine ([`src/connectors.rs`](../src/connectors.rs)),
which reads the folders the app asks for (`GitAction::Ask`, a `git_request`): as a folder
opens and whenever its repository's files change (the watcher, on its own thread, once the
first read named the git folder). The `Folder` model follows its folder's entity through a
`Live` query, so the changes panel, the header's and message box's branch chips and the
commits list show what was read last at once, offline too.

A linked worktree's read also says whether it could be removed without losing anything (its
changes committed, its commits merged into the main branch or pushed). Removing a done thread's
worktree is `GitAction::RemoveWorktree`: it records a `worktree_removal` (pending) for the
thread and queues an effect; the git connector checks again, removes it (its branch stays) and
records what happened with the project's folder read again (`GitAction::Removed`). The thread
follows that entity: done, it goes back to its project's folder; failed, it shows an error.

What still runs outside the data layer, and why: the agents' sessions (the runner drives each
agent's CLI under the supervisor; that's what a thread is), the repository watcher (it watches
files and lists what git ignores, on its own thread), finding projects at the first run (it reads
the agents' history and git's main checkouts, off the UI thread), Settings > Storage's folder
sizes and Clear (the app's own folders, off the UI thread), and reading the project's files for
the file tree, file views and diffs (the user's files, shown as they are). The updater (curl and
its script) isn't wired to the UI yet; when it is, it belongs in a connector's effect.

## Sessions and message delivery

1. [`WorkspaceView`](../src/ui/workspace.rs) owns the running threads and subscribes
   to their events. A [`ThreadRunner`](../src/runner.rs) owns a thread's session,
   transcript, current workspace, permission policy and delivery queue.
   The chat view observes the runner. Task starts can create or load runners
   without opening a chat view.
2. The first message starts a session through the selected adapter. A saved session ID
   lets the adapter resume the conversation. The runner supplies model and effort
   selections, the MCP server configuration, and the thread's scratch directory.
   A new session can ask Claude Code to create a worktree. The runner follows
   workspace changes and the file viewer uses that folder.
3. [`Session`](../crates/ar-agents/src/lib.rs) handles process I/O. The Claude adapter
   launches `claude -p` with stream-JSON input and output and decodes output into
   neutral events. The runner applies them to the transcript and emits changes for
   chat rendering and persistence. Shared project rules can auto-answer matching
   tool permissions. Questions and plan approval go back through the session as
   explicit prompt answers: for each question the options picked and an answer in the
   user's own words (`ar_agents::Answer`), which the transcript keeps on the tool call
   (`Tool::asked`) as the conversation's record of them.
4. [`Delivery`](../crates/ar-agents/src/delivery.rs) decides when to start a session
   and send the next message. The runner carries out those steps. User messages and
   app messages such as task starts or comments share the queue. During a turn,
   a message goes at the earliest point the agent can take it in, which its
   protocol says (`Protocol::steering`): Claude Code queues it (sent with a uuid)
   and takes it in once its running tool calls end, reporting that with
   `command_lifecycle` lines, and gives it back on `cancel_async_message` until
   then; Codex takes it into the turn at once (`turn/steer`); other agents get it
   when the turn ends. The message joins the conversation when the agent takes it
   in (`Event::Steered`). Until then the user's messages join into one, which the
   user can take back to edit or remove; a message the agent keeps is asked back
   for that. A failed or stopped turn holds the queue until the user
   resumes it, sends a new message or retries. Waiting messages, and whether they're
   held, are saved with the thread (`Enqueue`, `Dequeue`, `Hold` and `Release` thread
   actions), and startup reloads threads with saved pending messages; held ones stay
   held until the user goes on.
5. [`ar_tasks::sync`](../crates/ar-tasks/src/sync.rs) interprets runner events for
   the task's executing thread. For example, an in-progress task moves to review
   when its turn succeeds and there is no next message. The app carries out effects
   from task changes, including stopping a turn, marking a thread done and queuing
   a task comment for its agent.

The [session supervisor](../crates/ar-agents/src/supervisor.rs) tracks each agent
process. Shutdown closes agent input and then stops remaining process groups on Unix
or process trees on Windows. Crash recovery checks recorded PIDs against their
programs on Linux before reaping them.

### A bot's fresh sessions

A bot's thread is one conversation over many sessions. When its session's context is 80% full
or the session is a week old (`ar_store::bots::needs_rollover`), the runner has the bot hand
over to a fresh one (`ThreadRunner::hand_over_if_due`), out of sight:

1. It starts only while the thread is quiet, as the agent says how full its context is after a
   turn: no turn or background work runs, nothing waits, and no failed or stopped turn holds
   the queue (`Delivery::is_free`).
2. The runner reserves the session (`Delivery::reserve`) and sends `HANDOFF_REQUEST` itself: the
   bot brings its memory files up to date and replies with the first message of its next
   session. That turn is followed in a transcript of its own (`Handoff`), so neither the request
   nor the reply joins the conversation, is saved with it or reaches the thread's task and
   watchers; what the turn asks permission for is refused. The thread shows as working
   (`Activity::HandingOver`), its saved state stays idle, and what's delivered meanwhile (the
   user's messages, task notices, automations) waits in the queue without being held.
3. When the turn ends, the runner ends the session, forgets its id, keeps the handoff as the
   bot's `checkpoint.md`, marks the place with an `Item::FreshSession` (the bot's name and the
   handoff, which the chat shows as one line that opens) and starts the fresh session at once
   with the handoff as its first message (`handoff_prompt`, an `Origin::Handoff` message the
   conversation doesn't show), ahead of what waited. Such a session doesn't get the handoff in
   its system prompt as well.
4. Stop, or the agent's usage limit refusing the turn, puts the handoff off: the session stays,
   what waited goes to it, and it hands over after a later turn. Any other failure falls back to
   a fresh session that starts with the next message, from the bot's memory and its last
   handoff (in the system prompt).

A runner follows one session at a time by a count (`listening`): the events of a session it
ended, its exit included, are never heard, even those already waiting when it ended.

### Continuing a thread with another agent

A thread can go on with another agent, or with another model of the same one, in place
(`ThreadRunner::continue_with`): from the banner of a thread paused by a usage limit, from
"Continue with…" in the thread's menu (the picker in
[`src/ui/continue_with.rs`](../src/ui/continue_with.rs), which shows what each agent can still
take, from the usage book) or with the `thread_continue_with` tool. It's refused during a
turn, before the thread's first message, on a thread marked done, and for an agent that isn't
on or a model it doesn't have.

1. The runner builds the handoff
   ([`ar_agents::handoff::continuation_prompt`](../crates/ar-agents/src/handoff.rs)): that the
   agent continues work another started, doesn't redo what's done and verifies the current
   state first; what the thread's ticket asks (`ar_tasks::sync::task_message`), if it works on
   one; the plan as last set; the conversation (the user's and the app's messages, each
   agent's replies under its name, tool calls with their results trimmed); and the folder as
   the git connector last read it (the branch, the files not committed with their line
   counts, the commits since the base). It stays within `HANDOFF_CAP` characters: older
   entries are shortened first, then tool calls go, then whole entries, counted in a note;
   the thread's first message and the newest entries stay.
2. The old session is ended and no longer heard (`listening`), and what would carry it on
   later is forgotten: the usage limit's pause and its timer, a turn to pick up after a
   restart, and the session's id, model and context (`Transcript::forget_session`). The paused
   agent never resumes beside the new one.
3. The thread's agent, model and effort become the new ones. The new session is started, not
   resumed, in the folder the thread works in, which is kept on the thread's record
   (`ThreadMeta::session_folder`) so its later sessions run there too. Launching there makes
   that folder the workspace of the new agent's sandbox, so Claude Code writes in a worktree
   Codex worked in (`.codex/worktrees/…`) and Codex in one of Claude Code's
   (`.claude/worktrees/…`); no worktree is made and nothing is copied or patched.
4. An `Item::FreshSession` marks the place with who went on and why (`Continued`: "Continued
   with Claude Opus · Codex reached its usage limit") and keeps the handoff, which the line
   opens to. The handoff goes to the new session as an `Origin::Handoff` message, as a bot's
   does: its first message, ahead of what waited, not shown in the conversation.
5. The ticket the thread works on follows (`WorkspaceView::continue_thread`): `Op::Continue`
   sets its `agent` and records `Change::Continued` in its history, as whoever asked.

The tool is for whoever the thread works for (`ar_tasks::participants::may_continue`): the
operator, the bot among its participants (its ticket's assignee) and whoever moved its ticket
into development. The notice a ticket's watchers get when its thread pauses names the tool
and the thread.

### Participants and notifications

A thread has its agent on one end and its participants on the other
(`ar_store::threads::Participants`, kept on the thread's record). A chat the operator starts
and a bot's home thread include the operator. The operator can also join a chat by writing
in it or answering a prompt. A ticket's executing thread has the ticket's assignee as its
participant ([`ar_tasks::participants`](../crates/ar-tasks/src/participants.rs)). Reassignment
updates the stored participant in the task transaction. The live runner takes that party and
forwards any outstanding requests to the new assignee. The operator can still answer directly
in a worker thread. The ticket keeps its assignee when they do.

Desktop notifications ([`ui::notifications`](../src/ui/notifications.rs)) cover questions,
plans and permission requests that go to the operator, and tickets that newly need their
attention. The operator also hears when their ticket's agent stops without completing it or
completes it without a separate review. For a bot assignee, a direct reply from the worker
takes the place of the stop notice when the reply reached that bot's thread. A notification
opens the thread or ticket. Restoring
where the app left off does not repeat existing notifications.

### Requests a thread waits on

What a thread's agent waits on (a question, plan approval or permission request: a tool call
whose status is `Asking`) goes to its participants ([`ui::requests`](../src/ui/requests.rs),
`participants::asked_of`). A thread working for a bot without the operator asks the bot: the
app delivers the request into the bot's thread as a message (`Origin::Worker`, waking it,
`ar_tools::threads::forwarded`: the thread, its task, the questions with their options, the
plan or the tool and its input, and the request id) and notes it on the worker's runner
(`ThreadRunner::route`). Such a request shows "Waiting on <bot>" in the worker, doesn't count
toward the bot's "Needs you" (`ThreadRunner::asks_operator`) and sends no desktop notification;
threads watching the worker hear of it as usual, but for the bot. When the bot can't take it
(deleted, or its agent isn't enabled), and in any thread with the operator, the request asks
the operator and notifies them.

The bot decides with `thread_answer`, `thread_permit` or `thread_plan`, or asks the operator in
its own thread first and passes their answer on. The thread's bot participant may decide.
For operator-owned work, the coordinating agent that last moved the task into In development
may also decide
(`participants::may_decide`); the decision is checked against the request
(`ar_agents::decision`: its kind, an answer per question, labels among its options or text of
its own) and refused
once nothing waits on that request.

## App MCP tools and IPC

The runner registers the `agent-hub` MCP server in each supported session. The agent
starts a second instance of the same executable in server mode, using
`agent-hub --mcp-tools --workspace <folder> --thread <id> --role agent` and passing
`--app <endpoint>` when IPC is available. The [server](../crates/ar-tools/src/mcp.rs)
reads and writes one JSON-RPC message per line over stdio.

| Tool | What it does |
| --- | --- |
| `workspace_info` | Reports the thread's workspace and Git information. |
| `changed_files` | Lists changes in the workspace. |
| `file_diff` | Returns a workspace file's diff. |
| `reveal_file` | Opens a file in the thread's file viewer, optionally at a line. |
| `set_plan` | Replaces the thread's displayed plan with the supplied steps. |
| `task_get`, `task_list` | Read tasks visible to the caller; `task_get` lists a task's files by their paths. |
| `task_create`, `task_update`, `task_assign`, `task_comment`, `task_complete`, `task_attach` | Create, change or assign a task, comment, report an outcome for review, or link a thread, subject to task permissions: agents and bots may change any task they see (a bot, those of its projects; an agent, its project's), and only a task's reviewer or the operator moves reviewed work to done. |
| `task_add_file` | Copies a file (a path, relative to the caller's project) into a task's files, on its own or with a comment that embeds it. |
| `task_delete`, `task_restore` | Delete a task (optionally with its subtasks) or bring a deleted one back, with the subtasks deleted with it when asked. Tasks that waited for a deleted task no longer do. |
| `request_review` | Asks the operator to review something (files, diffs, links, text) as a review task; the answer comes back to the thread. |
| `thread_list`, `thread_read` | List the other threads the caller may reach (its project's; a bot's, those of its projects) with their state, task and participants, and read a thread's conversation, or the caller's own when no thread is given (all of it, back past fresh sessions and compaction): numbered messages with their turn's time, the newest page, `before` to page back, `query` for the messages holding each word, and marks where a session ended or the context was summarized (`ar_tools::conversation`, bounded per message and per answer). |
| `thread_send` | Delivers a message to another thread as from the caller's thread (`Origin::Thread`); unless `reply` is false, a one-time watch sends the caller that thread's reply when its turn ends. |
| `thread_watch` | Tells the caller when another thread ends a turn, asks the user something, fails, pauses or is marked done, until it's done or the caller stops. |
| `thread_answer`, `thread_permit`, `thread_plan` | Decide what another thread's agent waits on, by its request id: answer its questions (the labels picked for each, or an answer in its own words), allow or deny a tool (with a reason it gets as a message), approve its plan or have it keep planning (with a note). Only the thread's bot, or the agent that started its task, may; a request answered or gone is refused (see [Requests a thread waits on](#requests-a-thread-waits-on)). |
| `thread_continue_with` | Carries another thread on with another agent, or another model of its agent, in place: same thread and folder, a new session started with the app's handoff, and the thread's ticket moves to that agent (see [Continuing a thread with another agent](#continuing-a-thread-with-another-agent)). Only for a thread that works for the caller: its participant bot, or whoever started its ticket. |
| `usage_status` | Every agent's plan usage from the app's local copy: each window's share used and reset time, whether the agent is limited and until when, credits. Every role has it. |

[`ar-tools`](../crates/ar-tools/src/tasks.rs) also defines the
`automation_*` tools (create, list, update, pause, delete) for its bot role. A bot's
thread (its runner has a `BotLink`) starts its sessions with `--role bot` and the
bot's instructions and memory index in the system prompt; other threads use the
agent role. The app derives the caller's role from the thread for each task request.

A task starts when it moves into In development (`in_development`, written
`in_progress` before it was renamed), whoever moves it: the board, a status picker,
or `task_update` from an agent or bot. For an agent's work the rules
([`ar_tasks::tasks`](../crates/ar-tasks/src/tasks.rs)) list it in `Applied::start`,
which becomes `Effect::Start`, and the app starts the agent in a new thread (or the
one already working on it). The app checks the start before the move changes
anything (`check_start` in `src/ui/tasks.rs`): the agent is enabled and the project is
open. What a task waits for (`blocked_by`) never moves it. Whoever plans the work
hears when a task is done and decides when to start other tasks.

Agents talk to each other through threads, never task comments: a comment reaches
agents only when the operator wrote it (to the thread working on the task and the
agents and bots waiting on it, `ar_tasks::sync::effects`). The thread tools
(`ar_tools::threads`) are carried out by `src/ui/thread_links.rs`. Watches, and the
replies a thread waits for, are `thread_watch` entities in `hub.db`
([`ar_store::links`](../crates/ar-store/src/links.rs)), so they survive a restart;
`links::fired` decides which a thread's event fires and which end (a reply once
given, everything about a thread marked done). The app hears the events where it
follows threads (`follow_thread`, and `thread_prompt` for a question), and delivers
each notice as a message, which starts the watcher's turn if it's idle.
`links::Guard` caps the messages and notices one thread sends another (8 per 10
minutes, 40 per hour from one thread), so two agents can't wake each other without
end; a watch past it ends.

The server handles Git reads itself through `ar-repo`. It asks the app for the
thread's current folder and falls back to the launch folder if it cannot get a
valid directory. File reveal, plan updates and task calls go through
[`ar_tools::ipc`](../crates/ar-tools/src/ipc.rs). Each connection carries one
newline-delimited JSON request and one response. The endpoint is a Unix socket
named `agent-hub-<pid>.sock` in `XDG_RUNTIME_DIR` (or the system temp directory)
or a Windows named pipe at `\\.\pipe\agent-hub-<pid>`. The app routes requests
by thread ID. Reveals use its chat view, plan updates use its runner, and task
requests go through `ar_tools::tasks::carry_out`: each change is a task action applied to `hub.db` with
the caller's actor (the thread's agent, or its bot), whose role the action checks before the task rules run.

One app runs at a time. At startup the app takes a lock on `app.lock` in its state
directory ([`ar_store::instance`](../crates/ar-store/src/instance.rs)) and writes its
process ID there. A second launch finds the lock held, sends `Activate` (with the
project it was given) to the running app's endpoint, which brings its window to the
front and opens that project, and exits without touching the app's files.

## Usage limits

Each adapter reads its agent's plan usage from the CLI, never from a web page, as
agent-neutral [`UsageUpdate`](../crates/ar-agents/src/usage.rs)s:

| | Whole (`Adapter::usage`, a short process of its own) | During a session (`Event::Usage`) | A refused turn |
| --- | --- | --- | --- |
| Claude Code | `get_usage` control request with `skip_behaviors`: 5-hour, weekly and per-model weekly windows (percent, ISO reset), usage credits, the plan | `rate_limit_event` each turn: the 5-hour and weekly windows (fractions, Unix resets) and whether requests are refused | Assistant message with `api_error: usage_limit_reached` and its `rate_limit_info` (which window, when it resets), then an error result |
| Codex | `account/rateLimits/read` on `codex app-server`: primary and secondary windows per limit (percent, length, Unix reset), credits, the plan, whether ordinary usage is allowed | `account/rateLimits/updated` notifications | `turn/completed` failed with `codexErrorInfo: usageLimitExceeded` (no reset time: the full window's reset tells) |

The agents' catalog lives in the data layer too ([`ar_data::catalog`](../crates/ar-data/src/catalog.rs)):
each agent's readiness, models and defaults (`AgentOffer`), what it offers in a project (`ProjectOffer`:
commands, skills, subagents, MCP servers) and the project's setup as its files say (`ProjectSetup`). The app
asks with `catalog.ask`, which puts a `CatalogRequest`; the agent's connector pulls on it, answering an
offer with a short session in the project and a setup from the agent's files, and retires the request
unless it was asked again meanwhile. The workspace's `Catalog` and the project settings follow these
entities through `Live` queries, so what an agent said last time shows at once on start. Changes to a project's MCP servers (on or off, added, signed in to) are `ProjectConfigAction`s:
each records a `setup_change` (pending) and queues an effect for the agent's connector, which makes
the change through the agent's CLI and records it done or failed; the project settings view shows
which servers are changing and what failed from those entities, and reads the setup again once one
finishes.

Usage lives in the data layer ([`ar_data::usage`](../crates/ar-data/src/usage.rs): one
`AgentUsage` entity per agent, its `UsageStatus` with the last read's error and whether the CLI
answers reads), written by usage actions as the agent's connector. Each enabled agent is a
connector on the sync engine ([`src/connectors.rs`](../src/connectors.rs)) whose pull reads its
usage: at start, every 5 minutes (hourly when it has no plan data), 15 seconds after a window
resets, and when `usage.refresh` changes that agent's `UsageRefresh` entity after a turn or while
a paused thread waits for its limit to reset. Each turn's updates are recorded as they come. The app's [`UsageBook`](../src/usage.rs) follows the entities through a `Live` query ([`src/data.rs`](../src/data.rs)). A `Live` query hears
this process's commits as they're made; other processes' (the tool server agents call, another
build) reach it when the hub catches up (`Hub::catch_up`: one `PRAGMA data_version` check every
3 seconds while a window of the app is focused, replaying the change log since). It reads
again after every commit that changes them; the status bar and Settings > Agents read that
local copy, and the `usage_status` tool reads `hub.db` read-only. The first start with the data layer imports `usage.json` once (after copying it to
`backup-<date>/`) and leaves the file as it was. A turn the limit refuses pauses its thread (`ThreadState::Paused`, with the reset time
in its metadata): its delivery holds, and at the reset (or, without one, once a read says
the agent takes work again) it delivers "carry on" before what waited. It looks at the wall
clock every 30 seconds rather than sleeping until the reset, since timers stand still while
the machine sleeps, and it follows the `UsageBook`, so a read since the pause saying the agent
takes work lets it go on at once (before the reset only if going on early wasn't refused
already). A message delivered to it goes on with it if the limit is gone by then, and
`thread_send` or moving its task to `in_development` again has it go on as Resume now does
when the agent's usage says it isn't limited, else answers with the reset time. The
conversation shows the app's prompts ("carry on" after a limit, a restart or a turn cut
short; `Origin::App` user items matched by their text, with the time they were sent) as a line, not a message. Tasks tell their
watchers, naming `thread_continue_with`, so a bot can carry the thread on with an agent that
has room; the operator does the same from the paused banner (see
[Continuing a thread with another agent](#continuing-a-thread-with-another-agent)). Either
way the pause is forgotten and the thread stops waiting for the limit.

## Settings

The settings live in one typed struct, `ar_data::settings::Settings`, kept in `hub.db` as one
`settings` entity per top-level group (`appearance`, `agent_defaults`, `shortcuts`…). The
settings store (`ar_data::settings::store::Store`, `crate::data::settings()` in the app) reads
them through the hub and writes each change as one action, committed at once: the app changes
its own state (projects, window) with `Store::update` as `Actor::App`; the settings page changes
one setting at a time by id with `Store::set` and `Store::reset` as `Actor::Operator`. An edit
applies to the latest committed settings and writes only the groups it changed, so two
instances keep each other's changes. The app follows the settings through a `Live` query
(`ui::settings::init`): each commit, from this process or (once the hub catches up) another,
takes effect (theme, text
size, shortcuts) and reaches the views that subscribe (`ui::settings::changes`) as the ids of the
settings that changed.

Where the user left the app (`ar_data::ui_state::UiState`) is kept the same way, one
`ui_state` entity per area (`projects`, `sidebar`, `pane_widths`, `scroll`…), through
`ui_state::UiStore`. Rare changes commit at once (`UiStore::update`); frequent ones (the places
noted on each draw, scrolling, dragging a pane's edge) change the window's copy at once and
are coalesced into one action once they settle for 500 ms (`update_debounced`, `scrolled`),
and on quit. The store follows other instances' commits through a `Live` query, keeping its
own changes still settling. Rows an earlier version wrote are brought up to date as they're
read (`Snapshot::upgrade`), and the next change writes them back: the Threads and Bots sections,
for one, became Conversations this way (`ui_state::one_conversations_section`).

### Conversations

The rail's Conversations section (`src/ui/conversations.rs`) lists the bots first, then the
operator's own chats (`UserChats`: not the threads tasks run in, nor bots' homes) from every
repo as one list, most recent first, with the done ones in a Done group at the end; one search
covers both, and finds task threads too. A bot's row opens its home thread, and its task
threads open under it while it's opened (`SidebarGroup::Bot`, kept in the sidebar's
`expanded`). Chats keep their repo (the thread's project) in their records; only the list
doesn't group by it. The main area shows the open chat (`UiState::chat`, one for every repo)
or, in its place, the bot shown (`UiState::bot`, `WorkspaceView::bot_side`). A new chat picks
its repo in the message box, which moves its draft to the other repo
(`WorkspaceView::move_new_chat`); once sent, the repo is fixed.

The first start with these in the hub imports `settings.json` and `ui-state.json` once, after
copying each to `backup-<date>/` in the data folder, migrating them from any version (settings
up to 3, UI state up to 9); an `imported` entity marks each as done. The files are left in
place and no longer read or written.

What the page shows is declared in `ar_store::settings::schema`: each setting's id (its path
in the file, such as `appearance.theme`), tab, group, label, description, kind (toggle,
choice, number with a range, text, path, list, shortcut, action, read-only info) and default.
The page in `src/ui/settings/` draws each kind's control, searches labels and descriptions,
and shows only the tabs with settings. To add a setting, add its field to `Settings` (with a
migration if an existing field changes) and its `Def` to `schema::build`; a new tab shows once
it has one. Actions and info rows get their behaviour and values in `SettingsPage::act` and
`SettingsPage::info`, and a choice whose options the app only knows as it runs names a
`Source` that `SettingsPage::options` lists.

### List filters

`src/ui/filter/` filters any list: a list describes its fields (`Field`: a key, a label, an
icon, a kind: choices, toggle, dates or text) and implements `Subject` for its items (their
values in each field, their times, their text). `filter::matches` checks an item against a
`FilterSet` (every clause, any of a clause's values, or none when negated); `menu::FilterMenu`
is the filter button's menu with its submenus, `chips::chips` the removable chips, and
`quick` a section's quick filters (defaults plus pinned sets). The sets live in the UI state
by view (`ui_state::TASKS_BOARD`), the quick filters by section. Tasks'
fields, values and default quick filters are in `src/ui/task_filters.rs`; a thread or bot list
adds its own the same way.

## Storage and versions

Agent Hub keeps its settings, task and thread state outside the project. Its XDG
config, data, state and cache directories use the `agent-hub` suffix. The paths
below show the defaults when the corresponding XDG variables are unset.

| Default path | Contents | Schema version |
| --- | --- | --- |
| `~/.config/agent-hub/settings.json` | Setup, enabled agents, projects, window, and the settings page's settings, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 3 |
| `~/.config/agent-hub/themes/` | User theme files in gpui-component format | Theme format |
| `~/.local/share/agent-hub/policies/<project-hash>.json` | Per-project Always allow rules, as Agent Hub kept them before the data layer: imported once into `hub.db` (a `policy` entity per project, changed by `PolicyAction`s) and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<project-hash>/index.json` | Thread metadata, including state, session ID and plan, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<project-hash>/<id>.jsonl`, `<id>.json` | A thread's record and conversation (a log with its version first, or before logs all at once), as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<project-hash>/<id>.queue.json` | Pending messages, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<project-hash>/<id>.draft.json`, `new.draft.json` | The message being written in a thread, or in the project's new thread, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<project-hash>/<id>.scratch/` | Agent scratch files, pasted images in `attachments/`, and thread exports in `threads/` | File-specific |
| `~/.local/share/agent-hub/reviewed/drafts/t<id>.json` | The comments written on an open review and not sent yet, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/reviewed/<project-hash>.jsonl` | Reviewed marks (which versions of each project's files the operator reviewed), as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/reviewed/blobs/` | The contents of each file version reviewed or asked to be reviewed, by git blob id, to show what changed since | Content-addressed |
| `~/.local/share/agent-hub/bots/<id>/` | A bot's home: `instructions.md`, `memory/` with `MEMORY.md` as the index its sessions start with, `checkpoint.md` (its last handoff to a fresh session). Its definition is a `bot` entity in `hub.db` (changed by `BotAction`s); `bot.json` from before the data layer is imported once and no longer written. Its thread's project is the bot's folder | 3 |
| `~/.local/share/agent-hub/trash/bots/<id>/` | A deleted bot's home, moved here whole; its entity is stamped `deleted` (Unix seconds). Restoring moves it back with its automations paused; it's removed (home and entity) at startup 30 days after its deletion. Its id stays taken meanwhile, so the move back never collides | 3 |
| `~/.local/share/agent-hub/bots/<id>/automations.json`, `runs.jsonl` | The bot's automations and their run history, as Agent Hub kept them before the data layer: imported once into `hub.db` (`automation` entities changed by `AutomationAction`s, the runs a sequence per bot; the scheduler reads them there) and no longer written | 1 |
| `~/.local/share/agent-hub/hub.db` | The data layer (SQLite, WAL): entities by kind and id, the action and change log, the outbox and the connectors' state. Holds the agents' usage, the settings, where the user left the app, the tasks with their history, reviewed marks and review drafts, the threads' records, drafts and waiting messages, their conversations (in `sequences`, a row per item), the always-allow rules, the bots and their automations, git state and profiles; other domains move in one at a time | `PRAGMA user_version` 4 |
| `~/.local/share/agent-hub/usage.json` | Each agent's plan usage, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/tasks/<id>/files/<file id>/<name>` | A task's attachments, copied in when added; the task's `files` in `hub.db` record each one's name, size, type, who added it and when, and its description and comments link them as `files/<file id>/<name>`. Kept while the task is deleted, so restoring it brings them back. Files pasted or dropped into a text not saved yet wait in `tasks/drafts/<draft>/files/` | File-specific |
| `~/.local/share/agent-hub/tasks/index.json` | Current and deleted tasks and ID counter, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 2 |
| `~/.local/share/agent-hub/tasks/<id>.jsonl` | Per-task history and record log, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 2 |
| `~/.local/state/agent-hub/ui-state.json` | Where the user left the app (each project's open thread and file viewer, the open task and bot, the sidebar, pane widths, filters, scroll positions, the window's position, unsent task drafts), as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 9 |
| `~/.cache/agent-hub/agents/<agent>-<cli version>.json` | What each agent offered, as Agent Hub kept it before the data layer; no longer read or written (`hub.db` keeps it now) | 1 |
| `~/.local/state/agent-hub/agents.json` | Supervisor's running-process record | Unversioned |
| `~/.local/state/agent-hub/app.lock` | Held by the running app, with its process ID, so a second launch hands over to it | Unversioned |
| `~/.local/state/agent-hub/logs/` | Rolling application logs | Unversioned |
| `~/.local/state/agent-hub/traces/` | Optional raw session traces | Unversioned |

[`ar_store::durable`](../crates/ar-store/src/durable.rs) writes JSON snapshots
by flushing a temporary file before renaming it into place. Versioned JSON readers
treat a file without a version as version 0, apply the format's migrations, and
set aside malformed or unparseable files with an `.unreadable-<timestamp>` suffix
when the rename succeeds. A file whose version is newer than the one this build writes (left by a
newer build) is read as far as its fields are understood and kept read-only: it's
never written, appended to, compacted or set aside, and the app says so in a
notification.

The threads' records, drafts and waiting messages live in the data layer
([`ar_store::thread_data`](../crates/ar-store/src/thread_data.rs)): a `thread` entity per thread, a
`thread_draft` per message being written (a thread's, or a project's new thread's) and a
`thread_queue` per thread with messages waiting, each keyed by its project's path hashed (the name
the threads' folders had, so the import needs no paths). They change only through
`ThreadAction`s (create, save the runner's record, rename, set state, mark done, attach a
workspace and branch, interrupt the threads that were running as the app starts, save a draft,
enqueue, dequeue, hold, release). The runner issues them; the sidebar follows the threads through
a `Live` query, and the message box reads its draft when it opens. The first start with threads in
the hub imports every project's index (version 0 or 1, or the records in the logs when it's lost),
drafts and queues once, after copying those files to `backup-<date>/`; a file from a newer version
stops the import and the app says which file instead of starting with no threads.

A thread's conversation is a sequence in the data layer: `Tx::put_at` and `Tx::truncate` write an
owner's items by place in the `sequences` table (kind, owner, place, body), and `Reader::seq_len`
and `Reader::seq_range` read a window of them without the rest; a commit is heard as one change of
the owner, however many items it wrote. Each item of a conversation is an `ar_agents::transcript::Item`
there (`transcript_item`), written by `TranscriptAction`s: the items a turn changed, as the
thread's agent's connector (`Actor::Connector`), saved as they change and, while a reply streams,
once a second; and taking a message back (edit and resend) truncates from it, as the operator. A
thread opens with its newest 200 items (`Transcript::offset` says how many come before);
scrolling near the top of what's at hand brings the page before it in front, keeping the chat's
place, and searching or exporting a thread brings it all. A scroll position is kept as the item's
place in the whole conversation, so it comes back whatever is at hand. Measured in a debug build:
a 5,000-item thread's newest 200 read in about 1.5 ms (all of it in about 30 ms), and the app opens
such a thread in about 2 ms; a window of the generic entities table would need an index of its
own, and reading all 5,000 there took longer than from the sequence.

The first start with conversations in the hub imports every thread's log (and conversations kept
before logs) once, a thread at a time, after copying them to `backup-<date>/threads`, with the
lines each couldn't read (cut off by a crash, or of a kind this build doesn't know) beside it as
`<id>.jsonl.unreadable`; a log from a newer version stops it with the data error screen. The
[thread store](../crates/ar-store/src/threads.rs) only reads those files now, and keeps each
thread's scratch folder.

The tasks live in the data layer ([`ar_tasks::data`](../crates/ar-tasks/src/data.rs)): a `task`
entity per task (deleted ones too, with what restoring needs), a `task_entry` per history entry
and the `task_counter`, with expression indexes for the board's queries (status, kind of
assignee, project, parent, last change) and for a task's history. Every change is a
`TaskAction` for a role, which must be the action's actor: it loads the tasks in its
transaction, runs the `ar_tasks` rules and permission checks on them, and writes back what
changed with its history, or refuses and writes nothing. The app's `TaskBook`
([`src/tasks.rs`](../src/tasks.rs)) applies them as they're asked (so the next step sees the
change at once) and follows the tasks through a `Live` query, which the board, the lists, the
filters, the task page and the reviews read; a thread's events move its task through the same
actions. Reviewed marks (`reviewed_mark`, by project) and review drafts (`review_draft`) change
through `ReviewAction`s ([`ar_tasks::reviews`](../crates/ar-tasks/src/reviews.rs)), and
answering a review is one action that moves the review and forgets its draft. The versions'
contents stay in `reviewed/blobs/`.

A ticket's `assignee` is the operator, a bot, or unassigned. Its optional `agent` holds
the agent kind, model and effort. Setting an agent fills any missing party from the caller.
A bot configuring an agent takes ownership unless the operator holds the ticket. An agent is
required to start work in In development. The default reviewer for agent work follows the
assignee. An explicit reviewer remains independent. The board can filter by party and by
agent or model, and Waiting on me follows the party and the separate reviewer where applicable.

`task_create` and `task_assign` accept `assignee` (`operator`, `bot:<name>` or
`unassigned`) separately from `agent` (`claude` or `codex`), with optional `model`
and `effort`. The old combined assignment, such as `assignee: "claude:opus"`, gives the
agent to the caller's party. At startup, combined rows are split through a data action.
The migration uses the bot that moved the ticket into development or the bot that created
it, with the operator as fallback. The same conversion runs when importing legacy files.
The participant migration brings old executing threads in step with the converted tickets.

The first start with tasks in the hub imports the `tasks` folder (index and logs of every
version, deleted tasks and their restore data included, a log's latest record winning over the
index) and the reviewed marks and drafts once, after copying them to `backup-<date>/`; an
`imported` entity marks each as done, and the files are left as they were, no longer read or
written. A file from a newer version stops its import, so that version's data isn't half read.
