use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::*;

/// A `curl` that logs each request's configuration to `log` and answers by its URL:
/// `routes` are `(url, status, body)`; any other URL is a 404.
fn fake(dir: &Path, routes: &[(&str, u16, &str)]) -> Http {
    let program: PathBuf = dir.join("curl");
    let log = dir.join("log");
    let mut script = format!("#!/bin/sh\ninput=$(cat)\nprintf '%s\\n---\\n' \"$input\" >> '{}'\n", log.display());
    for (url, status, body) in routes {
        let _ = writeln!(
            script,
            "case \"$input\" in *'url = \"{url}\"'*) printf '%s\\n%s' '{body}' {status}; exit 0;; esac"
        );
    }
    script.push_str("printf '\\n404'\n");
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    Http::with_curl(program)
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("log")).unwrap_or_default()
}

const SERVER: &str = r#"{"issuer":"https://auth.test","authorization_endpoint":"https://auth.test/authorize","token_endpoint":"https://auth.test/token","registration_endpoint":"https://auth.test/register","code_challenge_methods_supported":["S256"],"scopes_supported":["read","write"]}"#;

fn found() -> Discovery {
    Discovery {
        resource: "https://mcp.test/mcp".into(),
        server: parse_server(&serde_json::from_str(SERVER).unwrap(), "https://auth.test").unwrap(),
    }
}

fn client() -> Client {
    Client { id: "client-1".into(), secret: None, redirect_uri: "http://127.0.0.1:9/callback".into() }
}

#[test]
fn well_known_urls_put_the_name_before_the_path() {
    assert_eq!(
        well_known("https://mcp.test/a/b", "oauth-protected-resource", false),
        [
            "https://mcp.test/.well-known/oauth-protected-resource/a/b",
            "https://mcp.test/.well-known/oauth-protected-resource"
        ]
    );
    assert_eq!(
        well_known("https://auth.test", "openid-configuration", true),
        ["https://auth.test/.well-known/openid-configuration"]
    );
    assert_eq!(well_known("https://auth.test/t", "openid-configuration", true).len(), 3);
}

#[test]
fn discovery_follows_the_hint_to_the_authorization_server() {
    let dir = tempfile::tempdir().unwrap();
    let http = fake(
        dir.path(),
        &[
            (
                "https://mcp.test/meta",
                200,
                r#"{"resource":"https://mcp.test/mcp","authorization_servers":["https://auth.test"]}"#,
            ),
            ("https://auth.test/.well-known/oauth-authorization-server", 200, SERVER),
        ],
    );
    let found = discover(&http, "https://mcp.test/mcp", Some("https://mcp.test/meta")).unwrap();
    assert_eq!(found.resource, "https://mcp.test/mcp");
    assert_eq!(found.server.token_endpoint, "https://auth.test/token");
    assert_eq!(found.server.scopes, ["read", "write"]);
}

#[test]
fn a_server_without_resource_metadata_is_its_own_authorization_server() {
    let dir = tempfile::tempdir().unwrap();
    let http = fake(
        dir.path(),
        &[(
            "https://mcp.test/.well-known/oauth-authorization-server",
            200,
            &SERVER.replace("https://auth.test\"", "https://mcp.test\""),
        )],
    );
    let found = discover(&http, "https://mcp.test/mcp", None).unwrap();
    assert_eq!(found.resource, "https://mcp.test/mcp");
}

#[test]
fn a_foreign_issuer_or_a_server_without_pkce_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let http = fake(
        dir.path(),
        &[
            (
                "https://mcp.test/.well-known/oauth-protected-resource",
                200,
                r#"{"authorization_servers":["https://other.test"]}"#,
            ),
            ("https://other.test/.well-known/oauth-authorization-server", 200, SERVER),
        ],
    );
    assert!(matches!(discover(&http, "https://mcp.test", None), Err(Error::Failed(_))));
    let without = serde_json::json!({
        "authorization_endpoint": "https://a/auth", "token_endpoint": "https://a/token",
        "code_challenge_methods_supported": ["plain"],
    });
    assert!(matches!(parse_server(&without, "https://a"), Err(Error::Unsupported(_))));
}

#[test]
fn a_server_without_registration_says_so_plainly() {
    let mut server = found().server;
    server.registration_endpoint = None;
    let dir = tempfile::tempdir().unwrap();
    let err = register(&fake(dir.path(), &[]), &server, "http://127.0.0.1:1/callback").unwrap_err();
    assert_eq!(err, Error::Unsupported("The server doesn't support automatic sign-in".into()));
}

