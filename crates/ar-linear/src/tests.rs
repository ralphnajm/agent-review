use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use ar_data::{Actor, Hub};
use ar_tasks::connection::ConnectionAction;
use ar_tasks::hosted::{open_project_ids, open_remote_ids, project_by_remote};
use ar_tasks::{Assignee, Status};

use super::*;

fn answer(file: &str, status: u16) -> Response {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    Response::new(status, std::fs::read_to_string(path).unwrap())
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
    let down = parse(&Response::new(503, "upstream down"), "lin_api_x");
    assert!(matches!(down, Err(Failure::Failed(_))));
    // A malformed query is a 400 too, but it isn't the key's fault.
    let bad =
        Response::new(400, r#"{"errors":[{"message":"Syntax Error","extensions":{"code":"GRAPHQL_PARSE_FAILED"}}]}"#);
    assert!(matches!(parse(&bad, "lin_api_x"), Err(Failure::Failed(_))));
}

#[test]
fn the_rate_limit_is_a_failure_to_try_again_not_a_refused_key() {
    let limited = parse(&answer("ratelimited.json", 400), "lin_api_x");
    assert!(matches!(&limited, Err(Failure::Failed(message)) if message.contains("rate limit")), "{limited:?}");
}

#[test]
fn what_linear_echoes_of_the_key_never_reaches_the_message() {
    let response = Response::new(401, r#"{"errors":[{"message":"bad key lin_api_SECRET"}]}"#);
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
    let states = wire::states(&data("states.json"));
    assert_eq!(states.next, None);
    let teams = wire::teams(states.found);
    let ww = teams.iter().find(|team| team.id == WW).unwrap();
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
    let said = wire::comments(&data("issue_comments.json"));
    assert_eq!(said.comments.len(), 2);
    assert_eq!(said.comments[0].issue, "iss-1");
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
    pull_paced(&Pacer::new(Duration::ZERO), hub, http, cursor, now, fresh)
}

/// What the requests asked, the question without the key: one entry for each.
fn bodies(dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(dir.join("state/fake-curl.bodies")).unwrap_or_default();
    text.split("\n--\n").filter(|body| !body.trim().is_empty()).map(str::to_owned).collect()
}

/// [`pull`] through `pacer`, which is kept from one pull to the next as the connector's is.
fn pull_paced(
    pacer: &Pacer,
    hub: &Hub,
    http: &Http,
    cursor: Cursor,
    now: i64,
    fresh: Vec<String>,
) -> Result<Cursor, Failure> {
    let linked = hub.read(|read| connection(read, Host::Linear)).unwrap().unwrap();
    let stored = |id: &str| hub.read(|read| task_by_remote(read, Host::Linear, id)).unwrap().is_some();
    let open = || hub.read(|read| open_remote_ids(read, Host::Linear)).unwrap().into_iter().map(|(_, id)| id).collect();
    let stored_project = |id: &str| hub.read(|read| project_by_remote(read, Host::Linear, id)).unwrap().is_some();
    let open_projects = || hub.read(|read| open_project_ids(read, Host::Linear)).unwrap();
    let mut env = Env {
        now,
        connection: &linked,
        cursor,
        stored: &stored,
        fresh,
        open: &open,
        stored_project: &stored_project,
        open_projects: &open_projects,
    };
    let actions = run(&Net { http, pacer, key: KEY }, &mut env)?;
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

    // The first pull checks the key, reads the reference data (users, then states) and one page of issues.
    let http = linear(dir.path(), "");
    let cursor = pull(&hub, &http, Cursor::default(), NOW, Vec::new()).unwrap();
    assert_eq!(
        asked(dir.path()),
        ["Workspace", "Reference", "States", "ProjectStatuses", "Issues", "ProjectsById", "IssuesById"]
    );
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

    // The comments of that page are read next, apart from its issues; mid-import the key isn't
    // asked about again.
    let cursor = pull(&hub, &http, cursor, NOW + 1, Vec::new()).unwrap();
    assert_eq!(&asked(dir.path())[7..], ["IssueComments"]);
    assert!(cursor.import.as_ref().is_some_and(|import| import.comments.is_none()));
    // Then the next page of issues, and its comments finish the import.
    let cursor = pull(&hub, &http, cursor, NOW + 2, Vec::new()).unwrap();
    assert_eq!(&asked(dir.path())[8..], ["Issues"]);
    assert!(cursor.import.as_ref().is_some_and(|import| import.issues_done && import.comments.is_some()));
    let cursor = pull(&hub, &http, cursor, NOW + 3, Vec::new()).unwrap();
    assert_eq!(&asked(dir.path())[9..], ["IssueComments"]);
    assert!(cursor.import.is_none() && cursor.teams.contains(WW) && cursor.issues_after.is_some());
    // WW-1's project came by id with it, so the ticket is in a project already.
    let project = hub.read(|read| project_by_remote(read, Host::Linear, "proj-1")).unwrap().unwrap();
    assert_eq!(task(&hub, "iss-1").unwrap().project, Some(project.id));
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

    // The projects come next, a page of them and a page of their updates at a time.
    let mut cursor = cursor;
    let before = asked(dir.path()).len();
    for step in 4..8 {
        cursor = pull(&hub, &http, cursor, NOW + step, Vec::new()).unwrap();
    }
    assert_eq!(&asked(dir.path())[before..], ["Projects", "ProjectUpdates", "Projects", "ProjectUpdates"]);
    assert!(cursor.projects_import.is_none() && cursor.projects_after.is_some() && cursor.updates_after.is_some());
    #[allow(clippy::redundant_closure_for_method_calls)]
    let by_name = |name: &str| {
        hub.read(|read| read.all::<ar_tasks::Project>()).unwrap().into_iter().find(|project| project.name == name)
    };
    let website = by_name("Website relaunch").unwrap();
    assert_eq!(website.status, ar_tasks::ProjectStatus::Started);
    assert_eq!(website.description, "Relaunch the **marketing** site.");
    assert_eq!(website.lead, Some(ar_tasks::model::Party::Person { id: "grace-hopper".into() }));
    // A project without content has its summary; an archived one is archived.
    assert_eq!(by_name("Mobile app").unwrap().description, "A first version for phones");
    assert!(by_name("Old experiment").unwrap().archived);
    let updates = hub.read(|read| ar_tasks::project_updates::updates(read, website.id)).unwrap();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].health, ar_tasks::Health::AtRisk);
    assert!(
        updates[0].edited.is_some()
            && updates[1].author == ar_tasks::model::Party::Person { id: "grace-hopper".into() }
    );
    let conn = hub.read(|read| connection(read, Host::Linear)).unwrap().unwrap();
    assert_eq!(conn.project_status_id(ar_tasks::ProjectStatus::Paused), Some("ps-paused"));

    // Nothing changed: the poll asks and stores nothing new.
    let before = asked(dir.path()).len();
    let still = pull(&hub, &http, cursor.clone(), NOW + 60, Vec::new()).unwrap();
    assert_eq!(
        &asked(dir.path())[before..],
        ["Workspace", "Issues", "Comments", "ChangedProjects", "ChangedProjectUpdates"]
    );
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
    // The project was renamed there and a new update was written on it.
    assert!(by_name("Website relaunch (live)").is_some() && by_name("Website relaunch").is_none());
    assert_eq!(hub.read(|read| ar_tasks::project_updates::updates(read, website.id)).unwrap().len(), 3);

    // A quarter of an hour on, the open tickets are asked for: WW-2 isn't returned any more.
    let http = linear(dir.path(), "");
    let before = asked(dir.path()).len();
    let cursor = pull(&hub, &http, cursor, NOW + 20 * 60, Vec::new()).unwrap();
    assert!(asked(dir.path())[before..].contains(&"IssuesById".to_owned()));
    assert_eq!(cursor.archive_at, NOW + 20 * 60);
    assert!(asked(dir.path())[before..].contains(&"ProjectsById".to_owned()));
    assert_eq!(cursor.archive_projects_at, NOW + 20 * 60);
    assert!(task(&hub, "iss-2").unwrap().deleted, "gone from Linear is archived here");
    assert!(!task(&hub, "iss-1").unwrap().deleted && !task(&hub, "iss-3").unwrap().deleted);
}

