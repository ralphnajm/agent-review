//! Filtering a list, as a part any list can use: the fields it can be
//! filtered on, matching items against a [`FilterSet`] (this module), the
//! menu that edits it ([`menu`]), the chips that show it ([`chips`]) and
//! saved filter sets as quick filters in a sidebar ([`quick`]).
//!
//! A list describes its fields ([`Field`]) and, for each item, the values it
//! has in them ([`Subject`]). The set itself is kept with the UI state
//! (`ar_store::ui_state`), per view.

pub mod chips;
pub mod menu;
pub mod quick;

use ar_agents::AgentKind;
pub use ar_store::ui_state::{Clause, FilterSet, QuickFilter, QuickFilters};
use jiff::civil::Date;
use jiff::tz::TimeZone;

use crate::ui::icons::IconName;

/// How a field is filtered on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Any of its values, picked in a submenu.
    Choices,
    /// On or off, with no submenu; on is the value [`ON`].
    Toggle,
    /// When: a preset (see [`DATE_PRESETS`]) or a custom range.
    Dates,
    /// Words to find.
    Text,
}

/// A toggle field's value when it's on.
pub const ON: &str = "yes";

/// Something a list can be filtered on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    /// Its name in the saved filters, such as `status`.
    pub key: &'static str,
    pub label: &'static str,
    pub icon: IconName,
    pub kind: Kind,
    /// Its group in the menu; groups are set apart by a line.
    pub group: u8,
}

/// A value to pick in a field's submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub mark: Mark,
    /// How many of the list's items have it.
    pub count: usize,
    /// Indented under the choice before it, such as a model under its agent.
    pub nested: bool,
}

impl Choice {
    pub fn new(value: impl Into<String>, label: impl Into<String>, mark: Mark) -> Self {
        Self { value: value.into(), label: label.into(), mark, count: 0, nested: false }
    }
}

/// What a choice is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    None,
    Icon(IconName, Tone),
    Agent(AgentKind),
    /// A host's logo.
    Host(ar_tasks::Host),
}

/// A theme color, by its meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Muted,
    Accent,
    Warning,
    Danger,
    Success,
}

/// An item of a filtered list.
pub trait Subject {
    /// Its values in the [`Kind::Choices`] or [`Kind::Toggle`] field `field`.
    fn values(&self, field: &str) -> Vec<String>;
    /// Its time in the [`Kind::Dates`] field `field`, in Unix seconds.
    fn time(&self, field: &str) -> Option<i64>;
    /// The text [`Kind::Text`] fields search.
    fn text(&self) -> String;
}

/// When filtering happens, for dates relative to today.
#[derive(Debug, Clone)]
pub struct Clock {
    pub now: i64,
    pub zone: TimeZone,
}

impl Clock {
    /// Now, in the system's time zone.
    pub fn system() -> Self {
        Self { now: jiff::Timestamp::now().as_second(), zone: TimeZone::system() }
    }

    fn today(&self) -> Option<Date> {
        Some(jiff::Timestamp::from_second(self.now).ok()?.to_zoned_datetime(self.zone.clone()).date())
    }

    /// When `date` starts, in Unix seconds.
    fn start_of(&self, date: Date) -> Option<i64> {
        Some(date.to_zoned_datetime(self.zone.clone()).ok()?.timestamp().as_second())
    }
}

/// The date presets, as (value, label).
pub const DATE_PRESETS: [(&str, &str); 5] = [
    ("today", "Today"),
    ("7d", "Last 7 days"),
    ("30d", "Last 30 days"),
    ("90d", "Last 90 days"),
    ("older:30d", "Over 30 days ago"),
];

const DAY: i64 = 24 * 60 * 60;

/// The value of a custom range from `from` to `to`, days written `2026-11-30`; either may be open.
pub fn custom_range(from: &str, to: &str) -> Option<String> {
    let (from, to) = (from.trim(), to.trim());
    let valid = |day: &str| day.is_empty() || day.parse::<Date>().is_ok();
    (valid(from) && valid(to) && !(from.is_empty() && to.is_empty())).then(|| format!("custom:{from}..{to}"))
}

/// A custom range's days, as typed.
pub fn custom_days(value: &str) -> Option<(&str, &str)> {
    value.strip_prefix("custom:")?.split_once("..")
}

/// The times a date value stands for: from (inclusive) and to (exclusive), either open.
pub fn date_range(value: &str, clock: &Clock) -> Option<(Option<i64>, Option<i64>)> {
    if value == "today" {
        return Some((Some(clock.start_of(clock.today()?)?), None));
    }
    if let Some((from, to)) = custom_days(value) {
        let day = |text: &str| (!text.is_empty()).then(|| text.parse::<Date>().ok()).flatten();
        let from = day(from).and_then(|date| clock.start_of(date));
        let to = day(to).and_then(|date| clock.start_of(date.tomorrow().ok()?));
        return Some((from, to));
    }
    let days = |text: &str| text.strip_suffix('d')?.parse::<i64>().ok();
    if let Some(older) = value.strip_prefix("older:") {
        return Some((None, Some(clock.now - days(older)? * DAY)));
    }
    Some((Some(clock.now - days(value)? * DAY), None))
}

