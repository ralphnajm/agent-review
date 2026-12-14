use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use ar_data::{Actor, Hub};
use ar_tasks::connection::ConnectionAction;
use ar_tasks::{Assignee, Status};

use super::*;

fn answer(file: &str, status: u16) -> Response {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    Response { retry_after: None, status, body: std::fs::read_to_string(path).unwrap() }
}

fn data(file: &str) -> Value {
    answer(file, 200).json().unwrap()["data"].clone()
}

#[test]
fn the_viewer_and_the_teams_come_from_the_answer() {
    let workspace = parse(&answer("viewer_and_teams.json", 200), "lin_api_x").unwrap();
    assert_eq!(workspace.viewer.login.as_deref(), Some("ada"));
    assert_eq!(workspace.viewer.id, "7a1c0f3e-5d2b-4e8a-9c61-0b2f4d8e1a35");
    let keys: Vec<_> = workspace.teams.iter().map(|team| team.key.as_str()).collect();
    assert_eq!(keys, ["WW", "OPS"]);
}

#[test]
fn a_refused_key_is_rejected_and_other_failures_are_not() {
    for status in [400, 401] {
        let refused = parse(&answer("not_authenticated.json", status), "lin_api_x");
        assert!(matches!(&refused, Err(Failure::Rejected(message)) if message.contains("not authenticated")));
    }
    let down = parse(&Response { retry_after: None, status: 503, body: "upstream down".into() }, "lin_api_x");
    assert!(matches!(down, Err(Failure::Failed(_))));
    // A malformed query is a 400 too, but it isn't the key's fault.
    let bad = Response {
        retry_after: None,
        status: 400,
        body: r#"{"errors":[{"message":"Syntax Error","extensions":{"code":"GRAPHQL_PARSE_FAILED"}}]}"#.into(),
    };
    assert!(matches!(parse(&bad, "lin_api_x"), Err(Failure::Failed(_))));
}

#[test]
fn the_rate_limit_is_a_failure_to_try_again_not_a_refused_key() {
    let limited = parse(&answer("ratelimited.json", 400), "lin_api_x");
    assert!(matches!(&limited, Err(Failure::Failed(message)) if message.contains("rate limit")), "{limited:?}");
}

#[test]
fn what_linear_echoes_of_the_key_never_reaches_the_message() {
    let response = Response {
        retry_after: None,
        status: 401,
        body: r#"{"errors":[{"message":"bad key lin_api_SECRET"}]}"#.into(),
    };
    let Err(Failure::Rejected(message)) = parse(&response, "lin_api_SECRET") else { panic!("not rejected") };
    assert!(!message.contains("SECRET"), "{message}");
}

#[test]
fn it_has_no_status_to_report_without_a_key() {
    let without = LinearConnector::new(Arc::new(|| None));
    assert_eq!(without.status(), ConnectorStatus::NeedsSignIn);
    let with = LinearConnector::new(Arc::new(|| Some("k".into())));
    assert!(matches!(with.status(), ConnectorStatus::Synced { .. }));
    assert_eq!(with.name(), "linear");
}

#[test]
fn the_reference_data_gives_each_teams_states_in_linears_order() {
    let found = wire::reference(&data("reference.json"));
    assert_eq!(found.viewer.as_ref().and_then(|viewer| viewer.login.as_deref()), Some("ada"));
    let ww = &found.teams[0];
    let names: Vec<_> = ww.states.iter().map(|state| state.name.as_str()).collect();
    assert_eq!(names, ["Backlog", "Todo", "In Progress", "In Review", "QA", "Done", "Canceled"]);
    assert_eq!(found.users.len(), 3);
    assert_eq!(found.users[1].avatar.as_deref(), Some("https://example.test/grace.png"));
    assert_eq!(found.next_users, None);
}

