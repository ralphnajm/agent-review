//! Making tickets for Linear, moving them there, delegating and archiving.
#![allow(clippy::redundant_closure_for_method_calls)]

use super::*;
use crate::connection::Team;
use crate::history::{Change, Field};
use crate::hosted::linear_edits::{IssueCreate, LinearEditAction};
use crate::model::{Assignee, Party};
use crate::remote::Account;
use crate::{NewHost, NewTask, Op, Role, TaskAction};
use ar_data::Applied;

fn team() -> Team {
    Team { id: "team-ww".into(), key: "WW".into(), name: "Workgenius".into() }
}

/// Linear connected as Ada, the operator, with team WW on and its states and people read.
fn connected() -> Hub {
    let hub = hub();
    let verified = ConnectionAction::Verified {
        host: LINEAR,
        viewer: Account { id: "u-ada".into(), login: Some("ada".into()), url: None },
        teams: vec![team()],
        repos: Vec::new(),
        from_cli: false,
    };
    hub.apply(&connector(), &verified).unwrap();
    store(&hub, page(Vec::new()));
    hub
}

fn linear_task(title: &str) -> NewTask {
    NewTask {
        title: title.into(),
        purpose: "Why".into(),
        ready: true,
        host: Some(Box::new(NewHost { host: Some(LINEAR), team: "WW".into(), ..NewHost::default() })),
        ..NewTask::default()
    }
}

fn run(hub: &Hub, op: Op) -> Result<Applied, Error> {
    hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, op))
}

fn make(hub: &Hub, new: NewTask) -> (TaskId, Applied) {
    let action = TaskAction::new(Role::Operator, Op::Create(new));
    let applied = hub.apply(&DataActor::Operator, &action).unwrap();
    (action.take().unwrap().0.created.unwrap(), applied)
}

fn task(hub: &Hub, id: TaskId) -> Task {
    hub.read(|read| read.get::<Task>(&id.key())).unwrap().unwrap()
}

fn kinds(hub: &Hub) -> Vec<String> {
    hub.pending_effects("linear").unwrap().into_iter().map(|effect| effect.kind).collect()
}

fn answer(task: &Task, create: &IssueCreate) -> PulledTicket {
    let mut issue = ticket(create.id.as_str(), "WW-77", "s-back");
    issue.title.clone_from(&task.title);
    issue
}

#[test]
fn a_ticket_made_for_linear_exists_at_once_with_its_id_and_queues_its_creation() {
    let hub = connected();
    let (id, applied) = make(&hub, linear_task("Ship it"));
    let made = task(&hub, id);
    let remote = made.remote.as_ref().unwrap();
    assert_eq!((remote.host, remote.scope.as_deref(), remote.key.as_deref()), (LINEAR, Some("team-ww"), None));
    // The id is a UUID the create carries, and the ticket shows its host's name until the key comes.
    let uuid = remote.id.clone().unwrap();
    assert_eq!(uuid::Uuid::parse_str(&uuid).unwrap().get_version_num(), 4);
    assert_eq!(made.key(), "Linear");
    assert_eq!(applied.effects.len(), 1);
    let create: IssueCreate = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
    assert_eq!(applied.effects[0].kind, "issue.create");
    assert_eq!(
        (create.id.as_str(), create.team.as_str(), create.title.as_str(), create.state.as_deref()),
        (uuid.as_str(), "team-ww", "Ship it", Some("s-todo"))
    );
    assert_eq!((create.priority, create.assignee.clone(), create.parent.clone()), (3, None, None));
    // The payload carries no token.
    assert!(!applied.effects[0].payload.to_string().contains("lin_api"));

    // Linear answers: the key, link and state come in; a local status stays.
    let issue = answer(&made, &create);
    hub.apply(&connector(), &LinearEditAction::IssueCreated { create, issue: issue.clone() }).unwrap();
    let made = task(&hub, id);
    assert_eq!(made.key(), "WW-77");
    assert_eq!(made.remote.as_ref().unwrap().url, issue.url);
    assert_eq!(made.remote_state.as_ref().map(|state| state.name.as_str()), Some("Backlog"));
    assert_eq!(made.status, Status::ToDo);
}

