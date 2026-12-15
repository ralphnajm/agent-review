# Integrations: hosts and providers

Design for AH-238, covering Linear (AH-234) and GitHub (AH-235). Nothing here is built yet. It
settles one model for both providers and ends with the tickets to build it, in order.

What Ralph asked for (Dec 11): Linear tickets, projects, documents and teammates, and GitHub pull
requests, sync both ways into our store in the background. They're interchangeable with local
items. Every item has a **host**: local, Linear or GitHub. New items are local by default and can
be created on a host instead. A hosted ticket or pull request can be worked on locally by an agent
or bot.

## Summary

- An item lives on exactly one host. A hosted ticket, project, document or review carries one
  `remote` value (host, id, key, URL, when it was synced); a local one carries none.
- A provider is a connector on the sync engine we already have. No second abstraction: the
  engine's `Connector` trait already has pull, push, a schedule, a cursor and a status.
- Provider crates only speak the provider's API. One module in `ar-tasks` turns what they pulled
  into our entities, so the mapping rules exist once.
- Pulls poll. Pushes are outbox effects, one per field edited, and a conflict is settled per
  field: the remote value wins and a toast says so.
- A ticket's repo folder is `repo`. Its Linear-style project, local or hosted, is `project`.
- Hosted items keep their own keys (`WW-9514`, `agent-review#123`) and don't use up `AH-N` or
  `CR-N` numbers.

## What exists today

Everything below was read on `gpui-rewrite` at `2a4b4742`.

