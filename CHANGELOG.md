# Changelog

All notable changes to Agent Hub are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/). Each version's section becomes the
notes of its GitHub release.

## [Unreleased]

### Added

- You can comment, reply, resolve threads, submit a review, merge (squash where the repo allows it) and close a GitHub pull request from Agent Hub; a refusal shows GitHub's reason.
- `review_comment` and `review_answer` take `for_operator` to post a bot's or agent's words on GitHub as you; without it they stay in Agent Hub.
- Bots handle each ticket's back-and-forth in a side thread of their own: a worker's question or permission, a plan that's ready, a review, a status change or a blocked ticket's answer go to the bot's thread for that ticket, which is made when the ticket first needs it and ends when it's done or cancelled, instead of landing in the bot's main thread, which stays your conversation. Side threads show folded under the bot with its task threads, never ask for you, and hand a result back with the new `report_to_main` tool (it arrives in the main thread as a message from the ticket's side thread); the main thread reaches one with `thread_send`. They run the bot's own instructions and memory, on a cheaper model by default. A bot's settings have Side threads: a switch to turn them off (everything comes to the main thread, as before) and a model. Two side threads never land work on the same repo's main at once: bots take a per-repo lock with the new `repo_lock` and `repo_unlock` tools.
- Agents and bots can read and change the app's settings and integrations: `settings_get` lists the settings (or finds some by words) with their values and what each allows, and `settings_set` changes one, checked as the Settings page checks it. `integration_list`, `integration_get` and `integration_update` read Linear and GitHub (account, how they're authorized, last sync, error, teams, each team's status map, the pull request scope and each repo's sync switch) and do what Manage does: turn a team on, change the status map in either direction, choose the pull requests, switch a repo, sync now and disconnect. Keys and tokens can't be read or set through them, and the permission mode can't be changed: enabling a service and what agents may do stay yours, in Settings. When an agent changes a setting or an integration, a note says so ("Hubie changed the Linear status map").
- Chats name themselves: after a chat's first reply, Agent Hub asks the chat's own agent CLI (Claude Code on Haiku, or Codex at low effort, with no tools and no MCP servers, and nothing saved as a session) for a title of about three to six words in the chat's language. It replaces the first line of your message as the chat's name in Conversations and History, and if the request fails or takes too long the first line stays. It happens once per chat, never after a rename, and not for a ticket's threads.
- Rename in a chat's right-click menu in Conversations edits its name in place (Enter saves, Escape cancels, an empty name is refused), and agents can rename a chat with the new `thread_rename` tool.
- Create a ticket in Linear: New ticket has a host chip beside the repo (Local or a Linear team), and `task_create` takes `host: "linear"` and `team`. The ticket shows at once and gets its Linear key when Linear answers; if Linear refuses it, the toast offers Keep as local.
- Move to Linear… on a local ticket's page or board menu creates it in Linear with its comments; its AH key keeps opening it.
- `task_comment` takes `for_operator` for a comment you asked an agent or bot to post on a Linear ticket: it goes to Linear as you and shows here as the bot's, marked "Posted to Linear for you".
- A bot on a Linear ticket works for you as its delegate: Linear keeps you as the assignee and is never told about the bot. The assignee picker groups teammates and bots on Linear tickets.
- Project updates, as in Linear: a project's page has an Updates section where you post a written update with a health (On track, At risk, Off track), then edit or delete it from its menu (the toast after a delete has Undo). The latest update's health shows on the project's page and in the Projects list. Agents and bots get `project_update_post`, `project_update_edit`, `project_update_list` and `project_update_delete`, and `project_get` includes the latest update and the health.
- Linear projects sync both ways. Its projects (with their status, lead, dates and description) and the project each ticket is in arrive with the teams you chose, and what you change on one here goes out: its name, description, status, lead, dates and archiving. A project's updates sync too: its written updates and their health arrive with their authors, and updates you post, edit, delete or bring back with Undo go to Linear. A ticket you put in a Linear project is put there in Linear; one put in a local project (or a Linear ticket in a project of another host) keeps that here and isn't sent.
- New project asks where it's made once Linear is connected: Local or a Linear team (`project_create` takes `host` and `team`), and a local project's page has Move to Linear… beside Archive. Linear projects and their rows carry Linear's mark.

### Changed

- The board and the task list put To do before Backlog, as Linear's lists do: what's planned comes first.
- The GitHub token needs write access to pull requests (Pull requests: Read and write).
- Comments by agents and bots on a Linear ticket stay in Agent Hub; only yours go to Linear, unless you asked for one to be posted for you. Moving a local ticket to Linear sends the same.
- Linear ticket keys and GitHub pull request keys in chats, ticket text and comments now link to their tickets and reviews when Agent Hub has them; other look-alikes such as `ISO-9001` stay plain text.
- A review says how many commits its branch is behind the target, instead of the local branch being behind its remote, and tells its author once each time the target moves, so they can rebase.
- Your own comments on a review no longer show as a card in the author's chat; the agent still receives them.
- Linear tickets can be deleted. The confirm says it archives the ticket in Linear too, and restoring it unarchives it.

### Fixed

- Images in a review's summary and comments show inline on the review, as on tickets, and open in the lightbox with the review's other images. An agent's or bot's `review_comment`, `review_answer` and `request_review` keep the local files their texts link, as `task_comment` does (a missing file refuses the call), and comments that already link an image by its path show it too.
- A local review compares with the target's newest tip, so it shows only its branch's changes even when your local copy of the target is behind its remote.
- The updates icon in the status bar is the size of the agent icons beside it and lines up with them.
- The voice recording strip's waveform runs across the whole width of the message box.

## [2.0.0-alpha.1] - 2026-12-15

Agent Review is now Agent Hub, and it changes direction: instead of a review tool beside your coding agent, it becomes
the app you work with your agents in. It runs on GPUI, the UI framework of the Zed editor, instead of GTK, to look the
same on Linux, macOS and Windows.

### Added

