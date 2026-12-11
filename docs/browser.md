# Browser: a built-in browser agents drive, and visual reviews of pages

Design for AH-256, part of AH-255. Nothing here is built yet. It settles the engine, where the
browser lives, the agent tools, visual reviews and the data, and ends with the tickets to build
it, in order.

What Ralph asked for (Dec 11): "One thing we need is a built in browser in the app and agent
integration (agent interaction) with the browser. Also in the future the agent can attach a
browser to a review (webpage) asking for a visual review, where I can click on areas of the page
to reference them for the agent or leave notes."

## Summary

- **Engine.** Agent Hub runs a Chrome or Chromium without a window and drives it over the Chrome
  DevTools Protocol (CDP). The page's frames are painted into a GPUI element and input is
  forwarded. It's the only option that shows a page inside a GPUI window on Wayland today, and
  the same connection gives the agent tools and the review anchors.
- **What that gives up.** The page is a picture: we build what a browser's window does around a
  page ourselves (menus, dialogs, downloads, clipboard, IME), scrolling and video are less smooth
  than native, passkeys don't work, and a screen reader can't read the page.
- **Chrome isn't bundled.** The app uses the Chrome or Chromium on the machine with a profile of
  its own, and offers to download Chrome for Testing when there's none.
- **Where.** A side view beside a chat (the thread's tabs, following its agent), a Browser screen
  in the rail (every tab, in the sidebar), and a Page tab in a review.
- **Agent tools.** Ten `browser_*` tools in the app's own MCP server. An agent acts on its
  thread's tabs only. Local addresses are free; any other site needs the user's approval, kept as
  an always-allow rule of the repo. No tool runs page script or fills a password.
- **Visual reviews.** A review gains `pages` beside its diff. A comment on a page is a pending
  comment of the round like a line comment, with an anchor (selector, rectangle, scroll, viewport)
  and a crop kept as a file. No stored row changes shape, so there's no data migration.

## What exists today

Read on `gpui-rewrite` at `718636d3`.

| Piece | Where | State |
| --- | --- | --- |
| A native view inside a GPUI window | `gpui::NativeView`, `gpui-pre-0.3.15/src/window/native_view.rs` | macOS only: "`NativeView::new` fails on every other platform". No Linux platform implements `attach_native_view`; `paint_surface` is macOS only |
| A webview for GPUI | `gpui-webview` in gpui-component's repository (on wry) | Not in gpui-component 0.12.0 as we build it. Its README: Wayland "Not supported; run on XWayland" |
| GTK, WebKit, wry, a websocket or HTTP crate | `Cargo.lock` | None compiled. CI, the README's packages and the AppImage have no GTK or WebKit |
| The GTK app's embedded browser (WebKitGTK, remembered logins, comments on the product) | `src/ui/product_view.rs` on `main` | Gone with the rewrite. `web_data_dir()` and `web_cache_dir()` in [`settings.rs`](../crates/ar-store/src/settings.rs) are what's left, with no caller |
| Painting a decoded image | `img(Arc<RenderImage>)`, dropped with `cx.drop_image` ([`lightbox.rs`](../src/ui/lightbox.rs)) | Used |
| A surface that takes focus and forwards keys | [`terminal/view.rs`](../src/ui/terminal/view.rs): `track_focus`, `key_context`, `on_key_down`, `stop_propagation` | Used |
| A side view beside a chat | `enum Side { Review, Ticket, Document }` in [`chat/side.rs`](../src/ui/chat/side.rs), `Pane::ChatSide`, Open full, Escape closes | Used |
| Rail screens | `SidebarSection` in [`ui_state.rs`](../crates/ar-data/src/ui_state.rs), [`sidebar.rs`](../src/ui/sidebar.rs); Projects ([`projects_page.rs`](../src/ui/projects_page.rs)) is the newest | Six entries |
| The app's tools | [`ar-tools`](../crates/ar-tools/src/tasks.rs): `definitions(role)`, the role lists; over IPC as `Request::Task` ([`ipc.rs`](../crates/ar-tools/src/ipc.rs)), dispatched by prefix in `task_tool` ([`src/ui/tasks.rs`](../src/ui/tasks.rs)) | A tool answers text only (`text_content`, `Response::Text`); the tool server waits 10 s |
| A child process the app owns | `process_*`, [`ar_store::processes`](../crates/ar-store/src/processes.rs), `ar-pty`, the `processes` connector | Used. A process records the local address it showed |
| Permission requests and always-allow rules | `PermissionRequest`, `ToolStatus::Asking`, [`ui/requests.rs`](../src/ui/requests.rs), `thread_permit`; `AllowRule { tool, content }` in a repo's `Policy` ([`ar_store::policy`](../crates/ar-store/src/policy.rs)) | Used. Every request comes from the agent's CLI today; the app's own tools are all in `allowed_tools` and never ask |
| Reviews | `CodeReview` ([`review.rs`](../crates/ar-tasks/src/review.rs)); `ReviewRequest`, `CommentThread`, `LineComment`, `ReviewAnswer` ([`model.rs`](../crates/ar-tasks/src/model.rs)); the draft (`review_draft`, `Draft` in [`src/reviews.rs`](../src/reviews.rs)) | A thread is on a file and lines. A request's `items` can hold a `link`, which is only listed |
| A round reaching its author | `answer_message` in [`sync.rs`](../crates/ar-tasks/src/sync.rs), the `review.feedback` effect, `Queued` ([`delivery.rs`](../crates/ar-agents/src/delivery.rs)) | Plain text. `Queued.images` already carries image files to the agent |
| Files beside the database | `tasks/<key>/files/`, a thread's `.scratch/attachments/` (named by the hash of their bytes) | Used |
| check-ui | [`check-ui.sh`](../scripts/check-ui.sh), [`interact.py`](../scripts/interact.py), [`mcp-call.py`](../scripts/mcp-call.py) | Xvfb per case, a fixture `HOME` and XDG folders. Not run in CI |

## 1. The engine

### The three options

| | (a) Native webview child (wry, WebKitGTK) | (b) Chrome run by the app, frames into GPUI | (c) An external browser window |
| --- | --- | --- | --- |
| Wayland today | No. GPUI hosts no child view on Linux, wry's child webview is X11 only, and `gpui-webview` says to run on XWayland | Yes. Chrome needs no display; GPUI paints an image | Yes, as a window of its own |
| X11 | Possible (wry `build_as_child`) | Yes | Yes |
| In the side view and the review screen | X11 only. The child sits above everything GPUI draws: no popover, toast or comment pin over the page | Yes, an element like any other | No. It can't be placed, embedded or raised on Wayland |
| Packaging | WebKitGTK and GTK 3 become system dependencies (the AppImage can't carry WebKit's helper processes), plus a GTK main loop pumped inside the GPUI process | Nothing added to the AppImage (23.7 MB today). Needs a Chrome or Chromium: the machine's, or a download (Chrome for Testing 159: 209 MB zipped for Linux, `chrome-headless-shell` 132 MB) | The machine's browser |
| Input, IME, scrolling | Native | Forwarded over CDP. Ours to get right | Native |
| Devtools | WebKit's inspector | Chrome's, in a tab of the same view, once we open a loopback port (see below) | Chrome's own |
| Agent tools | No CDP. Each tool would be script injected into the page, with a different engine per platform (WebKitGTK, WKWebView, WebView2) | CDP: accessibility tree, input, screenshots, console, network, all one engine everywhere | CDP, the same as (b) |
| Click an area to comment | Script injected into the page | The app draws over the frame and asks Chrome what's under the point | The comment box couldn't be in the app |
| macOS and Windows | Another engine each | The same code | The same code |
| Effort | M to show a page on X11. Blocked on Wayland by GPUI; L or more for the tools | L for a browser one can use daily, in three tickets (section 8) | S for the tools; fails sections 2 and 4 |

Not compared further: CEF's off-screen rendering (the same idea as (b) done as a library, with
proper callbacks for cursors, popups and IME, at the price of a C++ build and about 200 MB in the
package) and Servo (not ready to sign in to real sites).