| Piece | Where | State |
| --- | --- | --- |
| The connector interface: `pull`, `push`, `schedule`, `next_pull`, `status` | `ar_data::sync::Connector`, [`crates/ar-data/src/sync/mod.rs`](../crates/ar-data/src/sync/mod.rs) | Used by git, processes, profiles, review delivery and the agents |
| A cursor per connector, saved after a pull's actions succeed | `Context::cursor`, `set_cursor`, same file | Used |
| The outbox: effects queued in the action's transaction, taken in order, retried with backoff (2 s doubling to 300 s, 6 attempts), failed ones kept | `Hub::apply_at` in [`hub.rs`](../crates/ar-data/src/hub.rs), [`sync/engine.rs`](../crates/ar-data/src/sync/engine.rs), `Backoff` | Used |
| Per-field outbound edits and remote-wins reconciliation | `Tx::sync_field_effect`, `Tx::reconcile_remote_field`, `OverrideNote`, [`sync/field.rs`](../crates/ar-data/src/sync/field.rs) | Built, nothing calls it yet |
| A connector's status: synced, syncing, offline, error, needs sign-in | `ConnectorStatus`, `Reader::connector_states` | Used |
| A ticket's reference to another tracker | `Task.external: Option<ExternalRef>` (`source`, `id`, `url`), [`crates/ar-tasks/src/model.rs`](../crates/ar-tasks/src/model.rs) | Nothing sets it |
| A person's id in each tracker | `Person.external: BTreeMap<String, String>`, [`people.rs`](../crates/ar-tasks/src/people.rs) | Nothing sets it |
| A host on rows | `host: Option<String>` on `ReviewRow` ([`src/ui/review_row.rs`](../src/ui/review_row.rs)) and on quick open's `Row` ([`src/quick_open.rs`](../src/quick_open.rs)) | Always `None` |
| Repo folders | `repo` in tickets, reviews, thread references, settings, filters, and tools | Local (section 4) |
| Secrets in the system keyring, never in an action, effect or log | `keyring::Item` in [`src/keyring.rs`](../src/keyring.rs); `Kind::Secret` settings | Three items: MCP values, MCP sign-in tokens, the OpenAI key |
| HTTP | `curl` and `gh` as subprocesses ([`ar-profiles`](../crates/ar-profiles), `src/update.rs`, `ar-voice`, the gateway's client). No HTTP crate, no async runtime | |
| Settings → Integrations | `Tab::Integrations` in [`settings/schema.rs`](../crates/ar-data/src/settings/schema.rs), hidden while it has no settings | Empty |

Not there yet: labels on tickets, projects as things of their own, a review on neither a ticket nor
a thread (`ReviewOn` has `Ticket` and `Thread`), and any code that talks to Linear or to GitHub's
pull requests.

## 1. Host and remote identity

### The shape

```rust
// ar-tasks
pub enum Host { Linear, Github }          // serde: "linear", "github". Local is the absence of a remote.

pub struct Remote {
    pub host: Host,
    pub connection: String,               // the connection it syncs through (section 2)
    pub id: Option<String>,               // the provider's stable id; none while its creation waits in the outbox
    pub key: Option<String>,              // what people call it there: "WW-9514", "agent-review#123"
    pub url: Option<String>,
    pub scope: Option<String>,            // the Linear team's id, or the GitHub repo as "owner/name"
    pub remote_updated: Option<i64>,      // the provider's own updated time, Unix seconds
    pub synced: Option<i64>,              // when a pull last stored it, Unix seconds
}
```

| Entity | Field | Notes |
| --- | --- | --- |
| `Task` | `remote: Option<Remote>` | Replaces `external`. `id` is the Linear issue's UUID, `key` its identifier |
| `Project` (new, section 4) | `remote: Option<Remote>` | Linear projects have no key; they go by name |
| `Document` | `remote: Option<Remote>` | Linear documents have no key; they keep a `DOC-N` |
| `CodeReview` | `remote: Option<Remote>` | `id` is the pull request's node id, `key` is `<repo>#<number>` |
| `ThreadComment`, `Change::Comment`, `ReviewChange::Comment`, `CommentThread`, a submitted round | `remote: Option<RemoteId>` (`id`, `url`) | Enough to update, reply to or resolve the same thing there, and to recognise it in a pull. Their host is their parent's |
| `Person` | `accounts: BTreeMap<Host, Account>` (`id`, `login`, `url`) | Replaces `external`. A map, because one person is on Linear and on GitHub |

An item is on one host, so `remote` is a single value, not a list. A pull request that belongs to a
Linear ticket is a relation between two items (`ReviewOn::Ticket`), not a second identity.

### Fields, not a link table

Entities are JSON bodies in one `entities` table
([`migrate.rs`](../crates/ar-data/src/migrate.rs)); there are no per-kind columns to add to, and
everything that reads an item wants its host with it (the chip, the filters, which effects an edit
queues). A link table would add a join to each of those reads and a second write to every upsert,
to allow something we don't want: one item on two hosts.

The one lookup a table would have given, "which row is this remote id", comes from one expression
index, added as the next entry of `ar_data::migrate::STEPS`:

```sql
CREATE INDEX entities_by_remote ON entities
  (kind, json_extract(body, '$.remote.host'), json_extract(body, '$.remote.id'));
CREATE INDEX entities_by_remote_key ON entities
  (kind, json_extract(body, '$.remote.key'));
```

### Telling a remote change from an unsent edit

A pull must tell "Linear changed this field" from "Linear still has the old value and our edit
hasn't gone out yet". Comparing the remote value with the local one can't: they differ in both
cases. And `Tx::reconcile_remote_field` doesn't decide it either: called with the value a pull
read, it retires every pending edit of the field and writes an `OverrideNote` whenever that value
differs from the edit's. Called on every pull, it would throw away each edit that hadn't been sent
yet. It's the right tool once we know the remote changed; something has to say when.

No extra entity is needed for that. The only fields in doubt are those with an edit in the outbox,
and that edit can carry what it replaced: a field effect's payload has `was`, the field's value
before the local edit, which is the remote's value as last pulled. For each field a pull reads:

- no unsent edit of the field: the local value is the last pulled one, so store what was read
- an unsent edit, and the value read equals its `was`: nothing changed there; leave the local
  value and the edit alone
- an unsent edit, and the value read differs from its `was`: the remote changed; store the value
  and call `reconcile_remote_field`, which retires the edit and writes the `OverrideNote`

With several edits of one field queued, the first one's `was` is the one compared. A failed edit
counts as unsent, so its value stays on screen until the user retries or discards it instead of
being reverted by the next pull. One small addition to `ar-data` covers it: a `Tx` read of a
field's unsent edits (pending and failed) with their payloads, beside the private `pending` query
in [`sync/field.rs`](../crates/ar-data/src/sync/field.rs), and reconciling failed edits as it does
pending ones. A connector's worker pulls and pushes in turn, so no edit is mid-send during a pull.

### Keys

Local tickets stay `AH-N`, local reviews `CR-N`. A hosted item shows its `remote.key` everywhere
the app shows a key. It must not take an `AH` or `CR` number: importing a Linear workspace would
jump the next local ticket to `AH-9000`.

- `TaskId` and `ReviewId` get a second namespace for hosted rows, numbered from their own counters
  (`hosted_task_counter`, `hosted_review_counter`), with the stored forms `h42` and `q42` beside
  `t42` and `r42`. They stay small `Copy` ids, so relations, history ids (`h42.00000003`), files
  folders and the review ref (`refs/agent-hub/reviews/q42/head`) work as they do now.
- The remote key isn't the row id because it isn't stable: a Linear issue moved to another team
  gets a new identifier.
- A hosted id never shows. What shows is the item's key: `Task::key()` gives `AH-155` or
  `WW-9514`, `CodeReview::key()` gives `CR-9` or `agent-review#123`. Today that's the `Display` of
  the id; with hosted rows it needs the entity, so call sites that print an id from an id alone
  move to the entity's key.
- Reading a key at the edge (tools, links in chat, Ctrl+P): `AH-155` and `CR-9` as now; anything
  else that looks like a key is looked up through `entities_by_remote_key`. A ticket also keeps
  `aliases` (as `ReviewRequest::aliases` does for reviews): the identifiers Linear says it had
  before, and its `AH-N` if it was moved to Linear (section 6). So chat links `WW-9514` once the
  ticket is in the store, which it doesn't today.
- Documents: a Linear document has no identifier, and agents need a handle for `doc_get`, so it
  takes the next `DOC-N`. Documents are few; the numbers are no loss.
- Projects go by name in the UI. Tools take a project's name or its id (`P-3`).

### Migration

Two idempotent scripts in `src/migrations/`, listed in `migrations::SCRIPTS` after
`ticket_document_links`:

- `<date>_task_external_as_remote`: tasks with `$.external` present get
  `remote = {host: external.source, id: external.id, url: external.url}` and lose `external`.
  Found with `json_extract(body, '$.external') IS NOT NULL`, which matches nothing today and
  nothing after it ran. It's written anyway so the domain code reads only `remote`.
- `<date>_person_external_as_accounts`: people with a non-empty `$.external` get
  `accounts[source] = {id}`. Same condition, same reason.

Existing items need nothing else: no `remote` means local, which is what they all are. The two
indexes are one `STEPS` entry.

## 2. Providers and connections

### A provider is a connector

`ar_data::sync::Connector` is already the provider abstraction the ticket asks for:

| Asked for | Already there |
| --- | --- |
| Pull with incremental cursors | `pull(ctx)` returns actions; `ctx.cursor()` and `set_cursor()` persist after the batch |
| Polling interval and triggers | `Schedule { interval, triggers, backoff }`, `Trigger::Action`, `Trigger::Change`, `next_pull` |
| Push with retries | `push(effect, ctx)` returning `Done`, `AlreadyApplied`, `RetryAfter`, `Rejected` |
| Idempotency | The effect id, sent again after an interrupted push |
| Sign-in and offline | `status()`, `SyncError::NeedsSignIn`, `SyncError::Offline` (pauses without using an attempt) |

So there's no `Provider` trait beside it. What's added:

```text
ar-linear   wire types for Linear's GraphQL, the queries and mutations, LinearConnector
ar-github   wire types for GitHub's API, GithubConnector
ar-tasks::hosted   the neutral side, written once:
    Host, Remote, Capabilities
    Pulled { tickets, comments, people, projects, documents, labels, reviews, ... }
    HostedAction::Store(Pulled)      one action that upserts and reconciles
    effect payloads and their kinds
```

The provider crates are GPUI-free and depend on `ar-data` and `ar-tasks`, as `ar-tools` does. A
connector's `pull` fetches, translates the provider's JSON into `Pulled` values and returns
`HostedAction::Store`. It never writes an entity itself. The rules that matter (how a remote value
meets a pending local edit, how a status maps, who the assignee is) live in `ar_tasks::hosted` and
are tested there without a network. Each connector is tested against recorded responses under
`tests/fixtures/`, as the agent adapters are.

What a host can do is data, not `match` arms in the UI:

```rust
pub struct Capabilities {
    pub tickets: bool, pub projects: bool, pub documents: bool, pub people: bool, pub reviews: bool,
    pub create: bool,        // new items can be made there
    pub publish: bool,       // a local item can be moved there
}
// Linear: tickets, projects, documents, people, create, publish
// Github: reviews, people, create, publish
```

### Connections

A `connection` entity is one account on one host:

```rust
pub struct Connection {
    pub id: String,                 // "linear", "github": one per host for now
    pub host: Host,
    pub viewer: Option<Account>,    // who the token is: the Linear user, the GitHub login
    pub scope: Scope,               // Linear: team ids. GitHub: repos on or off, which pull requests
    pub states: BTreeMap<String, StateMap>,   // per Linear team (section 3)
    pub on: bool,
}
```

The id is in every `Remote`, so a second account on the same host later (two Linear workspaces) is
more rows, not a new model. The first build allows one per host. The token is never in the entity:
it's a keyring item (section 7), and the connector reports `NeedsSignIn` without one.

The connector's name is the connection's id, so `Reader::connector_states` gives each connection's
status with nothing added.

### HTTP

Through `curl`, as everywhere else in the app, with the request and its `Authorization` header
given on standard input (`curl --config -`), so the token is never in an argument list, as
`ar-voice` does with the OpenAI key. Both APIs are JSON over HTTPS with `serde_json`, which we
have. Linear's GraphQL and GitHub's are query strings we write by hand, as
[`ar-profiles`'s](../crates/ar-profiles/src/github.rs) commit lookup already does. No new
dependency. A GraphQL client crate would add code generation and an async runtime for a few dozen
fixed queries.

GitHub calls go straight to `api.github.com` with the token (section 7), not through `gh api`: one
code path whether the token came from `gh` or was entered.

### Pull

**Polling, not webhooks.** A desktop app has no address a provider can call. Webhooks would need a
relay service of ours, which is a product of its own. Polling at these rates is well inside both
providers' limits for one user.

| What | When |
| --- | --- |
| Items changed since the cursor (issues, comments, projects, documents; pull requests) | Every 60 s while connected |
| Reference data (Linear teams, workflow states, labels, users; GitHub repo and viewer) | At start and every 15 min |
| The hosted item on screen | Every 15 s while it's open, as the git connector does for a review on screen |
| Now | After the connector's own push (`Trigger::Action`), when a hosted item opens (a `host_refresh_request` entity, as `git_request` works), when the window is focused after 5 minutes away, and Sync now in Settings |

Both connectors read the rate-limit headers of each response and return `RetryAfter` or lengthen
their next pull when little is left.

**Gradual.** A sync is many small, spaced requests, never a few big ones. Every request of a
connector goes through one `ar_http::pace::Pacer` (free of any one provider, so the GitHub
connector uses it as is): a minimum gap between requests (400 ms for Linear), one in flight at a
time, a longer gap when the `X-RateLimit-*` headers (Linear's `-Requests-` and `-Complexity-`,
GitHub's plain ones) say under a tenth is left, a hold until the reset when none is, and on a 429
or a `RATELIMITED` body a hold of `Retry-After` (else 30 s, doubling to 15 min) with jitter. The
pacer sleeps, so it's only called on the connector's worker, never the UI thread. A failed pull
stores nothing and leaves the cursor, so the next one resumes from the page it was at. Every
query is kept to a quarter of Linear's 10,000-point complexity cap (a test applies its formula to
each): 25 issues a page without their comments, which are read apart (100 a page, all pages, for
the issues just imported), and the workflow states apart from the teams. A reply with `errors` in
it is a failure, even with `data`, and nothing of it is stored.

**Initial import.** A pull with no cursor pages through everything in scope, oldest update first,
100 items a page. Each page is one `HostedAction::Store` and then the cursor moves, so stopping the
app midway loses at most a page, and that page is fetched again. Storing is an upsert by
`remote.id`, so a page pulled twice changes nothing: that's the "replayable" the engine asks for.
How far back the import goes is an open question (question 1).

**Cursors.** The connector's cursor is one JSON value with a part per resource:

```json
{ "issues":   { "updated_after": "2026-12-11T10:02:11Z", "page": null },
  "comments": { "updated_after": "…" }, "projects": { "…": "…" }, "documents": { "…": "…" },
  "reference_at": 1765447331 }
```

- Linear: `issues(filter: { team: { id: { in: […] } }, updatedAt: { gt: $after } }, orderBy: updatedAt)`
  and the same for comments, projects and documents. `updated_after` is the newest `updatedAt`
  stored, and the next pull asks from one second before it; the overlap is harmless because
  storing is an upsert.
- GitHub: per repo, `GET /repos/{owner}/{repo}/pulls?state=all&sort=updated&direction=desc` with
  the ETag from last time. A `304` costs nothing against the rate limit and means no pull request
  in that repo changed. On a `200`, the ones updated since the cursor are read in full with one
  GraphQL query each (reviews, review threads with their comments, issue comments, merge state).
  The cursor keeps each repo's ETag and newest `updated_at`.
- Deletions and things that left the scope: Linear's `archivedAt` and `trashed` come with the
  issue; a closed or merged pull request is still listed. An item the provider no longer returns
  at all (deleted for good, access lost) is found by the 15-minute pass, which checks the open
  hosted items' ids in one batched query; missing ones are archived locally with a history entry,
  never deleted.

### Push

A local change to a hosted item is applied locally first, in the same action as always. That
action also queues the effect, so the two commit together.

| Connector | Effect kind | Queued by |
| --- | --- | --- |
| `linear` | `issue.update` (one field each: title, description, state, assignee, priority, labels, project, parent) | `Op::Edit`, `Op::SetStatus`, `Op::Assign`, … on a ticket with a Linear `remote`, through `Tx::sync_field_effect` |
| `linear` | `issue.create` | Creating in Linear, or moving a local ticket there |
| `linear` | `comment.create`, `comment.update` | `Op::Comment` by the operator, and `Op::CommentForOperator` by a bot or agent (`Change::Comment.for_operator`); a bot's or agent's plain comment queues nothing. An edit follows the comment's own `remote` |
| `linear` | `project.create`, `project.update` (one field each), `document.create`, `document.update` | Project and document ops |
| `linear` | `project_update.post`, `project_update.edit`, `project_update.delete` (`projectUpdateCreate`, `projectUpdateUpdate`, `projectUpdateDelete`) | `ProjectUpdateAction`, on a hosted project's update (AH-247; local for now) |
| `github` | `pr.comment` | A comment in the Overview box (`ReviewChange::Comment`) by the operator, or by a bot or agent with `for_operator` |
| `github` | `pr.review` | A submitted round: the verdict, the summary, the threads it starts and its replies |
| `github` | `pr.thread.reply`, `pr.thread.resolve`, `pr.thread.unresolve` | `Op::ReviewComment` by the operator, or by a bot or agent with `for_operator` (`Op::ForOperator`); a bot's resolve without it is refused |
| `github` | `pr.merge`, `pr.close` | Merge and Close, operator only |
| `github` | `pr.update` (title, description) | Edits (not built yet) |
| `github` | `pr.create` | Publishing a local review (section 6) |

A payload names the item and the field and carries the value. It never carries a token.

**Field edits use `sync_field_effect`**, one effect per field, so a pull can retire each on its
own. Two edits to the same field before the first went out: the worker sends them in order, and
the last one stands.

**Retries** are the engine's: backoff with jitter, six attempts, then the effect stays `failed`.
The connector returns `Rejected` for what will never work (a validation error, a missing
permission, a state the provider refuses) so those fail at once. A failed effect is told once as a
toast, "Couldn't update WW-9514 in Linear: …" with Retry, and is listed in Settings → Integrations
until retried or discarded. Discarding puts the field back to the edit's `was`.

**Sending twice.** The engine may send an effect again after an interrupted push.

- Linear's create mutations take the new object's `id` from the client. The connector derives a
  UUID from the effect id, so a second send of the same create fails as a duplicate, which it
  reports as `AlreadyApplied`. Updates set a field to a value and are safe to repeat.
- GitHub has no such key. Creates (a comment, a review, a pull request) end their body with a
  hidden marker, `<!-- agent-hub:<nonce> -->`, where the nonce is a uuid made when the effect is
  queued and kept in its payload (the effect id isn't known inside the transaction). Effects carry
  no attempts count, so the connector looks for the marker on that pull request before every send
  and answers `AlreadyApplied` if it's there; a half-sent pending review of ours is deleted and
  redone. Merge, close and resolve check the current state first, in one GraphQL `PullState` query
  that also says which merge methods the repo allows (squash, else merge commit, else rebase).

**Conflicts: last writer wins per field, and the remote's clock decides.** The case is a local
edit still in the outbox when a pull finds the same field changed remotely. The remote value wins,
the queued edit is retired, and an `OverrideNote` is written: that's `reconcile_remote_field` as
built, and the rule architecture.md already states ("Remote wins for remote-owned fields, and the
user is shown when that overrides a local change"). The app follows `overridden` entities and
shows each as a toast: "Linear changed WW-9514's status to Done. Your change to In review wasn't
sent." Fields don't block each other: a title edited here and a status changed there both stand.

Per field is enough for everything but long text. For a ticket's description the whole field is
the unit, and the overridden text is in the ticket's history. For a document, a remote change is
stored as a new `DocVersion` and a local edit is one too, so both stay in the document's history
whichever is current. We don't merge text.

### A Linear issue, end to end

1. **Pull.** The 60 s pull asks for issues updated since the cursor. `WW-9514` comes back with its
   state, assignee, labels, project and `updatedAt`.
2. `ar-linear` translates it to a `PulledTicket` (host, id, key, URL, team, title, description,
   state id, assignee's Linear id, …) and returns `HostedAction::Store`.
3. **Store.** The action finds the row through `entities_by_remote` or takes the next hosted id.
   It maps the state through the team's `StateMap`, the assignee through `Person.accounts`, and
   writes the `Task`, its `remote` and a history entry for what changed, as
   `Actor::Connector`. The cursor moves.
4. The board follows tasks through its `Live` query and shows it, with the Linear chip.
5. **Local edit.** Ralph drags it to In development. `Op::SetStatus` sets the status and, because
   the ticket has a Linear `remote`, calls `sync_field_effect("linear", "issue.update", {issue,
   field: "state", value: <state id from the StateMap>, was: <the state id it had>}, RemoteField(task, "status"), …)`. One
   transaction; the board shows it at once.
6. **Push.** The worker takes the effect and sends `issueUpdate(id, { stateId })`. On success it
   acks the effect (`Outcome::Done`).
7. **Conflict.** If a teammate moved it to Done before step 6 ran and the pull came first: the
   pulled state differs from the edit's `was`, so the action stores Done, reconciles the field (the
   queued edit becomes `overridden`) and the toast says so.
8. **Local work.** Ralph assigns it to Claude. That sets `agent`, which is local only (section 5):
   no effect is queued and Linear's assignee doesn't change.

### A GitHub pull request, end to end

1. **Pull.** The repo's list answers `200` with a new ETag; `#123` was updated. One GraphQL query
   reads it: title, body, author, base and head refs with their commit ids, state, requested
   reviewers, reviews, review threads with comments, issue comments, mergeability.
2. `ar-github` translates it to a `PulledReview` and returns `HostedAction::Store`.
3. **Store.** The action finds or makes the `CodeReview`, links its ticket (section 3), maps
   reviews to timeline rounds and review threads to `CommentThread`s by their `RemoteId`, and
   writes a `review_git_request` naming the pull request's refs.
4. **Git.** The git connector fetches the head and base commits into the app's own refs
   (`refs/agent-hub/reviews/<id>/head` and `/base`; question 5) and reads the review as it reads
   any other: files, stats, blob ids, conflicts. From here the review screen doesn't know the
   review is hosted.
5. **Review.** Ralph comments on two lines and presses Request changes · 2. The round is stored
   locally at once (`ReviewChange::Submitted`), and a `pr.review` effect is queued with the event
   `REQUEST_CHANGES` and the two comments (path, line, side).
6. **Push.** The connector creates the review. It stores the review's and each thread's `RemoteId`
   with the ack, so the next pull recognises them instead of adding them again.
7. **Reply and resolve.** The author replies on GitHub: the next pull appends a `ThreadComment` to
   that thread. Ralph resolves it: `pr.thread.resolve`.
8. **Merge.** Merge queues `pr.merge`. The pull that follows sees it merged and applies
   `Op::ReviewMerged` with the merge commit, which finishes the linked ticket as a local merge
   does.

## 3. Mapping

### Linear

| Linear | Ours | Notes |
| --- | --- | --- |
| Issue | `Task` | `remote.scope` is its team |
| Identifier, id, URL | `remote.key`, `remote.id`, `remote.url` | Earlier identifiers become `aliases` |
| Title, description | `title`, `purpose` | Markdown both sides |
| Workflow state | `status`, through the team's `StateMap` | Below |
| Assignee | `assignee`: the person whose `accounts.linear.id` matches | Section 5 |
| Delegate (Linear's agent field) | Not synced | Our `delegate` is local (section 5) |
| Subscribers | `watchers` | People only |
| Creator | `created_by` | A new `Actor::Person { id }`; today's actors are all ours |
| Priority | `priority`: 1 urgent, 2 high, 3 normal, 4 low, 0 (none) normal | Never pushed unless edited here, so "none" survives a round trip |
| Labels | `labels: Vec<LabelId>` on the ticket; a `label` entity (name, colour, `remote`) | New. Local tickets get labels too |
| Parent, sub-issues | `parent` | Both must be in the store |
| Relations: blocks / blocked by | `blocked_by` | "Related" and "duplicate" aren't mapped |
| Comment | A history entry, `Change::Comment`, with its `RemoteId` | Threaded replies in Linear arrive flat, in time order, quoting nothing |
| Project | `Project` (section 4), and the ticket's `project` | |
| ProjectUpdate | `ProjectUpdate` (section 4) | `body` ↔ `body` (Markdown), `health` (`onTrack`/`atRisk`/`offTrack`) ↔ `health` (`on_track`/`at_risk`/`off_track`), `user` ↔ `author`, `createdAt` ↔ `created`, `editedAt` ↔ `edited`; gets a `remote`. Synced in AH-247 |
| Document | `Document` | Below |
| Team | `remote.scope`, and a `team` entity (id, key, name, states) kept as reference data | Not a thing in our UI beyond the filter and the create choice |
| User | `Person` | Section 5 |
| Archived, trashed | Archived locally (the ticket's `deleted`, restorable) | |

**States.** Linear's states belong to a team and have a type: triage, backlog, unstarted, started,
completed, canceled. A `StateMap` holds both directions for one team:

- **In** (state id → our status), filled by type when the team is first seen: backlog and triage →
  Backlog, unstarted → To do, started → In development, completed → Done, canceled → Cancelled. A
  started state whose name contains "review" → In review.
- **Out** (our status → a state id, or nothing): the first state of the matching type, by Linear's
  order. In review → the state the "review" rule found, or nothing. Blocked → nothing.

"Nothing" means the status is set locally and not sent: the ticket is Blocked here and stays where
it was in Linear, and a later state change there moves it on here. That fits Blocked, which is
about waiting on an answer in our app. Settings shows the map per team, each row a picker
(question 3 is whether Ralph wants it this way).

The ticket also keeps the state's own name and colour (`remote_state`), shown on hover over its
status, so "QA" and "In progress" aren't indistinguishable when both map to In development.

**Documents.** A Linear document has a title, Markdown content, and a project (or initiative) it
belongs to. It becomes a `Document` with a `remote`. Its place in our library: a top folder named
for the host, "Linear", with a folder per project, kept by the sync (renamed with the project, and
read-only as a structure: a hosted document isn't moved out of it). A remote content change is a
new `DocVersion` by the person who made it; saving here makes a version and queues
`document.update`.

**Doesn't map**

| Linear | What we do |
| --- | --- |
| Cycles, estimates, due dates, milestones, SLAs, customer requests, initiatives | Not stored. The host chip opens the issue in Linear, where they are |
| Triage | Arrives as Backlog; the state's own name shows on hover |
| Reactions, comment threads' nesting, comment resolution | Dropped; replies arrive as plain comments |
| Attachments and embedded images | Links in the text keep working (they point at Linear); nothing is copied in |
| Issue templates, recurring issues, views, favourites | Not stored |
| Project milestones, roadmap | Not stored |
| "Related" and "duplicate" relations | Not stored |
| Our side: `agent`, `delegate`, `strongest`, `ran`, plans, attached threads, files, Blocked | Local only; never sent |

### GitHub

| GitHub | Ours | Notes |
| --- | --- | --- |
| Pull request | `CodeReview` | `remote.scope` is `owner/name`; `repo` is the local folder whose origin that is |
| Number, node id, URL | `remote.key` (`<repo>#<n>`), `remote.id`, `remote.url` | |
| Title, body | `title`, the request's `summary` | |
| Author | `requester`: a person, through `accounts.github` | A new `Actor::Person` here too |
| Base ← head | The review's branch pair | The base is the local branch of that name, as today |
| Requested reviewers | `reviewers` | Teams as reviewers aren't mapped |
| Open / closed / merged | `ReviewStatus` and `merged` | |
| Draft | Open, `waiting_on: Author` | Shown in the detail line as "Draft"; no new state |
| Review (approve, request changes, comment) | A `ReviewChange::Submitted` round with `Verdict::Approved`, `ChangesRequested`, `Commented` | Its body is the round's comment, its comments the round's threads |
| Review thread | `CommentThread` | `path`, `line`, `end_line`, sides map one to one; `isResolved` → `resolved`, `isOutdated` → `outdated` |
| Review comment | `ThreadComment` | |
| Issue comment on the pull request | `ReviewChange::Comment` | The Overview's comments |
| Commits | The snapshot's commits | From git, after the fetch |
| Merge | `Op::ReviewMerged` with the merge commit | Squash when the repo allows it, else the repo's default |
| Mergeable / conflicts | `ReviewGit::conflicts` | Ours, from `git merge-tree`, as today |
| Checks | One rolled-up state on the review (`checks`: passing, failing, running, none) | An icon in the review's header that opens the checks on GitHub |

**Whom it waits on** follows from GitHub's data: a review requested from the viewer, or the
viewer's own pull request with changes requested → the operator's side. That's what puts it under
"Waiting on you" in the Reviews screen.

**The ticket of a pull request**, first match:

1. Its head branch is the branch of a ticket's executing thread, or the head of that ticket's
   local review. That review *becomes* the hosted one (a ticket has one open review).
2. The head branch or the title contains a key of a ticket in the store: `AH-123`, or a Linear
   identifier (`WW-9514`, also as Linear writes it in branch names, `ww-9514-…`).
3. Neither: `ReviewOn::Unlinked`, a third variant. The review has no ticket; Link to ticket on
   its page sets one.

A linked pull request drives its ticket as a local review does: opened → In review, changes
requested → In development, merged → Done. For a Linear ticket that status change then goes out
through the `linear` connector like any other. The two connectors never talk to each other.

**Doesn't map**

| GitHub | What we do |
| --- | --- |
| Labels, milestones, Projects, assignees on a pull request | Not stored |
| Reactions | Dropped |
| Suggested changes | Shown as the code block they are; no Apply |
| Individual check runs and their logs | Only the rolled-up state; the icon opens GitHub |
| Team reviewers, CODEOWNERS, required reviews, merge queue | Not stored. A merge GitHub refuses comes back as a toast with GitHub's reason |
| Pending (unsubmitted) reviews on GitHub | Ours stay local drafts (`review_draft`) until submitted; one started on github.com isn't visible here |
| Commit comments, discussions, issues | Out of scope: Ralph asked for pull requests |
| Our side: `Reviewer.note`, reviewed marks, a round's `Chose` items | Local only |

## 4. Repos and projects

### Repo folders

A repo folder is `repo` in tickets, reviews, thread references and tools. Workspace state, settings,
catalog entries and reviewed marks use the same terminology. Startup data migrations upgrade older
rows and saved filters. Repo hashes and the folders named by them stay the same.

### Projects

```rust
pub struct Project {
    pub id: ProjectId,                 // "p3"; shown as its name
    pub name: String,
    pub description: String,
    pub lead: Option<Party>,
    pub status: ProjectStatus,         // Backlog, Planned, Started, Paused, Completed, Cancelled: Linear's
    pub start: Option<Date>, pub target: Option<Date>,
    pub remote: Option<Remote>,
    pub created: i64, pub updated: i64, pub archived: bool,
}
```

A ticket has `project: Option<ProjectId>`, one at most, as in Linear. A project's page is its
fields and its tickets (the board's query with a project filter). Changes go through
`ProjectAction`s; a hosted project's edits queue `project.update` per field, exactly as tickets do.

Local or hosted is only the `remote`. Linear's status (a workspace entity with a type, which ours
map to: the first status of the type, by position, is what is sent), lead, dates and name map one to
one. Our `description` is Linear's `content` (Markdown): a pull takes its short `description` summary
when the content is empty, and a push sets only `content`, so the summary is never overwritten. A
Linear project spans teams; ours keeps one team as its `remote.scope`, where it was made (a project
made here needs one: `projectCreate` requires `teamIds`).

Hosted projects take the next `P-n` from the same counter and are found by `remote.id` through the
`entities_by_remote` index. A name is unique among the projects of one host and connection; a local
project may share it with Linear's, and a tool's argument that names several is refused with their ids.

A project has updates ([`ar_tasks::project_updates`](../crates/ar-tasks/src/project_updates.rs)), as
Linear's `ProjectUpdate`: a Markdown `body`, a `health` (on track, at risk, off track), an `author`
(operator or a bot), `created` and `edited` (unset until it's first changed). Anyone may edit or delete
any update. The project's health is its latest update's; a project with none has none. A deleted
update is kept with when it was deleted (`deleted`). An update of a Linear project has a `remote` (its
id there) and syncs: `project_update.post` (`projectUpdateCreate`, with the client's id),
`project_update.edit` (`projectUpdateUpdate`, body and health apart), `project_update.delete`
(`projectUpdateArchive`; `projectUpdateDelete` is deprecated) and `project_update.restore`
(`projectUpdateUnarchive`). Restoring a delete that wasn't sent yet takes it out of the outbox and
sends nothing. An update by a bot or agent is sent under the connected account, as comments are. A
pull stores each update by its id, with the unsent-edit rule of every other field.

The pull reads projects after the team's issues (those accessible to a chosen team, a page at a time,
each page followed by its updates, then the changes by `updatedAt`); a project an issue is in that isn't
stored is asked for by id, and every 15 minutes those Linear no longer returns are archived. The push
sends `project.create` (the client's id, the team, name, content, lead, status and dates), and
`project.update` a field each (archiving is `projectDelete`, restoring `projectUnarchive`).
Project creation is queued before anything that names it (a ticket's `projectId`, its updates).
A bot leading a Linear project is the operator there, as a delegate is on a ticket: the connection's
account is sent as `leadId`, the bot stays the lead here, and a pull that still says that account keeps
the bot (any other lead replaces it); unsetting the lead here unsets it there.

Move to Linear… on a local project makes it in the chosen team, with its updates and the project of
its tickets that are in Linear already; its other local tickets stay where they are (move them to
Linear apart, and they keep their project).

A ticket's `project` is synced when the ticket and the project are on the same host. Putting a
local ticket into a Linear project, or a Linear ticket into a local one, is kept locally and not
sent (question 4).

Tools: `project_list`, `project_get`, `project_create` (`name`, `lead`, `status`, `target`,
`host`), `project_update`; `project_update_post`, `project_update_edit`, `project_update_list`,
`project_update_delete` for a project's updates; `project` on `task_create`, `task_update` and `task_list`.

## 5. People

- A teammate is a `person` entity: name, email, avatar and `accounts`. The Linear pull upserts the
  workspace's users; the GitHub pull upserts the authors, reviewers and commenters it meets.
- The same human on both hosts is one person when their emails match (Linear gives it; GitHub
  gives it when public). Otherwise they're two people until merged by hand in a later ticket; not
  part of this work.
- **The operator.** A connection's `viewer` is who the token belongs to. Its account is written to
  the `operator` person's `accounts`, so an issue assigned to Ralph in Linear is assigned to the
  operator here, lands in Kanban, and a review requested from his GitHub login is waiting on him.
- **Parties.** `Party::Person { id }` already covers teammates. `Assignee::Person` too. Bots and
  agents have no accounts on a host and never get one.

### Working a hosted ticket locally

A ticket already separates who it's assigned to (`assignee`, a party) from which agent works on it
(`agent`, an `AgentSpec`). On a hosted ticket:

| Field | Synced | Meaning |
| --- | --- | --- |
| `assignee` | Yes | Who has it in Linear: a person, or nobody |
| `agent` | No | The agent that works on it here, as today |
| `delegate: Option<Party>` (new) | No | The local party it's handed to: a bot, or the operator |

So "assign WW-9514 to Hubie" sets `delegate` to the bot, and "have Claude work on it" sets
`agent`. Linear still shows whoever is assigned there. The name is Linear's own: it calls handing
an issue to an agent *delegating* it while the assignee stays.

Rules that read the assignee to route work read "the party it works for" instead: the delegate if
set, else the assignee if it's the operator, else the operator. That's `Task::goes_to_assignee`,
the first reviewer (`Run::first_reviewer`), and the executing thread's participant
([`participants.rs`](../crates/ar-tasks/src/participants.rs)). Finished work on a teammate's
Linear ticket must not wait on a teammate who doesn't run this app.

A local ticket doesn't need `delegate`: its assignee can be a bot directly. The pickers show one
"Assignee" control; on a hosted ticket it lists teammates (sent) and, under a divider, bots
(local). `task_assign` takes `assignee: "bot:hubie"` on a hosted ticket and stores it as the
delegate.

## 6. Creating and moving

**New items are local** unless a host is chosen. The choice isn't remembered: the next one is
local again, as Ralph asked.

- New ticket: a host control beside Repo (Local, Linear), shown when a host with `create` is
  connected. Linear asks for the team. `task_create` gets `host` and `team`.
- New project: the same control. New document: Local, or Linear with the project it goes in.
- A pull request isn't created from nothing: it's a published review, below.

Creating on a host is local first: the item exists at once with `remote { host, id: None }` and an
`issue.create` effect. Until the provider answers it has no key and shows its host chip in the
loading state in the key's place; the ack fills `id`, `key` and `url`. If the create is rejected,
the toast offers Keep as local, which drops the unsent effects and clears `remote`.

*Built (ticket 6).* The client picks the issue's id (a UUID v4) and puts it in `remote.id` at create,
so `issueCreate` is idempotent: a lost answer is retried with the same id, and a duplicate answer is
settled by asking Linear for that id. The ack (`LinearEditAction::IssueCreated`) fills `key`, `url`
and the baseline. A pull that finds a ticket without a key doesn't count it as gone. The host control
(New ticket) is a chip beside Repo; `task_create` takes `host: "linear"` and `team` (id, key or name),
for bots and agents too. The create sends the title, description, status, priority, assignee and
parent; labels follow with ticket 7.

**Local → host, later: yes, one way.**

- **Move to Linear…** in a ticket's menu (team picker). Sets `remote`, queues `issue.create` with
  the title, description, status, priority and labels, then `comment.create` for the operator's
  comments and those a bot or agent posted for them (the others stay local). `AH-155` stays as an alias, so every link, branch name and bot memory that says
  `AH-155` still opens it. (Built: the row keeps its id and gains `remote` and the alias, which
  keeps every reference valid without a rename pass; Keep as local doesn't write a history entry.) Its history, plan, files and threads stay as
  they are, locally.
- **Publish as pull request** on a local review's page. Queues `pr.create` (base, head, title,
  summary). The branch has to be on the remote first: the git connector pushes the head branch to
  `origin`, which is new for the app and is done only on this explicit action (question 5). The
  review keeps its threads; the open ones are sent as one review.
- A local project moves to Linear the same way, with its Linear-capable tickets offered along.

**Host → local: not offered.** Unlinking would leave the same ticket in two places going separate
ways. Deleting a hosted item here archives it on the host (`issue.update` archived, `pr.close`),
after a confirm that names the host.

## 7. Auth and settings

Settings → Integrations is a list of services, one row each (`Kind::Integration` settings in
[`schema.rs`](../crates/ar-data/src/settings/schema.rs), so search finds them): the service's logo
(bundled SVGs, `ui::assets::host_icon`), its name and what it does. A service that isn't enabled has
an Enable button; an enabled one (`Connection.on`) says how it's doing in one muted line in place of
the description ("Synced just now · ada · GitHub CLI", "Needs sign-in", "Offline", or the error) and
has a Manage button. Both open the same dialog,
[`IntegrationDialog`](../src/ui/settings/integrations.rs), which follows the `Connection` and the
connector's state through a `Live` query and so only reads local data: it asks for the credentials
until the connector has verified them (the `Connection` has its `viewer`), then shows the service's
options by itself. Outcomes are toasts ("Connected to Linear", the host's refusal, "Disconnected
from GitHub"), and progress is a button's loading state: nothing on the page changes size. The MCP
servers stay under Agents, where sessions are configured; Integrations is for what syncs into the
store.

A new service is a `Host`, a `Kind::Integration` row in the schema, and its two parts of the dialog
(`credentials` and `options`, keyed by the host); the connector is the same provider model as
before.

**Linear**

- API key: asked in the dialog, kept as a keyring item (`kind: "linear-api-key"`), with the
  mode-0600 file fallback the MCP secrets have where there's no keyring. Connecting reads the
  viewer and the teams; a bad key is a toast and the dialog stays on the key. Manage has Change key.
- Teams: a checklist of the workspace's teams. None are on until picked, so connecting doesn't
  start importing a whole company.
- Statuses: per chosen team, the `StateMap` as rows of pickers, behind a disclosure; and the
  changes that couldn't be sent, with Retry and Discard.
- OAuth is later; a personal key is the user's own access and needs no app registration.

**GitHub**

- How to authorize, chosen in the dialog: the GitHub CLI (the token from `gh auth token` when `gh`
  is installed and signed in, read by the connector when it starts and again after a `401`, never
  stored), or a personal access token (keyring `kind: "github-token"`, with the scopes it needs
  named). A saved token wins over the CLI's; choosing the CLI forgets it. The method in use is
  `Connection.from_cli`, so nothing more is stored; Manage can switch either way.
- Pull requests: "Involving me" or "All open", per connection. Involving me is the default: those
  the viewer wrote, is asked to review, is assigned or is mentioned in. Closed ones are kept once
  seen and not searched for.
- Repos are not in Integrations: each repo's own settings (Repos → the repo → Settings) has a
  "Sync pull requests from GitHub" switch when its `origin` is on github.com. It's a `RepoSync`
  entity (`repo_sync`, the repo's folder as its id; no row means on) that `ConnectionAction::SetRepo`
  writes, and the GitHub pull and the review store read, so it outlasts a connection. Where GitHub
  isn't enabled, the repo's settings point to Settings → Integrations instead.

**Both** show Sync now and Disconnect in the dialog. Disconnect keeps the items already synced,
marked as no longer syncing (the chip dims; edits are refused with a tooltip saying why), until the
user removes them, and keeps what was chosen.

A token is never in an entity, an action, an effect's payload or a log line, per AGENTS.md.

## 8. UI

All within DESIGN.md: labels name things, no transient inline status text, outcomes as toasts,
disabled controls say why on hover.

- **Host as data.** `ReviewRow.host` and quick open's `Row.host` become `Option<Host>`, filled
  from `remote`. The strings "github.com" and "linear.app" go.
- **The mark.** A hosted item shows its host's logo, 14px, monochrome and tinted by the theme,
  from `assets/icons/hosts/` (as the agents' logos are; Lucide has no brand marks). No mark means
  local. On rows (board cards, lists, Reviews, Ctrl+P, hover cards) it sits before the key. On a
  ticket's, project's, document's or review's page it's a chip in the header: logo and key, and
  clicking it opens the item on its host. It replaces the muted " · github.com" in the Reviews
  row's detail line and the bordered text box in quick open.
- **Filters.** A Host field in the ticket filters (`FIELDS` in
  [`task_filters.rs`](../src/ui/task_filters.rs)): Local, Linear. Project, Label and Team fields
  beside it. The Reviews screen gets Host too.
- **Reviews screen (AH-236).** Pull requests are reviews in its three sections, sorted with the
  local ones. Nothing else changes: the row is the same row with a mark.
- **Review page.** The same page. Hosted differences: the header's chip, the checks icon, Merge
  goes to GitHub, and the author is a person with a face.
- **Ctrl+P (AH-237).** Hosted tickets, reviews and documents are in their tabs with their marks.
  Typing `WW-9514` or `#123` finds by remote key. It searches the local store only, as now.
- **Documents.** Linear documents under the "Linear" folder, edited in the same editor.
- **Projects.** A Projects entry in the rail: the list, and a project's page.
- **Sync status.** In Settings → Integrations. Outside it, only when it needs the user: one toast
  when a connection starts needing sign-in or fails, with Open settings.
- **Toasts.** A remote value replacing a local edit; a change that couldn't be sent (Retry); a
  create that was rejected (Keep as local); a merge GitHub refused, with its reason.
- **An item waiting to be sent** looks like any other. Only an item being created shows a loading
  mark, where its key will be.

## 9. Decisions (Ralph, Dec 11)

1. **First Linear import:** every open issue of the chosen teams, plus those closed in the last 90
   days; an older one is fetched when something refers to it. Everything changed after connecting
   syncs regardless.
2. **Agents' and bots' words:** on GitHub (Dec 15, AH-250) the same rule as Linear holds: a bot's
   or agent's `review_comment` or `review_answer` stays local unless the call has `for_operator:
   true`, and then goes as the operator, without a prefix, and shows here as "Posted to GitHub for
   you". Merge and close are the operator's alone. On Linear (Dec 15, AH-305) a bot is an extension of the operator, so what bots and agents do
   locally doesn't show there as their own activity: their comments stay in Agent Hub unless the
   operator asked for one to be posted. `task_comment` takes `for_operator: true` for that; the
   comment goes to Linear as the operator (the connection's key is theirs), and here it stays the
   bot's, marked "Posted to Linear for you". Its replies and edits follow its own `remote`. Status,
   priority, parent and the rest still push as the operator, and a bot assigned to a Linear ticket
   is its local `delegate` while Linear keeps the operator as assignee (section 5).
3. **Blocked and In review on a Linear ticket:** local statuses there, unless the team's map names
   a state for them.
4. **A ticket in a project of another host:** allowed, kept locally and not sent.
5. **Fetching and pushing:** fetch pull request commits into the app's own refs only
   (`refs/agent-hub/reviews/…`); push one head branch only on Publish as pull request.
6. **Merging a pull request:** through GitHub (squash where the repo allows); the local base moves
   when you pull.

## 10. Build tickets

In build order. Sizes: S about a day, M two or three, L about a week of agent work with review.
Each purpose is written to stand alone beside this document; the section numbers say where the
detail is.

### 1. Name repo folders consistently

- **Purpose.** Use `repo` for folders in the data model and tools. Upgrade stored rows, reviewed
  marks, settings and saved filters through startup data migrations.

### 2. Items have a host

- **Purpose.** Give tickets, documents and reviews the identity of section 1, with nothing syncing
  yet. Add `Host`, `Remote` and `RemoteId` in `ar-tasks`; `remote` on `Task` (replacing
  `external`), `Document` and `CodeReview`; `RemoteId` on comments, threads and rounds; `accounts`
  on `Person` (replacing `external`); the two migrations and the two indexes. Add the hosted id
  namespaces (`h42`, `q42`) with their counters, the entity's key (`AH-155` or the remote key),
  key lookup at the edge through `entities_by_remote_key`, and `aliases` on tickets. In the UI,
  `ReviewRow.host` and quick open's `Row.host` become `Option<Host>` filled from `remote`, the
  host mark and header chip of section 8 replace the text, and the ticket filters and the Reviews
  screen get a Host field. Tested with hosted fixtures written straight into the store.
- **Depends on.** 1.
- **Size.** L.

### 3. Connections and Settings → Integrations

- **Purpose.** Let the user connect Linear and GitHub, without syncing items yet (sections 2
  "Connections" and "HTTP", and 7). Add the `connection` entity and its actions, and make
  `Tab::Integrations` visible with a row per service (logo, name, description, Enable or Manage)
  and the dialog that sets each up and manages it: the Linear API key and the GitHub token in
  keyring items (GitHub also signs in with `gh auth token`, a choice in the dialog), the team
  checklist, the pull request scope, Sync now and Disconnect, and the per-repo switch in the
  repo's own settings (a `repo_sync` entity). Add the shared `curl` helper that takes the
  request and its `Authorization` header on standard input. Connecting reads the viewer and
  the teams or repos and reports a bad key or token as a toast. Register a `linear` and a `github`
  connector that only report their status.
- **Depends on.** 2.
- **Size.** M.

### 4. Linear pull: issues, comments and teammates

- **Built** (AH-242, corrected in AH-275: small paced queries, see "Pull"). Limits it keeps: an issue's
  20 subscribers and 20 relations come with it, its comments are read apart, all of them; an issue
  something refers to is fetched one level deep, and only for chosen teams. Pulled changes never notify,
  route work or start an agent. The read-only rule is in `permissions::admit` and the page controls, each
  marked `until AH-243 (ticket 5)`.
- **Purpose.** Linear issues of the chosen teams appear as tickets and stay current, read-only for
  now (sections 2 "Pull", 3 "Linear" and 5). Add the `ar-linear` crate (wire types, queries,
  recorded fixtures) and `ar_tasks::hosted` (`Pulled`, `HostedAction::Store`, upsert by
  `remote.id`). Pull teams, workflow states (building each team's default `StateMap`), users as
  people with the viewer mapped to the operator, issues and their comments: the initial import
  page by page, then every 60 s by `updatedAt`, reference data every 15 min, the item on screen
  every 15 s and on a `host_refresh_request`, and the pass that archives what Linear no longer
  returns. Map the fields of section 3's Linear table except labels, projects and documents. Edits
  to a hosted ticket are refused with a tooltip until ticket 5.
- **Depends on.** 3.
- **Size.** L.

### 5. Linear push: edits, comments and conflicts

- **Purpose.** Changes to a Linear ticket made here reach Linear, and a clash is settled per field
  (section 2 "Push", and section 1 "Telling a remote change from an unsent edit"). Ticket ops on a
  hosted ticket queue `issue.update` through `Tx::sync_field_effect`, one per field, with `was`;
  comments queue `comment.create` and `comment.update`. The connector sends them idempotently
  (creates with a UUID derived from the effect id), returns `Rejected` for what can't succeed and
  `RetryAfter` at a rate limit. The pull applies the three-case rule with the new `Tx` read of
  unsent edits. In the UI: the toast for an overridden edit, the toast with Retry for a failed
  one, the unsent changes in Manage Linear with Retry and Discard, and the per-team
  status map editor. Statuses the map sends nowhere stay local.
- **Depends on.** 4.
- **Size.** L.

### 6. Create in Linear, move to Linear, and delegates

- **Purpose.** Tickets can start in Linear or move there, and a Linear ticket can be worked on
  locally (sections 5 "Working a hosted ticket locally" and 6). Add the host and team choice to
  New ticket and `host`/`team` to `task_create`; `issue.create` with the item shown before Linear
  answers and Keep as local when it's rejected; Move to Linear… on a local ticket, which keeps its
  `AH-N` as an alias. Add `delegate` on tickets, make routing read "the party it works for"
  (`Task::goes_to_assignee`, `Run::first_reviewer`, the thread's participant), group the assignee
  picker into teammates and bots on a hosted ticket, and have `task_assign` store a bot there as
  the delegate. Deleting a hosted ticket archives it in Linear after a confirm.
- **Depends on.** 5.
- **Size.** M.
- **Built.** A bot on a Linear ticket is its `delegate` and Linear sees the operator as the
  assignee (`Task::works_for`); the delegate is never pushed. Still refused on a Linear ticket:
  blocked-by relations, a person as a watcher, and a local subtask under a Linear parent.

### 7. Labels

- **Purpose.** Tickets have labels, local and Linear (section 3). Add the `label` entity (name,
  colour, `remote`), `labels` on `Task`, the picker on the ticket page and in New ticket, the
  chips on rows, a Label filter, and `labels` on `task_create`, `task_update` and `task_list`.
  Pull Linear's labels as reference data and an issue's labels with it; push label edits as an
  `issue.update` field.
- **Depends on.** 5.
- **Size.** M.

### 8. Projects

- **Purpose.** Projects as in Linear, local only for now (section 4 "Projects"): the `Project`
  entity with name, description, lead, status and dates, changed through `ProjectAction`s;
  `project` on tickets; a Projects entry in the rail with the list and a project's page (its
  fields and its tickets); a Project filter; the tools `project_list`, `project_get`,
  `project_create`, `project_update`, and `project` on `task_create`, `task_update` and
  `task_list`.
- **Depends on.** 1.
- **Size.** L.

### 9. Linear projects

- **Purpose.** Linear's projects sync both ways and are interchangeable with local ones (section
  4). Pull projects and each issue's project; push project field edits (`project.update`) and a
  ticket's project; the host choice in New project (`project.create`); move a local project to
  Linear. A ticket in a project of another host keeps that locally and isn't sent.
- **Depends on.** 5 and 8.
- **Size.** M.

### 10. Linear documents

- **Purpose.** Linear's documents are in our Documents library (section 3 "Documents"). Pull them
  into a "Linear" folder with a folder per project that the sync keeps, each remote change a new
  `DocVersion` by its author; saving here queues `document.update`; New document can create in
  Linear (`document.create`) in a chosen project. A hosted document can't be moved out of its
  folder.
- **Depends on.** 5 and 9.
- **Size.** M.

### 11. GitHub pull: pull requests as reviews

- **Purpose.** Pull requests of the chosen repos appear as reviews on the Reviews screen and open
  in the review page, read-only for now (sections 2 "Pull" and 3 "GitHub"). Add the `ar-github`
  crate (wire types, recorded fixtures): the per-repo list with ETags, one GraphQL read per
  changed pull request, and `PulledReview` stored as a `CodeReview` with its rounds, threads,
  comments, state, whom it waits on and the rolled-up checks. Add `ReviewOn::Unlinked`, the
  linking to a ticket by branch then by key, and Link to ticket. Have the git connector fetch the
  head and base into `refs/agent-hub/reviews/<id>/` so the existing screen shows the diff. Upsert
  the people it meets, with the viewer as the operator. Honour the scope setting (involving me, or
  all open).
- **Depends on.** 3, and `ar_tasks::hosted` from 4.
- **Size.** L.

### 12. GitHub push: comments, reviews, resolve, merge

- **Purpose.** Reviewing a pull request here acts on GitHub (section 2 "Push"). Queue and send
  `pr.comment` for Overview comments, `pr.review` for a submitted round (verdict, summary, new
  threads, replies), `pr.thread.reply`, `pr.thread.resolve` and `pr.thread.unresolve`, `pr.merge`
  and `pr.close`, storing each created thing's `RemoteId` with the ack and checking for the hidden
  effect marker before sending again. Merge goes through GitHub (squash where allowed); a refusal
  is a toast with GitHub's reason. A linked ticket follows its pull request's state.
- **Built:** Dec 15. Differences from the plan: a GitHub review's pull refreshes through a
  `RefreshReview` entity written with each ack (no `github.sent` trigger); the Merge method comes
  from GraphQL, not REST; Close has its own button.
- **Depends on.** 11.
- **Size.** L.

### 13. Publish a review as a pull request

- **Purpose.** A local review can become a pull request (section 6). Publish as pull request on a
  local review's page pushes its head branch to `origin` through the git connector (only on this
  action), queues `pr.create` with the base, head, title and summary, sends its open threads as
  one review, and turns the same review into the hosted one, `CR-N` kept as an alias.
- **Depends on.** 12.
- **Size.** M.

Linear ships after 6 (tickets and teammates both ways), with 7, 9 and 10 completing what Ralph
listed. GitHub is 11 to 13 and can start once 3 is in, beside the Linear work, since the two
connectors share only `ar_tasks::hosted`.
