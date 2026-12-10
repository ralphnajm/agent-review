# Cards in messages

Agents and bots show tickets and reviews as cards by putting a fenced block with the language
`agent-hub-cards` in a message, holding one JSON object. The app draws the block as a widget
where it is in the message; the rest of the message stays Markdown. Sessions learn the format
from the app's session prompt (`CARDS_GUIDANCE` in `crates/ar-tools/src/mcp.rs`), which carries
one short example.

The parser, the binding to tickets and reviews and the actions' rules are GPUI-free, in
[`ar_tasks::widgets`](../crates/ar-tasks/src/widgets.rs); the chat draws them in
[`ui::chat::cards`](../src/ui/chat/cards.rs), a block plugin of the agent's Markdown.

## Data

Following [Local first](architecture.md#local-first):

- **Messages are stored as sent**, block and all, in the thread's transcript. Nothing about a
  card is stored apart from the message.
- **Cards bind to the local store when they're drawn.** A card naming a ticket (`AH-154`) or a
  review (`CR-12`) reads its title, status and review state from the tasks each time the message
  shows, not from what the agent wrote, so it stays right after the work moves on. An item
  naming a ticket but no review shows the ticket's review. A ticket or review that isn't there
  shows the agent's title, muted.
- **Actions are local operations or messages**, never calls to a provider: the same operations
  as the app's own buttons (moving a ticket into development, answering a review, sending a
  message as the operator).

## Format

```agent-hub-cards
{
  "kind": "work-items",
  "title": "Where things stand",
  "items": [
    {"ticket": "AH-154", "review": "CR-12",
     "facts": [{"label": "Preview", "value": "https://t154.example.com"}],
     "actions": [{"do": "approve"}, {"do": "open", "url": "https://t154.example.com", "label": "Try it"}]},
    {"ticket": "AH-160", "facts": [{"label": "Env", "value": "vault"}], "note": "not deployed",
     "actions": [{"do": "start"}]}
  ],
  "actions": [{"do": "reply", "label": "Start the rest", "message": "Start AH-160, AH-157 and AH-159"}],
  "fallback": "Optional Markdown for where cards can't show"
}
```

- `kind`: the widget. Only `work-items` exists; the parser and renderer take more kinds (a
  key/value summary, a choice list, a progress list) as new `Widget` variants.
- `items`: at least one. Each names a `ticket`, a `review`, or both, or else has a `title` of its
  own. `facts` are labelled values; a web address shows as a link. A fact with no value, or a
  dash (`—`), is left out: name a fact after what it holds ("Preview"), not a state. `note` is a short muted line. `actions`: up to 3, more are left out.
- `actions` on the list show below it.
- `fallback`: what shows where cards can't (see below). Without it, the app makes one.

### Actions

A fixed set; an action can't run anything the agent defines. On an item, an action acts on the
item's ticket or review unless it names its own (`ticket`, `review`). `label` is optional.

| `do` | Takes | What it does | Asks first |
|---|---|---|---|
| `open` | `url` (http or https), `thread`, `review` or `ticket` | opens it | no |
| `start` | a ticket | moves it into development, which starts its agent | no |
| `continue` | a ticket | has its agent go on in the thread working on it (or starts it) | no |
| `approve` | a review (or a ticket's) | approves it, as the review screen's Approve | yes |
| `request_changes` | a review (or a ticket's) | opens the review to say what to change | no |
| `reply` | `message` | sends the message to the agent as the operator | no |

An action that changed something shows as done ("Started", "Approved", "Sent") once clicked.
Where the store or the conversation says so, it shows done without being clicked, also after a
restart: a ticket that started, an approved review, a reply the operator already sent after
the message. An action that can't be taken (the ticket is gone, the review is closed) is
disabled, saying why.

## Where cards don't show

- A block that isn't valid JSON, or doesn't follow the format, shows as the code it is with a
  small note saying why it couldn't be shown; never as an error. A block still being written
  shows as code, without the note.
- A kind the app doesn't know shows its `fallback`, or else the code with a note.
- Exports (a thread mentioned in another, as a Markdown file) show each block as its fallback:
  the block's `fallback`, or a line an item (`- AH-154 · CR-12 · Preview: https://…`) with the
  replies it offers.
- Search, selection and copying read the same text.