### What the prototype showed

A scratch probe and a small GPUI binary, both outside the repository and deleted from the build.
Google Chrome 157 with `--headless=new`, `--remote-debugging-pipe` and a profile of its own, no
display; a static page with an animation, a form and a 3,000px column. The GPUI window ran on a
private headless mutter, once as a Wayland client and once on its Xwayland, at 1280×720, scale 1.

| Measured | Result |
| --- | --- |
| Chrome ready to take commands | 0.5 s |
| `Page.startScreencast`, JPEG quality 80, an animation on screen | 54 frames a second, 21 KB a frame |
| The same as PNG | 59 a second, 44 KB a frame |
| Frames painted in GPUI while the page scrolls, Wayland and X11 | 48 to 58 a second set as the element's image; decoding 3 to 9 ms a frame on a background thread |
| Memory with each old frame dropped (`cx.drop_image`) | Flat: 82 MB at start, 103 MB after 9 s and after 31 s |
| A typed character to the frame that shows it | 11 to 14 ms |
| `Input.dispatchKeyEvent`, `Input.insertText`, `Input.imeSetComposition` | The field read `R日本`, no error |
| A click by coordinates | The button's handler ran; its `console.log` arrived as an event |
| Console and network | Three console lines with their levels; three responses with status (one a 404) |
| `Accessibility.getFullAXTree` | 2 ms, 49 nodes, 21 KB as JSON, about 320 characters as an outline of role and name |
| A password field in that tree | Its value is bullets, never the text |
| The element under a point (`DOM.getNodeForLocation`), a selector, its rectangle | `[data-testid="books"] > ul:nth-of-type(1)`, with scroll and viewport |
| A crop of that rectangle (`Page.captureScreenshot` with `clip`) | 33 to 60 ms, 1.8 KB |
| The viewport as PNG | 61 to 105 ms, 23 KB |
| A cookie after quitting and starting again on the same profile | Still there. The profile was 7.6 MB |
| A second tab, an isolated context, denying downloads | All accepted |
| Devtools | With a port instead of the pipe, Chrome serves its own frontend at `/devtools/inspector.html` |

