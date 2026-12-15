//! A thread's conversation as `thread_read` gives it to an agent: its
//! messages, numbered from the first, a page at a time or those matching a
//! query, with the places its sessions ended or its context was summarized.
//! Bots read their own this way, back past their sessions' rollovers.

use std::fmt::Write as _;

use ar_agents::delivery::Origin;
use ar_agents::transcript::Item;

/// The most of one message a page shows.
pub const MESSAGE_MOST: usize = 4000;
/// The most of a message's text a query's hit shows, around what matched.
pub const EXCERPT: usize = 300;
/// The most one answer holds, all messages together.
pub const ANSWER_MOST: usize = 24_000;

/// What to read of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    /// How many messages (or hits) at most, the newest.
    pub last: usize,
    /// Only messages numbered below this one, to page back.
    pub before: Option<usize>,
    /// Only messages holding each of its words, in any case.
    pub query: Option<String>,
}

/// One message, numbered from the conversation's first.
#[derive(Debug)]
struct Message {
    number: usize,
    who: &'static str,
    text: String,
    /// When its turn began (or its session ended), if known.
    at: Option<i64>,
    /// Which of the conversation's sessions it's in, from 0.
    session: usize,
}

#[derive(Debug)]
enum Entry {
    Message(Message),
    /// Where a session ended or the context was summarized.
    Mark(String),
}

/// The messages and marks of `items`; `own` when the reader's own conversation.
fn entries<'a>(items: impl IntoIterator<Item = &'a Item>, own: bool) -> Vec<Entry> {
    let (mut entries, mut session, mut turn_at) = (Vec::new(), 0, None);
    // Numbered once all are in.
    let message = |entries: &mut Vec<Entry>, who, text: &str, at, session| {
        entries.push(Entry::Message(Message { number: 0, who, text: text.trim().to_owned(), at, session }));
    };
    for item in items {
        match item {
            Item::User { text, origin, at, .. } => {
                turn_at = at.or(turn_at);
                let who = match origin {
                    Origin::User | Origin::Review | Origin::Quiet => "user",
                    Origin::Thread => "another thread",
                    Origin::Task | Origin::Worker | Origin::App | Origin::Handoff | Origin::ReviewRound => "Agent Hub",
                };
                message(&mut entries, who, text, turn_at, session);
            }
            Item::Agent { text, .. } if !text.trim().is_empty() => {
                message(&mut entries, if own { "you" } else { "agent" }, text, turn_at, session);
            }
            Item::Error { text, .. } => message(&mut entries, "error", text, turn_at, session),
            Item::Compacted { .. } => entries.push(Entry::Mark(if own {
                "— Your context was summarized here: your session went on from a summary of the above —".into()
            } else {
                "— The agent's context was summarized here —".into()
            })),
            Item::FreshSession { handoff, at, continued, .. } => {
                turn_at = at.or(turn_at);
                let when = at.and_then(time).map_or_default(|time| format!(" at {time}"));
                let whose = if own { "Your" } else { "The agent's" };
                entries.push(Entry::Mark(match continued {
                    // Another agent or model took the thread over, from the app's summary of the above.
                    Some(continued) => format!(
                        "— {} took over from {} here{when}: a session of its own, started from the handoff below —",
                        continued.with, continued.from
                    ),
                    None => format!(
                        "— {whose} session ended here{when}: a fresh one began, without the conversation above —"
                    ),
                }));
                session += 1;
                if let Some(handoff) = handoff {
                    message(&mut entries, "handoff to the fresh session", handoff, turn_at, session);
                }
            }
            _ => {}
        }
    }
    let numbers = entries.iter_mut().filter_map(|entry| match entry {
        Entry::Message(message) => Some(&mut message.number),
        Entry::Mark(_) => None,
    });
    for (number, place) in numbers.enumerate() {
        *place = number + 1;
    }
    entries
}

/// Unix seconds as the time of day in UTC.
fn time(seconds: i64) -> Option<String> {
    jiff::Timestamp::from_second(seconds).ok().map(|at| at.strftime("%Y-%m-%d %H:%M").to_string())
}

