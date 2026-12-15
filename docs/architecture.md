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
  aware of rate limits and backing off on errors; webhooks or events later. The design for Linear
  and GitHub (an item's host, providers as connectors, the mapping, and the tickets to build it)
  is in [Integrations: hosts and providers](integrations.md); none of it is built yet.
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

### Data migrations

The schema (tables and indexes) changes through `ar_data::migrate::STEPS`, one version at a
time as the file opens. Data kept in an older shape changes through data migrations: small
scripts in [`src/migrations/`](../src/migrations), one file each, named for the day it was added
and what it converts (`2026_12_08_reviews_as_branch_pairs.rs`), with a doc comment saying what
and why, listed in order in `migrations::SCRIPTS`. Every script runs at every start
([`ar_data::data_migrations::run`](../crates/ar-data/src/data_migrations.rs)), after the schema
steps and the imports of the files from before the data layer and before anything reads the
data; nothing records that one ran, and they stay. So each is idempotent and cheap when there's
nothing to do: it finds the rows still in the old shape with one indexed query or a cheap scan
and converts only those, in a transaction, through `Run::apply`. The first `Run::apply` of a
start copies the database beside itself (`hub.db.v<version>-<unix seconds>.bak`); a start that
converts nothing writes no backup. A failing script is logged and the next one runs; each logs
how many rows it converted. With nothing to convert, the five scripts take about 6 ms together
on a 239 MB database (119 tasks, 91 threads, release build).

The rest of the code only knows the current shape: changing how something is stored is a new
script that converts the old rows, not a fallback where they're read. The files from before the
data layer are imported once each (`imported` entities) and keep their own versioned readers;
small settings files kept by `ar_store::durable` keep theirs too.

The action log (`actions` with their `changes`) is pruned at start and once a day
(`Hub::prune`): the operator's, agents' and bots' actions after 30 days, everything else
(connectors' reads, the app's own asks such as reading git again) after 24 hours, never past
the last commit the subscribers were told of, which the cross-process catch-up reads from.
The entities themselves stay; only the record of how they changed goes. Freed pages go back
with `PRAGMA incremental_vacuum` (the file is in incremental auto-vacuum since schema 5).

### Hosted items

A ticket, document or review that lives on a host (Linear, GitHub) carries one
[`Remote`](../crates/ar-tasks/src/remote.rs) (`host`, `connection`, `id`, `key`, `url`, `scope`, the provider's
updated time and when a pull last stored it); a local one carries none, so "local" is the absence of
`remote`. Comments, threads and submitted rounds carry a [`RemoteId`](../crates/ar-tasks/src/remote.rs) (`id`,
`url`) and a person's `accounts` map a host to their account. Two expression indexes
(`entities_by_remote` on host and id, `entities_by_remote_key` on the key) are the lookups; nothing else keeps
a link table.

A hosted row doesn't take a local number: its id is in a namespace of its own, the same `u64` with bit 40 set
(`TaskId::hosted`, `ReviewId::hosted`), stored `h42` and `q42` beside `t42` and `r42` and numbered from
`hosted_task_counter` and `hosted_review_counter` ([`keys`](../crates/ar-tasks/src/keys.rs)). The bit is below
2^53 so the number is exact in any JSON reader, and ids are stored as their strings anyway. A hosted id never
shows: what shows is `Task::key()` / `CodeReview::key()` (`AH-155` or the key on the host; a hosted item whose
host hasn't answered yet shows the host's name), and `Tasks::key_of` / `review_key_of` where only an id is at
hand. Keys typed at the edge go through `keys::resolve_task` / `resolve_review`: the local forms, then the
remote key, then a ticket's `aliases` (keys it had on its host, and its `AH-N` if it was moved there). The
tools resolve their arguments that way before parsing them (`ar_tools::tasks::resolve_keys`) and show
answers with each hosted id as its key (`show_keys`).

### Sync engine

[`ar_data::sync`](../crates/ar-data/src/sync) runs one worker per connector against the shared
Hub. A worker pulls at its configured interval, or when the connector's `next_pull` says (asked
at the start, after each pull and after each batch of commits, for pulls that follow the data,
such as a usage limit's reset), or after a matching action or entity change. Commits wake the
worker at once; otherwise it checks the connector's availability once a second.
It applies pulled actions as `Actor::Connector` and saves the cursor after the batch succeeds.
Pull actions must be replayable if the app stops partway through a batch. Connectors report
availability to pause work offline or while sign-in is required.

A connector that talks to a web API sends every request through an `ar_http::pace::Pacer`, so a
sync is many small requests, spaced out and one at a time, which slow down as the provider's
rate-limit headers run low and stop for a while after its limit is reached. The pacer sleeps, so
it only runs on the connector's worker, never on the UI thread; a pull that fails stores nothing
and keeps its cursor, so the next one resumes where it was.

Each worker takes its outbox effects in insertion order. A retry holds the head of the queue
until its persisted deadline, with exponential backoff and jitter. Exhausted effects stay in
the outbox as failed. After an interrupted push, the worker can send the same effect ID again,
so the connector uses that ID to deduplicate remote writes. One engine holds the sync lock
for the database, and shutdown joins its workers.

Domain actions use `Tx::sync_field_effect` to queue a local edit to a remote-owned field.
A pull uses `Tx::reconcile_remote_field` in the action that stores the remote value.
Linear's pull compares the provider value with the first unsent edit's `was`, including
failed edits. When the provider changed the field, reconciliation retires the queued edits and
records an `OverrideNote` for each differing value. Readers query connector status through
`Reader::connector_states` and unsent effects through `Reader::unsent`
([Integrations](integrations.md#2-providers-and-connections)).

Settings → Integrations is the one place a service is set up, as a dialog that follows the
`connection` entity: a token goes to the keyring and a `TokenSaved` action, and the dialog moves on
when the connector's `Verified` (or `TokenRejected`) lands, so the UI reads local data only and never
waits on the network. What the user chooses stays on the `connection` (teams, which pull requests,
status maps) except what belongs to a repo: whether its pull requests sync from GitHub is a
`repo_sync` entity (`RepoSync`, keyed by the repo's folder, no row meaning on) written by
`ConnectionAction::SetRepo` and read by the GitHub pull and the review store, so it needs no
connection and outlasts one. The `2026_12_15_github_repo_sync_per_repo` migration moved it from
the connection's `scope.repos_off`.

A request for the connector to read something is an entity the view writes as the app
(`git_request`, `review_git_request`, `git_content_request`, `merge_claim`), which triggers
the connector's worker; the connector's answer retires it in the same action that stores what
it read. A view shows that a request is in flight ("Updating…") from the request itself and
never waits on it. Where the line falls between hub.db and the cache: hub.db holds what views
list and decide on (refs, commit and blob IDs, file stats, commits, merge state), the cache
holds content addressed by its IDs (diffs, blobs), which never changes and is fetched again
when it's gone.

### Software updates

The updates connector checks on startup and every four hours. It reads CLI versions and install
methods from the executables Agent Hub would launch, including settings overrides. Agent Hub checks
GitHub releases on its configured channel and offers releases that carry a verified AppImage.
Claude Code uses Anthropic's version marker on its configured update channel, and Codex uses the npm
registry's `latest` version. The connector writes offers as `software_update` entities in the
existing Hub store. A failed network check keeps the last offer for the same channel if the installed
version still needs it. The status bar and Updates dialog observe the local offers.

An Update click rechecks the installation before running its local updater. Native Claude Code
runs `claude update`, and npm Codex uses the Node and npm beside its launcher. Agent sessions are
left running. The AppImage updater stages the new image and its checksum beside the current one,
keeps the previous file and atomically replaces the launch path. The app quits through its normal
shutdown so the new image can launch with the same arguments. Installable GitHub releases contain
only the Linux x86-64 AppImage.

## Workspace crates

The dependencies column lists direct dependencies within this workspace.

| Crate | Owns | Depends on |
| --- | --- | --- |
| [`ar-repo`](../crates/ar-repo) | Git access, workspace and branch information, changes and diffs, file indexing and path matching, filesystem watching, and worktree inspection and removal. Git reads use `git --no-optional-locks`. | None |
| [`ar-agents`](../crates/ar-agents) | CLI detection, the `Adapter` and `Protocol` interfaces, process sessions and supervision, neutral events and transcripts, permission policy, message delivery, and the MCP servers a session is launched with (`mcp`). | None |
| [`ar-claude`](../crates/ar-claude) | Claude Code readiness and repo history, reading Claude's own configuration (never writing it), a session's MCP configuration (`mcp`), typed stream-JSON messages, and translation between Claude Code and `ar-agents`. | `ar-agents` |
| [`ar-codex`](../crates/ar-codex) | Codex readiness and repo history, reading Codex's own `config.toml` (never writing it), a thread's MCP settings (`mcp`), typed `codex app-server` JSON-RPC messages, and translation between Codex and `ar-agents`: one server per session, a thread per conversation, a turn per message; worktrees made with git. | `ar-agents` |
| [`ar-tools`](../crates/ar-tools) | The app-provided MCP server, the gateway to the user's MCP servers and its MCP client (`gateway`), workspace tools, task tool definitions, argument parsing and carrying out (`tasks::carry_out` over a `TaskBase`), the process tools' definitions and answers (`processes`), and local IPC for requests the app handles. | `ar-agents`, `ar-data`, `ar-pty`, `ar-repo`, `ar-store`, `ar-tasks` |
| [`ar-pty`](../crates/ar-pty) | Long-running commands in a pseudo-terminal each (`run`: a process group of its own, output appended to a log file, SIGTERM then SIGKILL to the group, stopping them all at quit), reading a PTY's output into styled lines as a terminal shows them (`screen`: ANSI colours, carriage returns, erased lines), a log's last lines or what came since a cursor (`log`), the local address a server shows (`url`), the shells of the terminals the user opens (`session`), a terminal's screen and scrollback over `alacritty_terminal` (`terminal`), and what a key sends to a terminal's program (`keys`). | None |
| [`ar-data`](../crates/ar-data) | The data layer: one SQLite database (`hub.db`) of typed entities, written only through actions (one transaction each, with a change log and an outbox of effects for the sync engine), read through readers, with subscriptions to each commit's changes, versioned migrations that back the file up first, and the runner of the app's data migrations (`data_migrations`). Domains move into it one at a time; the first is the agents' usage. | `ar-agents` |
| [`ar-store`](../crates/ar-store) | Settings and XDG paths, thread metadata and transcripts, pending messages, repo permission rules, reviewed marks, the app's MCP servers (`mcp`), git state and worktree removals (`git_data`), the sweep of the agents' worktrees (`worktree_sweep`), the processes agents and bots start (`processes`), and durable file helpers. | `ar-agents`, `ar-repo` |
| [`ar-tasks`](../crates/ar-tasks) | The task model and the code reviews on tickets and threads (`review`), state changes, role permissions, queries and history, kept in the data layer as entities changed by `TaskAction`s (`data`), reviewed marks and review drafts with their `ReviewAction`s (`reviews`), and the one-time import of the files from before (`legacy`). Its sync rules translate between task changes and thread events; `routing` checks usage for manual continuation offers, and `routing_history` records what ran on each ticket and how the work turned out. See [Routing](#routing). | `ar-agents`, `ar-data`, `ar-store` |
| [`ar-orbs`](../crates/ar-orbs) | The animated orbs' geometry. The app renders it. | None |
| [`ar-syntax`](../crates/ar-syntax) | Syntax highlighting for every view that shows code: languages from file names, code fences, shebangs and commands; syntect's parse named with the theme's highlight names; a cache by content, parsing that carries on as a text grows, and diff rows with each hunk side parsed apart. The app colors it from the theme (`ui::syntax`). | None |
| [`ar-doc`](../crates/ar-doc) | The document model behind the rich-text editor (`ui::doc_editor`): a document as a flat list of blocks (paragraphs, headings, list items, quotes, code, rules; tables, HTML and the rest ride along as source) with inline marks, read from Markdown (`parse`) and written back (`serialize`), and an `Editor`: a document with a selection, undo history, and the editing operations (typing, Markdown shortcuts, Enter, Backspace, marks, links, indent, copy and paste). | None |
| [`ar-profiles`](../crates/ar-profiles) | Repo Git identities, GitHub commit author lookup and avatar caching. | `ar-store` |
| [`ar-voice`](../crates/ar-voice) | Voice input: recording the microphone with the system's recorder command (`recorder`), WAV sizes and checks (`wav`), the `Transcriber` trait with a fake for tests, which transcriber the picked agent gets (`choose`: neither agent CLI offers speech-to-text to other apps, so it's OpenAI with the user's key), and OpenAI's transcription and cleanup through `curl`, the key on its standard input (`openai`). | `ar-agents` |
| [`agent-hub`](../Cargo.toml) | Desktop startup, the processes connector (`src/processes.rs`), repo discovery, adapter selection, thread runners, the workspace and its GPUI views, the system keyring (`src/keyring.rs`), the MCP servers' secret values and import (`src/mcp.rs`), voice input's OpenAI key and recorder (`src/voice.rs`), and the entry points of the app's MCP tool server (`--mcp-tools`), gateway (`--mcp-gateway`) and server launcher (`--mcp-env`). | `ar-agents`, `ar-claude`, `ar-codex`, `ar-orbs`, `ar-pty`, `ar-repo`, `ar-doc`, `ar-store`, `ar-syntax`, `ar-tasks`, `ar-tools`, `ar-voice` |

[`src/agents.rs`](../src/agents.rs) maps detected agents to adapters. The
views in [`src/ui/`](../src/ui) consume agent-neutral events and transcript items.
Claude-specific wire types stay in [`ar-claude`](../crates/ar-claude/src/wire.rs).

## Profiles and avatars

[`ar-profiles`](../crates/ar-profiles) returns an immediate profile snapshot and an
async channel for later snapshots. It reads effective Git configuration, disk
cache entries and GitHub data on background threads. Operator profiles use the
repo's Git name and email and enrich them with the account returned by
`gh api user`. The GitHub display name fills in an unset Git name. The library
uses the GitHub CLI's existing credentials.

History profiles preserve the name and email in each commit. When a repo has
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
it asks (`ProfileAction::Ask`, a `profile_request` for the operator in a repo, again now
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
first read named the git folder; it watches the shared refs too, so a branch moved anywhere,
checked out or not, reads again). A repo's `Folder` is kept while the repo is open; any other
(a worktree, a chat's own folder) only while a thread, panel or review holds it, and its watch
goes with it (`ui::files::Folders`). The same connector reads reviews (see Reviews, Git through
the connector). The `Folder` model follows its folder's entity through a
`Live` query, so the changes panel, the header's and message box's branch chips and the
commits list show what was read last at once, offline too.

A linked worktree's read also says whether it could be removed without losing anything (its
changes committed, its commits landed). Landed means in a base (the main branch or the branch
the main checkout is on, or their `origin/` copies) by ancestry, by patch equivalence
(`git cherry`: every commit cherry-picked or rebased), because merging it into the base would
change nothing, or because its whole change is one of the base's commits (patch id: squashed,
the base changed since over the same lines); or pushed ([`ar_repo::worktree`](../crates/ar-repo/src/worktree.rs)).
A thread deleted, or whose ticket is done or cancelled, is *settled*: its commits only need to be
on a branch (`Rule::Settled`). Ignored files (build output such as `target/`) never count.

Removing a thread's worktree is `GitAction::RemoveWorktree`: it records a `worktree_removal`
(pending) for the thread, with its branch, and queues an effect in the same transaction; the git
connector checks again, removes it (`git worktree remove`; its branch stays, and the app never
commits, rebases or deletes branches) and records what happened with the repo's folder read
again (`GitAction::Removed`): done, the threads that worked there are back in their repo's
folder (their `workspace` cleared); kept, why (`Kept`: so many uncommitted changes, commits not
landed, or commits on no branch); failed, the message. The user asks from a done thread (the
menu's Remove worktree, which needs it landed, or a kept worktree's Remove, confirmed, which
forces it). The app asks by itself (`How::Done`, `auto`) for a thread that is done, as the
workspace follows the threads and tasks (`ui::worktrees`): only for a worktree an agent made
(under `.claude/worktrees` or `.codex/worktrees`), once per time the thread is done, and again
when its ticket settles a worktree kept for unlanded commits. The connector carries an app's
removal out only while its thread is still done and no other thread that isn't works there
(`git_data::still_wanted`), and treats its work as settled if the ticket is done or cancelled by
then. A deleted chat's removal is queued in the deletion's own action. Each runner follows its
thread's `worktree_removal`: pending, it ends its idle session; done, it moves to the repo's
folder; kept, the chat shows "Worktree kept: …" with Open folder and Remove; failed, the user who
asked sees an error. When the thread's agent runs again, the runner makes the worktree again at
the same path from its branch (`worktree::restore`, `GitAction::Restored`).

The `worktrees` connector sweeps ([`ar_store::worktree_sweep`](../crates/ar-store/src/worktree_sweep.rs)):
on its own worker, at start and once a day for every repo, and for a repo when Clean up now in a repo's settings tab in Repos
asks (`SweepAction::Ask`, a `worktree_sweep` request). It lists each repo's
worktrees in the agents' folders and decides each with `verdict`: one a thread that isn't done
works in (running, paused or waiting) stays; one no thread owns stays while an agent holds its
lock (Claude Code's lock names its pid) or if git recorded a change in it in the last day; any
other goes if the safety rule allows (settled if its thread's ticket is). What it decides lands as
one `SweepAction::Swept`: `remove_worktree` effects for the git connector (with pending records
for their threads), kept records for done threads, and the repo's `worktree_summary` (the
worktrees left and the disk each takes), which Settings shows and which a removal updates. It
logs what it removes.

Repos' history panel follows the same path: a `git_history` entity per repo and file
([`ar_store::git_history`](../crates/ar-store/src/git_history.rs)), the commits read so far,
asked for a page at a time (`GitHistoryAction::Ask`, a `git_history_request`) and read by the git
connector, again when the repo's `HEAD` moves; what a commit changed there is `git_content`'s
`Commit` content, shown with the diff view. Its tabs are kept in the sidebar's UI state (`repo_tabs`).

What still runs outside the data layer, and why: the agents' sessions (the runner drives each
agent's CLI under the supervisor; that's what a thread is), the repository watcher (it watches
files and lists what git ignores, on its own thread), finding repos at the first run (it reads
the agents' history and git's main checkouts, off the UI thread), Settings > Storage's folder
sizes and Clear (the app's own folders, off the UI thread), and reading the repo's files for
the file tree, file views and diffs (the user's files, shown as they are). The updater (curl and
its script) isn't wired to the UI yet; when it is, it belongs in a connector's effect.

## Repos and agent sessions

Agent Hub suggests Git checkouts during setup. Opening a new folder through setup, the repo
picker or the command line checks for a Git worktree. A folder outside Git is added after the
operator confirms `git init` and it succeeds. Older saved folders keep their paths, chats and
settings and get the same offer when opened. Chats with **No repo** still use their own folder
under the app's data directory.

The thread runner passes one repo workflow section from `ar_tools::mcp::session_prompt` to both
Claude Code and Codex through `system_prompt`. Task workers, chats and bot sessions in Git get it.
Repo instructions come first. The section covers branches and worktrees, committed reviews,
rebasing before review and merge, squash-merging after approval and pushing only when asked.

## Processes

Agents and bots start what keeps running after their turn (dev servers, watchers, a local stack)
through the app, with the `process_*` tools, rather than as background shell jobs the user can't
see or stop. The app owns them: each runs in a pseudo-terminal of its own, as a child of the app,
leading a session and process group of its own ([`ar_pty::run`](../crates/ar-pty/src/run.rs)).

- **Records.** A process is a `process` entity (`p1`, `p2`… from the `process_counter`) in
  [`ar_store::processes`](../crates/ar-store/src/processes.rs): the thread that started it, its
  name, command, folder and environment, its status (starting, running, stopping, exited, failed),
  pid, exit code or signal, why it was stopped, when it started and ended, the local address it
  showed, and which start of it this is (`run`). `ProcessAction`s change them: `Start`, `Restart`
  and `Stop` (the operator, the app, any bot, and the agent of the process's thread) are written
  first and queue a `process_start` or `process_stop` effect (`{id, run}`) for the `processes`
  connector; `Started`, `Failed`, `Url` and `Exited` are the connector's alone, and what it says
  of an earlier run is ignored.
- **The connector** ([`src/processes.rs`](../src/processes.rs)) carries a start out only while
  that run is still starting (a stop before it started ends it at once), spawning it through
  `sh -c` (`cmd /C` on Windows) in its folder with `TERM=xterm-256color`. Its output is appended to
  `processes/<id>.log` in the data folder; the first local address in it (`localhost`,
  `127.0.0.1`, `0.0.0.0` or `[::]` as `localhost`) is recorded. A stop sends SIGTERM to the group
  and SIGKILL to what's left after 5 seconds (`taskkill /T`, then `/F`, on Windows); when a process
  ends by itself, what it left in its group is killed. Its end is recorded with its exit code or
  signal.
- **Lifecycle.** Marking a thread done (`MarkDone`, `SetState` or `Save` with the done state) or
  deleting it stops its processes in the same action (`processes::stop_thread`). As the app quits
  it records every live process as stopped by that (`ProcessAction::AppQuit`), stops them all (3
  seconds' grace) and says how many in a desktop notification; nothing is kept across restarts. At
  start the same action marks what a run that ended without quitting left, and the processes ended
  over 7 days ago go, with the logs not written to for 7 days. A worktree a live process runs in
  isn't removed by the app (`git_data::still_wanted`), and a removal waits (retried) while the
  processes there are stopping.
- **Views.** A thread's right panel lists its processes under its files (a bot's thread, which has
  no files, lists them under its Upcoming in the column beside it), following the entities: a dot
  for where each stands, how long it has run, its address (which opens in the browser), Stop and
  Restart
  ([`ui::processes`](../src/ui/processes.rs)). A row opens it in the conversation's place, as a
  terminal attached to it (see Terminals): the log file read as it grows (the last 2 MB at first,
  20,000 lines of scrollback) at the view's size, which becomes its PTY's, with the full command,
  copy and search. What's typed there goes to its PTY (`ar_pty::run::write`), so Ctrl+C
  interrupts it. Log lines stay in files, never in the database.

## Terminals

The user opens shells in the app: with Ctrl+` (the `toggle_terminal` shortcut, in the folder or
worktree of the thread on screen, else the repo open in Repos, else the open repo), or with a
right panel's terminal button (in that panel's folder). Each is a tab of the panel below the main
area ([`ui::terminal`](../src/ui/terminal/mod.rs)); a process (above) opens in the same view.

- **Sessions** ([`ar_pty::session`](../crates/ar-pty/src/session.rs)) run the user's shell
  (`$SHELL`, `%COMSPEC%`) in a PTY of their own, leading a session and process group, with
  `TERM=xterm-256color` and `COLORTERM=truecolor`. They're UI state only: no entity, no log, nothing
  kept across restarts. Closing a tab (or the shell exiting, which closes it) drops the session,
  which sends SIGHUP to its group; as the app quits, every shell is hung up
  (`session::hang_up_all`).
- **The screen** ([`ar_pty::terminal`](../crates/ar-pty/src/terminal.rs)) is `alacritty_terminal`'s
  parser and grid (Apache-2.0): ANSI and 256/true colours, the alternate screen, a scrollback
  (10,000 lines for a shell), selection, literal search and the answers to the program's questions
  (written back to it, but not for a process's log replayed from before the view attached).
- **The view** ([`ui::terminal::view`](../src/ui/terminal/view.rs)) draws the cells in a canvas as
  Zed's terminal does: a rectangle per run of one background, the text in runs of one style shaped
  to the cell width (`force_width`), then the cursor, in the theme's colours and monospace font.
  It fits the terminal to its size. Keys go through `ar_pty::keys` (xterm's encoding); the app's
  shortcuts a program reads (Escape, Ctrl+letter, Alt+key) are bound to `NoAction` in the
  `Terminal` key context so they reach it, all but Ctrl+`. The mouse selects (double click a word,
  triple a line), the wheel scrolls the scrollback (or sends arrows on the alternate screen),
  Ctrl+Shift+C and Ctrl+Shift+V copy and paste (bracketed when the program asks). Its visible
  lines are labels for screen readers and the UI checks.

## Reviews

A review is an entity of its own, like a pull request, never a task: a `CodeReview` (kind
`review`, numbered from the `review_counter` entity and shown as `CR-1`, `CR-2`…; see Ticket and
review keys below) in
[`ar_tasks::review`](../crates/ar-tasks/src/review.rs). It's on the ticket whose work it
reviews (`ReviewOn::Ticket`), or, for work on no ticket, on the thread that asked for it
(`ReviewOn::Thread`). It keeps its `reviewers`, whom it waits on (see Reviewers and answers below), the thread that asked
(which hears the answers), its status (open, closed, cancelled) and its `ReviewRequest`
(snapshot, threads, timeline, answer). It never shows on the board or in the task list.

A ticket has one open review at a time, and the review drives it: `Op::RequestReview` moves
the ticket to In review, an answer requesting changes moves it back to In development, and its
work landing on the base branch makes it Done. A request while the ticket's review is open (or
approved and not merged yet) updates that review in place: same id, the new summary and
comparison snapshot, and it waits on its reviewer again. A ticket whose review is over gets a
new one; the ticket's page shows the current one in its Review row and folds the ones before
under "Earlier reviews". Cancelling a ticket cancels its open review; deleting it hides its
reviews, which come back with it or go when it's deleted forever. Every role sees every
review, as it does every ticket.

- **State.** `waiting_on` (reviewer or author), `answer` (the last verdict) and `merged` give
  the `ReviewState`: review requested, changes requested, approved, merged, closed, cancelled.
  `Op::Answer` with `ChangesRequested` or `Commented` keeps the review open; `Approved`,
  `Closed` and cancelling end it. Only a review that waits on the operator is highlighted in
  the UI; changes requested, with the agent working, is neutral.
- **Comments.** A comment on the review's conversation, as on a pull request's, is a
  `ReviewChange::Comment` in its timeline: posted at once, by the operator from the Overview's
  comment box or by anyone with `review_comment` naming no thread or file, on an open review or
  one that's over (not a cancelled one). It isn't a thread: nothing replies in it or resolves it,
  and it's answered with another comment. It reaches the review's author (the thread that asked,
  as a message, as answers do), its reviewers, and its ticket's assignee, watchers and the
  threads watching it, never whoever wrote it; the operator gets a desktop notification ("New
  comment"). The data migration `2026_12_09_general_comments_as_comments` made the threads on
  the review as a whole that were such comments (started by `review_comment`, or by an Overview
  comment sent as an answer without a verdict that carried nothing else) comments, one for each
  thing said in them.
- **Threads.** Comments on code are `CommentThread`s, numbered per review from 1, on a line or a
  range of lines of a file, or on a file, each with the lines it was written on. A round's
  general comments are threads on the whole review. Its summary appears on the timeline.
  Draft comments (`review_draft`) become threads or replies when the round is submitted.
  Either side replies and resolves (`Op::ReviewComment`: the thread cards
  of the review screen, the `review_comment` tool); a reply to a resolved thread reopens it,
  which is the only way to reopen one. An update marks a thread
  `outdated` when its lines no longer read as they did (`RequestReview::texts` has the files as
  they are now); it stays, folded, with the code it was written on. Resolved threads fold too.
- **Timeline.** What happens is a `ReviewEvent` in `timeline`: asked, asked again after an
  update (with the files that changed since), comments, every answer, threads started,
  resolved and reopened by a reply, merged, cancelled. As on a pull request, pushing commits is
  apart from saying something: what an update's `request_review` says is a comment of its own
  by its author right after the event (the data migration
  `2026_12_09_update_summaries_as_comments` split the updates that kept it inside them). The
  Overview tab of the review screen is one stream in order of time, as a pull request's
  conversation: the commits of the snapshot (with their authors, kept when it's taken; faces
  from the profile connector) as rows pushed together, events as small rows on its line,
  comments and answers with a message as cards, and the threads an answer started under it,
  those on files as compact cards that open them in Files, with the comment box at the end. A
  commit's subject opens what it changed alone in Files. The Files tab shows the diff with the
  threads under their lines.
- **What it shows.** An open review compares the current head of the author's branch
  with its merge-base against the local branch its approval squashes into, as in a GitHub
  pull request. One function gives that branch (`Repo::review_base_branch`), for the
  comparison, the merge check and the landing check alike. The author gives `target` in the
  first `request_review`, either a local branch or a remote-tracking name such as `origin/main`
  that resolves to local `main`. Updates can omit `target` and keep the original local branch. A
  local branch strictly behind its remote-tracking branch is still what the review compares with; the header says so
  ("main is 3 commits behind origin/main", `Repo::behind`), and the app never fetches or
  moves it. The header shows where the work lands as two branch chips, `main ← work`, each
  copying its name. The comparison uses local Git refs and committed
  content. The review screen follows those refs as they move. Each request records the target
  tip, merge base and head commit IDs in its timeline event, with the time of the request.
  The Overview shows its short head ID and `review_get` lists the full record. Older requests
  with no recorded version have no IDs on their events. The latest `ReviewSnapshot` keeps file
  blob IDs and commits for the timeline and comment anchors. The app keeps that snapshot's head
  alive at `refs/agent-hub/reviews/<id>/head`. Viewed marks are by blob ID.
- **Git, through the connector.** The review screen, the ticket's Review row, hover cards and
  the board read reviews from the local store only, and no review view or review or task tool
  runs git: the `git` connector is the only caller
  ([`ar_tasks::review_git`](../crates/ar-tasks/src/review_git.rs), run from
  [`src/connectors.rs`](../src/connectors.rs)). What reviews need of git is a `review_git`
  entity per review in hub.db: the head and base refs with their commits, the range shown
  (the pinned merge-base and the head), how far the base is behind its remote, the changed files
  with their stats and blob IDs, the commits, where the threads on lines are now when the branch
  moved since the request, whether merging it would conflict (with the files), the commit that landed the work, and the last error. Big content
  stays out of hub.db: diffs and blobs are fetched through the connector on demand, read-only,
  and cached by commit or blob ID under the cache folder
  ([`ar_store::git_content`](../crates/ar-store/src/git_content.rs): a view applies
  `GitContentAction::Ask`, a `git_content_request`, and reads the cache when the request is
  gone; kept 30 days). The connector reads a review when asked (`ReviewGitAction::Ask`, a
  `review_git_request`: on `request_review`, and when the review screen opens), with a folder
  whose repository changed (the watcher sees refs move in the main checkout and linked
  worktrees alike), and every minute for every open or approved, unmerged review, writing
  only what changed. While a review is on screen (`connectors::OnScreen`), the connector
  also compares its branches' tips every 2 seconds, for moves no watcher sees (a repository
  not open, or no inotify instances left); that writes nothing unless one moved. The first such pass fills the data of reviews from before. While a
  request waits, the screen shows "Updating…" over what it read last, never an empty screen.
  `request_review` records the request (with the folder and target to pin, `PinAsk`; with `repo` and
  `branch` the folder is the repo and the head is that branch's ref, whatever is checked out, kept in
  `PinState::branch` so updates keep it) and
  answers at once with the review's id, saying the diff is being pinned; the connector pins
  it (`ReviewGitAction::Pinned`, which applies `Op::ReviewPinned`: the snapshot, the request's
  version, the threads started before the request followed to it, the files the update
  changed), or tells the agent why it couldn't (`PinFailed`, which applies `Op::ReviewPinFailed`
  and sends a message to its thread). A new review that names no target is refused with the
  repository's local branches, as the folder's last read lists them (`GitState::branches`).
  Each request that asks for a pin is numbered (`ReviewRequest::pin`, a `PinState`, and
  `PinAsk::ask`): a result applies only to the request it was asked for, so a stale one (the
  agent asked again meanwhile) is dropped and the newest fills its own timeline event. Until the
  pin of the last request lands the review is unpinned: it can't be approved or merged, from the
  screen, a card or a tool (the rules refuse `Verdict::Approved`, `Verdict::Merge` and
  `Op::ReviewMerged` with a message saying so, and the screen shows "Pinning the diff…" with
  Approve and Merge disabled). Its merge can't be reported either: `report_merge` and
  `report_work_merge` (for its ticket) refuse at once, saying why
  (`ReviewRequest::unpinned_merge_reason`, `Tasks::work_merge_refusal`); a claim recorded
  before its author asked again waits to be checked against the branches pinned then. A failed
  pin keeps it unpinned, showing why, until its author asks again, with the target it names
  then (or the one asked for before); a claim waiting on it is rejected with that reason.
- **Merging.** The git connector checks the live target and head commits with
  [`git merge-tree --write-tree`](https://git-scm.com/docs/git-merge-tree), using a temporary
  object store, as it reads the review (`ReviewGit::conflicts`). When either tip moves it checks again. The Overview lists conflicting files
  and disables Merge while conflicts remain. Resolving them is the agent's job.
  Approving work on a branch of its own doesn't finish the ticket yet: the answer
  the agent gets (`sync::merge_instructions`) tells it to squash-merge the branch into its base
  as one commit (no merge commit, no push) and to report the commit with `review_answer`
  (`verdict: "merged"`). The app records the claim (`report_merge` in
  [`src/ui/review/mod.rs`](../src/ui/review/mod.rs): a `merge_claim`); the git connector
  checks that the commit is on the target and matches a squash of the pinned head branch
  (`review_git::check`) and writes what it found, and the app, following that data, settles the
  claim (`review_git::SettleClaim`), which applies `Op::ReviewMerged` in the same write: the
  review is over, the ticket done, and the timeline says "Merged as <short id>: <subject>". A
  claim checked while the app was closed is settled when it starts. Each claim has an id of its
  own, so a corrected claim about the same work is checked and answered apart. When Agent Hub saw the merge on the base branch first and closed the review itself, the agent's word is still claimed and checked against the pinned branches, and a claim of the same commit settles as gone through. The tool call
  waits for that check without holding the UI (its answer is parked by claim id,
  `WorkspaceView::merge_answers`) and answers with the outcome; past 8
  seconds (the tool server waits 10) it says the check goes on, and a claim that doesn't hold
  then reaches the agent as a message. When the branch doesn't apply, the agent doesn't merge: it rebases,
  commits and calls `request_review` again, which voids the approval, so the reviewer sees the
  resolution first. "Merge" on the review screen (`Verdict::Merge`) asks for
  the same without a review. A ticket has no Merge of its own: when the user tells its agent to skip the
  review, the agent merges where they say and finishes the ticket with `task_complete` (an outcome, or the
  squash commit of its worktree branch, claimed and verified the same way, `report_work_merge`). When the thread that asked is gone, the app starts one in the
  repo for the ticket's agent to do the merge.
- **Following the branch.** Each read of a review by the git connector checks whether its
  head is in its target branch, or a commit with the same change is (`pinned::branch_landed`,
  by ancestry or patch ID), and stores that commit (`landed`). The app follows the
  `review_git` data (`follow_review_git`, no poll of its own): a review whose work landed
  closes as merged with that commit, whoever merged it.
- **Reviewers and answers.** A review waits on its `reviewers` (`Reviewer`: a party, who
  added them and their note). The first comes from where the work came from, never from its
  author (`Run::first_reviewer`): the assignee of the ticket it's on; for a review on a
  thread, whoever started the thread (its first participant: the operator for their chats, a
  bot for its threads). A review whose author would be its own first reviewer (a bot asking
  about its own ticket) waits on the operator. An agent working a bot's ticket has no
  `request_review` (`Tasks::works_for_bot`; its session has the `worker` tool role, and the
  core refuses the call): it finishes with `task_complete`, and the bot opens the review of
  the ticket's work with `request_review` and `ticket`, so the bot is the requester and hears
  the operator's answers and comments through the usual routing. Whoever asks again becomes
  the requester. `request_review` has no reviewer to
  pick. Anyone but the author (`CodeReview::is_author`: who asked, or the agent of the thread
  that asked or works on its ticket) adds reviewers while it's open (`Op::AddReviewer`: the
  `review_add_reviewer` tool, and Add reviewer on the review screen's Overview); it then waits
  on them too, the timeline says so, an added bot hears it with the note, and an added
  operator finds it in To review, Waiting on me and `review_list`'s `pending_for_operator`. Reviewers
  only say whom a review waits on and who hears of it: any bot can comment, request changes
  or approve any review. A conversation
  agent records an answer the user gave in that conversation with `review_answer` (`approve`,
  `request_changes`, `close`), quoting the user's words in `note`. The timeline says
  "Approved by you in chat (recorded by <agent>)".
- **Pending reviews.** A comment on a line, range or file always joins the pending round, as
  do replies in existing threads. The review screen has one answer button: **Approve** with
  nothing pending, **Request changes · N** with N pending, each sending the round at once with
  no dialog. A comment in the Overview box posts immediately as a plain conversation comment.
  The `Commented` verdict and a draft's summary and overall text stay in the data layer for
  agents and old drafts; the UI doesn't offer them. Drafts are local and survive a restart.
- **Who hears what.** A submitted round goes to the author in one turn, with the verdict,
  summary and comments by thread number, file and line. The action records the review and
  queues the delivery in the same transaction. The review delivery connector acknowledges
  the outbox effect as it writes the local inbox item. The runner moves the inbox item into
  its durable queue or notice batch before sending. Reviewer tool comments reach the
  author after 20 quiet seconds, with a two-minute cap. A bot hears when a review is ready
  or updated, and hears the note when added. Conversation comments also reach the review's
  other participants and watchers. Author replies still reach reviewers, including a
  desktop notification to the operator unless the review is on screen.

Reviews were tasks (a subtask of kind `review`, and before that one follow-up task a round).
The data migration `2026_12_08_reviews_as_their_own_entities` makes each of them, or each
follow-up chain, one review entity, numbered in order of creation, with the task ids it had as
`aliases`: "Review t71" in a chat, a link, `review_get t71` and the ticket's history still name
it (`ReviewRef`), and `task_get t71` points to it. Their comments become threads (resolved where
a later round no longer carried them, outdated otherwise) and their answers timeline events; a
ticket keeps its newest open review open and the others are cancelled; drafts and history
causes are re-keyed to the new ids, and the review tasks are removed, freeing their ids in the
task list. The data migration `2026_12_08_reviews_as_branch_pairs` gives unsnapshotted reviews the requester's head
branch, the default target and an initial committed comparison. A head already on its
target has an empty compare. `2026_12_09_reviews_merge_into_local_branches` turns a stored
remote-tracking base (`origin/main`, the default before) into the local branch it merges into.


## Sessions and message delivery

1. [`WorkspaceView`](../src/ui/workspace.rs) owns the running threads and subscribes
   to their events. A [`ThreadRunner`](../src/runner.rs) owns a thread's session,
   transcript, current workspace, permission policy and delivery queue.
   The chat view observes the runner. Task starts can create or load runners
   without opening a chat view.
2. The first message starts a session through the selected adapter. A saved session ID
   lets the adapter resume the conversation. The runner passes model and effort selections
   when the thread has them. Otherwise the agent uses its own defaults. The runner also
   supplies the MCP servers (see [MCP servers](#mcp-servers)) and the thread's scratch directory.
   A new session can ask Claude Code to create a worktree. The runner follows
   workspace changes and the file viewer uses that folder.
3. [`Session`](../crates/ar-agents/src/lib.rs) handles process I/O. The Claude adapter
   launches `claude -p` with stream-JSON input and output and decodes output into
   neutral events. The runner applies them to the transcript and emits changes for
   chat rendering and persistence. Shared repo rules can auto-answer matching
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
   the task's executing thread. For example, a task moves into development when its
   agent starts working, and is marked idle when the agent stops without completing
   it. The app carries out effects from task changes, including stopping a turn,
   marking a thread done and queuing a task comment for its agent.

   A ticket's finished work goes to its assignee (see [Tickets' people](#tickets-people)):
   when its agent completes it, it's In review and waits on the assignee (in the
   operator's Waiting on me, or in the bot's notices, such as Hubie's for its worker
   tickets), and its watchers hear it. Work no agent does on someone's behalf is done
   once completed. That's routing, not approval or a permission: anyone (the operator, a
   bot or an agent) may set any status on any ticket, done included, as in Linear, so a
   bot finishes its worker's ticket once it has verified the work. A ticket's status is
   usually its owner's to move, though: its assignee's (the operator's when it has
   none), or the agent's working on it for them. Anyone may still move it when it makes
   sense, such as whoever answers a Blocked ticket's question moving it back. The bot
   prompt and the `task_update` and `task_complete` descriptions say so. Nothing moves a
   ticket on its own but the code review integration and its own worker's lifecycle.
   That's guidance only; nothing refuses a move.
   There's no ticket approval, only the code review below. The operator answers an In review ticket in its comments: an operator
   comment on it is delivered to the executing thread (`Effect::AnswerComment`), waking
   it if idle, with a hint to answer with `task_comment`, or to do more and complete it
   again. The turn the comment starts counts as `ThreadEvent::Corresponding`, as a
   message from another thread does, so the ticket stays in review while its agent
   answers; the user's messages and other task messages (such as a review's answer)
   start one with `Running`, which moves it back into development.

The [session supervisor](../crates/ar-agents/src/supervisor.rs) tracks each agent
process. Shutdown closes agent input and then stops remaining process groups on Unix
or process trees on Windows. Crash recovery checks recorded PIDs against their
programs on Linux before reaping them.

An agent's message can carry cards: a fenced `agent-hub-cards` block the chat draws as a widget,
bound to the tickets and reviews it names when it's drawn. The format, and how its actions go
through the app's own operations, are in [Cards in messages](message-cards.md).

### Chat names

A thread's title comes with its source (`ThreadMeta::title_source`): `first_line` (the first line of its first
message, cut at 60 characters, which `ThreadRunner::meta` recomputes until something names it), `auto`, `person` or
`agent`. Every change of name is `ThreadAction::Rename { id, title, source }`, which cleans the title (one line, at
most 80 characters; an empty one is refused) and holds the rules for every caller: a person's or an agent's name
always wins; `auto` only names a thread whose source is still `first_line`, so it happens once and never after a
rename. `ThreadAction::Save` from a runner that hasn't heard of a better name keeps the stored one. The conversations
list and History search read the title from the data, so a new name shows in both at once; the runner takes a name
given elsewhere through `WorkspaceView::rename_thread` and its follow of the threads.

After a chat's first turn ends without error, `ThreadRunner::name_after_first_turn` asks for the automatic name if the
chat is a user's own or a bot's with the user, isn't a ticket's, has exactly one message and a reply, and is still
named by its first line. The request is `Adapter::name_chat` on the chat's agent: one supervised CLI run in an empty
temporary folder, on a small model with no tools, no MCP servers and no session kept (Claude Code: `claude -p --model
haiku --tools "" --strict-mcp-config --no-session-persistence`; Codex: `codex exec --ephemeral` with `mcp_servers={}`
at low effort, since app-server generates no names), whose answer `ar_agents::title::clean` turns into a title or
drops. It is not a thread, a turn or an item. A failure or timeout is logged and leaves the first line; the chat is
not asked again, since a later turn or restart no longer holds exactly the first turn.

### A bot's fresh sessions

A bot's thread is one conversation over many sessions. When its session's context exceeds 150,000 tokens
or the session is a week old (`ar_store::bots::needs_rollover`), the runner has the bot hand
over to a fresh one (`ThreadRunner::hand_over_if_due`), out of sight:

1. After a successful turn, the runner briefly holds delivery while it waits for the context
   report. It can start a handoff between turns, with no background work running and no failed
   or stopped turn holding the queue (`Delivery::is_between_turns`). Queued messages, including
   batches of notices, wait for the fresh session.
2. The runner reserves the session (`Delivery::reserve`) and sends `HANDOFF_REQUEST` itself: the
   bot brings its memory files up to date and replies with the first message of its next
   session. That turn is followed in a transcript of its own (`Handoff`), so neither the request
   nor the reply joins the conversation, is saved with it or reaches the thread's task and
   watchers; what the turn asks permission for is refused. The thread shows as working
   (`Activity::HandingOver`), its saved state stays idle, and what's delivered meanwhile (the
   user's messages, task notices, automations) waits in the queue without being held.
3. When the turn ends, the runner ends the session, forgets its id, keeps the handoff as the
   bot's `checkpoint.md`, and records a hidden `Item::FreshSession` with the bot's name and
   handoff. The fresh session starts at once with the handoff as its first message
   (`handoff_prompt`, a hidden `Origin::Handoff` message), ahead of what waited.
4. Stop, or the agent's usage limit refusing the turn, puts the handoff off: the session stays,
   what waited goes to it, and it hands over after a later turn. Any other failure falls back to
   a fresh session that starts with the next message, from the bot's memory and its last
   handoff (in the system prompt).

A runner follows one session at a time by a count (`listening`): the events of a session it
ended, its exit included, are never heard, even those already waiting when it ended.

### A bot's side threads

A bot's main thread is its conversation with the user. The exchanges about a ticket (a worker's
question or permission, a plan that's ready, a review waiting on the bot, a status change, a
blocked ticket's answer, the ticket's outcome) go to a **side thread** of the bot instead, one per
ticket, so the user isn't interrupted and the main thread's context doesn't grow with each of them.

- **Record.** `ar_store::bot_side::SideThread`, the `bot_side_thread` entity keyed `<bot>:<ticket key>`,
  changed by `SideAction` (`Open` is idempotent and takes an ended thread up again, `End` marks it
  ended, `Forget` goes with the bot). No table of its own: it is a small keyed entity like `bot`, so
  no data migration is needed; `Bot` gained `side_threads` (default on) and `side_model` (default none,
  meaning the agent's ticket default, Sonnet for Claude Code) with serde defaults.
- **Routing.** Every notice for a bot comes through `WorkspaceView::route_bot_notice(bot, ticket,
  notice)`, which asks the pure `bot_routing::route`: a notice about a ticket goes to that ticket's
  side thread (made on first need, reused for the ticket's life); what isn't about a ticket
  (the user's messages, automations, scripts and `agent-hub notify`, handoffs) goes to the main thread,
  as does the first "you were assigned" notice (the bot first hears of new work in main), the news of a
  ticket that is closed without a side thread, and everything when the bot's setting is off. Callers
  that know the ticket pass it: task statuses, comments and messages, reviews (through the review's
  ticket), worker requests (`requests.rs`), watched-thread notices, pause notices, batched review
  feedback. A worker's `thread_send` to its bot reaches its ticket's side thread
  (`to_side_thread`).
- **Same identity.** A side thread is a thread in the bot's home, run as the bot (`BotLink` with
  `side: Some(SideOf)`): the same instructions, memory and tools, plus `side_prompt` (never ask the
  user; hand back with `report_to_main`; read the main thread with `thread_read`; take the repo lock to land;
  append to the log, only main rewrites PRIORITIES-style state: a convention, not enforced). Its model is
  `Bot::side_model` or the agent's ticket default. It has no rollover or handoffs (`BotLink` skips them
  for a side thread) and is started by the bot, so it has no operator participant: it never shows as
  needing the user, and its own requests go to the main thread. Decisions on workers
  (`thread_answer`, `thread_permit`) work from a side thread: it acts as the bot (`bot_of_any_thread`).
- **Ending.** When a ticket's `BotStatus` notice says done or cancelled, the side thread hears it and
  its record ends; it stays readable, and a reopened ticket gets the same thread back.
- **Hand-back and the way down.** `report_to_main { message, needs_user }` (bot role, refused from the main
  thread) queues the message on the bot's main thread as a notice from the ticket's side thread (group
  `side:<ticket>`, so reports batch). The main thread reaches a side thread with `thread_send` by its id
  (`thread_list` shows each with its ticket); it can read it with `thread_read`.
- **Landing.** Two side threads must not merge into the same repo's main at once, so landing is
  serialised by a per-repo lock (`ar_store::repo_lock`, tools `repo_lock` / `repo_unlock`, bot role):
  an exclusively created file under the data folder's `locks/` naming the holding thread and the time.
  Asking again while holding renews it; a lock older than 30 minutes is taken as abandoned. A refused
  call says who holds it and the bot waits and retries. Git doesn't enforce it.
- **Sidebar.** Side threads show under the bot with its task threads, folded (the bot's toggle), a row
  each (`Row::Side`), the ticket as its label, no needs-you mark; those of ended tickets dim and only
  the last few show.

### Continuing a thread with another agent

A thread can go on with another agent, or with another model of the same one, in place
(`ThreadRunner::continue_with`): from the banner of a thread paused by a usage limit, from
"Continue with…" in the thread's menu (the picker in
[`src/ui/continue_with.rs`](../src/ui/continue_with.rs), which shows what each agent can still
take, from the usage book) or with the `thread_continue_with` tool. It's refused during a
turn, before the thread's first message, on a thread marked done, on a thread someone paused
(`task_pause`: it waits to be resumed, and another agent doesn't go on in its place), and for
an agent that isn't on or a model it doesn't have.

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

When the new agent's session can't be started (its CLI fails to launch), the thread goes back
to what it was (`ThreadRunner::hand_back`): its agent, model, folder and session id, so a later
turn resumes the old session, and its pause, waiting for the limit again with what waited
held. The mark goes, the launch error stays in the conversation, and `continue_with` fails, so
the ticket doesn't follow; at a usage limit, a comment on the ticket says why it didn't move.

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
attention. The operator also hears when their ticket's agent stops without completing it,
and, for the tickets they watch, status changes and others' comments
(`Effect::NotifyOperator`), unless the ticket now waits on them and so had its own. For a bot assignee, a direct reply from the worker
takes the place of the stop notice when the reply reached that bot's thread. A notification
opens the thread or ticket. Restoring
where the app left off does not repeat existing notifications.

### Tickets' people

A ticket's people are parties ([`ar_tasks::Party`](../crates/ar-tasks/src/model.rs)): a person
or a bot, each by id. People are `person` entities in `hub.db`
([`ar_tasks::people`](../crates/ar-tasks/src/people.rs)) with a name, an optional avatar and
email, and their id in each other tracker (`external`, by source). The operator is the person
`operator`, built in and shown as their profile in the open repo; people brought in from
another tracker join them.

- **Assignee**: one party, or nobody (`Assignee`). The ticket's agent works on their behalf,
  and its finished work waits on them in review.
- **Watchers**: any number of parties. They hear its status changes and the comments others
  make: the operator as notifications, a bot as notices in its thread. The operator watches the
  work they make or are given, and the ticket page's sidebar shows the watchers under Watching,
  with a picker to add and remove people and bots (`Op::SetWatcher`). A bot's `watch: true`
  adds it (`Op::SetWatch`).
- **Threads watching** (`watching_threads`): task threads coordinating work that asked to hear
  about a ticket. An internal subscription, apart from the people, not shown; they hear status
  changes and the operator's comments.
- **Creator**: `created_by`, the actor who made it (a person, a bot, an agent's thread or the
  app; `Actor::party` gives the party behind it).
- **External reference**: `external`, the ticket it mirrors in another tracker (its source,
  such as `linear`, its id there and its URL).

Tasks from before people had an operator assignee of its own type (`{"type": "operator"}`), a
`review` saying who finished work went to and a watcher list mixing bots and threads. The data
migration `2026_12_08_tickets_have_people` rewrites them (with `legacy::upgrade_people`): the
operator becomes the operator person, bots stay bots and threads move to `watching_threads`; a
`review` party other than the assignee becomes a watcher, so no one who heard of the work stops
hearing; and the operator watches the work they made or are assigned. Reading an old row on its
own still works: the operator's old type reads as the operator person.

#### Mapping Linear

A later Linear integration syncs issues into tickets in the background (see [Local
first](#local-first)); nothing syncs yet. The design, with the full mapping, is in
[Integrations](integrations.md#3-mapping), which replaces `external` with a `remote`. Linear's
fields map onto ours one to one:

| Linear issue | Ticket |
| --- | --- |
| assignee | `assignee` (a person with `external.linear` set to the Linear user's id) |
| subscribers | `watchers` |
| creator | `created_by` |
| state | `status` (by the state's type: backlog, unstarted, started, completed, canceled; a started state named Planning is Planning, one named for review is In review, other started states are In development). Planning is sent as the team's Planning state, or its first started state when it has none (`StateMap::merge`, then pushed with the ticket's other edits like any status: the push keeps a Planning ticket in Planning when Linear shows the state it was sent as). The `linear_planning_state` migration maps the Planning state of maps kept before the status existed |
| priority | `priority` (urgent, high, medium as normal, low; no priority as normal) |
| parent | `parent` |
| relations (blocked by) | `blocked_by` |
| identifier, id and URL | `external` (`source: "linear"`) |

### Requests a thread waits on

What a thread's agent waits on (a question or permission request: a tool call
whose status is `Asking`) goes to its participants ([`ui::requests`](../src/ui/requests.rs),
`participants::asked_of`). A thread working for a bot without the operator asks the bot: the
app delivers the request into the bot's thread as a message (`Origin::Worker`, waking it,
`ar_tools::threads::forwarded`: the thread, its task, the questions with their options, the
tool and its input, and the request id) and notes it on the worker's runner
(`ThreadRunner::route`). Such a request shows "Waiting on <bot>" in the worker, doesn't count
toward the bot's "Needs you" (`ThreadRunner::asks_operator`) and sends no desktop notification;
threads watching the worker hear of it as usual, but for the bot. When the bot can't take it
(deleted, or its agent isn't enabled), and in any thread with the operator, the request asks
the operator and notifies them.

The bot decides with `thread_answer` or `thread_permit`, or asks the operator in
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
| `set_steps` | Replaces the thread's displayed progress checklist with the supplied steps (not a ticket's Plan: see `task_plan`). |
| `task_get`, `task_list` | Read tasks, of every repo, as everyone in a Linear workspace sees all its issues; `task_get` lists a task's files by their paths. |
| `settings_get`, `settings_set` | Read the settings the Settings page lists (`settings_get`: every one with its id, tab, label, description, kind, value, default and what it allows, or one by `id`, or those a `search` of words finds) and change one (`settings_set`, as the caller's actor through `Store::set_as`, validated by the setting's kind exactly as the page does, with an error that says what the setting allows). A key (`Kind::Secret`) has no value in any answer and `settings_set` refuses it before looking at the value; buttons, versions and the agent switches are listed but not settable. Every role. |
| `integration_list`, `integration_get`, `integration_update` | Read the connections of Linear and GitHub (whether on, account, `authorized_by`, status, last sync, error, Linear's teams with each team's status map in both directions, GitHub's pull request scope and each repo's `repo_sync`), built from named fields so no key or token can be in an answer; and do what the Manage dialog does: `set_team`, `set_state_in`, `set_state_out`, `set_pull_requests`, `set_repo`, `sync_now`, `disconnect`. The actions go through `Hub::apply` as the caller's actor (`ConnectionAction` accepts agents and bots for these, never `TokenSaved` or `Refresh`), so the Settings page and dialog update live; `sync_now` and `disconnect` go through `crate::integrations` (the keyring and the GitHub CLI's use are the app's). A service that isn't on is the user's to enable: the error says to enter the key in Settings › Integrations. Every role. A change made through either pair of tools (`src/ui/app_tools.rs`) shows as a toast naming who ("Hubie changed the Linear status map") and goes in the log with the thread and the setting's id or the action, never a value. |
| `project_update_post`, `project_update_edit`, `project_update_list`, `project_update_delete` | Post, change, list (newest first) or delete a project's written updates, each with a health (`on_track`, `at_risk`, `off_track`); the latest update's health is the project's, which `project_list` and `project_get` show (`project_get` with the update). Any role may edit or delete any update. See [Projects](#projects). |
| `project_list`, `project_get`, `project_create`, `project_update` | List projects (a line each, with their ticket counts and health), read one with its tickets and latest update, make one, or change one's fields or archive it. A project is named by its name or id (`P-3`); `task_create`, `task_update` and `task_list` take it as `project` (`null` on update takes the ticket out of it). See [Projects](#projects). |
| `task_create`, `task_update`, `task_assign`, `task_comment`, `task_complete`, `task_attach` | Create, update or assign a task, comment, report an outcome for review, or link a thread. They name a repo by its folder in `repo`. `task_create` takes `host: "linear"` with a `team` to create the ticket in Linear; on a Linear ticket `task_assign` to a bot makes it the ticket's delegate (Linear keeps the operator as the assignee). Any role can move a ticket across repos, reopen it or mark it done. An agent’s new task defaults to its own repo. A bot’s new task has no repo unless it names one. `watch: true` subscribes the calling bot or task thread. The deprecated `review` on `task_create` adds that party as a watcher. |
| `task_plan` | Reads a task's [Plan](#plans) (its current version, or the one asked for, with the list of versions), writes a new version (`plan`; approved when its assignee or the operator writes it, proposed otherwise: a ticket's planner writes its versions this way), or approves or sends back the proposed version (`decision`, with a `note`), which only its owner (assignee, or the operator) may: approving a plan being made moves the ticket to To do, and sending it back returns it to Planning with the note for its planner. `task_create` takes `plan` too, and `task_create` and `task_update` take `planner` (`claude`, or `null` for Settings' planner) and `planner_model`. |
| `task_add_file` | Copies a file (a path, relative to the caller's repo) into a task's files, on its own or with a comment that embeds it; the answer gives the Markdown that embeds it. `task_create`'s and `task_update`'s purpose, `task_update`'s comment (with a status change or without) and `task_comment`'s text do the same for each Markdown image or link to a local file (`FileStore::upload`), rewriting it to the stored file in place; a link to a missing file fails the call with nothing changed. |
| `task_delete`, `task_restore` | Delete a task (optionally with its subtasks) or bring a deleted one back, with the subtasks deleted with it when asked. Tasks that waited for a deleted task no longer do. |
| `request_review` | Asks for a review of the caller's committed work, as a pull request: opens its ticket's review (or, with no ticket, one on the calling thread), or updates the one already open (same id); a bot gives `ticket` for the work an agent did for it, which an agent working for a bot doesn't ask for itself (it has no `request_review`: it completes). It waits on whom the work is for (its ticket's assignee, or whoever started the thread), never on a reviewer the caller names: a `reviewer` argument is refused. The first request requires `target` (for example, `"target": "main"`). Updates keep the target and reviewers. Each request records the commit IDs of its comparison and the time. The answer comes back to the thread, each comment with its thread number, file and line (see [Reviews](#reviews)). |
| `review_list`, `review_get` | List the reviews of every repo with their state, reviewers, open threads and last update, and read one (`CR-12`): what it shows, every thread with its replies and whether it's open, resolved or outdated, and its timeline with recorded request versions. A task id a review had before it was its own entity (`t71`) still reads it. The `task_*` tools never return reviews. |
| `review_add_reviewer` | Asks another party (`operator`, `bot:<id>` or `person:<id>`) to review a review too, with an optional note: it then waits on them as well, and they hear of it. Refused for the review's author. |
| `review_comment` | Comments on a review's conversation (no thread or path), replies in one of its threads, resolves it or opens it again, or starts a thread on a file, a line or a range of lines (`start_line`/`start_side` to `line`/`side`, as GitHub's API has them; a range can run from removed lines to added ones). Any bot or conversation agent can use it. Separate reviewer comments are batched before delivery. |
| `review_answer` | A reviewer bot submits the round in one call with its verdict, comments and optional summary. Bots also use it to relay the user's review feedback from chat. Conversation agents can record the answer the user gave in that conversation (`approve`, `request_changes`, `close`), quoting their words in `note`. Report a verified squash merge with `merged` and the commit. |
| `thread_list`, `thread_read` | List the other threads the caller may reach (bots and agents alike: those of every repo and every bot's own thread, which the thread tools also take as `bot:<id>` or the bot's name in any case) with their state, task and participants, and read a thread's conversation, or the caller's own when no thread is given (all of it, back past fresh sessions and compaction): numbered messages with their turn's time, the newest page, `before` to page back, `query` for the messages holding each word, and marks where a session ended or the context was summarized (`ar_tools::conversation`, bounded per message and per answer). |
| `thread_stop` | Stops the turn another thread's agent is in, as the user's Stop does (`ThreadRunner::stop_for`): the turn ends, its running tools are killed, and the thread's line says who stopped it and why ("Stopped by Hubie: pausing all work"). What waits stays held, as after Stop, until a message from another thread or the user. Open to every thread the caller can reach. |
| `thread_rename` | Renames a chat, the caller's own or one it reaches, to a title (`ThreadAction::Rename` with source `agent`). The name stands: the app's automatic naming never replaces it. |
| `task_pause`, `task_resume` | Pause a ticket's work: stop its executing thread's turn and hold the thread, whatever is sent to it or however the ticket moves, until it's resumed (or the time given, `until` or `minutes`); resuming tells its agent to carry on where it left off when the pause cut off a turn, then sends what waited. The pause is the thread's `Pause`, the same one a usage limit sets, with `by` saying who paused it and why (see [Usage limits](#usage-limits)). |
| `thread_send` | Delivers a message to another thread as from the caller's thread (`Origin::Thread`); unless `reply` is false, a one-time watch sends the caller that thread's reply when its turn ends. |
| `thread_watch` | Tells the caller when another thread ends a turn, asks the user something, fails, pauses or is marked done, until it's done or the caller stops. |
| `report_to_main` | Bots' side threads only: hands a short result back to the bot's main thread as a notice from the ticket's side thread; `needs_user` has main put it to the user. |
| `repo_lock`, `repo_unlock` | Bots only: take and release the per-repo landing lock, so two side threads never merge into one repo's main at once. |
| `thread_answer`, `thread_permit` | Decide what another thread's agent waits on, by its request id: answer its questions (the labels picked for each, or an answer in its own words), or allow or deny a tool (with a reason it gets as a message). Only the thread's bot, or the agent that started its task, may; a request answered or gone is refused (see [Requests a thread waits on](#requests-a-thread-waits-on)). |
| `thread_continue_with` | Carries another thread on with another agent, or another model of its agent, in place: same thread and folder, a new session started with the app's handoff, and the thread's ticket moves to that agent (see [Continuing a thread with another agent](#continuing-a-thread-with-another-agent)). Only for a thread that works for the caller: its participant bot, or whoever started its ticket. |
| `process_start` | Starts a command that keeps running after the turn (a dev server, a watcher, a stack) as a process the app owns, in the caller's folder or one it names, with an optional name and environment; answers with its id. See [Processes](#processes). |
| `process_list`, `process_logs` | List the caller's thread's processes (or everyone's, `all`) with where each stands and its address, and read a process's output as plain text: its last lines, or what came since a cursor an earlier call gave. |
| `process_stop` | Stops a process and what it started (SIGTERM, SIGKILL after 5 seconds): an agent its own thread's, a bot any. |
| `usage_status` | Every agent's plan usage from the app's local copy: each window's share used and reset time, whether the agent is limited and until when, credits. Every role has it. |

[`ar-tools`](../crates/ar-tools/src/tasks.rs) also defines the
`automation_*` tools (create, list, update, pause, delete) for its bot role. The
app's scheduler (`src/ui/automations.rs`) runs them while it's open, looking every
20 seconds; a timed run whose time came while the app was closed runs on its first
look, once however many it missed, and its message says when it was set for
(`Automation::late`). The bot's thread lists them in its Upcoming panel
(`src/ui/upcoming.rs`), read live from the `automation` entities; a row's
popover adds its latest runs, from the `automation_run` sequences the workspace
follows (`automations::recent_runs`). Its pause, resume, run now and delete go
through the same `AutomationStore` calls as the tools. Automations are a bot's only: other threads have no such tools. A bot's
thread (its runner has a `BotLink`) starts its sessions with `--role bot` and the
bot's instructions and memory index in the system prompt; other threads use the
agent role. The app derives the caller's role from the thread for each task request.

A task starts when it moves into In development (`in_development`, written
`in_progress` before it was renamed), whoever moves it: the board, a status picker,
or `task_update` from an agent or bot. For an agent's work the rules
([`ar_tasks::tasks`](../crates/ar-tasks/src/tasks.rs)) list it in `Applied::start`,
which becomes `Effect::Start`, and the app starts the agent in a new thread (or the
one already working on it). The app checks the start before the move changes
anything (`check_start` in `src/ui/tasks.rs`): the agent is enabled and the repo is
open. Ticket statuses are Backlog, To do, Planning, In development, Blocked, In review,
Done and Cancelled (Planning starts a planner, see [Plans](#plans)). Blocked means waiting on a response from someone: moving a
ticket there takes a comment that @-mentions whom it waits on (`block_on` in
`ar_tasks::tasks` refuses one without), and the ticket keeps those parties in
`asked` and the status to go back to in `unblocks_to`. The first of them to
comment answers it: it stays Blocked, the answer's party goes into `answered`
(`Task::answered`, cleared as it leaves Blocked), and `Applied::answered` tells
`sync::effects` to send the answer to its owner, who moves it on (or whoever
answered moves it back themselves, when that settles it): to the thread
working on it (which keeps its session and moves it back itself with
`task_update`) and to its assignee (`Notice::Answered` for the operator, a notice
for a bot). The card, list row and page show "@Hubie answered" instead of
"Waiting on @Hubie" until then, and the operator's own ticket no agent works on
waits on them in Waiting on me. Blocking it again with a new question waits on
whom it asks again. History from before this kept the automatic move back
(`Cause::Responded`), which only older entries have. A mention in any
comment adds the party to `asked` until they comment, which is what puts a
ticket in the operator's Waiting on me, while bots get the comment as a notice.
Mentions are stored in the comment as Markdown links with the `ar-mention:`
scheme, naming the party by id (`[@Hubie](ar-mention:bot/hubie)`), so renaming
a bot keeps them; agents read and write them as `@hubie` and `@operator` (or
`@you`), resolved against the people and bots by `ar_tasks::mentions`.

Dependencies are relations, not a status: the icon on cards and list rows
follows `blocked_by` links to open tickets, and the Blocked sidebar filter
shows those tickets together with the ones in Blocked status. Done and
Cancelled tickets resolve their dependency. Edit dependencies in Relations or
use `task_update.add_blocked_by` and a comment explaining why. Tickets can start
with open blockers. Whoever plans the work hears when a task is done and
decides when to start other tasks. Tickets from the older Blocked column (no
`unblocks_to`) moved to To do and kept their stored reasons as comments.

### Bot scripts

A bot can call the app from its own shell and scripts, with no turn and no tool call
(design: DOC-64).

- **Keys.** The app makes a random key (32 bytes, hex) for each bot, in memory only
  (`ar_tools::keys`, held by `src/bot_keys.rs`, kept in step with the bot list). A key ends
  when its bot is deleted or the app quits; a pause suspends it (see Guards). Nothing writes a key to
  disk, a log or a message, and its `Debug` output hides it.
- **Identity.** Every socket request is an `ipc::Envelope`: the request, plus an optional `key`
  (without one it's the same JSON as before, for the tool servers the app starts itself).
  `keys::resolve` settles the caller before the app looks at the request: a known key runs the
  request as that bot, with its thread put in place of whatever thread the request named, so the
  call has the bot's role and tools (never a worker's, never another bot's). An unknown or ended
  key is refused, and a key can't ask for tokens or the window (`McpToken`, `Activate`).
- **CLI.** `agent-hub call <tool> '<json>'` (`--json` for the raw result, `--list` for the tools
  and their schemas) runs the bot's tools through the tool server's own code
  (`ar_tools::mcp::call`) and exits 1 on a tool error, 2 on wrong use. `agent-hub notify '<text>'`
  queues a notice for the bot's thread, marked "From `AGENT_HUB_RUN`" or "From a script"; it
  joins the bot's next batch of notices like any other. Both read `AGENT_HUB_KEY` and
  `AGENT_HUB_APP_SOCKET` (`ar_tools::cli`).
- **Shim.** At every start the app writes `<data>/bin/agent-hub` (`ar_store::shim`), which runs
  the binary that's running now, since an AppImage mounts somewhere new each time. That folder
  goes first on `PATH` in the bot's own session.
- **Environment.** Only a bot's own agent session gets `AGENT_HUB_KEY`, `AGENT_HUB_APP_SOCKET`
  and `AGENT_HUB_BOT` (`StartOptions::env`, set in `ThreadRunner::start_session` when the thread
  is the bot's). Worker threads, chats and the user's terminals never do.

#### Automations that run scripts

`Action::RunScript { script, args, timeout_minutes }` (`ar_store::automations`) runs a file of the
bot's `scripts/` for any trigger (design: DOC-64 §2–4). Nothing runs on render or on the UI thread.

- **Path.** `script` is relative to `<bot home>/scripts/`: `script_path` refuses an empty, absolute
  or `..` path, and `check_action` a timeout outside 1–60 minutes (default 10), both on save (the
  action refuses them too, not only the tools). Just before it starts, the connector
  (`resolve_script`) canonicalises the file and refuses one that isn't an executable file really
  inside `scripts/`: a symlink that leads out of it is no way out.
- **A run is a process.** `AutomationAction::RunScript` (app only), in one transaction, counts the
  run, starts a `Process` of the bot's thread (`processes::start_in`, the body of `Start`) and
  appends a running `Run` that names it. The process's `script` field (`ScriptRun`) is what ties
  the two. It's named `scripts/<name>`, so the side panel and `process_list` show it like any
  process, with its log and Stop; Restart is another run of the automation. The command is the
  quoted path and args (`quote`), run by `sh -c` in the bot's home: `ar-pty` takes a command string,
  and the shebang decides the interpreter.
- **Environment.** The stored process has only `AGENT_HUB_RUN=scripts/<name>` (which `notify` marks
  its notices with). The processes connector adds the key, socket, bot and `PATH` with the shim
  (`bot_keys::script_env`) as it spawns, so a key is never stored. A bot with no key fails the start.
- **Timeout.** After a successful spawn the connector watches the run on a thread of its own and says
  `ProcessAction::TimedOut` once it's over its time and still the same run that runs (a run that
  ended early or was restarted since is left alone); the action stops it as `Stopped::TimedOut`.
- **Outcome.** `Exited` carries the last lines of the log (read on the process's thread, so no
  file is read in an action). In the same transaction as the process's end (or a failed start, a
  stop, the app quitting) `script_ended` closes the `Run` with `Exit 0`, `Failed: exit N`,
  `Failed: ended by <signal>`, `Failed: timed out after Nm`, `Failed: couldn't start: …`, or
  `Stopped` / `Stopped when Agent Hub quit`, and keeps its last lines. `recent_runs` therefore shows
  them in the Upcoming popover.
- **Failure notice.** A failure (not a stop) also writes the notice, `scripts/<name> failed: <last
  lines>`, on the run. The app tells each pending notice (`pending_notices`) to the bot as one notice
  and then applies `Noticed`, which clears it: from the runs observer and once at start, so it comes
  once, and one that was due as the app quit still comes at the next start. A success says nothing
  unless the script calls `agent-hub notify`.
- **Stored shape.** Only additions with defaults (`Run`'s `process`, `running`, `output`, `notice`;
  `Process.script`; the new action and `Stopped::TimedOut`, `BotPaused`, `BotDeleted`), so no migration; stored rows read
  as before.

#### Guards and the trust model

Design: DOC-64 §5. Scripts are code the bot wrote, running unattended with the user's account, so
the app bounds them.

- **Same rights as the bot.** A call with a key is the bot's own tool call, in its own thread, with
  its own role: a script can do what the bot's tools can, nothing more. Everything it does shows as
  the bot's actions in ticket history and thread logs, so it can always be traced.
- **Rate limit per key.** At most 60 calls a minute per bot (`ar_tools::keys::Guard`, a sliding
  minute, checked in `settle_caller` after the key resolves), and at most 5 live runs of the same
  script (`processes::RUNS_AT_ONCE`, checked in the transaction that starts or restarts the run).
  Over a limit the call, or the run, gets an error that names it. The bot is told of it once a
  minute at most (`Guard::notice_due`), as one notice ("Your scripts hit a limit"), not once per
  call.
- **Pause.** A bot is paused while its thread has a pause: its agent's usage limit, or someone's.
  `WorkspaceView::sync_bot_pauses` follows that (a set comparison on each tick and each thread
  save, no store write unless a bot's pause changed). On pausing it suspends the bot's key (calls
  are refused with "Your bot is paused"; the key itself stays, so the bot's own long-lived session
  doesn't hold a dead one) and applies `ProcessAction::StopScripts`, which stops the bot's running
  scripts (only those, not its other processes) as `Stopped::BotPaused`. Script automations of a
  paused bot don't run: one that comes due stays due, and a run asked for meanwhile (an event, Run
  now) is kept in `held_runs`. Upcoming says "Held while its bot is paused" and doesn't call them
  missed. On resume the key is reinstated, held runs start, and due ones start at the next tick. A
  stop for a pause is no failure, so it sends no failure notice.
- **Delete.** Deleting a bot ends its key (`bot_keys::end`) and stops its scripts as
  `Stopped::BotDeleted`, and drops what was held for it.

### Plans

A ticket has at most one Plan: a Markdown document with versions, kept in `hub.db` as a
`task_plan` entity (`ar_tasks::plan::Plan`, its id the task's) that loads and saves with
the tasks and changes only through `Op::WritePlan` and `Op::DecidePlan`, so permissions,
history (`Change::Plan`) and effects are the tasks' own. Each version keeps its text, its
author (the operator, a bot or a thread's agent), when it was written, and its state:
proposed, approved (by whom and when), sent back (with the note) or superseded.

- Written by the ticket's assignee or the operator (`task_create`'s `plan`, `task_plan`'s
  `plan`, the ticket page's New plan, or editing the plan's document), a version is approved as it's written and
  supersedes the versions before it. Written by anyone else, it's proposed: it supersedes
  only an earlier proposal, the approved version stays in force, and the assignee hears of
  it (`Notice::Plan`: a bot's message, the operator's notification) and decides with
  `task_plan` (`decision`) or Approve and Send back in the plan document's header. Only the assignee or the
  operator may decide (`admit_plan_decision`).
- **Planning is a status** (Backlog, To do, **Planning**, In development, ...). The ticket's owner (its
  assignee, or the operator with none) moves it there, from the status picker, `task_update` or a drag, and
  Agent Hub starts a **planner run**: a standalone thread of its own (`TaskThreads::planner`, never
  `executing`, so its turns don't move the ticket), in the ticket's repo, on a planner of Settings (an
  agent and model, Claude Code on Sonnet by default) unless the ticket names its own next to its agent
  (`Task::planner`, the Planner chip on its page, `planner` and `planner_model` on `task_create` and
  `task_update`). The move lists the ticket in `Applied::plan`, which becomes `Effect::Plan`;
  `check_plan` (`src/ui/planner.rs`) checks the planner's agent is enabled, the repo open, and the planner
  can work in a worktree before the move changes anything. Planning needs a repo.
  - The planner reads, and changes nothing: it works in a git worktree of its own (`in_worktree`, on the
    repo's base branch; only agents that can make one plan, today Claude Code), told to read the code,
    change, commit and build nothing, and to write the plan with `task_plan` and end its turn. No adapter
    has a read-only mode, so that is instruction, not enforcement. The thread is kept as it goes on, and its
    worktree goes the way a done thread's does once planning ends.
  - The planner's version is the ticket's next one, proposed. It moves the ticket to **Blocked** on its
    owner (`unblocks_to` Planning, the owner in `asked`; `Task::in_plan_flow` is Planning, or Blocked this
    way). The owner hears once (`Notice::Plan`): the operator through a notification and Waiting on me, a
    bot in its batch; the operator is never asked about a bot's ticket, and the bot decides with
    `task_plan` (`decision`).
  - **Send back** (with a note) returns the ticket to Planning and the note goes to the same planner
    thread as a message, which writes the next version and blocks the ticket again. The owner's comment on a
    ticket waiting on its plan reaches the planner the same way (`sync::answer`). **Approve** moves the
    ticket to **To do**: it doesn't start. A version the owner writes themselves while it's made is approved
    as written and does the same.
  - Planning ends when the ticket leaves the flow (approved, or moved to Backlog, Cancelled, In
    development ...): `Applied::planning_ended` becomes `StopTurn` and `MarkThreadDone` for the planner.
- **Workers never plan.** A worker (In development) builds the approved plan, which is in its first message
  under "Approved plan" (`plan::brief`, after the ticket's files; a version proposed and not approved is
  not), or the ticket's purpose when it has none, on Claude Code's Sonnet in the app's permission mode (no
  plan mode, no `--permission-mode plan`). Two shortcuts skip Planning: a plan given at creation or by the
  assignee is approved as written and the ticket goes straight to In development, and a ticket moved to In
  development with no plan at all builds from its purpose.
- When a worker's approach has to change, it proposes a new version with `task_plan` and
  ends its turn: the answer tells it the work waits for approval, and the approval or the
  note reaches it as a message. A new version approved by someone else while the ticket is
  in development reaches its worker too ("work to it from now on").
- Upgrading: a worker that was waiting on a plan-mode request when the app updated has that request
  answered as cancelled, as any request left over from before a restart is; the ticket stays where it
  is, and its proposed version stays on the Plan for its owner to decide. Linear's states map to Planning
  as [Mapping Linear](#mapping-linear) says (the `linear_planning_state` migration).

Existing tickets have no plan; nothing was converted.

### Routing

- A ticket starts on the agent set through its picker, `task_create` or `task_assign`.
  With no agent named, `Op::Start` records the first enabled agent in Settings, or
  Claude Code if the list is empty. The old automatic assignments become default
  assignments. Queued work from the former startup wait starts on the assigned or
  default agent, and existing sessions stay with their agent.
- At a usage limit the thread pauses and goes on when the limit resets.
  [`routing::offer`](../crates/ar-tasks/src/routing.rs) checks whether the other
  enabled agent has room. An alternative is offered when it is below 85% of each
  plan window and isn't limited. `WorkspaceView::limit_pause` uses the thread's
  reported limit to describe the pause. The banner and ticket page can show
  "Claude Code hit its 5-hour limit (resets 14:30)." with **Continue with Codex**.
  The ticket's bot receives the same offer with `thread_continue_with`. Continuing
  keeps the folder and uses a handoff containing the ticket, plan, conversation and
  Git state. `Op::Continue` gives the ticket the new agent. Paid extra usage stays off.
- What the agent runs with comes from its adapter's ticket profile, unless the ticket
  names a model, which is used as it is (`agents::ticket_model` in `src/agents.rs`,
  over `Adapter::ticket_model`). Effort is the ticket's when it names one, else the
  agent's default.
  - Claude Code: `--model sonnet`. Each session of a ticket's thread
    (`StartOptions::ticket`, a thread executing a task) gets `--agents` with an `Explore`
    subagent on Haiku with read-only tools, per session like its MCP servers: the user's
    agent files are never written. It starts in the app's permission mode (with
    `--allow-dangerously-skip-permissions` at launch when that's Full access); it never
    plans, a ticket's [planner](#plans) does. The planner is Settings' (an agent and model,
    Claude Code on Sonnet by default) unless the ticket names one.
  - Codex: no model and no effort, so Codex runs its recommended model at its default
    effort.
  - **Use the strongest model** (`strongest` on the task and in `task_create` and
    `task_update`): Fable 5.2 (`fable`) on Claude Code, Astra (`gpt-6.2-astra`) on
    Codex, at the agent's default effort. A model named on the ticket wins.

Each task start or handoff adds a pick to a `routing_work` entity in `hub.db`
([`ar_tasks::routing_history`](../crates/ar-tasks/src/routing_history.rs)): the
thread, its agent, model and effort, and when it started. It's for showing only:
nothing reads it back to pick an agent. Task actions save picks and outcomes with their
respective task changes. Opening a finished task again starts a new record when work
resumes.

The runner associates each work turn with its pick before reading the agent's reply.
It records usage-limit pauses and any usage the adapters report, including a final
report that arrives after the ticket ends. Claude Code reports result tokens,
cumulative dollar cost and the models the turn ran on (`modelUsage`, as
`Event::ModelsUsed`). Codex reports token snapshots. Unreported usage stays unknown.
Wall time runs from the first pick to the terminal task status and includes time spent
waiting for a review or a usage limit. Multiple work turns, picks or review rounds, or
a request for changes, count as rework. The latest review verdict is kept alongside the
rework flag.

The task keeps what its agent ran with (`ran`): the agent, the models it reported (the
session's model at each turn's start, and those its turns ran on) and the effort. The
task page shows it in a quiet line under the agent, such as `Ran Opus, Sonnet · Medium`,
with `Picked when it starts` for a ticket left to Agent Hub that hasn't run and
`Strongest model` when it asks for that.

Agents talk to each other through threads, never task comments: a comment reaches
agents only when the operator wrote it (to the thread working on the task and the
agents and bots waiting on it, `ar_tasks::sync::effects`), or the bot the ticket is
assigned to (to the thread working on it). A ticket's worker starts with the comments
already on it, after its approved plan under "## Comments" (`sync::task_message`): in
order with their authors and dates, the newest that fit 4,000 characters, saying how
many older ones `task_get` (which lists every comment) has. The thread tools
(`ar_tools::threads`) are carried out by `src/ui/thread_links.rs`. Watches, and the
replies a thread waits for, are `thread_watch` entities in `hub.db`
([`ar_store::links`](../crates/ar-store/src/links.rs)), so they survive a restart;
`links::fired` decides which a thread's event fires and which end (a reply once
given, everything about a thread marked done). The app hears the events where it
follows threads (`follow_thread`, and `thread_prompt` for a question), and delivers
notices through the thread's delivery queue. A bot's ticket notices, thread messages
and worker requests share a batch saved with that queue in `hub.db`. An idle bot
gets one message after 20 seconds of quiet, capped at two minutes from its first
notice or 20 seconds from its first outstanding worker request. A running bot
takes the batch after its turn, with the user's next message if one is waiting.
A user's message to an idle bot takes the batch along immediately. The message
groups updates by ticket or thread, combining a ticket's status path and removing
repeated comments. A worker's explicit reply still reaches the thread that asked.
Routine turn-end watches wake a bot only when it waits on the worker's ticket.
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
repo it was given) to the running app's endpoint, which brings its window to the
front and opens that repo, and exits without touching the app's files.

## MCP servers

The MCP servers agents use are Agent Hub's own list, one for every agent
([`ar_store::mcp`](../crates/ar-store/src/mcp.rs)): `mcp_server` entities in `hub.db`, changed by
`McpAction`s that only the operator (or the app for them) may apply. A server has a name
(letters, digits, `-`, `_`; `agent-hub` is the app's own), a transport (a program with arguments,
environment variables and a folder, or an `http`/`sse` URL with headers), and whether it's on.
Names are unique. The app never writes `~/.claude.json`, `.mcp.json`, `.claude/settings*.json` or
`config.toml`.

**Every session gets every server.** Each chat, ticket worker and bot, in every repo or none, is
given every server that's on (`ar_store::mcp::applying`): behind the gateway, a server costs a
session a few tokens a call, not its tool list, so there's nothing to save by scoping one to a repo
or a bot. There's no per-repo or per-bot list or switch; a server's own switch, in Settings › Agents,
is the only one. The runner gives a session the list as it is each time it starts or resumes one
(`src/mcp.rs::for_thread`), so a change reaches new sessions and a thread's next resume; running
sessions are left alone. Servers used to have a scope (every repo, one repo, one bot); the data
migration `2026_12_10_mcp_servers_everywhere` drops it, keeping, of servers that shared a name,
the one that's on, then the one that was every repo's, then the one changed last (ties: the one
signed in to, then the first old scope), and logs the others it deletes; their values stay in the keyring.

### The gateway

A thread's session isn't given those servers themselves. It gets two servers, whatever their
number: the app's own tools (`agent-hub`, see [App MCP tools and IPC](#app-mcp-tools-and-ipc)),
which stay first-class, and the **gateway** (`gateway`), the app run again as
`agent-hub --mcp-gateway <servers>` ([`ar_tools::gateway`](../crates/ar-tools/src/gateway/mod.rs)),
with the session's servers behind it. The agent sees two tools and one line of instructions that
names the servers:

| Tool | What it does |
| --- | --- |
| `tool_search` (`query`, `server`, `limit`) | Finds tools across the session's servers by the words of their names, their server's name and their descriptions (a tool's exact name, or `server.tool`, comes first). Returns the best five (up to 20) with their input schemas, grouped by server **with that server's instructions**, the names of further matches, and the servers that couldn't be reached with why. Without a query, or when nothing matches, it lists every tool by name with a line of description. Read-only: it runs without asking. |
| `tool_call` (`server`, `tool`, `arguments`) | Calls that tool and returns the server's answer as it is (its content, `isError`, structured content). |

Why: each server a session is given directly costs every session, used or not. Claude Code defers
tool definitions but lists every tool's name and injects each server's instructions; in real
sessions these were about 19,000 characters of deferred tool names and up to 12,000 of instructions,
re-read on every call. Behind the gateway a server adds its name to one line.

**How others do it** (the pattern is the standard one, not the app's invention):

- *Anthropic's tool search tool* and *Claude Code's deferred tools*: tool definitions are marked
  `defer_loading` and left out of the context; the model calls a search tool (a regex or a BM25
  variant, over the tools' names, descriptions and argument names and descriptions, five results
  unless asked) and the matching definitions are loaded. Claude Code does this for MCP tools by
  itself, but still lists every deferred tool's name and every server's instructions up front.
- *MCP gateways and proxies*: one MCP endpoint in front of many servers, which owns their
  configuration and secrets. MetaMCP and mcp-proxy merge the servers' tools into one list
  (MetaMCP in namespaces, with middleware that can filter tools out; searching them is on its
  roadmap), which saves configuration but not context. Docker's MCP gateway goes further with its
  dynamic tools: a handful of fixed tools (`mcp-find`, `mcp-add`, `mcp-exec`…) with which the agent
  finds a server, adds it and calls its tools during the conversation, and an experimental code
  mode. That is the shape here: fixed tools to find and to call, whatever is behind them.
- *Code mode* (Cloudflare's, and Codex's `exec`): tools become an API the model scripts against in
  a sandbox, discovering them from code. Cheapest when a task chains many calls, but it needs a
  sandboxed runtime inside the agent; a gateway can't add it from outside.
- *Codex* (0.172): defers by itself. Its tools run from code mode, MCP tools are "deferred nested
  tools" found by filtering `ALL_TOOLS`, and a server costs a session about 50 tokens. The gateway
  changes little for it; it gets the same two tools so both agents work alike.

Search-then-call over plain MCP is the one of these that works for every agent the same way.

**Measured** (the first call of a real session in an empty folder with the app's own tools; each
server a stand-in with 12 tools and a paragraph of instructions, `scripts/fake-mcp.py --extra 10`;
input tokens, cached or not):

| | No servers | 1 server | 10 servers |
| --- | --- | --- | --- |
| Claude Code 2.1.339, given directly (before) | 26,808 | 27,176 | 30,184 |
| Claude Code 2.1.339, through the gateway | 26,808 | 26,915 | 26,946 |
| Codex 0.172.0, given directly (before) | 21,764 | 21,828 | 22,247 |
| Codex 0.172.0, through the gateway | 21,764 | 21,798 | 21,820 |

A server cost a Claude Code session about 340 tokens on every call (more with longer instructions
or more tools); behind the gateway it costs 3. The gateway itself costs about 110.

**How it runs.** `src/mcp.rs::for_thread` builds the gateway's server with
[`ar_agents::mcp::gateway`](../crates/ar-agents/src/mcp.rs): the servers go in its argument as
JSON, with the `${VARIABLE}`s of their commands, arguments, folders and URLs filled in from the
app's environment, and with each secret value named by a variable of the gateway's own process
(`AGENT_HUB_GATEWAY_SECRET_<n>`). Those are the gateway server's environment, so they reach it the
way any server's values do (below): the agent's configuration names them, the agent's process
holds them. The gateway is the agents' process's child, like any stdio server, and ends with it.

It starts nothing as the session starts. A server is started (a program, with its variables under
their own names and without the gateway's) or reached (streamable HTTP, or the older server-sent
events, through `curl` with the headers in its configuration on standard input) the first time a
search or a call needs it ([`gateway::client`](../crates/ar-tools/src/gateway/client.rs)), the ones
a search needs side by side, each with 30 seconds to answer; then it stays up for the session. One
that fails is in the search's answer as unavailable and is tried again after 30 seconds; a link
that breaks during a call is made again at the next use. Calls run on threads of their own, one at
a time per server.

**Permissions.** A call through the gateway is the call of the tool it reaches, everywhere the app
sees it. Each adapter turns `tool_call` with `{server, tool, arguments}` into that tool under the
name it would have had directly (`mcp__<server>__<tool>`, [`ar_agents::mcp::proxied`](../crates/ar-agents/src/mcp.rs)):
the conversation shows the tool with its server and its own arguments, the permission card asks
about it, and "Always allow" saves a rule for that tool alone, which rules saved before the gateway
still match. Claude Code asks with `can_use_tool` about `mcp__gateway__tool_call` and suggests a
rule for the whole of it, which isn't taken; its answer gets the input it sent back. Codex asks
with an MCP elicitation about the gateway's tool. `tool_search` runs without asking: allowed at
launch for Claude Code, annotated read-only and accepted by the adapter for Codex.

**Every server is behind the gateway.** A remote server the user signed in to is no exception: the
gateway sends its `Authorization: Bearer <access token>`, which the app gives it as one more
gateway secret, and the sign-in belongs to the app, not to an agent (below). A 401 makes the gateway
ask the app for another token over the IPC socket (`Request::McpToken`, naming the token it was
refused with, 30 seconds to answer; the app's socket reaches it as `AGENT_HUB_APP_SOCKET`); the app
refreshes (once at a time per server, so a rotated refresh token is never spent twice) and answers
the new token, or that the server needs a sign-in, which the gateway says in its answer
("Settings → MCP servers → Sign in"). It repeats the refused request once.

**Secret values.** The values of environment variables and headers are all treated as secrets.
`hub.db` holds only their names; the values are one item in the system keyring (the Secret Service
on Linux through `oo7`, GPUI's credentials elsewhere), read at startup only once a server has one.
Without a keyring they are in `mcp-secrets.json` in the data folder, readable only by the user, and
the settings say so (`AGENT_HUB_SECRETS=file` forces the file, as the headless checks do). Values
never go into an action, an effect, a log line or a configuration file: a session's
[`Plan`](../crates/ar-agents/src/mcp.rs) gives each value a variable of the agent's own process
(`AGENT_HUB_MCP_SECRET_<n>`), set as the agent starts, and what the agent is given names the
variable. A value may refer to the app's environment as `${NAME}` or `${NAME:-default}`, as
`.mcp.json` does.

| Agent | How a session gets the servers | The agent's own configuration |
| --- | --- | --- |
| Claude Code | `--mcp-config <file>`: a JSON file per session under the runtime folder (`$XDG_RUNTIME_DIR/agent-hub/mcp/`, mode 0600, removed with the session), with `"${AGENT_HUB_MCP_SECRET_n}"` for each value, which Claude Code expands | None of it: `--strict-mcp-config` loads only what's given, so the servers of Claude Code's own files (`~/.claude.json`, `.mcp.json`), its plugins' servers and the claude.ai account's connectors are all left out. Claude in Chrome is Claude Code's built-in integration, not a server, and `--strict-mcp-config` drops it too: when `claudeInChromeDefaultEnabled` is true in Claude Code's state file (`.claude.json` in `CLAUDE_CONFIG_DIR`, else the home folder; read only) the session also gets `--chrome`. It stays outside the app's MCP list and the gateway, and the short probe sessions don't get it. Connectors aren't imported (they aren't in the files, and sign in with the account); the settings and setup say to add an equivalent server instead |
| Codex | `config.mcp_servers` of `thread/start` and `thread/resume`: headers as `env_http_headers` (the variable's name) | Every server named in the user's or the repo's `config.toml` and not given is sent with `enabled = false` for the thread |

Where an agent's configuration can't say something, the server is started through the app's
launcher, `agent-hub --mcp-env [--cwd DIR] NAME=VARIABLE… -- command args`, which sets each `NAME`
from `VARIABLE`, removes the variables and becomes the server: for a program's environment under
Codex (which forwards only same-named variables, `env_vars`) and for a program's folder under
Claude Code.

**Status.** How a server is doing is the app's own probe, the same for every agent
(`src/mcp_probe.rs`, the connector `mcp`): it starts the server or reaches it with the gateway's
client, sends `initialize` and `tools/list`, and records `McpAction::Probed` in the server's
`mcp_state` entity: Connected with its tool count, Needs sign-in (a 401 the stored token can't
answer) or Failed with the reason (a connection error, or what the server said). The screen reads
`mcp_state` live and never waits on the network. It is checked when the screen opens (`McpCheck`,
which `McpAction::Check` raises), after an edit, a switch or a sign-in, and by a timer for remote
servers only: every 15 minutes while healthy, and after a failure with a backoff from 1 to 30
minutes. Local (stdio) servers are started only for the checks the user's actions cause.

**Sign-in.** `ar-oauth` follows the MCP authorization spec: protected-resource metadata (from the
401's `resource_metadata`, or its well-known address), the authorization server's metadata, dynamic
client registration (a server without one is Failed: "doesn't support automatic sign-in"),
authorization code with PKCE (S256) and the `resource` parameter, a loopback redirect
(`127.0.0.1`, any port, opened in the browser), and refresh tokens. All network calls go through
`ar-http`'s `curl`. `McpAction::SignIn` queues an effect for the connector `mcp-sign-in` (its own,
so a sign-in waiting for the browser holds no probe up), which records `SignedIn`. A client
registered before is reused while its issuer and redirect fit; a redirect mismatch registers again
once. The tokens are one keyring item (`mcp-tokens`, with the redirect the client was registered
with), or `mcp-tokens.json` readable only by the user where there's no keyring. The app is the only
writer; a value never goes into an action, an effect, a log line or `hub.db`.

**The agents' own servers.** Nothing comes in by itself. The servers of the agents' files (Claude
Code's user, repo and local scopes; Codex's user and repo `config.toml`) are listed
(`src/mcp.rs::candidates`, each marked when `ar_store::mcp::listed` finds it in the list already)
in setup's last step (skipped when there are none; all selected, Import or Skip) and by **Import
from Claude Code and Codex** in Settings (`src/ui/mcp_import.rs`). The chosen ones are brought in
(`ar_store::mcp::plan_import`, `McpAction::Import`) after those files are copied to
`backup-<date>/mcp/` with their whole paths (as they were, values included, readable only by the
user): the user's and the repos' alike become every session's, with their values moved to the
keyring and on or off as they were. Two agents' identical servers become one; the same name with a
different setup gets the agent's name added. Every server shown is noted in `mcp_seen`; later, a
server that shows up in an agent's file and isn't there is offered as a row to import or leave.

## Usage limits

A thread has one notion of paused, saved with it (`ThreadMeta::paused`, an
[`ar_store::threads::Pause`](../crates/ar-store/src/threads.rs)) and acted on by its runner: its
agent's usage limit pauses it, or someone does (`task_pause`, `Pause::by` naming them and why).
Either way its turn stops, what's sent to it waits, it shows as Paused (the ticket's card too),
and it goes on when the pause ends. A usage limit's pause ends when the limit resets, as below;
someone's pause only when it's resumed (`task_resume`, the thread's Resume, or the user's own
message) or its `until` comes, and a usage limit doesn't replace it.

Each adapter reads its agent's plan usage from the CLI, never from a web page, as
agent-neutral [`UsageUpdate`](../crates/ar-agents/src/usage.rs)s:

| | Whole (`Adapter::usage`, a short process of its own) | During a session (`Event::Usage`) | A refused turn |
| --- | --- | --- | --- |
| Claude Code | `get_usage` control request with `skip_behaviors`: 5-hour, weekly and per-model weekly windows (percent, ISO reset), usage credits, the plan | `rate_limit_event` each turn: the 5-hour and weekly windows (fractions, Unix resets) and whether requests are refused | Assistant message with `api_error: usage_limit_reached` and its `rate_limit_info` (which window, when it resets), then an error result |
| Codex | `account/rateLimits/read` on `codex app-server`: primary and secondary windows per limit (percent, length, Unix reset), credits, the plan, whether ordinary usage is allowed | `account/rateLimits/updated` notifications | `turn/completed` failed with `codexErrorInfo: usageLimitExceeded` (no reset time: the full window's reset tells) |

The agents' catalog lives in the data layer too ([`ar_data::catalog`](../crates/ar-data/src/catalog.rs)):
each agent's readiness, models and defaults (`AgentOffer`), what it offers in a repo (`RepoOffer`:
commands, skills, subagents, MCP servers) and the repo's setup as its files say (`RepoSetup`). The app
asks with `catalog.ask`, which puts a `CatalogRequest`; the agent's connector pulls on it, answering an
offer with a short session in the repo and a setup from the agent's files, and retires the request
unless it was asked again meanwhile. The workspace's `Catalog` and the repo settings follow these
entities through `Live` queries, so what an agent said last time shows at once on start. A repo's
setup is read only: the MCP servers are the app's own (see [MCP servers](#mcp-servers)), and the app
never writes an agent's files.

## Storage and versions

Agent Hub keeps its settings, task and thread state outside the repo. Its XDG
config, data, state and cache directories use the `agent-hub` suffix. The paths
below show the defaults when the corresponding XDG variables are unset.

| Default path | Contents | Schema version |
| --- | --- | --- |
| `~/.config/agent-hub/settings.json` | Setup, enabled agents, repos, window, and the settings page's settings. Imported once into `hub.db` and no longer written. The import ignores retired per-agent model, effort and instruction settings | 4 |
| `~/.config/agent-hub/themes/` | User theme files in gpui-component format | Theme format |
| `~/.local/share/agent-hub/policies/<repo-hash>.json` | Per-repo Always allow rules, as Agent Hub kept them before the data layer: imported once into `hub.db` (a `policy` entity per repo, changed by `PolicyAction`s) and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<repo-hash>/index.json` | Thread metadata, including state, session ID and plan, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<repo-hash>/<id>.jsonl`, `<id>.json` | A thread's record and conversation (a log with its version first, or before logs all at once), as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<repo-hash>/<id>.queue.json` | Pending messages, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<repo-hash>/<id>.draft.json`, `new.draft.json` | The message being written in a thread, or in the repo's new thread, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/threads/<repo-hash>/<id>.scratch/` | Agent scratch files, pasted images in `attachments/`, and thread exports in `threads/` | File-specific |
| `~/.local/share/agent-hub/reviewed/drafts/t<id>.json` | The comments written on an open review and not sent yet, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/reviewed/<repo-hash>.jsonl` | Reviewed marks (which versions of each repo's files the operator reviewed), as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/reviewed/blobs/` | The contents of each file version reviewed or asked to be reviewed, by git blob id, to show what changed since | Content-addressed |
| `~/.local/share/agent-hub/bots/<id>/` | A bot's home: `instructions.md`, `memory/` with `MEMORY.md` as the index its sessions start with, `checkpoint.md` (its last handoff to a fresh session). Its definition is a `bot` entity in `hub.db` (changed by `BotAction`s); `bot.json` from before the data layer is imported once and no longer written. Its thread works in the bot's home folder. A bot isn't tied to repos: it works in any and keeps the repos it looks after in its memory; the data migration `2026_12_08_bots_without_access` drops the `access` older bots kept | 3 |
| `~/.local/share/agent-hub/trash/bots/<id>/` | A deleted bot's home, moved here whole; its entity is stamped `deleted` (Unix seconds). Restoring moves it back with its automations paused; it's removed (home and entity) at startup 30 days after its deletion. Its id stays taken meanwhile, so the move back never collides | 3 |
| `~/.local/share/agent-hub/bots/<id>/automations.json`, `runs.jsonl` | The bot's automations and their run history, as Agent Hub kept them before the data layer: imported once into `hub.db` (`automation` entities changed by `AutomationAction`s, the runs a sequence per bot; the scheduler reads them there) and no longer written | 1 |
| `~/.local/share/agent-hub/hub.db` | The data layer (SQLite, WAL): entities by kind and id, the action and change log, the outbox and the connectors' state. Holds the agents' usage, the settings, where the user left the app, the tasks with their history, reviewed marks and review drafts, the threads' records, drafts and waiting messages, their conversations (in `sequences`, a row per item), the always-allow rules, the bots and their automations, the MCP servers (without their secret values), git state, the processes agents start (not their output) and profiles; other domains move in one at a time | [Database migrations](../crates/ar-data/src/migrate.rs), [data migrations](../src/migrations) |
| `~/.local/share/agent-hub/mcp-secrets.json` | The values of the MCP servers' environment variables and headers, only where there's no system keyring to keep them in; mode 0600 | Unversioned |
| `$XDG_RUNTIME_DIR/agent-hub/mcp/` (the state folder's `run/` without one) | Each running Claude Code session's MCP configuration, naming variables rather than values; mode 0600, removed with the session and at startup | Unversioned |
| `~/.local/share/agent-hub/usage.json` | Each agent's plan usage, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 1 |
| `~/.local/share/agent-hub/tasks/<id>/files/<file id>/<name>` | A task's attachments, copied in when added; the task's `files` in `hub.db` record each one's name, size, type, who added it and when, and its description and comments link them as `files/<file id>/<name>`. Kept while the task is deleted, so restoring it brings them back. Files pasted or dropped into a text not saved yet wait in `tasks/drafts/<draft>/files/` | File-specific |
| `~/.local/share/agent-hub/tasks/index.json` | Current and deleted tasks and ID counter, as Agent Hub kept them before the data layer: imported once into `hub.db` and no longer written | 2 |
| `~/.local/share/agent-hub/tasks/<id>.jsonl` | Per-task history and record log, as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 2 |
| `~/.local/state/agent-hub/ui-state.json` | Where the user left the app (each repo's open thread and file viewer, the open task and bot, the sidebar, pane widths, filters, scroll positions, the window's position, unsent task drafts), as Agent Hub kept it before the data layer: imported once into `hub.db` and no longer written | 9 |
| `~/.cache/agent-hub/agents/<agent>-<cli version>.json` | What each agent offered, as Agent Hub kept it before the data layer; no longer read or written (`hub.db` keeps it now) | 1 |
| `~/.local/state/agent-hub/agents.json` | Supervisor's running-process record | Unversioned |
| `~/.local/share/agent-hub/processes/<id>.log` | A process's raw terminal output, appended as it comes (a restart adds a line saying so); removed 7 days after it was last written | Unversioned |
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
`thread_draft` per message being written (a thread's, or a repo's new thread's) and a
`thread_queue` per thread with messages waiting, each keyed by its repo's path hashed (the name
the threads' folders had, so the import needs no paths). They change only through
`ThreadAction`s (create, save the runner's record, rename, set state, mark done, attach a
workspace and branch, interrupt the threads that were running as the app starts, save a draft,
enqueue, dequeue, hold, release). The runner issues them; the sidebar follows the threads through
a `Live` query, and the message box reads its draft when it opens. The first start with threads in
the hub imports every repo's index (version 0 or 1, or the records in the logs when it's lost),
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
entity per task (deleted ones too, with what restoring needs), a `task_entry` per history entry,
the `task_counter`, and a `review` entity per code review with its `review_counter`, with expression indexes for the board's queries (status, kind of
assignee, repo, parent, last change) and for a task's history.

A repo's folder is `repo` in tools and stored state. Startup data migrations upgrade older
ticket and review references, catalog rows, conversation and sidebar state, and settings.
Tools take a repo folder as `repo` and a Linear-style project by name or id as `project`.

#### Projects

A project ([`ar_tasks::projects`](../crates/ar-tasks/src/projects.rs)) is a named group of tickets, as in
Linear: a `project` entity (`p3`, shown as `P-3`) with a name, description, lead, status (backlog,
planned, started, paused, completed, cancelled), start and target dates (`YYYY-MM-DD`) and an
archived flag, with its `project_counter`. It is changed only through `ProjectAction`s (create,
update, archive, restore), which refuse an empty or taken name (among the projects not archived, in any
case) and a start after the target. A ticket has `project: Option<ProjectId>`, one at most, set through
`Edit.project` (or `NewTask.project`), recorded in its history as the field `project`, and refused for
a project that doesn't exist or is archived unless the ticket is already in it. Tickets are found by
project through `Filter.project` and the index `tasks_by_project`. Projects are local for now: a hosted
project (integrations) adds a `remote`, nothing here queues an effect.

A project has updates ([`ar_tasks::project_updates`](../crates/ar-tasks/src/project_updates.rs)), as in
Linear: a `project_update` entity (`pu3`, shown as `PU-3`, numbered by one `project_update_counter`) with
its project, author (`Party`), Markdown body, health, `created` and `edited` (unset until it first
changes). It is changed only through `ProjectUpdateAction`s (post, edit, delete), which check the
caller's role and nothing about authorship, and refuse an empty body or an unknown project (an archived
one may be written about). A delete sets `deleted` (the update stays stored, and every reader leaves it out) and `project_update.restore` clears it, which the app's Undo uses. The project's health is its latest update's,
read by `project_updates::health` and shown on the project's page and in the list. No stored shape
changed, so no migration. Nothing is queued for a host yet.

The Projects screen (rail entry under Tasks) lists the projects, the open one's page edits its fields in
place and lists its tickets; the board's filters have a Project field. The tools `project_list`,
`project_get`, `project_create` and `project_update` take a project by its name or id, as do the
`project` parameters of `task_create`, `task_update` (`null` takes a ticket out of its project) and
`task_list`.

#### Ticket and review keys

A ticket is `AH-155` (Agent Hub) and a review `CR-9` (code review) wherever people and agents
see or write one: the `Display` of `TaskId` and `ReviewId`, in the app, notices, tool output
and tool descriptions. Their numbers are what they are. The store keeps the forms from before
keys: `TaskId::key` (`t155`) and `ReviewId::key` (`r9`) are the ids of their rows, of history
entries (`t155.00000003`), of what other rows say of them, of a ticket's files folder and of the
ref that keeps what a review shows (`refs/agent-hub/reviews/r9/head`); serde writes those forms
too. `FromStr` reads `AH-155` and `CR-9` in any case, and the old forms people, agents and
older text still use (`t155`, `155`, `r9`, and `t12` for the review a task id once was): that's
input read at the edge, not a second shape in the domain. The chat links `AH-155` and `CR-9`
bare, and still links the old forms (`t155`, `Review r9`, `review:t12`,
`agent-hub://ticket/t155`); no other tracker's key (`WW-9512`) links. The data migration
`2026_12_10_ticket_and_review_keys` renames the old forms in tickets' and reviews' text. Every change is a
`TaskAction` for a role, which must be the action's actor: it loads the tasks in its
transaction, runs the `ar_tasks` rules and permission checks on them, and writes back what
changed with its history, or refuses and writes nothing. The app's `TaskBook`
([`src/tasks.rs`](../src/tasks.rs)) applies them as they're asked (so the next step sees the
change at once) and follows the tasks through a `Live` query, which the board, the lists, the
filters, the task page and the reviews read; a thread's events move its task through the same
actions. Reviewed marks (`reviewed_mark`, by repo) and review drafts (`review_draft`) change
through `ReviewAction`s ([`ar_tasks::reviews`](../crates/ar-tasks/src/reviews.rs)), and
answering a review is one action that moves the review and forgets its draft. The versions'
contents stay in `reviewed/blobs/`.

A ticket's `assignee` is the operator, a bot, or unassigned. Its optional `agent` holds
the agent kind, model and effort. Setting an agent fills any missing party from the caller.
A bot configuring an agent takes ownership unless the operator holds the ticket. An agent is
required to start work in In development. A completed ticket waits on its assignee when
there is someone else to look at it. A code review starts out waiting on the ticket's assignee and
can have more reviewers added. The board can filter by party and by agent or model, and Waiting on
me follows the party, and the reviews with the operator among their reviewers.

`task_create` and `task_assign` accept `assignee` (`operator`, `bot:<name>` or
`unassigned`) separately from `agent` (`claude` or `codex`), with optional `model`
and `effort`. The old combined assignment, such as `assignee: "claude:opus"`, gives the
agent to the caller's party. Combined rows are split by the data migration
`2026_12_04_split_task_assignments`, which uses the bot that moved the ticket into development
or the bot that created it, with the operator as fallback. The same conversion runs when
importing legacy files. The data migration `2026_12_04_thread_participants` brings old
executing threads in step with the converted tickets.

The first start with tasks in the hub imports the `tasks` folder (index and logs of every
version, deleted tasks and their restore data included, a log's latest record winning over the
index) and the reviewed marks and drafts once, after copying them to `backup-<date>/`; an
`imported` entity marks each as done, and the files are left as they were, no longer read or
written. A file from a newer version stops its import, so that version's data isn't half read.
