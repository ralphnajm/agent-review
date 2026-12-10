//! Terminals in the app: shells the user opens in a thread's folder or
//! worktree, or in a repo, as tabs in a panel below the main area
//! ([`TerminalPanel`]), and the processes agents start (t164's,
//! `ar_store::processes`) attached in the same view ([`TerminalView`]), so
//! their output is a live terminal that takes keys (Ctrl+C stops one).
//!
//! Terminal sessions are UI state: nothing about them is in the data layer,
//! and their shells end when their tab closes or the app quits. Only
//! processes are records.

mod panel;
mod view;

use std::path::Path;

use gpui::{App, Global, WeakEntity, Window};

pub use panel::{PanelEvent, TerminalPanel};
pub use view::{TerminalEvent, TerminalView};

/// The window's terminals' panel, for whatever opens a terminal.
struct Terminals(WeakEntity<TerminalPanel>);

impl Global for Terminals {}

/// Makes `panel` the one terminals open in.
pub fn register(panel: &gpui::Entity<TerminalPanel>, cx: &mut App) {
    cx.set_global(Terminals(panel.downgrade()));
}

/// Opens a shell in `folder`, in a new tab of the terminals' panel, and
/// shows it.
pub fn open_shell(folder: &Path, window: &mut Window, cx: &mut App) {
    let Some(panel) = cx.try_global::<Terminals>().and_then(|terminals| terminals.0.upgrade()) else { return };
    panel.update(cx, |panel, cx| panel.open_shell(folder, window, cx));
}

/// As the app quits: every shell is hung up, as closing its tab would.
pub fn quit() {
    let shells = ar_pty::session::hang_up_all();
    if shells > 0 {
        tracing::info!(shells, "Closed the terminals as Agent Hub quits");
    }
}
