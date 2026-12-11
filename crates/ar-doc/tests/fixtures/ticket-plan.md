# AH-228: WYSIWYG Markdown editor component (GPUI)

## Context
Agent Hub is getting app-wide documents (AH-226). They are stored as Markdown and edited as rich text, Notion/Linear style. Plans will live in them. This ticket builds only the reusable editor `Entity`: Markdown in, Markdown out, and a read-only mode that doubles as the document renderer. The Documents screen ticket will embed it; nothing user-facing embeds it yet.

Setup: this worktree's branch was cut from `main` (GTK). Start with `git reset --hard gpui-rewrite`.

## Research findings
| Piece | What it gives | Fit |
|---|---|---|
| gpui-component `Input`/`Textarea`/`Editor` (engine in gpui-base `input/`) | A rope text input with `set_decorations` (per-range bold/italic/colour), undo/redo, IME, `InputEvent::Change`, `aria_label` | **No.** It edits plain source text and can't hide a range, so `**`/`#` markers would stay visible. No blocks, lists or checkboxes. That makes it a source editor, not WYSIWYG. |
| gpui-component `TextView` (gpui-base `text/`) | The Markdown renderer chat, plans and tasks use (`src/ui/chat/items.rs`, `src/ui/task_plan.rs`): it parses with the `markdown` 1.0 crate (mdast) into a `BlockNode` tree, with selection but read-only | Its look is the one to match. |
| **gpui-base `text::editor_host`** (public, documented as the seam for external editors) | `BlockNode::render(ix, FlowPosition, &RenderContext, …)` renders blocks exactly as TextView does. Text leaves carry a host key (`Paragraph::with_leaf_key`, `CodeBlock::with_leaf_key`). `collect_leaf_geometry(decorations, f)` returns a `LeafGeometry` per key (`index_for_position`, `position_for_index`, `caret_for_position`, `line_height`, `atom_at`) and paints host decorations such as the selection. `RenderContext::with_code_block_highlighter` | **Yes: build on this.** "The host owns editing semantics, revisions, accessibility and IME." |
| Zed's `markdown` crate | Zed's preview: pulldown-cmark plus its own read-only selectable renderer. Not a dependency here, and it doesn't edit | No. Zed has no WYSIWYG editor to borrow from. |
| `markdown` 1.0 crate (already a dependency) | `to_mdast(src, &ParseOptions::gfm())` with byte-offset `position` on every node. **No serializer.** | Use it to parse. Write the serializer ourselves. Use positions to keep tables and images verbatim. |
| Our chat (`src/ui/chat/links.rs`, `src/ui/syntax.rs`) | `TextView` plus plugins. Code highlighting is `ar_syntax::highlight(Language::for_fence(lang), code)` styled through `ui::syntax::style(tag, theme)` | Reuse the same highlighter closure for code blocks. |
| Rich-text editing pieces of our own | None. No `EntityInputHandler` anywhere, and the composer is gpui-component's `Textarea` | — |

**Decision:** write a block-based editor with its own document model, rendered through `editor_host`. Ours is GPUI-free and unit-tested; it implements GPUI's `EntityInputHandler`, so typing and IME go through the platform. Editing and reading draw the same pixels as chat Markdown, read-only mode is the same component, and switching modes shifts no layout because markers are never revealed.

