//! The app's data migrations ([`ar_data::data_migrations`]): small scripts
//! that convert data kept in an older shape into the current one, so the
//! rest of the app only knows the current shape. One file per script, named
//! for the day it was added and what it converts; [`SCRIPTS`] lists them in
//! the order they run. Every one runs at every start, after the imports of
//! the files from before the data layer and before anything reads the data.
//!
//! Changing how something is stored is adding a script here that finds the
//! rows still in the old shape (one indexed query or a cheap scan, so a start
//! with nothing to convert stays fast) and converts only those, in a
//! transaction, through [`Run::apply`](ar_data::data_migrations::Run::apply).
//! Scripts stay: nothing records that one ran.

use ar_data::Hub;
use ar_data::data_migrations::{self, Script};

#[path = "2026_12_08_bots_without_access.rs"]
mod bots_without_access;
#[path = "2026_12_08_queued_usage_limit_notices.rs"]
mod queued_usage_limit_notices;
#[path = "2026_12_07_review_chains_as_one_review.rs"]
mod review_chains_as_one_review;
#[path = "2026_12_08_reviews_as_branch_pairs.rs"]
mod reviews_as_branch_pairs;
#[path = "2026_12_04_reviews_on_tickets.rs"]
mod reviews_on_tickets;
#[path = "2026_12_04_split_task_assignments.rs"]
mod split_task_assignments;
#[path = "2026_12_04_thread_participants.rs"]
mod thread_participants;
#[path = "2026_12_08_tickets_have_people.rs"]
mod tickets_have_people;

/// Every script, in the order they run.
pub const SCRIPTS: &[Script] = &[
    split_task_assignments::SCRIPT,
    thread_participants::SCRIPT,
    reviews_on_tickets::SCRIPT,
    review_chains_as_one_review::SCRIPT,
    reviews_as_branch_pairs::SCRIPT,
    tickets_have_people::SCRIPT,
    bots_without_access::SCRIPT,
    queued_usage_limit_notices::SCRIPT,
];

/// Runs every script on `hub`, logging what each converted or why it failed.
pub fn run(hub: &Hub) {
    data_migrations::run(hub, SCRIPTS);
}

/// Runs `script` alone on `hub`: how many rows it converted.
#[cfg(test)]
fn run_one(hub: &Hub, script: Script) -> usize {
    let report = data_migrations::run(hub, &[script]);
    match report.outcomes.into_iter().next() {
        Some((_, Ok(converted))) => converted,
        Some((name, Err(err))) => panic!("{name} failed: {err}"),
        None => unreachable!("one script ran"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_script_is_its_own_file_named_for_the_day_it_was_added() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migrations");
        let names: Vec<&str> = SCRIPTS.iter().map(|script| script.name).collect();
        let dates: Vec<&str> = names.iter().map(|name| name.get(..10).unwrap_or_default()).collect();
        assert!(dates.is_sorted(), "they run in the order they were added: {names:?}");
        for name in names {
            assert!(dir.join(format!("{name}.rs")).is_file(), "{name} is src/migrations/{name}.rs");
            let date = name.get(..10).unwrap_or_default();
            assert!(jiff::civil::Date::strptime("%Y_%m_%d", date).is_ok(), "{name} starts with its date");
        }
    }
}
