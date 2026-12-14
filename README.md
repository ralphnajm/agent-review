<div align="center">

<img src="data/icons/hicolor/scalable/apps/io.github.ralphnajm.AgentHub.svg" width="96" alt="">

# Agent Hub

**Work with the coding agents installed on your machine, track their tasks, and inspect their changes.**

[![CI](https://github.com/ralphnajm/agent-review/actions/workflows/ci.yml/badge.svg)](https://github.com/ralphnajm/agent-review/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/ralphnajm/agent-review)](https://github.com/ralphnajm/agent-review/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

</div>

Agent Hub runs your installed Claude Code CLI with your own login, settings, skills and
plugins. It detects Codex too. Claude Code is the adapter that can run sessions today.

It's built with Rust and [GPUI](https://www.gpui.rs), the GPU-accelerated UI framework of the
Zed editor, and [gpui-component](https://github.com/longbridge/gpui-component). The app
targets Linux, macOS and Windows. The packaging targets below build Linux packages.

> **Formerly Agent Review.** The GPUI rewrite renamed the command and package to
> `agent-hub` and the desktop app ID to `io.github.ralphnajm.AgentHub`. The GitHub
> repository is still `ralphnajm/agent-review`. On startup, Agent Hub moves each old
> XDG config, data, state or cache folder from `agent-review` to `agent-hub` if the new
> folder is absent. `AGENT_REVIEW_LOG` and `AGENT_REVIEW_TRACE` are fallbacks for
> `AGENT_HUB_LOG` and `AGENT_HUB_TRACE`.

## Usage

Install and sign in to [Claude Code](https://claude.com/claude-code) (version 2.1.0 or
later), then open a repo from a terminal.

```sh
agent-hub path/to/repo
```

When you add a folder outside Git, Agent Hub offers to run `git init` in it. Cancel leaves it
off the repo list. Opening an older saved folder outside Git offers the same option and keeps
its chats and settings.

On the first launch, Agent Hub lets you choose agents and suggests repos from your
Claude Code and Codex history. The first message in a thread starts its session. In a repo,
agents get guidance to work on their own branches and keep them current before review and merge.

- **Conversations.** Follow streamed replies, tool output, inline diffs and subagent runs.
  Answer an agent's questions one at a time in place of the message box, picking options or
  writing your own answer; approve a plan or decide tool permissions in the thread. When a tool
  offers a permission rule, **Always allow** saves it for that repo.
- **Messages.** Attach files and images with **+**, paste or drag and drop. Use **@** to pick
  paths, threads or subagents, and **/** for agent commands and skills. Send messages
  during a turn, which the agent takes in at its next step, resume held messages after a
  stop or failure, or edit and resend your last message.
- **Voice input.** Hold the microphone in the message box, or Ctrl+Shift+Space, and talk;
  letting go puts the text at the cursor. It records with the system's recorder (PipeWire,
  PulseAudio or ALSA on Linux, SoX elsewhere) and transcribes with OpenAI, so it needs an
  OpenAI API key in Settings › Agents, kept in the system keyring. Neither Claude Code nor
  Codex lets other apps use its speech-to-text yet.
- **Threads and worktrees.** Switch threads while the agent keeps working. Reopen saved
  conversations across restarts. Start a thread in its own Git worktree and inspect
  changed files, diffs and file contents in the thread's file viewer.
- **Tasks.** Use the board or list to track assignments, blockers, subtasks and outcomes.
  Move a task to In development to start its assigned agent, or create a task from a
  thread. Without an assignment, it starts on the first enabled agent in Settings,
  falling back to Claude Code. Move a task to Planning and a planner reads the code and
  writes its plan for you to approve or send back first. Claude Code works on Sonnet, and Codex
  runs its recommended model. You can name a model
  or ask for the strongest one. A thread paused by a usage limit waits for the reset
  and offers to continue with the other agent when it has room.
- **Repos.** See every repo you added with its branch, browse its files and read them with
  syntax highlighting, and open a repo's overview: its remote and worktrees, the agents'
  included.
- **Agents working together.** Agents and bots message each other's threads directly, get
  the replies back by themselves, and watch other threads to hear when they finish, ask
  something or fail.
- **Bot scripts.** A bot writes small scripts in its home's `scripts/` for routine checks that
  would otherwise cost it a turn. They call Agent Hub as the bot (`agent-hub call <tool>`), wake it
  with `agent-hub notify` only when something needs judgment, and run on an automation's schedule
  or events, shown as processes you can stop. They have the bot's rights and no more, are limited
  to 60 calls a minute, and stop while their bot is paused or deleted.
- **MCP servers.** Keep one list of MCP servers for every agent, available everywhere:
  every chat, ticket worker and bot, in every repo, reaches each server that's on through one
  gateway (a tool to search their tools, a tool to call one), so adding servers doesn't grow
  what every session starts with. Secrets are in the system keyring.
- **Repo settings.** Inspect the agent's configuration for a repo.
- **Settings.** Ctrl+, (⌘, on macOS) opens the app's settings: theme and text size, the
  agents’ commands and permission mode (Auto or Full access), shortcuts, and the app’s folders.
  Search finds any setting. New chats use the agent’s own model and effort unless you pick
  them in the message box.

When the agent asks you to review its work (its `request_review` tool), the review shows as a
card in the thread and waits for you in Tasks. A ticket has one review, like a pull request: it
shows what the agent committed on its branch, and stays open through the agent's updates. The
agent names the target branch on its first request. The Overview records the head commit for
each request, lists any conflicts with the current target, and disables **Merge** until the
agent resolves them. Open
it to go through its files, comment on any line or file, and on the whole from its Overview,
mark each file viewed as you go, then **Approve** or **Request changes**. Your comments are
threads: the agent replies in them, either of you resolves them, and one whose lines changed
since shows as outdated. When you approve, the agent squash-merges the branch into its base branch as one
commit and the ticket is done.

### Themes

Agent Hub opens in its own dark theme; Settings › Appearance switches to its light theme or
follows the system. Every color, font size and corner radius comes from the theme, so a theme
file restyles the whole app. Put theme files in `~/.config/agent-hub/themes/`, in
[gpui-component's theme format](https://github.com/longbridge/gpui-component/tree/main/themes)
(the built-in ones are in [`themes/agent-hub.json`](themes/agent-hub.json)), and pick one by
name in Settings › Appearance › Theme file; it's used while the app is in that theme's mode. Changes to the files show right away.

## Installation

### Linux packages

The [releases page](https://github.com/ralphnajm/agent-review/releases) contains the
published builds. The [install script](scripts/install.sh) uses the latest stable release
and installs its x86-64 `.deb` with APT or `.rpm` with DNF. Build from source to use
the GPUI rewrite from this branch.

### AppImage on x86-64 Linux

With the [build dependencies](#building) installed, run `make appimage`. It builds the
release on the host and writes `target/AgentHub-<version>-x86_64.AppImage`. The build bundles
the app libraries missing from the host and uses the host's glibc and graphics
stack. It caches the pinned AppImage packager and runtime under `target/`.

Run `make install-appimage` to install or replace `~/Applications/AgentHub.AppImage`
and add **Agent Hub** to the app launcher. On replacement the running instance
keeps its build until it exits, and the previous image is saved as
`~/Applications/AgentHub.previous.AppImage` for rollback. Launch that file
directly to use the previous build. `make uninstall-appimage` removes both
images and their launcher and icons. Installation and removal need no sudo.

If you still have the old system-wide RPM, remove it with
`sudo dnf remove agent-review`. The AppImage uses the host's `PATH` for
`gh`, `claude`, and `codex`. The version and Git commit are shown in
**Settings > About** and when you hover over **Agent Hub** in the title bar.

### From source

With the [build dependencies](#building) installed:

```sh
make install PREFIX=~/.local    # just for you; "Agent Hub" then shows up in app search
sudo make install               # system-wide, into /usr/local
```

To build a package yourself, use the corresponding Cargo tool. RPM packaging also
requires Fedora's `rpm-build`.

```sh
cargo install cargo-generate-rpm && make rpm   # target/generate-rpm/*.rpm
cargo install cargo-deb && make deb            # target/debian/*.deb
```

## Development

### Building

Install [rustup](https://rustup.rs) and update the stable toolchain. The workspace requires
Rust 1.100 or newer. Install Git, Make, a C compiler and the native development packages
for your distribution.

```sh
# Fedora
sudo dnf install git make gcc rustup libxkbcommon-devel libxkbcommon-x11-devel wayland-devel vulkan-loader-devel fontconfig-devel freetype-devel libxcb-devel libX11-devel desktop-file-utils appstream
# Ubuntu
sudo apt install git make build-essential libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig-dev libfreetype-dev libxcb1-dev libx11-xcb-dev desktop-file-utils appstream
```

Then build and check from the checkout, directly on the host. rustup installs the toolchain
and components `rust-toolchain.toml` asks for on first use.

```sh
make build
make check
```

| Command | What it does |
| --- | --- |
| `make build` | Compile the debug binary |
| `make`, `make all`, `make release` | Compile the locked, optimised release build (thin LTO and stripped) |
| `make run ARGS=path/to/repo` | Open the debug app on your desktop |
| `make dev ARGS=path/to/repo` | Rebuild and restart on saved changes with `watchexec` |
| `make hot ARGS=path/to/repo` | Hot-patch changes with the Dioxus CLI (`dx`) |
| `make screenshot NAME=thread ARGS=path/to/repo` | Capture the built app on a private headless display |
| `make check` | Check third-party notices, formatting, lint, tests, desktop files and release metadata |
| `make check-ui` | Run the headless UI flows in parallel against recorded agent sessions |
| `make licenses` | Regenerate the bundled third-party notices |
| `make fmt`, `make fmt-check` | Format Rust code or verify its formatting |
| `make lint`, `make test` | Run workspace Clippy with warnings as errors or run workspace tests |
| `make validate`, `make check-version` | Validate desktop and AppStream files or verify the changelog and AppStream version entries |
| `make install`, `make uninstall` | Install or remove the app under `PREFIX` (default `/usr/local`) |
| `make deb`, `make rpm` | Build Linux packages |
| `make appimage` | Build the x86-64 AppImage on the host |
| `make install-appimage`, `make uninstall-appimage` | Install or remove the AppImage for the current user |
| `make clean` | Remove Cargo build output |

`make run`, `make dev` and `make hot` open the app on the desktop and refuse
to run in agent shells. For a screenshot, build first and run the screenshot
target.

```sh
make build
make screenshot NAME=thread ARGS=path/to/repo
```

To capture the AppImage on the host's private display, use
the screenshot target with the built image.

```sh
make screenshot NAME=appimage BIN="target/AgentHub-$(scripts/version.sh)-x86_64.AppImage"
```

The script uses headless Mutter with Xwayland, a private D-Bus session, `xprop` and
ImageMagick's `import`. It saves `target/headless/thread.png` and
`target/headless/thread.log`, keeps app data under `target/headless/xdg`, and
stops the app and display when it finishes. See [the script](scripts/screenshot.sh)
for options including `WAIT`, `SIZE` and `HEADLESS_XDG`.

### Headless UI checks

`make check-ui` clicks through the built app headless, running each steps file
under `scripts/steps/` against a fresh demo repo and a stand-in for Claude Code
that replays recorded sessions. Build first with `make build`. While working on a
flow, run the steps files for that area. Run the full suite before merging.

```sh
make check-ui STEPS="scripts/steps/tasks-*.txt"
make check-ui
make check-ui JOBS=1
```

By default, the runner uses half the available CPUs, rounded down, with one to six
workers. Set `JOBS` to choose another limit. Each steps file gets a fresh repo
and its own Xvfb display, D-Bus session, and XDG directories. Setup lines
(`# setup: command`), `sh` steps and the app share the fixture's `HOME` and Git
config, seeded with the demo identity and `main` as the default branch. Results
print in completion order. Screenshots, logs and fixtures are under
`target/headless/ui/<name>/`.

Steps start as soon as the app window has painted. Use `text` and `notext` for
accessible labels, `sql`, `entity` and `item` for persisted data, and `log` for
app output. The default timeout is five seconds. Prefix a condition with
`within SECONDS` for a longer wait. Text checks use Linux AT-SPI and Python's
`pyatspi` module. A plain `wait MS` is only for the moments nothing can be
observed, such as before checking that something doesn't happen. See
[the step reference](scripts/interact.py).

[CI](.github/workflows/ci.yml) runs `make check` on Ubuntu 24.04 and builds the
`.deb` and `.rpm` on pushes to `main` and on pull requests.

### Source layout

See [Architecture](docs/architecture.md) for the workspace crates, session flow, MCP
tools and storage, and [DESIGN.md](DESIGN.md) for UI conventions.

### Releasing

Describe every user-facing change in `CHANGELOG.md` under `## [Unreleased]` as you make it.
To release:

1. Bump `version` in `Cargo.toml` following [Semantic Versioning](https://semver.org/): patch
   for fixes, minor for new features, major for breaking changes. Run `cargo build` so
   `Cargo.lock` picks up the new version, then run `make licenses`.
2. Rename `## [Unreleased]` in `CHANGELOG.md` to `## [x.y.z] - YYYY-MM-DD`.
3. Add a matching `<release version="x.y.z" date="YYYY-MM-DD"/>` entry at the top of
   `<releases>` in `data/io.github.ralphnajm.AgentHub.metainfo.xml`.
4. Run `make check` (it fails if the changelog or metadata entry is missing), commit and push.

When the build succeeds, CI creates the `vx.y.z` tag and a GitHub release with the packages
attached and the changelog section as its notes. Pushing without a version bump only runs
the checks, because that version already has a release.

## Contributing

Bug reports, ideas and pull requests are welcome. Please run `make check` before opening a
pull request, and add a line to `CHANGELOG.md` if users will notice the change.

Run `make install-cargo-about` to install the pinned notice generator. Run `make licenses`
whenever `Cargo.lock`, `about.toml`, or the bundled-asset notices in `about.hbs` change.

## Who built this?

Agent Hub is written by [Claude](https://claude.com/claude-code), and designed, reviewed
and managed by humans.

## License

[MIT](LICENSE). See [Third-party notices](THIRD-PARTY-NOTICES.md) for bundled assets and Rust dependencies.