#[test]
fn the_ticket_on_screen_is_read_again_and_answers_the_request_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let http = linear(dir.path(), "");
    let mut cursor = Cursor::default();
    for step in 0..4 {
        cursor = pull(&hub, &http, cursor, NOW + step, Vec::new()).unwrap();
    }
    assert!(cursor.import.is_none(), "imported");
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
    let http = linear(dir.path(), "");
    let refused = run(
        &Net { http: &http, pacer: &Pacer::new(Duration::ZERO), key: "lin_api_bad" },
        &mut Env {
            now: NOW,
            connection: &Connection::new(Host::Linear),
            cursor: Cursor::default(),
            stored: &|_| false,
            fresh: Vec::new(),
            open: &Vec::<String>::new,
            stored_project: &|_| false,
            open_projects: &Vec::<String>::new,
        },
    );
    assert!(matches!(refused, Err(Failure::Rejected(_))));
}

#[test]
fn the_cursor_round_trips_and_a_team_dropped_from_the_scope_stops_being_followed() {
    let mut cursor = Cursor::default();
    cursor.teams.insert("a".into());
    cursor.issues_after = Some(5);
    cursor.projects_after = Some(5);
    let json = serde_json::to_value(&cursor).unwrap();
    assert_eq!(Cursor::of(Some(&json)), cursor);
    assert_eq!(Cursor::of(None), Cursor::default());
    let wanted: BTreeSet<String> = ["a".to_owned()].into();
    assert!(!cursor.busy(&wanted));
    let unread = Cursor { projects_after: None, ..cursor.clone() };
    assert!(unread.busy(&wanted), "the projects of the teams aren't read yet");
    let more: BTreeSet<String> = ["a".to_owned(), "b".to_owned()].into();
    assert!(cursor.busy(&more), "a team just chosen is imported at once");
    cursor.comments_page = Some("p".into());
    assert!(cursor.busy(&wanted), "a page to go is pulled at once");
}