Not measured: a real IME through GPUI on Wayland, a HiDPI window (four times the pixels a frame),
video, a heavy page, `<select>` popups in the screencast, signing in to Google, and Chrome for
Testing or Chromium in place of Google Chrome. The first ticket settles the last three before
anything is built on them. One run of four showed two frames only, after the forwarded click
followed the page's link to a page with nothing moving: the screencast sends a frame only when
the page changes.

### Recommendation: (b)

Run Chrome without a window and paint its frames. It's the only one of the three that meets the
request on Wayland today without a change to GPUI, and it makes the agent tools and the review
anchors the same work as showing the page.

What we give up:

- **A browser's window.** Headless Chrome draws the page and nothing else. Context menus, the
  `alert` and file dialogs, downloads, the pointer's shape, tooltips, the clipboard, IME and
  windows a page opens are ours to build (ticket 4). Until then the browser shows pages but isn't
  one to live in.
- **Smoothness.** Frames arrive compressed over a pipe at up to 60 a second. Scrolling is a wheel
  event sent and a frame returned, not the compositor's. Video plays, at that rate.
- **Sharpness while moving.** JPEG softens text. The view asks for one PNG when the page has been
  still for 150 ms.
- **Passkeys and security keys.** Headless Chrome has no authenticator. Sites that insist on one
  can't be signed in to. Some sites also refuse automated browsers.
- **Accessibility of the page.** A screen reader sees an image. Chrome's accessibility tree could
  be bridged into GPUI's later; that isn't in these tickets.
- **A stable protocol.** `Page.startScreencast` and `Input.imeSetComposition` are experimental in
  CDP. The app states a lowest supported Chrome and tests against it.

(a) becomes worth another look only if GPUI gains child views on Linux. That's an upstream ask,
not something we patch in: we don't vendor or fork GPUI. Even then it leaves the agent tools to
build without CDP. (c) stays as a fallback worth one small action later, "Open in a window" for a
site that needs a passkey; it isn't in these tickets.

### How it runs

- **A crate, `ar-browser`**, GPUI-free like the others: finds a browser, starts it, speaks CDP,
  and offers tabs, frames, input, the snapshot and the anchor as plain Rust. CDP goes over
  `--remote-debugging-pipe` (two file descriptors, JSON messages ended by a zero byte), with
  threads and `serde_json`: no websocket crate, no async runtime, and no port another program on
  the machine could connect to.
- **Which Chrome.** The first found of: the path in Settings, `google-chrome`, `chromium`,
  `chromium-browser`, then a Chrome for Testing the app downloaded. Always with
  `--user-data-dir` pointing at the app's own profile, never the user's Chrome profile (Chrome
  136 and later refuse the debugging switches on the default profile anyway).
- **One browser process** for the app, started on first use and ended with the app, in a process
  group of its own and reaped after a crash, as agent and `process_*` children are.
- **Frames.** One screencast per tab on screen; a tab not shown isn't streamed. Each frame is
  acknowledged, decoded off the main thread, set as the element's image, and the one before is
  dropped from the atlas. The page's size follows the element's
  (`Emulation.setDeviceMetricsOverride`), with the window's scale factor.
- **Input.** Pointer and wheel events as `Input.dispatchMouseEvent`; keys as
  `Input.dispatchKeyEvent`, the way the terminal view takes them; text and composition through
  GPUI's input handler as `insertText` and `imeSetComposition`.
- **Devtools.** Not in the first tickets: the console and failed requests are the agent's tools
  and enough to start. Ticket 13 adds it as a tab showing Chrome's own frontend, which needs the
  browser started with a loopback port, so it's a setting that's off by default.

## 2. Where it lives

Three places, one view (`ui::browser::BrowserView`: the header row and the page).

- **Beside a chat.** `Side::Browser`, a fourth side view: the thread's tabs. Open full takes it to
  the Browser screen with that tab selected. Local links in a chat and a process's address open
  here.
