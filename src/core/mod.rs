//! UI-independent logic: the coding agents on the machine and the sessions
//! with them, plus git access, diff parsing and review state for reviewing
//! their work.

pub mod agent;
pub mod chat;
// The whole thinking-orbs port; voice input will use `Listening`.
pub mod files;
pub mod ipc;
pub mod mcp;
#[allow(dead_code)]
pub mod orbs;
pub mod projects;
pub mod workspace;

// Git access, diffs and review state for the review views, which are being
// rebuilt on GPUI; nothing uses them until then.
#[allow(dead_code)]
pub mod align;
#[allow(dead_code)]
pub mod changes;
#[allow(dead_code)]
pub mod diff;
#[allow(dead_code)]
pub mod git;
#[allow(dead_code)]
pub mod hash;
#[allow(dead_code)]
pub mod review;
#[allow(dead_code)]
pub mod split;
#[allow(dead_code)]
pub mod store;
#[allow(dead_code)]
pub mod update;
#[allow(dead_code)]
pub mod watcher;

/// Current time as Unix milliseconds.
#[allow(dead_code)]
pub fn now_millis() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

/// Current time as Unix seconds.
#[allow(dead_code)]
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
