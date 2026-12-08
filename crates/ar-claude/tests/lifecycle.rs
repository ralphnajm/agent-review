mod common;

use ar_agents::decision::{Asks, Decision, Reply};
use ar_agents::delivery::{Delivery, Origin, Queued, Step};
use ar_agents::policy::{AllowRule, ToolPolicy};
use ar_agents::transcript::Transcript;
use ar_agents::{Answer, Event, PermissionRequest, Session, ToolKind};
use serde_json::{Value, json};

use common::{FakeAgent, emit, finished, next, prompt, text, wait};

const FINISHED: Event = Event::TurnFinished { error: None };
const EXITED: Event = Event::Exited { error: None };

#[test]
fn streams_a_normal_turn_and_exits_cleanly() {
    let agent = FakeAgent::new(&[
        prompt("reply"),
        emit(&json!({"type": "stream_event", "event": {
            "type": "content_block_start", "content_block": {"type": "text", "text": ""}
        }})),
        text("one "),
        json!({"step": "sleep", "ms": 1}),
        text("two"),
        finished(None),
        json!({"step": "exit", "code": 0}),
    ]);
    let session = agent.start(None);
    session.send("reply", &[]).unwrap();
    assert_eq!(next(&session), Event::TextStarted);
    assert_eq!(next(&session), Event::TextDelta("one ".into()));
    assert_eq!(next(&session), Event::TextDelta("two".into()));
    assert_eq!(next(&session), FINISHED);
    assert_eq!(next(&session), EXITED);
}

#[test]
fn stops_a_running_turn_and_accepts_another() {
    let agent = FakeAgent::new(&[
        prompt("begin"),
        text("in progress"),
        wait(&json!({"type": "control_request", "request_id": "interrupt", "request": {"subtype": "interrupt"}})),
        finished(None),
        prompt("next"),
        text("still here"),
        finished(None),
    ]);
    let session = agent.start(None);
    session.send("begin", &[]).unwrap();
    assert_eq!(next(&session), Event::TextDelta("in progress".into()));
    session.interrupt().unwrap();
    assert_eq!(next(&session), FINISHED);
    session.send("next", &[]).unwrap();
    assert_eq!(next(&session), Event::TextDelta("still here".into()));
    assert_eq!(next(&session), FINISHED);
}

fn message(text: &str) -> Queued {
    Queued {
        id: text.into(),
        text: text.into(),
        attachments: Vec::new(),
        images: Vec::new(),
        origin: Origin::User,
        cards: Vec::new(),
        pauses: Vec::new(),
    }
}

#[track_caller]
fn send(session: &Session, steps: &[Step], expected: &str) {
    assert_eq!(steps, [Step::Send(message(expected))]);
    let [Step::Send(queued)] = steps else { unreachable!() };
    session.send(&queued.text, &[]).unwrap();
}

#[track_caller]
fn start(agent: &FakeAgent, steps: &[Step], resume: Option<String>, expected: &str) -> Session {
    let [Step::Start, rest @ ..] = steps else { panic!("expected to start a session, got {steps:?}") };
    let session = agent.start(resume);
    send(&session, rest, expected);
    session
}

#[test]
fn reports_the_stderr_tail_after_a_crash_and_resumes_on_the_next_message() {
    const ID: &str = "df30c50e-7de4-42c1-ac01-947957d471e3";
    const DIAGNOSTIC: &str = "fake agent crashed mid-turn";
    // Exited and stderr are read on different threads. Repeating the diagnostic
    // through several pipe buffers ensures some of it is read before exit.
    let stderr = format!("old diagnostic\n{}", format!("{DIAGNOSTIC}\n").repeat(16_384));
    let agent = FakeAgent::new(&[
        prompt("crash"),
        emit(&json!({"type": "system", "subtype": "init", "session_id": ID, "model": "fake-model"})),
        text("partial reply"),
        json!({"step": "crash", "code": 17, "stderr": stderr}),
    ]);
    let mut delivery = Delivery::default();
    let session = start(&agent, &delivery.deliver(message("crash")), None, "crash");
    let Event::Started { id, .. } = next(&session) else { panic!("missing session ID") };
    assert_eq!(id, ID);
    assert!(matches!(next(&session), Event::Capabilities(_)));
    let partial = next(&session);
    assert_eq!(partial, Event::TextDelta("partial reply".into()));
    assert_eq!(delivery.observe(&partial), []);
    let exited = next(&session);
    let Event::Exited { error: Some(tail) } = &exited else { panic!("expected crash, got {exited:?}") };
    assert!(tail.contains(DIAGNOSTIC), "{tail}");
    assert!(!tail.contains("old diagnostic") && tail.len() <= 4000);
    assert_eq!(delivery.observe(&exited), []);
    drop(session);

    agent.write_script(&[
        json!({"step": "expect_resume", "id": ID}),
        prompt("continue"),
        text("resumed"),
        finished(None),
    ]);
    // Sending a new user message releases delivery after the crash.
    assert_eq!(delivery.release(), []);
    let session = start(&agent, &delivery.deliver(message("continue")), Some(id), "continue");
    assert_eq!(next(&session), Event::TextDelta("resumed".into()));
    assert_eq!(next(&session), FINISHED);
    assert_eq!(delivery.observe(&FINISHED), []);
}

