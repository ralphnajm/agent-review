# Chat audit: what the thread view has, and how to close the gaps

Audit of commit `6c354b1` (branch `ralphnajm/audit-chat`, off the GPUI rewrite). No code was changed.
Read: `src/ui/{chat,workspace,sidebar,files,mod}.rs`, `crates/ar-agents/src/{lib,transcript}.rs`,
`crates/ar-claude/src/{lib,wire}.rs`, `crates/ar-tools/src/{mcp,ipc}.rs`, the 2.1.332 fixtures and
`scrub.py`, and the gpui-component 0.12 / gpui-base 0.12 sources the app builds on.

Legend: **exists**, **partial**, **missing**. Line numbers are at `6c354b1`.

## Things to know first

- **`src/ui/chat.rs` is one 1,300-line file** holding the view, the transcript items, tool cards, the
  composer, the model picker, the context ring and the header. Almost every gap below lands in it, so
  splitting it is work package 0. Without the split, nothing below can run in parallel.
- **The adapter throws away most of what Claude Code tells it.** `wire.rs` reads only `init`'s session
  id and model, and `initialize`'s models. `scrub.py:21-27` also strips `slash_commands`, `skills`,
  `agents`, `plugins`, `mcp_servers` from `init` and `commands`/`agents`/`account` from the
  `initialize` answer. Thinking blocks, `compact_boundary` and subagent messages (`parent_tool_use_id`,
  `lib.rs:199,208,226`) are dropped too. Slash commands, skills, MCP status, subagents and thinking all
  start with **re-recording the fixtures with `scrub.py` keeping those keys**.
- **gpui-component already has most of the widgets we need:**
  - `Textarea::token(..)` / `on_token_click` with `InlineTokenSpan` and `set_tokens` (gpui-base
    `input/base/inline_tokens.rs`) for atomic chips inside the text: `@file` chips.
  - A `CompletionProvider` trait (gpui-base `input/editor/lsp/completions.rs`) and a `Command`
    palette with groups, filtering and match highlighting (`command/`), for the pickers.
  - `TextView::code_block_actions` (copy button) and `on_link_click` for clickable paths.
  - `clipboard::Clipboard`, a copy button with a "copied" state.
  - `ar_repo::align::runs` already aligns old/new lines for a diff.
- **Tasks and bots don't exist anywhere in the codebase** (no type, store, or UI). They need a product
  definition first. The picker below leaves a group slot for them but doesn't invent them.

## Audit

### File references

