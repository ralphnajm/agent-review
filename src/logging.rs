//! The app's log: what sessions and the app did, for debugging them.
//!
//! Written to daily files under the XDG state folder (the last seven are
//! kept), at the level `AGENT_HUB_LOG` names (`error` to `trace`; `info`
//! when unset); warnings and errors also go to stderr. With
//! `AGENT_HUB_TRACE=1`, every session's raw traffic with its agent CLI is
//! also written, one file per session, to replay a session that went wrong.
//! The names from before the app was Agent Hub (`AGENT_REVIEW_LOG`,
//! `AGENT_REVIEW_TRACE`) still work when the new ones are unset.

use std::path::Path;

use tracing::Level;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::fmt::writer::MakeWriterExt as _;

/// Starts logging under `dir`; the log is flushed when the guard drops.
pub fn init(dir: &Path) -> Option<WorkerGuard> {
    install_panic_hook(dir.join("logs"));
    let level =
        match var("LOG").and_then(|value| value.into_string().ok()).unwrap_or_default().to_ascii_lowercase().as_str() {
            "error" => Level::ERROR,
            "warn" => Level::WARN,
            "debug" => Level::DEBUG,
            "trace" => Level::TRACE,
            _ => Level::INFO,
        };
    let files = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("agent-hub")
        .filename_suffix("log")
        .max_log_files(7)
        .build(dir.join("logs"))
        .ok()?;
    let (files, guard) = tracing_appender::non_blocking(files);
    let writer = files.and(std::io::stderr.with_max_level(Level::WARN));
    tracing_subscriber::fmt().with_writer(writer).with_max_level(level).with_ansi(false).try_init().ok()?;
    if var("TRACE").is_some() {
        ar_agents::supervisor::trace_into(dir.join("traces"));
    }
    Some(guard)
}

/// Writes a panic, where it happened and its backtrace to the log before the
/// app goes down: to the log itself and, since the log's writer runs on a
/// thread of its own that an abort doesn't wait for, straight to
/// `panic.log` beside it. Then the usual hook runs (stderr).
fn install_panic_hook(dir: std::path::PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let report = panic_report(info, &std::backtrace::Backtrace::force_capture());
        tracing::error!("{report}");
        // Best effort: stderr, from the previous hook, is all that's left otherwise.
        let _ = std::fs::create_dir_all(&dir).and_then(|()| {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("panic.log"))?;
            file.write_all(report.as_bytes())?;
            file.sync_data()
        });
        previous(info);
    }));
}

/// A panic as the log keeps it: when, which thread, the message and where, then the backtrace.
fn panic_report(info: &std::panic::PanicHookInfo<'_>, backtrace: &std::backtrace::Backtrace) -> String {
    let message = info
        .payload()
        .downcast_ref::<&str>()
        .map(ToString::to_string)
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_owned());
    let place =
        info.location().map_or_else(String::new, |at| format!(" at {}:{}:{}", at.file(), at.line(), at.column()));
    let thread = std::thread::current().name().unwrap_or("unnamed").to_owned();
    let now = jiff::Timestamp::now();
    format!("{now} Agent Hub panicked in thread {thread}{place}: {message}\n{backtrace}\n")
}

/// The environment variable `AGENT_HUB_<name>`, or else the `AGENT_REVIEW_<name>`
/// it was called before.
fn var(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("AGENT_HUB_{name}")).or_else(|| std::env::var_os(format!("AGENT_REVIEW_{name}")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_panic_is_written_to_the_log_folder() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let hook_dir = logs.clone();
        let handle = std::thread::Builder::new()
            .name("panicking".into())
            .spawn(move || {
                super::install_panic_hook(hook_dir);
                panic!("on purpose");
            })
            .unwrap();
        assert!(handle.join().is_err());
        let _ = std::panic::take_hook();
        let written = std::fs::read_to_string(logs.join("panic.log")).unwrap();
        assert!(written.contains("panicked in thread panicking"), "{written}");
        assert!(written.contains("src/logging.rs"), "{written}");
        assert!(written.contains("on purpose"), "{written}");
    }
}