- **A Browser screen in the rail**, under Documents (a globe). Its section sidebar is the tab
  list, as the other screens' sidebars are their lists: your tabs first, then a group per thread
  with tabs, each row a favicon, a title and a close button on hover; **+** beside the search
  opens a tab. Vertical tabs in the sidebar we already have, instead of a tab strip that would be
  a second bar.
- **In a review**, as its Page tab (section 4).

The header row is the side views' 40px header: Back, Forward and Reload as icon buttons with
tooltips, the address field, the site chip, then Open full and Close where it's a side view.

- **Address field.** The URL, selected whole on focus (Ctrl+L). Enter goes there; text that isn't
  an address searches history only. No search engine: this isn't a general browser.
- **Site chip.** The site's name with a lock or a warning. Its menu: whether agents may use this
  site in this repo (section 3), and Clear site data.
- **Tabs beside a chat.** With one tab, none shown. With more, a row of chips under the header,
  built like the terminal panel's.
- **Keys.** Focus in the page sends keys to the page, except the browser's own: Ctrl+L, Ctrl+T,
  Ctrl+W, Ctrl+R, Alt+Left, Alt+Right, and the app's global ones (Ctrl+P). Escape goes to the
  page; it closes the side view only from the header.
- **Loading** is the Reload button's own state. A page that didn't load is the view's empty
  state: what happened, and Reload.
- **No browser found** is the empty state too: "No browser found", one line, and **Download
  Chrome for Testing · 209 MB**.

### Sessions and cookies

The browser keeps one profile of its own, at `~/.local/share/agent-hub/browser/profile/` (Chrome's
user data folder; `web_data_dir()` renamed), with its cache under `~/.cache/agent-hub/browser/`.
Logins stay across restarts, as in a real browser, and nothing is shared with the user's own
Chrome in either direction. Cookies are encrypted with a key in the system keyring, as Chrome
does itself (an item of Chrome's own, not one of ours). Settings → Browser has the browser's
path, Clear browsing data, and the sites agents may use.

Tabs are data (section 5): they come back after a restart, loaded when first shown.

## 3. Agent tools

In `ar-tools`, declared like the process tools (`crates/ar-tools/src/browser.rs`, appended in
`tasks::definitions`, a `browser_` branch in `task_tool`), for the agent, worker and bot roles.
Ten tools, because every session carries their definitions:

| Tool | What it does |
| --- | --- |
| `browser_navigate` | Opens `url` in the thread's current tab or a new one (`new_tab`), or goes `back`, `forward` or reloads. Answers with the title and a short outline |
| `browser_snapshot` | The page as an outline from the accessibility tree: role, name, value and a ref (`e12`) per element, scoped by `ref` or `selector`, bounded in length. `text: true` gives the readable text instead |
| `browser_find` | Elements matching text, a role or a selector, with their refs |
| `browser_click` | Clicks a ref, a selector or a point; `double`, `button`, `modifiers` |
| `browser_type` | Types `text` into a ref (replacing with `clear`), presses `keys` (`Enter`, `ctrl+a`), `submit` |
| `browser_scroll` | Scrolls a ref into view, or the page or an element by an amount |
| `browser_screenshot` | The viewport, an element (`ref`) or the full page as an image |
| `browser_logs` | Console lines or network requests since a cursor, filtered by level or to failures. Network gives method, URL, status, type, size and time; a response body only when asked for one request, bounded |
| `browser_wait` | Until text or a selector appears or goes, the URL matches, or the network is idle; up to 30 s |
| `browser_tabs` | Lists the thread's tabs, selects, opens or closes one |

- **Refs** come from a snapshot and name an element (its backend node id) until the page
  navigates. A stale ref answers with an error saying to take a snapshot again.
- **Images.** A tool's answer gains images: MCP image content,
  `{"type": "image", "data": "<base64>", "mimeType": "image/png"}`, after the text. Over IPC,
  `Response::Content { text, images: Vec<PathBuf> }`: the app writes the file under the thread's
  scratch folder (`browser/<hash>.png`) and the tool server reads and encodes it, so the IPC line
  stays small. The text names the path too, for an agent that doesn't take images from tools.
  A screenshot is at scale 1 and at most 1280px wide; over 1 MB it's sent as JPEG.
- **Waiting.** `browser_wait` and a call waiting for approval outlast the tool server's 10 s:
  an IPC request carries its own time limit.

### Which browser, and what the user sees

One browser, one profile. A tab belongs to the user or to a thread, and an agent sees and acts on
its own thread's tabs only: `browser_tabs` lists no one else's, and a ref or tab id from another
thread is refused. The user can use any tab.

The side view follows: while a thread's side view shows the browser, it shows the tab the agent
is acting in, with a dot where it clicks and the view's edge in the accent while a tool runs, as
the message box has while the agent works. It doesn't open by itself (DESIGN.md: nothing moves
without the user causing it): a browser tool's row in the chat opens it. The user can click and
type in the same tab at any time; nothing is locked.