#[test]
fn a_pull_that_finds_the_issue_before_its_answer_lands_on_the_same_row() {
    let hub = connected();
    let (id, applied) = make(&hub, linear_task("Ship it"));
    let create: IssueCreate = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
    store(&hub, page(vec![ticket(&create.id, "WW-77", "s-todo")]));
    let all = hub.read(|read| read.all::<Task>()).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].id, all[0].key().as_str()), (id, "WW-77"));
    // The answer after it changes nothing more.
    let issue = ticket(&create.id, "WW-77", "s-todo");
    hub.apply(&connector(), &LinearEditAction::IssueCreated { create, issue }).unwrap();
    assert_eq!(hub.read(|read| read.all::<Task>()).unwrap().len(), 1);
}

#[test]
fn an_issue_not_yet_created_is_not_missing_from_linear() {
    let hub = connected();
    make(&hub, linear_task("Ship it"));
    let ids = hub.read(|read| open_remote_ids(read, LINEAR)).unwrap();
    assert_eq!(ids, []);
}

#[test]
fn edits_and_comments_before_the_answer_wait_behind_the_creation_in_order() {
    let hub = connected();
    let (id, _) = make(&hub, linear_task("Ship it"));
    run(&hub, Op::Comment { id, text: "First word".into() }).unwrap();
    run(&hub, Op::Edit { id, edit: crate::Edit { title: Some("Better".into()), ..crate::Edit::default() } }).unwrap();
    assert_eq!(kinds(&hub), ["issue.create", "comment.create", "issue.update"]);
}

#[test]
fn a_ticket_is_made_for_linear_with_a_parent_there_and_a_person_or_a_bot_as_its_assignee() {
    let hub = connected();
    let (parent, _) = make(&hub, linear_task("Parent"));
    let mut child = linear_task("Child");
    child.parent = Some(parent);
    child.assignee = Assignee::operator();
    let (_, applied) = make(&hub, child);
    let create: IssueCreate = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
    assert_eq!(create.parent, task(&hub, parent).remote.unwrap().id);
    assert_eq!(create.assignee.as_deref(), Some("u-ada"));

    // A bot is the delegate; Linear sees the operator.
    let mut bot = linear_task("For a bot");
    bot.assignee = Assignee::Bot { id: "hubie".into() };
    crate::participants::store_bot(&hub, "hubie", "Hubie");
    let (id, applied) = make(&hub, bot);
    let made = task(&hub, id);
    assert_eq!(
        (made.assignee.clone(), made.delegate.clone()),
        (Assignee::operator(), Some(Party::Bot { id: "hubie".into() }))
    );
    let create: IssueCreate = serde_json::from_value(applied.effects[0].payload.clone()).unwrap();
    assert_eq!(create.assignee.as_deref(), Some("u-ada"));
    assert_eq!(made.works_for(), Assignee::Bot { id: "hubie".into() });
}

#[test]
fn creating_on_linear_is_refused_with_what_to_do_about_it() {
    let hub = Hub::in_memory().unwrap();
    let why = |hub: &Hub, new: NewTask| run(hub, Op::Create(new)).unwrap_err().to_string();
    assert!(why(&hub, linear_task("A")).contains("Connect Linear in Settings → Integrations"));
    let hub = connected();
    assert!(
        why(
            &hub,
            NewTask {
                host: Some(Box::new(NewHost { team: "NOPE".into(), ..*linear_task("A").host.unwrap() })),
                ..linear_task("A")
            }
        )
        .contains("isn't a Linear team that's on")
    );
    disable_team(&hub);
    assert!(why(&hub, linear_task("A")).contains("Turn on a Linear team"));
    enable_team(&hub);
    let (local, _) = make(&hub, NewTask { title: "Local".into(), ..NewTask::default() });
    let mut child = linear_task("Child");
    child.parent = Some(local);
    assert!(why(&hub, child).contains("parent must be in Linear too"));
    // A local ticket can't be a subtask of a Linear one either.
    let (hosted, _) = make(&hub, linear_task("Hosted"));
    let under = NewTask { title: "Local child".into(), parent: Some(hosted), ..NewTask::default() };
    assert!(why(&hub, under).contains("create it in Linear too"));
    assert_eq!(hub.read(|read| read.all::<Task>()).unwrap().len(), 2, "nothing was made by a refusal");
}