fn permission(id: &str, command: &str, allow: bool) -> Value {
    json!({"step": "permission", "request_id": id, "tool": "Bash", "input": {"command": command}, "allow": allow})
}

#[test]
fn forwards_a_permission_request_and_sends_the_users_answer() {
    let agent = FakeAgent::new(&[prompt("ask"), permission("manual", "echo hi", true), finished(None)]);
    let session = agent.start(None);
    session.send("ask", &[]).unwrap();
    let event = next(&session);
    let Event::PermissionRequest(request) = event else { panic!("expected a permission request, got {event:?}") };
    assert_eq!(request.id, "manual");
    assert_eq!(request.kind, ToolKind::Run);
    assert_eq!(request.summary, "echo hi");
    session.answer(&request, true).unwrap();
    assert_eq!(next(&session), FINISHED);
}

/// The fake agent asks `tool` with `input` as request `id`, and waits for `decision`.
fn asks(id: &str, tool: &str, input: &Value, decision: &Value) -> [Value; 2] {
    [
        emit(&json!({"type": "control_request", "request_id": id,
            "request": {"subtype": "can_use_tool", "tool_name": tool, "input": input}})),
        wait(&json!({"type": "control_response",
            "response": {"subtype": "success", "request_id": id, "response": decision}})),
    ]
}

/// The request the session raised, as the thread's transcript holds it: its index and itself.
#[track_caller]
fn raised(session: &Session, transcript: &mut Transcript, id: &str) -> (usize, PermissionRequest) {
    let event = next(session);
    assert!(matches!(event, Event::PermissionRequest(_)), "expected a request, got {event:?}");
    transcript.apply(event);
    let (index, request) = transcript.asking(id).expect("it waits");
    (index, request.clone())
}

#[test]
fn a_decision_from_another_thread_answers_what_the_agent_asks_once() {
    let questions = json!({"questions": [{"question": "Which color?", "header": "Color", "multiSelect": false,
        "options": [{"label": "Red", "description": "Pick red"}, {"label": "Blue", "description": "Pick blue"}]}]});
    let answered = json!({"behavior": "allow", "updatedInput": {"answers": {"Which color?": "Blue"}}});
    let denied = json!({"behavior": "deny"});
    let plan = json!({"plan": "1. Push"});
    let [ask_question, answer] = asks("q1", "AskUserQuestion", &questions, &answered);
    let [ask_tool, deny] = asks("p1", "Bash", &json!({"command": "git push"}), &denied);
    let [ask_plan, approve] = asks("plan1", "ExitPlanMode", &plan, &json!({"behavior": "allow"}));
    let agent =
        FakeAgent::new(&[prompt("work"), ask_question, answer, ask_tool, deny, ask_plan, approve, finished(None)]);
    let session = agent.start(None);
    session.send("work", &[]).unwrap();
    let mut transcript = Transcript::default();

    // Its questions: only answers that fit them go to the agent, with the options as they're spelled.
    let (index, request) = raised(&session, &mut transcript, "q1");
    assert_eq!(Asks::of(&request), Asks::Answers);
    let wrong = Decision::Permit { allow: true }.reply_to(&request).unwrap_err();
    assert_eq!(wrong, "It asks for answers, not permission");
    let unknown = Decision::Answers(vec![Answer::picked(["Green"])]).reply_to(&request).unwrap_err();
    assert!(unknown.contains("pick from Red, Blue"), "{unknown}");
    let reply = Decision::Answers(vec![Answer::picked(["blue"])]).reply_to(&request).unwrap();
    decide(&session, &mut transcript, index, &request, &reply);
    // Answered once: nothing waits on it any more.
    assert!(transcript.asking("q1").is_none());

    // A tool it asks to run, denied.
    let (index, request) = raised(&session, &mut transcript, "p1");
    let reply = Decision::Permit { allow: false }.reply_to(&request).unwrap();
    decide(&session, &mut transcript, index, &request, &reply);

    // Its plan, approved.
    let (index, request) = raised(&session, &mut transcript, "plan1");
    assert!(Decision::Answers(vec![Answer::picked(["Red"])]).reply_to(&request).is_err());
    let reply = Decision::Plan { approve: true }.reply_to(&request).unwrap();
    decide(&session, &mut transcript, index, &request, &reply);
    assert_eq!(transcript.requests().count(), 0);
    assert_eq!(next(&session), FINISHED);
}