## Block model: new crate `crates/ar-doc` (GPUI-free, tests)
The model is flat, Notion-style: nesting is an `indent` on list blocks rather than a tree, which keeps caret movement, splitting and merging simple.
```rust
pub struct Doc { blocks: Vec<Block> }
pub struct Block { id: BlockId /*u64, stable: leaf key + element id*/, kind: Kind, indent: u8, text: String, marks: Vec<Span> }
pub enum Kind { Paragraph, Heading(u8 /*1..=3*/), Bullet, Numbered{start: Option<u32>}, Task{checked: bool},
                Quote, Code{lang: String}, Rule, Raw(String) /* table, image, html, footnote…: verbatim, read-only */ }
pub struct Span { range: Range<usize>, mark: Mark }   // byte ranges in `text`, normalised (sorted, merged)
pub enum Mark { Bold, Italic, Code, Strike, Link(String) }
pub struct Pos { block: usize, offset: usize }  pub struct Selection { anchor: Pos, head: Pos }
```
- Hard line breaks are stored as `\n` in `text` (Shift+Enter) and written back as `\` + newline. Code block text holds raw newlines.
- An inline image or HTML inside a paragraph becomes one `U+FFFC` atom carrying its raw source. It is atomic when editing and verbatim on output.
- Headings 4-6, and blocks inside list items other than paragraphs or nested lists, aren't editable in v1; they become `Raw` and round-trip verbatim.
- Quote is one block per paragraph. Consecutive Quote blocks serialise as one `>` blockquote, joined by `>` blank lines.

Modules:
- `parse.rs`: mdast to `Doc`. Inline nodes are flattened into text plus marks. Raw kinds and atoms take the source slice from `position`.
- `serialize.rs`: `Doc` to Markdown. It nests mark delimiters by span, escapes Markdown-active characters in text, numbers lists, indents nested items by their parent marker width, uses fences longer than any backtick run in the code, and writes one blank line between blocks (tight lists).
- `edit.rs`: pure operations on `(Doc, Selection)`: insert_text, delete (by char, grapheme or word via `unicode-segmentation`), split_block (Enter: continues lists; an empty item outdents, then becomes a paragraph), merge with previous (Backspace at start: a list or heading becomes a paragraph first), indent and outdent, toggle_mark, set_link, set_kind, toggle_task, replace_selection_with(Doc) for paste, slice(Selection) to Doc for copy.
- `shortcuts.rs`: Markdown shortcuts as typed.
  - At the start of a paragraph, after a space: `#`, `##`, `###`, `-`/`*`, `1.`, `[]`/`[ ]`, `>`.
  - `---`, and ```` ``` ```` (optionally with a language) followed by Enter.
  - Closing delimiters: `**x**` makes bold, `` `x` `` makes code, `*x*`/`_x_` makes italic, `~~x~~` makes strikethrough.
  - One undo after a shortcut puts back the literal text.
- `history.rs`: undo and redo of (Doc, Selection) snapshots. Typing coalesces into one step, which a pause, a cursor jump or a non-typing operation ends.

## UI: `src/ui/doc_editor/` (`mod.rs`, `element.rs`, `input.rs`, `link.rs`)
- `DocEditor` entity:
  - `DocEditor::new(markdown: &str, window, cx)`, `.read_only(bool)` / `set_read_only`, `markdown() -> String`, `set_markdown`, and an `.accessible_name(…)` builder.
  - It emits `DocEditorEvent::Changed`, debounced to each edit, never to selection moves.
- Render: each `Block` maps to a `BlockNode`, rendered with `BlockNode::render` inside `collect_leaf_geometry`.
  - Paragraph and Heading map directly. A list item becomes a one-item `List{ordered,start}` with its number computed, padded by `indent`. Quote becomes `Blockquote`. Rule becomes `HorizontalRule`.
  - Code becomes `CodeBlock::from_code` with the `ui::syntax` highlighter. Raw blocks are parsed with `editor_host::parse_markdown` and rendered with no key, so the caret steps over them as a unit.
  - `FlowPosition` keeps consecutive list items tight.
  - The selection is passed as decorations (accent at 15%, the theme's selection colour). The caret is painted from `LeafGeometry::position_for_index` (accent, 2px, blinking only while focused). Colours, fonts and sizes come from `cx.theme()` and `ui::sizes`.
- Input: a custom element calls `window.handle_input(&focus, ElementInputHandler::new(bounds, entity))`. `EntityInputHandler` maps UTF-16 ranges over a virtual flat text (blocks joined by `\n`) to `Pos`. Marked text (IME) gets an underline decoration.
- Mouse:
  - click places the caret (`index_for_position` on the block under the pointer, nearest block otherwise);
  - drag selects across blocks;
  - double-click selects a word, triple-click a block;
  - clicking a task checkbox toggles it (in read-only mode nothing toggles);
  - Ctrl+click opens a link.
- Keys: actions bound in a `DocEditor` key context.
  - Arrows, with up/down by x position through geometry, across blocks.
  - Home/End, Ctrl+arrows by word, Shift for each of these to select, Ctrl+A.
  - Enter, Shift+Enter, Backspace, Delete, Tab/Shift+Tab (indent in lists, two spaces in code).
  - Ctrl+B, Ctrl+I, Ctrl+K, Ctrl+Z, Ctrl+Shift+Z/Ctrl+Y, Ctrl+C/X/V.
  - Escape, and Ctrl+Enter to leave a code block.
- Ctrl+K opens a gpui-component `Popover` with a URL `Input` ("Link", Enter applies, an empty value removes the link) anchored at the selection. Without a selection, it links the word at the caret.
- Clipboard:
  - Copy writes the slice's Markdown as text/plain. Copying wholly inside a code block writes plain text.
  - Paste parses text as Markdown: one paragraph is inserted inline, several blocks are spliced in. Inside a code block, paste stays literal.
- Accessibility: the editable root has `role(MultilineTextInput)`, an `aria_label` (the name the host gives it, "Document" by default) and an accessibility id. Read-only mode exposes each block's text, as TextView does.
- Layout: no layout shift. An empty document shows a faint placeholder in the first block's line box. The caret takes no width. The popover is an overlay.

## Dev hook and check-ui
- A debug-only `AR_TEST_DOC_EDITOR=1` env hook, following the `AR_TEST_*` pattern in `src/ui/task_detail.rs:1360`. The main window shows only a `DocEditor` ("Document", seeded empty or from `AR_TEST_DOC_EDITOR_SEED`) in place of the workspace. On each Changed it writes `markdown()` to `$XDG_DATA_HOME/agent-hub/doc-editor-test.md`.
- `scripts/steps/doc-editor-shortcuts.txt` (`# env: AR_TEST_DOC_EDITOR=1`):
  - `click Document`, then type `# Plan`, Return, `- first`, Return, Tab, `nested`, Return, Return, `[] todo`, Return, `> quoted`, Return, ```` ```rust ````, Return, `fn x() {}`, ctrl+Return, `some **bold** and `code``, `ctrl+b` text `ctrl+b`, select + `ctrl+i`.
  - `file doc-editor-test.md` checks hold each expected Markdown line.
  - `shot`. Also ctrl+z, then a `file` check that the last change was undone.

## Round-trip tests (`crates/ar-doc/tests/roundtrip.rs`, fixtures in `tests/fixtures/*.md`)
- Fixtures: every block and mark kind, nested and mixed lists, tasks, code with languages, tables and images (verbatim), escapes, hard breaks, links with titles.
- Also a real ticket plan: `docs/plans/task-system.md` and one plan exported from a ticket.
- The test `to_mdast(input) ≈ to_mdast(serialize(parse(input)))` compares trees with positions stripped and text whitespace normalised. Serialising is idempotent: `s(p(s(p(x)))) == s(p(x))`.
- Unit tests for each `edit.rs` operation, the shortcuts and the history.

## Ship / changelog
- `Cargo.toml` adds `crates/ar-doc` (deps: `markdown`, `unicode-segmentation`). gpui-base is already a dependency. Update `docs/architecture.md`'s crate map with a line for ar-doc.
- No user-facing change yet, so no changelog entry or version bump (the editor isn't reachable). Make one commit in the `git log` style.

## Verification
1. `cargo test -p ar-doc` (round-trip and editing).
2. `make check`.
3. `cargo build`, then `make check-ui STEPS=scripts/steps/doc-editor-shortcuts.txt`.
4. `make screenshot NAME=doc-editor` with `AR_TEST_DOC_EDITOR=1` and a seed of the plan fixture, in dark and light (`AR_TEST_THEME`), to compare editable against read-only against chat rendering.