#[test]
fn keep_as_local_clears_the_host_and_drops_what_waited_behind_the_creation() {
    let hub = connected();
    let (id, applied) = make(&hub, linear_task("Ship it"));
    run(&hub, Op::Comment { id, text: "Word".into() }).unwrap();
    run(&hub, Op::Edit { id, edit: crate::Edit { title: Some("Better".into()), ..crate::Edit::default() } }).unwrap();
    hub.apply(&DataActor::Operator, &LinearEditAction::KeepLocal { id: applied.effects[0].id.clone() }).unwrap();
    let kept = task(&hub, id);
    assert!(kept.remote.is_none() && kept.title == "Better" && kept.key() == id.to_string());
    assert_eq!(kinds(&hub), [] as [String; 0]);
    // The comment stays in its history.
    let rows = hub.read(|read| crate::data::history(read, id)).unwrap();
    assert!(rows.iter().any(|entry| matches!(&entry.change, Change::Comment { text, .. } if text == "Word")));
    // Only the creation can be given up this way.
    assert!(hub.apply(&DataActor::Operator, &LinearEditAction::KeepLocal { id: "x".into() }).is_err());
}

#[test]
fn discarding_a_failed_creation_is_keeping_it_local() {
    let hub = connected();
    let (id, applied) = make(&hub, linear_task("Ship it"));
    hub.apply(&DataActor::Operator, &LinearEditAction::Discard { id: applied.effects[0].id.clone() }).unwrap();
    assert!(task(&hub, id).remote.is_none());
}

#[test]
fn moving_a_local_ticket_keeps_its_row_and_key_and_sends_what_was_said_in_order() {
    let hub = connected();
    let (id, _) = make(&hub, NewTask { title: "Local one".into(), purpose: "Why".into(), ..NewTask::default() });
    run(&hub, Op::Comment { id, text: "First".into() }).unwrap();
    run(&hub, Op::Comment { id, text: "Second".into() }).unwrap();
    let before = hub.read(|read| crate::data::history(read, id)).unwrap();
    let moved = hub
        .apply(&DataActor::Operator, &LinearEditAction::MoveToLinear { task: id, team: "workgenius".into() })
        .unwrap();
    assert_eq!(
        moved.effects.iter().map(|effect| effect.kind.as_str()).collect::<Vec<_>>(),
        ["issue.create", "comment.create", "comment.create"]
    );
    assert_eq!(
        moved.effects[1..].iter().map(|effect| effect.payload["body"].as_str().unwrap()).collect::<Vec<_>>(),
        ["First", "Second"]
    );
    let moved_task = task(&hub, id);
    assert_eq!(moved_task.id, id);
    assert_eq!(moved_task.aliases, [id.to_string()]);
    assert_eq!(moved_task.remote.as_ref().unwrap().scope.as_deref(), Some("team-ww"));
    // Its history stays as it was, and the old key still finds it.
    assert_eq!(hub.read(|read| crate::data::history(read, id)).unwrap(), before);
    let found = hub.read(|read| crate::keys::resolve_task(read, &id.to_string())).unwrap();
    assert_eq!(found, Some(id));
    // Once only.
    assert!(hub.apply(&DataActor::Operator, &LinearEditAction::MoveToLinear { task: id, team: "WW".into() }).is_err());
}

#[test]
fn moving_sends_nothing_for_local_subtasks_or_blockers_and_hands_a_bot_over_as_delegate() {
    let hub = connected();
    crate::participants::store_bot(&hub, "hubie", "Hubie");
    let (parent, _) = make(
        &hub,
        NewTask { title: "Parent".into(), assignee: Assignee::Bot { id: "hubie".into() }, ..NewTask::default() },
    );
    let (child, _) = make(&hub, NewTask { title: "Child".into(), parent: Some(parent), ..NewTask::default() });
    let moved =
        hub.apply(&DataActor::Operator, &LinearEditAction::MoveToLinear { task: parent, team: "WW".into() }).unwrap();
    assert_eq!(moved.effects.len(), 1);
    let parent = task(&hub, parent);
    assert_eq!(parent.delegate, Some(Party::Bot { id: "hubie".into() }));
    assert_eq!(parent.assignee, Assignee::operator());
    assert_eq!(task(&hub, child).parent, Some(parent.id));
    assert_eq!(kinds(&hub), ["issue.create"]);
}