/// Passes `reply` on to the agent, as the thread does.
fn decide(session: &Session, transcript: &mut Transcript, index: usize, request: &PermissionRequest, reply: &Reply) {
    transcript.answer(index, reply).unwrap();
    match reply {
        Reply::Permission(allow) => session.answer(request, *allow).unwrap(),
        Reply::Prompt(answer) => session.answer_prompt(request, answer).unwrap(),
    }
}

#[test]
fn answers_an_always_allow_rule_without_asking_the_user() {
    let agent = FakeAgent::new(&[
        prompt("ask twice"),
        permission("allow-by-rule", "echo hi", true),
        permission("outside-rule", "ls", false),
        finished(None),
    ]);
    let session = agent.start(None);
    let policy = ToolPolicy::default();
    session.follow_policy(policy.clone());
    assert!(policy.add(AllowRule { tool: "Bash".into(), content: Some("echo hi *".into()) }));
    session.send("ask twice", &[]).unwrap();
    let event = next(&session);
    let Event::PermissionRequest(request) = event else { panic!("expected a permission request, got {event:?}") };
    assert_eq!(request.id, "outside-rule");
    session.answer(&request, false).unwrap();
    assert_eq!(next(&session), FINISHED);
}

#[test]
fn delivers_queued_messages_after_success_and_holds_them_after_failure() {
    let probe = wait(&json!({"type": "control_request", "request": {"subtype": "get_context_usage"}}));
    let agent = FakeAgent::new(&[
        prompt("first"),
        text("first running"),
        probe.clone(),
        finished(None),
        prompt("second"),
        text("second running"),
        probe.clone(),
        finished(Some("Overloaded")),
        probe,
        prompt("third"),
        text("third ran"),
        finished(None),
    ]);
    let mut delivery = Delivery::default();
    let session = start(&agent, &delivery.deliver(message("first")), None, "first");
    assert_eq!(next(&session), Event::TextDelta("first running".into()));
    assert_eq!(delivery.deliver(message("second")), []);
    assert_eq!(delivery.pending().collect::<Vec<_>>(), [&message("second")]);
    session.request_context_usage().unwrap();
    let event = next(&session);
    assert_eq!(event, FINISHED);
    send(&session, &delivery.observe(&event), "second");

    assert_eq!(next(&session), Event::TextDelta("second running".into()));
    assert_eq!(delivery.deliver(message("third")), []);
    session.request_context_usage().unwrap();
    let event = next(&session);
    assert_eq!(event, Event::TurnFinished { error: Some("Overloaded".into()) });
    assert_eq!(delivery.observe(&event), []);
    assert!(delivery.is_paused());
    assert_eq!(delivery.pending().collect::<Vec<_>>(), [&message("third")]);
    session.request_context_usage().unwrap();
    send(&session, &delivery.release(), "third");
    assert_eq!(next(&session), Event::TextDelta("third ran".into()));
    assert_eq!(next(&session), FINISHED);
    assert_eq!(delivery.observe(&FINISHED), []);
    assert_eq!(delivery.pending().count(), 0);
}

#[cfg(unix)]
#[test]
fn shutting_one_session_down_ends_it_gracefully_or_stops_its_process_group() {
    use std::time::{Duration, Instant};
    let alive = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let read_pid = |path: std::path::PathBuf| {
        let deadline = Instant::now() + common::TIMEOUT;
        loop {
            if let Ok(pid) = std::fs::read_to_string(&path)
                && !pid.is_empty()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "waiting for {}", path.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    // Asked to finish, it does.
    let polite = FakeAgent::new(&[prompt("hi"), text("hi"), finished(None), json!({"step": "wait_eof"})]);
    let session = polite.start(None);
    session.send("hi", &[]).unwrap();
    assert_eq!(next(&session), Event::TextDelta("hi".into()));
    assert_eq!(next(&session), Event::TurnFinished { error: None });
    let events = session.events();
    session.shutdown(Duration::from_secs(2));
    assert_eq!(events.recv_blocking(), Ok(Event::Exited { error: None }));

    // A hung agent and what it started are stopped after the grace period.
    let hung_agent = FakeAgent::new(&[prompt("hang"), text("busy"), json!({"step": "hang", "child": true})]);
    let hung = hung_agent.start(None);
    hung.send("hang", &[]).unwrap();
    assert_eq!(next(&hung), Event::TextDelta("busy".into()));
    let pids = [hung_agent.dir.path().join("fake-agent.pid"), hung_agent.dir.path().join("fake-agent-child.pid")]
        .map(read_pid);
    let events = hung.events();
    let started = Instant::now();
    hung.shutdown(Duration::from_millis(300));
    assert!(matches!(events.recv_blocking(), Ok(Event::Exited { error: Some(_) })));
    while pids.iter().any(|pid| alive(pid)) {
        assert!(started.elapsed() < common::TIMEOUT, "processes left after shutdown: {pids:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