| Item | Status | Where | What's needed |
|---|---|---|---|
| `@` opens a fuzzy file/folder picker over the thread's workspace | missing | `chat.rs:846` composer; `Folder` in `files.rs:30` | A file index of the thread's workspace (`git ls-files -co --exclude-standard` + derived folders) in `ar-repo`, a fuzzy ranker, and a picker popover anchored to the caret, opened by `@` |
| The reference shows as a chip | missing (chips only for attachments above the text, `chat.rs:848-877`) | composer | An atomic inline token in the `Textarea` (`Textarea::token`), with a file/folder icon and the file name |
| It goes to the agent as `@path` | missing | `ar-claude/src/lib.rs` `content_blocks` (line 338) sends attachments as an "Attached files:" list of absolute paths | Serialize tokens as `@relative/path` (folders as `@dir/`) in the message text. Claude Code resolves `@path` itself. Keep `Attachment::Path` for files outside the workspace |
| Paths in agent output are clickable and open the file viewer at the line | missing | `chat.rs:633` renders `TextView::markdown` without link handling | Linkify `path` / `path:line` / `path#Lnn` tokens that exist in the workspace, then `on_link_click` → `ChatView::reveal` (exists, `chat.rs:280`; the viewer already scrolls to a line) |
| Paths in tool calls are clickable | missing | `render_tool`, `chat.rs:670`; the summary is plain text | Make the summary of Read/Edit/Write/Grep targets a link to `reveal(path, line)` (`offset` from Read's input) |
| User messages show their references as chips | missing | `Item::User` renders text verbatim (`chat.rs:628`) | Render `@path` in sent messages as the same chip, clickable |

### Mentions beyond files

| Item | Status | Where | What's needed |
|---|---|---|---|
| One picker, grouped results | missing | — | A mention source trait (`files`, `folders`, `threads`, `agents`, later `symbols`), with results merged into one `Command` list with group headers |
| Other threads (summary or transcript) | missing | threads are in `ar_store::threads`; titles in the sidebar | `@thread` chip. On send, export the thread to `<scratch>/threads/<id>.md` (title, plan, messages, tool summaries; the whole transcript, never the raw tool output) and send `@<that path>`. That keeps it out of the context until the agent reads it. "Summary" is a later toggle |
| Tasks | missing (no concept in the app) | — | Define tasks first. The picker gets a group slot |
| Bots/agents (`@bot` hands the message to it) | missing | `AgentKind` has Claude and Codex; no bots | v1: Claude Code subagents (`.claude/agents`, `~/.claude/agents`, plugins) as `@agent-<name>`, which Claude Code itself routes to the subagent. Handing a message to *another CLI agent* needs the bot/task model above |
| Symbols | missing | — | Later. Needs an index (ctags or LSP); out of scope now |

### Attachments

| Item | Status | Where | What's needed |
|---|---|---|---|
| Paste images | exists | `chat.rs:477` `paste`, `ClipboardEntry::Image` → `Attachment::Image` (base64 block) | — |
| Paste files (file manager copies, `file://` text) | exists | `pasted_paths`, `transcript.rs` | — |
| Drop files and images | exists (on the message box only) | `chat.rs:930` `on_drop` | Accept the drop over the whole conversation column, not only the box |
| + button picker | partial | `chat.rs:462`, `directories: false` | Allow folders too |
| Sent images visible in the transcript | partial | `Item::User.attachments` holds labels only ("Image") | Save pasted images to `<scratch>/attachments/<hash>.<ext>` and keep the path in the item, so the transcript shows thumbnails that survive a restart |

### Slash commands

| Item | Status | Where | What's needed |
|---|---|---|---|
| Agent's own and project's custom commands | missing | `wire.rs` ignores `init.slash_commands` and `initialize.commands` | Decode commands (name, description, argument hint, and whether they come from the project, the user or a plugin) into a new agent-neutral `Capabilities` event. Before the session starts, read the same from disk through the adapter (`.claude/commands`, `~/.claude/commands`, skills) |
| Picker | missing | composer | `/` at the start of the message opens the picker. Picking inserts `/name ` and shows its argument hint as a placeholder. Sent as plain text (stream-json runs commands and skills). Interactive-only built-ins (`/model`, `/config`…) are filtered out: the `init` list is what `-p` accepts |

### Skills

| Item | Status | Where | What's needed |
|---|---|---|---|
| List the agent's skills (user, project, plugin) | missing | not decoded (`init.skills`) | Part of `Capabilities`, with each skill's source |
| Invoke via `/` or `@` | missing | — | Skills appear in the `/` picker (as `/skill-name`) and in `@` under "Skills" |
| Show in the transcript when used | partial | the `Skill` tool shows as a generic card with raw JSON summary (`ar-claude lib.rs:499` `summary` has no `Skill` case) | `kind`/`summary` for `Skill` (summary = skill name). The card reads "Skill · name" with a `Sparkles` icon |
| Per-project settings view | missing | — | In the project settings view (WP-R) |

### MCP servers

| Item | Status | Where | What's needed |
|---|---|---|---|
| Per-thread and per-project view of servers and tools with status | missing | `init.mcp_servers` (name + status) dropped | Decode `mcp_servers` (connected / failed / needs-auth / pending) into `Capabilities`; tools come from `init.tools` grouped by `mcp__<server>__`. Shown in a hover card from a plug icon in the thread header and on the project settings view |
| Enable/disable per project | missing | — | Write `disabledMcpjsonServers` / `enabledMcpjsonServers` in `.claude/settings.local.json` through the adapter (`Adapter::set_mcp_enabled`), applied at the next session start. Live toggling uses the `mcp_toggle` control request where the CLI supports it (needs a recording to confirm) |
| Add a server | missing | — | Small form (name, command or URL, scope: project/user) that runs `claude mcp add …` through the adapter |
| Start sign-in | missing | — | v1: a "needs sign-in" status with a hint (`claude` → `/mcp`). v2: the CLI's own authenticate control request, if a recording shows it |
| MCP tool calls show the server name | missing | names shown raw (`mcp__server__tool`, `chat.rs:703`) | The adapter splits the name: `ToolCall { server: Option<String>, name: "tool" }`. The card shows the tool name with a muted server badge |

### Hooks, settings, subagents

| Item | Status | Where | What's needed |
|---|---|---|---|
| Hooks and settings visible per project (read-only) | missing | — | Adapter reads the merged settings (`~/.claude/settings.json`, `.claude/settings.json`, `.claude/settings.local.json`): permission rules, hooks by event, env names (not values), model. Shown in the project settings view |
| Subagents shown in the transcript | missing | subagent messages are dropped (`lib.rs:199,208,226`); the `Task`/`Agent` call shows as one card | Keep `parent_tool_use_id` as `ToolCall.parent`. The Task card shows the subagent type (from `subagent_type`), its description, a live count of its tool calls, and nests its calls (collapsed) under it |

### Turn control

| Item | Status | Where | What's needed |
|---|---|---|---|
| Stop | exists | `chat.rs:530` `stop`, the send button turns into Stop (`chat.rs:892`); interrupt control request | Add Escape as a shortcut (see Keyboard) |
| Queue a message while running | missing | `can_send` is false while busy (`chat.rs:334`) | While busy, Enter queues instead of being disabled. The queued messages show as chips above the box (removable, editable), and the first one is sent on `TurnFinished` without an error. The send button is still Stop. `stream-json` accepts input mid-turn, but sending it right after the turn ends is predictable |
| Edit and resend the last message | missing | — | Hover action on the last user message. v1 (no protocol work): stop if running, put the text and attachments back in the box, and drop the items after it from the view with a "Edited" notice; the agent session continues. v2: real rewind with `--resume-session-at <message uuid>` (needs `--replay-user-messages` to learn uuids; spike first) |
| Retry | missing | error cards (`chat.rs:647`) have no action | "Retry" on an error/stopped card and after `Exited`: resend the last user message (with its attachments) |

### Permission prompts

| Item | Status | Where | What's needed |
|---|---|---|---|
| Allow once | exists | `chat.rs:718`, `Protocol::answer(request, allow)` | — |
| Always allow | missing | `permission_suggestions` arrives in `can_use_tool` (fixture `tool.jsonl:24`) but `wire.rs` drops it | Keep the suggestions as an opaque `always: Option<String>` (JSON) plus a short label ("Always allow `echo hi *` in this project"). `answer` takes `Decision::{Once, Always, Deny}`; Claude sends `updatedPermissions` from the suggestions |
| Deny | exists | `chat.rs:721` | Optional: "Deny with a note" later |
| Questions and plan approval | missing | `AskUserQuestion` / `ExitPlanMode` arrive as ordinary permission requests with raw JSON | Render AskUserQuestion's options as buttons and answer through the permission's `updatedInput`; render ExitPlanMode's plan as markdown with Approve/Keep planning |

### Tool calls

| Item | Status | Where | What's needed |
|---|---|---|---|
| Collapsed by default | partial (only the header row is shown, and it can't be expanded) | `render_tool`, `chat.rs:670` | The whole card toggles open (DESIGN: whole card is the target). Consecutive finished read/search calls fold into one row ("Read 6 files") |
| Output | missing | `Tool.output` is stored but never rendered | Expanded card shows output in mono, first 20 lines + "Show all" |
| File edits as inline diffs | missing | `ToolCall` carries only a one-line summary | Keep the call's input (`ToolCall.input`, raw JSON). The UI builds an `Edit` diff from `old_string`/`new_string` (MultiEdit: each edit; Write: all added) with `ar_repo::align::runs`, and shows +/- counts on the header. Expanded by default for edits |
| Shell commands with output | partial (command shown, output not) | same | Command in full in mono, then the output, exit status via `is_error` |
| Errors visible | partial (status "Failed" only) | same | A failed card opens to its error output by default, in danger color |
| App's own tools without raw JSON | missing | `set_plan` shows as `mcp__agent-review__set_plan {"steps":[…]}` | `ar_tools::mcp::describe(tool, input)`: `set_plan` hidden (the plan card shows it), `reveal_file` → "Opened `path:line`" (clickable), `workspace_info`/`changed_files`/`file_diff` → short labels |

### Markdown, copy

| Item | Status | Where | What's needed |
|---|---|---|---|
| Markdown | exists | `TextView::markdown`, `chat.rs:634` | — |
| Code highlighting | exists if the theme has a highlight theme (gpui-component `text/compat.rs:304`); check in a headless screenshot | `src/ui/theme.rs` | Make sure every built-in theme sets `highlight_theme` |
| Copy on code blocks | missing | — | `TextView::code_block_actions` with a `Clipboard` button |
| Copy on messages | missing | — | Hover action row under agent and user messages: Copy (markdown source) |

### Thinking, model, context

| Item | Status | Where | What's needed |
|---|---|---|---|
| Thinking, collapsed | missing | `thinking` blocks / `thinking_delta` ignored by `wire.rs` (`BlockStart`, `Delta` only know text) | `Event::ThinkingStarted/ThinkingDelta`, `Item::Thinking { text }`, a collapsed muted row "Thought" (with duration) that expands to the text |
| Model and effort per thread | exists | picker `chat.rs:944`; persisted in `ThreadMeta.model/effort` | — |
| Context usage indicator | exists | ring + breakdown, `chat.rs:1034` | — |
| Compaction | missing | `compact_boundary` ignored | Decode it into `Event::Compacted { pre_tokens, trigger }` → a Notice ("Compacted · 180k → 12k"). A "Compact" button in the context hover card sends `/compact` |

### Keyboard

| Item | Status | Where | What's needed |
|---|---|---|---|
| Send / newline | exists | `submit_on_enter(true)`, Shift+Enter newline (`chat.rs:146,155`) | — |
| History up/down | missing | — | Up in an empty box (or on its first line) recalls the thread's earlier user messages; Down goes forward. Pickers take Up/Down while open |
| Focus composer | partial (focused when a thread opens, `chat.rs:161`) | — | `Ctrl+L` (`Cmd+L`) focuses the box; typing anywhere in the conversation focuses it too |
| Switch threads | missing | only `F11` is bound (`mod.rs:60`) | `Ctrl+Tab` / `Ctrl+Shift+Tab` next/previous thread of the project in sidebar order; `Ctrl+1..9` the nth |
| Ctrl+N new thread | missing | `Workspace::new_thread` exists (`workspace.rs:204`) | Bind `secondary-n` |
| Stop | missing | — | `Escape` while a turn runs and no picker is open |

## Work packages

Rules: each package is mergeable alone, with CHANGELOG lines; packages that add `Event` variants or
`Item` variants touch `ar-agents/src/lib.rs` and `transcript.rs` only by **appending** a variant and
its match arm, so concurrent merges conflict trivially. Each adapter change comes with a fixture.
Sizes: **S** ≈ half a day, **M** ≈ 1–2 days, **L** ≈ 3+ days.

### Wave 0 (do first, alone)

**WP0 · Split `chat.rs`** — S. No behavior change.
`src/ui/chat.rs` → `src/ui/chat/mod.rs` (ChatView, session, events), `items.rs` (`render_item`,
messages, notices, errors), `tool.rs` (`render_tool`), `composer.rs` (`render_composer`,
attachments, paste/drop), `picker.rs` (model picker, context ring), `header.rs`.

**WP1 · Re-record fixtures with the full capability payload** — S.
`crates/ar-claude/tests/fixtures/{scrub.py,record.py,README.md}`, new `2.1.x/` recordings: keep
`slash_commands`, `skills`, `agents`, `plugins`, `mcp_servers`, `tools` in `init`; `commands`/`agents`
in `initialize`; thinking blocks; one session with a subagent (`Task`), one with `/compact`, one with
an MCP tool call and an Edit. Scrub personal names from server/plugin paths. Unblocks WP7, WP10–WP14.

### Wave 1: file references (parallel after WP0)

**WP2 · Workspace file index and fuzzy ranking** — S. `crates/ar-repo/src/files.rs` (`index(info)
-> Vec<IndexEntry { path, is_dir }>` from `git --no-optional-locks ls-files -co --exclude-standard`,
plain walk outside git), new `crates/ar-repo/src/fuzzy.rs` (subsequence match, bonus on path
segment starts and file name, shorter paths first; tested, no new dependency), `src/ui/files.rs`
(`Folder` caches the index, refreshed by the existing watcher).

**WP3 · `@` picker and chips** — M. Depends on WP2. New `src/ui/chat/mention.rs` (popover anchored
under the caret, keyboard-driven, results grouped: Folders and Files; built on gpui-component's
`Command` list), `src/ui/chat/composer.rs` (open on `@`, insert an inline token via `Textarea::token`;
Backspace deletes the whole chip; on send, tokens become `@relative/path`), `src/ui/chat/items.rs`
(sent `@path` renders as chips). Message format: plain text, so no adapter change.

**WP4 · Clickable paths in agent output and tool calls** — S–M. New `crates/ar-agents/src/links.rs`
(find `path`, `path:line`, `path#Lnn`, `` `path` `` in text that exist under the folder → spans;
pure, tested), `src/ui/chat/items.rs` (rewrite to markdown links with an `ar-file:` scheme,
`on_link_click` → `reveal`), `src/ui/chat/tool.rs` (summary path is a link). Independent of WP3.

### Wave 2: tool calls (parallel with wave 1)

**WP5 · Richer tool events** — S. `crates/ar-agents/src/{lib.rs,transcript.rs}` (`ToolCall` gains
`input: String`, `server: Option<String>`, `parent: Option<String>`; `Tool` the same with
`#[serde(default)]`, so old threads still load; `ToolKind::Skill`), `crates/ar-claude/src/lib.rs`
(split `mcp__server__tool`; keep subagent tool calls with their parent instead of dropping them;
`Skill` summary), tests. UI unchanged except the `ToolCall` pattern.

**WP6 · Tool cards** — M. Depends on WP5. `src/ui/chat/tool.rs` (card toggles open; output with "Show
all"; failed opens to its error; shell command in full; server badge; fold consecutive reads/searches),
`crates/ar-tools/src/mcp.rs` (`describe(tool, input) -> Option<Described>` for the app's own tools;
`set_plan` hidden). Persist open/closed only in memory.

**WP7 · Inline edit diffs** — M. Depends on WP5. New `src/ui/chat/tool_diff.rs` (Edit/MultiEdit/Write
input → rows via `ar_repo::align::runs`, same row style as `files.rs` diffs, +/- counts), one call
site in `tool.rs`. Edit parsing lives in `ar-claude` (`fn edit_detail(name, input) ->
Option<ar_agents::EditDetail>`) so the UI stays agent-neutral; `EditDetail` in `ar-agents`.

**WP8 · Subagents in the transcript** — M. Depends on WP5. `crates/ar-agents/src/transcript.rs` (child
calls stored under their parent `Task` item, not top-level), `src/ui/chat/tool.rs` (Task card:
subagent type, description, "12 tools" live count, nested collapsed list).

### Wave 3: turn control and prompts (parallel after WP0)

**WP9 · Queue and retry** — S–M. `src/ui/chat/mod.rs` (queue: `Vec<Queued>`, flush on `TurnFinished`
without error, kept on error/stop), `src/ui/chat/composer.rs` (queued chips above the box, Enter
queues while busy), `src/ui/chat/items.rs` (Retry on error / stopped / exited cards).

**WP10 · Edit and resend (v1)** — S. `src/ui/chat/items.rs` (hover action on the last user message),
`src/ui/chat/mod.rs` (stop, restore text and attachments, cut the items after it with a Notice; the
thread log keeps the history because it is append-only, so it writes a `Truncated { from }` record:
`crates/ar-store/src/threads.rs`, a new record kind, not a format change). v2 rewind is a separate
spike.

**WP11 · Always allow, questions, plan approval** — M. Depends on WP1. `crates/ar-agents/src/lib.rs`
(`Decision::{Once, Always, Deny}`, `PermissionRequest.always: Option<Always { label, payload }>`),
`crates/ar-claude/src/{lib.rs,wire.rs}` (`permission_suggestions` → label + `updatedPermissions`;
AskUserQuestion answers through `updatedInput`), `src/ui/chat/tool.rs` (three buttons; question
options; ExitPlanMode plan as markdown).

### Wave 4: agent capabilities (after WP1)

**WP12 · Capabilities event** — S–M. `crates/ar-agents/src/lib.rs` (`Event::Capabilities(Capabilities
{ commands, skills, subagents, mcp_servers })`, agent-neutral `Source::{Builtin, User, Project,
Plugin}`, `McpStatus::{Connected, Failed, NeedsSignIn, Pending, Disabled}`; `Adapter::capabilities(cwd,
home)` for before the session starts), `crates/ar-claude/src/{lib.rs,wire.rs}` + new
`crates/ar-claude/src/config.rs` (read `.claude/commands`, `.claude/skills/*/SKILL.md` front matter,
`.claude/agents`, the same under `~/.claude`, `.mcp.json`), `src/ui/workspace.rs` (`Catalog` keeps
capabilities per project, read off the UI thread).

**WP13 · `/` picker for commands and skills** — S. Depends on WP3 (shared `mention.rs` popover) and
WP12. `src/ui/chat/mention.rs` (a `/` mode: Commands, Skills; argument hint), `composer.rs`.

**WP14 · Grouped mentions: threads and subagents** — M. Depends on WP3, WP12. `src/ui/chat/mention.rs`
(groups Files, Folders, Threads, Agents, Skills), new `src/ui/chat/export.rs` (thread → markdown in
the scratch pad), `crates/ar-store/src/threads.rs` (list a project's threads for the picker — already
there for the sidebar; reuse). Tasks and bots: a disabled group until they exist.

### Wave 5: transcript polish (parallel any time after WP0)

**WP15 · Copy and code blocks** — S. `src/ui/chat/items.rs` (`code_block_actions` copy button; hover
row with Copy under messages), `src/ui/theme.rs` + `themes/*.json` (highlight theme in every built-in
theme; headless screenshot to confirm).

**WP16 · Thinking and compaction** — S–M. Depends on WP1. `crates/ar-claude/src/wire.rs`
(`BlockStart::Thinking`, `Delta::ThinkingDelta`, `System` `compact_boundary`),
`crates/ar-agents/src/{lib.rs,transcript.rs}` (`Item::Thinking`, `Event::Compacted`),
`src/ui/chat/items.rs` (collapsed "Thought for 8s"), `src/ui/chat/picker.rs` (Compact in the context
card).

**WP17 · Images in the transcript** — S. `src/ui/chat/mod.rs` (save pasted images to the scratch pad),
`crates/ar-agents/src/transcript.rs` (`Item::User.attachments` keeps paths, `serde(default)` for old
labels), `items.rs` (thumbnails), `composer.rs` (folders in the + picker; drop over the whole column).

### Wave 6: keyboard (parallel after WP0)

**WP18 · Shortcuts** — S–M. `src/ui/mod.rs` (actions and bindings with `secondary-` for macOS:
`NewThread` Ctrl+N, `FocusComposer` Ctrl+L, `NextThread`/`PrevThread` Ctrl+Tab/Ctrl+Shift+Tab,
`ThreadN` Ctrl+1..9, `StopTurn` Escape), `src/ui/workspace.rs` (handlers, sidebar order),
`src/ui/chat/composer.rs` (history Up/Down; Escape stops). README's shortcuts list.

### Wave 7: project settings (after WP12)

**WP19 · Project settings view, read-only** — M–L. New `src/ui/project_settings.rs` (sections: MCP
servers with status and tools, Skills, Commands, Subagents, Hooks by event, Permission rules),
`src/ui/sidebar.rs` (a settings icon on the project row), `src/ui/workspace.rs` (show it in place
of the chat), `crates/ar-claude/src/config.rs` (merged settings: hooks, permissions, env names),
`crates/ar-agents/src/lib.rs` (`ProjectConfig`). Also an MCP hover card in the thread header
(`src/ui/chat/header.rs`) from the live `Capabilities`.

**WP20 · MCP management** — L. Depends on WP19. `crates/ar-claude/src/config.rs` (enable/disable in
`settings.local.json`; `claude mcp add` for add), `crates/ar-agents/src/lib.rs` (`Adapter::set_mcp_enabled`,
`add_mcp_server`), `src/ui/project_settings.rs` (switches, add form, sign-in hint). Live toggle and
in-app sign-in after a recording confirms the control requests.

### Parallel lanes

After WP0 and WP1 land, these touch disjoint files and can run at the same time:

| Lane | Packages, in order | Main files |
|---|---|---|
| A: references | WP2 → WP3 → WP13 → WP14 | `ar-repo`, `chat/mention.rs`, `chat/composer.rs` |
| B: tools | WP5 → WP6 → WP7 → WP8 | `ar-agents` (tool types), `ar-claude`, `chat/tool.rs`, `chat/tool_diff.rs` |
| C: links and copy | WP4 → WP15 | `ar-agents/links.rs`, `chat/items.rs` |
| D: turns | WP9 → WP10 | `chat/mod.rs`, `ar-store/threads.rs` |
| E: keyboard | WP18 | `ui/mod.rs`, `ui/workspace.rs` |
| F: capabilities | WP12 → WP19 → WP20 | `ar-claude/config.rs`, `project_settings.rs`, `sidebar.rs` |
| G: protocol odds | WP11, WP16, WP17 | `ar-claude/wire.rs`, `tool.rs` (WP11), `items.rs` (WP16) |

Known overlaps: `chat/items.rs` (lanes C, D, G), `chat/tool.rs` (B, WP11), `chat/composer.rs` (A, D,
E history), `ar-agents/lib.rs` (B, F, G: append-only variants). Merge in the order above within an
overlap and rebase.

## Decisions taken

- References go to the agent as `@relative/path` text, not as attachments; folders end with `/`.
- Thread mentions export to a markdown file in the scratch pad and are referenced by path.
- Fuzzy ranking is in-house in `ar-repo` (no new dependency); the index comes from `git ls-files`.
- Queued messages send after the turn ends, not mid-turn.
- Edit-and-resend v1 doesn't rewind the agent; true rewind is a spike.
- "Always allow" uses the agent's own suggestion (Claude: `localSettings`), never a rule the app
  invents.
- Enable/disable MCP writes `settings.local.json` (not committed), not the shared `.claude/settings.json`.
- Shortcuts: Ctrl+N, Ctrl+L, Ctrl+Tab/Ctrl+Shift+Tab, Ctrl+1..9, Escape, Up/Down history.
