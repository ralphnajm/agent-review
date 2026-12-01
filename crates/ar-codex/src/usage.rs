//! Codex's plan usage: `account/rateLimits/read`, which a short server of
//! its own asks, the `account/rateLimits/updated` notifications a session
//! gets as its turns go, and the error of a turn the limit refused.

use std::ffi::OsString;

use serde_json::{Value, json};

use ar_agents::usage::{Credits, UsageUpdate, UsageWindow, window_label};
use ar_agents::{Attachment, Decoded, Event, PermissionRequest, Protocol, StartOptions};

use crate::wire;

/// The limit of Codex itself, whose windows the app names plainly.
const CODEX_LIMIT: &str = "codex";

/// The windows of one of the account's limits.
fn windows(limits: &wire::RateLimits) -> Vec<UsageWindow> {
    let id = limits.limit_id.as_deref().filter(|id| *id != CODEX_LIMIT);
    let name = limits.limit_name.as_deref().or(id);
    [("primary", &limits.primary), ("secondary", &limits.secondary)]
        .into_iter()
        .filter_map(|(slot, window)| {
            let window = window.as_ref()?;
            let length = window.window_duration_mins.map_or_else(|| slot.to_owned(), window_label);
            Some(UsageWindow {
                id: id.map_or_else(|| slot.to_owned(), |id| format!("{id}.{slot}")),
                label: name.map_or_else(|| length.clone(), |name| format!("{name} {length}")),
                used_percent: window.used_percent,
                resets_at: window.resets_at,
            })
        })
        .collect()
}

fn credits(snapshot: &wire::CreditsSnapshot) -> Credits {
    Credits {
        enabled: snapshot.has_credits || snapshot.unlimited,
        unlimited: snapshot.unlimited,
        balance: snapshot.balance.as_deref().and_then(|balance| balance.parse().ok()),
        ..Credits::default()
    }
}

/// Whether `limits` is Codex's own limit, rather than another's (a model's, say).
fn is_codex(limits: &wire::RateLimits) -> bool {
    limits.limit_id.as_deref().is_none_or(|id| id == CODEX_LIMIT)
}

/// Every window of the answer to `account/rateLimits/read`.
pub(crate) fn from_read(read: &wire::RateLimitsRead) -> UsageUpdate {
    let all: Vec<&wire::RateLimits> = if read.rate_limits_by_limit_id.is_empty() {
        read.rate_limits.iter().collect()
    } else {
        read.rate_limits_by_limit_id.values().collect()
    };
    let own = all.iter().find(|limits| is_codex(limits)).or(all.first());
    let credits = own.and_then(|limits| limits.credits.as_ref()).map(credits);
    // Without the plan's own usage, only credits let work go on.
    let limited =
        read.ordinary_usage_allowed.map(|allowed| !allowed && !credits.as_ref().is_some_and(Credits::available));
    UsageUpdate {
        plan: own.and_then(|limits| limits.plan_type.clone()),
        windows: all.iter().flat_map(|limits| windows(limits)).collect(),
        complete: true,
        limited,
        credits,
        ..UsageUpdate::default()
    }
}

/// The windows an `account/rateLimits/updated` names.
pub(crate) fn from_updated(updated: &wire::RateLimitsUpdated) -> UsageUpdate {
    let limits = &updated.rate_limits;
    let own = is_codex(limits);
    UsageUpdate {
        plan: limits.plan_type.clone().filter(|_| own),
        windows: windows(limits),
        credits: limits.credits.as_ref().filter(|_| own).map(credits),
        ..UsageUpdate::default()
    }
}

/// The limit a failed turn ran into: `None` for other errors.
pub(crate) fn from_turn_error(error: &wire::TurnError) -> Option<UsageUpdate> {
    error.is_usage_limit().then(|| UsageUpdate {
        limited: Some(true),
        reason: Some(error.message.clone()).filter(|message| !message.is_empty()),
        ..UsageUpdate::default()
    })
}

/// A server that only reads the account's rate limits: no thread, no turn.
#[derive(Debug, Default)]
pub struct UsageProbe;

const INITIALIZE: u64 = 1;
const READ: u64 = 2;

impl Protocol for UsageProbe {
    fn args(&self, _options: &StartOptions) -> Vec<OsString> {
        vec![OsString::from("app-server")]
    }

    fn handshake(&mut self) -> Vec<String> {
        let client = json!({"name": "agent-hub", "version": env!("CARGO_PKG_VERSION")});
        vec![
            json!({"jsonrpc": "2.0", "id": INITIALIZE, "method": "initialize", "params": {"clientInfo": client}})
                .to_string(),
        ]
    }

    fn user_message(&mut self, _text: &str, _attachments: &[Attachment]) -> Vec<String> {
        Vec::new()
    }

    fn answer(&mut self, _request: &PermissionRequest, _allow: bool) -> Vec<String> {
        Vec::new()
    }

    fn set_model(&mut self, _id: &str) -> Vec<String> {
        Vec::new()
    }

    fn set_effort(&mut self, _effort: &str) -> Vec<String> {
        Vec::new()
    }

    fn request_context_usage(&mut self) -> Vec<String> {
        Vec::new()
    }

    fn interrupt(&mut self) -> Vec<String> {
        Vec::new()
    }

    fn decode(&mut self, line: &str) -> Decoded {
        let mut decoded = Decoded::default();
        let Ok(line) = serde_json::from_str::<wire::Line>(line) else { return decoded };
        match line.id.as_ref().and_then(Value::as_u64) {
            Some(INITIALIZE) if line.method.is_none() => {
                decoded.replies.push(json!({"jsonrpc": "2.0", "method": "initialized"}).to_string());
                let read = json!({"jsonrpc": "2.0", "id": READ, "method": "account/rateLimits/read", "params": {}});
                decoded.replies.push(read.to_string());
            }
            Some(READ) if line.method.is_none() => {
                // Signed out, or no plan: an empty update, so the reader stops waiting.
                let read: Option<wire::RateLimitsRead> =
                    line.result.and_then(|result| serde_json::from_value(result).ok());
                decoded.events.push(Event::Usage(read.as_ref().map_or_default(from_read)));
            }
            _ => {}
        }
        decoded
    }
}
