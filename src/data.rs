//! The data layer in the app: the one [`Hub`] everything reads and writes
//! through, and [`Live`] queries that views observe.

use std::future::{Future as _, poll_fn};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, Global, Task};

use ar_data::sync::{Connector, Engine};
use ar_data::{Action, Actor, Error, Hub, Reader};
use ar_store::settings;

struct GlobalHub(Arc<Hub>);

impl Global for GlobalHub {}

/// The app's data layer, opened at the first use: `hub.db` in the app's data
/// folder, or (if that can't be opened) a database in memory, so the app still
/// works this session.
pub fn hub(cx: &mut App) -> Arc<Hub> {
    if let Some(hub) = cx.try_global::<GlobalHub>() {
        return hub.0.clone();
    }
    let hub = database().clone();
    cx.set_global(GlobalHub(hub.clone()));
    hub
}

/// Open the shared hub before agent detection or the UI reads preferences.
pub fn database() -> &'static Arc<Hub> {
    static HUB: LazyLock<Arc<Hub>> = LazyLock::new(|| {
        let path = settings::hub_file();
        let hub = Hub::open(&path).unwrap_or_else(|err| {
            tracing::error!("Could not open the data at {}: {err}; keeping it in memory this session", path.display());
            Hub::in_memory().expect("a database in memory opens")
        });
        let data_dir = settings::data_dir();
        let file = settings::settings_file();
        if let Err(err) = ar_data::settings::import(&hub, &file, &data_dir) {
            tracing::error!("Could not import {}: {err}", file.display());
        }
        let file = settings::state_dir().join("ui-state.json");
        if let Err(err) = ar_data::ui_state::import(&hub, &file, &data_dir) {
            tracing::error!("Could not import {}: {err}", file.display());
        }
        Arc::new(hub)
    });
    &HUB
}

pub fn settings() -> &'static ar_data::settings::store::Store {
    static SETTINGS: LazyLock<ar_data::settings::store::Store> =
        LazyLock::new(|| ar_data::settings::store::Store::new(database().clone()));
    &SETTINGS
}

/// Applies `action` for `actor` off the UI thread; views hear the changes
/// through their [`Live`] queries.
pub fn apply<A: Action + Send + 'static>(actor: Actor, action: A, cx: &mut App) {
    let hub = hub(cx);
    cx.background_spawn(async move {
        if let Err(err) = hub.apply(&actor, &action) {
            tracing::error!("Could not apply {}: {err}", action.name());
        }
    })
    .detach();
}

/// The sync engine, while it runs: one at a time, so a new set of
/// connectors waits for the old engine's workers to stop.
#[derive(Default)]
struct GlobalEngine(Arc<Mutex<Option<Engine>>>);

impl Global for GlobalEngine {}

/// Runs the sync engine with `connectors` (made off the UI thread), in place
/// of the one running; stopped when the app quits.
pub fn run_connectors(connectors: impl FnOnce() -> Vec<Box<dyn Connector>> + Send + 'static, cx: &mut App) {
    let hub = hub(cx);
    if !cx.has_global::<GlobalEngine>() {
        cx.set_global(GlobalEngine::default());
        let engine = cx.global::<GlobalEngine>().0.clone();
        cx.on_app_quit(move |_| {
            // Tells the workers to stop without holding up the quit for a read
            // in flight: a pull cut short is pulled again next time.
            // (A restart in progress holds it; its engine ends with the process.)
            let engine = engine.try_lock().ok().and_then(|mut engine| engine.take());
            if let Some(engine) = engine {
                std::thread::spawn(move || drop(engine));
            }
            async {}
        })
        .detach();
    }
    let engine = cx.global::<GlobalEngine>().0.clone();
    cx.background_spawn(async move {
        let mut engine = engine.lock().unwrap_or_else(PoisonError::into_inner);
        // Its workers stop before the next takes the database's sync lock.
        drop(engine.take());
        match Engine::start(&hub, connectors()) {
            Ok(started) => *engine = Some(started),
            Err(err) => tracing::error!("Could not start syncing: {err}"),
        }
    })
    .detach();
}

/// Every entity of kind `T`, as a [`Live`] query.
pub fn all<T: ar_data::Entity>(read: &Reader<'_>) -> Result<Vec<T>, Error> {
    read.all()
}