#[test]
fn moving_needs_a_connected_team() {
    let hub = Hub::in_memory().unwrap();
    let (id, _) = make(&hub, NewTask { title: "Local".into(), ..NewTask::default() });
    let moved = hub.apply(&DataActor::Operator, &LinearEditAction::MoveToLinear { task: id, team: "WW".into() });
    assert!(moved.unwrap_err().to_string().contains("Connect Linear"));
}

#[test]
fn a_bot_assigned_to_a_hosted_ticket_is_its_delegate_and_linear_hears_only_of_the_operator() {
    let hub = connected();
    crate::participants::store_bot(&hub, "hubie", "Hubie");
    store(&hub, page(vec![ticket("i-1", "WW-1", "s-todo")]));
    let id = task_of(&hub, "i-1").id;
    let applied = run(
        &hub,
        Op::Assign { id, assignee: Some(Assignee::Bot { id: "hubie".into() }), agent: crate::AgentChange::Keep },
    )
    .unwrap();
    let delegated = task(&hub, id);
    assert_eq!(delegated.delegate, Some(Party::Bot { id: "hubie".into() }));
    assert_eq!(delegated.assignee, Assignee::operator());
    // Linear is told the operator is assigned (one field), and nothing about the bot.
    assert_eq!(applied.effects.len(), 1);
    assert_eq!(
        (applied.effects[0].payload["field"].as_str(), applied.effects[0].payload["value"].as_str()),
        (Some("assignee"), Some("u-ada"))
    );
    assert!(!serde_json::to_string(&applied.effects).unwrap().contains("hubie"));
    let history = hub.read(|read| crate::data::history(read, id)).unwrap();
    assert!(history.iter().any(|entry| matches!(entry.change, Change::Set { field: Field::Delegate, .. })));

    // Assigning a person takes the delegation back; the bot's own tickets read the party it works for.
    let applied =
        run(&hub, Op::Assign { id, assignee: Some(Assignee::operator()), agent: crate::AgentChange::Keep }).unwrap();
    assert_eq!(task(&hub, id).delegate, None);
    assert!(applied.effects.is_empty(), "{:?}", applied.effects);
}

#[test]
fn a_bot_delegated_while_the_operator_has_no_linear_account_sends_nothing() {
    let hub = hub();
    crate::participants::store_bot(&hub, "hubie", "Hubie");
    let mut issue = ticket("i-1", "WW-1", "s-todo");
    issue.assignee = Some("u-grace".into());
    let mut pulled = page(vec![issue]);
    pulled.viewer = None;
    store(&hub, pulled);
    let id = task_of(&hub, "i-1").id;
    let operator = hub.read(|read| read.get::<Person>("operator")).unwrap();
    assert!(operator.is_none_or(|person| person.accounts.is_empty()));
    let applied = run(
        &hub,
        Op::Assign { id, assignee: Some(Assignee::Bot { id: "hubie".into() }), agent: crate::AgentChange::Keep },
    )
    .unwrap();
    assert_eq!(applied.effects, [] as [ar_data::Effect; 0]);
    assert_eq!(task(&hub, id).delegate, Some(Party::Bot { id: "hubie".into() }));
}

#[test]
fn finished_work_on_a_teammates_ticket_waits_on_the_operator_or_the_delegate() {
    let hub = connected();
    crate::participants::store_bot(&hub, "hubie", "Hubie");
    let mut issue = ticket("i-1", "WW-1", "s-todo");
    issue.assignee = Some("u-grace".into());
    store(&hub, page(vec![issue]));
    let mut hosted = task_of(&hub, "i-1");
    assert!(matches!(hosted.assignee, Assignee::Person { .. }) && !hosted.assignee.is_operator());
    assert_eq!(hosted.works_for(), Assignee::operator());
    hosted.agent = Some(crate::AgentSpec { kind: ar_agents::AgentKind::Claude, model: None, effort: None });
    assert!(hosted.goes_to_assignee());
    assert_eq!(hosted.owner(), Party::operator());
    hosted.delegate = Some(Party::Bot { id: "hubie".into() });
    assert_eq!(hosted.works_for(), Assignee::Bot { id: "hubie".into() });
    assert_eq!(hosted.owner(), Party::Bot { id: "hubie".into() });
    // The same ticket without a worker goes nowhere to be reviewed.
    hosted.agent = None;
    assert!(!hosted.goes_to_assignee());
}