/// The pulls an import takes (its pages, and their comments), the cursor at the end.
fn imported(dir: &Path, hub: &Hub, http: &Http) -> Cursor {
    let mut cursor = Cursor::default();
    for step in 0..8 {
        cursor = pull(hub, http, cursor, NOW + step, Vec::new()).unwrap();
    }
    assert!(cursor.import.is_none() && cursor.projects_import.is_none(), "imported: {:?}", asked(dir));
    cursor
}

/// A quarter of Linear's cap of 10,000 points a query.
const COMPLEXITY_BUDGET: f64 = 2_500.0;

// Linear's complexity formula: a property is 0.1 point, an object 1, and a connection multiplies
// what it holds by its page size (50 without one).
#[derive(Debug)]
struct Field {
    name: String,
    first: Option<f64>,
    children: Vec<Field>,
}

fn tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let (mut out, mut at) = (Vec::new(), 0);
    while at < chars.len() {
        match chars[at] {
            '{' | '}' => {
                out.push(chars[at].to_string());
                at += 1;
            }
            '(' => {
                let (start, mut depth) = (at, 0);
                loop {
                    depth += i32::from(chars[at] == '(') - i32::from(chars[at] == ')');
                    if depth == 0 {
                        break;
                    }
                    at += 1;
                }
                out.push(chars[start..=at].iter().collect());
                at += 1;
            }
            c if c.is_whitespace() || c == ',' => at += 1,
            _ => {
                let start = at;
                while at < chars.len() && !matches!(chars[at], '{' | '}' | '(' | ',') && !chars[at].is_whitespace() {
                    at += 1;
                }
                out.push(chars[start..at].iter().collect());
            }
        }
    }
    out
}

