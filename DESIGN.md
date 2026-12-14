# Design

How Agent Hub looks, moves and speaks. Every screen follows this; when code and this
document disagree, one of them is a bug.

## Feel

**Frosted glass over deep blue.** The window is a pane of tinted glass: the desktop shows
through, blurred, and everything in the app is a lighter layer of the same glass. Blue is the
only hue the chrome uses; other colors mean something (success, warning, danger).

**Negative space.** A screen has one focal point and room around it. Space separates groups
before borders or backgrounds do. When in doubt, remove.

**Quiet text.** Labels name things; they don't explain them. Text appears only when it tells
the user something they can't see.

**Zed-like precision.** Dense where the user works (conversation, diffs), calm where they
decide (setup, empty states). Flat, sharp edges, no ornament.

## Color

Dark comes first. All values live in the theme (`themes/agent-hub.json`); code never
hard-codes a color.

### Glass layers

The app is built from four layers, each a step lighter. On glass the layers are white tints
over the blurred base; without blur they are the same colors, opaque.

| Layer | Use | Glass | Opaque |
|---|---|---|---|
| Base | the window | `#0E1420` at 80% | `#111826` |
| Surface | title bar, panels, sidebar | white 4% | `#1A2130` |
| Raised | cards, the message box, chips | white 7% | `#1F2737` |
| Overlay | menus, popovers, dialogs | `#1A2333` at 94% | `#1A2333` |

Hover adds white 4% to a layer; pressed adds 8%. Selected uses the accent at 15%.

### Ink

| Token | Value | Use |
|---|---|---|
| Text | `#E6EDF7` | content, names, primary labels |
| Text muted | `#9AA8BF` | metadata: paths, versions, timestamps |
| Text faint | `#66748C` | placeholders, disabled labels |
| Hairline | white 8% | borders between layers |
| Hairline strong | white 14% | input and card borders |

### Accent and meaning

| Token | Value | Use |
|---|---|---|
| Accent | `#5B9CFF` | primary actions, focus ring, selection, links |
| Accent hover / pressed | `#7AB0FF` / `#4A88EB` | |
| Accent subtle | `#5B9CFF` at 15% | selected rows and cards |
| Info | `#5FD0E6` | neutral highlights, running state |
| Success | `#5CC8A0` | done, added lines |
| Warning | `#E8C26A` | asks for permission, modified |
| Danger | `#F07A8A` | failed, removed lines, destructive actions |

Text on the accent is `#0B1220`. Meaning colors are for icons, small text and thin borders;
never for large fills.

### Code

Code is highlighted wherever it shows (files, diffs, reviews, code blocks, tool output), all
through one highlighter (`ar-syntax`, colored in `ui::syntax`), in the theme's
`highlight.syntax` colors: keywords magenta, functions blue, types cyan, strings green,
numbers and constants amber, comments muted and italic; variables and punctuation keep the
text color. Every color reads on the code background and on the added and removed line
tints, which stay as they are underneath. Unknown languages, very large files and very long
lines show plain.

## Glass in GPUI

- The window uses `WindowBackgroundAppearance::Blurred` where the platform blurs behind
  windows: macOS, Windows 11, and Wayland compositors with `ext-background-effect` or KDE's
  blur. Elsewhere (X11, compositors without it) it is opaque and uses the opaque column above.
  A theme or setting can turn glass off.
- GPUI cannot blur what is behind an element inside the window, so overlays stay nearly
  opaque (94%) to keep text readable over busy content.
- Layers are told apart by tint and a hairline border, not by shadow. Only overlays cast a
  shadow: `0 8px 24px` black at 35%.

## Space

- 4px grid. Steps: 4, 8, 12, 16, 24, 32, 48, 64.
- Inside a control: 8–12. Between related items: 8. Between groups: 24–32. Around a screen's
  focal point: 48 or more.
- Content sits in one column, at most 720px wide, centered. Lines of text stay under ~80
  characters.
- Before the first message the window is almost empty: the message box in the middle and the
  agent's mark above it. Nothing else competes.

## Type