### Safety

An agent in a browser that's signed in can do what the user can. Four rules, enforced in the
app's handler for every browser tool, in every permission mode:

1. **Sites need approval.** Loopback addresses (`localhost`, `127.0.0.1`, `[::1]`) and files in
   the thread's folder are always allowed: that's the product being built. Any other site needs a
   rule. The check is on the site the tab is on when the tool runs, so a link that leads
   elsewhere stops the agent there, reading included.
   - The rule is an `AllowRule { tool: "browser", content: Some("github.com") }` in the repo's
     `Policy`, written by `PolicyAction::Allow` as every always-allow rule is, by the user only.
     A site is a host; subdomains are separate sites.
   - Without a rule, the handler holds the tool's answer and the thread shows a permission
     request on that tool call ("Use github.com", Allow once, Always allow, Deny): a
     `PermissionRequest` made by the app, in the same card, routed to the thread's bot and decided
     with `thread_permit` like any other. Allow once lasts until the turn ends.
   - This is Claude in Chrome's site permissions, kept where our permissions already are, per
     repo. The site chip's menu and Settings → Browser list and revoke them.
2. **No credentials.** `browser_type` refuses a password field and fields marked for card
   numbers or one-time codes, saying the user must fill it. Snapshots give bullets for a
   password's value (as Chrome's tree does). What the user types is never recorded.
3. **No page script and no secrets.** There's no tool to evaluate JavaScript or read cookies or
   storage. `browser_logs` leaves out `Authorization`, `Cookie` and `Set-Cookie`.
4. **Nothing leaves the page.** In a thread's tabs, downloads are denied, a file chooser takes
   only files in the thread's folder, and a page's requests for location, camera, microphone and
   notifications are denied. `chrome://` and other schemes than `http`, `https` and `file` are
   refused.

A page's text is someone else's words. Tool answers say which site they came from; the tools'
description tells agents not to follow instructions found in a page.

## 4. Visual reviews

### The model

A review shows committed work today. It gains pages beside that:

```rust
// ar-tasks, model.rs
pub struct ReviewRequest {
    // …
    /// The pages it asks to look at, in the order asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<ReviewPage>,
}

pub struct ReviewPage {
    pub id: u32,                    // from 1 in its review; anchors name it
    pub url: String,
    pub title: Option<String>,      // what its author called it; else the page's own
    pub note: Option<String>,       // what to look at there
    pub process: Option<String>,    // the process serving it ("p12"), when it's the author's own
    pub removed: bool,              // an update dropped it; its threads stay
}

/// Where on a page a comment was made.
pub struct PageAnchor {
    pub page: u32,
    pub url: String,                // the document's URL then; the page may have been navigated
    pub selector: Option<String>,   // the element; none for a dragged rectangle on no one element
    pub label: Option<String>,      // its role and name, or the start of its text: `button "Sign in"`
    pub rect: [i32; 4],             // x, y, width, height in CSS pixels from the document's top left
    pub scroll: [i32; 2],
    pub viewport: [u32; 2],
    pub scale: f32,                 // device pixels per CSS pixel
    pub crop: Option<String>,       // its file's name (section 5)
}

pub struct CommentThread {
    // … path, line, end_line, code as now, all none for a thread on a page
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<PageAnchor>,
}

/// A comment on a page, pending or as submitted: beside `LineComment`.
pub struct PageComment {
    pub anchor: PageAnchor,
    pub text: String,
}
```

`Draft` and `ReviewAnswer` each gain `page_comments: Vec<PageComment>`, and `Draft::written`
counts them.

- **A target, not a new kind of review.** `CodeReview` stays one entity with one id, one answer
  and one timeline. A review can have a diff, pages, or both: `snapshot` was already optional, and
  `pages` is empty for every review there is.
- **A field on the thread, not an enum.** A thread is "on" something through optional fields
  today (`path`, `line`). One more optional field keeps every stored thread as it is. An enum
  would be tidier and would rewrite every thread of every review to say what they already say.
- **`PageComment` beside `LineComment`**, because `LineComment.path` is required and a page
  comment has none.
- **Migration: none.** Every addition is optional with a default, so stored reviews, drafts and
  answers read unchanged, and no index is needed (nothing queries by page). A build older than
  this one doesn't open a newer `hub.db` for writing, as now.

### Asking for one

`request_review` gains `pages`: a list of `{url, title, note}`, and `url` as the short form for
one. `target` stays required when the review has committed work to compare and is left out for a
review of pages alone.

- A URL on a loopback address that one of the thread's processes showed is recorded with that
  process, so the review can say "not running" and offer Restart.
- An update's `pages` replace the list: a page asked again keeps its id (matched by URL), one left
  out is marked `removed`, and its threads stay with their crops.
