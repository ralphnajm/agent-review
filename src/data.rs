//! The data layer in the app: the one [`Hub`] everything reads and writes
//! through, and [`Live`] queries that views observe.

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, Global, Task};

use ar_data::sync::{Connector, Engine};
use ar_data::{Action, Actor, Error, Hub, Reader};
use ar_store::settings;
use ar_store::thread_data::ImportError;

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

/// Has the app use `hub`, for tests.
#[cfg(test)]
pub fn use_hub(hub: Arc<Hub>, cx: &mut App) {
    cx.set_global(GlobalHub(hub));
}

static DATABASE: OnceLock<Arc<Hub>> = OnceLock::new();

/// Opens the app's data (`hub.db` in its data folder), importing what older
/// builds kept in files, before anything reads it. When it can't be opened,
/// such as a file a newer build wrote, the app shows why and quits instead
/// of starting over with nothing ([`crate::ui::run_data_error`]).
pub fn open() -> Result<(), Error> {
    let path = settings::hub_file();
    let hub = Arc::new(Hub::open(&path)?);
    let data_dir = settings::data_dir();
    let file = settings::settings_file();
    if let Err(err) = ar_data::settings::import(&hub, &file, &data_dir) {
        tracing::error!("Could not import {}: {err}", file.display());
    }
    let file = settings::state_dir().join("ui-state.json");
    if let Err(err) = ar_data::ui_state::import(&hub, &file, &data_dir) {
        tracing::error!("Could not import {}: {err}", file.display());
    }
    ar_tasks::data::migrate(&hub)?;
    let dir = settings::tasks_dir();
    if let Err(err) = ar_tasks::legacy::import(&hub, &dir, &data_dir) {
        tracing::error!("Could not import the tasks in {}: {err}", dir.display());
    }
    let reviewed = ar_store::reviewed::ReviewedStore::new(settings::reviewed_dir());
    if let Err(err) = ar_tasks::reviews::import(&hub, &reviewed, &data_dir) {
        tracing::error!("Could not import the reviewed marks in {}: {err}", reviewed.dir().display());
    }
    // The threads, bots and rules are the app's own: a file a newer build wrote
    // stops it with that notice, rather than an empty sidebar or bot list.
    let imports: [(std::path::PathBuf, Import); 4] = [
        (settings::threads_dir(), ar_store::thread_data::import),
        (settings::threads_dir(), ar_store::thread_data::import_transcripts),
        (settings::policies_dir(), ar_store::policy::import),
        (settings::bots_dir(), import_bots),
    ];
    for (dir, import) in imports {
        match import(&hub, &dir, &data_dir) {
            Ok(()) => {}
            Err(ImportError::Newer { path, found, supported }) => {
                return Err(Error::NewerFile { path, found, supported });
            }
            Err(err) => tracing::error!("Could not import {}: {err}", dir.display()),
        }
    }
    // Threads from before participants were kept get theirs.
    match ar_tasks::participants::migrate(&hub) {
        Ok(0) => {}
        Ok(filled) => tracing::info!(filled, "Gave the threads from before their participants"),
        Err(err) => tracing::error!("Could not give the threads from before their participants: {err}"),
    }
    // Reviews from before they belonged to tickets get theirs.
    match ar_tasks::data::ticket_reviews(&hub) {
        Ok(0) => {}
        Ok(moved) => tracing::info!(moved, "Put the reviews from before on tickets"),
        Err(err) => tracing::error!("Could not put the reviews from before on tickets: {err}"),
    }
    // The follow-up reviews from before a ticket had one review become part of it.
    match ar_tasks::data::merge_review_chains(&hub) {
        Ok(0) => {}
        Ok(rewritten) => tracing::info!(rewritten, "Made the follow-up reviews from before one review a ticket"),
        Err(err) => tracing::error!("Could not make the follow-up reviews from before one review a ticket: {err}"),
    }
    if let Err(err) = migrate_legacy_review_branches(&hub) {
        tracing::error!("Could not migrate legacy review branches: {err}");
    }
    if let Err(err) = ar_tasks::trash::purge_expired(&hub, &ar_tasks::FileStore::of_hub(&hub), crate::clock::now()) {
        tracing::error!("Could not purge expired tasks: {err}");
    }
    // After a crash the running threads are still marked as running.
    recover_running(&hub);
    prune(&hub);
    // And once a day while the app runs.
    let daily = hub.clone();
    let pruning = std::thread::Builder::new().name("prune".into()).spawn(move || {
        loop {
            std::thread::sleep(Duration::from_hours(24));
            prune(&daily);
        }
    });
    if let Err(err) = pruning {
        tracing::error!("Could not start pruning the action log daily: {err}");
    }
    let _ = DATABASE.set(hub);
    Ok(())
}

