//! Long-running commands the app runs for agents and bots (dev servers,
//! watchers, a local stack), each in a pseudo-terminal of its own.
//!
//! - [`run`]: starting a command in a PTY as a child of the app, in a process
//!   group of its own, its output appended to a log file; stopping it (the
//!   whole group: SIGTERM, then SIGKILL after a grace period); and stopping
//!   every one as the app quits.
//! - [`screen`]: reading a PTY's output into lines of styled text, as a
//!   terminal would show them (ANSI colours, carriage returns, erased lines).
//! - [`log`]: a log file's last lines, or what it gained since a cursor, as
//!   plain text.
//! - [`url`]: the local address a server says it listens on.
//! - [`session`]: the interactive shells of the terminals the user opens,
//!   each in a PTY of its own.
//! - [`terminal`]: a terminal's screen and scrollback (`alacritty_terminal`),
//!   as a view draws, scrolls, selects in and searches it.
//! - [`keys`]: what a key pressed in a terminal sends to its program.
//!
//! What runs and what became of it is the app's to keep (its data layer);
//! this crate only runs processes and reads what they wrote.

pub mod keys;
pub mod log;
pub mod run;
pub mod screen;
pub mod session;
pub mod terminal;
pub mod url;

pub use run::{Event, Spec};
