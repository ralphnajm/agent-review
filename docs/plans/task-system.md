# Plan: the task system

2026-12-01. Confirmed by the owner the same day, with the three recommended decisions in section 13.
T1 (the `ar-tasks` crate) is built. Based on the code at
6c354b1 (thread states, plan card, error cards) and on the earlier plans: the adapter layer
(steps a–g, of which a–e are built), step 1b (worktrees), review requests with the Tasks rail,
and user-defined bots.

## 1. What a task is

A task is one thing to do, owned by one assignee, tracked by a status, and done by working on it
in threads. One system covers three cases:

- **Agent tasks**: assigned to an agent (kind, model, effort). Starting one opens a thread, or uses
  the attached one, with the task as its first message. The thread's state drives the task.
- **Operator tasks**: assigned to the human, attached to a thread for context. Review requests
  are operator tasks of the kind *review*.
- **Bot tasks**: assigned to a bot. A bot's plan is a tree of tasks: it creates them, assigns
  them to agents, starts them and tracks them.

The per-thread plan (`set_plan`, Claude Code's TodoWrite) stays what it is: the checklist inside
one thread. Tasks are the unit across threads. A task never mirrors a plan step.

## 2. Where it lives in the code

A new crate, **`ar-tasks`**, GPUI-free, one job: tasks. It holds the model, the store, the
status rules, the task/thread sync rules (as pure functions returning effects), queries and the
permission rules per role. It depends on `ar-agents` (`AgentKind`) and `ar-store` (`durable`,
`ThreadState`). `ar-tools` depends on it for the tool schemas and the IPC messages. The app
(`src/`) runs the effects: it is the only writer of tasks.

```
ar-agents ← ar-store ← ar-tasks ← ar-tools ← app (src/, src/ui/)
```

## 3. Data model

```rust
pub struct TaskId(String);            // "t42": short, so agents and people can say it

pub struct Task {
    pub id: TaskId,
    pub title: String,
    pub purpose: String,              // markdown: what to do and why, the done criteria
    pub project: Option<PathBuf>,     // None for a bot's cross-project task
    pub kind: TaskKind,
    pub assignee: Assignee,
    pub status: Status,
    pub priority: Priority,
    pub created_by: Actor,
    pub parent: Option<TaskId>,       // subtasks are found through their parent
    pub blocked_by: Vec<TaskId>,
    pub threads: TaskThreads,
    pub review: Review,               // who reviews the result, if anyone
    pub start_when_unblocked: bool,   // a bot's pipeline starts itself
    pub outcome: Option<String>,      // the summary the work ended with
    pub blocked_reason: Option<String>, // a manual block; blockers explain themselves
    pub created: i64,
    pub updated: i64,
}

pub enum TaskKind { Work, Review(ReviewRequest) }

pub enum Assignee {
    Unassigned,
    Operator,
    Bot { id: String },
    Agent { kind: AgentKind, model: Option<String>, effort: Option<String> },
}

pub enum Actor { Operator, Bot { id: String }, Agent { thread: ThreadRef }, App }

pub enum Status { Backlog, ToDo, InProgress, InReview, Blocked, Done, Cancelled }

pub enum Priority { Urgent, High, #[default] Normal, Low }

pub struct ThreadRef { pub project: PathBuf, pub id: String }

pub struct TaskThreads {
    pub executing: Option<ThreadRef>, // the one thread whose state drives the task
    pub attached: Vec<ThreadRef>,     // context: shown, not followed
}

pub enum Review { None, Operator, Bot { id: String } }

pub struct ReviewRequest {
    pub summary: String,
    pub items: Vec<ReviewItem>,       // file or diff (path, line), link, text, command output
    pub choices: Vec<String>,         // optional; answering picks one
    pub answer: Option<ReviewAnswer>,
}

pub enum ReviewVerdict { Approved, ChangesRequested, Chose(String) }

pub struct ReviewAnswer {
    pub verdict: ReviewVerdict,
    pub comment: Option<String>,
    pub line_comments: Vec<LineComment>, // path, side, line, text (ar_repo::review shapes)
}
```

Small details, decided:

- **Ids** are `t<n>` from one counter for the whole app, kept in the index and rebuilt from the
  highest id in the logs when the index is lost.
- **Subtasks** are not stored on the parent; the in-memory index answers "children of t10".
- **Threads don't store their task.** The task holds the links; the app keeps a reverse index
  (thread → executing task, attached tasks). `ThreadMeta` doesn't change, so there's no thread
  migration.
- A thread executes at most one open task at a time; it can be attached to any number.
- **Review default**: tasks the operator creates for agents ask for operator review; tasks a bot
  creates are reviewed by that bot (see decision 2); operator tasks have no review.
- **Done and cancelled tasks** leave the board after 14 days; the list and search still have them.

### History and comments

Every change is a history entry: `{ at, actor, change }`, where `change` is one of Created,
Set { field, from, to }, Status { from, to, cause }, Comment { text }, Linked { thread, role },
Unlinked, Started { thread }, Answered (a review). `cause` says why a status moved (the
operator, a tool call, "thread t… finished", "t9 done"), so the history explains automatic moves.
Comments are entries of the same log.

## 4. Storage

Following `ThreadStore`, through `ar_store::durable`:

```
~/.local/share/agent-review/tasks/
  index.json        { version, next, tasks: [Task] }      rebuilt from the logs if lost
  t42.jsonl         line 1 { version }; then history lines and the task record, latest wins
  .lock             held by the instance that writes
```

- Appending never rewrites; a cut-off last line is skipped; a grown log is compacted when read.
- Tasks are one store for the whole app, not per project, because bots plan across projects and
  the board filters by project. `project` is a path, like thread storage keys.
- **One writer**: the app process. A second app instance takes `tasks/.lock` failing and opens
  tasks read-only (the board says so).
- All tasks load into memory at start (thousands are fine); queries run on the index.

## 5. Status rules

| Status | Meaning | Entered by |
|---|---|---|
| Backlog | not planned yet | created without `ready`, or moved |
| To do | ready to start | created ready, unblocked, moved |
| In progress | someone is on it | started, its thread runs, changes requested |
| In review | the result waits for its reviewer | agent finished and review is asked; request_review |
| Blocked | can't move | an open `blocked_by`, or a manual block with a reason |
| Done | finished | completed without review, approved, thread marked done |
| Cancelled | dropped | operator, the bot that owns it, or the parent being cancelled |

- **Blockers**: adding an open blocker to a backlog/to-do task moves it to Blocked; when the last
  blocker is done it goes back to To do, and starts if `start_when_unblocked`. A cancelled
  blocker leaves the task blocked with a reason ("t9 was cancelled") for its creator to decide.
- **A manual block** needs a reason and counts as waiting on the operator (or the owning bot).
- **Parents**: a parent with no executing thread (a container, such as a bot's plan) moves to
  Done (or In review, if reviewed) when its last open subtask is done. A parent with an executing
  thread gets a message instead (section 7). Cancelling a parent cancels its open subtasks.
- Cycles in `blocked_by` and `parent` are refused when set.

## 6. Task/thread sync rules

Only the executing thread drives a task. Attached threads are context.

**Starting** (`task_start`, or Start on the board), for an agent task:

1. Refused while it has open blockers (the operator can start anyway; the history says so).
2. If it has an executing thread, the task message goes into it (through the delivery queue,
   section 7). Otherwise the app creates a thread in the project with the assignee's agent,
   model and effort, in a new worktree when asked (step 1b), and sends the task message first.
3. The task message: "Task t42: <title>", the purpose, the parent's title, the outcomes of the
   tasks it was blocked by, and one line: call `task_complete` with the outcome when done,
   `request_review` to ask the operator. It's a normal user message; the thread header shows the
   task.
4. The task moves to In progress.

Starting an operator task just moves it to In progress; a bot task sends it into the bot's thread.

**Thread → task**

| Thread event | Task change |
|---|---|
| Running | In progress (from To do, Blocked-manual, In review after changes requested) |
| Agent calls `task_complete(outcome)` | outcome saved; Done if no review, else In review |
| Turn ends without `task_complete`, nothing pending (no message waiting, no background work) | status and outcome stay; the task is marked *agent idle* and the bot that made it (else the operator) is told, once (decision 1) |
| Turn ends with background work running | nothing: the agent wakes by itself when it ends |
| `request_review` (thread → needs_review) | a review task is created; the work task moves to In review |
| Failed / Interrupted | status stays; the card shows the thread's state and it counts as waiting on the operator; the owning bot gets a message |
| Marked done | Done (an open review on it is approved) |
| Reopened by a new message | no change; the header offers Reopen task |

**Task → thread**

| Task change | Thread effect |
|---|---|
| Moved out of In progress (to do, backlog, blocked, cancelled) | the running turn is stopped |
| Done or cancelled from the board | the executing thread is marked done if idle |
| Comment by someone other than the executor | delivered to the executing thread as a message |
| Review answered | the answer goes to the requesting thread; Approved on a completion review → work task Done; Changes requested → In progress |

The sync rules are pure functions in `ar-tasks::sync` (`fn on_thread(&Task, ThreadEvent) ->
Vec<Effect>`, `fn on_task(...)`), tested without GPUI. The app turns effects into actions.

**What the app needs for this.** Today a thread only runs inside a `ChatView`, which needs a
window, and IPC answers only open chats. Tasks run threads nobody is looking at, so the session,
transcript and saving move out of `ChatView` into a `ThreadRunner` model the view renders.
`ChatView` emits its state changes (`ThreadEvent`: Running, TurnEnded { last_reply }, Failed,
Interrupted, MarkedDone) instead of the workspace reading `state()` only when saving.

## 7. Delivery

One queue per thread, used by tasks, review answers, comments and bot notifications (it replaces
the "same delivery as review answers" of the earlier plans, built once here):

- Idle session: sent at once. Turn running: queued until the turn ends. Session ended or app
  restarted: the thread resumes its session first, then sends.
- Messages are kept with the thread (a pending list in its log) so a quit doesn't lose them.

Who gets told what:

- **The creator** (a bot's thread, or the agent thread that made a subtask) and **the parent's
  executing thread**: "t43 done: <outcome>", "t43 is in review", "t43 failed: <error>",
  "t43 is blocked: <reason>".
- **The reviewer bot**: "t43 is in review: <outcome>"; it approves with `task_update` or sends
  it back with a comment.
- The operator is never messaged; the rail count and the board show what waits on them.

## 8. Tools

On the app's MCP server (`ar-tools`), described by themselves, going to the app over IPC with
the calling thread's id. The app checks permissions on every call; the server only lists the
tools of its role (`--role agent|bot` added to `server_command`).

| Tool | Does | Agent threads | Bot threads |
|---|---|---|---|
| `task_create` | title, purpose, project, assignee, priority, parent, blocked_by, review, ready, start_when_unblocked | subtasks of its own task (parent forced), or backlog tasks for triage; assignee operator or agent; can't start them | any task in its projects |
| `task_update` | any field, status, with an optional comment | its own task and the subtasks it made | tasks it created or is assigned |
| `task_assign` | operator, a bot, or an agent with model and effort | no | yes |
| `task_attach` | attach a thread (or make it the executing one); detach | its own thread to a task | yes |
| `task_start` | start, optionally in a given thread or a new worktree; returns the thread | no (decision 3) | yes, within its worker limit |
| `task_comment` | add a comment; delivered to the executor | yes | yes |
| `task_complete` | outcome; defaults to the caller's task | its own task | its tasks |
| `task_delete` | delete, optionally with its subtasks; kept with its history and thread links, and restorable | tasks it created, when no task it didn't create waits for them or is their subtask | the same |
| `task_restore` | restore a deleted task, optionally with the subtasks deleted with it | tasks it created | the same |
| `task_list` | filter by project, assignee, status, parent, creator, text | its project | its projects |
| `task_get` | a task with subtasks, blockers, threads, history | its project | its projects |
| `request_review` | title, summary, items, choices: creates a review task | yes | yes |

**Bots' worker tools**: replaced, not wrapped. `start_worker` becomes `task_create` +
`task_start` (or `task_create` with `start: true`); `list_workers` becomes `task_list`;
`message_worker` becomes `task_comment` (delivered to the executing thread); `stop_worker`
becomes moving the task out of In progress. A worker is a thread executing a task; the
"Worker w3 finished" message becomes the task notifications above. Keeping both would give two
ways to start an agent and two places to track it.

`cancel_review(id)` from the review plan becomes `task_update(id, status: cancelled)`.

**IPC**: `ipc::Request` gains `Task { thread, op }` with the ops above, answered from the task
store, not from open chats. IPC is Unix sockets only today; tasks make the tools useless without
the app, so Windows gets a named-pipe listener behind the same `listen`/`ask` (in this work).

## 9. Review requests, folded in

The review-request plan stays as designed on the agent side and the answer side; only its storage
and listing change:

- `request_review` creates a task: kind Review, assignee Operator, `created_by` the agent's
  thread, attached and executing = the requesting thread, parent = that thread's task if any.
- The thread goes to needs_review; the card in the thread is the review task, by id.
- States map: open → To do, approved / changes requested / chose → Done with the answer,
  cancelled → Cancelled.
- The answer UI is the review task's detail: Approve, Request changes with a comment and line
  comments on any file in the file panel, or one of the choices. It's delivered through the
  queue.
- When an agent finishes a task that asks for review, the app makes the same review task itself
  (summary = the outcome, items = the changed files), so finishing and asking are one flow.
- A bot reviewer gets the message instead of a task on the operator's board.

## 10. UI

Following DESIGN.md: labels, not explanations; whole cards as targets; one title bar.

- **Rail** (from the review plan): Threads, Tasks, later Bots. Tasks' badge counts what waits on
  the operator: operator tasks in To do / In progress, tasks in review by the operator, manual
  blocks with no bot owner, tasks whose thread failed or was interrupted.
- **Tasks view**: the sidebar holds the views (Waiting on me, All, then by project and by
  assignee); the main area shows the board or the list, switched from the title bar's right side,
  with filters (assignee, project, priority, creator) beside it.
- **Board**: columns Backlog, To do, In progress, In review, Blocked, Done (Cancelled behind the
  filter). Cards (Raised, radius 10): title, the assignee's mark (agent logo, `bot`, `user`),
  priority icon when not normal, project in muted 12px, subtasks "2/5", a blocked-by icon, and
  the thread's orb while it runs. Dragging a card between columns sets its status; within a
  column, order is priority then age (no manual ranking yet). "+" atop a column adds a task
  there by title (Enter), details after.
- **List**: grouped by status, columns title, assignee, project, priority, updated; sortable.
- **Task detail**: a right panel (where the file panel is), so the board stays visible. Title,
  status, assignee, priority, project, purpose (markdown), subtasks, blocked by, threads (open
  on click), outcome, activity (history and comments, with a comment box). One primary action:
  Start (agent), Done (operator), Approve (review).
- **Thread header**: a chip with the task's status icon and "t42 Title"; click opens the task
  beside the thread, as a tab in the file panel. Attached tasks add a count. The sidebar row shows
  the task's status icon.
- **Starting from a thread**: "New task" in a thread's header menu makes a task with the thread
  attached (an operator note to self, or the start of a plan).
- Icons (Lucide, from `IconSize`): `square-kanban`, `list`, `circle-dashed` backlog, `circle` to
  do, `circle-dot` in progress, `eye` in review, `octagon-pause` blocked, `circle-check` done,
  `circle-x` cancelled, `user`, `bot`, `signal-high` / `signal-medium` / `signal-low`,
  `triangle-alert` urgent. Text 14px on cards, 12px only for the project, counts and times.

## 11. How the bot plan changes

- Orchestration (its section 4) becomes these task tools; the bot keeps its limits (3 parallel
  started tasks per bot, a cap for the app), applied by `task_start`.
- The bot's Workers tab becomes its board: tasks it created or owns.
- Planning is the bot's job, written down as tasks: a parent per goal, subtasks with blockers and
  `start_when_unblocked` for pipelines.
- Automations can create tasks as well as send messages; their trigger list gains "a task
  changed status".
- Workers' permission requests stay as the bot plan said: they show for the operator (through
  the thread's state, counted on the rail).

## 12. Order and size

Built so far: adapter steps a–e. Next, proposed:

1. **Step f** (the fake agent) as planned; the sync rules' tests use it.
2. **Step 1b** (worktrees through the CLIs' flags). Small, and task start needs its option.
3. **Tasks**:
   - T1 `ar-tasks`: model, store with history and migrations, status rules, queries,
     permissions, tests. 1.5 days.
   - T2 `ThreadRunner` out of `ChatView`, thread events, the delivery queue, the sync engine,
     starting tasks. 2.5 days.
   - T3 tools and IPC with roles, the Windows named pipe. 1.5 days.
   - T4 UI: rail with the badge, board with drag, list, filters, detail panel, thread header chip.
     3.5 days.
4. **Review requests** on top of tasks: `request_review`, the answer UI with line comments,
   completion reviews. 2 days (was 2–3 with the rail, which moves into T4).
5. **Bots**: orchestration drops from 2–3 days to about 1; the rest as planned. About 6–7 days.
6. **Codex** (step g) stays independent: tasks are agent-neutral and Codex just becomes a choice
   in the assignee picker. It can go before tasks if the owner wants it sooner.

Tasks with review requests: about 11 days. Net change to the earlier estimates: about +7 days
(tasks) −0.5 (review requests) −1.5 (bots).

## 13. Decisions for the owner

1. **A turn that ends without `task_complete`**: decided (t43): only `task_complete` or
   `request_review` moves a task to In review. Agents often end a turn while still at work (waiting
   for a background test run to wake them), so a turn end leaves the task In development; when
   nothing is pending, the task is marked agent idle and whoever runs it is told.
2. **Who reviews bot-created tasks**: the bot itself, escalating to the operator with
   `request_review` when it wants (recommended: keeps the operator's board to what needs them),
   or always the operator.
3. **May agents start tasks?** No (recommended): agents create subtasks and file backlog tasks,
   only the operator and bots start agents, so spawning stays where the limits are. Yes would let
   any thread fan out work.