fn selection(tokens: &[String], at: &mut usize) -> Vec<Field> {
    let mut fields = Vec::new();
    while tokens[*at] != "}" {
        let name = tokens[*at].clone();
        *at += 1;
        let mut first = None;
        if tokens[*at].starts_with('(') {
            let args = &tokens[*at];
            first = args
                .split("first:")
                .nth(1)
                .and_then(|rest| rest.trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse::<f64>().ok());
            *at += 1;
        }
        let mut children = Vec::new();
        if tokens[*at] == "{" {
            *at += 1;
            children = selection(tokens, at);
        }
        fields.push(Field { name, first, children });
    }
    *at += 1;
    fields
}

fn points(fields: &[Field]) -> f64 {
    fields
        .iter()
        .map(|field| {
            if field.children.is_empty() {
                return 0.1;
            }
            let connection = field.children.iter().any(|child| child.name == "nodes");
            if !connection {
                return 1.0 + points(&field.children);
            }
            let size = field.first.unwrap_or(50.0);
            field
                .children
                .iter()
                .map(|child| {
                    if child.name == "nodes" {
                        size * (1.0 + points(&child.children))
                    } else {
                        1.0 + points(&child.children)
                    }
                })
                .sum()
        })
        .sum()
}

/// What Linear would make of `query`: fragments spread, then the formula, rounded up.
fn complexity(query: &str) -> f64 {
    let (operation, fragments) = query.split_once("fragment ").unwrap_or((query, ""));
    let mut operation = operation.to_owned();
    if let (Some(start), Some(end)) = (fragments.find('{'), fragments.rfind('}')) {
        let name = fragments.split_whitespace().next().unwrap();
        operation = operation.replace(&format!("...{name}"), &fragments[start + 1..end]);
    }
    let tokens = tokens(&operation);
    let mut at = tokens.iter().position(|token| token == "{").unwrap() + 1;
    points(&selection(&tokens, &mut at)).ceil()
}

#[test]
fn every_query_stays_under_a_quarter_of_linears_complexity_cap() {
    let key = "k";
    let teams = vec!["t".to_owned()];
    let ids: Vec<String> = (0..queries::IDS_PER_REQUEST).map(|n| format!("id-{n}")).collect();
    let asked = [
        queries::workspace(key),
        queries::reference(Some("c"), key),
        queries::states(Some("c"), key),
        queries::import_page(&teams, "2026-09-15T00:00:00Z", Some("c"), key),
        queries::changed_issues(&teams, "2026-09-15T00:00:00Z", Some("c"), key),
        queries::changed_comments(&teams, "2026-09-15T00:00:00Z", Some("c"), key),
        queries::issue_comments(&ids, Some("c"), key),
        queries::issues_by_id(&ids, None, key),
        queries::issues_by_id(&ids, Some(&teams), key),
        queries::project_statuses(Some("c"), key),
        queries::import_projects(&teams, Some("c"), key),
        queries::changed_projects(&teams, "2026-09-15T00:00:00Z", Some("c"), key),
        queries::projects_by_id(&ids, key),
        queries::project_updates(&ids, Some("c"), key),
        queries::changed_project_updates(&teams, "2026-09-15T00:00:00Z", Some("c"), key),
    ];
    for request in asked {
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let (name, query) = (body["operationName"].as_str().unwrap(), body["query"].as_str().unwrap());
        let cost = complexity(query);
        assert!(cost <= COMPLEXITY_BUDGET, "{name} costs {cost} points");
        assert!(cost > 1.0, "{name} is estimated");
    }
    // The check bites: the first reference query (250 teams with 100 states each) was far over
    // the cap of 10,000.
    let old = "query Reference($after: String) {
  viewer { id name }
  teams(first: 250) { nodes { id key name states(first: 100) { nodes { id name type color position } } } }
}";
    assert!(complexity(old) > 10_000.0, "{}", complexity(old));
}

