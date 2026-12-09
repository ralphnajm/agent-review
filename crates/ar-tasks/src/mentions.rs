//! Mentions in a ticket's comments: `@` and a party (the operator, or a bot)
//! asks them to respond. A comment keeps each as a Markdown link to the
//! party, `[@Hubie](ar-mention:bot/hubie)`, so it names them by id whatever
//! they're called later: the app shows the party's name now, and agents
//! read `@hubie` ([`plain`]). Whoever is mentioned hears of the comment and
//! is [asked](crate::model::Task::asked) until they comment; a ticket
//! [blocked](crate::model::Status::Blocked) waits on them.
//!
//! Agents and bots write mentions as plain text, `@hubie` or `@you`, which
//! [`resolve`] turns into links from the parties there are.

use std::ops::Range;

use crate::model::{OPERATOR, Party};

/// The scheme of a mention's link: `ar-mention:bot/hubie`, `ar-mention:person/operator`.
pub const SCHEME: &str = "ar-mention:";

/// A mention found in a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    /// The whole link, in bytes.
    pub range: Range<usize>,
    pub party: Party,
    /// What it was shown as when it was written, `@Hubie`.
    pub label: String,
}

/// Someone a comment can mention: the party, and the names they're found by
/// in plain text, the first being what they're shown as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mentionable {
    pub party: Party,
    pub names: Vec<String>,
}

impl Mentionable {
    /// The operator, found as `@you`, `@operator` and by `name` (and its first word).
    pub fn operator(name: Option<&str>) -> Self {
        let mut names = vec!["You".to_owned(), "operator".to_owned()];
        if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("you")) {
            names.push(name.to_owned());
            if let Some(first) = name.split_whitespace().next().filter(|first| *first != name) {
                names.push(first.to_owned());
            }
        }
        Self { party: Party::operator(), names }
    }

    /// A bot, found by its name and its id.
    pub fn bot(id: &str, name: &str) -> Self {
        let mut names = vec![name.trim().to_owned()];
        if !id.eq_ignore_ascii_case(name.trim()) {
            names.push(id.to_owned());
        }
        Self { party: Party::Bot { id: id.to_owned() }, names }
    }

    /// What it's shown as.
    pub fn name(&self) -> &str {
        self.names.first().map_or("", String::as_str)
    }
}

/// The link's target for `party`.
pub fn url(party: &Party) -> String {
    match party {
        Party::Person { id } => format!("{SCHEME}person/{id}"),
        Party::Bot { id } => format!("{SCHEME}bot/{id}"),
    }
}

/// The party a mention's link points at.
pub fn party_of(url: &str) -> Option<Party> {
    let (kind, id) = url.strip_prefix(SCHEME)?.split_once('/')?;
    if id.is_empty() || id.contains(['(', ')', ' ']) {
        return None;
    }
    match kind {
        "person" => Some(Party::Person { id: id.to_owned() }),
        "bot" => Some(Party::Bot { id: id.to_owned() }),
        _ => None,
    }
}

/// The mention of `party`, shown as `@name`.
pub fn link(party: &Party, name: &str) -> String {
    let name: String = name.chars().filter(|c| !matches!(c, '[' | ']' | '\n')).collect();
    format!("[@{}]({})", name.trim(), url(party))
}

/// The mentions in `text`, in order; none inside code.
pub fn find(text: &str) -> Vec<Mention> {
    let code = crate::files::code_ranges(text);
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("[@").map(|at| from + at) {
        from = at + 2;
        let Some(close) = text[from..].find(']').map(|close| from + close) else { break };
        let label = &text[at + 1..close];
        if label.contains(['[', '\n']) || !text[close..].starts_with("](") {
            continue;
        }
        let target = close + 2;
        let Some(end) = text[target..].find(')').map(|end| target + end) else { break };
        let Some(party) = party_of(&text[target..end]) else { continue };
        if code.iter().any(|range| range.contains(&at)) {
            continue;
        }
        found.push(Mention { range: at..end + 1, party, label: label.to_owned() });
        from = end + 1;
    }
    found
}

/// The parties `text` mentions, each once, in the order they first are.
pub fn parties(text: &str) -> Vec<Party> {
    let mut parties: Vec<Party> = Vec::new();
    for mention in find(text) {
        if !parties.contains(&mention.party) {
            parties.push(mention.party);
        }
    }
    parties
}

