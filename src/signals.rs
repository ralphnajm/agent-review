//! Quitting on a termination signal (SIGTERM, SIGHUP and SIGINT; Ctrl+C or
//! closing the console on Windows) the same way as quitting from the app:
//! the agents are asked to finish and then stopped, and what waits to be
//! saved is written, so no agent goes on working with nobody watching.

use gpui::App;

/// Quits the app, through its quit handlers, when a termination signal comes.
pub fn quit_on_signals(cx: &mut App) {
    let (sender, receiver) = async_channel::bounded::<()>(1);
    // The handler runs on a thread of its own; a second signal while quitting is ignored.
    if let Err(err) = ctrlc::set_handler(move || {
        let _ = sender.try_send(());
    }) {
        tracing::warn!("Can't quit on termination signals: {err}");
        return;
    }
    cx.spawn(async move |cx| {
        if receiver.recv().await.is_ok() {
            tracing::info!("Quitting on a termination signal");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}