#[test]
fn an_answer_with_errors_is_not_stored_and_does_not_move_the_cursor() {
    let partial = answer("issues_partial_error.json", 200);
    assert!(partial.json().unwrap()["data"]["issues"]["nodes"][0]["description"].is_null());
    let refused = answered(&partial, KEY);
    assert!(matches!(&refused, Err(Failure::Failed(message)) if message.contains("Failed to load")), "{refused:?}");

    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let cursor = imported(dir.path(), &hub, &linear(dir.path(), ""));
    let before = task(&hub, "iss-1").unwrap();
    assert_eq!(before.purpose, "The board should follow Linear.");

    // The changes come with errors: nothing is stored, the description stays.
    let http = linear(dir.path(), "partial");
    let linked = hub.read(|read| connection(read, Host::Linear)).unwrap().unwrap();
    let mut env = Env {
        now: NOW + 60,
        connection: &linked,
        cursor: cursor.clone(),
        stored: &|_| true,
        fresh: Vec::new(),
        open: &Vec::<String>::new,
        stored_project: &|_| true,
        open_projects: &Vec::<String>::new,
    };
    let result = run(&Net { http: &http, pacer: &Pacer::new(Duration::ZERO), key: KEY }, &mut env);
    assert!(matches!(&result, Err(Failure::Failed(_))), "{:?}", result.map(|actions| actions.len()));
    assert_eq!(env.cursor, cursor, "the cursor stays where it was");
    assert_eq!(task(&hub, "iss-1").unwrap(), before);
}

#[test]
fn a_rate_limited_import_waits_and_resumes_from_its_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let http = linear(dir.path(), "limit-once");
    let pacer = Pacer::new(Duration::ZERO);
    let first = pull_paced(&pacer, &hub, &http, Cursor::default(), NOW, Vec::new()).unwrap();
    let cursor = pull_paced(&pacer, &hub, &http, first, NOW + 1, Vec::new()).unwrap();
    assert_eq!(cursor.import.as_ref().and_then(|import| import.after.as_deref()), Some("cursor-1"));

    // The second page of issues is answered with HTTP 429 and a Retry-After: the pull fails,
    // and the pacer holds back.
    let limited = pull_paced(&pacer, &hub, &http, cursor.clone(), NOW + 2, Vec::new()).unwrap_err();
    assert!(matches!(&limited, Failure::Failed(message) if message.contains("rate limit")), "{limited:?}");
    let until = pacer.held_until().expect("held after the limit");
    let wait = until.saturating_duration_since(Instant::now());
    assert!(wait > Duration::ZERO && wait <= Duration::from_secs(2), "{wait:?}");
    assert!(task(&hub, "iss-4").is_none(), "nothing of the page that was refused is stored");

    // While it's held, nothing is sent.
    let sent = asked(dir.path()).len();
    assert!(pull_paced(&pacer, &hub, &http, cursor.clone(), NOW + 3, Vec::new()).is_err());
    assert_eq!(asked(dir.path()).len(), sent);

    // When it ends the import resumes at the page it was at, not at the first.
    pacer.release();
    let resumed = pull_paced(&pacer, &hub, &http, cursor, NOW + 4, Vec::new()).unwrap();
    assert!(task(&hub, "iss-4").is_some());
    assert!(resumed.import.as_ref().is_some_and(|import| import.issues_done));
    let pages: Vec<String> = bodies(dir.path()).into_iter().filter(|body| body.contains("query Issues(")).collect();
    assert_eq!(pages.len(), 3, "the first page, the refused one, and its retry");
    assert!(!pages[0].contains("cursor-1") && pages[1].contains("cursor-1") && pages[2].contains("cursor-1"));
}

#[test]
fn an_issue_with_more_comments_than_a_page_has_them_all() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let http = linear(dir.path(), "many-comments");
    let mut cursor = pull(&hub, &http, Cursor::default(), NOW, Vec::new()).unwrap();
    // The comments are read after the issues, a page at a time, before the next page of issues.
    cursor = pull(&hub, &http, cursor, NOW + 1, Vec::new()).unwrap();
    let step = cursor.import.as_ref().and_then(|import| import.comments.as_ref()).expect("a page of comments to go");
    assert_eq!(step.after.as_deref(), Some("comments-2"));
    cursor = pull(&hub, &http, cursor, NOW + 2, Vec::new()).unwrap();
    let import = cursor.import.as_ref().unwrap();
    assert!(import.comments.is_none() && import.after.as_deref() == Some("cursor-1"));
    let one = task(&hub, "iss-1").unwrap();
    let said = hub
        .read(|read| ar_tasks::data::history(read, one.id))
        .unwrap()
        .iter()
        .filter(|entry| matches!(entry.change, ar_tasks::history::Change::Comment { .. }))
        .count();
    assert_eq!(said, 35, "all of them, not the first page");
}

