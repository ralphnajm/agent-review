//! Pacing requests to one service, so a sync is many small requests, spaced out, and
//! never a burst: a minimum gap between requests, one in flight at a time, a slower
//! pace when the service's rate-limit headers say little is left, and a hold (with
//! jitter, growing on repeats) after it says the limit is reached.
//!
//! Free of any one service: it reads the `X-RateLimit-*` headers the way Linear
//! (`-Requests-` and `-Complexity-`, reset in epoch milliseconds) and GitHub (no
//! family name, reset in epoch seconds) send them, and a 429 or a `RATELIMITED` body.
//!
//! [`Pacer::send`] sleeps: call it only on a connector's background worker, never on a
//! UI thread. Where blocking is not acceptable, ask [`Pacer::held_until`] first and
//! try again later.

use std::hash::{BuildHasher as _, RandomState};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{Error, Http, Request, Response};

/// Remaining requests under this fraction of the limit slow the pace down.
const LOW: f64 = 0.1;
/// The first hold after a limit that says nothing of when it ends.
const FIRST_HOLD: Duration = Duration::from_secs(30);
/// No hold lasts longer than this, whatever the service says.
const LONGEST_HOLD: Duration = Duration::from_mins(15);
/// A query this costly (Linear's `X-Complexity`) is worth a warning: the cap is 10,000.
const HEAVY: f64 = 2_500.0;
/// The rate-limit header families: the name between `x-ratelimit-` and `limit`.
const FAMILIES: [&str; 3] = ["requests-", "complexity-", ""];

/// Why a paced request has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Paced {
    /// Nothing was sent: the service asked for a pause, which lasts until then.
    Held(Instant),
    Failed(Error),
}

#[derive(Debug)]
struct State {
    last_sent: Option<Instant>,
    /// The gap the next request keeps from the last.
    gap: Duration,
    hold_until: Option<Instant>,
    /// Limits in a row, for the growing hold.
    strikes: u32,
}

#[derive(Debug)]
pub struct Pacer {
    min_gap: Duration,
    state: Mutex<State>,
    /// Held while a request is out: one at a time.
    in_flight: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Unix milliseconds now.
fn wall_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64() * 1000.0)
}

/// Between 1.0 and 1.0 + `spread`: a spread-out wait, so clients don't return together.
fn jitter(spread: f64) -> f64 {
    let bits = RandomState::new().hash_one(wall_ms().to_bits()) >> 11;
    #[allow(clippy::cast_precision_loss)]
    let unit = bits as f64 / (1u64 << 53) as f64;
    1.0 + spread * unit
}

/// How long until a reset header's time: epoch milliseconds, or seconds when small.
fn until_reset(reset: f64, now_ms: f64) -> Duration {
    let at_ms = if reset > 1e11 { reset } else { reset * 1000.0 };
    Duration::from_secs_f64(((at_ms - now_ms) / 1000.0).clamp(0.0, 3600.0))
}

impl Pacer {
    /// A pacer that keeps at least `min_gap` between requests.
    pub fn new(min_gap: Duration) -> Self {
        Self {
            min_gap,
            state: Mutex::new(State { last_sent: None, gap: min_gap, hold_until: None, strikes: 0 }),
            in_flight: Mutex::new(()),
        }
    }

    /// Until when the service asked to be left alone, if it still does.
    pub fn held_until(&self) -> Option<Instant> {
        lock(&self.state).hold_until.filter(|until| *until > Instant::now())
    }

    /// Forgets a hold (a user asking to try now).
    pub fn release(&self) {
        let mut state = lock(&self.state);
        state.hold_until = None;
        state.strikes = 0;
    }

    /// Sends `request` after the gap since the last one, unless the service asked for a
    /// pause. Blocks (sleeping the gap, then for the request): background workers only.
    pub fn send(&self, http: &Http, request: &Request) -> Result<Response, Paced> {
        let _flight = lock(&self.in_flight);
        let wait = {
            let state = lock(&self.state);
            if let Some(until) = state.hold_until.filter(|until| *until > Instant::now()) {
                return Err(Paced::Held(until));
            }
            state.last_sent.map(|last| (last + state.gap).saturating_duration_since(Instant::now()))
        };
        if let Some(wait) = wait.filter(|wait| !wait.is_zero()) {
            std::thread::sleep(wait);
        }
        lock(&self.state).last_sent = Some(Instant::now());
        let response = http.send(request).map_err(Paced::Failed)?;
        self.observe(&response);
        Ok(response)
    }

    /// Learns from an answer: the pace, and whether to hold.
    pub fn observe(&self, response: &Response) {
        self.observe_at(response, Instant::now(), wall_ms());
    }