#[test]
fn an_issue_is_read_with_its_comments_and_what_it_refers_to() {
    let page = wire::issues(&data("issues_page1.json"));
    assert_eq!(page.next.as_deref(), Some("cursor-1"));
    let (one, two) = (&page.tickets[0], &page.tickets[1]);
    assert_eq!(
        (one.key.as_str(), one.priority, one.previous_keys.as_slice()),
        ("WW-1", 2, ["OPS-7".to_owned()].as_slice())
    );
    assert_eq!(one.state.as_ref().map(|state| state.name.as_str()), Some("In Progress"));
    assert_eq!(one.updated - one.created, 9 * 24 * 60 * 60 + 60 * 60);
    assert_eq!(page.comments.len(), 2);
    assert_eq!(page.comments[0].issue, "iss-1");
    // Only a `blocks` relation blocks; a related issue doesn't.
    assert_eq!((two.parent.as_deref(), two.blocked_by.as_slice()), (Some("iss-1"), ["iss-3".to_owned()].as_slice()));
    assert_eq!(two.description, "");
    let last = wire::issues(&data("issues_page2.json"));
    assert_eq!(last.next, None);
    assert!(last.tickets[1].archived && !last.tickets[0].archived);
    let changed = wire::comments(&data("comments.json"));
    assert_eq!((changed.comments[0].issue.as_str(), changed.newest.is_some()), ("iss-3", true));
}

#[test]
fn queries_name_their_operations_and_the_key_stays_out_of_them() {
    let request = queries::import_page(&["t1".into()], "2026-09-15T00:00:00Z", Some("c1"), "lin_api_SECRET");
    let shown = format!("{request:?}");
    assert!(!shown.contains("SECRET"), "{shown}");
    assert_eq!(wire::iso(1_797_000_000), "2026-12-11T14:40:00Z");
}

/// A `curl` that answers as `scripts/fake-curl.sh` does, with Linear in `stage` (what the
/// recorded answers say), and keeps what it was asked in `state`.
fn linear(dir: &Path, stage: &str) -> Http {
    let folder = dir.join("state");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("linear-stage"), stage).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fake-curl.sh");
    let program = dir.join("curl");
    std::fs::write(
        &program,
        format!("#!/bin/sh\nexport XDG_STATE_HOME='{}'\nexec '{}' \"$@\"\n", folder.display(), fake.display()),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    Http::with_curl(program)
}

fn asked(dir: &Path) -> Vec<String> {
    let ops = std::fs::read_to_string(dir.join("state/fake-curl.ops")).unwrap_or_default();
    ops.lines().map(str::to_owned).collect()
}

const KEY: &str = "lin_api_good";
const WW: &str = "3f0d8c2a-1b64-4c1e-8a57-9e2d6b4f7c10";
const NOW: i64 = 1_797_000_000;

/// A hub with Linear connected and team WW chosen, as the Settings do.
fn connected() -> Hub {
    let hub = Hub::in_memory().unwrap();
    hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: Host::Linear }).unwrap();
    hub.apply(&Actor::Operator, &ConnectionAction::SetTeam { host: Host::Linear, team: WW.into(), on: true }).unwrap();
    hub
}

/// One pull as the connector makes it, with the app's side read from `hub`: what it returns is
/// applied as the connector, and the cursor comes back.
fn pull(hub: &Hub, http: &Http, cursor: Cursor, now: i64, fresh: Vec<String>) -> Result<Cursor, Failure> {
    let linked = hub.read(|read| connection(read, Host::Linear)).unwrap().unwrap();
    let stored = |id: &str| hub.read(|read| task_by_remote(read, Host::Linear, id)).unwrap().is_some();
    let open = || hub.read(|read| open_remote_ids(read, Host::Linear)).unwrap().into_iter().map(|(_, id)| id).collect();
    let mut env = Env { now, connection: &linked, cursor, stored: &stored, fresh, open: &open };
    let actions = run(http, KEY, &mut env)?;
    let connector = Actor::Connector { name: "linear".into() };
    for action in actions {
        hub.apply(&connector, &*action).unwrap();
    }
    Ok(env.cursor)
}