type Query<T> = Arc<dyn Fn(&Reader<'_>) -> Result<T, Error> + Send + Sync>;

/// A query's result, read again whenever a commit changes one of its kinds;
/// observe it to follow them.
pub struct Live<T> {
    value: T,
    _watch: Task<()>,
}

impl<T: Default + Send + 'static> Live<T> {
    /// `query`'s result now, and again after every commit touching `kinds`.
    pub fn new(
        kinds: &'static [&'static str],
        query: impl Fn(&Reader<'_>) -> Result<T, Error> + Send + Sync + 'static,
        cx: &mut App,
    ) -> Entity<Self> {
        let hub = hub(cx);
        let query: Query<T> = Arc::new(query);
        let changes = hub.subscribe();
        let (revision, value) = hub.read(|read| Ok((read.revision(kinds)?, query(read)?))).unwrap_or_else(|err| {
            tracing::error!("Could not read {kinds:?}: {err}");
            (0, T::default())
        });
        cx.new(|cx: &mut Context<Self>| {
            let watch = cx.spawn(async move |this, cx| {
                let mut revision = revision;
                let executor = cx.background_executor().clone();
                let mut tick = executor.timer(Duration::from_secs(1));
                loop {
                    let mut received = std::pin::pin!(changes.recv());
                    let event = poll_fn(|cx| {
                        if hub.path().is_some() && std::pin::Pin::new(&mut tick).poll(cx).is_ready() {
                            return Poll::Ready(None);
                        }
                        received.as_mut().poll(cx).map(Some)
                    })
                    .await;
                    match event {
                        Some(Ok(commit)) if !kinds.iter().any(|kind| commit.touches(kind)) => continue,
                        Some(Err(_)) => break,
                        None => tick = executor.timer(Duration::from_secs(1)),
                        Some(Ok(_)) => {}
                    }
                    let (hub, query) = (hub.clone(), query.clone());
                    let read = cx
                        .background_spawn(async move {
                            hub.read(|read| {
                                let next = read.revision(kinds)?;
                                if next > revision { Ok(Some((next, query(read)?))) } else { Ok(None) }
                            })
                        })
                        .await;
                    match read {
                        Ok(Some((next, value))) => {
                            revision = next;
                            if this
                                .update(cx, |this, cx| {
                                    this.value = value;
                                    cx.notify();
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => tracing::error!("Could not read {kinds:?}: {err}"),
                    }
                }
            });
            Self { value, _watch: watch }
        })
    }
}

impl<T> Live<T> {
    pub fn get(&self) -> &T {
        &self.value
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use ar_data::settings::{self as settings_data, Settings, store::Store};

    use super::*;

    fn live_settings(hub: &Arc<Hub>, cx: &mut TestAppContext) -> Entity<Live<Settings>> {
        cx.update(|cx| {
            cx.set_global(GlobalHub(hub.clone()));
            Live::new(&[settings_data::KIND], settings_data::read, cx)
        })
    }

    #[test]
    fn a_setting_changed_reaches_the_live_query() {
        let mut cx = TestAppContext::single();
        let hub = Arc::new(Hub::in_memory().unwrap());
        let live = live_settings(&hub, &mut cx);
        Store::new(hub.clone()).set("appearance.text_scale", 130.into()).unwrap();
        cx.run_until_parked();
        assert_eq!(live.read_with(&cx, |live, _| live.get().appearance.text_scale), 130);
        Store::new(hub).reset("appearance.text_scale").unwrap();
        cx.run_until_parked();
        assert_eq!(live.read_with(&cx, |live, _| live.get().appearance.text_scale), 100);
    }

    #[test]
    fn another_instances_change_reaches_the_live_query() {
        let mut cx = TestAppContext::single();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let hub = Arc::new(Hub::open(&path).unwrap());
        let live = live_settings(&hub, &mut cx);
        // Another app instance writes the same file, and this one hears no commit.
        Store::new(Arc::new(Hub::open(&path).unwrap())).set("appearance.animations", false.into()).unwrap();
        cx.run_until_parked();
        assert!(live.read_with(&cx, |live, _| live.get().appearance.animations));
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(!live.read_with(&cx, |live, _| live.get().appearance.animations));
    }
}