    fn observe_at(&self, response: &Response, now: Instant, now_ms: f64) {
        if let Some(cost) = response.header_number("x-complexity").filter(|cost| *cost > HEAVY) {
            tracing::warn!(cost, "a request cost a lot of the service's complexity budget");
        }
        let mut state = lock(&self.state);
        let limited = response.status == 429 || (response.status >= 400 && response.body.contains("RATELIMITED"));
        if limited {
            state.strikes = state.strikes.saturating_add(1);
            let hold = match response.retry_after {
                Some(seconds) => Duration::from_secs(seconds).mul_f64(jitter(0.2)),
                None => FIRST_HOLD.saturating_mul(1 << (state.strikes - 1).min(6)).mul_f64(jitter(0.4)),
            };
            state.hold_until = Some(now + hold.min(LONGEST_HOLD));
            return;
        }
        state.strikes = 0;
        let mut gap = self.min_gap;
        for family in FAMILIES {
            let number = |name: &str| response.header_number(&format!("x-ratelimit-{family}{name}"));
            let (Some(limit), Some(remaining)) = (number("limit"), number("remaining")) else { continue };
            let reset = number("reset").map(|reset| until_reset(reset, now_ms));
            if remaining < 1.0 {
                if let Some(reset) = reset {
                    state.hold_until = Some(now + reset.min(LONGEST_HOLD));
                }
            } else if remaining < limit * LOW
                && let Some(reset) = reset
            {
                gap = gap.max(reset.div_f64(remaining));
            }
        }
        state.gap = gap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: Duration = Duration::from_millis(400);

    fn answer(status: u16, headers: &[(&str, &str)]) -> Response {
        let mut response = Response::new(status, "{}");
        for (name, value) in headers {
            response.headers.insert((*name).to_owned(), (*value).to_owned());
        }
        response
    }

    fn gap(pacer: &Pacer) -> Duration {
        lock(&pacer.state).gap
    }

    #[test]
    fn requests_keep_the_minimum_gap_until_the_headers_say_little_is_left() {
        let pacer = Pacer::new(GAP);
        pacer.observe_at(
            &answer(
                200,
                &[
                    ("x-ratelimit-requests-limit", "2500"),
                    ("x-ratelimit-requests-remaining", "2000"),
                    ("x-ratelimit-requests-reset", "9"),
                ],
            ),
            Instant::now(),
            0.0,
        );
        assert_eq!(gap(&pacer), GAP);
        // 50 of 2,500 left and 100 s to the reset: one request every 2 s.
        let low = answer(
            200,
            &[
                ("x-ratelimit-complexity-limit", "3000000"),
                ("x-ratelimit-complexity-remaining", "100000"),
                ("x-ratelimit-complexity-reset", "1000000100000"),
                ("x-ratelimit-requests-limit", "2500"),
                ("x-ratelimit-requests-remaining", "50"),
                ("x-ratelimit-requests-reset", "1000000100000"),
            ],
        );
        pacer.observe_at(&low, Instant::now(), 1_000_000_000_000.0);
        assert_eq!(gap(&pacer), Duration::from_secs(2));
        assert!(pacer.held_until().is_none());
        // Back to normal once the budget is back.
        pacer.observe_at(&answer(200, &[]), Instant::now(), 0.0);
        assert_eq!(gap(&pacer), GAP);
    }

    #[test]
    fn nothing_left_holds_until_the_reset_in_milliseconds_or_seconds() {
        for reset in ["1700000060000", "1700000060"] {
            let pacer = Pacer::new(GAP);
            let empty = answer(
                200,
                &[("x-ratelimit-limit", "5000"), ("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", reset)],
            );
            let now = Instant::now();
            pacer.observe_at(&empty, now, 1_700_000_000_000.0);
            let until = lock(&pacer.state).hold_until.unwrap();
            assert_eq!(until - now, Duration::from_secs(60), "{reset}");
        }
    }

    #[test]
    fn a_limit_holds_for_retry_after_with_jitter_and_longer_each_time_without_it() {
        let pacer = Pacer::new(GAP);
        let now = Instant::now();
        let mut limited = answer(429, &[]);
        limited.retry_after = Some(10);
        pacer.observe_at(&limited, now, 0.0);
        let held = lock(&pacer.state).hold_until.unwrap() - now;
        assert!(held >= Duration::from_secs(10) && held <= Duration::from_secs(12), "{held:?}");

        let pacer = Pacer::new(GAP);
        let mut last = Duration::ZERO;
        for strike in 0..4_u32 {
            let rated = Response::new(400, r#"{"errors":[{"extensions":{"code":"RATELIMITED"}}]}"#);
            pacer.observe_at(&rated, now, 0.0);
            let held = lock(&pacer.state).hold_until.unwrap() - now;
            let base = FIRST_HOLD * 2_u32.pow(strike);
            assert!(held >= base && held <= base.mul_f64(1.4), "{strike}: {held:?}");
            assert!(held > last);
            last = held;
        }
        // Never beyond the longest hold.
        for _ in 0..10 {
            pacer.observe_at(&answer(429, &[]), now, 0.0);
        }
        assert!(lock(&pacer.state).hold_until.unwrap() - now <= LONGEST_HOLD);
    }

    #[test]
    fn a_success_clears_the_strikes_and_a_held_pacer_sends_nothing() {
        let pacer = Pacer::new(GAP);
        pacer.observe(&answer(429, &[]));
        assert!(pacer.held_until().is_some());
        // Held: no request leaves (a curl that doesn't exist would fail, not hold).
        let http = Http::with_curl("/nonexistent/curl");
        let sent = pacer.send(&http, &Request::get("https://example.test"));
        assert!(matches!(sent, Err(Paced::Held(_))), "{sent:?}");
        pacer.release();
        assert!(pacer.held_until().is_none());
        pacer.observe(&answer(429, &[]));
        pacer.observe(&answer(200, &[]));
        assert_eq!(lock(&pacer.state).strikes, 0);
    }
}