- A bot's automation can run a script from its home: `automation_create` and `automation_update` take a `script` (a file in the bot's `scripts/`, with its arguments and a timeout of 1 to 60 minutes, 10 by default) in place of a message or a task, with any trigger. The script runs in the bot's home with the bot's key (so it can `agent-hub call` and `agent-hub notify`), as a process of the bot: its side panel shows it with its log and Stop, and `process_list` lists it. Upcoming says "Runs scripts/<name>", and the popover's recent runs show the exit code and the last lines it wrote. A script that exits with an error or runs out of time tells the bot once ("scripts/<name> failed: …"); one that succeeds says nothing unless it calls `agent-hub notify`.
- A download icon beside agent usage opens Updates when Agent Hub, Claude Code or Codex has a newer version. Install updates for the Agent Hub AppImage, native Claude Code and npm Codex from the dialog. Agent Hub restarts after its update. Running agent sessions pick up the new version the next time they start.
- Type `#` in a ticket's comment or description to reference a ticket or a review: the menu finds them by id or title (`#login` finds "AH-12 Login screen", `#cr-3` finds CR-3), open and recently updated ones first, and picking one writes its id, which shows as a link.
- A bot's scripts have guards and a place in its instructions: at most 60 calls a minute per bot and 5 runs of the same script at once (over it, the call or run gets an error naming the limit, and the bot hears of it once a minute at most); while a bot is paused, by a usage limit or by someone, its running scripts stop, its calls are refused and its script automations wait (Upcoming says "Held while its bot is paused", and they aren't counted as missed) until it resumes; deleting a bot ends its key and stops its scripts. Bots are now told about `scripts/`, `agent-hub call` and `agent-hub notify`.
- Bots can call Agent Hub from their own shell and scripts, without a turn: `agent-hub call <tool> '<json>'` runs one of the bot's tools as that bot (`--json` for the raw result, `--list` for the tools and their schemas, a non-zero exit when the tool fails) and `agent-hub notify '<text>'` leaves a note, marked as from the script, in the bot's next batch of notices. Each bot's session gets its own key for this in its environment, held in memory only and ended when the bot is deleted or the app quits, and an `agent-hub` that always finds the running app on its `PATH`; worker threads never get one.
- Pull requests from your selected GitHub repos appear as read-only reviews, with their diffs, review rounds, comments and check status. Choose pull requests involving you or all open ones in Settings → Integrations. Agent Hub matches pull requests to tickets by branch or ticket key, and you can link an unmatched pull request from its review page.
- Edit Linear tickets and post or edit comments from Agent Hub, including when offline. Linear wins when the same field changes on both sides, and a toast tells you what was replaced. Settings → Integrations lets you retry or discard unsent edits and choose how each team’s workflow maps to Agent Hub statuses.
- **Planning**, a ticket status between To do and In development. Move a ticket there (from its status, a drag or `task_update`) and Agent Hub starts a planner: an agent of its own, in a worktree of the ticket's repo, that reads the code and writes the ticket's Plan. Its version blocks the ticket on you (or on the bot it's for), who approve it, which moves the ticket to To do, or send it back with what to change, which returns it to Planning and tells the same planner. A comment on the ticket while it waits on you reaches the planner too. The planner is Claude Code on Sonnet unless you pick another in Settings → Agents → Planner, or name one on a ticket (the Planner chip next to its agent; `planner` and `planner_model` on `task_create` and `task_update`). A plan you write, or a bot writes for its own ticket, is approved as written and the ticket can go straight to In development; with no plan at all, In development builds from the ticket's purpose. A Linear state named Planning maps to Planning, and Planning is sent as the team's first started state otherwise.
- Agents and bots can open a review of any branch of a repo Agent Hub knows: `request_review` takes `repo` and `branch`, and compares that branch with `target` whatever is checked out there, with no ticket, worktree or folder of their own to review from (a bot's home isn't a repository). The review is on the ticket when one is given, else on the asking thread; asking again keeps both, and an approved review's merge instructions name the repo.
- Repos opens files in tabs, as in Zed: a tab row with a close button on each (a middle click closes too), opening an open file switches to its tab, and the tabs come back when the app restarts. A panel on the right, which the toggle in the top bar hides and its edge resizes, lists the repo's commits on its branch, newest first, or the commits that changed the open file, renames followed, with the next page loading as you scroll. Clicking a commit of a file's history opens what it changed in that file as a tab of its own ("repos.rs @ 1a2b3c4"); a commit of the repo's history opens onto its changed files, each opening its diff. Closing the tab, or Escape, goes back.
- Copy a chat's ID from its right-click menu in Conversations (a bot's too), to paste into another chat or a bot's chat: its agent reads that conversation with `thread_read`.
- Connect Linear and GitHub in Settings → Integrations. Save a Linear API key, or a GitHub token (GitHub also connects with the GitHub CLI's sign-in, and shows which you're signed in as); both are kept in the system keyring. A key GitHub or Linear refuses is a toast. Each service shows how the connection is doing, and its dialog has Sync now and Disconnect; choose the Linear teams to sync (none are on until you pick), which of your repos on github.com sync (a switch in the repo's settings), and whether pull requests are those involving you or all open ones.
- Linear issues of the teams you pick in Settings → Integrations arrive as tickets, with their comments and teammates, and stay current: every open issue and those closed in the last 90 days at first, then changes every minute, and the ticket on screen every 15 seconds. They show Linear's key and mark, the state Linear calls it on hover over its status, who it's assigned to (you, when it's assigned to you there), and the people who wrote and watch it. Tickets that Linear no longer has are archived here. Linear tickets are read-only here for now: their controls are disabled and say so, until changes to them are sent to Linear.
- Tickets, documents and reviews can live on a host such as Linear or GitHub. A hosted item shows its host's logo before its key (the key it has there, such as WW-9514 or agent-review#123) on the board, in lists, in Ctrl+P and on the Reviews screen, and a chip with the logo and key in the header of its page opens it on the host. Typing a hosted ticket's key, or a key it had, finds it in Ctrl+P and names it for agents. The ticket filters get a Host field (Local, Linear).
- Search from any screen with Ctrl+P (⌘P on macOS, changeable in Settings): type to find a file of any of your repos (each result says its repo, and the repo chip narrows the search to one), a ticket, a document, a review or a conversation, switch between them with Tab, and press Enter to open it.
- Projects, as in Linear: a Projects screen in the rail, under Tasks, lists them, and a project's page shows its name, description, lead, status and start and target dates, all edited in place, with its tickets and a New ticket button. A ticket is in one project at most, set on its page or in New ticket, and the board filters on Project. Archived projects sit in their own group and come back with Restore. Agents and bots get `project_list`, `project_get`, `project_create` and `project_update`, and a `project` (a project's name or id) on `task_create`, `task_update` and `task_list`.
- A Reviews screen in the rail lists the open reviews, those waiting on you on top, then those waiting on others, and a History link at the foot opens the done ones, newest first, with a search; a review opens beside the list, J/K and Enter move through it, and Ctrl+Shift+R jumps to the next one waiting on you.

- A conversation can become a bot: right-click it in Conversations and choose Make a bot…. The conversation continues as the bot's own thread, with the same agent session, and the agent is told, out of your sight, to write its instructions from the conversation.

### Changed

- Settings → Integrations is a list of services, each with its logo, name and what it does. Enable opens a dialog to set it up: Linear asks for its API key and then which teams to sync; GitHub asks how to authorize, with the GitHub CLI or a personal access token (and the scopes it needs), and then which pull requests to sync. Once a service is on, its row says how it's syncing in one line ("Synced just now · ada · GitHub CLI") and Manage opens the same dialog to change the sign-in or the choices, Sync now or Disconnect. A key or token a service refuses is a toast, and nothing on the page shifts. The repos that sync pull requests from GitHub are no longer listed there: each repo's own settings (Repos → the repo → Settings) has a "Sync pull requests from GitHub" switch.
- Linux releases ship as an x86-64 AppImage. The installer adds Agent Hub to your app launcher without sudo and keeps the previous AppImage for rollback.
- A row of the Reviews list gives its title the whole first line, with no icon: the review's key and when it last moved lead the line under it, before its repo, ticket, who asked and its state.
- The Tickets screen has no sidebar: its views are tabs above the board, as in Linear. Kanban opens first, a board of the open tickets you're assigned or watching, then To review, Waiting on me, Backlog and All tickets, each keeping its own filters and layout. The filter, board and list buttons and a More options menu are on the right of the tab row, with Recently deleted in that menu; the filter button gets a dot while a view's filters are changed, and Save as new view in its menu adds them as a tab of your own, renamed or deleted from its right-click menu. The view you left on is the one that opens next time, and views you had saved in the sidebar become tabs. The ticket filters get an Involving me field (assigned to me, watching, created by me).
- Clicking a bot's Upcoming row opens a popover with the automation's details: what it sends or the task it makes, its schedule, its next run, its runs so far and its latest ones. Its right-click menu still runs, pauses and deletes it.
- A ticket's worker builds, and never plans: it starts on the approved plan (or the ticket's purpose) in the app's permission mode, and Claude Code works on Sonnet (it started in plan mode on Opus until now). `set_plan`, the tool that shows a conversation's progress checklist, is now `set_steps`, so it isn't taken for a ticket's plan.
- A ticket's plan no longer has a section on its page: it's listed with the ticket's documents like any other document, and opens on the document's page, which has **Approve** and **Send back** in its header while the plan's newest version is proposed. **New plan**, beside Add subtask, writes a ticket's plan.
- Picking another agent in the message box's model picker of a conversation that has started carries it over to that agent when you send, history included, and goes on past a usage limit's pause. Picking a model of the same agent switches it as before.
- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- A bot needs only a name and, if you like, starting instructions: the "what it's for" line is gone. A bot keeps its instructions.md up to date itself, and every fresh session starts from it. Bots that already have a purpose keep it.
- An Upcoming row has no icon or hover buttons: its schedule reads in words ("Weekdays at 10:00", "Every 2 hours", "Monthly on the 1st at 09:00") instead of as a cron expression, and right-clicking it offers Run now, Pause or Resume, and Delete….
- Agent Hub signs in to MCP servers itself, once for every agent, and checks them itself. Settings → MCP servers has one Sign in per server (it opens your browser), and every server's status (Connected with its tool count, Needs sign-in or Failed, with the reason in its tooltip) is the same whichever agent you use. A signed-in server is refreshed in the background, so a chat no longer hits an expired sign-in. Servers are checked when you open the screen, after you change one, and now and then.
- A done ticket's plan is archived, and the Documents explorer lists only documents that aren't archived. Archived documents still open from links, are found by Ctrl+P and are edited as any other; the document shows a quiet "Archived" mark and a Restore button.
- A banked limit reset is offered only once a usage limit is reached; before that, applying it would waste it. The document header has no Saved icon or Archive button any more: archive from the document's row in the sidebar.
- The repo chip's menu in a new chat lists your repos first (and No repo, Add repo…); picking one opens its branch and New worktree in the same menu, and Escape or Backspace in an empty search goes back.
- Repo folder terminology now matches across the app, settings and tools. Existing repo selections, conversation state and agent setup carry over on startup.
- In a card in chat, a row with a review leads with the review (its state icon, key, title and state) and opens it, with its ticket as a small chip on the right that opens the ticket. A row no longer has an Open button for what a click on the row already opens.
- Cards in chat no longer offer Approve or Request changes; open the review to answer it.
- The tools agents and bots use take a repo folder as `repo` (`task_list`, `task_create`, `task_update`, `review_list` and an automation's task). `project` now only means a project, so a repo's folder is always `repo`; your tickets, reviews, filters and settings move over on their own.
- A ticket's plan is now a document in the Plans folder, linked to the ticket as its Implementation plan: its versions are the document's history, editing the document writes a new version of the plan (approved or proposed as before), and existing plans move over with every version.
- While a tool call runs, its row alone says "Running": the line under the conversation no longer repeats it (its space stays, so nothing moves between calls). The work's heading, its calls and a subagent's tool count share one text size, and a subagent with no calls yet no longer shows "0 tools".
- A code review keeps your place when it updates while you read it: comments, replies and state changes move nothing, the Overview holds what you're reading when things above it grow, and a new commit keeps Files at the file you were reading.
- A review opened from a chat (a link, a card or a hover card) opens beside the chat, in a side view you can resize, so you can keep talking to your agent while you read it; **Open full** shows it on its own page, and Close or Escape gives the chat its width back. Reviews opened from the board, a ticket or Waiting on me still open on their own page.
- A code review opens on its Overview (the "Open reviews on their files" setting is gone), with `main ← branch` beside the Overview and Files tabs, where the head branch shortens with an ellipsis on a narrow screen, instead of on a row of its own. In the Overview, a thread on a line opens in place from its compact card, with its code, every comment, Reply and Resolve, and a **Show in Files** button that takes you to its lines; click its head to fold it again.
- An agent working for a bot finishes with task_complete instead of asking for a review: the bot opens the review of its work, so your answers and comments reach the bot, which notes how you want work done and passes on what needs doing. Agents you work with directly still ask for review themselves.
- A code review has one answer button: Approve with no comments pending, Request changes · N once you've commented, switching as you go and sending at once (Ctrl+Enter too), with no Submit review dialog. A comment on code is always part of the pending round (Cancel and Comment), and the Overview box has one Comment button that posts right away.
- While an agent works, the message box has one button in one place: Stop while the box is empty, Send once you type (clear the box to stop instead), so the buttons no longer shift.
- A resolved conversation in a code review folds to its one head line (where it is and Resolved), without the first comment under it.
- A bot lists only the threads of its open tickets under it in Conversations: once a ticket is done or cancelled, its thread leaves the list (it stays reachable from the ticket).
- A ticket a bot owns no longer shows "Agent idle" on its card or page: following its agent is the bot's job. Tickets that are yours or unassigned still show it.
- Voice input records in a strip above the message box, with live microphone levels, Stop (transcribes) and Cancel (the X, or Escape), while the box gets an accent border and glow and nothing in it moves. Voice input problems, such as a missing OpenAI API key (with Open Settings), show as notifications instead of a line above the box.
- What an action comes to shows as a notification instead of a line that appears under the controls and pushes the layout around: a limit reset applied (or not) in the usage card, a failed setting, ticket move, attachment, delete, memory save or automation save, and a terminal that can't start. The limit reset card never changes height after Apply; its Apply button shows it's working, and a small warning icon with a tooltip says when its resets couldn't be refreshed.
- A ticket starts on its assigned agent. With no agent named, it uses the first enabled agent in Settings, or Claude Code if there is none. A thread paused by a usage limit can continue with the other agent when someone chooses it.
- When a ticket is blocked waiting on someone you @-mentioned, their answer no longer moves it back by itself (they can still move it back themselves when their answer settles it). It stays Blocked, its card, list row and page say who answered ("@Hubie answered") instead of "Waiting on @Hubie", and its owner hears the answer: the agent working on it gets it as a message and moves the ticket back when it goes on, and its assignee gets a notice (you get a notification, and your own blocked ticket with no agent on it waits on you in Waiting on me). Blocking it again with another question waits on them again.
- Agents and bots are told that a ticket's status is usually its owner's to move (its assignee, or the agent working on it for them), though anyone may move it when it makes sense, such as whoever answers a blocked ticket's question. Otherwise, on someone else's ticket they comment or @-mention its owner rather than move it. Nothing stops anyone from changing any ticket.
- The Tasks sidebar leads with **My tasks** (your open tickets) and **To review** (tickets whose review waits on you, and your finished work in review), each with its count, then All tasks, Waiting on me and Recently deleted. The board opens on My tasks the first time, and on the view you picked last after that. In development, Bots, Agents and Blocked are no longer in the sidebar: they're in the filter menu (To review is there too), and any filter can still be pinned to the sidebar. Views you renamed or pinned yourself stay.
- Bots make a small, clear change in a repo themselves (a few lines, a setting, a wording) instead of making a ticket for an agent; bigger work they still plan and hand out.
- The context circle beside the send button is as big as the icons next to it, with a thicker ring, so it reads as a gauge of how full the agent's context is rather than a loading spinner.
- A ticket's page no longer names its repo in the breadcrumb above it: it reads "Tasks › AH-49 Title", leaving more room for the title. The repo is still shown in the ticket's Properties.
- Conversations' **Bots** and **Chats** headings each have a **+** at their right end: the one beside Chats starts a new chat, in the repo of your last one, and the one beside Bots opens the new bot form. They replace the **+** at the top of the sidebar and its New chat / New bot menu. The Bots heading shows even before you have a bot, so you can make the first one.
- MCP servers are available everywhere: every chat, ticket worker and bot, in every repo, gets each server in Settings › Agents that's on. Servers no longer belong to one repo or one bot, so a repo's settings and a bot's settings no longer list MCP servers, and servers imported from a repo's `.mcp.json` are everyone's too. Servers you had set up for one repo or one bot are now everyone's when Agent Hub starts; where two had the same name, the one that's on is kept, then the one for every repo, then the one changed last (then the one you signed in to, then the one whose repo or bot sorts first), and the others are removed (their saved values stay in the keyring).
- Tickets and code reviews have keys, as in Linear: a ticket is AH-155 and a review CR-9 (code review), with the same numbers as before, everywhere they show: the board, lists, breadcrumbs, hover cards, notifications and what agents and bots are told. Write AH-155 or CR-9 in a chat to link to it; another tracker's key, such as WW-9512, doesn't link. The old forms still work: t155, Review r9 and their links in older conversations still link, and agents can still name tickets and reviews by them. Tickets' descriptions, comments and outcomes and reviews' comments are updated to the new keys when Agent Hub starts, leaving code, paths and branch names alone.
- After making a review change as requested, agents resolve its thread without posting a reply. They reply briefly when they have a question or a decision to explain, and summarize the round in one short update.
- A ticket in review shows its review's id on the board and in the list, for example "CR-9", with the review's state as its icon instead of in words; hover it for the state, click it to open the review. The id stands out when the review waits on you.
- Code reviews no longer wait on Git. What a review shows (its branches and their commits, the files it changes with their counts, whether it's merged) is kept with your other data and read in the background, so a review, a ticket's Review row, hover cards and the board show at once, offline too, with "Updating…" while a newer read is on its way instead of an empty or frozen screen. Diffs and images are fetched when shown and kept by commit, outside the database. An open review follows its branch wherever it moves, a commit in another worktree or a branch moved while something else is checked out included, and closes as merged as soon as its work shows up on its base branch, instead of at the next minute. An agent's `request_review` answers at once with the review's id while the diff is pinned, and hears in a message if pinning fails.
- The pill above a bot's message box says what its tasks are actually doing instead of counting every task in development as running: "2 running · 1 paused", "All paused" or "All idle", with a pause or idle mark instead of the running animation when nothing runs. Its panel lists the working tasks first, then those waiting on someone, then paused and idle ones. The pill and its panel are centered over the message box.
- Your MCP servers no longer add to what every conversation starts with. An agent used to be given each server that applies, and with it every tool's name and the server's instructions, in every session, used or not. It now gets one gateway with two tools: one searches your servers' tools and returns the ones that match with how to call them and their server's instructions, the other calls a tool. Ten servers cost a Claude Code session about 3,400 tokens on every call before, and about 140 now; a session that never uses them starts none of them. A call still shows in the conversation as the server's own tool, asks permission as that tool ("add_note · notes"), and Always allow covers that tool alone; rules you saved before still apply. A remote server you signed in to through an agent is still given to that agent directly.
- In a code review's unified diff, a comment's lines can run from removed lines into added ones, as on GitHub: drag over the line numbers, or from a line's **+**, across removed, added and unchanged lines, and every line in the range is highlighted. The comment box reads "Comment on lines L45–R894", the thread shows under the range's last line, and it keeps all the lines it was written on. Agents read such a range as "L45–R894" with those lines in `review_get` and the messages they receive, and can start one with `review_comment` (`start_line` and `start_side` with `line` and `side`, as GitHub's API names them). Side by side, a range stays on one side.
- A code review's Overview reads like a pull request's conversation: one stream in order of time, on a line, instead of a timeline with the commits listed apart. Commits show as rows with their author's face, subject, short id and time, grouped as "Demo pushed 2 commits", and a commit's subject opens what it changed alone in Files (**All changes** goes back). Comments and answers with a message are cards with their writer's face; asking for a review, adding a reviewer (with their note), resolving a thread and merging are small rows. A thread on a line shows as a compact card with its file and line, its first comment and its replies or Resolved, and opens it in Files. When the agent updates the review, its new commits show by themselves, then "asked you to review again", and what it said is a comment of its own.
- Code review comments on lines, files and the Overview can be saved as a pending review. **Submit review** sends the verdict, optional summary and feedback together in one author turn. Pending comments and replies survive a restart, and **Add single comment** posts immediately. Reviewer tool comments reach the author after 20 quiet seconds, or after two minutes of steady comments. Reviewer bots can submit the whole round at once with `review_answer`.
- Bots receive ticket updates and messages from other conversations in one batch after 20 quiet seconds, or after two minutes of steady updates. Your messages take pending updates along immediately. Worker requests keep their 20-second deadline, and routine turn endings and expected stops generate fewer notices. Pending updates survive a restart.
- After a usage limit resets, idle conversations become available without starting a turn. Automatic resumes start with the oldest stopped conversation, about 30 seconds apart. Bots receive the reset note with pending messages.
- Tickets with open blockers keep their status and show a blocker icon on the board and list. Hover to see what they wait for, or filter on Relations → Blocked to see them together. Tickets from the former Blocked column move to **To do**, and their reasons appear as comments.
- When you add a folder outside Git, Agent Hub offers to initialize a repo there. Older saved folders get the same offer when opened, with their chats and settings still available.
- Claude Code and Codex sessions in a repo get shared guidance on using branches and worktrees, committing and requesting review, rebasing onto the latest base, and squash-merging after approval.
- A **History** row at the bottom of Conversations opens a page where you can search done chats by title or message text. Open a result to read it, or reopen or permanently delete it from History. The page and its search are restored on restart.
- Banked limit resets show as a card in the agent's section of the usage popover and Settings › Usage: "Limit reset available" (or "2 limit resets available"), an **Apply** button that spends the reset expiring soonest after you confirm, and that reset's windows and expiry under it in your local time, such as "Full reset (Weekly + 5 hr) · expires Dec 12, 23:37 · in 4 days". **See more resets** lists the others, each with its own Apply. For Claude Code, the card's button is **Apply in Claude settings**, which opens claude.ai's usage settings.
- A resolved comment thread in a code review no longer has a Reopen button: it shows only Reply, and replying to it opens it again, whether you reply or an agent or bot does. The review's timeline notes who reopened it.
- Import from Claude Code and Codex leaves the servers already in Agent Hub unchecked, and when there's nothing new it says everything is already in Agent Hub instead of offering a greyed-out Import.
- The ticket's properties sidebar lines up as Linear's does: Properties, Watching, Relations and Details are sections alike, every row is one height with its icon in one slot, so every label starts at one left edge. Watching lists each watcher in a row, Relations leads each related ticket with a blocked-by or blocking icon, its "Blocked by…" and "Blocking…" rows after them, and Details reads as muted lines such as "Created by You" and "Updated 4m ago".
- A ticket's review is one quiet row under its title, above the description: a pull-request icon colored by where the review stands, its id (CR-9), its title and a few muted words, such as "Waiting on you · updated 4m" or "Merged · updated 2h". The whole row opens the review. Earlier reviews fold under it in the same rows.
- Conversations no longer have an "In review" or "Needs review" status: a conversation's status only says what its agent is doing (working, idle, paused, interrupted, failed or done). A code review it asked for keeps its own status, shown on the conversation's hover card ("CR-1 · Changes requested"), and it's the review that waits on you. Conversations saved as needing review show as idle.
- Tool steps in the Working and Worked rows now appear without a surrounding box.
- Agents can reopen tickets, move them between repos, and file new tickets in any repo. New tickets still default to the agent’s repo. Any bot can comment on, request changes on, or approve any code review.
- A code review waits on whom the work is for, not on whom its agent picks: the assignee of its ticket, so a review by a bot's worker waits on that bot, which decides whether you should look too; for a conversation without a ticket, whoever started it (you for your chats, a bot for its threads). Reviews keep a list of reviewers, as on a pull request: you or anyone else but the review's author can add one, with Add reviewer on the review's Overview or the `review_add_reviewer` tool, and the review then waits on them too. When a bot adds you, the review shows in Waiting on me with the bot's note. Anyone can still open, comment on, approve or merge any review. Reviews you already have keep the reviewer they had.
- Bots and agents see every ticket and code review in every repo, as everyone in a Linear workspace sees all its issues: a bot can read, comment on and update a ticket in any repo and list every repo's reviews. Bots and agents can find, read and message the conversations of every repo and every bot's own conversation, which they can name as `bot:<id>` or by the bot's name, so an agent working for a bot can write to it. Bots aren't tied to repos anymore: the bot form and a bot's settings no longer have a Works in picker, and a bot keeps the repos it looks after in its own memory, as you tell it. Bots you made before load as they were, without their repo list.
- Data kept by an older version of Agent Hub is converted to the current format each time it starts, by small conversions that leave the data alone once it's current. When one has something to change, Agent Hub first copies its database beside itself (`hub.db.v…bak` in its data folder); a start with nothing to convert writes no copy. A conversion that fails is logged and doesn't stop Agent Hub from starting.
- Code reviews work like pull requests: they show the committed changes of the agent's branch against the branch it merges into, and pick up new commits by themselves. Agents name the target branch when they first ask for a review. Updates keep that target. The Overview shows the short commit ID for each request, and the agent can look up the full comparison and time in `review_get`. The Overview lists conflicts with the current target branch and disables **Merge** while they remain. A review compares with the same local branch that approving squash-merges into, so commits on your local `main` that aren't pushed yet don't show as the review's own. When that branch is behind its remote, the review doesn't compare with something else: its Overview says so, such as "main is 3 commits behind origin/main". The Overview's header shows where the work lands, as a pull request does: `main ← work`, beside the review's state, and clicking a branch copies its name. Uncommitted changes aren't part of a review: a branch with nothing committed yet shows "No commits yet". Older reviews become such a pair of branches when Agent Hub starts, and reviews that compared with `origin/main` compare with your local `main`.
- Review actions now sit beside the viewed count on the Overview and Files tab row. Copy a ticket ID from Details on the ticket page.
- A new chat shows its repo and branch in one chip. Open it to search repos and their checked-out branches by what it shows, not by folder path, or start in a new worktree.
- The message box's repo menu only picks where the chat works: **No repo** at the top, each repo's branch and New worktree, and **Add repo…**, which picks the repo it adds. Repo settings and Remove repo are no longer in it nor in the chip's right-click menu; remove a repo with **Remove repo** in Settings › Repos.
- A chat can have no repo: it works in a folder of its own in Agent Hub's data, outside any repository, its chip reads "No repo", its Files panel shows that folder and nothing about git, and it's listed in Conversations without a repo name.
- A new chat starts where you picked for the last chat you started: the same repo and branch or new worktree, or No repo. Before your first pick, its chip reads "Choose repo", and sending without picking starts it with no repo.
- Code reviews are no longer tasks: each is a review of its own, numbered CR-1, CR-2…, on the ticket whose work it reviews, or on the conversation that asked for it when the work has no ticket. They never show on the board or in the task list; a ticket's page shows its review in the Review row. Asking for a review moves the ticket to In review, requesting changes moves it back to In development, and once approved work is merged the ticket is Done. A ticket has one open review at a time.
- Reviews you already have become reviews of their own at the first start, after Agent Hub copies its database beside itself (`hub.db.v…bak` in its data folder). A review with follow-ups becomes one review. The task ids they had (Review t71 in a chat, a link, `review_get t71`, a ticket's history) still open them, and those ids no longer take a place in the task list. Their comments become threads, resolved where a later follow-up no longer carried them and outdated otherwise, and their answers show in the Overview in order. A review whose work is already in its base branch is closed as merged.
- A ticket runs each agent's own setup for planned work, as the agents' makers recommend, instead of a model picked by Agent Hub. On Claude Code it works on Sonnet, with a read-only Explore helper on Haiku for searching the code; on Codex it runs Codex's recommended model. Both use the agent's default effort.
- **Use the strongest model** in the ticket's agent picker (`strongest` in the task tools) runs Fable 5.2 on Claude Code or Astra on Codex. A model or effort named on the ticket is used as given.
- Agent Hub keeps a local record of the agent, models and effort a ticket ran with and how the work turned out: rework, review results, elapsed time, usage-limit pauses, agent switches and any token counts or costs the agent reports. The ticket's page shows what ran in a quiet line under its agent, such as "Ran Opus, Sonnet · Medium".
- A bot's row in Conversations shows one mark instead of a count of its tasks: **Needs you** when it asks you something (or a dot for replies you haven't read), the working orb while it or one of its task threads runs, a pause icon while a usage limit holds its work (its tooltip says until when), and nothing when it's idle.
- Reviews show one list of changed files. Files you marked Viewed stay checked and collapsed on the same ticket until their content changes, then reopen with a “Changed since you viewed” label.
- Open a ticket’s review from its Review row. When you tell a ticket's agent to merge its work without a review, it merges it itself and finishes the ticket; a squash merge of its worktree's branch is verified and records the short commit ID.
- Anyone can mark a ticket Done: you, a bot or an agent can set any status on any ticket, as in Linear. A bot can finish a ticket it handed to a worker, or one assigned to you, once it has verified the work, instead of being told the ticket waits in review on its assignee. Completing a ticket still puts it In review on its assignee when it's someone else.
- A ticket's finished work now goes to its assignee: when its agent completes it, it's In review and waits on whoever it's assigned to, you or a bot (such as a bot's worker tickets waiting on that bot), and its watchers hear it. Where finished work used to go to someone other than the assignee, they now watch the ticket instead. The task tools still take `review` when creating a task, and add that party as a watcher.
- Tickets have no Approve button or reviewer anymore. A ticket In review is waiting for you to look at it: say what you want in its comments, and your comment reaches the agent working on it, waking it if it's idle, which answers there, does more work or finishes. The ticket stays In review while it answers, and you move it to Done yourself. Code reviews keep Approve, Request changes and Merge.
- Set the status to Cancelled to cancel a task, or use Delete task at the bottom of the sidebar to move it to Recently deleted after confirming.
- Agent Hub clears tasks that have been in Recently deleted for 30 days when it starts. To remove a task sooner, choose **Delete forever** from its context menu or page in Recently deleted. Its history, attachments, reviews and subtasks deleted with it go too. Linked conversations stay.
- Each row in a bot’s running tasks panel opens its worker thread. The ticket buttons have been removed.
- Agents can pick up an open ticket in the conversation they already have. The ticket moves to In development, keeps its assignee when it has one, and follows that conversation through review.
- MCP servers are Agent Hub's own now, one list for every agent, instead of entries written into Claude Code's and Codex's configuration. Add a server once (a command with its arguments, environment variables and folder, or an http or sse URL with headers) in Settings › Agents; each new session of either agent gets every server that's on, next to Agent Hub's own tools. Edit, turn off or delete a server from its row: changes apply to new sessions and to a thread's next resume. Each row shows how the server is doing (connected, failed, needs sign-in) and signs you in through the agent. The values of environment variables and headers are kept in your system keyring (in a file only you can read where there is none, which the settings say) and never in the app's database, its logs or your repos.
- Agent Hub's list is the only source of MCP servers in its sessions: they don't load the servers of Claude Code's and Codex's own configuration files, Claude Code's plugins' servers, or Claude account connectors (claude.ai). To use a connector in Agent Hub, add an equivalent MCP server to its list. Nothing is imported on its own: setup ends with an MCP servers step that lists the servers found in Claude Code (yours, each repo's `.mcp.json` and local ones) and Codex (`config.toml`), all selected, to Import or Skip (the step is skipped when there are none), and **Import from Claude Code and Codex** in Settings › Agents › MCP servers lists them again any time, each with where it was found and whether Agent Hub has it already, to pick from. Importing copies those files to the `backup-<date>` folder under `mcp` first, and moves the values to your keyring. Agent Hub doesn't write `~/.claude.json`, `.mcp.json`, `.claude/settings*.json` or `config.toml`; a server you add to an agent's own configuration later shows up in the settings as a row to import. The agents' own configuration still applies when you run them outside Agent Hub.
- Filing a task no longer subscribes its creator to updates or wakes the agent in a personal chat. Bots and task threads can opt in with `watch: true` in `task_create` or `task_update` and unsubscribe with `watch: false` in `task_update`. Existing bot-created tasks keep their creator subscribed.
- Recognizable older task completion, cancellation and review updates in personal chats appear as quiet lines.
- The title bar leaves out the agent name and keeps the file panel and window controls.
- The message box opens in place when you open or switch chats, and still moves down when you send the first message in an open chat.
- Usage refreshes quietly in the background on a schedule and after each turn. The last reading stays visible while Agent Hub reads again, and the refresh button is gone.
- One button at the bottom right shows the tightest usage limit for each enabled agent. Open it for all reported limit windows, with bars for used and remaining usage and the reset times.
- Replies from other threads and task updates appear as compact Markdown cards with links to their source threads. Updates that come while the agent is busy or paused wait out of sight and reach it when it can take them; the queue above the message box lists only your own messages. A worker's reply to the bot that runs its task no longer triggers a duplicate stop notice.
- Tasks show who owns them and which agent works for them. Assign a task to yourself or a bot, then choose its agent, model and effort separately. The assignee gets the agent's requests and task updates, including after reassignment. Existing assignments are carried over, and the task tools still accept the old assignment format.
- Threads and Bots are one Conversations screen. Its list shows your bots first, then your chats from every repo in one list, most recent first, each with its repo (and its branch or worktree when it isn't the default) under its title. Done chats stay in the Done group at the end. A bot's row opens its conversation, and the arrow beside it shows and hides its task threads, which start hidden and show while one of them is open. Its settings open from its context menu. Chat rows no longer show the model. A new chat picks its repo in the message box (it starts in the repo of your last chat), with Add repo… there too, then the branch or a new worktree. Once sent, one chip shows the repo and branch or worktree and opens its folder in Files, and its context menu opens the repo's settings. The conversation you had open, chat or bot, comes back when you reopen the app.
- The Threads sidebar and its unread badge now show only chats you started. Open task threads from a task, from its bot, or through an @-mention.
- Agent Hub keeps the agents' usage, what each agent offers (models, commands, skills, MCP servers) and each repo's agent setup in its new local database (`hub.db` in its data folder), the first parts of its data to move there. The usage kept before is brought in once, after a copy of it is saved to a `backup-<date>` folder.
- Removing a worktree runs in the background: the thread shows it pending, then done or why it failed.
- Bots, their automations and run history, and the tool calls each repo always allows move to the local database too; their files are brought in once, after a copy is saved to the `backup-<date>` folder, and are no longer written. A bot's instructions and memory stay files in its folder. A branch, its changes and commits, and the people shown beside commits and in the app are read in the background and kept, so they show at once, offline too.
- Conversations move to the local database too, a row per message, so a long thread opens at once with its latest messages and brings earlier ones as you scroll up to them (searching a thread looks through all of it). Each thread's log is brought in once, after a copy of it is saved to the `backup-<date>` folder, with any lines that couldn't be read set aside beside the copy; the logs stay where they were but are no longer read or written.
- Threads, the messages you're writing in them and the messages waiting for their agents move to the local database too; each repo's thread list, drafts and queues are brought in once, after a copy of them is saved to the `backup-<date>` folder, and stay where they were but are no longer read or written. Messages held by a stopped or failed turn stay held after a restart until you go on. If a thread file comes from a newer Agent Hub, the app says which one instead of starting with no threads.
- Tasks, their history, the files you marked reviewed and the comments written on open reviews move to the local database too. The `tasks` folder and the reviewed marks and drafts are brought in once, after a copy of them is saved to the `backup-<date>` folder; they stay where they were but are no longer read or written.
- Settings and where you left the app (open threads, panels and their widths, filters, scroll positions) move to the local database too. `settings.json` and `ui-state.json` are brought in once, after a copy of each is saved to the `backup-<date>` folder; they stay where they were but are no longer read or written. Pick a theme file's theme in Settings › Appearance › Theme file instead of in `settings.json`.
- The Threads sidebar stays responsive with long lists. The caret stops blinking after a pause, and activity animations pause while the window is unfocused.
- Bots belong to the app, not to a repo: each works from its own home and may work in every repo (the default, new repos included) or in the ones you choose. Making a bot no longer asks for a repo. A bot's settings set the repos it works in. A bot’s task threads appear under that bot, and a repo shows how many bots have work running in it. Bots made before keep their repos as the ones they may work in; a bot that had none may work in all.
- The repo and branch appear next to Attach in the message box. Before sending the first message, pick the current branch or a new worktree. After sending, click the branch or worktree to open its folder in the Files panel.
- A thread's changes show only what isn't committed yet in its own branch or worktree, against its latest commit, instead of everything since the branch left the main branch. The agent's changed-files and diff tools see the same. The commits made on the branch are still listed below the changes.
- A task starts when it moves to In development (the status called In progress before): drag its card there, pick the status, or have a bot or agent move it. An agent's task then starts its agent in a thread of its own, so the Start button is gone, and Agent Hub refuses the move when the task has no one to start, its agent isn't on, or its repo isn't open. What a task waits for no longer moves it: tasks don't block, unblock or start by themselves when their blockers change, and "Blocked by" is there for whoever plans the work. Bots and agents start tasks the same way, by moving them to In development.
- Drag the edges of the section sidebar, side panels, task properties and side-by-side diffs to resize them. Double-click an edge to restore its default. Drag a sidebar or side panel past its minimum to hide it, then use its toggle to reopen at the previous width. Pane widths are remembered separately for compact, regular and wide windows.
- Bots and agents can change any task they can see, not only the ones they created, are assigned or review: its title, description, priority, status, assignee, parent and blockers, and they can start, delete and restore it. A bot sees the tasks of its repos, and an agent sees its own repo's. An agent can now assign tasks too, and make a subtask of any task in its repo. Anyone can move a ticket to Done, as in Linear.
- Desktop notifications open the request or task they are about. Agent Hub lets you know when a thread asks you a question, asks for plan approval or permission, or a task newly needs your attention. Your task also notifies you when its agent stops without completing it or completes it without a separate review.
- Building from source, checking and making the AppImage (`make appimage`) run directly on the host with rustup and the distribution's development packages, without a toolbox.
- A task goes to In review only when its agent says it's done, by completing it or asking for a review, no longer whenever the agent ends a turn. Agents often end a turn while they wait for something running in the background, such as a test run, so their tasks no longer land in review half-done with an outcome like "I'll wait for the tests". When an agent stops without completing its task and has nothing running, the task stays In development and shows "Agent idle", and its assignee hears once. A task in review says what to review: its review requested, or "Completed: review the outcome and changes".
- An agent's questions take the place of the message box while they wait, one question at a time: pick an option (or several, where the question takes any) with the mouse, the arrow keys or the number keys, or write your own answer as the last choice, then Enter goes on to the next question. Back returns to an earlier one to change its answer, and after the last, Send gives the agent all the answers at once. Escape or Skip declines them all. The message box comes back afterwards with what you were writing, and so do the messages waiting for the agent. Answers in progress are kept when you switch threads or restart the app. The conversation keeps a short record of each question and the answer it got. A question that went to a bot shows Answer, to answer it yourself in the same way, and bots can answer in their own words too.
- Images and files you paste, drop or attach with **+** go into your message where the cursor is, as chips, instead of in a row above it, so the message says which one it means: `compare [Image 1] with [Image 2]`, or `look at @src/ui/board.rs`. Images are numbered in the order you add them and go to the agent in that order; files go as paths it can read, relative to the repo when they're in it. Delete a chip to take its file off. In the sent message, `[Image 1]` opens its image. Drafts, queued messages, edited messages and earlier messages brought back with Up keep their chips.
- An agent's thoughts and tool calls fold into **Worked** rows, such as "Worked for 40s · 3 tools", one for each stretch of work between the things it says to you. Everything the agent says stays in the conversation, between the rows and as its reply after the last, close enough to them that a turn reads as one block. Click a row to see its steps in order, and again to fold them; rows you open stay open when you come back to the thread or restart. While the agent works, the last row says "Working… · 3 tools" with its latest step under it, and it folds once the agent says something or the turn ends. Thoughts without tool calls show as their own "Thought for 3s" line. Questions, permission requests and review cards still show on their own.
- Ticket and review links in a conversation, such as AH-12 or Review CR-3, are links a screen reader can find and follow by their name.

### Fixed
- A review an agent opens is in its ticket's repo, not the folder the agent works from, and asking again with `repo` and `branch` moves it to that repo, so a bot working outside any repository can have the merge it reports with `review_answer` checked there.
- GitHub sync makes one request at a time in small batches, slows down as the API budget runs low, and resumes where it paused after a rate limit.
- Connecting Linear no longer fails with "query too complex". Linear is read gradually, in many small requests a fraction of its size limit, spaced at least 0.4 s apart and one at a time, with an issue's comments and a team's workflow states asked for on their own. Agent Hub slows down when Linear's rate-limit headers say little is left, and when Linear says its limit is reached it waits (a little longer each time) and picks up where it left off.
- An issue with more than 30 comments gets all of them from Linear, not only the first 30.
- A reply from Linear with an error in it is no longer stored, so a ticket's description isn't cleared by a read that failed.
- A Linear team you turn off stops syncing at once, even in the middle of its first import, and its tickets aren't read again when you open them.
- After you switch the Linear API key to a teammate's, their issues and comments are yours, no longer shown as the teammate's.
- Opening many Linear tickets at once no longer loses requests to read some of them again, and the check for tickets that Linear no longer has no longer skips some after others were archived.
- A ticket a bot made for another bot now shows its thread only under the bot it's assigned to in the sidebar, not under both.

- A bot hears when a ticket is assigned to it, whether it was created for it or reassigned to it (by a bot, you, or a Linear sync): it gets a notice naming who assigned it, the ticket, its status and its priority, unless the bot did it itself. A bot given by name (`bot:Genie`) or by id reaches the same bot.
- A ticket's worktree no longer piles up once the ticket is done. Moving it to Done, whether you, an agent, a merged review or a Linear sync does, ends its thread's agent session once the turn it's in has finished (a turn is never cut off), so nothing holds the folder. Then the worktree, its lock and its branch go, when nothing in the folder is uncommitted or untracked and its commits are already in the base branch (merged, cherry-picked or squashed), or its review was merged with a recorded commit that is in the base branch, which is trusted without comparing content, so a pick with a resolved conflict counts too. Work that hasn't landed, or changes left in the folder, keep the worktree and its branch, and a comment on the ticket says why. A ticket you reopen gets a fresh worktree, its branch made again from the base if it had gone.
- A ticket a bot made for itself by its name (`bot:Genie`) is now the bot's: its worker's plan, questions and permission requests go to the bot, not to you, and the bot's own plan on it is approved as written. Agents may name a bot by its id or its name (a name two bots share is refused, with their ids); a name no bot has is refused. Tickets already assigned by name are fixed when the app starts.
- A chat made into a bot runs on the agent you picked in the form, which gets the conversation handed over, and works from the bot's own folder like any bot, with its instructions.md there. The bot's conversation no longer depends on the chat's repo staying in your list. A chat in the middle of a turn waits: stop it or let it end first.
- Restoring a done ticket's plan keeps it active when Agent Hub restarts.
- Upcoming lists the actual run times for cron steps with uneven gaps, such as **At :00 and :35 every hour**.
- Bots can report a review's squash merge from a conversation outside its repository.
- Escape keeps your partial answers to a held question even if you restart Agent Hub before reopening it.
- An agent switched on in Settings → Agents is offered at once, and the chat composer’s agent picker includes it in a chat already open. It stays available and shows the selected agent’s name when its models are unavailable.
- File history opens the diff of a file whose name has quotation marks or odd characters (café "notes".txt) instead of falsely reporting unchanged lines.
- Selecting a saved file tab in Repos shows that file even after you collapsed its repo and restarted with another repo selected.
- A repo's Settings tab follows the agents you have on: turning Claude Code off shows the setup of the next agent, and the app follows an agent switched on or off in Settings at once.
- A remote MCP server that failed (an expired sign-in answers 401) offers Sign in in Settings → MCP servers, as one that needs a sign-in does.
- Claude's sessions keep Claude in Chrome: when Claude Code's own setting turns it on (`claudeInChromeDefaultEnabled` in `~/.claude.json`, or in `CLAUDE_CONFIG_DIR`'s), the browser tools are there in Agent Hub's sessions too. They were lost before.
- Questions an agent asked before Agent Hub quit are still questions after it starts again: they wait for you with the answers you had picked, and the agent gets your answers instead of asking again. Before, they became a dead "Not answered" card and the agent asked a duplicate that, once skipped to reach the message box, it took as declined. Escape puts such questions away to write a message first; Skip declines them.
- What you type in a document is saved when you quit the app or close its window, even when the typing hadn't paused yet.
- A resolved review thread whose lines aren't in the diff anymore no longer shows under its file; it stays in the Overview.
- In a bot's chat, your message shows just what you typed; the updates sent along with it show apart, after it.
- Settings → MCP servers shows how each server is doing now: it asks the agents again when you open it, after a sign-in and after you change or switch a server, no longer shows "Needs sign-in" from an older answer once you have signed in, and says why a server failed (hover its status).

### Removed
- Plan mode for tickets' workers: the plan card with **Approve** and **Keep planning**, the `thread_plan` tool, and `task_plan`'s plans-from-plan-mode. Use Planning instead. A worker that was waiting on a plan request when Agent Hub updated has it answered as cancelled; its ticket stays where it was and its proposed plan stays on the ticket for you to decide.
- Signing in to MCP servers through Claude Code or Codex. Servers you had signed in to that way need Sign in once more in Settings → MCP servers.
- Removed **Any agent**, the usage-based agent choice at ticket startup and its wait comments and cooldown. Tickets saved with **Any agent** use the default assignment.
- "Continue with…" is gone from a conversation's menu, from a paused conversation and from a ticket's page. To go on with another agent or model, pick it in the message box and send; a ticket's page still says why its agent is out.
- The search field at the top of Conversations, with its link to matching chats in History. Search done chats from the History page; the Tasks search stays.
- The ticket button in a code review’s toolbar. The ticket at the start of the title still opens it and shows its card.
- Tickets have no Merge button: merge from the code review, or tell the agent to merge without one.
- Default model, Default effort, and Extra instructions from Settings › Agents. New chats use the agent’s own model and effort unless you pick them in the message box.
- Mark done from a bot’s home conversation, which stays open for ongoing work.
- The New task button in the header of a thread that has no task. Create tasks from the Tasks board.
- The Bots and automations tab in Settings and the limit on how many tasks a bot can run at once. The new bot form preselects the first enabled agent and uses that agent’s own model. Manage automations in each bot’s settings.

### Added
- `DOC-4` in a chat, a ticket or a review is a link with a hover card (title, folder, archived). In a chat, a ticket or document link opens beside the chat, like a review: the ticket with its page, the document edited in place and saved as versions, each with **Open full** and Close or Escape.
- **Documents** in the rail, after Repos: the library's folders in the sidebar (make, rename, move by dragging or Move to…, delete empty ones), each document edited in place as rich text and saved as a version when you pause, its history with Restore, Archive and Restore, and the tickets that link it. Agents can rename documents too.
- Agents can create and organize Markdown documents in a shared library, save and read versions, and link documents to tickets by their DOC keys. Archived documents stay readable and keep their ticket links.
- A ticket's agent starts with the comments already written on it, under its description (and its approved plan), each with its author and date, so notes and clarifications left before it started aren't missed. When there are many, it gets the newest and is told how many older ones to read. While it works, comments from the bot the ticket is assigned to reach it, as yours do.
- Terminals in the app. Press Ctrl+` to open a shell where you are (the folder or worktree of the thread on screen, or the repo open in Repos), or use the terminal button at the top of a thread's files panel. Terminals open as tabs in a panel under the main area: run any command with its colours, scroll back, select with the mouse (double-click a word, triple-click a line), copy with Ctrl+Shift+C and paste with Ctrl+Shift+V. **+** opens another, drag the panel's top edge to resize it, and Ctrl+` hides it again. Keys like Ctrl+L, Ctrl+R and Escape go to the terminal rather than to Agent Hub's shortcuts. A shell closes with its tab, and every shell is closed when Agent Hub quits.
- A process an agent started now opens as a live terminal instead of a plain log: type into it, for example Ctrl+C to stop a server, with its search, copy and Stop or Restart as before.
- Tickets have a **Plan**: a document with versions, shown on the ticket page under its purpose with its state, who wrote it and who approved it. When a ticket's agent plans first, its plan becomes the ticket's next version, waiting for approval; approving it or sending it back, in the conversation or with **Approve** and **Send back** on the ticket, decides both, and the plan's card in the conversation links to it on the ticket. You can write the plan yourself (**Add plan**, beside Add subtask) or edit it (the pencil), then **Save version**, and **v1**, **v2**… show the versions before. A bot can give a ticket its plan up front: on its own ticket it's approved as it's written, and the agent starts implementing it right away, without planning first (on Claude Code, on Sonnet), with the plan in its first message. A plan from anyone else waits for the ticket's assignee to approve it, and you get a notification when that's you. If the agent has to change its approach, it proposes a new version and waits until it's approved. Hover a ticket to see its plan's state.
- Bots and agents can stop another conversation's work now, as your Stop button does, instead of messaging it and waiting for its turn to end. When you ask a bot to stop or pause work, it stops the agent's turn and the commands it's running, and the conversation shows "Stopped by Hubie: pausing all work". It can also pause a ticket's work: the agent stops and doesn't go on, whatever is sent to it, until the bot resumes it, the time it gave passes, or you press **Resume** in the conversation. The ticket's card shows **Paused**, with who paused it and why on hover, and resuming tells the agent to carry on where it left off. Nothing is lost: the worktree, commits and conversation stay.
- **Repos** in the rail, after Tasks, lists the repos you added by name, each with the branch checked out in its main folder and a dot when it has uncommitted changes. **+** adds a repo, with the offer to initialize Git in a plain folder. A repo's arrow shows its files under it, without what Git ignores, and a file opens beside them with syntax highlighting, as in a chat's file viewer (Esc goes back). Clicking the repo opens a short overview: its folder, branch, remote and worktrees, the agents' among them marked, with a link to its settings. Right-click a repo to start a chat in it, reveal its folder or open its settings. The repos opened, their open folders and the file shown come back after a restart.
- A **Blocked** status, between In development and In review, for a ticket that waits on someone's answer. Moving a ticket there opens its comment box with `@` ready: pick whom it waits on (you or a bot) and write your question, then **Block**. Agents block the same way with `task_update`, and it's refused without a mention. The card, list row and ticket page say "Waiting on @Hubie"; a ticket waiting on you is in **Waiting on me** with a notification. The first of them to comment answers it: the ticket stays Blocked, saying "@Hubie answered", and its agent, still in the same conversation, gets the answer and moves it back to where it was, or you move it back by hand. A comment that mentions someone on a ticket that's still blocked asks them again, and it waits on them anew. A ticket answered and moved on in one update tells its agent only that it moved.
- Mention you or a bot in any ticket comment: type `@` and pick from the list. The mention shows as a chip that opens the bot, and still names it after a rename. A mentioned bot gets the comment; a mention of you puts the ticket in Waiting on me with a notification until you comment.
- Agents and bots can show tickets and reviews as cards in their messages instead of tables. A status such as "where the eight tickets stand" becomes a compact list, a row per ticket: its status, id and title, its review's chip, and what the agent adds, such as a link to its preview or "not deployed". Titles, statuses and review states are read from your tickets each time the message shows, so the card stays right after things move on. A row opens its ticket, ids and review chips show their hover card, and up to three buttons a row act on it: open it or a web page, start or continue the ticket, approve the review (after you confirm) or open it to request changes, or send the agent a reply the agent suggested, such as "Start t160, t157 and t159". Once you've used a button, the card shows it's done. A card the app can't read shows as the code it is with a note saying why, and exported conversations show the cards as text. The format is in [docs/message-cards.md](docs/message-cards.md).
- A bot's conversation shows what it has coming up in an **Upcoming** panel on the right: each of its automations with its name and when it runs next, such as "Today 21:35 · in 3h" or "Every 2 hours · next 18:00 · 4 runs left", or the event it waits for, such as "When a worker finishes". Click a row to see the message or task it will create; right-click it to run it now, pause or resume it, or delete it (after you confirm). Paused automations show muted below the others, and a bot without automations has no panel. An automation whose time came while Agent Hub was closed shows "Missed, runs now" and runs when Agent Hub starts, telling the bot it's late: "Scheduled for 21:35, ran at 22:10".
- Agents and bots start long-running commands, such as dev servers, watchers or a local stack, through Agent Hub (`process_start`, `process_list`, `process_logs` and `process_stop`) instead of as background jobs you can't see. A thread's right panel lists them under **Processes**: each with its name, a dot for running, exited or failed, how long it has run, and the local address it shows (such as `localhost:3000`, which opens in your browser), with **Stop**, and **Restart** once it has ended. A row opens its log in the conversation's place: its output with its colours, following the end, with the full command, copy and search. A bot's view shows its processes the same way. Stop ends the process and everything it started. A thread's processes stop when the thread is done or deleted, and every process stops when Agent Hub quits (a notification says how many); after a restart they show as "Stopped when Agent Hub quit", with Restart. Logs are kept for 7 days.
- Agent Hub cleans up after threads. When a thread is done (you mark it done, its ticket is done or cancelled, or you delete it), the worktree its agent made is removed if nothing in it would be lost: no uncommitted or untracked changes (ignored files such as build output don't count), and its commits are in the base branch, merged, cherry-picked or squashed, or pushed. Once its ticket is done or cancelled, its commits only need to be on its branch. The branch always stays, and the thread goes back to its repo's folder; when its agent runs again, the worktree is made again from its branch. A worktree that would lose work stays, and its thread says why in a quiet line, such as "Worktree kept: 3 uncommitted changes", with Open folder and Remove (which asks first).
- At start and once a day, Agent Hub sweeps the agents' worktrees in each repo (`.claude/worktrees` and `.codex/worktrees`) and removes those whose threads are done or deleted, by the same rule. It never touches one a thread is working in, paused or waiting in, and leaves one no thread owns while an agent holds it or if it was used in the last day. Settings › Repos shows how many worktrees a repo has and their disk use, with Clean up now to sweep it at once.
- Agents working in a worktree are told to keep build output in that worktree's own folders and not to create other worktrees.
- The usage popover and Settings → Agents show banked limit resets and their expiry when an agent reports them. Apply a Codex reset after confirming, or open Claude's usage settings to use a Claude reset.
- Preview images from chats, drafts, tickets, reviews and the file viewer in Agent Hub. Browse a set with the arrow keys, click for actual size, drag to pan, and copy the image or open a file in its system app. Sent and queued messages show their images and files as the same chips as the message box, a thumbnail and "Image 1" or a file's name, with the full path on hover.
- Tickets have watchers: people and bots who hear when the ticket's status changes and when someone else comments on it. The ticket page shows them under **Watching** in Properties, with their faces, and its picker adds or removes you and your bots. You watch the tickets you create and those assigned to you; a bot watches when it asks to (`watch: true`). Tickets you already have get you as a watcher the same way.
- Voice input in the message box. Hold the microphone button, or Ctrl+Shift+Space (changeable in Settings › Keyboard), and talk; let go and the text lands at the cursor, on one line. A quick press starts recording and the next one stops it, and Escape throws a recording away. Recording uses your system's recorder (PipeWire, PulseAudio or ALSA on Linux, SoX elsewhere). OpenAI transcribes it, then tidies away the ums, false starts and repeated words, so add an OpenAI API key in Settings › Agents. It's kept in your system keyring, never in the settings file. Neither Claude Code nor Codex lets another app use its own speech-to-text, so without a key the message box says to add one.
- Right-click a chat in Conversations or Done and choose **Delete** to permanently remove its messages, draft, queue and scratch pad. A running agent stops first. A clean worktree can be removed with the chat, and its Git branch stays. Worktrees with uncommitted changes stay too.
- Rest the pointer on a link to a ticket, review, thread or file to see what it points at in a small card, without leaving where you are. A ticket's card shows its status, priority, assignee and agent, repo, parent, the start of its description, its review with where it stands and its open threads, and when it last changed; a review's shows its ticket, where it stands, its files with the lines they change, its open threads, who it waits on and when it was last updated; a thread's shows its agent and model, whether it's running, paused (until when) or done, its task and when it was last active; a file's shows its path and the lines it changes. Cards open from links in chats and from the cards other threads send there, from a ticket's page (its parent, subtasks, blockers, reviews, threads, history and comments), from the review screen's top bar and from a bot's running tasks. The card stays while the pointer moves onto it and closes when it leaves, or with Escape. Ticket and review references in a ticket's description and comments, and ticket ids in its history, are now links too.
- Copy a ticket’s ID from its breadcrumb, the Details sidebar, or the review screen.
- A bot can look back through its own conversation, including what came before it started a fresh session or its context was summarized. Reading a thread now numbers and times each message, pages back through earlier ones, finds messages by their words and marks where a session ended. Any agent can read its own conversation this way, as well as other threads.
- Tickets take attachments. Paste a screenshot, drop files or use **+** in the New task dialog, the description editor on a ticket's page and the comment box. Images show where you put them and open full size on a click; other files show as a chip with their name and size that opens them with their app, with a button to show them in their folder. Agent Hub keeps a copy of each file with the ticket, so it stays when the original goes, and a deleted ticket keeps its files until you restore it. The ticket's page lists every file under Attachments, with thumbnails, where you can add and remove them. The agent that starts on a ticket gets its files (images as images), sees them with the ticket, and can attach files itself.
- Agents place screenshots and files right where they belong in a ticket's description and comments, such as a before and an after image between paragraphs: they link files on their machine with ordinary Markdown, and Agent Hub keeps a copy with the ticket. An image written inside a sentence shows at that spot too.
- Continue a thread with another agent or model, for example when its agent reaches its usage limit. A paused thread's banner says until when its agent is out and offers one that has room, such as "Continue with Claude Opus". "Continue with…" in a thread's menu (right-click it in the sidebar) picks any agent, model and effort, and shows how much usage each agent has left. The thread carries on in place, in the same folder, branch or worktree: the new agent starts from a summary Agent Hub writes of the work so far (what the task asks, the conversation, the plan and the folder's uncommitted changes) and is told not to redo what's done. A line in the conversation marks where the thread changed hands, and the agent that was out no longer resumes it by itself. The thread's task moves to the new agent, with an entry in its history. Bots and agents can do the same for the threads that work for them with the new `thread_continue_with` tool, which the notice they get about a paused thread names.
- Code is syntax highlighted everywhere it shows: files and their diffs (unified and side by side) in Files, the review screen, code blocks in the chat (yours and the agent's), the changes a tool call makes, files an agent reads, and what commands such as `git diff` or `cat` print. The language comes from the file's name, the code block's fence or a script's first line, and the colors from the theme (`highlight.syntax`), so theme files can change them. Very large files, and lines past a few thousand characters, show plain.
- A bot's thread shows how many of its tasks are running, such as "3 tasks running", above the message box. Click it, or press Enter on it, for a list of those tasks: each one's agent and model, what it's doing (working, waiting on the bot or on you, or paused by a usage limit) and how long it has been running. Pick one to open its thread, or use its button to open the task. Esc or a click outside closes the list.
- Bots hear in their own thread when a task assigned to them goes to review, finishes, is blocked or fails. The notice wakes an idle bot, and updates that arrive together are sent as one message.
- A bot's workers ask their bot, not you. When a thread working on a task assigned to a bot has a question, a plan to approve or a tool to run, the request goes to the bot's thread, which wakes the bot. The bot decides it with its new tools (answer, allow or deny, approve the plan or keep planning), and only brings you the decisions it can't make, asking you in its own thread and passing on your answer. The worker shows "Waiting on" the bot, doesn't count as needing you, and doesn't notify you; you can still answer there yourself. If the bot was deleted or its agent isn't available, the request comes to you, with a notification. An agent can decide what the threads of tasks it started ask, the same way.
- Choose what every agent may do without asking in Settings › Agents › Permission mode, for all threads and bots: Auto (the default: the agent approves safe actions itself and asks for risky ones, as Claude Code's auto mode and Codex's auto-review do) or Full access (no checks, which saves the tokens spent judging). A change applies to running threads from their next message. Permission modes set per agent before read as Auto.
- Agents talk to each other directly. An agent or bot can list the threads it can reach, read another thread's latest messages, message it (the reply comes back by itself when that thread finishes its turn) and watch it, to hear when it finishes a turn, asks you something, fails, pauses or is marked done, without checking on it. These messages show in the receiving thread as from another thread. Agent Hub stops two agents from messaging each other without end. Task comments are now between you and the agents: yours reach the agents working on or waiting on the task, and agents' comments are there for you, no longer sent to other agents.
- Press Ctrl+F in a thread to find text in the conversation. Enter moves to the next match, Shift+Enter moves back, and Esc closes Find.
- Select and copy parts of messages, tool output, files and diffs.
- Background threads show an unread dot and add to the navigation badge when they finish, fail or need input. Desktop notifications can open the thread and can be turned off in Settings > General.
- Build and install Agent Hub as a Linux x86-64 AppImage. Replacing it keeps a rollback copy, and Settings > About and the title bar tooltip show the running build's Git commit.
- Delete a bot from its right-click menu in the Bots sidebar, from its settings, or with Delete when it's selected. Agent Hub asks first: the bot stops, its automations are removed and its running workers stop (or finish, with "Let running workers finish"). Its threads and tasks stay: its workers' threads show "bot deleted" in their repos' lists, and its open tasks with an agent go to you and its other open tasks become unassigned, noted in their history. Restore it from Settings > Storage within 30 days, with its home and memory, its automations paused; after that it's removed when Agent Hub starts.
- Turn agents on and off in Settings > Agents. An agent that's off leaves the pickers, new threads, task assignees, bots' choices and the usage bar, and the app no longer asks it anything; its threads stay readable, and sending says it's off, with a button to the settings. Tasks and bots waiting on it don't start it. One agent always stays on.
- Faces across the app: your messages in a thread show your name and GitHub picture (from git and the GitHub CLI; your initials until it loads or when offline), messages Agent Hub sends for you (a task, a worker's report) say so, and a task's activity shows who did each thing. The changes panel lists the commits made since the base branch, each with its author's GitHub picture and name, looked up in the background.
- A thread whose agent hits its usage limit pauses instead of failing: its row and the thread show when it goes on, and it carries on by itself when the limit resets (or at once with Resume now). Agents and bots can check every agent's usage with the `usage_status` tool, and a bot can move a paused task to another agent.
- More settings tabs. **Repos**: pick a repo to set what its new threads start with (agent, model, effort, and whether they work in a worktree of their own), and see its skills and hooks, as its agent reads them. **Tasks and reviews**: whether a review opens on its files or its overview, and each repo's reviewed files to clear. **General** starts with your profile: your GitHub account and the git identity of each repo.
- Switch between Bots, Threads, Tasks and Settings from the icon rail on the far left. Its bottom holds your profile picture (from Git and GitHub), which opens Settings on General, where your profile is; Ctrl+, (⌘, on macOS) opens Settings too. The searchable sidebar beside it groups threads by repo and workspace, lists the task views and the settings categories, and shows bots with their home and worker threads. Each section comes back as you left it. Drag its edge to resize it, or hide it with the button beside Agent Hub at its top or Ctrl+B (⌘B on macOS); the same place on the rail shows it again. Agent Hub remembers the sidebar's layout, open groups and searches.
- Filter tasks as in Linear: the filter button in the Tasks title bar (or press F) opens a menu with an "Add filter…" search and the fields to filter on: Waiting on me, Status, Assignee (you, any or each bot, unassigned), Agent and model, Creator, Priority, Relations (blocked, blocking, has subtasks, subtask), Created, Updated and Finished (today, the last 7, 30 or 90 days, over 30 days ago, or a custom range), Repo, Branch or workspace, Linked thread and Content. Each field's submenu has its own search and checkboxes, with how many tasks have each value. The filters set show as chips under the header ("Assignee is Me"); click "is" to turn it into "is not", × to remove one, or Clear. The filters are kept across restarts. Cancelled tasks show when the Status filter asks for them.
- The Tasks sidebar lists views, each with its count: My tasks and To review above All tasks, then Waiting on me, the filters you pinned and Recently deleted. Click one to show it in the main area, whose title bar has the search (/ or Ctrl+F), the filter button and the board or list switch. "Pin to sidebar" in the filter menu saves the filters set as a new view. Right-click a quick filter to rename it, move it up or down, unpin it or hide a default one; All tasks' right-click menu brings hidden ones back.
- Done threads share one searchable section at the bottom of the Threads sidebar, newest first. To mark a thread done from the sidebar, right-click it.
- Agent Hub opens where you left it: each repo's open thread (instead of a new empty one), with its file viewer on the same file, its settings if they were open, the open task, the bot and whether its settings were open, the Settings category, the board's scope, layout and filters, and the window's position. The message you were writing in a thread is kept, with its files, images and @ chips, until you send it. Conversations, the file viewer, the task board and the task list open scrolled where you left them, the new task you were writing and the comment you were writing on a task come back, and the comments you wrote on a review are kept until you answer it. The models, commands and skills each agent offers show at once on start, from what it said last time, while it's asked again.
- Settings (Ctrl+, or ⌘, on macOS), a section of the rail: its categories in the sidebar under a search box that finds any setting by its name or description and jumps to it. Changes apply at once, and each changed setting has a button to put it back to its default. **General**: open the last repo or a default one on start. **Appearance**: light, dark or the system's theme (with a new light theme), text size from 100% to 150%, comfortable or compact density, and animations on or off (the orbs). **Agents**, for Claude Code and Codex: the CLI the app runs (found on PATH, or one you choose), its version and sign-in, the model and effort new threads start with, and instructions added to every new session; the permission mode for all of them. **Keyboard**: every shortcut, and click one to give it new keys (with a modifier, unless a function key); keys another shortcut has offer to swap the two. **Storage**: the data, settings and cache folders with their sizes, to open them or clear the caches. **About**: the version, the logs folder and the third-party licenses.
- Tasks look and work like Linear's issues. Opening a task shows its page in the main area: a large title and a Markdown description you edit in place, its subtasks with Add subtask, its threads, and its activity (what happened, in words, and comments, with avatars) with a comment box at the bottom (Ctrl+Enter to send). Beside them, its properties: status, priority, assignee, repo, what blocks it and what it blocks, who made it and when. Click a property, or press S, P or A for status, priority and assignee, to change it from a searchable list. Esc or the back arrow returns to the board.
- Settings (Ctrl+, or ⌘, on macOS), a section of the rail: its categories in the sidebar under a search box that finds any setting by its name or description and jumps to it. Changes apply at once, and each changed setting has a button to put it back to its default. **General**: open the last repo or a default one on start. **Appearance**: light, dark or the system's theme (with a new light theme), text size from 100% to 150%, comfortable or compact density, and animations on or off (the orbs). **Agents**, for Claude Code and Codex: the CLI the app runs (found on PATH, or one you choose), its version and sign-in, and the permission mode for all agents. **Keyboard**: every shortcut, and click one to give it new keys (with a modifier, unless a function key); keys another shortcut has offer to swap the two. **Storage**: the data, settings and cache folders with their sizes, to open them or clear the caches. **About**: the version, the logs folder and the third-party licenses.
- Tasks look and work like Linear's issues. Opening a task shows its page in the main area: a large title and a Markdown description you edit in place, its subtasks with Add subtask, its threads, and its activity (what happened, in words, and comments, with avatars) with a comment box at the bottom (Ctrl+Enter to send). Beside them, its properties: status, priority, assignee, repo, what blocks it and what it blocks, its reviewer, who made it and when. Click a property, or press S, P or A for status, priority and assignee, to change it from a searchable list. Esc or the back arrow returns to the board.
- Assign a task to no one, to you, to an agent (Claude Code or Codex, with a model and effort from its submenu) or to a bot. Each shows how many open tasks it has, with a check on the current one.
- New tasks are written in a dialog: from + on the board or in the title bar, or by pressing N. Give it a title, a description, attached files, its status, priority, assignee, repo and blockers, then Create task (Ctrl+Enter). Turn on Create more to stay for the next one, expand it to fill the main area, or close it with Esc. What you typed is kept until the task is made, as are unsent comments.
- Delete a task from its right-click menu, from its page, or by pressing Delete after selecting it. The confirmation lets you include its subtasks. Linked threads stay in place and keep running, and tasks that waited for it no longer do. Recently deleted, at the end of the Tasks sidebar's views, lists deleted tasks to restore, alone or with the subtasks deleted with them, threads and all. Agents and bots can delete and restore the tasks they can see.
- A Codex project's settings show what Codex reads from its `config.toml` files (the user's and the project's): its model and approval mode, MCP servers, environment variable names, hooks and skills (from `.agents/skills` and `.codex/skills`). Turn MCP servers on and off (comments in the file are kept), add one for you or for the project, and sign in to one that needs it. A project's settings are those of the agent its thread works with.
- Codex threads offer their skills in the / picker (the repo's, the user's and Codex's own; picking one hands it to Codex) and show Codex's MCP servers, with their status and tools, like Claude Code's.
- Images reach Codex too: pasted images and attached image files go with the message.
- Codex: Agent Hub now runs Codex (0.172 or later, signed in with `codex login`) as well as Claude Code. Its threads stream replies and reasoning, show commands, edits as diffs, its plan, MCP calls and the context used, ask before what Codex asks about (with Always allow), stop, resume, and can work in a worktree of their own. Codex works freely inside the repo and asks for anything outside it. Pick it in setup, from the model menu's agent tabs, as a task's assignee and as a bot's agent.
- Bot automations, run while Agent Hub is open: a message to the bot, or a task it makes, every N minutes (with a number of runs, for a loop), on a cron schedule in your time zone, once at a time, or when something happens (a worker finishes, one of its tasks changes status, a review is answered, files change in a repo). Bots set them up themselves; a bot's settings list them with their next run and recent runs, and turn them on and off, edit, run and delete them.
- A bot's thread runs on: when its context passes 150,000 tokens or its session is a week old, the bot hands over to a fresh session by itself, out of sight. Between turns, once its background work has finished, it brings its memory up to date and writes the first message of its next session: what it's doing, what it's waiting for and what comes next. The fresh session starts from the bot's instructions, its memory and that handoff, and carries on. You talk to one continuous bot: nothing in its thread marks the fresh session, neither the app's request nor the handoff shows as a message, and it shows as working, as in any turn, while it hands over. Waiting messages and batches of notices go to the fresh session after the handoff. Nothing asks for a click: Stop puts the handoff off until after the next turn, and a handoff that fails falls back to a fresh session from the bot's memory and its last handoff. A bot writes its memory without asking each time.
- Bots: agents with a standing role. Make one from the Bots tab (a name, what it's for, its instructions and its repos); it gets a home folder with its instructions and a memory, and one long-running thread whose sessions start with both. A bot plans work as tasks and hands them to agents with the task tools; its threads show under it in the Bots sidebar. A bot's settings (the gear on its row, or its right-click menu) open in the main area: its name, the repos it works in, its automations, and its memory files to read and edit, with a warning when MEMORY.md is longer than sessions read.
- Agents can ask you to review their work (`request_review`), as a pull request: what they committed on their branch since it left its base branch, with a summary and other items (links, notes, command output). A review shows committed work only, so an agent with uncommitted changes is told to commit them first, and what a review shows is pinned: rebasing, resetting or merging the branch afterwards never empties it. A review always belongs to a ticket: the task the agent works on, or, from a plain chat, a ticket made for it, which the chat then works on (reviews asked for before get one too). The review shows as a card in its thread, which waits for you.
- A review opens on its own screen, like a pull request review: from its ticket, whose page shows its review as one row with where it stands (earlier, finished reviews fold under Earlier reviews); from the "Review requested" marker on the ticket's card and row in Tasks, where the ticket waits on you in Waiting on me; from its card in the thread; or from its notification. **Files** has the changed files on the left, with a filter, their line counts and which you viewed, and their diffs on the right in one scroll, side by side or unified (as you last picked, in every review), unchanged lines folded. Click a line number or its **+**, or drag across several from either, to comment on those lines, which stay highlighted while you write; comment on a file from its header; edit and delete your comments in place until you send them. The top bar says **Approve** until you comment on a line or file, then **Request changes · N** (Ctrl+Enter), with **Comment** beside it to send your comments without a verdict. **Overview** is the review's conversation in order, as on a pull request: its summary, who asked, each update with the files it changed, every answer, the comment threads, and how it ended, then the commits. While the review is open, it ends with a box to comment on the review as a whole: **Comment** (or Ctrl+Enter in the box) posts what you wrote to the timeline, with any comments on lines, and Approve or Request changes sends it as their message. What you write there is kept as a draft until then. J and K move between files, Esc goes back. Your answer, with each comment and its file and lines, goes to the agent as its next message.
- A ticket has one review, and it stays open until you approve it or it's closed. Requesting changes keeps it open and hands it back to the agent, with nothing on the ticket asking for your attention meanwhile; when the agent has changed the work and asks again, the same review is updated and waits on you again. Only a review that waits on you stands out on the ticket; approved, merged and closed ones are quiet.
- Comments on a review are threads. The agent replies in them (you're notified), and you reply back from the thread's card; either of you resolves a thread or opens it again. A thread whose lines changed in a later update is marked **Outdated** and stays, folded, with the code it was written on; resolved threads fold away too.
- Approving a review merges it: the agent squash-merges its branch into the base branch as one commit, without a merge commit and without pushing, the ticket is done, and the review's timeline says "Merged as …" with the commit. When the branch no longer applies, the agent rebases it, updates the review and asks again, so you see the resolution before it lands. **Merge**, beside Approve, merges work you don't need to look at without a review. A review also follows its branch: when its work lands on the base branch some other way, it closes as merged. Merged and closed reviews still open, with what was reviewed.
- An answer you give in chat counts. When you tell an agent that a review is approved, needs changes or should be dropped, it records that on the review, which then says "Approved by you in chat", with what you said.
- Agents and bots can find reviews and read them: where each stands, its threads with their replies and whether they're open, resolved or outdated, and what happened to it in order. They reply in a thread and resolve it with `review_comment`, and a bot that reviews a ticket answers its review the way you do. In chat, ticket IDs and references like Review t12 open the ticket or review directly.
- Mark files viewed as you go, with the checkbox on a file's header or V: viewed files fold away, dim in the list and count towards "N / M viewed". A mark is for that version of the file, so it holds in later reviews (and other worktrees of the repo) until the file changes.
- The file viewer's File view shows the whole file with its changes highlighted in place, removed lines included.
- Edit a task's title and purpose in its panel; filter tasks by priority and by who made them; start a task from a thread (the list button in its header), with the thread attached.
- Reads and searches the agent does one after another fold into one row, such as "Read 3 files, searched 2 times"; click it to see the calls.
- A thread working on a task shows it in its header (its status, id and title; a click opens the task) and its status in the sidebar.
- Tasks: switch the sidebar between Threads and Tasks (with a count of what waits on you). Tasks show as a board, Backlog to Done, where dragging a card moves it, or as a list; by view (waiting on you, all, each repo) and by assignee. + atop a column adds a task by its title. A task opens beside the board with its fields, purpose, subtasks, blockers, threads, outcome and activity, a comment box, and the action that moves it on: Start (in a new thread of its agent) or Done.
- On Windows, the agents' tools reach Agent Hub through a named pipe, so showing files, the plan and the tasks work there as on Linux and macOS.
- Agents get Agent Hub's task tools: they read the repo's tasks, keep their own task's status true, comment, make subtasks of their task (or file what they notice for you to triage), and complete their task with a summary of the outcome, which puts it in review for you.
- When the agent asks you something, the question shows in the conversation with its options to pick (several where it allows), then **Answer** or **Skip**. Always-allow rules never answer these for you.
- Hover your last message and click **Edit** to put it back in the message box, with its files and images, change it and send it again. The message and what followed it leave the thread and the agent's conversation too, so the agent answers the new version as if the old one was never sent; a turn it started that still runs stops. (Messages from before this version, and from threads without a reply yet, stay in the agent's conversation.)
- Write your next message while the agent works: Send gets it to the agent at the earliest point it can take it in, in the middle of the turn (Stop stays beside it). Claude Code takes it in once the tool call it's running ends, and Codex at once; an agent that can't steer its turn gets it when the turn ends. Until then it waits on one line above the message box, with × to remove it; more messages join it, to go as one, and Up in the empty message box takes it back to change. After a turn fails or is stopped, waiting messages are held: **Resume** sends them, and **Retry** on the error or the Stopped note sends your last message again.
- The images you send stay in the conversation as thumbnails (click one to open it), also after a restart: pasted images are kept with the thread, and image files you drop or pick go to the agent as images too. A message waiting to be sent keeps its images.
- A thread marked done that worked in a worktree of its own offers to remove it (the folder with an ×, in its header) once nothing in it would be lost: its changes committed, and merged into the main branch or pushed. Its branch stays, and the thread goes back to the repo's folder.
- When the agent asks to run a tool, **Always allow** (when the agent suggests a rule, such as the command's prefix) allows it and, from then on, what the rule covers in that repo, in every thread, without asking again.
- Keyboard shortcuts: Ctrl+L (⌘L) to the message box, Up and Down through your earlier messages, Ctrl+Tab and Ctrl+Shift+Tab between threads, Ctrl+1–9 (⌘1–9) to a thread, Escape to stop the agent, and Ctrl+/ (⌘/) to see them all.
- Repo settings (the gear on a repo): its commands and skills, subagents, hooks, permission rules, permission mode, environment variables and model, as the agent's own files set them.
- A subagent's work shows in the call that started it: its name, what it's doing while it works, how many tools it used, and when opened each of its calls and its answer.
- Edits and written files show as a diff in their tool call, open by default, with the lines added and removed beside the call.
- Tool calls open to what they did: a command in full and its output (the first 20 lines, then Show all), a failed call to its error right away. An MCP server's tool shows the server's name, and Agent Hub's own tools read as words ("Showed src/lib.rs:2") instead of their input; its plan updates show only in the plan card.
- The conversation shows when the agent thought, and for how long (open it to read its thinking when the agent shares it), and where the conversation was compacted, with the context before and after.
- Code in the agent's replies is highlighted by language, and each code block has a copy button. Hover a message, yours or the agent's, to copy it; the button shows a check once it has.
- The **@** picker also offers the repo's other threads (the latest three before you type) and the agent's subagents. A thread goes to the agent as a file in the thread's scratch pad with its messages, replies and the tools used, so it reads it only when it needs to; a subagent goes as `@agent-name`, which hands it the work.
- Type **/** at the start of a message to pick one of the agent's commands or skills, the project's own first: each shows what it takes (such as `<pr>`), what it does and where it comes from (Project, User, Plugin), with skills in a group of their own. The pick becomes a chip, and the agent gets it as `/command`. The list is there before the first message too, from what the agent offered when the app started.
- Paths to the workspace's files in the conversation are links: in the agent's replies (`src/main.rs:12`, `src/main.rs#L12`, in code spans too, not in code blocks), in your messages and in what each tool call is about. Click one to open the file in the file viewer at that line.
- Type **@** in the message box to pick a file or folder of the thread's workspace by a few letters of its path: the picker lists files, then folders, the letters that matched marked, and before you type it offers the files that changed. Up and Down move, Enter or Tab picks, Escape closes it. The pick becomes a chip in your message, and the agent gets it as `@path`; click a file's chip to open it in the file viewer.
- A new thread can work in a git worktree of its own: turn on Worktree in the message box before the first message. The agent makes the worktree and its branch, the thread moves there, and it goes back there when resumed. Claude Code's worktree folder is kept out of the repo's git status, in the repository's local excludes.

- Agent Hub finds the coding agents installed on your machine (Claude Code for now) and opens on a chat: your first
  message starts the agent in the repo's folder, with your own login and settings.
- The agent's replies stream in as it writes them, and each tool it uses shows in the conversation. When it asks to run
  a tool your settings don't already allow, **Allow** or **Deny** it in place.
- The first time it opens, Agent Hub asks which of your installed agents to use, each shown with its logo on a card you click to select (Codex is
  listed as coming soon),
  then which repos to work on. It finds your repos from where you used those agents before (Claude Code's
  history), most recent first and all selected; worktrees and subfolders count as their repository.
  `agent-hub <folder>` adds the folder to the list.
- The message box starts in the middle of the window, under a welcome from the agent, and slides to the bottom once
  you send your first message. Attach files and images with **+**, by pasting them (screenshots too) or by dropping
  them on the box; images go to the agent with your message, files by their path. Below the box are the repo's
  folder and git branch.
- Animated dotted orbs show what the agent is doing (starting, thinking, writing, searching, editing, running a
  command, waiting for you) in the title bar, beside the running tool and above the message box, and while setup
  looks for your repos. The message box's edge takes a quiet accent color while the agent works.
- The message box shows the model and effort with the agent's logo; click it to pick another model and the effort.
  Beside it, a ring shows how full the conversation's context is, with a breakdown on hover. The message box's text
  matches the conversation's, its buttons are bigger, and what the agent is doing shows where its reply will appear.
- Repos and threads. A sidebar lists your repos; under the open one, its threads, newest first, each named after
  its first message. Start a new thread, add a repo with its folder picker or take one off the list, all without
  going through setup again. Threads are saved: reopen one after a restart and it continues where it left off. Each
  thread keeps its own agent session, so a thread keeps working while you read or start another, and the sidebar
  shows which ones are working. Agent Hub opens on the repo you used last.
- Mark a thread done from its header or its row in the sidebar: it moves to the repo's Done list, and a new message
  reopens it. A thread that stopped unexpectedly or failed is marked in the sidebar. The agent's plan shows above the
  message box (and its progress in the sidebar), and errors come with what to do about them when Agent Hub knows.
- A log of what the app and its sessions did, for troubleshooting, under `~/.local/state/agent-hub/logs`
  (`AGENT_HUB_LOG=debug` for more; `AGENT_HUB_TRACE=1` also records each session's exchange with its agent).
- Threads are saved as they go, not only at the end of a turn, in a log a crash can't garble; a thread that was
  working when the app stopped comes back as interrupted. Settings and threads now carry a format version, and files
  from earlier versions are converted when first read; one that can't be read is kept aside instead of overwritten.
- Each thread has a scratch pad: a private folder outside the repository where the agent keeps notes, drafts and
  intermediate files without asking. Agents can share their plan for the work (a list of steps), which the thread
  keeps.
- Stop the agent: while it works, the send button stops its turn, and the thread notes it stopped.
- Agents never outlive Agent Hub: quitting ends every session, along with what the agent started (such as its
  tools), and if the app crashed, the next start stops the agents it left running. If an agent stops on its own, the
  thread keeps going: your next message resumes its session.
- A thread tells you when its agent can't be used yet, and what to do: Claude Code isn't signed in (and the command
  that signs it in), or is older than Agent Hub supports.
- Every session is told it runs in Agent Hub, where it works (folder and branch) and about the app's tools, after
  the agent's own system prompt.
- Agent Hub opens maximized and remembers its size and whether it's maximized.
- One title bar across the window, drawn by Agent Hub on every platform: the open thread's title, folder, branch,
  agent and model sit in it, beside the file viewer's toggle, so there's no second bar under it. Drag it to move the
  window, double-click it to maximize or restore, right-click it for the window menu. On the right: minimize,
  maximize (or restore) and close.
- A new logo: an A drawn from three connected nodes, in one color. It heads the sidebar beside the app's name, and is
  the window's and the app's icon.
- Start a new thread from the thread's header or with Ctrl+N (Cmd+N on macOS), as well as from a repo's row.
- The agent sees what you see: each session gets Agent Hub's tools to learn the folder and branch it works in,
  list what changed, read a file's diff, and open a file or its diff in your file viewer to point you at something.
  They only read, so the agent uses them without asking.
- A file viewer beside each thread. The thread's header shows the folder it works in and its branch; the panel lists
  what changed there, with line counts (uncommitted changes, plus a branch's commits since it left the main branch),
  and the folder's files with the changed ones marked. Click a file to see its diff or its contents. It updates as the
  agent edits. When the agent moves into a git worktree, the thread follows it, and a thread on another branch than
  its repo shows that branch in the sidebar.
- Larger text and icons: the conversation and the message box read at 16px, the rest of the interface at 14px, and
  nothing is smaller than 12px (text) or 14px (icons).
- A dark theme in the style of the Zed editor. The whole app is themable: put theme files in
  `~/.config/agent-hub/themes/` and pick one with `"theme"` in `settings.json`; edits to a theme show right away.

### Changed
- Files and diffs open in the main area, in the chat's place, instead of in the narrow panel beside it; the panel stays as the list of changes and files, with the open file highlighted. The file's header has the way back to the chat (or Esc), the previous and next changed file (or [ and ]), unified or side-by-side diffs (side by side when there's room, until you pick one). The chat keeps its place and the message you were writing, the agent keeps working meanwhile, and a pill in the header ("Agent is working", "2 new messages") takes you back.
- The title bar is quieter: the thread's title and workspace on the left, the file panel toggle and window controls on the right, all aligned. The model shows only in the message box's model picker, and a done thread says how to reopen it above the message box. Start a new thread from a repo's + in the sidebar or with Ctrl+N.
- Settings → About and installed packages include the full third-party license notices for bundled assets and Rust dependencies.
- Agent Review is now called Agent Hub: the command is `agent-hub`, the app id `io.github.ralphnajm.AgentHub`, and
  the package `agent-hub`, which replaces `agent-review` when installed. The first start moves your settings, threads
  and logs from the `agent-review` folders to the `agent-hub` ones. `AGENT_REVIEW_LOG` and `AGENT_REVIEW_TRACE` still
  work, though `AGENT_HUB_LOG` and `AGENT_HUB_TRACE` are now the names to use.

### Fixed
- A ticket's conversation restored with its first message still waiting keeps its approved plan and its choice of no worktree, instead of planning again in a new worktree.
- Tickets picked for any agent that were already being worked on keep that conversation's agent after an update, instead of going back to the default.
- Terminals: hiding them with Ctrl+` from the Tasks, Repos, Settings or History screens gives the keys back to that screen instead of leaving them on a terminal that is not shown; a shell that exits while a background job is still running closes its tab at once; a process log stops checking for new output while it is hidden or its process has ended; and a terminal that fails to open shows its error above the terminals that work instead of replacing them.
- Opening a code review of a conversation that isn't open no longer starts watching its folder only to stop at once, every time: the review keeps the folder's watch while it's open, so it keeps following its branch.
- A folder deleted and made again in a repo or worktree, as some build tools and branch switches do, is watched again, so changes to files in it show up. After the system drops file events, every folder is watched afresh.
- `make check` fails when it can't search the tracked files for conflict markers, instead of passing, and names files with `:` in their names correctly.
- An agent that reports the merge of a review whose diff couldn't be pinned, or completes its ticket with a commit, hears at once that the review has no pinned diff and to ask for review again. It used to be told the merge was being checked and then hear nothing.
- Expanding folders in Repos and in a conversation's Files panel keeps the app responsive while it reads their files.
- Open reviews keep following their branches during steady background updates, even when file watching misses a branch move.
- Removing an unused repo releases its file watches without restarting Agent Hub.
- A worktree's files stop being watched once nothing shows it any more (its conversation deleted or moved back to the repo, its panel closed), instead of until Agent Hub quits. Watching costs nothing while files don't change: it waits on the system rather than checking ten times a second.
- When the system had no file watcher left, Agent Hub looked for changes every few seconds for as long as it ran, rereading the repo each time. It now rereads only when something changed, and switches to a watcher as soon as one is free.
- When the system's queue of file changes overflows, every repo and folder Agent Hub watches is read again, instead of missing those changes.
- Screen readers can identify bot rows in Conversations and the threads they open from the bot’s tasks panel.
- Screen readers can identify the categories of Settings, and tell a repo's Settings button in Repos from its menu's Settings.
- Agent Hub watches all its repos' folders with one file watcher instead of one per folder, so many open repos and worktrees no longer use up the system's watchers, which kept other apps (and Agent Hub itself) from noticing changes. When the system has none left, it looks for changes every few seconds instead.
- An agent that reports the merge of an approved review is told it went through, instead of that the review is "already merged", when Agent Hub saw the merge on the base branch first and closed the review itself.
- An Upcoming row's schedule stays on one line, so a long day name such as "tomorrow" no longer pushes the rows below it down.
- A ticket paused and then resumed before its agent had stopped carries on with its work. It used to stay stuck, with a second `task_resume` saying it wasn't paused.
- Stopping or pausing a Codex conversation right after a message was sent now stops its turn as soon as Codex starts it. The turn used to run on while the stop said it had ended.
- Continue with now refuses a conversation someone paused with `task_pause`: resume it first. It used to lift the pause and start the other agent.
- A code review can't be approved or merged before Agent Hub has pinned its diff. Approving in the moments after an agent asked for review could mark its ticket done with the work never merged, and an agent's report that it merged could be accepted against the unmerged branch. The review now shows "Pinning the diff…" with Approve and Merge turned off until the diff is pinned, an agent recording an approval meanwhile is told to wait, and a merge it reports is checked once the diff is pinned. If pinning fails, the review says why until the agent asks again, with the target branch it names then.
- When an agent asks for review twice in quick succession, the review shows the newer request's diff and records its version, instead of sometimes keeping the older one or never pinning the newer.
- Reviews waiting to be pinned when Agent Hub restarts keep the target branch they were requested against, instead of being compared with the default branch.
- When an agent reports a wrong merge commit and then the right one, each report gets its own check and its own answer. A verified merge is recorded with the claim it settles, so quitting at that moment no longer leaves the ticket open.
- Agents can attach files to tickets and link them in Markdown using paths relative to their worktree. If an attachment is missing, the error shows the full path Agent Hub tried.
- Agent Hub upgrades data from older versions again when it still has a chat waiting on a review, instead of stopping at start because it doesn't know that chat's state.
- The task board's columns run down to the status bar, each scrolling on its own until its last card is fully in view, instead of stopping short and cutting cards off. When the columns don't fit across, the board scrolls sideways again, and its scrollbar follows.
- The status bar's usage button shows each agent's number right beside its logo, with the agents spaced apart, so it's clear which number belongs to which agent. It keeps its width as the numbers change.
- A conversation or bot no longer shows "Paused until …" once its agent's usage limit is gone, such as after a limit reset you applied, or once it's working again: a pause lasts only while the limit does.
- A conversation whose agent takes up its work again by itself, such as when a command or subagent it left running in the background ends, shows as working instead of idle or "in review", in the sidebar, its hover card and what bots read about it.
- Bots and watchers get one usage-limit notice for threads waiting on the same agent and reset time. Threads that have already resumed are left out.
- Unread dots and counts only include conversations you take part in. A bot’s worker thread starts counting when you send it a message.
- Long filenames in reviews shorten before reaching tags or counts.
- A bot shows "Needs you" only when it asks you something in its own conversation, no longer because of its tasks: what its task threads ask goes to the bot, and a task the bot reviews isn't in Tasks › Waiting on me, even when its agent asks you for a review. Hover the bot to see what it asks, and click it to open on the question or request. A task thread you take part in shows "Needs you" on its own row when it asks you directly.
- Clicking a review file or selecting it with J or K keeps it highlighted even when its diff cannot scroll to the top.
- Repo settings show the updated MCP server state as soon as the change completes, even when you toggle a server right after opening the page.
- Escape closes a review as soon as it opens from a chat link, review card, ticket, or desktop notification.
- Threads paused by a usage limit go on within a minute of the limit resetting, also when the computer slept through the reset; before, they could stay paused for hours. They also go on as soon as the agent's usage reads as no longer limited, when a message reaches them after the reset, and when they were paused when Agent Hub last quit.
- When a paused thread goes on, the conversation shows a quiet line such as "Usage limit reset · went on at 13:00", instead of a message that looked like yours. Agent Hub's other prompts to keep an agent going, after a restart or a turn cut short, show the same way, in older threads too.
- Bots and other agents can have a thread paused by a usage limit go on: messaging it with `thread_send`, or moving its task to In development again, sends it on as Resume now does once the agent's usage says the limit is gone. Until then, the tool's answer says when the limit resets.
- A thread paused by a usage limit stays quiet until the limit resets. Task updates and messages from other threads wait out of sight and reach the agent once it goes on. Before, each one could start a turn that failed and added another error card, and the chat showed "1 update waiting".
- The usage limit's error shows once. If going on is refused again, for example with Resume now before the reset, the thread stays paused without another error card or a "Usage limit reset · went on" line. That line now shows only when the thread really went on.
- Claude Code's "individual spend limit" (your usage credits are spent along with the 5-hour window) pauses a thread until the reset it names, such as 2:10pm. Before, a usage read that took the spent credits as still available ended the pause within seconds, and the thread went on and failed again.
- Threads that were working when Agent Hub quit or crashed carry on automatically when you reopen the app. A message from Agent Hub marks where work resumed, and the agent can ask again for any answers or permissions it was waiting on.
- When the tasks from before can't be brought into the new database (such as tasks a newer build wrote), the Tasks view says so and why, and tasks can't change until they're in, instead of showing an empty board.
- When Agent Hub's data was written by a newer build, it says so, with the version and how to go back, and offers Quit, instead of opening as if for the first time.
- Running an older build of Agent Hub no longer damages what a newer one saved: files from a newer version are read but never written over, and a notification names them. Compacting a thread's history keeps the lines it can't read in a file beside it instead of dropping them.
- Launching Agent Hub while it's already running brings the running app to the front (opening the repo you named) instead of starting a second app that wrote over the first one's thread list and records.
- A thread cut short by Agent Hub quitting or crashing mid-turn stays marked Interrupted when you open it (it showed as idle), and shows Continue, which lets the agent go on where it stopped.
- A reply is saved as the agent writes it, every second, so a crash or a forced quit mid-reply loses at most the last moment of it instead of the whole reply.
- Logging out, shutting down or ending Agent Hub with `kill` (SIGTERM, SIGHUP, SIGINT) now quits it like closing it: its agents are asked to finish and then stopped, and unsaved settings are written. Before, an agent could go on working for a while with nobody watching.
- When Agent Hub crashes, the panic and its backtrace are written to its log (and to `panic.log` beside it in `~/.local/state/agent-hub/logs`), so a crash no longer leaves nothing behind.
- Agent Hub can use the host GitHub CLI for profiles and avatars when running in a toolbox or Flatpak. Settings distinguishes a missing CLI from a signed-out account, and Refresh retries the account and picture lookup.
- The packages ship the app's license and the third-party notices (in `/usr/share/doc/agent-hub/` from the .deb, `/usr/share/licenses/agent-hub/` from the .rpm, and with `make install`), as the MIT license of the ported orbs asks.

- On Windows, Agent Hub keeps its settings and local data under your user profile when `HOME` is unset.
- On Windows, agent tools can send requests over the named pipe without an unsupported socket timeout error.

### Removed

- The review views (the code changes, the running product and the whiteboard), which are being rebuilt for the new
  app, and Posted Reviews.
- The MCP server (`agent-review --mcp`), `agent-review --wait` and the agent skill: Agent Hub now runs the agent
  itself.
- Check for Updates, until the new app has a menu.
- The Board columns settings in Settings › Tasks and reviews: the task board always shows all six columns (Cancelled still follows the board's filter), including any you had hidden.
- The New threads settings in Settings › Repos (agent, model, effort and starting in a worktree for each repo): a new thread starts with the first enabled agent, using its own model and effort and the current checkout unless you choose otherwise in the message box.

## [1.0.0-alpha.9] - 2026-11-17

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- **Posted Reviews** leads each comment with what you wrote, its file and lines above it in small print, and shows a
  preview of the code it covers. Each review is headed by the commit it is on, then when you posted it and how many of
  its comments are resolved.
- **Clear Review** is gone from the main menu. Instead, **Dismiss** next to a posted review takes it back: your agent no
  longer sees it, and its comments are deleted.

## [1.0.0-alpha.8] - 2026-11-17

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Added

- **Approve:** with no comments to post, the button at the top right approves the work instead of posting a review,
  and your agent hears about it like a review.
- Your agent can pick up your review the moment you post it, without you asking: after asking you for a review, an
  agent that can run commands in the background waits for it with `agent-review --wait`, which ends when you post.
- Your agent can reply to your comments: to say what it changed, answer a question or explain why it disagrees. The
  replies show under your comments in Posted Reviews.
- Your agent says whether a version is for you to review in the running product or only as code. A code-only review
  opens straight on the code, without the product.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Posted Reviews is a panel on the right instead of a dialog. It opens when you post a review or approve, so you can
  follow your agent's progress beside the code or the product. Ctrl+Shift+R, or Posted Reviews in the main menu,
  shows or hides it.

### Fixed

- The window can shrink again after you sent comments on a file: their history above the diff kept it at its widest.

### Removed

- **Copy Feedback:** your review reaches your agent through the MCP server.

## [1.0.0-alpha.7] - 2026-10-28

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Added

- Review the uncommitted changes again: **Working Directory**, first in the list above the file panel, shows everything
  that differs from the last commit, untracked files included, and updates as the files change.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- The list above the file panel is now the commits of the branch you're on, newest first, each with its author, instead
  of the versions your agent asked you to review. A green check marks the commits you reviewed: every file marked
  reviewed, or a review posted. Each commit shows the changes it made; when your agent asks you to review a branch or a
  pull request, it can show all of its changes at once instead.
- When your agent asks you to review a commit, it opens by itself, with its running product. When it addresses your
  review in a new commit, your comments and reviewed files carry over to it.
- The commit's description is tucked away: **Description**, next to its author and date, shows or hides it.
- The whiteboard always shows the screenshot at its true size, where the page was, so it stays sharp: it no longer
  zooms or scrolls.

### Removed

- The banner announcing a version ready for review, and the **Out of date** mark: commits are what they are.
- Zoom on the whiteboard, which blurred the screenshot.

## [1.0.0-alpha.6] - 2026-10-21

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Added

- Zoom on the whiteboard: **−** and **+** in its bar, with the zoom between them. Click the zoom, or press Ctrl+0, to
  see the screenshot as big as the page again.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- The whiteboard's tools, Undo and Redo have new icons, from [Phosphor](https://phosphoricons.com).
- The colours are gone from the whiteboard's bar: select what you drew to change its colour.

### Fixed

- Drawing on the page no longer flashes or zooms out: the screenshot stays exactly where the page was, at its size.

## [1.0.0-alpha.5] - 2026-10-21

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Added

- When your agent addresses your review and asks you to review the next version, the new version takes the old one's
  place: if you have the old one open, Agent Review switches to the new one by itself, keeping your comments and the
  drawing you were working on, and the old one leaves the list of versions. The agent skill tells agents how.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- The whiteboard is now [Excalidraw](https://excalidraw.com). Sticky notes and text are typed right where you put
  them, instead of in a box that pops up. Select anything you drew to move it, resize it, change its colour, font
  size or layer, or delete it; double-click a note or text to edit it. The **Select** tool is first in the bar, and
  the panel for what you selected shows beside it. The screenshot keeps its true colours in dark mode.
- The hint at the end of the whiteboard's bar is gone.

### Removed

- The list of drawings not posted yet, next to the pencil above the page.

## [1.0.0-alpha.4] - 2026-10-20

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Added

- Redo on the whiteboard, beside Undo (Ctrl+Shift+Z or Ctrl+Y; Undo is Ctrl+Z).

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Drawing on the product is all you need to do: the pencil above the page freezes it into a screenshot, the drawing
  tools take the place of the browser's bar, as icons, and the pencil becomes **Done**, which adds your drawing to the
  review and takes you back to the page (Ctrl+Enter; Esc throws the drawing away). What you write on sticky notes and
  as text is the comment, so there's no comments panel to type in anymore. **Post Review** includes a drawing you
  haven't finished with Done.
- Sticky notes look like sticky notes: square yellow paper, a little askew, with a curling corner.
- The drawings not posted yet are listed in a popover next to the pencil, where you can delete them.

### Fixed

- Logins to your product are kept between runs: the product's cookies are now saved.
- Asking again for a review of the version you're reviewing no longer announces it as a new version.

## [1.0.0-alpha.3] - 2026-10-20

A pre-release: Check for Updates offers it on the **Pre-releases** channel.

### Added

- Draw on the product: the comment button freezes the page into a screenshot and gives you a marker, arrows, boxes,
  sticky notes and text in four colours to draw on it with. Your comment and the screenshot go to your agent
  together, and your agent sees the screenshot as an image when it pulls the review. Comments show the screenshot;
  click it to open it full size.
- Review someone else's work: your agent can check out a colleague's commit, a branch or a pull request, run it, and
  ask you to review it, with a title saying whose it is. Compared to the branch it goes into, it shows only that
  work's changes. The agent skill explains how, and how to pass your review on afterwards, for example as a review
  on the pull request.
- A version you posted a review of is marked **Reviewed** in the list of versions.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Agent Review now only reviews versions your agent asks you to review. The current one opens by itself, and the
  button above the file panel lists them all, newest first, instead of the repository's history.

### Removed

- Reviewing uncommitted changes as they happen (with the All, Staged and Unstaged tabs), and reviewing any commit
  picked from the repository's history. Ask your agent to request a review instead: it commits the work, or checks
  out the commit, and the version opens in Agent Review.

## [1.0.0-alpha.2] - 2026-10-20

A pre-release: to get it, switch Check for Updates to **Pre-releases**, or download it from this release.

### Added

- Release channels: Check for Updates now lets you pick **Stable** or **Pre-releases**. On Pre-releases it also
  offers pre-releases such as this one, to try what comes next; on Stable only finished releases. A pre-release you
  installed yourself starts on Pre-releases.

- **Install Agent Skill…** in the main menu installs the agent skill for Claude Code, in the standard agents folder
  (`~/.agents/skills`, read by Codex, Cline, Zed, Warp and others), or in a folder you choose. Agent Review keeps the
  skill up to date wherever you installed it each time it starts.

## [1.0.0-alpha.1] - 2026-10-20

The first preview of product review: your agent hands you a version of its work, and you review the running product
next to the code. A pre-release, so the install script and Check for Updates don't offer it: download it from this
release to try it.

### Added

- Review requests: when your agent finishes a set of changes, it can commit them and ask you to review that version
  through the MCP server's new `request_review` tool, with a link to the running product. A banner announces
  "Version … is ready for review" (with a desktop notification when the window is in the background), and
  **Review** shows everything the version changes since its branch left its upstream, or since its parent commit without one. When the agent amends the
  version or adds commits and asks again, your comments and reviewed files carry over, and files that changed open
  again for another look. A version the repository has moved past is marked out of date. Posted or copied feedback
  tells your agent which version it is about.
- Review the running product: a version with a link opens its product inside Agent Review, in an embedded browser
  with back, forward and reload. **Product** and **Code** at the top switch between the product and the code
  changes. Comment on any page from the comments panel beside it (Ctrl+M); the comments name the page and reach your
  agent with the code comments. Logins to your product are remembered, Open in Browser opens the current page in
  your browser, and right-click **Inspect Element** opens the web inspector.
- An agent skill that teaches your coding agent the review workflow: when to request a review, how to address your
  comments on the code and the product, and how to hand over the next version. Install it from the
  project repository with `npx skills add`.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Agent Review now needs WebKitGTK 2.44 or later (`webkitgtk6.0` on Fedora, `libwebkitgtk-6.0-4` on Ubuntu). It only
  starts once you open a product.

## [0.10.0] - 2026-10-14

### Added

- Review commits, not just uncommitted changes: the button above the file panel opens the repository's history as
  a graph of its branches and merges. Pick a commit to see what it changed, with its message beside the file list,
  then comment and tick files off as usual. Each commit keeps its own comments and reviewed files, and posted or
  copied feedback tells your agent which commit it is about. The top row of the history, or Alt+1, 2 or 3, takes
  you back to the uncommitted changes. Ctrl+H opens the history.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- **Self-Update** is now **Check for Updates**. It opens a dialog that checks for a newer release and tells you
  when you already have the latest one. When there is a newer one, it asks before updating.

## [0.9.0] - 2026-10-14

### Added

- **Self-Update** in the main menu updates Agent Review to the latest release the way you installed it: with apt
  or dnf for the `.deb` and `.rpm` packages (asking for your password), or by building the release's source for
  `make install`. Agent Review then restarts as the new version and reopens your repo.

### Fixed

- Agent Review no longer crashes when a file you marked reviewed changes and opens again for another look. The
  reopened file also no longer takes the keyboard focus.

## [0.8.2] - 2026-10-14

### Fixed

- Syntax highlighting reads the old and new versions of a file each on their own, so a string or comment changed
  on one side no longer miscolours the code around it, in either view.
- Side by side, comments sit below the side they are on, rather than always below the old one.
- When the repository changes while you are reviewing, the line at the top of the screen stays there, even when
  lines are added or removed above it in the same file or in files above.

## [0.8.1] - 2026-10-13

### Fixed

- Checking a file's Reviewed box collapses it in place instead of also scrolling to the next file.

## [0.8.0] - 2026-10-13

### Added

- **Side by Side** in the main menu shows the old and new versions of each file beside each other, with long
  lines wrapped. Selecting text on the old side and pressing Ctrl+M comments on the removed lines.
- A file's header shows how many comments it has that are not sent yet, next to its comment button.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- The line counts in a file's header are green and red, as in the file panel.
- A file's header no longer says whether it is staged.

### Fixed

- Ticking **Reviewed**, or clicking a header, now collapses the file when you have scrolled into it and its header
  is stuck at the top. Before, the file opened again straight away.

## [0.7.1] - 2026-10-13

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- The button for commenting on lines shows a plus again: press it to comment on the line, or drag it to pick more lines.
- The **Post Review** button no longer shows an icon.

### Fixed

- Long diffs no longer slow the app down: with thousands of lines open, scrolling, selecting and resizing the window
  stay smooth, as only the lines on screen are laid out and drawn.

## [0.7.0] - 2026-10-13

### Added

- A one-line installer installs or updates to the latest release on Ubuntu, Debian, Fedora and their derivatives.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- **Posted Reviews** moved from its button in the top bar to the main menu (still Ctrl+Shift+R).
- The button for commenting on lines shows a comment icon instead of a plus.

## [0.6.0] - 2026-10-13

### Added

- Comments show who wrote them, both while you write one and on the comment itself: the
  repository's git `user.name`, with `user.email` on hover, or "Unknown" when git has no name.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Long lines wrap to fit the window instead of scrolling the review sideways.
- Hovering a line shows a **+** button at its start: click it to comment on the line, or drag it
  up or down to comment on several lines. The lines are outlined in a blue box rather than
  selected, so selecting code to copy it no longer gets mixed up with picking lines to comment
  on.
- The `+`/`−` markers next to the line numbers are gone: the line colours already tell added
  from removed lines.

### Fixed

- Selecting lines to comment on no longer scrolls the diff away from them, pushing the comment
  box out of view: the diff only scrolls when the comment box would open off screen.

## [0.5.0] - 2026-10-13

### Added

- **Post Review** hands your comments to your agent without copy and paste: your agent pulls
  them through Agent Review's MCP server (`agent-review --mcp`; see "Connecting your agent"
  in the README) and marks each comment resolved once it has addressed it. Undo takes a
  review back until the agent pulls it.
- **Posted reviews** (Ctrl+Shift+R, or the list button in the top bar) shows every review you
  posted, with each comment marked *Waiting*, *Picked up* or *Resolved*, and updates live as
  your agent works. The button counts the comments not resolved yet.
- The unchanged lines a diff leaves out are no longer out of reach: click the arrow on a grey
  row to show them, whether at the start of the file, between two changes or at its end.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Copy Feedback moved to the arrow next to Post Review; Ctrl+Shift+C still copies.
- The main panel now shows every changed file in one scrolling view, so you can read through
  all the changes in one go. Each file's header stays at the top while you scroll through it.
- Ticking a file's "Reviewed" checkbox collapses it to its header and scrolls to the next
  file to review. Click a header to collapse or expand a file yourself. Reviewed files start
  collapsed unless they have comments still to send, and a file that changes after you
  reviewed it opens again.
- Clicking a file in the file panel scrolls to it, expanding it if needed. As you scroll, the
  file panel follows along.
- Find (Ctrl+F) searches every expanded file, moving on to the next file when one runs out of
  matches.

### Removed

- The previous and next file buttons next to the file name. Alt+↑ and Alt+↓ still move
  between files.

## [0.4.0] - 2026-10-12

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Comments already sent to the agent no longer appear in the diff. A button next to the file
  name shows how many there are and opens them above the diff, with the lines they were
  about, for reference.

## [0.3.0] - 2026-10-12

### Added

- Ctrl+F finds text in the open file, highlighting every match; Enter and Shift+Enter move
  between them.

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Clicking a line number no longer opens the comment box straight away: drag down the line
  numbers to select several lines, and the comment box opens when you release the button.
- The "Comment on lines …" button for selected text is gone: select lines from the line numbers
  instead, or select code and press Ctrl+M.
- Filtering the file list moved to Ctrl+Shift+F.
- Buttons show a pointing-hand cursor.
- Opening a file comment while scrolled down brings the comment box into view.

### Fixed

- Opening, closing and posting a comment no longer makes the diff flash or jump back to the
  top of the file for a moment.
- When the agent edits the file you are viewing, only the changed lines update: the view no
  longer flashes the top of the file, and what you are reading stays where it is.

## [0.2.0] - 2026-10-12

### Fixed

- Cancel and Comment in the comment box no longer crash the app.
- The comment box gets keyboard focus as soon as it opens and behaves like a normal text
  field: typing, pasting, the right-click menu and clicking away all work.
- Cancelling a comment (Cancel or Esc) discards the draft instead of keeping it for the
  next comment.

### Added

- Selecting lines in the diff shows a "Comment on lines …" button for the selection.

## [0.1.2] - 2026-10-12

### Changed

- A repo's settings open in Repos, as a tab beside its files (from its right-click menu or the Settings button of its overview), with its worktrees, its agent's setup and Remove repo. Settings no longer has a Repos tab.
- Wording no longer mentions Claude: Agent Review works with any coding agent, and the
  copied feedback can be pasted into whichever one you use.

## [0.1.1] - 2026-10-12

### Fixed

- The Fedora package can be installed: its glibc requirements were malformed and dnf could
  not resolve them.
- Package descriptions match what the app does.

## [0.1.0] - 2026-10-12

### Added

- Open any Git repository, or a folder inside one, and switch between recent repos.
- Browse all, staged or unstaged uncommitted changes, including untracked files, with
  live updates as files change.
- Syntax highlighted diffs with old and new line numbers.
- Inline comments on a line, a range of lines (shift-click or select and press Ctrl+M),
  or the whole file.
- "Reviewed" checkbox per file; checking it opens the next unreviewed file, and files
  changed after review are flagged.
- Copy Feedback: copies unsent comments to the clipboard as a Markdown prompt for
  Claude Code.
- Fedora (`.rpm`) and Ubuntu (`.deb`) packages.