/// Gives reviews from before branch pairs an initial committed comparison.
/// Existing snapshots mark reviews that already went through this migration.
fn migrate_legacy_review_branches(hub: &Hub) -> Result<(), Error> {
    use ar_repo::{files::WorkspaceInfo, pinned};
    use ar_store::thread_data::StoredThread;
    use ar_tasks::data::TaskAction;
    use ar_tasks::{Op, Role};

    let tasks = hub.read(ar_tasks::data::load)?;
    for task in tasks.all().filter(|task| task.review_request().is_some_and(|request| request.snapshot.is_none())) {
        let folder = if let Some(thread) = tasks.requester(task.id) {
            hub.read(|read| read.get::<StoredThread>(&thread.id))?
                .and_then(|stored| stored.meta.workspace)
                .unwrap_or(thread.project)
        } else if let Some(project) = &task.project {
            project.clone()
        } else {
            continue;
        };
        let info = WorkspaceInfo::of(&folder);
        match pinned::legacy(&info) {
            Ok(Some(pinned)) => {
                if let Some(root) = info.root
                    && let Err(err) = pinned::keep(&root, &pinned::head_ref(&task.id.to_string()), &pinned.head)
                {
                    tracing::warn!("Couldn't retain the snapshot for review {}: {err:#}", task.id);
                }
                let op = Op::PinReview { id: task.id, snapshot: crate::reviews::snapshot(pinned) };
                hub.apply(&Actor::App, &TaskAction::new(Role::App, op))?;
            }
            Ok(None) => (),
            Err(err) => tracing::warn!("Couldn't migrate review {}: {err:#}", task.id),
        }
    }
    Ok(())
}

/// At quit, record the interrupted turns before stopping their sessions. At
/// startup, do the same for turns left running by a crash.
pub fn recover_running(hub: &Hub) {
    if let Err(err) = hub.apply(&Actor::App, &ar_store::thread_data::ThreadAction::RecoverRunning) {
        tracing::error!("Could not save the threads to resume: {err}");
    }
}

/// Imports the bots in `dir`, and those in the trash.
fn import_bots(hub: &Hub, dir: &Path, data_dir: &Path) -> Result<(), ImportError> {
    ar_store::bots::import(hub, dir, &settings::bots_trash_dir(), data_dir, crate::clock::now())
}

/// A one-time import of files from before the data layer.
type Import = fn(&Hub, &Path, &Path) -> Result<(), ImportError>;

/// Forgets the action log's old entries ([`Hub::prune`]), so it stays bounded.
fn prune(hub: &Hub) {
    match hub.prune() {
        Ok(0) => {}
        Ok(pruned) => tracing::info!(pruned, "Pruned the action log"),
        Err(err) => tracing::error!("Could not prune the action log: {err}"),
    }
}

