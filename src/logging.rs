//! The app's log: what sessions and the app did, for debugging them.
//!
//! Written to daily files under the XDG state folder (the last seven are
//! kept), at the level `AGENT_REVIEW_LOG` names (`error` to `trace`; `info`
//! when unset); warnings and errors also go to stderr. With
//! `AGENT_REVIEW_TRACE=1`, every session's raw traffic with its agent CLI is
//! also written, one file per session, to replay a session that went wrong.

use std::path::Path;

use tracing::Level;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::fmt::writer::MakeWriterExt as _;

/// Starts logging under `dir`; the log is flushed when the guard drops.
pub fn init(dir: &Path) -> Option<WorkerGuard> {
    let level = match std::env::var("AGENT_REVIEW_LOG").unwrap_or_default().to_ascii_lowercase().as_str() {
        "error" => Level::ERROR,
        "warn" => Level::WARN,
        "debug" => Level::DEBUG,
        "trace" => Level::TRACE,
        _ => Level::INFO,
    };
    let files = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("agent-review")
        .filename_suffix("log")
        .max_log_files(7)
        .build(dir.join("logs"))
        .ok()?;
    let (files, guard) = tracing_appender::non_blocking(files);
    let writer = files.and(std::io::stderr.with_max_level(Level::WARN));
    tracing_subscriber::fmt().with_writer(writer).with_max_level(level).with_ansi(false).try_init().ok()?;
    if std::env::var_os("AGENT_REVIEW_TRACE").is_some() {
        ar_agents::supervisor::trace_into(dir.join("traces"));
    }
    Some(guard)
}