#[test]
fn a_team_turned_off_mid_import_is_not_fetched_any_more() {
    const OPS: &str = "b84e1d7c-62a9-4f30-a1d5-3c7e90f2b684";
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    hub.apply(&Actor::Operator, &ConnectionAction::SetTeam { host: Host::Linear, team: OPS.into(), on: true }).unwrap();
    let http = linear(dir.path(), "");
    let cursor = pull(&hub, &http, Cursor::default(), NOW, Vec::new()).unwrap();
    let first = bodies(dir.path()).into_iter().find(|body| body.contains("query Issues(")).unwrap();
    assert!(first.contains(WW) && first.contains(OPS));

    hub.apply(&Actor::Operator, &ConnectionAction::SetTeam { host: Host::Linear, team: OPS.into(), on: false })
        .unwrap();
    let cursor = pull(&hub, &http, cursor, NOW + 1, Vec::new()).unwrap();
    let import = cursor.import.as_ref().unwrap();
    assert_eq!(import.teams, [WW]);
    let asked_now = bodies(dir.path());
    let last = asked_now.last().unwrap();
    // It starts again for the team that's left: its page cursor was for the question about both.
    assert!(last.contains("query Issues(") && last.contains(WW), "{last}");
    assert!(!last.contains(OPS) && !last.contains("cursor-1"), "{last}");
}

/// A stored ticket of team WW, remote id `id`.
fn stored_ticket(id: &str, n: u32) -> PulledTicket {
    PulledTicket {
        id: id.into(),
        key: format!("WW-{n}"),
        url: None,
        team: WW.into(),
        title: format!("Ticket {n}"),
        description: String::new(),
        state: None,
        assignee: None,
        creator: None,
        subscribers: Vec::new(),
        priority: 3,
        parent: None,
        blocked_by: Vec::new(),
        previous_keys: Vec::new(),
        project: None,
        created: 1_000,
        updated: 2_000,
        archived: false,
    }
}

/// `count` tickets `t-01`.. stored as a pull stores them.
fn store_tickets(hub: &Hub, count: u32) -> Vec<String> {
    let ids: Vec<String> = (1..=count).map(|n| format!("t-{n:02}")).collect();
    let mut page = Pulled::new(Host::Linear);
    page.tickets = ids.iter().zip(1..).map(|(id, n)| stored_ticket(id, n)).collect();
    hub.apply(&Actor::Connector { name: "linear".into() }, &HostedAction::store(page)).unwrap();
    ids
}

/// A cursor of an import that's done, whose times are `at`.
fn following(at: i64) -> Cursor {
    Cursor {
        teams: [WW.to_owned()].into(),
        issues_after: Some(at),
        comments_after: Some(at),
        reference_at: at,
        archive_at: at,
        projects_after: Some(at),
        updates_after: Some(at),
        archive_projects_at: at,
        ..Cursor::default()
    }
}

#[test]
fn a_batch_of_refreshes_answers_only_the_requests_it_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let http = linear(dir.path(), "");
    let ids = store_tickets(&hub, 26);
    for id in &ids {
        hub.apply(&Actor::App, &HostedAction::Refresh { task: task(&hub, id).unwrap().id }).unwrap();
    }
    assert_eq!(hub.read(requests).unwrap().len(), 26);
    // The hub stamps a request with the real time, so a read that starts after that answers it.
    let later = jiff::Timestamp::now().as_second() + 1;
    // A read names at most a batch of ids: the rest of the queue is left.
    let cursor = pull(&hub, &http, following(later), later, ids.clone()).unwrap();
    let left = hub.read(requests).unwrap();
    assert_eq!(left.len(), 1, "{}", ids.len());
    assert_eq!(left[0].task, task(&hub, "t-26").unwrap().id);
    // The next read has it.
    pull(&hub, &http, cursor, later + 1, vec!["t-26".into()]).unwrap();
    assert_eq!(hub.read(requests).unwrap().len(), 0);
}

