//! The app signs in to MCP servers and checks how they're doing itself now (`crate::mcp_probe`),
//! once for every agent, so what the per-agent model stored means nothing:
//!
//! - the `mcp_sign_in` rows (which agent had signed in to which server, and when) go: the tokens
//!   were the agents' own and never the app's, so every server that needed a sign-in needs one
//!   again, which the probe says (Needs sign-in) and Settings offers as one Sign in;
//! - a `repo_offer` row (what an agent offers in a repo) says no more of its MCP servers' status
//!   (`capabilities.mcp_servers`): it's rewritten without them. Its commands and subagents stay.
//!
//! Nothing else is dropped: the servers, their values in the keyring and the agents' own files and
//! sign-ins are as they were.

use ar_data::catalog::RepoOffer;
use ar_data::data_migrations::{EntityRow, Run, Script};
use ar_data::{Action, Error, Refused, Tx};

pub const SCRIPT: Script = Script { name: "2026_12_14_mcp_sign_in_by_the_app", run };

/// The kind of a sign-in through an agent. Its rows are read as stored: nothing of their shape is needed.
const SIGN_IN: &str = "mcp_sign_in";
/// Always: every sign-in row is in the old shape.
const ANY: &str = "1 = 1";
/// Offers that still hold their MCP servers' status.
const WITH_SERVERS: &str = "json_type(body, '$.capabilities.mcp_servers') IS NOT NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let sign_ins = run.read(|read| Ok(EntityRow::matching(read, SIGN_IN, ANY, &[])?.len()))?;
    let offers = run.read(|read| read.count_where::<RepoOffer>(WITH_SERVERS, &[]))?;
    if sign_ins + offers > 0 {
        run.apply(&DropAgentMcp)?;
    }
    Ok(sign_ins + offers)
}

#[derive(Debug)]
struct DropAgentMcp;

impl Action for DropAgentMcp {
    fn name(&self) -> &'static str {
        "mcp.drop_agent_sign_ins"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for row in EntityRow::matching(&tx.read(), SIGN_IN, ANY, &[]).map_err(invalid)? {
            row.delete(tx, SIGN_IN);
        }
        // Read as the type that has no such field now, and put back as it is.
        for offer in tx.read().filter::<RepoOffer>(WITH_SERVERS, &[]).map_err(invalid)? {
            tx.put(&offer);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};

    use super::*;

    #[derive(Debug)]
    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_the_apps_sign_in"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for agent in [ar_agents::AgentKind::Claude, ar_agents::AgentKind::Codex] {
                tx.put(&RepoOffer {
                    agent,
                    repo: "/work/a".into(),
                    capabilities: ar_agents::Capabilities::default(),
                    answered: 7,
                });
            }
            Ok(())
        }
    }

    fn rows(hub: &Hub) -> (usize, usize) {
        let sign_ins = hub.read(|read| Ok(EntityRow::matching(read, SIGN_IN, ANY, &[])?.len())).unwrap();
        let offers = hub.read(|read| read.count_where::<RepoOffer>(WITH_SERVERS, &[])).unwrap();
        (sign_ins, offers)
    }

    #[test]
    fn the_agents_sign_ins_and_their_servers_status_go_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let hub = Hub::open(&path).unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        // The sign-ins and offers as they were stored: the offers with their MCP servers' status.
        let conn = rusqlite::Connection::open(&path).unwrap();
        for id in ["claude:m1", "codex:m1", "claude:m2"] {
            conn.execute(
                "INSERT INTO entities (kind, id, body, updated_at) VALUES ('mcp_sign_in', ?1, ?2, 1)",
                (id, r#"{"agent":"claude","server":"m1","repo":"/work/a","status":"done","at":1}"#),
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE entities SET body = json_set(body, '$.capabilities.mcp_servers',
                json('[{\"name\":\"linear\",\"status\":\"failed\",\"source\":\"unknown\",\"tools\":[],\"error\":\"401\"}]'))
             WHERE kind = 'repo_offer'",
            [],
        )
        .unwrap();
        assert_eq!(rows(&hub), (3, 2));
        assert_eq!(super::super::run_one(&hub, SCRIPT), 5);
        assert_eq!(rows(&hub), (0, 0));
        // What an offer says of commands and subagents, and when it was answered, stays.
        #[allow(clippy::redundant_closure_for_method_calls)]
        // the method form isn't general enough over the reader's lifetime
        let offers = hub.read(|read| read.all::<RepoOffer>()).unwrap();
        assert_eq!(offers.len(), 2);
        assert!(offers.iter().all(|offer| offer.answered == 7));
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
    }

    /// The migration on a copy of a real database, saying what it held before and after:
    /// `AR_MIGRATE_DB=~/.local/share/agent-hub/hub.db cargo test --bin agent-hub
    /// mcp_sign_in -- --ignored --nocapture`. The database named is only read: its files are
    /// copied to a temporary folder first.
    #[test]
    #[ignore = "needs a real database: AR_MIGRATE_DB=<hub.db>"]
    #[expect(clippy::print_stdout, reason = "a dry run reports its counts, run by hand with --nocapture")]
    fn dry_run_on_a_copy_of_a_real_database() {
        let source = std::path::PathBuf::from(std::env::var_os("AR_MIGRATE_DB").expect("AR_MIGRATE_DB"));
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("hub.db");
        for suffix in ["", "-wal", "-shm"] {
            let from = std::path::PathBuf::from(format!("{}{suffix}", source.display()));
            if from.exists() {
                std::fs::copy(&from, dir.path().join(format!("hub.db{suffix}"))).unwrap();
            }
        }
        let hub = Hub::open(&copy).unwrap();
        let before = rows(&hub);
        let converted = super::super::run_one(&hub, SCRIPT);
        let after = rows(&hub);
        let servers = hub.read(|read| read.count_where::<ar_store::mcp::McpServer>(ANY, &[])).unwrap();
        println!("mcp servers kept: {servers}");
        println!("before: {} sign-ins through an agent, {} offers with MCP status", before.0, before.1);
        println!("converted: {converted}");
        println!("after: {} sign-ins through an agent, {} offers with MCP status", after.0, after.1);
        println!("second run converted: {}", super::super::run_one(&hub, SCRIPT));
    }
}