/// `text` with its plain `@name` mentions of `mentionable` parties made
/// links: an `@` that starts a word, outside code and links, followed by one
/// of a party's names (ignoring case, the longest that fits) and no more of
/// the word. Others stay as they are.
pub fn resolve(text: &str, mentionable: &[Mentionable]) -> String {
    let code = crate::files::code_ranges(text);
    let mut resolved = String::with_capacity(text.len());
    let mut copied = 0;
    for (at, _) in text.match_indices('@') {
        if at < copied || code.iter().any(|range| range.contains(&at)) {
            continue;
        }
        if text[..at].chars().next_back().is_some_and(|c| !(c.is_whitespace() || matches!(c, '(' | '"' | '\''))) {
            continue;
        }
        let after = &text[at + 1..];
        let best = mentionable
            .iter()
            .flat_map(|party| party.names.iter().map(move |name| (party, name)))
            .filter(|(_, name)| !name.is_empty() && starts_with_word(after, name))
            .max_by_key(|(_, name)| name.len());
        let Some((party, name)) = best else { continue };
        resolved.push_str(&text[copied..at]);
        resolved.push_str(&link(&party.party, party.name()));
        copied = at + 1 + name.len();
    }
    resolved.push_str(&text[copied..]);
    resolved
}

/// Whether `text` starts with `name`, ignoring case, as a whole word.
fn starts_with_word(text: &str, name: &str) -> bool {
    let Some(head) = text.get(..name.len()) else { return false };
    head.eq_ignore_ascii_case(name)
        && text[name.len()..].chars().next().is_none_or(|next| !(next.is_alphanumeric() || matches!(next, '_' | '-')))
}

/// How agents read `party` mentioned: `@operator`, or a bot by its id, `@hubie`.
pub fn plain_name(party: &Party) -> String {
    match party {
        Party::Person { id } if id == OPERATOR => "@operator".to_owned(),
        Party::Person { id } | Party::Bot { id } => format!("@{id}"),
    }
}

/// `text` with its mentions as agents read and write them ([`plain_name`]).
pub fn plain(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut copied = 0;
    for mention in find(text) {
        plain.push_str(&text[copied..mention.range.start]);
        plain.push_str(&plain_name(&mention.party));
        copied = mention.range.end;
    }
    plain.push_str(&text[copied..]);
    plain
}

/// `parties` as agents read them: `@hubie and @operator`.
pub fn plain_list(parties: &[Party]) -> String {
    let names: Vec<String> = parties.iter().map(plain_name).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// How to write a mention, for an agent whose text had none: the parties
/// there are, as it can name them.
pub fn how_to_mention(mentionable: &[Mentionable]) -> String {
    let mut names = vec!["@you (the operator)".to_owned()];
    names.extend(mentionable.iter().filter(|party| matches!(party.party, Party::Bot { .. })).map(|party| {
        let id = match &party.party {
            Party::Bot { id } | Party::Person { id } => id,
        };
        if party.name().eq_ignore_ascii_case(id) { format!("@{id}") } else { format!("@{id} ({})", party.name()) }
    }));
    format!("Mention whom it waits on with @ and their name in the comment: {}.", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hubie() -> Party {
        Party::Bot { id: "hubie".into() }
    }

    fn everyone() -> Vec<Mentionable> {
        vec![
            Mentionable::operator(Some("Ralph Najem")),
            Mentionable::bot("hubie", "Hubie"),
            Mentionable::bot("code-review", "Code Review"),
        ]
    }

    #[test]
    fn plain_mentions_become_links_by_name_or_id() {
        let text = "@hubie, can you check? Ask @Ralph or @you and @Code Review. mail a@hubie.com `@hubie` @hubie2";
        let resolved = resolve(text, &everyone());
        assert_eq!(
            resolved,
            "[@Hubie](ar-mention:bot/hubie), can you check? Ask [@You](ar-mention:person/operator) or \
             [@You](ar-mention:person/operator) and [@Code Review](ar-mention:bot/code-review). mail a@hubie.com \
             `@hubie` @hubie2"
        );
        assert_eq!(parties(&resolved), [hubie(), Party::operator(), Party::Bot { id: "code-review".into() }]);
        // Resolving again changes nothing.
        assert_eq!(resolve(&resolved, &everyone()), resolved);
    }

    #[test]
    fn mentions_keep_the_party_and_read_plainly() {
        let text =
            format!("{} what now? `[@x](ar-mention:bot/x)` [@Odd](ar-mention:team/x)", link(&hubie(), "Hu[b]ie"));
        let found = find(&text);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].party.clone(), found[0].label.as_str()), (hubie(), "@Hubie"));
        assert_eq!(plain(&text), "@hubie what now? `[@x](ar-mention:bot/x)` [@Odd](ar-mention:team/x)");
        assert_eq!(plain(&link(&Party::operator(), "You")), "@operator");
        assert_eq!(plain_list(&[hubie(), Party::operator()]), "@hubie and @operator");
        assert!(how_to_mention(&everyone()).contains("@you (the operator), @hubie, @code-review (Code Review)"));
    }
}