#[test]
fn registration_sends_a_public_client_with_the_redirect() {
    let dir = tempfile::tempdir().unwrap();
    let http = fake(dir.path(), &[("https://auth.test/register", 201, r#"{"client_id":"abc"}"#)]);
    let registered = register(&http, &found().server, "http://127.0.0.1:5/callback").unwrap();
    assert_eq!(registered.id, "abc");
    assert_eq!(registered.redirect_uri, "http://127.0.0.1:5/callback");
    let sent = log(dir.path());
    assert!(
        sent.contains("http://127.0.0.1:5/callback") && sent.contains(r#"token_endpoint_auth_method\":\"none"#),
        "{sent}"
    );
}

#[test]
fn pkce_matches_the_rfc_7636_example() {
    let pkce = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
    assert_eq!(pkce.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    let fresh = Pkce::new();
    assert!(fresh.verifier.len() >= 43);
    assert_ne!(fresh.verifier, Pkce::new().verifier);
    assert!(!format!("{fresh:?}").contains(&fresh.verifier));
}

#[test]
fn the_authorize_url_carries_pkce_state_and_the_resource() {
    let pkce = Pkce::from_verifier("v".repeat(43));
    let url = Url::parse(&authorize_url(&found(), &client(), &pkce, "st").unwrap()).unwrap();
    let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(url.path(), "/authorize");
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["client_id"], "client-1");
    assert_eq!(query["code_challenge"], pkce.challenge);
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["state"], "st");
    assert_eq!(query["resource"], "https://mcp.test/mcp");
    assert_eq!(query["scope"], "read write");
}

fn visit(loopback: &Loopback, target: &str) {
    let mut stream = TcpStream::connect(("127.0.0.1", loopback.port())).unwrap();
    write!(stream, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut said = String::new();
    let _ = stream.read_to_string(&mut said);
}

#[test]
fn the_loopback_gives_the_code_once_the_state_matches() {
    let loopback = Loopback::bind(None).unwrap();
    assert!(loopback.redirect_uri().starts_with("http://127.0.0.1:"));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            visit(&loopback, "/favicon.ico");
            visit(&loopback, "/callback?code=the-code&state=st");
        });
        assert_eq!(loopback.wait("st", Duration::from_secs(5)).unwrap(), "the-code");
    });
}

#[test]
fn the_loopback_refuses_a_wrong_state_and_reports_the_servers_error() {
    let loopback = Loopback::bind(None).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| visit(&loopback, "/callback?code=x&state=other"));
        assert!(matches!(loopback.wait("st", Duration::from_secs(5)), Err(Error::Failed(_))));
    });
    let loopback = Loopback::bind(None).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| visit(&loopback, "/callback?error=access_denied&error_description=No&state=st"));
        let err = loopback.wait("st", Duration::from_secs(5)).unwrap_err();
        assert_eq!(err, Error::Failed("The server refused the sign-in: No".into()));
    });
    assert!(matches!(Loopback::bind(None).unwrap().wait("st", Duration::from_millis(100)), Err(Error::Failed(_))));
}

#[test]
fn a_taken_preferred_port_falls_back_to_another() {
    let first = Loopback::bind(None).unwrap();
    let second = Loopback::bind(Some(first.port())).unwrap();
    assert_ne!(first.port(), second.port());
}

#[test]
fn the_code_is_exchanged_with_the_verifier() {
    let dir = tempfile::tempdir().unwrap();
    let http = fake(
        dir.path(),
        &[("https://auth.test/token", 200, r#"{"access_token":"at","refresh_token":"rt","expires_in":3600}"#)],
    );
    let pkce = Pkce::from_verifier("verifier".into());
    let grant = exchange_code(&http, &found(), &client(), "the-code", &pkce).unwrap();
    assert_eq!((grant.access.as_str(), grant.refresh.as_deref()), ("at", Some("rt")));
    assert!(grant.expires_at.unwrap() > now() + 3000);
    let sent = log(dir.path());
    for part in ["grant_type=authorization_code", "code=the-code", "code_verifier=verifier", "client_id=client-1"] {
        assert!(sent.contains(part), "{part} in {sent}");
    }
    assert!(!format!("{grant:?}").contains("at\""));
}

#[test]
fn a_refresh_keeps_the_refresh_token_the_server_doesnt_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let http = fake(dir.path(), &[("https://auth.test/token", 200, r#"{"access_token":"new","expires_in":60}"#)]);
    let old = Grant { access: "old".into(), refresh: Some("rt".into()), expires_at: Some(1) };
    assert!(old.stale_at(now()));
    let grant = refresh(&http, &found(), &client(), &old).unwrap();
    assert_eq!((grant.access.as_str(), grant.refresh.as_deref()), ("new", Some("rt")));
    let sent = log(dir.path());
    assert!(sent.contains("grant_type=refresh_token") && sent.contains("refresh_token=rt"), "{sent}");
    assert!(!Grant { access: "a".into(), refresh: None, expires_at: Some(now() + 3600) }.stale_at(now()));
    assert!(!Grant { access: "a".into(), refresh: None, expires_at: None }.stale_at(now()));
}

#[test]
fn a_refused_refresh_means_signing_in_again_and_a_redirect_error_is_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let old = Grant { access: "old".into(), refresh: Some("rt".into()), expires_at: None };
    let http = fake(dir.path(), &[("https://auth.test/token", 400, r#"{"error":"invalid_grant"}"#)]);
    assert_eq!(refresh(&http, &found(), &client(), &old), Err(Error::SignInAgain));
    let http = fake(
        dir.path(),
        &[("https://auth.test/token", 400, r#"{"error":"invalid_request","error_description":"Bad redirect_uri"}"#)],
    );
    let pkce = Pkce::new();
    assert_eq!(exchange_code(&http, &found(), &client(), "c", &pkce), Err(Error::RedirectMismatch));
    let none = Grant { access: "old".into(), refresh: None, expires_at: None };
    assert_eq!(refresh(&http, &found(), &client(), &none), Err(Error::SignInAgain));
}