/// The app's data, as [`open`] opened it. Only tests get here without it,
/// and get a database in memory.
pub fn database() -> &'static Arc<Hub> {
    DATABASE.get_or_init(|| Arc::new(Hub::in_memory().expect("a database in memory opens")))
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
        let mut connectors = connectors();
        connectors.extend(crate::connectors::app_connectors());
        match Engine::start(&hub, connectors) {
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
        // Heard from before it's read, so no commit falls between.
        let changes = hub.subscribe();
        let value = hub.read(|read| query(read)).unwrap_or_else(|err| {
            tracing::error!("Could not read {kinds:?}: {err}");
            T::default()
        });
        cx.new(|cx: &mut Context<Self>| {
            let watch = cx.spawn(async move |this, cx| {
                while let Ok(changed) = changes.recv().await {
                    // Whatever else came meanwhile is covered by this read.
                    let mut touched = kinds.iter().any(|kind| changed.touches(kind));
                    while let Ok(more) = changes.try_recv() {
                        touched |= kinds.iter().any(|kind| more.touches(kind));
                    }
                    if !touched {
                        continue;
                    }
                    let (hub, query) = (hub.clone(), query.clone());
                    let read = cx.background_spawn(async move { hub.read(|read| query(read)) }).await;
                    let updated = this.update(cx, |this, cx| match read {
                        Ok(value) => {
                            this.value = value;
                            cx.notify();
                        }
                        Err(err) => tracing::error!("Could not read {kinds:?}: {err}"),
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            });
            Self { value, _watch: watch }
        })
    }
}

/// How often, while a window of the app is focused, the hub looks for other
/// processes' commits (an agent's tool server writing through the app's tools).
const CATCH_UP: Duration = Duration::from_secs(3);

/// Has the [`Live`] queries hear other processes' commits too: one check of the
/// database every few seconds ([`Hub::catch_up`]), only while the app is focused.
/// This process's own commits reach them as they're made.
pub fn follow_other_processes(cx: &mut App) {
    let hub = hub(cx);
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(CATCH_UP).await;
            if !cx.update(|cx| cx.active_window().is_some()) {
                continue;
            }
            let hub = hub.clone();
            if let Err(err) = cx.background_spawn(async move { hub.catch_up() }).await {
                tracing::warn!("Could not look for other processes' changes: {err}");
            }
        }
    })
    .detach();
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
    fn the_sidebars_threads_follow_thread_actions() {
        use ar_store::thread_data::{self, StoredThread, ThreadAction};
        use ar_store::threads::{ThreadMeta, ThreadState};

        let cx = TestAppContext::single();
        let hub = Arc::new(Hub::in_memory().unwrap());
        let live = cx.update(|cx| {
            cx.set_global(GlobalHub(hub.clone()));
            Live::new(thread_data::KINDS, thread_data::all, cx)
        });
        let meta: ThreadMeta = serde_json::from_value(serde_json::json!({
            "id": "a", "agent": "claude", "title": "Fix it", "created": 1, "updated": 1
        }))
        .unwrap();
        let project = std::path::PathBuf::from("/p");
        hub.apply(&Actor::App, &ThreadAction::Create { project: project.clone(), meta }).unwrap();
        cx.run_until_parked();
        let read = |cx: &TestAppContext| live.read_with(cx, |live, _| live.get().clone());
        let threads: Vec<StoredThread> = read(&cx);
        assert_eq!((threads.len(), threads[0].project_key.clone()), (1, thread_data::project_key(&project)));
        hub.apply(&Actor::App, &ThreadAction::MarkDone { id: "a".into(), at: 2 }).unwrap();
        cx.run_until_parked();
        assert_eq!(read(&cx)[0].meta.state, ThreadState::Done);
        // A draft isn't the sidebar's: no read for it.
        let draft = ThreadAction::SaveDraft { project, thread: None, draft: ar_store::threads::Draft::default() };
        hub.apply(&Actor::Operator, &draft).unwrap();
        cx.run_until_parked();
        assert_eq!(read(&cx).len(), 1);
    }

    #[test]
    fn another_process_change_reaches_the_live_query() {
        let mut cx = TestAppContext::single();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let hub = Arc::new(Hub::open(&path).unwrap());
        let live = live_settings(&hub, &mut cx);
        // Another process writes the same file, and this one hears no commit.
        Store::new(Arc::new(Hub::open(&path).unwrap())).set("appearance.animations", false.into()).unwrap();
        cx.run_until_parked();
        assert!(live.read_with(&cx, |live, _| live.get().appearance.animations));
        // Until the hub catches up, as it does every few seconds while the app is focused.
        assert_eq!(hub.catch_up().unwrap(), 1);
        cx.run_until_parked();
        assert!(!live.read_with(&cx, |live, _| live.get().appearance.animations));
    }
}