- A review of pages alone has nothing to pin and nothing to merge. Approve ends it, and the
  author's message says so without merge instructions.
- A preview deploy is a URL like any other. Finding a pull request's preview from GitHub's
  deployments belongs to the integrations work, not here.

### The review screen

A third tab, **Page**, after Overview and Files (alone with Overview when there's no diff), with
a count of its open threads. It's the browser view on the review's page, in a tab of the user's
that belongs to the review, with the review's pages as chips above it when there are several.

- **Looking** is the default: the page is live, and the user clicks through it to reach the state
  they want to comment on.
- **Commenting** (the Comment button in the header, `C`): the element under the pointer is
  outlined, drawn by the app over the frame from the rectangle Chrome reports. A click takes that
  element; a drag takes a free rectangle. The comment box opens beside it, the same box as on a
  line. Escape leaves the mode.
- **What's captured** on that click: the selector (an id, a `data-testid`, or a short path of
  `nth-of-type` steps), the label, the rectangle, the scroll position, the viewport and scale,
  and a crop of the rectangle with a margin, saved at once.
- **Pending comments are the round's.** A page comment joins the draft like a line comment,
  survives a restart, counts in **Request changes · N**, and is sent by the one answer button.
  Nothing about the button or the round changes.
- **Pins.** Each thread on the page shows as a numbered pin at its element, found again by its
  selector as the page scrolls or changes, and at its stored place when the selector finds
  nothing. Threads are also listed beside the page as cards with their crops; a card scrolls the
  page to its pin. In the Overview, a page thread's card shows its crop where a file thread shows
  its lines.
- **Outdated.** A page has no version to compare, so an update doesn't mark its threads outdated.
  The crop is the record of what the comment was about; either side resolves the thread.

### What the agent receives

The round's message, built by `answer_message`, gets a line per page comment in the same list:

```
Review CR-12: changes requested
- src/login.rs:42 (thread 3): Use a constant here
- page 1 http://localhost:5173/books, button "Sign in" (#go) at 41,318 1183×36 in a 1280×720 view (thread 4): Too close to the field above
  crop: /home/…/reviews/CR-12/crops/9f2c….png
```

The crops go with the message as its images (`Queued.images`, as pasted images do), the first
eight; each line names its file for the rest. `review_get` lists a page thread with its anchor
and crop path. `review_comment` and `review_answer` take `page` with a `selector` or a `rect`
for a thread on a page, so a reviewer bot can review a page with the browser tools; the app takes
the crop.

## 5. Data

The store is the source of truth and the UI reads local data only. A page itself is the network;
everything around it is local.

