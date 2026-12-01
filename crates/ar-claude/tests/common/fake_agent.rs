//! A scripted Claude Code subprocess for the integration tests.

use std::io::{self, BufRead, Write as _};
use std::process::{self, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
enum Step {
    Emit {
        line: Value,
    },
    Wait {
        matching: Value,
    },
    WaitEof,
    Sleep {
        ms: u64,
    },
    Exit {
        code: i32,
    },
    Crash {
        code: i32,
        stderr: String,
    },
    ExpectResume {
        id: String,
    },
    Permission {
        request_id: String,
        tool: String,
        input: Value,
        allow: bool,
    },
    Hang {
        #[serde(default)]
        child: bool,
    },
}

fn emit(line: &Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

fn matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            expected.iter().all(|(key, value)| actual.get(key).is_some_and(|got| matches(value, got)))
        }
        _ => expected == actual,
    }
}

fn wait(stdin: &mut impl BufRead, expected: &Value) -> Result<()> {
    let mut line = String::new();
    ensure!(stdin.read_line(&mut line)? > 0, "stdin closed while waiting for {expected}");
    let actual = serde_json::from_str(&line).with_context(|| format!("invalid input {line:?}"))?;
    ensure!(matches(expected, &actual), "expected {expected}, received {actual}");
    Ok(())
}

fn ask_permission(stdin: &mut impl BufRead, request_id: &str, tool: &str, input: &Value, allow: bool) -> Result<()> {
    emit(&json!({
        "type": "control_request", "request_id": request_id,
        "request": {"subtype": "can_use_tool", "tool_name": tool, "input": input}
    }))?;
    let decision =
        if allow { json!({"behavior": "allow", "updatedInput": input}) } else { json!({"behavior": "deny"}) };
    wait(
        stdin,
        &json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": decision}
        }),
    )
}

fn hang(with_child: bool) -> Result<()> {
    if with_child {
        // The child's stdio is independent of the session. A finite lifetime
        // also lets it clean itself up if the test exposes a group-kill bug.
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--fake-agent-child")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Err(error) = std::fs::write("fake-agent-child.pid", child.id().to_string()) {
            let _ = child.kill();
            child.wait()?;
            return Err(error.into());
        }
        child.wait()?;
    }
    loop {
        std::thread::park();
    }
}

fn run_step(step: Step, args: &[String], stdin: &mut impl BufRead) -> Result<()> {
    match step {
        Step::Emit { line } => emit(&line)?,
        Step::Wait { matching } => wait(stdin, &matching)?,
        Step::WaitEof => ensure!(stdin.read_line(&mut String::new())? == 0, "expected stdin to close"),
        Step::Sleep { ms } => std::thread::sleep(Duration::from_millis(ms)),
        Step::Exit { code } => process::exit(code),
        Step::Crash { code, stderr } => {
            ensure!(code != 0, "a crash requires a nonzero exit code");
            let mut output = io::stderr().lock();
            writeln!(output, "{stderr}")?;
            output.flush()?;
            process::exit(code);
        }
        Step::ExpectResume { id } => {
            ensure!(args.windows(2).any(|pair| pair[0] == "--resume" && pair[1] == id), "missing --resume {id}");
        }
        Step::Permission { request_id, tool, input, allow } => {
            ask_permission(stdin, &request_id, &tool, &input, allow)?;
        }
        Step::Hang { child } => hang(child)?,
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--fake-agent-child"] {
        std::thread::sleep(Duration::from_secs(30));
        return Ok(());
    }

    let script = std::fs::read_to_string("fake-agent.jsonl").context("reading fake-agent.jsonl")?;
    std::fs::write("fake-agent.pid", process::id().to_string())?;
    let mut stdin = io::stdin().lock();
    for (index, line) in script.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let location = || format!("fake-agent.jsonl:{}", index + 1);
        let step = serde_json::from_str(line).with_context(location)?;
        run_step(step, &args, &mut stdin).with_context(location)?;
    }
    Ok(())
}
