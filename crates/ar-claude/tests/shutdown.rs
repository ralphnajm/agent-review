//! A separate test executable owns the supervisor's process-wide shutdown.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ar_agents::{Event, supervisor};
use serde_json::json;

use common::{FakeAgent, TIMEOUT, finished, next, prompt, text};

fn read_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(pid) = std::fs::read_to_string(path)
            && let Ok(pid) = pid.parse()
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "waiting for {}", path.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[test]
fn shuts_down_parallel_sessions_and_kills_a_hung_agents_process_group() {
    let sessions: Vec<_> = (0..16)
        .map(|index| {
            let message = format!("session {index}");
            let agent =
                FakeAgent::new(&[prompt(&message), text(&message), finished(None), json!({"step": "wait_eof"})]);
            let session = agent.start(None);
            session.send(&message, &[]).unwrap();
            (agent, session, message)
        })
        .collect();
    let hung_agent = FakeAgent::new(&[prompt("hang"), text("in progress"), json!({"step": "hang", "child": true})]);
    let hung = hung_agent.start(None);
    hung.send("hang", &[]).unwrap();

    let mut pids = Vec::new();
    for (agent, session, message) in &sessions {
        assert_eq!(next(session), Event::TextDelta(message.clone()));
        assert_eq!(next(session), Event::TurnFinished { error: None });
        pids.push(read_pid(&agent.dir.path().join("fake-agent.pid")));
    }
    assert_eq!(next(&hung), Event::TextDelta("in progress".into()));
    pids.push(read_pid(&hung_agent.dir.path().join("fake-agent.pid")));
    pids.push(read_pid(&hung_agent.dir.path().join("fake-agent-child.pid")));
    for &pid in &pids {
        assert!(alive(pid), "process {pid} exited before shutdown");
    }

    let started = Instant::now();
    supervisor::shutdown_all(Duration::from_millis(750));
    for (_, session, _) in &sessions {
        assert_eq!(next(session), Event::Exited { error: None });
    }
    let exit = next(&hung);
    assert!(matches!(exit, Event::Exited { error: Some(_) }), "expected forced exit, got {exit:?}");
    loop {
        let remaining: Vec<_> = pids.iter().copied().filter(|&pid| alive(pid)).collect();
        if remaining.is_empty() {
            break;
        }
        assert!(started.elapsed() < TIMEOUT, "processes left after shutdown: {remaining:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started.elapsed() < TIMEOUT, "shutdown exceeded {TIMEOUT:?}");
}