/// The conversation of `items` read as `read` asks, as text; `own` when
/// it's the reader's own.
pub fn read<'a>(items: impl IntoIterator<Item = &'a Item>, read: &Read, own: bool) -> String {
    let entries = entries(items, own);
    let messages: Vec<&Message> = entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Message(message) => Some(message),
            Entry::Mark(_) => None,
        })
        .collect();
    let Some(newest) = messages.last() else { return "No messages yet.".into() };
    let (total, current) = (messages.len(), newest.session);
    let before = read.before.unwrap_or(usize::MAX);
    let earlier = messages.iter().copied().filter(|message| message.number < before);
    match &read.query {
        Some(query) => hits(earlier, query, read.last, current),
        None => page(&entries, &earlier.collect::<Vec<_>>(), read.last, total, current),
    }
}

/// The newest `last` of `messages`, with the marks among them.
fn page(entries: &[Entry], messages: &[&Message], last: usize, total: usize, current: usize) -> String {
    let asked = &messages[messages.len().saturating_sub(last)..];
    // The newest that fit in one answer.
    let (mut shown, mut size) = (Vec::new(), 0);
    for message in asked.iter().rev() {
        let text = shortened(&message.text, MESSAGE_MOST);
        size += text.len();
        if size > ANSWER_MOST && !shown.is_empty() {
            break;
        }
        shown.push((message, text));
    }
    shown.reverse();
    let (Some((first, _)), Some((newest, _))) = (shown.first(), shown.last()) else {
        return format!("No messages before that: the conversation starts at #1, and has {total}.");
    };
    let (first, newest) = (first.number, newest.number);
    let mut out = format!("Messages #{first}–#{newest} of {total} (times in UTC, of when each turn began).");
    if shown.len() < asked.len() {
        let _ = write!(out, " Only the newest {} of the {} asked for fit.", shown.len(), asked.len());
    }
    if first > 1 {
        let _ = write!(out, " For earlier ones, give before {first}.");
    }
    if newest < total {
        let _ = write!(out, " {} later ones follow: give a larger before, or none for the newest.", total - newest);
    }
    if shown.iter().all(|(message, _)| message.session < current) {
        out.push_str(" These are from an earlier session.");
    }
    // The marks just before the first message shown, among them, and just after the newest.
    let mut texts = shown.into_iter().map(|(_, text)| text);
    let mut reached = false;
    let mut pending = Vec::new();
    for entry in entries {
        match entry {
            Entry::Mark(mark) => pending.push(mark),
            Entry::Message(message) if message.number < first => pending.clear(),
            Entry::Message(message) if message.number <= newest => {
                for mark in pending.drain(..) {
                    let _ = write!(out, "\n\n{mark}");
                }
                let text = texts.next().unwrap_or_default();
                let _ = write!(out, "\n\n{} {text}", heading(message, false));
                reached = message.number == newest;
            }
            Entry::Message(_) => break,
        }
    }
    if reached {
        for mark in pending {
            let _ = write!(out, "\n\n{mark}");
        }
    }
    out
}

/// The newest `last` of `messages` holding each word of `query`, each with
/// some of its text around what matched.
fn hits<'a>(messages: impl Iterator<Item = &'a Message>, query: &str, last: usize, current: usize) -> String {
    let words: Vec<Vec<char>> = query.split_whitespace().map(folded).collect();
    let found: Vec<(&Message, usize)> = messages
        .filter_map(|message| {
            let text = folded(&message.text);
            let at: Option<Vec<usize>> = words.iter().map(|word| find(&text, word)).collect();
            Some((message, at?.into_iter().min()?))
        })
        .collect();
    if found.is_empty() {
        return format!("No message holds \"{query}\".");
    }
    let asked = &found[found.len().saturating_sub(last)..];
    let (mut shown, mut size) = (Vec::new(), 0);
    for (message, at) in asked.iter().rev() {
        let line = format!("{} {}", heading(message, message.session < current), excerpt(&message.text, *at));
        size += line.len();
        if size > ANSWER_MOST && !shown.is_empty() {
            break;
        }
        shown.push(line);
    }
    shown.reverse();
    let mut out = match found.len() {
        1 => format!("1 message holds \"{query}\""),
        all if shown.len() == all => format!("{all} messages hold \"{query}\""),
        all => format!("{all} messages hold \"{query}\"; the newest {} of them", shown.len()),
    };
    out.push_str(
        " (times in UTC). To read around one, give its number plus a few as before, without query; to look \
         further back, give the oldest number here as before.",
    );
    for line in shown {
        let _ = write!(out, "\n\n{line}");
    }
    out
}