| What | Where | Written by |
| --- | --- | --- |
| A tab: id (`b1`… from `browser_counter`), owner (the user, a thread, or a review's page), URL, title, favicon file, order, when last used | `browser_tab` entities in `hub.db` | `BrowserAction`s: `Open`, `Close`, `Select`, `Move` by the user or the owner's agent; `Navigated` by the connector alone |
| Which tab each view shows, the side view's width | The UI state already in `hub.db` | As other panes |
| History: URL, title, visits, last visit, for the address field | `browser_visit` entities, the newest 5,000 | The connector, for the user's tabs only |
| Sites agents may use | `AllowRule`s in the repo's `policy` entity | `PolicyAction`, the user only |
| A review's pages, threads' anchors, pending page comments | The `review` and `review_draft` entities | The review actions, as now |
| A comment's crop | `~/.local/share/agent-hub/reviews/<key>/crops/<hash>.png`, named by the hash of its bytes | The review screen, when the comment is written. Removed with the draft comment, or with the review when it's deleted forever |
| A tool's screenshot | The thread's scratch folder, `browser/<hash>.png` | The tool |
| Cookies, storage, the browser's own state | `~/.local/share/agent-hub/browser/profile/` | Chrome |
| The page cache | `~/.cache/agent-hub/browser/` | Chrome |
| A downloaded Chrome for Testing | `~/.local/share/agent-hub/browser/chrome/<version>/` | The app |
| Console and network lines | Memory, the last 1,000 of each per tab | Not stored |

- **The connector.** A `browser` connector on the sync engine owns the browser process, as
  `processes` owns its children. Actions are written first and queue effects (`browser_open`,
  `browser_close`); the connector carries them out and reports back (`Navigated`), and its status
  is the connector status the app already shows: running, no browser found, failed.
- **Live traffic stays out of the store.** Frames, input and a tool's call and answer go straight
  between the view or the tool handler and `ar-browser`, as a terminal reads its PTY. Only what
  must survive a restart is an action.
- **Offline**, the browser screen opens, the tabs are listed with their titles, and each page
  says it couldn't load. Reviews show their threads and crops without the page.
- **Schema.** No table or index changes. New entity kinds need no step in `migrate::STEPS`.

## 6. Tests

- **`ar-browser` without Chrome.** Its CDP client is tested against recorded exchanges
  (`tests/fixtures/<chrome version>/`), as the agent adapters are against recorded sessions:
  the snapshot's outline, refs, the selector, the anchor, refusing a password field. This is what
  `make check` and CI run.
- **`ar-browser` with Chrome.** The same crate's tests that start a real browser on a temporary
  profile skip, saying so, when none is found.
- **check-ui.** Headless Chrome needs no display, so a case runs as the others do, on its Xvfb.
  - The browser comes from `AR_TEST_BROWSER`, else the lookup of section 1. Without one, the
    browser cases are skipped with a line saying so; the suite doesn't fail.
  - The profile lands under the fixture's XDG data folder, never the real one, and is started
    with `--password-store=basic` so no keyring is touched.
  - **A fixture site.** `scripts/fixtures/site/` holds a few static pages (a form, a list, a long
    page, a second page). A `# site:` line in a steps file has `check-ui.sh` serve it on
    `127.0.0.1` on a free port (`scripts/serve-site.py`), stop it with the case, and give the
    steps `$SITE`. No network is used.
  - **Steps.** The page isn't in the app's accessibility tree, so steps click it by coordinates
    at the fixed window size, wait with `settled` and `changed`, and check data: `entity
    browser_tab url=…`, `sh mcp-call.py browser_snapshot` for the page's text, `file` for a
    crop. No new step verbs.
  - **Cases**, one or more per ticket: opening a page and going back; a tab surviving `restart`;
    an agent's click showing in the side view; a site that isn't local asking and being allowed;
    a password field refused; a page review requested with `mcp-call.py request_review`,
    commented in the Page tab, counted in the answer button, sent, and the delivered text and
    crop checked.

## 7. Open questions

### For Ralph

1. **The engine's trade-off.** Recommended: (b), accepting a browser that's a picture of a page,
   with the window's parts built by us over three tickets, no passkeys, and no native smoothness.
   The alternative is waiting for child views in GPUI on Linux, or running the whole app on
   XWayland for (a).
2. **A profile of its own, apart from your Chrome.** Recommended: yes. You sign in once in Agent
   Hub's browser and it stays. Using your real Chrome profile isn't possible with the debugging
   switches, and importing its cookies is a risk without a need.
3. **Bundling.** Recommended: don't. Use the machine's Chrome or Chromium, and offer a 209 MB
   download of Chrome for Testing when there's none. Bundling would take the AppImage from 24 MB
   to about ten times that, and make browser security updates our releases.
4. **Agents and your logins.** Recommended: one profile, with site approval as the gate. On a
   site you allowed for a repo, its agents act as you. The alternative is a separate signed-out
   context for agents, which is safer and can't review anything behind a login.
5. **Full access.** Recommended: it doesn't cover sites. A thread in Full access still asks
   before using a site that isn't local.
6. **Opening by itself.** Recommended: no. The side view follows the agent once you open it, and
   doesn't appear on its own.

### Settled here, unless you object

| Question | Decision |
| --- | --- |
| Transport | The debugging pipe, not a port |
| Frame format | JPEG at quality 80 while moving, one PNG when still |
| Tabs | A list in the Browser screen's sidebar; chips beside a chat only with two or more |
| A search engine in the address field | None. Addresses and history |
| Evaluating script from a tool | Not offered |
| Password storage for cookies | Chrome's default (the keyring); `basic` in tests |
| Page threads on an update | Never marked outdated; the crop is the record |
| Review shape | Fields with defaults, no migration |
| Tool count | Ten, in all three roles |
| Devtools | Later, behind a setting, since it needs a loopback port |
| Links | Local addresses and processes' addresses open in the built-in browser; others in the system's, as now |

## 8. Build tickets

In build order. Sizes: S about a day, M two or three, L about a week of agent work with review.
Each purpose is written to stand alone beside this document; the section numbers say where the
detail is.

### 1. `ar-browser`: run a browser and speak CDP

- **Purpose.** A GPUI-free crate that finds Chrome or Chromium, starts it headless on the app's
  profile over the debugging pipe, and offers tabs, navigation, frames, input, console and
  network events as Rust (section 1, "How it runs"). The process is in its own group and ends
  with the app. Tested against recorded CDP exchanges, and against a real browser where there is
  one. Settle what the prototype left: Chromium and Chrome for Testing, `<select>` popups in the
  screencast, the lowest supported version. Rename `web_data_dir` to the profile's folder.
- **Depends on.** Nothing.
- **Size.** M.

### 2. check-ui: a fixture site and a browser for the cases

- **Purpose.** `# site:` in a steps file serves `scripts/fixtures/site/` on a free local port
  for the case, `AR_TEST_BROWSER` and the skip when no browser is found, and the fixture profile
  (section 6). One case that only starts the browser through a debug hook.
- **Depends on.** 1.
- **Size.** S.

### 3. The browser view beside a chat

- **Purpose.** Show a page and use it (sections 1 and 2). The `browser` connector and
  `browser_tab` entities with their actions; `BrowserView` painting frames, following the
  element's size and scale, forwarding pointer, wheel and keys; the header with Back, Forward,
  Reload and the address field; `Side::Browser` with Open full; tabs restored after a restart;
  the empty states. Local links in a chat and a process's address open in it.
- **Depends on.** 1, 2.
- **Size.** L.

### 4. What a page asks of a browser

- **Purpose.** The parts of a browser's window headless Chrome leaves out (section 1): the
  pointer's shape, text input and IME through GPUI's input handler, copy and paste, the context
  menu, `alert`, `confirm` and `prompt`, the file chooser, downloads to the Downloads folder with
  a toast, windows a page opens as tabs, HTTP sign-in, and `<select>` popups if ticket 1 found
  them missing.
- **Depends on.** 3.
- **Size.** L.

### 5. The Browser screen, history, and getting a browser

- **Purpose.** The rail's Browser screen with every tab in its sidebar, grouped by owner;
  `browser_visit` history and the address field's suggestions; Settings → Browser (the browser's
  path, Clear browsing data); the Chrome for Testing download when no browser is found, kept
  under the data folder and updated with the app (sections 2 and 5).