- The system UI font; monospace (the theme's mono font) for paths, commands, branches and code.
- **Text is never smaller than 12px.** The scale (`ui::sizes::Text`, from the theme's typography
  tokens): 12 (`Xs`) only for a few secondary labels such as badges, times and keyboard hints;
  14 (`Sm`) for the interface; 16 (`Base`) for the conversation and the message box; 18 (`Lg`)
  and 20 (`Xl`) for titles. Weights: 400, 500 for labels, 600 for titles. Nothing bolder.
- The theme's base font size is at least 16px; gpui-component sizes its widgets from it.
- Size text only with `.text(Text::…, cx)`. Never GPUI's `text_xs()`/`text_sm()`/… (they scale
  with the base size) or a hard-coded `text_size`. A test fails on them.
- Sentence case everywhere. No all-caps, no title case.

## Shape and elevation

- Radius: 6 for controls (buttons, inputs, chips), 10 for cards and the message box, 14 for
  dialogs, full for icon buttons, avatars and agent marks.
- Borders are 1px hairlines. A focused or selected element gets the accent as its border
  instead of a thicker one.

## Icons

- **One set: Lucide**, every icon drawn alike (24px view box, 2px stroke). Name icons with
  `ui::icons::IconName` and draw them with `icon(name, IconSize::…)`; an icon gpui-component
  doesn't bundle is added to `ui/assets.rs`. No hand-drawn SVGs, emoji or text glyphs as icons.
  A test fails on an icon outside the set, or not drawn like it.
  **Never smaller than 14px.** The scale (`ui::sizes::IconSize`): 14 (`Sm`) beside small text
  and in compact buttons, 16 (`Md`) beside body text, 20 (`Lg`) leading a row, 24 (`Xl`) as a
  screen's mark. Size icons with `.size(IconSize::….px())`; buttons no smaller than `.small()`,
  never `.xsmall()`.
- The app's mark (`assets/icons/app/mark.svg`, `ui::assets::app_mark`) is an A of three connected nodes, one
  color, the text color in the app. It sits at 16px beside the app's name in the title bar and is the app icon.
- Agents show their own logo (`assets/icons/agents/`) in their brand's color (`ui::assets::agent_icon`), or the
  text color when the brand is monochrome. The only colors outside the theme.
- A hosted item shows its host's logo (`assets/icons/hosts/`, `ui::assets::host_icon`), monochrome in the muted
  text color at 14px (`ui::host_mark::host_mark`), before its key on rows. On the item's page the header carries a
  chip with the logo and the key (`host_chip`) that opens it on the host. A local item has neither.
- Every icon-only button has a tooltip naming its action.

## Motion

- Hover and press: 120ms. Things appearing and leaving: 200ms. Layout changes, such as the
  message box moving from the middle to the bottom: 450ms, ease-out quint.
- Motion explains a change of place; it never decorates. No bounce, no loops except progress
  indicators.
- Nothing moves under the pointer without the user causing it.
- **Orbs** (`ui::orb`, ported from thinking-orbs) show what an agent is doing, in place of
  spinners: in the title bar, beside the running tool, and above the message box with one word
  ("Searching", "Editing", "Waiting for you"). Starting → connecting, thinking → solving,
  writing → composing, reading and searching → searching, editing → shaping, commands →
  working, other agents → weaving, waiting for the user → breathing. Tinted with the accent.
- **Running**: while the agent works, the message box's edge takes a quiet accent color; a tool call waiting for permission has a warning edge. Nothing travels around them.

## Interaction

- **The whole thing is the target.** A card, row or chip responds across its whole area: clicking
  an agent's card toggles its checkbox, clicking a bot's row opens its conversation. Controls inside it
  stop the click from reaching the card.
- Every interactive element has hover, pressed, focus-visible and disabled states. The pointer
  becomes a hand over anything clickable that isn't a button.
- Targets are at least 28px tall; icon buttons are 28×28.
- Keyboard first: everything is reachable with Tab in reading order; Enter does the primary
  action, Escape dismisses, Space toggles.
- Direct manipulation over dialogs: drop and paste files where they're used, remove with one
  click. Undo instead of confirming; confirm only what can't be undone.
