# Agent Hub

Native app (Rust, GPUI + gpui-component) that sits on top of the coding agent CLIs installed on the machine: it detects them, runs them and lets the user chat with them and review their work. See README.md.

## Commands

- `make check`: fmt check, clippy `-D warnings` (pedantic), tests, desktop/AppStream validation. Run before finishing any change.
- `make check-cross`: Windows GNU Clippy and macOS Cargo checks for the whole workspace, including test targets. Skips uninstalled Rust targets and reports when the macOS SDK and Xcode Metal tools are missing. Windows needs the MinGW tools on `PATH` (it's skipped without `x86_64-w64-mingw32-gcc`); none are in the repository, and a local copy can live under `target/` (ignored), as `target/cross-toolchain/root/usr/bin`.
- `cargo run -- <project path>`: run in a project.
- `make dev ARGS=<project path>`: rebuild and restart on every saved change (needs `watchexec`). `make hot ARGS=…` hot-patches changes into the running app instead (needs `dx`, the Dioxus CLI).
- `make screenshot NAME=<name> ARGS=<project path>`: run the built app on a private headless display (headless mutter, its own session bus, settings and threads under `target/headless/xdg`), save `target/headless/<name>.png` and stop it again. Options in `scripts/screenshot.sh` (`WAIT`, `SIZE`, `BIN`, `HEADLESS_XDG`).
- `make screenshot … INPUT=<steps file>`: the same on a private Xvfb display that takes XTest input (`scripts/xvfb-setup.sh` unpacks Xvfb under `target/headless/xvfb` the first time; nothing is installed), driving the app before the final shot. One step a line: `click`/`rclick`/`dclick X Y`, `drag X1 Y1 X2 Y2`, `scroll X Y N`, `move X Y`, `key ctrl+f Escape`, `type text`, `wait MS`, `shot label` (a shot mid-run, as `<name>-<label>.png`), `clipboard text` (fails unless copied), `copy image/png PATH` (puts a file on the clipboard to paste), `drop X Y PATH…` (drags files in from outside); coordinates are in the window, read off an earlier shot at the same `SIZE`. A failing step fails the run with its line. Format and details in `scripts/interact.py`; an example in `scripts/steps/`. `XVFB=1` uses Xvfb without steps.
- `make check-ui` (after a build): clicks through the app headless, running the steps files under `scripts/steps/` a few at a time (`JOBS=n`; half the CPUs, up to 6, by default), each on its own Xvfb, session bus and runtime folder against a fresh fixture (a demo git project, only Claude Code on) whose `claude` is `scripts/fake-claude.py`, which replays the recorded sessions under `crates/ar-claude/tests/fixtures/` (a word in the message picks the turn: `permission`, `question`, `slow`…; `whichservers` has it say the MCP servers it was started with). A steps file that needs Codex turns it on in a `# setup:` line with `scripts/fake-codex.py` as its CLI, which answers as `codex app-server` does (`limit` in a message fails the turn at the usage limit); see `scripts/steps/thread-continue-with.txt`. Steps start once the window has painted, and wait for conditions rather than time: accessible text (`text`, `notext`), data (`sql`, `entity`, `item`), files, the log, or a region of the window (`changed`, `restored`), each polled for up to 5 s (`within 30 …` for longer); see `scripts/interact.py`. Use a plain `wait` only where nothing can be observed (before a check that something doesn't happen), with a comment saying why. Add a steps file for every flow you change. While working, run the ones for the area you touched (`make check-ui STEPS="scripts/steps/tasks-*.txt"`); run the full suite before merging.
- Never show the app on the user's screen. Agents don't run `make dev`, `make hot`, `make run`, `cargo run`, the built binary or any watcher (`watchexec`, `cargo watch`) on the desktop's display: those are the user's own, started by the user (the make targets refuse in agent shells). To see the app, use `make screenshot` (or another headless display with `DISPLAY` and `WAYLAND_DISPLAY` pointed at it). Unset `DISPLAY` and `WAYLAND_DISPLAY` for anything else that could open a window; `make test`, `lint` and `check` do. Stop only the processes you started, never every `agent-hub`.
- Build, check and package directly on the host: run `make check`, `make build` and `make appimage` there, with rustup's cargo (it follows `rust-toolchain.toml`). The system `-devel` packages are on the host (README.md, Building); don't wrap commands in a toolbox or container.
- Every worktree builds into its own target folder: leave `CARGO_TARGET_DIR` unset (each checkout's `target/`) or set it to that worktree's own `target`, never another checkout's. Two checkouts sharing one target folder overwrite each other's crates (same crate names, different sources) and break both builds. Scripts and Make targets take paths from the checkout they run in, never a fixed path to one checkout.

## Fake agent scripts

The session tests in `ar-claude` (`tests/lifecycle.rs`, `tests/shutdown.rs`) launch `ar-fake-agent` through the Claude adapter, so `ar-agents` keeps depending on no adapter. Give each
session a working directory with a `fake-agent.jsonl` file, one step per line. The test helper
prepends the two Claude handshake checks. A `wait` checks the next stdin line against a JSON
pattern, allowing extra object fields, and an `emit` writes its `line` to stdout. For example:

```jsonl
{"step":"wait","matching":{"type":"user","message":{"content":"hello"}}}
{"step":"emit","line":{"type":"result","subtype":"success","is_error":false}}
{"step":"wait_eof"}
```

Other steps are `sleep` with `ms`, `exit` with `code`, `crash` with a nonzero `code` and
`stderr`, and `hang` with optional `child: true` for process-group checks. A `permission` step
takes `request_id`, `tool`, `input`, and `allow` and checks the reply before continuing.
`expect_resume` checks that the adapter passed `--resume` with the given `id`.

## Changelog and releases

Describe every user-facing change in `CHANGELOG.md` under `## [Unreleased]` (`Added` / `Changed` / `Fixed` / `Removed`), written for users. Release with every change pushed to `main`: CI turns each new `Cargo.toml` version into a GitHub release, and a push without a version bump publishes nothing:

1. Bump `version` in `Cargo.toml` (semver: patch for fixes, minor for features, major for breaking changes) and run `cargo build` to update `Cargo.lock`.
2. Rename `## [Unreleased]` to `## [x.y.z] - YYYY-MM-DD`. It becomes the release notes.
3. Add `<release version="x.y.z" date="YYYY-MM-DD"/>` at the top of `<releases>` in `data/io.github.ralphnajm.AgentHub.metainfo.xml`.
4. `make check` verifies steps 2 and 3.

A version with a pre-release suffix (`1.0.0-alpha.1`) is published as a GitHub pre-release, which the install script skips and Check for Updates only offers on its Pre-releases channel; give its AppStream `<release>` `type="development"`.

## Developer guide

See [Architecture](docs/architecture.md) for the crate dependency map, the thread and
session lifecycle, the app's MCP and IPC interfaces, and the on-disk formats.

## Conventions

- The code is a Cargo workspace. The libraries under `crates/` are GPUI-free, each with one job and unit tests: `ar-repo` (git, diffs, workspaces), `ar-agents` (the agent-neutral interface: sessions, events, transcripts), one adapter crate per agent CLI (`ar-claude`, `ar-codex`), `ar-tools` (the MCP server the app gives sessions), `ar-store` (settings and threads on disk), `ar-tasks` (task rules and storage), `ar-orbs` (orb geometry), `ar-voice` (voice input: recording and transcription), `ar-data` (the data layer: one SQLite database written only through actions). The app crate (`src/`) holds the UI (`src/ui/`), the thread runner (`src/runner.rs`) and `src/agents.rs`, the only place that maps an agent to its adapter. Crates depend downward only: adapters on `ar-agents`, never on each other or on the app.
- Agents are driven through their structured stdin/stdout protocol (Claude Code: `claude -p` with stream-json; Codex: `codex app-server` with JSON-RPC), never by scraping a terminal. Each agent is a `Protocol` in its own adapter crate (`crates/ar-claude`) translating to the agent-neutral `Event`s the UI shows; the UI never sees agent-specific JSON. Keep user-facing text agent-neutral except where it names the agent. An adapter implements `ar_agents::Adapter` (launch sessions, check readiness: supported version, signed in) and reads the CLI's output as typed messages that ignore what they don't know (`crates/ar-claude/src/wire.rs`); test it against real output recorded under `tests/fixtures/<cli version>/` (see the README there), with personal data removed.
- Log with `tracing` (never `eprintln!`/`println!` outside `main`'s argument errors); the app writes it to `~/.local/state/agent-hub/logs`. Errors the user can act on show in the thread (an error card, with a hint from the adapter's `Adapter::hint`).
- Agent processes run under `ar_agents::supervisor`: each in its own process group, recorded on disk while it runs, ended with the app (and reaped after a crash). Don't spawn agent CLIs any other way.
- Use the user's installed agent CLIs with their own login and settings; don't bundle an agent or call model APIs directly.
- MCP servers are the app's own (`ar_store::mcp`), given to each session at launch as its only servers (Claude Code with `--strict-mcp-config`, so no account connectors; Codex with its own turned off; see [Architecture](docs/architecture.md#mcp-servers)). The agents' servers come in only through an import the user chooses (setup or Settings), never by themselves. Never write an agent's configuration files, and never put a secret value in an action, an effect, a log line or a file other than the keyring's fallback.
- Git is accessed through the `git` CLI with `--no-optional-locks` so refreshes never touch the index (which would retrigger the watcher).
- Local first (see [Architecture](docs/architecture.md#local-first)): the local store is the source of truth, and the UI reads only local data, never waiting on the network. Persist and restore all app state (open projects and threads, panels and their sizes, selections, scroll positions, unsent drafts, filters, the window). Integrations sync into the local store in the background, and writes go local first, then out through a retried, idempotent outbox. Everything works offline, with a sync status per integration.
- Review state is stored under XDG data dirs, never in the reviewed repository, except the ref that keeps what an open review shows from being collected (`refs/agent-hub/reviews/<id>/head`). A review shows committed work (see [Architecture](docs/architecture.md#reviews)); in check-ui fixtures, `scripts/commit-work.sh` commits the demo project's changes on a branch as an agent would, and the fake `claude` squash-merges an approved branch when told to. Everything the app keeps on disk goes through `ar_store::durable`: atomic writes, a schema version in every file with migrations from older ones (add one rather than changing a format in place), unreadable files set aside. Threads are append-only JSONL logs (`ar_store::threads`).
- Ticket statuses are Backlog, To do, In development, In review, Done and Cancelled. Blocked is a sidebar filter for tickets with open `blocked_by` relations. Add blockers through Relations or `task_update.add_blocked_by` and explain why in a comment. Tickets can start with open blockers.
- Changing how something is stored in `hub.db` is adding a data migration: a script in `src/migrations/` named `<yyyy_mm_dd>_<what it converts>.rs`, with a doc comment saying what and why, listed in `migrations::SCRIPTS`. It runs at every start, so it must be idempotent and cheap with nothing to do: find the rows still in the old shape with one indexed query or a cheap scan, convert only those through `Run::apply` (which backs the database up first), and return how many it converted; give it a test that converts old rows and does nothing the second time. Keep the domain code free of legacy branches: it reads and writes only the current shape. Tables and indexes change through `ar_data::migrate::STEPS` instead (see [Architecture](docs/architecture.md#data-migrations)).
- Target Linux, macOS and Windows: no platform-specific code outside `cfg` blocks with a fallback. `gpui` and `gpui_platform` are pinned to the exact `gpui-pre` version `gpui-component` needs; upgrade them together.
- Follow `DESIGN.md` for every UI change: frosted glass over deep blue, negative space, labels instead of explanations, whole cards and rows as click targets. One top bar (the window's title bar) with state and actions on the right; build on gpui-component's widgets.
- Minimum sizes: text 12px (only for badges, times and hints; 14/16 otherwise), icons 14px. Take sizes from `ui::sizes` (`Text`, `IconSize`), never GPUI's `text_*()` helpers, `.xsmall()` or hard-coded sizes; `ui::sizes::tests` fails otherwise.
- Everything is themable: take every color, font and radius from `cx.theme()`, never hard-code them. The built-in themes are in `themes/` (gpui-component's theme format); dark is the default.
- Give things icons: Lucide only, through `ui::icons::{IconName, icon}` sized with `IconSize`, and each agent's logo (`ui::assets::agent_logo`, monochrome SVGs in `assets/icons/agents/`, tinted by the theme).