fn task(hub: &Hub, remote: &str) -> Option<Task> {
    hub.read(|read| task_by_remote(read, Host::Linear, remote)).unwrap()
}

#[test]
fn the_import_goes_page_by_page_then_follows_changes_and_archives_what_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();

    // The first pull checks the key, reads the reference data and one page of issues.
    let http = linear(dir.path(), "");
    let cursor = pull(&hub, &http, Cursor::default(), NOW, Vec::new()).unwrap();
    assert_eq!(asked(dir.path()), ["Workspace", "Reference", "Issues", "IssuesById"]);
    assert_eq!(cursor.import.as_ref().and_then(|import| import.after.as_deref()), Some("cursor-1"));
    assert!(cursor.teams.is_empty(), "the import isn't done");
    let one = task(&hub, "iss-1").unwrap();
    assert_eq!((one.key().as_str(), one.status), ("WW-1", Status::InDevelopment));
    let linked = hub.read(|read| connection(read, Host::Linear)).unwrap().unwrap();
    assert_eq!(linked.viewer.as_ref().and_then(|viewer| viewer.login.as_deref()), Some("ada"));
    assert_eq!(linked.states[WW].states.len(), 7);
    // The assignee is the viewer, so the operator; its creator a teammate made a person.
    assert_eq!(one.assignee, Assignee::operator());
    assert_eq!(one.created_by, ar_tasks::Actor::Person { id: "grace-hopper".into() });
    // The blocker it refers to was fetched before it, though it isn't on this page.
    let two = task(&hub, "iss-2").unwrap();
    assert_eq!((two.parent, two.blocked_by.clone()), (Some(one.id), vec![task(&hub, "iss-3").unwrap().id]));

    // The next page finishes the import: mid-import the key isn't asked about again.
    let cursor = pull(&hub, &http, cursor, NOW + 1, Vec::new()).unwrap();
    assert_eq!(&asked(dir.path())[4..], ["Issues"]);
    assert!(cursor.import.is_none() && cursor.teams.contains(WW) && cursor.issues_after.is_some());
    let four = task(&hub, "iss-4").unwrap();
    assert!(four.deleted && four.status == Status::Done, "archived and done there");
    let people = hub.read(ar_tasks::people::all).unwrap();
    let names: Vec<_> = people.iter().map(|person| person.name.as_str()).collect();
    assert_eq!(names, ["You", "Grace Hopper", "Linus Torvalds"], "the viewer is the operator, not a person");
    let history = hub.read(|read| ar_tasks::data::history(read, one.id)).unwrap();
    assert_eq!(
        history.iter().filter(|entry| matches!(entry.change, ar_tasks::history::Change::Comment { .. })).count(),
        2
    );

    // Nothing changed: the poll asks and stores nothing new.
    let before = asked(dir.path()).len();
    let still = pull(&hub, &http, cursor.clone(), NOW + 60, Vec::new()).unwrap();
    assert_eq!(&asked(dir.path())[before..], ["Workspace", "Issues", "Comments"]);
    assert_eq!(still.issues_after, cursor.issues_after);

    // Linear changed WW-1 and a comment came in.
    let http = linear(dir.path(), "updated");
    let cursor = pull(&hub, &http, still, NOW + 120, Vec::new()).unwrap();
    let one = task(&hub, "iss-1").unwrap();
    assert_eq!(
        (one.status, one.remote_state.as_ref().map(|state| state.name.as_str())),
        (Status::InDevelopment, Some("QA"))
    );
    assert_eq!(cursor.issues_after, Some(wire::seconds(&Value::from("2026-12-12T08:00:00.000Z")).unwrap()));
    let said = |id: TaskId| {
        hub.read(|read| ar_tasks::data::history(read, id))
            .unwrap()
            .iter()
            .filter(|entry| matches!(entry.change, ar_tasks::history::Change::Comment { .. }))
            .count()
    };
    assert_eq!((said(one.id), said(task(&hub, "iss-3").unwrap().id)), (3, 1));

    // A quarter of an hour on, the open tickets are asked for: WW-2 isn't returned any more.
    let http = linear(dir.path(), "");
    let before = asked(dir.path()).len();
    let cursor = pull(&hub, &http, cursor, NOW + 20 * 60, Vec::new()).unwrap();
    assert!(asked(dir.path())[before..].contains(&"IssuesById".to_owned()));
    assert_eq!(cursor.archive_at, NOW + 20 * 60);
    assert!(task(&hub, "iss-2").unwrap().deleted, "gone from Linear is archived here");
    assert!(!task(&hub, "iss-1").unwrap().deleted && !task(&hub, "iss-3").unwrap().deleted);
}

