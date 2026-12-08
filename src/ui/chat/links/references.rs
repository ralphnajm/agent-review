//! Ticket and review references in chat: a ticket by its id (`t12`), a
//! review by its id (`Review r3`) or the task id it had when reviews were
//! tasks (`Review t71`), which still names it.

use std::sync::LazyLock;

use regex::Regex;

use super::Link;
use ar_tasks::{ReviewRef, TaskId, Tasks};

const SCHEME: &str = "agent-hub:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reference {
    Ticket(TaskId),
    Review(ReviewRef),
}

impl Reference {
    pub(super) fn from_url(url: &str) -> Option<Self> {
        let (kind, id) = url.strip_prefix("agent-hub://")?.split_once('/')?;
        let digits =
            |prefix: char| id.strip_prefix(prefix).is_some_and(|n| n.bytes().all(|byte| byte.is_ascii_digit()));
        match kind {
            "ticket" if digits('t') => Some(Self::Ticket(id.parse().ok()?)),
            "review" if digits('t') || digits('r') => Some(Self::Review(id.parse().ok()?)),
            _ => None,
        }
    }

    pub(super) fn is_internal(url: &str) -> bool {
        url.get(..SCHEME.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(SCHEME))
    }

    fn url(self) -> String {
        match self {
            Self::Ticket(id) => format!("agent-hub://ticket/{id}"),
            Self::Review(id) => format!("agent-hub://review/{id}"),
        }
    }

    /// Whether what it names is among `tasks`.
    pub(super) fn exists(self, tasks: &Tasks) -> bool {
        match self {
            Self::Ticket(id) => tasks.get(id).is_some(),
            Self::Review(name) => tasks.review_named(name).is_some(),
        }
    }
}

// Consume URLs and paths before looking for IDs, so a component of a URL
// or a filename does not become a reference of its own.
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        \b[\w+.-]+://[^\s<>]+
        | [\w.-]*(?:/[\w./-]+)+
        | \b(?i:review)(?:[\t\x20]+|:)(?<review>[tr][0-9]+)\b
        | \b(?<ticket>t[0-9]+)\b
    ",
    )
    .expect("chat reference regex")
});

pub(super) fn find(text: &str) -> impl Iterator<Item = Link> + '_ {
    REFERENCE.captures_iter(text).filter_map(|capture| {
        let whole = capture.get(0)?;
        let target = match (capture.name("review"), capture.name("ticket")) {
            (Some(id), _) => Reference::Review(id.as_str().parse().ok()?),
            (_, Some(id)) => {
                // A reference alone can end a sentence, but t12.rs is a filename.
                if text[whole.end()..].strip_prefix('.').is_some_and(|ext| ext.starts_with(char::is_alphanumeric)) {
                    return None;
                }
                Reference::Ticket(id.as_str().parse().ok()?)
            }
            _ => return None,
        };
        Some(Link { range: whole.range(), url: target.url() })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_review_and_ticket_references() {
        let text = "é: t59, Review r3, Review t12, review:t13 and review T14. r4 t0x t59_file t12.rs src/t59 https://host/t59.";
        let links: Vec<_> = find(text).map(|link| (&text[link.range], Reference::from_url(&link.url))).collect();
        assert_eq!(
            links,
            [
                ("t59", Some(Reference::Ticket(TaskId(59)))),
                ("Review r3", Some(Reference::Review(ReviewRef::Id(ar_tasks::ReviewId(3))))),
                // The id a review had as a task still names it.
                ("Review t12", Some(Reference::Review(ReviewRef::Task(TaskId(12))))),
                ("review:t13", Some(Reference::Review(ReviewRef::Task(TaskId(13)))))
            ]
        );
    }

    #[test]
    fn accepts_only_exact_internal_targets() {
        assert_eq!(
            Reference::from_url("agent-hub://review/r12"),
            Some(Reference::Review(ReviewRef::Id(ar_tasks::ReviewId(12))))
        );
        assert_eq!(Reference::from_url("agent-hub://review/t12"), Some(Reference::Review(ReviewRef::Task(TaskId(12)))));
        for url in [
            "agent-hub://review/t12?query",
            "agent-hub://ticket/r12",
            "agent-hub://ticket/12",
            "agent-hub://review/t+12",
            "agent-hub://thread/t12",
            "https://review/t12",
        ] {
            assert_eq!(Reference::from_url(url), None, "{url}");
        }
    }
}
