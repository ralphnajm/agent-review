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

#[path = "2026_12_14_bot_assignees_by_id.rs"]
mod bot_assignees_by_id;
#[path = "2026_12_08_bots_without_access.rs"]
mod bots_without_access;
#[path = "2026_12_14_done_ticket_plans_archived.rs"]
mod done_ticket_plans_archived;
#[path = "2026_12_09_drop_done_fold.rs"]
mod drop_done_fold;
#[path = "2026_12_09_general_comments_as_comments.rs"]
mod general_comments_as_comments;
#[path = "2026_12_15_github_repo_sync_per_repo.rs"]
mod github_repo_sync_per_repo;
#[path = "2026_12_09_interrupted_usage_pauses.rs"]
mod interrupted_usage_pauses;
#[path = "2026_12_14_linear_local_status_choices.rs"]
mod linear_local_status_choices;
#[path = "2026_12_14_linear_planning_state.rs"]
mod linear_planning_state;
#[path = "2026_12_10_mcp_servers_everywhere.rs"]
mod mcp_servers_everywhere;
#[path = "2026_12_14_mcp_sign_in_by_the_app.rs"]
mod mcp_sign_in_by_the_app;
#[path = "2026_12_11_person_external_as_accounts.rs"]
mod person_external_as_accounts;
#[path = "2026_12_11_plans_as_documents.rs"]
mod plans_as_documents;
#[path = "2026_12_11_project_as_repo.rs"]
mod project_as_repo;
#[path = "2026_12_11_project_history_as_repo.rs"]
mod project_history_as_repo;
#[path = "2026_12_08_queued_usage_limit_notices.rs"]
mod queued_usage_limit_notices;
#[path = "2026_12_11_repo_storage_names.rs"]
mod repo_storage_names;
#[path = "2026_12_10_review_pins_and_claims_numbered.rs"]
mod review_pins_and_claims_numbered;
#[path = "2026_12_09_review_request_versions.rs"]
mod review_request_versions;
#[path = "2026_12_08_reviews_as_branch_pairs.rs"]
mod reviews_as_branch_pairs;
#[path = "2026_12_08_reviews_as_their_own_entities.rs"]
mod reviews_as_their_own_entities;
#[path = "2026_12_08_reviews_have_reviewers.rs"]
mod reviews_have_reviewers;
#[path = "2026_12_09_reviews_merge_into_local_branches.rs"]
mod reviews_merge_into_local_branches;
#[path = "2026_12_14_reviews_without_filters.rs"]
mod reviews_without_filters;
#[path = "2026_12_09_routing_without_kinds.rs"]
mod routing_without_kinds;
#[path = "2026_12_14_settings_tab_without_repos.rs"]
mod settings_tab_without_repos;
#[path = "2026_12_04_split_task_assignments.rs"]
mod split_task_assignments;
#[path = "2026_12_11_task_external_as_remote.rs"]
mod task_external_as_remote;
#[path = "2026_12_10_tasks_use_default_agent.rs"]
mod tasks_use_default_agent;
#[path = "2026_12_10_tasks_without_handover.rs"]
mod tasks_without_handover;
#[path = "2026_12_04_thread_participants.rs"]
mod thread_participants;
#[path = "2026_12_08_threads_without_review_state.rs"]
mod threads_without_review_state;
#[path = "2026_12_10_ticket_and_review_keys.rs"]
mod ticket_and_review_keys;
#[path = "2026_12_11_ticket_document_links.rs"]
mod ticket_document_links;
#[path = "2026_12_14_ticket_views_as_tabs.rs"]
mod ticket_views_as_tabs;
#[path = "2026_12_08_tickets_have_people.rs"]
mod tickets_have_people;
#[path = "2026_12_09_update_summaries_as_comments.rs"]
mod update_summaries_as_comments;

#[path = "2026_12_09_blocked_tasks_to_do.rs"]
mod blocked_tasks_to_do;