#[test]
fn the_archive_pass_goes_on_where_it_was_though_the_tickets_it_archived_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let http = linear(dir.path(), "");
    let ids = store_tickets(&hub, 30);
    let later = jiff::Timestamp::now().as_second() + 1;
    // Linear returns none of the first batch of 25 (it answers about other issues): archived.
    let cursor = pull(&hub, &http, Cursor { archive_at: 0, ..following(later) }, later, Vec::new()).unwrap();
    assert!(ids[..25].iter().all(|id| task(&hub, id).unwrap().deleted));
    assert!(ids[25..].iter().all(|id| !task(&hub, id).unwrap().deleted), "not asked about yet");
    assert_eq!(cursor.archive_after.as_deref(), Some("t-25"));
    // The next batch starts after the last id asked about, not 25 rows into what's left.
    let cursor = pull(&hub, &http, cursor, later + 1, Vec::new()).unwrap();
    let batch = bodies(dir.path()).into_iter().rfind(|body| body.contains("query IssuesById(")).unwrap();
    assert!(batch.contains("t-26") && batch.contains("t-30") && !batch.contains("t-25"), "{batch}");
    assert!(ids.iter().all(|id| task(&hub, id).unwrap().deleted), "all checked");
    assert_eq!((cursor.archive_after, cursor.archive_at), (None, later + 1));
}

#[test]
fn projects_statuses_and_updates_are_read_from_their_answers() {
    let statuses = wire::project_statuses(&data("project_statuses.json"));
    let kinds: Vec<_> = statuses.found.iter().map(|status| status.kind.as_str()).collect();
    assert_eq!(kinds, ["backlog", "planned", "started", "paused", "completed", "canceled"]);
    assert_eq!(statuses.found[2].position, 2);

    let first = wire::projects(&data("projects_page1.json"));
    assert_eq!(first.next.as_deref(), Some("cursor-p1"));
    let (website, mobile) = (&first.projects[0], &first.projects[1]);
    assert_eq!((website.start.as_deref(), website.target.as_deref()), (Some("2026-12-01"), Some("2027-02-28")));
    assert_eq!((website.team.as_deref(), website.archived), (Some(WW), false));
    // The summary stands in for content that's empty; no lead is none.
    assert_eq!((mobile.description.as_str(), mobile.lead.clone()), ("A first version for phones", None));
    let last = wire::projects(&data("projects_page2.json"));
    assert!(last.next.is_none() && last.projects[0].archived);
    assert!(first.newest.is_some());

    let updates = wire::project_updates(&data("project_updates.json"));
    assert_eq!(updates.updates.len(), 2);
    assert_eq!(updates.updates[1].health, ar_tasks::Health::AtRisk);
    assert!(updates.updates[1].edited.is_some() && updates.updates[0].edited.is_none());
    assert_eq!(updates.updates[0].project, "proj-1");

    let made = wire::project(&data("project_create.json")["projectCreate"]["project"]).unwrap();
    assert_eq!(made.name, "New project");
    let duplicate = Response::new(400, include_str!("../tests/fixtures/project_create_duplicate.json"));
    assert!(matches!(push::failure(&duplicate, "key"), Ok(Outcome::Rejected { .. })));
}

#[test]
fn a_cursor_from_before_projects_loads_and_starts_their_import() {
    let old = serde_json::json!({"teams": [WW], "issues_after": 5, "comments_after": 5, "reference_at": 5});
    let cursor = Cursor::of(Some(&old));
    assert_eq!((cursor.projects_after, cursor.projects_import.clone(), cursor.updates_after), (None, None, None));
    let dir = tempfile::tempdir().unwrap();
    let hub = connected();
    let next =
        pull(&hub, &linear(dir.path(), ""), Cursor { reference_at: NOW, archive_at: NOW, ..cursor }, NOW, Vec::new())
            .unwrap();
    assert!(next.projects_import.is_some_and(|step| step.after.as_deref() == Some("cursor-p1")));
}