/// Whether `item` matches every clause of `set`. Clauses on fields `fields`
/// doesn't name (such as from a later version) are left out.
pub fn matches(set: &FilterSet, fields: &[Field], item: &impl Subject, clock: &Clock) -> bool {
    set.clauses.iter().all(|clause| {
        let Some(field) = fields.iter().find(|field| field.key == clause.field) else { return true };
        let hit = match field.kind {
            Kind::Choices | Kind::Toggle => {
                let values = item.values(field.key);
                clause.values.iter().any(|value| values.contains(value))
            }
            Kind::Dates => item.time(field.key).is_some_and(|time| {
                clause
                    .values
                    .iter()
                    .filter_map(|value| date_range(value, clock))
                    .any(|(from, to)| from.is_none_or(|from| time >= from) && to.is_none_or(|to| time < to))
            }),
            Kind::Text => {
                let text = item.text().to_lowercase();
                clause
                    .values
                    .iter()
                    .all(|words| words.to_lowercase().split_whitespace().all(|word| text.contains(word)))
            }
        };
        hit != clause.negate
    })
}

/// A change to a list's filters, from its menu or chips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Picks a value of a field, or unpicks it.
    Toggle {
        field: String,
        value: String,
    },
    /// Sets a field to one value (dates, text), or drops it.
    Set {
        field: String,
        value: Option<String>,
    },
    Remove(String),
    /// Turns a field's "is" into "is not", or back.
    Negate(String),
    Clear,
    /// Saves the filters as a quick filter.
    Pin,
}

impl Edit {
    /// Makes the change to `set`; [`Edit::Pin`] changes nothing in it.
    pub fn apply(&self, set: &mut FilterSet) {
        match self {
            Self::Toggle { field, value } => set.toggle(field, value),
            Self::Set { field, value } => set.set(field, value.as_deref()),
            Self::Remove(field) => set.remove(field),
            Self::Negate(field) => set.negate(field),
            Self::Clear => set.clauses.clear(),
            Self::Pin => {}
        }
    }
}

/// How a value of `field` reads, given its choices.
pub fn value_label(field: &Field, value: &str, choices: &[Choice]) -> String {
    match field.kind {
        Kind::Dates => DATE_PRESETS.iter().find(|(preset, _)| *preset == value).map_or_else(
            || match custom_days(value) {
                Some((from, "")) => format!("after {from}"),
                Some(("", to)) => format!("before {to}"),
                Some((from, to)) => format!("{from} – {to}"),
                None => value.to_owned(),
            },
            |(_, label)| (*label).to_owned(),
        ),
        Kind::Text => format!("\u{201c}{value}\u{201d}"),
        Kind::Choices | Kind::Toggle => {
            choices.iter().find(|choice| choice.value == value).map_or_else(|| value.to_owned(), |c| c.label.clone())
        }
    }
}

