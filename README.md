<div align="center">

<img src="data/icons/hicolor/scalable/apps/io.github.ralphnajm.AgentReview.svg" width="96" alt="">

# Agent Review

**One app on top of the coding agents installed on your machine: tell them what to build, follow their work, and review it.**

[![CI](https://github.com/ralphnajm/agent-review/actions/workflows/ci.yml/badge.svg)](https://github.com/ralphnajm/agent-review/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/ralphnajm/agent-review)](https://github.com/ralphnajm/agent-review/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

</div>

Agent Review doesn't bring its own agent. It finds the coding agent CLIs you already use, such
as Claude Code, and drives them for you, with your own login, subscription, settings, skills
and plugins. You chat with the agent in a native window instead of a terminal, and review the
code and the product it builds right where you asked for it.

It's built with Rust and [GPUI](https://www.gpui.rs), the GPU-accelerated UI framework of the
Zed editor, with [gpui-component](https://github.com/longbridge/gpui-component): no Electron,
and the same look on Linux, macOS and Windows.

> **Early days.** Agent Review is changing from a review tool beside your agent into the app
> you work with your agents in. Today it chats with Claude Code; the review views (the code
> changes and the running product) are being rebuilt for the new app, and more agents follow.

## Usage

Open a project in Agent Review from a terminal:

```sh
agent-review path/to/project
```

It finds the agents installed on your machine (Claude Code for now: the `claude` command) and
asks what to work on. Your first message starts the agent in the project's folder. Attach
files and images to a message with **+**, by pasting them or by dropping them on the message box. Its replies
stream in as it writes them, and every tool it uses shows in the conversation. When the agent
asks to run a tool that your Claude Code settings don't already allow, **Allow** or **Deny** it
right there.

### Themes

Agent Review opens in its own dark theme, and every color, font size and corner radius comes
from the theme, so a theme file restyles the whole app. Put theme files in
`~/.config/agent-review/themes/`, in [gpui-component's theme
format](https://github.com/longbridge/gpui-component/tree/main/themes) (the built-in one is
[`themes/agent-review.json`](themes/agent-review.json)), and pick one by name with `"theme"` in
`~/.config/agent-review/settings.json`. Changes to the files show right away.

## Installation

### From source

With the [build dependencies](#building) installed:

```sh
make install PREFIX=~/.local    # just for you; "Agent Review" then shows up in app search
sudo make install               # system-wide, into /usr/local
```

To build a package yourself:

```sh
cargo install cargo-generate-rpm && make rpm   # target/generate-rpm/*.rpm
cargo install cargo-deb && make deb            # target/debian/*.deb
```

## Development

### Building

Rust comes from [rustup](https://rustup.rs); `rust-toolchain.toml` pins the latest stable
release, so local builds and CI use the same compiler. Other build dependencies:

```sh
# Fedora
sudo dnf install rustup libxkbcommon-devel libxkbcommon-x11-devel wayland-devel vulkan-loader-devel fontconfig-devel freetype-devel libxcb-devel libX11-devel desktop-file-utils appstream
# Ubuntu
sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig-dev libfreetype-dev libxcb1-dev libx11-xcb-dev desktop-file-utils appstream
```

| Command | What it does |
| --- | --- |
| `make run` (or `cargo run -- <project>`) | Run a debug build |
| `make check` | rustfmt check, clippy (pedantic, warnings as errors), tests, and desktop/AppStream validation |
| `make fmt` | Format the code |
| `make release` | Optimised build (thin LTO, stripped) |

CI (`.github/workflows/ci.yml`) runs `make check` on Ubuntu 24.04 and builds the `.deb` and
`.rpm` packages for every push and pull request.

### Project layout

```
src/
  core/         UI-independent logic, unit tested
    agent/        the agents on the machine, and sessions with them
      mod.rs        detection, the agent's process, and the agent-neutral events
      claude.rs     Claude Code's stream-json protocol
    chat.rs       a conversation as the chat shows it, built from a session's events
    projects.rs   the user's projects, found from where they used their agents
    workspace.rs  projects and their threads, and where threads are saved
    files.rs      a thread's workspace: its folder, branch, changes and files
    mcp.rs        the tools each agent session gets (`agent-review --mcp-tools`)
    ipc.rs        how those tools reach the running app
    orbs.rs       the orbs' geometry, ported from thinking-orbs
    git.rs, diff.rs, split.rs, align.rs, review.rs, ...
                  git access, diffs and review state, for the review views being rebuilt
  ui/           GPUI views
    assets.rs     the icons (Lucide, from gpui-component) and the agents' logos
    beam.rs       the beam that travels around where the agent is working
    orb.rs        the orbs that show what the agent is doing
    chat.rs       a thread: conversation, tool calls and their permission prompts, message box
    files.rs      the file viewer: a workspace's changes, files, and a file's diff or contents
    sidebar.rs    the projects and their threads
    workspace.rs  the window: sidebar, open thread, and a session per thread
    setup.rs      first-run setup: the agents to use, then the projects
    theme.rs      loads the themes and installs the chosen one
DESIGN.md       how the app looks, moves and speaks
themes/         the built-in themes
assets/         the agents' logos (from Simple Icons, CC0)
data/           desktop entry, AppStream metadata, icons
```

### Releasing

Describe every user-facing change in `CHANGELOG.md` under `## [Unreleased]` as you make it.
To release:

1. Bump `version` in `Cargo.toml` following [Semantic Versioning](https://semver.org/): patch
   for fixes, minor for new features, major for breaking changes. Run `cargo build` so
   `Cargo.lock` picks up the new version.
2. Rename `## [Unreleased]` in `CHANGELOG.md` to `## [x.y.z] - YYYY-MM-DD`.
3. Add a matching `<release version="x.y.z" date="YYYY-MM-DD"/>` entry at the top of
   `<releases>` in `data/io.github.ralphnajm.AgentReview.metainfo.xml`.
4. Run `make check` (it fails if the changelog or metadata entry is missing), commit and push.

When the build succeeds, CI creates the `vx.y.z` tag and a GitHub release with the packages
attached and the changelog section as its notes. Pushing without a version bump only runs
the checks, because that version already has a release.

## Contributing

Bug reports, ideas and pull requests are welcome. Please run `make check` before opening a
pull request, and add a line to `CHANGELOG.md` if users will notice the change.

## Who built this?

Agent Review is written by [Claude](https://claude.com/claude-code), and designed, reviewed
and managed by humans. Yes, an app for working with coding agents was itself written by a
coding agent. The humans decide what gets built, read the diffs and leave the
comments; Claude writes the code and gets the feedback. That's exactly the loop the app is
for, so it gets a lot of dogfooding.

## License

[MIT](LICENSE). The orbs and the beam are ported from [Libraries.dev](https://libraries.dev)'s thinking-orbs and
border-beam (MIT); see [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