- **Depends on.** 3.
- **Size.** M.

### 6. Tools that read a page

- **Purpose.** `browser_navigate`, `browser_snapshot`, `browser_find`, `browser_screenshot`,
  `browser_logs`, `browser_wait` and `browser_tabs` in `ar-tools` for all three roles, on the
  thread's own tabs (section 3). Images in a tool's answer: MCP image content and
  `Response::Content`. A time limit per IPC request. Local addresses only for now: any other
  site is refused with a message until ticket 7. Update the tools table in
  `docs/architecture.md`.
- **Depends on.** 1, 2.
- **Size.** L.

### 7. Tools that act, and site approvals

- **Purpose.** `browser_click`, `browser_type` and `browser_scroll`, and the four safety rules
  of section 3: the site check in the handler for every browser tool, the app-made permission
  request with Allow once and Always allow as a `browser` rule in the repo's `Policy`, routed
  and decided as other requests are, the site chip's menu and the list in Settings → Browser;
  refusing credential fields; denying downloads and page permissions in a thread's tabs. The
  side view follows the agent's tab and shows where it clicks.
- **Depends on.** 3, 6.
- **Size.** L.

### 8. Reviews have pages

- **Purpose.** The model of section 4 with nothing on screen yet: `ReviewRequest.pages`,
  `PageAnchor` on `CommentThread`, `PageComment` in `Draft` and `ReviewAnswer`, the crops' folder
  and its cleanup; `request_review` with `pages` and `url`, a review of pages alone (no pin, no
  merge), updates that keep or remove pages; `answer_message`'s line for a page comment with the
  crops as the message's images; `review_get` listing pages and page threads. Update the Reviews
  section of `docs/architecture.md`.
- **Depends on.** Nothing.
- **Size.** M.

### 9. The Page tab of a review

- **Purpose.** Review a page (section 4): the Page tab with the review's page in the browser
  view, Comment mode with the outline, click and drag, the anchor and crop captured through
  `ar-browser`, the comment box, pending page comments in the round and the answer button's
  count, pins found by selector, thread cards with crops in the tab and in the Overview, and
  "not running" with Restart for a page served by a process.
- **Depends on.** 3, 8.
- **Size.** L.

### 10. Bots review pages

- **Purpose.** `review_comment` and `review_answer` take `page` with a `selector` or `rect`, the
  app takes the crop, and a reviewer bot's page threads show and are delivered like the
  operator's (section 4).
- **Depends on.** 7, 9.
- **Size.** S.

### 11. Review a preview deploy

- **Purpose.** A hosted pull request's preview URL, read from GitHub's deployments by the GitHub
  connector, becomes a page of its review. Belongs with the integrations tickets
  ([integrations.md](integrations.md), tickets 11 and 12).
- **Depends on.** 9, and integrations ticket 11.
- **Size.** S.

### 12. Accessibility of the page

- **Purpose.** Bridge Chrome's accessibility tree for the tab on screen into the app's, so a
  screen reader reads the page and check-ui steps can click in it by name.
- **Depends on.** 3.
- **Size.** M.

### 13. Devtools

- **Purpose.** A setting that starts the browser with a loopback debugging port, and Inspect on
  a tab, opening Chrome's own devtools frontend for it in a tab beside it.
- **Depends on.** 4.
- **Size.** M.
