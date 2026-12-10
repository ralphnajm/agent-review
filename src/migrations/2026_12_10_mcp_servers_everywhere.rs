//! MCP servers had a `scope`: every repo, one repo or one bot, and a session
//! got the closest server of each name. Every server is every session's now
//! (the gateway makes one cost a few tokens, not its tool list), so the field
//! goes. Of servers that shared a name, the one that was every repo's stays,
//! or else the one changed last; the others are deleted with their sign-ins,
//! and the log names them.

use std::collections::BTreeMap;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_store::mcp::{McpServer, McpSignIn};

pub const SCRIPT: Script = Script { name: "2026_12_10_mcp_servers_everywhere", run };

/// A server row read in full, so its other fields survive.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct ServerRow(serde_json::Value);

impl Entity for ServerRow {
    const KIND: &'static str = McpServer::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

impl ServerRow {
    fn name(&self) -> &str {
        self.0["name"].as_str().unwrap_or_default()
    }

    /// Whether it was every repo's: a server without a scope is every session's already.
    fn global(&self) -> bool {
        self.0.get("scope").is_none_or(|scope| scope["kind"] == "global")
    }

    fn created(&self) -> i64 {
        self.0["created"].as_i64().unwrap_or_default()
    }
}

/// The server rows in the old shape: a scan of the few servers.
const SCOPED: &str = "json_type(body, '$.scope') IS NOT NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| read.count_where::<ServerRow>(SCOPED, &[]))?;
    if old > 0 {
        run.apply(&DropScope)?;
    }
    Ok(old)
}

#[derive(Debug)]
struct DropScope;

impl Action for DropScope {
    fn name(&self) -> &'static str {
        "mcp.drop_scope"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        let rows: Vec<ServerRow> = tx.read().all().map_err(invalid)?;
        let mut by_name: BTreeMap<String, Vec<(i64, ServerRow)>> = BTreeMap::new();
        for row in rows {
            let changed = tx.read().updated_at::<ServerRow>(&row.id()).map_err(invalid)?.unwrap_or_default();
            by_name.entry(row.name().to_owned()).or_default().push((changed, row));
        }
        let sign_ins: Vec<McpSignIn> = tx.read().all().map_err(invalid)?;
        for (name, mut servers) in by_name {
            // The one kept first: every repo's, then the one changed last.
            servers.sort_by_key(|(changed, row)| {
                (std::cmp::Reverse(row.global()), std::cmp::Reverse(*changed), std::cmp::Reverse(row.created()))
            });
            let mut servers = servers.into_iter().map(|(_, row)| row);
            if let Some(mut kept) = servers.next()
                && let Some(server) = kept.0.as_object_mut()
                && server.remove("scope").is_some()
            {
                tx.put(&kept);
            }
            for dropped in servers {
                let id = dropped.id();
                tracing::info!(
                    server = %name,
                    id = %id,
                    scope = %dropped.0.get("scope").map_or_default(ToString::to_string),
                    "MCP servers are every session's now: dropped one that shared its name with another"
                );
                tx.delete::<ServerRow>(&id);
                for sign_in in sign_ins.iter().filter(|sign_in| sign_in.server == id) {
                    tx.delete::<McpSignIn>(&sign_in.id());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_agents::AgentKind;
    use ar_data::{Actor, Hub};
    use ar_store::mcp::{self, McpAction};

    use super::*;

    #[derive(Debug)]
    struct BeforeEverywhere(Vec<serde_json::Value>);

    impl Action for BeforeEverywhere {
        fn name(&self) -> &'static str {
            "test.before_everywhere"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for row in &self.0 {
                tx.put(&ServerRow(row.clone()));
            }
            Ok(())
        }
    }

    fn server(id: &str, name: &str, scope: &serde_json::Value, created: i64) -> serde_json::Value {
        json!({
            "id": id, "name": name, "scope": scope, "enabled": true, "created": created,
            "transport": {"type": "stdio", "command": format!("{name}-mcp"), "args": [], "env": ["TOKEN"]}
        })
    }

    fn names(hub: &Hub) -> Vec<(String, String)> {
        hub.read(mcp::all).unwrap().into_iter().map(|server| (server.id, server.name)).collect()
    }

    /// The shape of the operator's list: one server for every repo, two for one repo.
    #[test]
    fn scopes_go_and_every_server_stays() {
        let hub = Hub::in_memory().unwrap();
        let (global, repo) = (json!({"kind": "global"}), json!({"kind": "repo", "path": "/home/me/work"}));
        let rows = vec![
            server("m1", "thunderbird", &global, 1),
            server("m2", "sentry", &repo, 2),
            server("m3", "linear-server", &repo, 3),
        ];
        hub.apply(&Actor::App, &BeforeEverywhere(rows)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 3);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        assert_eq!(hub.read(|read| read.count_where::<ServerRow>(SCOPED, &[])).unwrap(), 0);
        let kept = hub.read(mcp::all).unwrap();
        let summary: Vec<(&str, &str, bool, String)> = kept
            .iter()
            .map(|server| (server.id.as_str(), server.name.as_str(), server.enabled, server.transport.summary()))
            .collect();
        assert_eq!(
            summary,
            [
                ("m3", "linear-server", true, "linear-server-mcp".to_owned()),
                ("m2", "sentry", true, "sentry-mcp".to_owned()),
                ("m1", "thunderbird", true, "thunderbird-mcp".to_owned()),
            ]
        );
        // Every session gets all three.
        assert_eq!(mcp::applying(&kept).len(), 3);
    }

    /// Of servers sharing a name, every repo's stays, or else the one changed last.
    #[test]
    fn of_servers_sharing_a_name_one_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let hub = Hub::open(&path).unwrap();
        let global = json!({"kind": "global"});
        let (repo, bot) = (json!({"kind": "repo", "path": "/work/a"}), json!({"kind": "bot", "id": "helper"}));
        let rows = vec![
            server("docs-repo", "docs", &repo, 1),
            server("docs-global", "docs", &global, 2),
            server("docs-bot", "docs", &bot, 3),
            // Neither is every repo's: the one changed last stays, though made first.
            server("mail-repo", "mail", &repo, 1),
            server("mail-bot", "mail", &bot, 2),
        ];
        hub.apply(&Actor::App, &BeforeEverywhere(rows)).unwrap();
        let sign_in =
            McpAction::SignIn { agent: AgentKind::Codex, server: "mail-bot".into(), project: "/work/a".into() };
        hub.apply(&Actor::Operator, &sign_in).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("UPDATE entities SET updated_at = 100 WHERE kind = 'mcp_server' AND id = 'mail-bot'", []).unwrap();
        conn.execute("UPDATE entities SET updated_at = 200 WHERE kind = 'mcp_server' AND id = 'mail-repo'", [])
            .unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 5);
        assert_eq!(
            names(&hub),
            [("docs-global".to_owned(), "docs".to_owned()), ("mail-repo".to_owned(), "mail".to_owned())]
        );
        // The dropped server's sign-in goes with it.
        assert_eq!(hub.read(mcp::sign_ins).unwrap().len(), 0);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        assert_eq!(names(&hub).len(), 2);
    }
}
