//! Claude Code's plan usage: the `rate_limit_event`s a session writes as its
//! turns go, the API error of a turn the plan's limit refused, and the
//! answer to `get_usage`, which a short session of its own asks for.

use std::ffi::OsString;

use serde_json::json;

use ar_agents::usage::{Credits, UsageUpdate, UsageWindow};
use ar_agents::{Attachment, Decoded, Event, PermissionRequest, Protocol, StartOptions};

use crate::wire::{self, Message};

/// The request id of `get_usage`.
pub(crate) const USAGE: &str = "usage";

/// What users call Claude Code's window `id`.
fn label(id: &str) -> String {
    match id {
        "five_hour" => "5-hour".to_owned(),
        "seven_day" => "Weekly".to_owned(),
        "seven_day_opus" => "Weekly Opus".to_owned(),
        "seven_day_sonnet" => "Weekly Sonnet".to_owned(),
        "seven_day_oauth_apps" => "Weekly apps".to_owned(),
        "seven_day_overage_included" => "Weekly included models".to_owned(),
        other => other.replace('_', " "),
    }
}

/// Unix seconds of an ISO 8601 time.
fn seconds(time: Option<&str>) -> Option<i64> {
    time?.parse::<jiff::Timestamp>().ok().map(jiff::Timestamp::as_second)
}

/// The windows a `rate_limit_event` names, and whether requests are refused.
pub(crate) fn from_rate_limit(info: &wire::RateLimitInfo) -> UsageUpdate {
    let windows = info
        .unified_windows
        .iter()
        .map(|(id, window)| UsageWindow {
            id: id.clone(),
            label: label(id),
            used_percent: window.utilization * 100.0,
            resets_at: window.resets_at,
        })
        .collect();
    // Past the limit with usage credits paying, work goes on: as the CLI
    // counts it, that's not a refusal.
    let overage =
        info.is_using_overage || matches!(info.overage_status.as_deref(), Some("allowed" | "allowed_warning"));
    let refused = info.status == "rejected" && !overage;
    UsageUpdate {
        windows,
        limited: Some(refused),
        limited_until: info.resets_at.filter(|_| refused),
        ..UsageUpdate::default()
    }
}

/// The limit a turn ran into, from its API error message: `None` for other errors.
pub(crate) fn from_api_error(turn: &wire::Turn) -> Option<UsageUpdate> {
    if turn.api_error.as_deref() != Some("usage_limit_reached") {
        return None;
    }
    let info = turn.api_error_params.as_ref().and_then(|params| params.rate_limit_info.as_ref());
    let mut update = info.map_or_default(from_rate_limit);
    let text: Vec<String> = turn
        .message
        .blocks()
        .into_iter()
        .filter_map(|block| match block {
            wire::Block::Text { text } => Some(text),
            _ => None,
        })
        .collect();
    update.limited = Some(true);
    update.limited_until = info.and_then(|info| info.resets_at);
    update.reason = Some(text.join("\n")).filter(|text| !text.trim().is_empty());
    Some(update)
}

/// Every window of the answer to `get_usage`; `None` when the plan has no
/// rate limits (an API key, or a cloud provider).
pub(crate) fn from_get_usage(usage: wire::Usage) -> Option<UsageUpdate> {
    let limits = usage.rate_limits.filter(|_| usage.rate_limits_available)?;
    let named = [
        ("five_hour", &limits.five_hour),
        ("seven_day", &limits.seven_day),
        ("seven_day_opus", &limits.seven_day_opus),
        ("seven_day_sonnet", &limits.seven_day_sonnet),
        ("seven_day_oauth_apps", &limits.seven_day_oauth_apps),
    ];
    let mut windows: Vec<UsageWindow> = named
        .into_iter()
        .filter_map(|(id, window)| {
            let window = window.as_ref()?;
            Some(UsageWindow {
                id: id.to_owned(),
                label: label(id),
                used_percent: window.utilization?,
                resets_at: seconds(window.resets_at.as_deref()),
            })
        })
        .collect();
    windows.extend(limits.model_scoped.iter().filter_map(|window| {
        Some(UsageWindow {
            id: format!("model:{}", window.display_name),
            label: format!("Weekly {}", window.display_name),
            used_percent: window.utilization?,
            resets_at: seconds(window.resets_at.as_deref()),
        })
    }));
    let credits = limits.extra_usage.map(|extra| {
        let unit = 10f64.powi(extra.decimal_places.unwrap_or(2));
        Credits {
            enabled: extra.is_enabled && !extra.spend_limit_reached,
            used: extra.used_credits.map(|used| used / unit),
            limit: extra.monthly_limit.map(|limit| limit / unit),
            currency: extra.currency,
            used_percent: extra.utilization,
            ..Credits::default()
        }
    });
    // A window used up stops work, unless credits pay for more.
    let full = windows.iter().any(|window| window.used_percent >= 100.0);
    let limited = full && !credits.as_ref().is_some_and(Credits::available);
    Some(UsageUpdate {
        plan: usage.subscription_type,
        windows,
        complete: true,
        limited: Some(limited),
        credits,
        ..UsageUpdate::default()
    })
}

/// A session that only asks for the plan's usage: no prompt, no MCP servers.
#[derive(Debug, Default)]
pub struct UsageProbe;

impl Protocol for UsageProbe {
    fn args(&self, _options: &StartOptions) -> Vec<OsString> {
        ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--strict-mcp-config"]
            .into_iter()
            .map(OsString::from)
            .collect()
    }

    fn handshake(&mut self) -> Vec<String> {
        // Without the scan of local transcripts, which only the /usage dialog shows.
        let request = json!({"subtype": "get_usage", "skip_behaviors": true});
        vec![json!({"type": "control_request", "request_id": USAGE, "request": request}).to_string()]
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
        if let Ok(Message::ControlResponse(answer)) = serde_json::from_str::<Message>(line)
            && answer.response.request_id == USAGE
        {
            let usage = serde_json::from_value::<wire::Usage>(answer.response.response).unwrap_or_default();
            // No plan limits: say so with an empty update, so the reader stops waiting.
            decoded.events.push(Event::Usage(from_get_usage(usage).unwrap_or_default()));
        }
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(json: &str) -> wire::RateLimitInfo {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_refusal_paid_by_usage_credits_isnt_a_limit() {
        let refused = info(r#"{"status":"rejected","resetsAt":1800000000}"#);
        assert_eq!(from_rate_limit(&refused).limited, Some(true));
        let paid =
            info(r#"{"status":"rejected","resetsAt":1800000000,"overageStatus":"allowed","isUsingOverage":true}"#);
        let update = from_rate_limit(&paid);
        assert_eq!((update.limited, update.limited_until), (Some(false), None));
    }
}