/// Every script, in dependency order.
pub const SCRIPTS: &[Script] = &[
    // First: it reads and writes raw rows only, and every script after it, typed or raw, finds a
    // repo folder as `repo`. None of them writes a `project` back: the legacy review rows they
    // read (`legacy_reviews`) read either name.
    project_as_repo::SCRIPT,
    repo_storage_names::SCRIPT,
    // Raw history rows only: what a ticket's repo changes were called when the repo was `project`.
    project_history_as_repo::SCRIPT,
    // Normalize old states before scripts that read typed threads, tasks and
    // history: those fail on a state the app no longer knows. Both scripts
    // read raw rows only, so they need nothing before them.
    // Raw rows only, and before every script that loads the tasks typed, which read a plan as its
    // ticket keeps it now.
    plans_as_documents::SCRIPT,
    threads_without_review_state::SCRIPT,
    blocked_tasks_to_do::SCRIPT,
    interrupted_usage_pauses::SCRIPT,
    // Raw rows too: typed history fails on the kinds of work's entries.
    routing_without_kinds::SCRIPT,
    tasks_without_handover::SCRIPT,
    split_task_assignments::SCRIPT,
    thread_participants::SCRIPT,
    tickets_have_people::SCRIPT,
    reviews_as_their_own_entities::SCRIPT,
    // Reads typed tasks, so after the scripts that bring them to their current shape. Scripts
    // are recorded by name, so moving this one re-runs nothing where it already ran.
    tasks_use_default_agent::SCRIPT,
    // Before anything rewrites a review whole, so none loses its reviewer.
    reviews_have_reviewers::SCRIPT,
    // Before the legacy pins, so it doesn't take a review waiting on its pin for an old one.
    review_pins_and_claims_numbered::SCRIPT,
    reviews_as_branch_pairs::SCRIPT,
    reviews_merge_into_local_branches::SCRIPT,
    bots_without_access::SCRIPT,
    queued_usage_limit_notices::SCRIPT,
    drop_done_fold::SCRIPT,
    general_comments_as_comments::SCRIPT,
    update_summaries_as_comments::SCRIPT,
    review_request_versions::SCRIPT,
    mcp_servers_everywhere::SCRIPT,
    // After every script that changes reviews' shape or text.
    ticket_and_review_keys::SCRIPT,
    ticket_document_links::SCRIPT,
    // Raw rows: a ticket's and a person's link to a tracker, in the shape the domain code reads.
    task_external_as_remote::SCRIPT,
    person_external_as_accounts::SCRIPT,
    linear_local_status_choices::SCRIPT,
    // Last: reads plan records and tickets as stored now.
    done_ticket_plans_archived::SCRIPT,
    // Raw UI state: after the script that renamed the `projects` tab to `repos`.
    settings_tab_without_repos::SCRIPT,
    // Raw UI state too.
    reviews_without_filters::SCRIPT,
    // Raw UI state: the Tasks sidebar's quick filters, as the views shown as tabs.
    ticket_views_as_tabs::SCRIPT,
    // Tickets assigned to a bot by its name: after the scripts that give tickets their assignees and threads their participants.
    bot_assignees_by_id::SCRIPT,
    // Reads connections and tickets as stored now: after the scripts that bring tickets to their current shape.
    linear_planning_state::SCRIPT,
    // Raw connection rows: the repos switched off on GitHub become each repo's own setting.
    github_repo_sync_per_repo::SCRIPT,
    // Last: the agents' sign-ins and MCP status mean nothing to the app's own (`crate::mcp_probe`).
    mcp_sign_in_by_the_app::SCRIPT,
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
        for name in names {
            assert!(dir.join(format!("{name}.rs")).is_file(), "{name} is src/migrations/{name}.rs");
            let date = name.get(..10).unwrap_or_default();
            assert!(jiff::civil::Date::strptime("%Y_%m_%d", date).is_ok(), "{name} starts with its date");
        }
    }

    #[test]
    fn the_default_agent_script_runs_after_those_that_shape_typed_tasks() {
        let at = |script: Script| SCRIPTS.iter().position(|other| other.name == script.name).unwrap();
        let default_agent = at(tasks_use_default_agent::SCRIPT);
        assert!(default_agent > at(tickets_have_people::SCRIPT));
        assert!(default_agent > at(reviews_as_their_own_entities::SCRIPT));
    }

    /// The whole chain on a database from before the scripts: every one runs,
    /// and a second start finds nothing to do.
    #[test]
    fn every_script_runs_on_an_old_database_and_once() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&ar_data::Actor::App, &threads_without_review_state::tests::OldThreads).unwrap();
        let report = data_migrations::run(&hub, SCRIPTS);
        for (name, outcome) in &report.outcomes {
            assert!(outcome.is_ok(), "{name} failed: {outcome:?}");
        }
        let threads = hub.read(ar_store::thread_data::all).unwrap();
        assert!(threads.iter().all(|thread| !thread.meta.participants.is_empty()), "every thread has participants");
        let again = data_migrations::run(&hub, SCRIPTS);
        let converted: Vec<_> =
            again.outcomes.iter().map(|(name, outcome)| (*name, outcome.as_ref().ok().copied())).collect();
        assert!(converted.iter().all(|(_, outcome)| *outcome == Some(0)), "once: {converted:?}");
    }

    /// Every script on a copy of a real database, saying what it held before
    /// and after: `AR_MIGRATE_DB=~/.local/share/agent-hub/hub.db cargo test
    /// --bin agent-hub dry_run -- --ignored --nocapture`. The database named
    /// is only read: its files are copied to a temporary folder first. With
    /// `AR_MIGRATE_REVIEWS=t71,t104`, those old ids must name reviews after.
    #[test]
    #[ignore = "needs a real database: AR_MIGRATE_DB=<hub.db>"]
    #[expect(clippy::print_stdout, reason = "a dry run reports its counts, run by hand with --nocapture")]
    fn dry_run_on_a_copy_of_a_real_database() {
        use ar_tasks::legacy_reviews::{REVIEW_TASKS, ReviewRow, TASK_DRAFTS};
        use ar_tasks::reviews::ReviewDraft;
        use ar_tasks::{CodeReview, ReviewRef};

        const ONE_REVIEWER: &str = "json_type(body, '$.reviewers') IS NULL";
        const ON_A_BOT: &str = "json_extract(body, '$.reviewer.type') = 'bot' \
             OR json_extract(body, '$.reviewers[0].party.type') = 'bot'";
        let Some(source) = std::env::var_os("AR_MIGRATE_DB").map(std::path::PathBuf::from) else { return };
        let folder = tempfile::tempdir().unwrap();
        let copy = folder.path().join("hub.db");
        for suffix in ["", "-wal", "-shm"] {
            let from = std::path::PathBuf::from(format!("{}{suffix}", source.display()));
            if from.is_file() {
                std::fs::copy(&from, format!("{}{suffix}", copy.display())).unwrap();
            }
        }
        let hub = Hub::open(&copy).unwrap();
        let counts = |hub: &Hub| {
            hub.read(|read| {
                Ok([
                    ("task rows", read.count_where::<ReviewRow>("1 = 1", &[])?),
                    ("review task rows", read.count_where::<ReviewRow>(REVIEW_TASKS, &[])?),
                    ("reviews", read.count_where::<CodeReview>("1 = 1", &[])?),
                    ("drafts", read.count_where::<ReviewDraft>("1 = 1", &[])?),
                    ("drafts under task ids", read.count_where::<ReviewDraft>(TASK_DRAFTS, &[])?),
                    ("reviews with one reviewer", read.count_where::<CodeReview>(ONE_REVIEWER, &[])?),
                    ("reviews waiting on a bot", read.count_where::<CodeReview>(ON_A_BOT, &[])?),
                ])
            })
            .unwrap()
        };
        let general = |hub: &Hub| {
            hub.read(|read| {
                let reviews = read.filter::<CodeReview>(general_comments_as_comments::GENERAL_THREADS, &[])?;
                let summaries =
                    read.count_where::<CodeReview>(update_summaries_as_comments::UPDATES_WITH_SUMMARIES, &[])?;
                Ok((reviews.len(), general_comments_as_comments::comments_to_convert(&reviews), summaries))
            })
            .unwrap()
        };
        // Before the scripts run, an old database may not load typed yet: count none then.
        let comments = |hub: &Hub| {
            let Ok(tasks) = hub.read(ar_tasks::data::load) else { return 0 };
            let events = tasks.review_records().flat_map(|review| &review.request.timeline);
            events.filter(|event| matches!(event.what, ar_tasks::model::ReviewChange::Comment { .. })).count()
        };
        println!("Before: {:?}", counts(&hub));
        let (with_general, to_convert, summaries) = general(&hub);
        println!(
            "  general threads: {to_convert} to make comments, in {with_general} reviews with a thread on no file; \
             {summaries} reviews with an update that says something; {} comments",
            comments(&hub)
        );
        for row in hub.read(|read| read.filter::<ReviewRow>(REVIEW_TASKS, &[])).unwrap() {
            let row = &row.0;
            let (status, deleted, parent) = (&row["status"], &row["deleted"], &row["parent"]);
            println!("  review task {}: {status}, deleted {deleted}, on {parent}", row["id"]);
        }
        let report = data_migrations::run(&hub, SCRIPTS);
        for (name, outcome) in &report.outcomes {
            println!("{name}: {outcome:?}");
            assert!(outcome.is_ok(), "{name} failed");
        }
        let after = counts(&hub);
        println!("After: {after:?}");
        let (with_general, to_convert, summaries) = general(&hub);
        println!(
            "  general threads: {to_convert} to make comments, in {with_general} reviews with a thread on no file; \
             {summaries} reviews with an update that says something; {} comments",
            comments(&hub)
        );
        assert_eq!((to_convert, summaries), (0, 0), "no general comment left as a thread, nor said in an update");
        assert_eq!((after[1].1, after[4].1, after[5].1), (0, 0, 0), "nothing left to convert");
        let tasks = hub.read(ar_tasks::data::load).unwrap();
        for review in tasks.review_records() {
            let aliases: Vec<String> = review.request.aliases.iter().map(ToString::to_string).collect();
            println!(
                "{} {:?} on {:?}: {:?}, {:?}, waits on {:?}, also {}, {} threads, {} events",
                review.id,
                review.title,
                review.on,
                review.status,
                review.state(),
                review.reviewers.iter().map(|reviewer| &reviewer.party).collect::<Vec<_>>(),
                aliases.join(" "),
                review.request.threads.len(),
                review.request.timeline.len()
            );
        }
        for name in std::env::var("AR_MIGRATE_REVIEWS").unwrap_or_default().split(',').filter(|n| !n.is_empty()) {
            let named: ReviewRef = name.trim().parse().unwrap();
            assert!(tasks.review_records().any(|review| review.is_named(named)), "{name} names a review");
        }
        // Once: a second start finds nothing to do.
        let again = data_migrations::run(&hub, SCRIPTS);
        let converted: Vec<_> =
            again.outcomes.iter().map(|(name, outcome)| (*name, outcome.as_ref().ok().copied())).collect();
        println!("Again: {converted:?}");
        assert!(converted.iter().all(|(name, outcome)| *outcome == Some(0) || name.contains("branch_pairs")));
    }
}
