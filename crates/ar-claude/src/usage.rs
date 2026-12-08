//! Claude Code's plan usage: the `rate_limit_event`s a session writes as its
//! turns go, the API error of a turn the plan's limit refused, and the
//! answer to `get_usage`, which a short session of its own asks for.

use std::ffi::OsString;

use serde_json::json;

use ar_agents::usage::{Credits, LimitReset, LimitResets, UsageUpdate, UsageWindow};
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
    let text = text.join("\n");
    update.limited = Some(true);
    // As the limit says, else as its message does ("your 5-hour limit resets 2:10pm (Europe/Berlin)").
    update.limited_until =
        info.and_then(|info| info.resets_at).or_else(|| reset_in_text(&text, jiff::Timestamp::now()));
    update.reason = Some(text).filter(|text| !text.trim().is_empty());
    Some(update)
}

/// When the limit a refusal's message names resets, in Unix seconds: the
/// time after its last "resets ", with the time zone in brackets after it,
/// such as "resets 2:10pm (Europe/Berlin)" or "resets Dec 9, 5pm (UTC)". A
/// time without a date is the next one after `now`.
pub(crate) fn reset_in_text(text: &str, now: jiff::Timestamp) -> Option<i64> {
    let after = &text[text.rfind("resets ")? + "resets ".len()..];
    let (when, zone) = after.split_once('(')?;
    let zone = jiff::tz::TimeZone::get(zone.split_once(')')?.0.trim()).ok()?;
    let when = when.trim();
    let (date, time) = match when.rsplit_once(", ").or_else(|| when.rsplit_once(" at ")) {
        Some((date, time)) => (Some(date), time),
        None => (None, when),
    };
    let (hour, minute) = clock(time)?;
    let today = now.to_zoned_datetime(zone.clone()).date();
    let day = match date {
        Some(date) => month_day(date, today)?,
        None => today,
    };
    let at = |day: jiff::civil::Date| {
        day.at(hour, minute, 0, 0).to_zoned_datetime(zone.clone()).ok().map(|at| at.timestamp())
    };
    let mut reset = at(day)?;
    if date.is_none() && reset <= now {
        reset = at(day.tomorrow().ok()?)?;
    }
    Some(reset.as_second())
}

/// The hour and minute of a time such as `2:10pm`, `5pm` or `14:10`.
fn clock(time: &str) -> Option<(i8, i8)> {
    let time = time.trim().to_ascii_lowercase();
    let (time, pm) = match (time.strip_suffix("pm"), time.strip_suffix("am")) {
        (Some(time), _) => (time.trim(), Some(true)),
        (_, Some(time)) => (time.trim(), Some(false)),
        _ => (time.as_str(), None),
    };
    let (hour, minute) = time.split_once(':').unwrap_or((time, "0"));
    let (hour, minute): (i8, i8) = (hour.parse().ok()?, minute.parse().ok()?);
    let hour = match pm {
        Some(true) if hour < 12 => hour + 12,
        Some(false) if hour == 12 => 0,
        _ => hour,
    };
    ((0..24).contains(&hour) && (0..60).contains(&minute)).then_some((hour, minute))
}

/// The day of a date such as `Dec 9`: this year's, or next year's once it has passed.
fn month_day(date: &str, today: jiff::civil::Date) -> Option<jiff::civil::Date> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let (month, day) = date.trim().split_once(' ')?;
    let month = MONTHS.iter().position(|name| month.to_ascii_lowercase().starts_with(name))?;
    let (month, day) = (i8::try_from(month + 1).ok()?, day.trim().parse::<i8>().ok()?);
    let this_year = jiff::civil::Date::new(today.year(), month, day).ok()?;
    if this_year >= today { Some(this_year) } else { jiff::civil::Date::new(today.year() + 1, month, day).ok() }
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
    let limit_resets = limits.cedar_ember.map(|status| {
        let resets: Vec<_> = status
            .grants
            .unwrap_or_default()
            .into_iter()
            .filter(|grant| status.eligible && !grant.paused && grant.resets_left > 0)
            .map(|grant| LimitReset {
                id: grant.id,
                windows: if grant.clears.is_empty() {
                    grant.label.into_iter().collect()
                } else {
                    grant.clears.iter().map(|id| label(id)).collect()
                },
                expires_at: seconds(grant.ends_at.as_deref()),
                count: grant.resets_left,
                can_apply: false,
            })
            .collect();
        LimitResets {
            available_count: resets.iter().map(|reset| reset.count).sum(),
            resets,
            account_id: None,
            apply_next: false,
        }
    });
    // A window used up stops work, unless credits pay for more. Whether they
    // do, the answer can't say for sure: a Team member's own spend limit
    // isn't in it. Then it doesn't say, and what the last turn said stands.
    let full = windows.iter().any(|window| window.used_percent >= 100.0);
    let limited = if !full {
        Some(false)
    } else if credits.as_ref().is_some_and(Credits::available) {
        None
    } else {
        Some(true)
    };
    Some(UsageUpdate {
        plan: usage.subscription_type,
        windows,
        complete: true,
        limited,
        credits,
        limit_resets,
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

    fn get_usage(five_hour: f64, extra_usage: &str) -> UsageUpdate {
        let json = format!(
            r#"{{"rate_limits_available":true,"rate_limits":{{
                "five_hour":{{"utilization":{five_hour},"resets_at":"2026-12-07T13:10:00+00:00"}},
                "extra_usage":{extra_usage}}}}}"#
        );
        from_get_usage(serde_json::from_str(&json).unwrap()).unwrap()
    }

    #[test]
    fn a_used_up_window_with_credits_that_may_not_pay_leaves_the_limit_as_it_was() {
        let credits = r#"{"is_enabled":true,"monthly_limit":2000,"used_credits":500,"utilization":25}"#;
        // A Team member's own spend limit isn't in the answer: whether the credits pay, it can't say.
        assert_eq!(get_usage(100.0, credits).limited, None);
        assert_eq!(get_usage(60.0, credits).limited, Some(false));
        let spent = r#"{"is_enabled":true,"monthly_limit":2000,"used_credits":2000,"utilization":100}"#;
        assert_eq!(get_usage(100.0, spent).limited, Some(true));
        assert_eq!(get_usage(100.0, r#"{"is_enabled":false}"#).limited, Some(true));
    }

    #[test]
    fn a_refusals_message_says_when_its_limit_resets() {
        let at = |time: &str| time.parse::<jiff::Timestamp>().unwrap();
        let now = at("2026-12-07T09:23:00Z");
        let spend = "You've hit your individual spend limit · run /usage-credits to ask your admin for a higher \
                     limit · your 5-hour limit resets 2:10pm (Europe/Berlin)";
        assert_eq!(reset_in_text(spend, now), Some(at("2026-12-07T13:10:00Z").as_second()));
        // A time already past today is tomorrow's.
        let session = "You've hit your session limit · resets 5am (UTC)";
        assert_eq!(reset_in_text(session, now), Some(at("2026-12-08T05:00:00Z").as_second()));
        let weekly = "You've hit your weekly limit · resets Dec 9, 5pm (UTC)";
        assert_eq!(reset_in_text(weekly, now), Some(at("2026-12-09T17:00:00Z").as_second()));
        let next_year = "You've hit your weekly limit · resets Jan 2 at 12am (UTC)";
        assert_eq!(reset_in_text(next_year, now), Some(at("2027-01-02T00:00:00Z").as_second()));
        assert_eq!(reset_in_text("Overloaded", now), None);
        assert_eq!(reset_in_text("resets soon (Nowhere/Land)", now), None);
    }
}