/// A message's number, who it's from and when.
fn heading(message: &Message, earlier: bool) -> String {
    let mut heading = format!("#{} [{}", message.number, message.who);
    if let Some(time) = message.at.and_then(time) {
        let _ = write!(heading, ", {time}");
    }
    if earlier {
        heading.push_str(", earlier session");
    }
    heading.push(']');
    heading
}

/// `text` with each character in lower case, one for one, to find words in any case.
fn folded(text: &str) -> Vec<char> {
    text.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

/// Where `word` first is in `text`, in characters.
fn find(text: &[char], word: &[char]) -> Option<usize> {
    if word.is_empty() {
        return Some(0);
    }
    text.windows(word.len()).position(|window| window == word)
}

/// About [`EXCERPT`] characters of `text` around character `at`, on one line.
fn excerpt(text: &str, at: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let start = at.saturating_sub(EXCERPT / 3);
    let end = (start + EXCERPT).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter().map(|&c| if c.is_whitespace() { ' ' } else { c }));
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// `text`, cut to `most` characters, saying so.
fn shortened(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((at, _)) => {
            let rest = text[at..].chars().count();
            format!("{}… [cut: {rest} more characters]", &text[..at])
        }
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str, at: Option<i64>) -> Item {
        Item::User {
            text: text.into(),
            attachments: Vec::new(),
            images: Vec::new(),
            rewind: None,
            origin: Origin::User,
            cards: Vec::new(),
            at,
        }
    }

    fn agent(text: &str) -> Item {
        Item::Agent { text: text.into(), at: None }
    }

    fn latest(last: usize) -> Read {
        Read { last, before: None, query: None }
    }

    /// A bot's conversation over two sessions: #1–#4 in the first (its
    /// context summarized after #3), then the handoff (#5) and #6–#7 in the
    /// fresh one.
    fn rolled_over() -> Vec<Item> {
        vec![
            user("Plan the release", Some(1_764_000_000)),
            agent("I'll split it in three tasks."),
            Item::Notice { text: "Stopped".into() },
            user("Use the blue theme", Some(1_764_003_600)),
            Item::Compacted { manual: false, tokens_before: None, tokens_after: None },
            agent("Noted: blue."),
            Item::FreshSession {
                bot: "Hubie".into(),
                handoff: Some("Release split in three.".into()),
                at: Some(1_764_090_000),
                continued: None,
            },
            user("Where are we?", Some(1_764_100_000)),
            agent("Two tasks left."),
        ]
    }

    #[test]
    fn a_page_numbers_the_messages_and_marks_where_sessions_ended() {
        let text = read(&rolled_over(), &latest(10), true);
        assert!(text.starts_with("Messages #1–#7 of 7 (times in UTC"), "{text}");
        assert!(
            text.contains("\n\n#1 [user, 2025-11-24 16:00] Plan the release\n\n#2 [you, 2025-11-24 16:00] I'll split"),
            "{text}"
        );
        let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what} in {text}"));
        let compacted = at("— Your context was summarized here");
        let ended = at("— Your session ended here at 2025-11-25 17:00: a fresh one began");
        assert!(at("#3 [user, 2025-11-24 17:00] Use the blue") < compacted, "{text}");
        assert!(compacted < at("#4 [you, 2025-11-24 17:00] Noted") && at("#4 [you") < ended, "{text}");
        assert!(ended < at("#5 [handoff to the fresh session, 2025-11-25 17:00] Release split in three."), "{text}");
        assert!(text.ends_with("#7 [you, 2025-11-25 19:46] Two tasks left."), "{text}");
        assert!(!text.contains("earlier session"), "{text}");
        // Another thread's reader sees its agent, not itself.
        let theirs = read(&rolled_over(), &latest(10), false);
        assert!(theirs.contains("#2 [agent, ") && theirs.contains("— The agent's session ended here"), "{theirs}");
        assert_eq!(read(&[], &latest(10), true), "No messages yet.");
    }

    #[test]
    fn where_another_agent_took_over_says_who_from_whom() {
        let items = [
            user("Write the notes", Some(1_764_000_000)),
            agent("Half done."),
            Item::FreshSession {
                bot: String::new(),
                handoff: Some("You're continuing work that Codex started.".into()),
                at: Some(1_764_090_000),
                continued: Some(ar_agents::transcript::Continued {
                    with: "Claude Opus".into(),
                    from: "Codex".into(),
                    reason: Some("Codex reached its usage limit".into()),
                }),
            },
            agent("Carrying on."),
        ];
        let text = read(&items, &latest(10), false);
        let mark = "— Claude Opus took over from Codex here at 2025-11-25 17:00: a session of its own, \
                    started from the handoff below —";
        assert!(text.contains(mark), "{text}");
        assert!(text.contains("#3 [handoff to the fresh session, 2025-11-25 17:00] You're continuing"), "{text}");
        assert!(!text.contains("session ended here"), "{text}");
    }

    #[test]
    fn pages_go_back_with_before() {
        let items = rolled_over();
        let newest = read(&items, &latest(2), true);
        assert!(newest.starts_with("Messages #6–#7 of 7"), "{newest}");
        assert!(newest.contains("For earlier ones, give before 6.") && !newest.contains("#5 "), "{newest}");
        assert!(!newest.contains("later ones") && !newest.contains("earlier session"), "{newest}");
        // The page before, from the earlier session, up to where it ended.
        let back = read(&items, &Read { last: 2, before: Some(5), query: None }, true);
        assert!(back.starts_with("Messages #3–#4 of 7"), "{back}");
        assert!(back.contains("3 later ones follow") && back.contains("These are from an earlier session."), "{back}");
        assert!(back.contains("summarized here"), "{back}");
        assert!(back.ends_with("a fresh one began, without the conversation above —"), "{back}");
        assert!(!back.contains("#5 ") && !back.contains("#2 "), "{back}");
        let first = read(&items, &Read { last: 5, before: Some(2), query: None }, true);
        assert!(first.starts_with("Messages #1–#1 of 7") && !first.contains("For earlier"), "{first}");
        assert!(!first.contains("summarized"), "{first}");
        let none = read(&items, &Read { last: 5, before: Some(1), query: None }, true);
        assert!(none.starts_with("No messages before that"), "{none}");
    }

    #[test]
    fn a_query_finds_messages_in_any_case_with_their_number_time_and_session() {
        let items = rolled_over();
        let ask = |query: &str, before| read(&items, &Read { last: 10, before, query: Some(query.into()) }, true);
        let blue = ask("BLUE", None);
        assert!(blue.starts_with("2 messages hold \"BLUE\""), "{blue}");
        assert!(blue.contains("\n\n#3 [user, 2025-11-24 17:00, earlier session] Use the blue theme"), "{blue}");
        assert!(blue.contains("\n\n#4 [you, 2025-11-24 17:00, earlier session] Noted: blue."), "{blue}");
        // Each word, anywhere in the message.
        assert!(ask("tasks two", None).contains("#7 [you, 2025-11-25 19:46] Two tasks left."));
        assert!(ask("release", None).contains("#5 [handoff to the fresh session"));
        assert_eq!(ask("green", None), "No message holds \"green\".");
        // Back past a hit.
        assert!(ask("blue", Some(4)).starts_with("1 message holds"));
        // A long message shows around the match.
        let long = format!("{} needle {}", "a ".repeat(400), "b ".repeat(400));
        let hit = read(&[user(&long, None)], &Read { last: 1, before: None, query: Some("needle".into()) }, true);
        let line = hit.lines().last().unwrap();
        assert!(line.starts_with("#1 [user] … a a") && line.contains("a  needle b") && line.ends_with(" b…"), "{line}");
        assert!(line.chars().count() < EXCERPT + 20, "{line}");
    }

    #[test]
    fn answers_stay_bounded_and_say_what_was_cut() {
        let long = "x".repeat(MESSAGE_MOST + 10);
        let text = read(&[user(&long, None)], &latest(1), true);
        assert!(text.ends_with("… [cut: 10 more characters]"), "{text}");
        let items: Vec<Item> = (0..20).map(|_| agent(&long)).collect();
        let text = read(&items, &latest(20), true);
        // Five of them, each cut and saying so, make the most of an answer.
        assert!(
            text.contains("Only the newest 5 of the 20 asked for fit. For earlier ones, give before 16."),
            "{text:.200}"
        );
        assert_eq!(text.matches("[cut: 10 more characters]").count(), 5);
        assert!(text.len() < ANSWER_MOST + 1000, "{}", text.len());
        let hits = read(&items, &Read { last: 20, before: None, query: Some("x".into()) }, true);
        assert!(hits.starts_with("20 messages hold \"x\""), "{}", &hits[..100]);
        assert!(hits.len() < ANSWER_MOST + 1000);
    }
}