/// `choices` with how many of `items` have each, for the submenu's counts.
pub fn count_choices<S: Subject>(field: &str, choices: &mut [Choice], items: &[S]) {
    let values: Vec<Vec<String>> = items.iter().map(|item| item.values(field)).collect();
    for choice in choices {
        choice.count = values.iter().filter(|values| values.contains(&choice.value)).count();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Item {
        status: &'static str,
        tags: Vec<&'static str>,
        created: i64,
        text: &'static str,
    }

    impl Subject for Item {
        fn values(&self, field: &str) -> Vec<String> {
            match field {
                "status" => vec![self.status.to_owned()],
                "tag" => self.tags.iter().map(|tag| (*tag).to_owned()).collect(),
                _ => Vec::new(),
            }
        }

        fn time(&self, field: &str) -> Option<i64> {
            (field == "created").then_some(self.created)
        }

        fn text(&self) -> String {
            self.text.to_owned()
        }
    }

    const FIELDS: [Field; 4] = [
        Field { key: "status", label: "Status", icon: IconName::Circle, kind: Kind::Choices, group: 0 },
        Field { key: "tag", label: "Tag", icon: IconName::Circle, kind: Kind::Choices, group: 0 },
        Field { key: "created", label: "Created", icon: IconName::Circle, kind: Kind::Dates, group: 1 },
        Field { key: "content", label: "Content", icon: IconName::Circle, kind: Kind::Text, group: 1 },
    ];

    fn clock() -> Clock {
        // 2026-12-01 12:00 UTC.
        Clock { now: 1_796_126_400, zone: TimeZone::UTC }
    }

    fn set(clauses: &[(&str, &[&str], bool)]) -> FilterSet {
        FilterSet {
            clauses: clauses
                .iter()
                .map(|(field, values, negate)| Clause {
                    field: (*field).to_owned(),
                    values: values.iter().map(|value| (*value).to_owned()).collect(),
                    negate: *negate,
                })
                .collect(),
        }
    }

    fn item(status: &'static str, tags: Vec<&'static str>, days_ago: i64) -> Item {
        Item { status, tags, created: clock().now - days_ago * DAY, text: "Fix the Export button" }
    }

    #[test]
    fn values_of_a_field_are_any_and_fields_are_all() {
        let clock = clock();
        let done = item("done", vec!["ui"], 0);
        let blocked = item("blocked", vec!["sync", "ui"], 0);
        let either = set(&[("status", &["done", "blocked"], false)]);
        assert!(matches(&either, &FIELDS, &done, &clock) && matches(&either, &FIELDS, &blocked, &clock));
        let both = set(&[("status", &["done", "blocked"], false), ("tag", &["sync"], false)]);
        assert!(!matches(&both, &FIELDS, &done, &clock) && matches(&both, &FIELDS, &blocked, &clock));
        let not_sync = set(&[("tag", &["sync"], true)]);
        assert!(matches(&not_sync, &FIELDS, &done, &clock) && !matches(&not_sync, &FIELDS, &blocked, &clock));
        assert!(matches(&FilterSet::default(), &FIELDS, &done, &clock));
        // A field the list no longer has doesn't hide anything.
        assert!(matches(&set(&[("gone", &["x"], false)]), &FIELDS, &done, &clock));
    }

    #[test]
    fn dates_match_presets_and_custom_ranges() {
        let clock = clock();
        let created = |value: &str| set(&[("created", &[value], false)]);
        let fresh = item("done", vec![], 0);
        let week = item("done", vec![], 5);
        let old = item("done", vec![], 40);
        assert!(matches(&created("today"), &FIELDS, &fresh, &clock));
        assert!(!matches(&created("today"), &FIELDS, &week, &clock));
        assert!(matches(&created("7d"), &FIELDS, &week, &clock) && !matches(&created("7d"), &FIELDS, &old, &clock));
        assert!(matches(&created("older:30d"), &FIELDS, &old, &clock));
        assert!(!matches(&created("older:30d"), &FIELDS, &week, &clock));
        let november = custom_range("2026-11-01", "2026-11-30").unwrap();
        assert!(matches(&created(&november), &FIELDS, &week, &clock));
        assert!(
            !matches(&created(&november), &FIELDS, &fresh, &clock)
                && !matches(&created(&november), &FIELDS, &old, &clock)
        );
        let since = custom_range("2026-11-20", "").unwrap();
        assert!(
            matches(&created(&since), &FIELDS, &fresh, &clock) && !matches(&created(&since), &FIELDS, &old, &clock)
        );
        assert_eq!(custom_range("soon", ""), None);
        assert_eq!(custom_range("", ""), None);
    }

    #[test]
    fn text_needs_every_word() {
        let clock = clock();
        let fix = item("done", vec![], 0);
        assert!(matches(&set(&[("content", &["export FIX"], false)]), &FIELDS, &fix, &clock));
        assert!(!matches(&set(&[("content", &["import"], false)]), &FIELDS, &fix, &clock));
    }

    #[test]
    fn labels_read_as_chips_show_them() {
        let choices = [Choice::new("done", "Done", Mark::None)];
        assert_eq!(value_label(&FIELDS[0], "done", &choices), "Done");
        assert_eq!(value_label(&FIELDS[0], "gone", &choices), "gone");
        assert_eq!(value_label(&FIELDS[2], "7d", &[]), "Last 7 days");
        assert_eq!(value_label(&FIELDS[2], "custom:2026-11-01..2026-11-30", &[]), "2026-11-01 – 2026-11-30");
        assert_eq!(value_label(&FIELDS[2], "custom:..2026-11-30", &[]), "before 2026-11-30");
        let mut edited = FilterSet::default();
        Edit::Toggle { field: "status".into(), value: "done".into() }.apply(&mut edited);
        Edit::Set { field: "created".into(), value: Some("7d".into()) }.apply(&mut edited);
        Edit::Negate("status".into()).apply(&mut edited);
        assert_eq!(edited, set(&[("status", &["done"], true), ("created", &["7d"], false)]));
        Edit::Remove("status".into()).apply(&mut edited);
        Edit::Clear.apply(&mut edited);
        assert!(edited.is_empty());
        let mut counted = [Choice::new("ui", "UI", Mark::None), Choice::new("sync", "Sync", Mark::None)];
        count_choices("tag", &mut counted, &[item("done", vec!["ui"], 0), item("done", vec!["ui", "sync"], 0)]);
        assert_eq!((counted[0].count, counted[1].count), (2, 1));
    }
}