#[test]
fn deleting_a_hosted_ticket_archives_it_and_restoring_unarchives_it_and_a_pull_between_changes_nothing() {
    let hub = connected();
    store(&hub, page(vec![ticket("i-1", "WW-1", "s-todo")]));
    let id = task_of(&hub, "i-1").id;
    let deleted = run(&hub, Op::Delete { id, with_subtasks: false }).unwrap();
    assert_eq!(deleted.effects.len(), 1);
    assert_eq!(
        (deleted.effects[0].payload["field"].as_str(), deleted.effects[0].payload["value"].as_bool()),
        (Some("archived"), Some(true))
    );
    // A pull before it went out doesn't bring the ticket back.
    store(&hub, page(vec![ticket("i-1", "WW-1", "s-todo")]));
    assert!(task(&hub, id).deleted);
    let restored = hub.read(|read| read.unsent("linear")).unwrap();
    assert_eq!(restored.len(), 1);
    let again = run(&hub, Op::Restore { id, with_subtasks: false }).unwrap();
    assert!(!task(&hub, id).deleted);
    assert_eq!(again.effects[0].payload["value"].as_bool(), Some(false));
}

#[test]
fn deleting_with_subtasks_archives_each_without_detaching_them() {
    let hub = connected();
    let (parent, _) = make(&hub, linear_task("Parent"));
    let mut child = linear_task("Child");
    child.parent = Some(parent);
    let (child, _) = make(&hub, child);
    let deleted = run(&hub, Op::Delete { id: parent, with_subtasks: true }).unwrap();
    let fields: Vec<_> = deleted.effects.iter().map(|effect| effect.payload["field"].as_str().unwrap()).collect();
    assert_eq!(fields, ["archived", "archived"]);
    assert!(task(&hub, child).deleted);
}

#[test]
fn what_isnt_sent_to_linear_is_refused_and_working_on_a_ticket_is_allowed() {
    let hub = connected();
    store(&hub, page(vec![ticket("i-1", "WW-1", "s-todo"), ticket("i-2", "WW-2", "s-todo")]));
    let (one, two) = (task_of(&hub, "i-1").id, task_of(&hub, "i-2").id);
    assert!(run(&hub, Op::Block { id: one, by: two }).is_err());
    assert!(run(&hub, Op::SetWatcher { id: one, party: Party::Person { id: "x".into() }, watch: true }).is_err());
    assert!(run(&hub, Op::Complete { id: one, outcome: "Done".into() }).is_ok());
}

#[test]
fn moving_a_local_ticket_sends_the_operators_comments_and_those_posted_for_them_only() {
    let hub = connected();
    let (id, _) = make(&hub, NewTask { title: "Local one".into(), purpose: "Why".into(), ..NewTask::default() });
    let bot = Role::Bot { id: "hubie".into() };
    let say = |role: &Role, op: Op| hub.apply(&crate::data::actor(role), &TaskAction::new(role.clone(), op)).unwrap();
    say(&Role::Operator, Op::Comment { id, text: "Mine".into() });
    say(&bot, Op::Comment { id, text: "Bot's own".into() });
    say(&bot, Op::CommentForOperator { id, text: "Asked for".into() });
    let moved = hub
        .apply(&DataActor::Operator, &LinearEditAction::MoveToLinear { task: id, team: "workgenius".into() })
        .unwrap();
    assert_eq!(
        moved.effects[1..].iter().map(|effect| effect.payload["body"].as_str().unwrap()).collect::<Vec<_>>(),
        ["Mine", "Asked for"]
    );
}