#[test]
fn the_ticket_on_screen_is_read_again_and_answers_the_request_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let http = linear(dir.path(), "");
    let mut cursor = Cursor::default();
    for step in 0..2 {
        cursor = pull(&hub, &http, cursor, NOW + step, Vec::new()).unwrap();
    }
    let id = task(&hub, "iss-1").unwrap().id;
    hub.apply(&Actor::App, &HostedAction::Refresh { task: id }).unwrap();
    assert_eq!(hub.read(requests).unwrap().len(), 1);
    let before = asked(dir.path()).len();
    // The hub stamps a request with the real time, so the read that answers it starts after that.
    let later = jiff::Timestamp::now().as_second() + 1;
    pull(&hub, &http, cursor, later, vec!["iss-1".into()]).unwrap();
    assert!(asked(dir.path())[before..].contains(&"IssuesById".to_owned()));
    assert_eq!(hub.read(requests).unwrap().len(), 0);
}

#[test]
fn nothing_is_pulled_until_a_team_is_chosen_and_a_chosen_one_is_imported_alone() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::in_memory().unwrap();
    hub.apply(&Actor::App, &ConnectionAction::TokenSaved { host: Host::Linear }).unwrap();
    let http = linear(dir.path(), "");
    let cursor = pull(&hub, &http, Cursor::default(), NOW, Vec::new()).unwrap();
    assert_eq!(asked(dir.path()), ["Workspace"], "only the key is checked");
    assert_eq!(cursor, Cursor::default());
    assert_eq!(hub.read(ar_tasks::people::all).unwrap().len(), 1);
}

#[test]
fn a_rate_limit_and_a_refused_key_are_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let limited = linear(dir.path(), "ratelimited");
    let error = pull(&hub, &limited, Cursor::default(), NOW, Vec::new()).unwrap_err();
    assert!(matches!(&error, Failure::Failed(message) if message.contains("rate limit")), "{error:?}");
    let refused = run(
        &linear(dir.path(), ""),
        "lin_api_bad",
        &mut Env {
            now: NOW,
            connection: &Connection::new(Host::Linear),
            cursor: Cursor::default(),
            stored: &|_| false,
            fresh: Vec::new(),
            open: &Vec::<String>::new,
        },
    );
    assert!(matches!(refused, Err(Failure::Rejected(_))));
}

#[test]
fn the_cursor_round_trips_and_a_team_dropped_from_the_scope_stops_being_followed() {
    let mut cursor = Cursor::default();
    cursor.teams.insert("a".into());
    cursor.issues_after = Some(5);
    let json = serde_json::to_value(&cursor).unwrap();
    assert_eq!(Cursor::of(Some(&json)), cursor);
    assert_eq!(Cursor::of(None), Cursor::default());
    let wanted: BTreeSet<String> = ["a".to_owned()].into();
    assert!(!cursor.busy(&wanted));
    let more: BTreeSet<String> = ["a".to_owned(), "b".to_owned()].into();
    assert!(cursor.busy(&more), "a team just chosen is imported at once");
    cursor.comments_page = Some("p".into());
    assert!(cursor.busy(&wanted), "a page to go is pulled at once");
}