- **No transient inline status text.** An action's outcome is a toast, its progress is the control's own state (loading, disabled), and nothing appears or disappears inline in a way that shifts the layout. A validation message tied to a field while it's invalid, and the screen's own data (an empty state, a status), stay inline.
- A disabled control says why on hover, unless the reason is in plain sight.
- The conversations list shows state at a glance. In a chat, a bar above the composer shows when the thread is done, and the composer holds the model picker.

## Copy

- Name, don't explain. A label is a noun or a verb: "Agents", "Add repo", "Send".
- Helper text only when it changes a decision, in one line. No step counters, no welcome prose.
- Errors say what happened and what to do: "Claude Code isn't signed in. Run `claude` to sign
  in."
- Address the user as "you" only when needed; never "please", never exclamation marks.
- Placeholders are short prompts, not instructions.

| Instead of | Write |
|---|---|
| "The coding agents installed on this computer. Agent Hub runs them with your own login and settings." | — |
| "Step 1 of 2" | progress dots |
| "Ask it to inspect code, explain output or make a change." | — |
| "Ask Claude Code anything; paste or drop files and images" | "Message Claude Code" |
| "No coding agents found. Install Claude Code, then open Agent Hub again." | "No agents found" and an **Install Claude Code** link |

## Components

- **Title bar** (Surface, 40px): thread and workspace on the left; panel toggle and window controls on the right. Icons are 16px, and buttons have 32px square hit areas. It is
  the only bar.
- **Message box** (Raised, radius 10): the text, with attachments and references as chips in it, then a row with
  **+** on the left and a round accent **Send** on the right. Beside **+**, a regular chat's repo
  chip shows "repo · branch". Before the first message it opens a searchable menu of repos (No repo and Add repo…
  included); a repo opens its checkout and a new worktree where available in the same popover,
  with a back row. After sending, it opens the
  folder. A bot's conversation has none.
- **Navigation rail** (Surface, 52px): Conversations and Tasks at the top, profile and Settings at
  the bottom; a badge counts what waits on you. Its section sidebar has a search on top (with
  **+** for what the section makes) and the list below.
- **Conversations list**: a muted 12px heading per section, **Bots** then **Chats**. A bot row is
  its avatar, name, an orb while it works and a "Needs you" badge; its task threads fold under it,
  closed by default. A chat row is its state mark (an orb while running), title, the repo (and
  the branch or worktree when it isn't the default) in muted 12px, and its time. No grouping by
  repo. **History** is pinned below the list and opens the full history page. Its rows show the
  conversation title, repo, agent, date and a one-line message excerpt. Secondary actions on
  active chats live in context menus.
- **Questions** take the message box's place while the agent waits on them (Raised, radius 10,
  a warning edge): the question's header and progress dots, the question, then its options as
  rows (number key, radio or checkbox, label, muted description; selected rows in the accent at
  15%), with the user's own answer as the last row. Back, Skip, and Next (Send on the last) below.
  The conversation keeps a read-only record of each question and its answer.
- **Worked row**: a turn's thoughts and tool calls, with what the agent said between them, fold into one
  muted 14px row above its reply: a list icon, "Worked for 1m 12s · 8 tools", and a chevron; the whole row
  opens and closes it. Open, the steps hang in order off a hairline under the icon, 12px apart. While the
  turn runs it reads "Working… · 3 tools" with only the latest step under it. What waits on the user, the
  questions asked and review cards stay outside it.
- **Selectable card** (Raised): mark, name, one line of muted metadata, and its checkbox; the
  accent border when selected.
- **Chip** (Raised, radius 6): icon or thumbnail, a name, and an × that appears on hover.
- **Buttons**: one primary (accent fill) per view; everything else ghost. Icon buttons are
  round.
- **Empty state** (`ui::empty::empty_state`): centred, a muted 24px icon, what's missing (16px),
  one line on what will show up there (14px), and the branch where it matters; at most one action.
  No section headers above an empty section.
- **Panel tabs**: icon tabs (16px Lucide) with tooltips naming them, and a small count badge when
  there's something to count.
