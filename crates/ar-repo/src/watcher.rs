//! Watches a repository and reports when its changes may need refreshing,
//! and watches a directory's files.
//!
//! Only directories git cares about are watched (one inotify watch each), so
//! large ignored trees such as `node_modules` or `target` cost nothing.
//!
//! Every watch shares one notifier (on Linux, one inotify instance: a
//! per-user resource, 128 by default, that every other program on the desktop
//! draws on too), whatever the number of repositories open. When none can be
//! had, a watch looks every few seconds instead (at its files' times and
//! sizes, reporting only what changed) and takes the notifier once it can.
//! When the notifier's queue overflows, every watch reports a change.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher};

use crate::git::Repo;

/// Wait for this much quiet before reporting a change…
const SETTLE: Duration = Duration::from_millis(250);
/// …but never delay a report longer than this while changes keep coming.
const MAX_DELAY: Duration = Duration::from_secs(1);
/// How often a watch with no notifier looks again, and asks for one again.
const POLL: Duration = Duration::from_secs(3);

/// Stops watching when dropped: the watch's thread ends and its paths are let go.
pub struct WatchHandle {
    stop: Arc<AtomicBool>,
    wake: Sender<Heard>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.wake.send(Heard::Stop);
    }
}

/// What a watch's thread hears: the notifier, or its handle let go.
enum Heard {
    Event(notify::Result<Event>),
    Stop,
}

/// Starts watching `repo`; `on_change` is called from a background thread.
pub fn watch(repo: Repo, common_dir: Option<PathBuf>, on_change: impl Fn() + Send + 'static) -> WatchHandle {
    watch_on(&HUB, repo, common_dir, on_change)
}

/// Starts watching the files directly inside `dir`, creating it if needed;
/// `on_change` is called from a background thread.
pub fn watch_dir(dir: PathBuf, on_change: impl Fn() + Send + 'static) -> WatchHandle {
    watch_dir_on(&HUB, dir, on_change)
}

/// Whether a watch follows `path` (a repository's root, or a folder), with
/// the notifier or by looking.
pub fn is_followed(path: &Path) -> bool {
    lock(&HUB.following).contains_key(path)
}

fn watch_on(
    hub: &'static Hub,
    repo: Repo,
    common_dir: Option<PathBuf>,
    on_change: impl Fn() + Send + 'static,
) -> WatchHandle {
    let mut target = RepoWatch { repo, common_dir, dirs: BTreeSet::new(), polled: None, looked: None };
    spawn(hub, "repo-watcher", move |thread| thread.follow(&mut target, &on_change))
}

fn watch_dir_on(hub: &'static Hub, dir: PathBuf, on_change: impl Fn() + Send + 'static) -> WatchHandle {
    spawn(hub, "dir-watcher", move |thread| {
        if let Err(err) = std::fs::create_dir_all(&dir) {
            tracing::warn!("Not watching {}: {err}", dir.display());
            return;
        }
        thread.follow(&mut DirWatch { dir }, &on_change);
    })
}

fn spawn(hub: &'static Hub, name: &str, run: impl FnOnce(&WatchThread) + Send + 'static) -> WatchHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let (wake, heard) = channel();
    let thread = WatchThread { hub, stop: Arc::clone(&stop), wake: wake.clone(), heard };
    std::thread::Builder::new().name(name.into()).spawn(move || run(&thread)).ok();
    WatchHandle { stop, wake }
}

/// What a watch follows.
trait Watched {
    /// What's watched, for the log.
    fn name(&self) -> &Path;
    /// Asks `watches` for the paths to watch; fails when the first can't be.
    fn register(&mut self, watches: &mut Watches) -> notify::Result<()>;
    /// Whether `event` may have changed what's watched; it may watch more paths.
    fn accept(&mut self, watches: &mut Watches, event: &Event) -> bool;
    /// Events may have been missed (the notifier's queue overflowed): looks
    /// again for paths to watch.
    fn rescan(&mut self, _watches: &mut Watches) {}
    /// A cheap summary of what's watched, compared between looks while
    /// there's no notifier.
    fn look(&mut self) -> u64;
}

/// A watch's own thread: it waits on the notifier, or looks every [`Hub::poll`]
/// while there's none, until its handle is let go.
struct WatchThread {
    hub: &'static Hub,
    stop: Arc<AtomicBool>,
    wake: Sender<Heard>,
    heard: Receiver<Heard>,
}

impl WatchThread {
    fn follow(&self, target: &mut dyn Watched, on_change: &dyn Fn()) {
        let _following = Following::new(self.hub, target.name());
        let mut watches = Watches::new(self.hub, self.wake.clone());
        if let Err(err) = target.register(&mut watches) {
            drop(watches);
            let (name, every) = (target.name().display(), self.hub.poll.as_secs_f32());
            tracing::warn!("Looking at {name} every {every}s, not watching it: {err}");
            let Some(got) = self.poll(target, on_change) else { return };
            tracing::info!("Watching {} now", target.name().display());
            watches = got;
        }
        self.debounce(target, &mut watches, on_change);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Calls `on_change` once accepted events settle, until stopped.
    fn debounce(&self, target: &mut dyn Watched, watches: &mut Watches, on_change: &dyn Fn()) {
        let mut first_pending: Option<Instant> = None;
        let mut last_event = Instant::now();
        loop {
            // Nothing pending, it sleeps until it hears something.
            let heard = match first_pending {
                None => self.heard.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(first) => {
                    let due = (last_event + SETTLE).min(first + MAX_DELAY);
                    self.heard.recv_timeout(due.saturating_duration_since(Instant::now()))
                }
            };
            if self.stopped() {
                return;
            }
            let changed = match heard {
                Ok(Heard::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => false,
                Ok(Heard::Event(Ok(event))) if event.need_rescan() => {
                    target.rescan(watches);
                    true
                }
                Ok(Heard::Event(Ok(event))) => target.accept(watches, &event),
                // The notifier failed: what it would have said is lost.
                Ok(Heard::Event(Err(_))) => true,
            };
            if changed {
                last_event = Instant::now();
                first_pending.get_or_insert(last_event);
            }
            if let Some(first) = first_pending
                && (last_event.elapsed() >= SETTLE || first.elapsed() >= MAX_DELAY)
            {
                first_pending = None;
                on_change();
            }
        }
    }

    /// Without a notifier: every [`Hub::poll`], calls `on_change` when what's
    /// watched looks different, and asks for a notifier again; returns the
    /// watches once it has one, or `None` once stopped.
    fn poll(&self, target: &mut dyn Watched, on_change: &dyn Fn()) -> Option<Watches> {
        let mut seen = target.look();
        loop {
            let due = Instant::now() + self.hub.poll;
            loop {
                match self.heard.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(Heard::Stop) | Err(RecvTimeoutError::Disconnected) => return None,
                    Err(RecvTimeoutError::Timeout) => break,
                    // Left from a registration that failed.
                    Ok(Heard::Event(_)) => {}
                }
            }
            if self.stopped() {
                return None;
            }
            let mut watches = Watches::new(self.hub, self.wake.clone());
            let watches = target.register(&mut watches).is_ok().then_some(watches);
            // Once watched, a change since the last look would go unheard otherwise.
            let now = target.look();
            if now != seen {
                seen = now;
                on_change();
            }
            if watches.is_some() {
                return watches;
            }
        }
    }
}

/// Counts a watch's thread in [`Hub::following`] while it runs.
struct Following {
    hub: &'static Hub,
    path: PathBuf,
}

impl Following {
    fn new(hub: &'static Hub, path: &Path) -> Self {
        *lock(&hub.following).entry(path.to_path_buf()).or_default() += 1;
        Self { hub, path: path.to_path_buf() }
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        let mut following = lock(&self.hub.following);
        if let Some(count) = following.get_mut(&self.path) {
            *count -= 1;
            if *count == 0 {
                following.remove(&self.path);
            }
        }
    }
}

/// A repository: its files, outside what git ignores, and its HEAD, index and refs.
struct RepoWatch {
    repo: Repo,
    common_dir: Option<PathBuf>,
    /// The work tree's folders watched.
    dirs: BTreeSet<PathBuf>,
    /// The work tree's folders looked at while there's no notifier, listed
    /// again when what's looked at changes.
    polled: Option<BTreeSet<PathBuf>>,
    /// What the last look saw.
    looked: Option<u64>,
}

impl Watched for RepoWatch {
    fn name(&self) -> &Path {
        &self.repo.root
    }

    fn register(&mut self, watches: &mut Watches) -> notify::Result<()> {
        // HEAD and index changes (commits, staging, checkouts) live in the git dir.
        watches.add(&self.repo.git_dir, RecursiveMode::NonRecursive)?;
        // The reflog is appended on every commit, even when the index is untouched.
        let _ = watches.add(&self.repo.git_dir.join("logs"), RecursiveMode::NonRecursive);
        if let Some(common_dir) = &self.common_dir {
            let _ = watches.add(common_dir, RecursiveMode::NonRecursive);
            let _ = watches.add(&common_dir.join("refs"), RecursiveMode::Recursive);
        }
        self.dirs.clear();
        self.rescan(watches);
        Ok(())
    }

    fn accept(&mut self, watches: &mut Watches, event: &Event) -> bool {
        if is_write(event.kind)
            && self.common_dir.as_deref().is_some_and(|dir| {
                event.paths.iter().any(|path| {
                    path.strip_prefix(dir).is_ok_and(|inside| {
                        inside == Path::new("packed-refs")
                            || (inside.starts_with("refs") && inside.extension().is_none_or(|ext| ext != "lock"))
                    })
                })
            })
        {
            return true;
        }
        if !is_relevant(&self.repo, event) {
            return false;
        }
        // A folder deleted or moved away: the system let its watch go, so it's
        // forgotten, to be watched again if it comes back.
        if is_gone(event.kind) {
            for path in &event.paths {
                self.forget_dirs(watches, path);
            }
        }
        if is_new(event.kind) {
            for path in &event.paths {
                watch_new_dir(&self.repo, watches, &mut self.dirs, path);
            }
        }
        true
    }

    fn rescan(&mut self, watches: &mut Watches) {
        let listed = self.repo.watched_dirs().unwrap_or_default();
        // Events were missed: a folder may have gone, or gone and come back without
        // its watch. The folders gone are forgotten, and every other is watched anew.
        let gone: Vec<PathBuf> = self.dirs.difference(&listed).cloned().collect();
        for dir in gone {
            self.forget_dirs(watches, &dir);
        }
        for dir in listed {
            if watches.renew(&dir).is_ok() {
                self.dirs.insert(dir);
            }
        }
    }

    fn look(&mut self) -> u64 {
        let mut hasher = DefaultHasher::new();
        let git_dir = &self.repo.git_dir;
        for file in ["HEAD", "index", "packed-refs", "logs/HEAD"] {
            stamp(&git_dir.join(file), &mut hasher);
        }
        if let Some(common_dir) = &self.common_dir {
            stamp(&common_dir.join("packed-refs"), &mut hasher);
            stamp_tree(&common_dir.join("refs"), &mut hasher);
        }
        let repo = &self.repo;
        let with_dirs = |dirs: &BTreeSet<PathBuf>| {
            let mut hasher = hasher.clone();
            for dir in dirs {
                stamp_dir(dir, &mut hasher);
            }
            hasher.finish()
        };
        let mut look = with_dirs(self.polled.get_or_insert_with(|| repo.watched_dirs().unwrap_or_default()));
        // Something changed, maybe a folder made or removed: they're listed again.
        if self.looked.is_some_and(|looked| looked != look) {
            look = with_dirs(self.polled.insert(repo.watched_dirs().unwrap_or_default()));
        }
        self.looked = Some(look);
        look
    }
}

impl RepoWatch {
    /// Forgets the folder `path` and the folders watched under it: they're gone.
    fn forget_dirs(&mut self, watches: &mut Watches, path: &Path) {
        let gone: Vec<PathBuf> =
            self.dirs.range(path.to_path_buf()..).take_while(|dir| dir.starts_with(path)).cloned().collect();
        for dir in gone {
            self.dirs.remove(&dir);
            watches.forget(&dir);
        }
    }
}

/// The files directly inside a folder.
struct DirWatch {
    dir: PathBuf,
}

impl Watched for DirWatch {
    fn name(&self) -> &Path {
        &self.dir
    }

    fn register(&mut self, watches: &mut Watches) -> notify::Result<()> {
        watches.add(&self.dir, RecursiveMode::NonRecursive)
    }

    fn accept(&mut self, _: &mut Watches, event: &Event) -> bool {
        is_write(event.kind)
    }

    fn look(&mut self) -> u64 {
        let mut hasher = DefaultHasher::new();
        stamp_dir(&self.dir, &mut hasher);
        hasher.finish()
    }
}

/// Adds `path`'s size and time of change to `hasher`, or that it's missing.
fn stamp(path: &Path, hasher: &mut DefaultHasher) {
    path.hash(hasher);
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        (meta.len(), meta.modified().ok()).hash(hasher);
    }
}

/// Stamps the files directly inside `dir`, and its folders' names (a folder
/// is looked into only if it's watched too).
fn stamp_dir(dir: &Path, hasher: &mut DefaultHasher) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            entry.file_name().hash(hasher);
        } else {
            stamp(&entry.path(), hasher);
        }
    }
}

/// Stamps every file under `dir`.
fn stamp_tree(dir: &Path, hasher: &mut DefaultHasher) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            stamp_tree(&entry.path(), hasher);
        } else {
            stamp(&entry.path(), hasher);
        }
    }
}

fn watch_new_dir(repo: &Repo, watches: &mut Watches, dirs: &mut BTreeSet<PathBuf>, path: &Path) {
    if !path.is_dir() || dirs.contains(path) || repo.is_ignored(path) {
        return;
    }
    // Asked of the system even if the path is watched for another watch: a folder made
    // again where one was deleted is a new folder, which the old one's watch doesn't follow.
    if watches.renew(path).is_ok() {
        dirs.insert(path.to_path_buf());
    }
    // Directories created together with their contents (`mkdir -p`, `git checkout`).
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            watch_new_dir(repo, watches, dirs, &entry.path());
        }
    }
}

/// Whether an event may have changed what a file or directory holds.
fn is_write(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Name(_) | ModifyKind::Any)
            | EventKind::Access(AccessKind::Close(AccessMode::Write))
    )
}

/// Whether an event says its paths are gone: deleted, or moved away.
fn is_gone(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Remove(RemoveKind::Folder | RemoveKind::Any | RemoveKind::Other)
            | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    )
}

/// Whether an event says its paths may be new folders: made, or moved in.
fn is_new(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any)
            | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both | RenameMode::Any))
    )
}

fn is_relevant(repo: &Repo, event: &Event) -> bool {
    is_write(event.kind)
        && event.paths.iter().any(|path| {
            if let Ok(inside) = path.strip_prefix(&repo.git_dir) {
                // Lock files and object writes are noise; the final rename is what counts.
                return matches!(inside.to_str(), Some("index" | "HEAD" | "packed-refs" | "logs/HEAD"));
            }
            !path.components().any(|c| c.as_os_str() == ".git")
        })
}

/// The process's one notifier and what it watches for whom.
static HUB: LazyLock<Hub> = LazyLock::new(|| Hub::new(make_watcher, POLL));

/// Makes a notifier that hands its events to `routes`.
type MakeWatcher = dyn Fn(Arc<Mutex<Routes>>) -> notify::Result<Box<dyn Watcher + Send>> + Send + Sync;

/// A notifier shared by watches, and what it watches for whom. Two locks,
/// never taken the other way round: the notifier's thread hands events over
/// while holding `routes`, and adding a path to the notifier may wait on that
/// thread.
struct Hub {
    notifier: Mutex<Notifier>,
    routes: Arc<Mutex<Routes>>,
    make: Box<MakeWatcher>,
    /// How often a watch with no notifier looks again.
    poll: Duration,
    /// How many watches' threads follow each path.
    following: Mutex<HashMap<PathBuf, usize>>,
}

impl Hub {
    fn new(
        make: impl Fn(Arc<Mutex<Routes>>) -> notify::Result<Box<dyn Watcher + Send>> + Send + Sync + 'static,
        poll: Duration,
    ) -> Self {
        Self {
            notifier: Mutex::default(),
            routes: Arc::default(),
            make: Box::new(make),
            poll,
            following: Mutex::default(),
        }
    }

    #[cfg(test)]
    fn is_watching(&self, path: &Path) -> bool {
        lock(&self.notifier).watching.contains_key(path)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Notifier {
    /// Made with the first watch, and tried again with the next while it can't be.
    watcher: Option<Box<dyn Watcher + Send>>,
    /// Each path the notifier watches, and how.
    watching: HashMap<PathBuf, RecursiveMode>,
    /// How many notifiers were made (one, unless making one failed).
    #[cfg(test)]
    made: usize,
}

fn make_watcher(routes: Arc<Mutex<Routes>>) -> notify::Result<Box<dyn Watcher + Send>> {
    // Headless checks exercise registrations even if the kernel has no free instances.
    #[cfg(debug_assertions)]
    if std::env::var_os("AR_TEST_NULL_WATCHER").is_some() {
        return Ok(Box::new(notify::NullWatcher));
    }
    let watcher = notify::recommended_watcher(move |event| lock(&routes).route(event))?;
    Ok(Box::new(watcher))
}

#[derive(Default)]
struct Routes {
    next: u64,
    /// Each watched path (as asked for, and as the system names it), with the
    /// watches that asked for it and how.
    by_path: HashMap<PathBuf, Vec<(u64, RecursiveMode)>>,
    senders: HashMap<u64, Sender<Heard>>,
}

impl Routes {
    /// Hands `event` to the watches whose paths it's in.
    fn route(&self, event: notify::Result<Event>) {
        let Ok(event) = event else {
            for sender in self.senders.values() {
                let _ = sender.send(Heard::Event(Err(notify::Error::generic("the notifier failed"))));
            }
            return;
        };
        let mut to = BTreeSet::new();
        for path in &event.paths {
            for (depth, at) in path.ancestors().enumerate() {
                for (id, mode) in self.by_path.get(at).into_iter().flatten() {
                    // A path's own events and its entries', or anything under it if recursive.
                    if depth <= 1 || *mode == RecursiveMode::Recursive {
                        to.insert(*id);
                    }
                }
            }
        }
        // Where a system names paths otherwise than they were asked for, and for
        // events with no path (a rescan, after the queue every watch shares
        // overflowed), every watch hears it rather than none.
        if to.is_empty() && (event.paths.is_empty() || cfg!(not(target_os = "linux"))) {
            to.extend(self.senders.keys());
        }
        for id in to {
            if let Some(sender) = self.senders.get(&id) {
                let _ = sender.send(Heard::Event(Ok(event.clone())));
            }
        }
    }
}

/// One watch's paths on the shared notifier; they're let go when it drops.
struct Watches {
    hub: &'static Hub,
    id: u64,
    /// Each path watched, with the names it's routed by ([`names_of`], kept:
    /// a path gone can't be canonicalized any more).
    paths: Vec<(PathBuf, Vec<PathBuf>)>,
}

impl Watches {
    fn new(hub: &'static Hub, sender: Sender<Heard>) -> Self {
        let mut routes = lock(&hub.routes);
        routes.next += 1;
        let id = routes.next;
        routes.senders.insert(id, sender);
        Self { hub, id, paths: Vec::new() }
    }

    /// Watches `path` too; fails when the notifier can't watch it, or there's none.
    fn add(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        self.add_as(path, mode, false)
    }

    /// Watches the folder `path` (not what's under it), asking the system again
    /// even if it's watched already: the folder there may not be the one watched.
    fn renew(&mut self, path: &Path) -> notify::Result<()> {
        self.add_as(path, RecursiveMode::NonRecursive, true)
    }

    fn add_as(&mut self, path: &Path, mode: RecursiveMode, renew: bool) -> notify::Result<()> {
        let mut notifier = lock(&self.hub.notifier);
        if !self.paths.iter().any(|(watched, _)| watched == path) {
            let names = names_of(path);
            let mut routes = lock(&self.hub.routes);
            for name in &names {
                routes.by_path.entry(name.clone()).or_default().push((self.id, mode));
            }
            self.paths.push((path.to_path_buf(), names));
        }
        if notifier.watcher.is_none() {
            notifier.watcher = Some((self.hub.make)(Arc::clone(&self.hub.routes))?);
            #[cfg(test)]
            {
                notifier.made += 1;
            }
        }
        // A path watched already stays as it is, unless this watch needs what's under it too.
        let needed = match notifier.watching.get(path) {
            None => true,
            Some(RecursiveMode::NonRecursive) => renew || mode == RecursiveMode::Recursive,
            Some(RecursiveMode::Recursive) => false,
        };
        if needed {
            let watcher = notifier.watcher.as_mut().expect("made above");
            watcher.watch(path, mode)?;
            if notifier.watching.insert(path.to_path_buf(), mode).is_none() {
                tracing::debug!(path = %path.display(), "Registered watch path");
            }
        }
        Ok(())
    }

    /// Stops watching `path`, a folder gone: the notifier lets it go, unless
    /// another watch still has it (which hears it's gone too).
    fn forget(&mut self, path: &Path) {
        let Some(at) = self.paths.iter().position(|(watched, _)| watched == path) else { return };
        let (path, names) = self.paths.swap_remove(at);
        let mut notifier = lock(&self.hub.notifier);
        let unwatched = {
            let mut routes = lock(&self.hub.routes);
            self.unroute(&mut routes, &names);
            !routes.by_path.contains_key(&path)
        };
        if unwatched {
            Self::unwatch(&mut notifier, &path);
        }
    }

    /// Takes this watch off the routes of `names`.
    fn unroute(&self, routes: &mut Routes, names: &[PathBuf]) {
        for name in names {
            if let Some(watching) = routes.by_path.get_mut(name) {
                watching.retain(|(id, _)| *id != self.id);
                if watching.is_empty() {
                    routes.by_path.remove(name);
                }
            }
        }
    }

    /// Has the notifier let `path` go.
    fn unwatch(notifier: &mut Notifier, path: &Path) {
        if notifier.watching.remove(path).is_some()
            && let Some(watcher) = notifier.watcher.as_mut()
        {
            // Fails for a folder deleted, which the system let go already.
            let _ = watcher.unwatch(path);
            tracing::debug!(path = %path.display(), "Released watch path");
        }
    }
}

impl Drop for Watches {
    fn drop(&mut self) {
        // Serialize route removal and native unwatching with additions.
        let mut notifier = lock(&self.hub.notifier);
        let mut unwatched = Vec::new();
        {
            let mut routes = lock(&self.hub.routes);
            routes.senders.remove(&self.id);
            for (path, names) in &self.paths {
                self.unroute(&mut routes, names);
                if !routes.by_path.contains_key(path) {
                    unwatched.push(path.clone());
                }
            }
        }
        for path in unwatched {
            Self::unwatch(&mut notifier, &path);
        }
    }
}

/// `path` as asked for, and as the system names it when that differs.
fn names_of(path: &Path) -> Vec<PathBuf> {
    let mut names = vec![path.to_path_buf()];
    if let Ok(canonical) = path.canonicalize()
        && canonical != path
    {
        names.push(canonical);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicUsize;

    use notify::event::Flag;

    /// The next change `rx` hears within a few seconds, if any.
    fn next(rx: &Receiver<Heard>) -> Option<Event> {
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                // Another program opening or reading the folder isn't a change.
                Ok(Heard::Event(Ok(event))) if matches!(event.kind, EventKind::Access(_)) => {}
                Ok(Heard::Event(Ok(event))) => return Some(event),
                _ => return None,
            }
        }
    }

    /// The events `rx` got so far.
    fn got(rx: &Receiver<Heard>) -> Vec<Event> {
        rx.try_iter()
            .filter_map(|heard| match heard {
                Heard::Event(Ok(event)) => Some(event),
                _ => None,
            })
            .collect()
    }

    /// Waits up to a few seconds for `done`.
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A hub of its own, looking every 50ms without a notifier, with one
    /// (that never hears anything by itself) while `free` is set.
    fn test_hub(free: &Arc<AtomicBool>) -> &'static Hub {
        let free = Arc::clone(free);
        let make = move |_| -> notify::Result<Box<dyn Watcher + Send>> {
            if free.load(Ordering::Relaxed) {
                Ok(Box::new(notify::NullWatcher))
            } else {
                Err(notify::Error::generic("no notifier left"))
            }
        };
        Box::leak(Box::new(Hub::new(make, Duration::from_millis(50))))
    }

    /// Counts the calls of the `on_change` it gives.
    fn counter() -> (Arc<AtomicUsize>, impl Fn() + Send + 'static) {
        let count = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&count);
        (count, move || {
            counted.fetch_add(1, Ordering::Relaxed);
        })
    }

    fn written(path: &str) -> Event {
        Event::new(EventKind::Create(CreateKind::File)).add_path(PathBuf::from(path))
    }

    #[test]
    fn events_reach_the_watches_whose_paths_they_are_in() {
        let mut routes = Routes::default();
        let (shallow_tx, shallow) = channel();
        let (deep_tx, deep) = channel();
        routes.senders.insert(1, shallow_tx);
        routes.senders.insert(2, deep_tx);
        routes.by_path.insert("/repo".into(), vec![(1, RecursiveMode::NonRecursive)]);
        routes.by_path.insert("/repo/meta/refs".into(), vec![(2, RecursiveMode::Recursive)]);

        // A watched folder's own entries reach its watch; deeper ones only a recursive watch.
        routes.route(Ok(written("/repo/README.md")));
        routes.route(Ok(written("/repo/meta/refs/heads/work/branch")));
        routes.route(Ok(written("/repo/src/main.rs")));
        let paths = |rx: &Receiver<Heard>| got(rx).into_iter().flat_map(|event| event.paths).collect::<Vec<_>>();
        assert_eq!(paths(&shallow), [PathBuf::from("/repo/README.md")]);
        assert_eq!(paths(&deep), [PathBuf::from("/repo/meta/refs/heads/work/branch")]);

        // A rescan, which names no path, reaches every watch.
        routes.route(Ok(Event::new(EventKind::Any)));
        assert_eq!(shallow.try_iter().count(), 1);
        assert_eq!(deep.try_iter().count(), 1);
    }

    #[test]
    fn watches_share_one_notifier_and_hear_only_their_own_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        std::fs::create_dir_all(first.join("deep")).unwrap();
        std::fs::create_dir_all(&second).unwrap();

        let (tx, heard_one) = channel();
        let mut one = Watches::new(&HUB, tx);
        if let Err(err) = one.add(&first, RecursiveMode::Recursive) {
            // Every inotify instance the user may have is taken, by other programs.
            eprintln!("No notifier to test with: {err}");
            return;
        }
        let (tx, heard_two) = channel();
        let mut two = Watches::new(&HUB, tx);
        two.add(&second, RecursiveMode::NonRecursive).unwrap();
        assert_eq!(lock(&HUB.notifier).made, 1, "one notifier for every watch");

        std::fs::write(first.join("deep/file"), "x").unwrap();
        let event = next(&heard_one).expect("the recursive watch hears a change deep inside");
        assert!(event.paths.iter().any(|path| path.ends_with("deep/file")), "{event:?}");
        std::fs::write(second.join("file"), "x").unwrap();
        let event = next(&heard_two).expect("the other watch hears its own folder");
        assert!(
            event
                .paths
                .iter()
                .all(|path| path.starts_with(second.canonicalize().unwrap()) || path.starts_with(&second))
        );
        assert!(got(&heard_one).iter().all(|event| event.paths.iter().all(|path| !path.starts_with(&second))));

        // Let go, a watch's paths leave the notifier, unless another watch still wants them.
        let mut three = Watches::new(&HUB, channel().0);
        three.add(&second, RecursiveMode::NonRecursive).unwrap();
        drop(two);
        assert!(lock(&HUB.notifier).watching.contains_key(&second));
        drop(three);
        assert!(!lock(&HUB.notifier).watching.contains_key(&second));
        drop(one);
        assert!(!lock(&HUB.notifier).watching.contains_key(&first));
        assert!(!lock(&HUB.routes).by_path.keys().any(|path| path.starts_with(dir.path())));
    }

    #[test]
    fn polling_switches_to_the_notifier_once_one_is_free_and_is_quiet_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(AtomicBool::new(false));
        let hub = test_hub(&free);
        let (changes, on_change) = counter();
        let handle = watch_dir_on(hub, dir.path().to_path_buf(), on_change);

        // Nothing changes: nothing is reported, however many looks.
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(changes.load(Ordering::Relaxed), 0, "an idle folder costs nothing");
        // A file written is seen at the next look, once.
        std::fs::write(dir.path().join("file"), "x").unwrap();
        wait_until("a look sees the file", || changes.load(Ordering::Relaxed) == 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(changes.load(Ordering::Relaxed), 1);
        assert!(!hub.is_watching(dir.path()));

        // A notifier comes free: the watch takes it, and says nothing as nothing changed.
        free.store(true, Ordering::Relaxed);
        wait_until("the watch takes the notifier", || hub.is_watching(dir.path()));
        assert_eq!(lock(&hub.notifier).made, 1);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(changes.load(Ordering::Relaxed), 1, "no looks once watched");
        // What the notifier hears is reported now.
        let written = Event::new(EventKind::Create(CreateKind::File)).add_path(dir.path().join("other"));
        lock(&hub.routes).route(Ok(written));
        wait_until("the notifier's event is reported", || changes.load(Ordering::Relaxed) == 2);

        // Let go, the watch's thread ends and its path leaves the notifier.
        assert!(lock(&hub.following).contains_key(dir.path()));
        drop(handle);
        wait_until("the thread ends", || Arc::strong_count(&changes) == 1);
        assert!(!lock(&hub.following).contains_key(dir.path()));
        assert!(!hub.is_watching(dir.path()));
        assert!(lock(&hub.routes).senders.is_empty());
    }

    #[test]
    fn a_rescan_reaches_every_watch_as_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let (files, repo_root) = (dir.path().join("files"), dir.path().join("repo"));
        std::fs::create_dir_all(&repo_root).unwrap();
        let repo = Repo::init(&repo_root).unwrap();
        let git_dir = repo.git_dir.clone();
        let hub = test_hub(&Arc::new(AtomicBool::new(true)));
        let (dir_changes, on_dir_change) = counter();
        let (repo_changes, on_repo_change) = counter();
        let _dir_watch = watch_dir_on(hub, files.clone(), on_dir_change);
        let _repo_watch = watch_on(hub, repo, None, on_repo_change);
        wait_until("both are watched", || hub.is_watching(&files) && hub.is_watching(&git_dir));

        // The shared queue overflowed: inotify's notifier says so with an event naming no path.
        let overflow = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        lock(&hub.routes).route(Ok(overflow));
        wait_until("the folder's watch reports a change", || dir_changes.load(Ordering::Relaxed) == 1);
        wait_until("the repo's watch reports a change", || repo_changes.load(Ordering::Relaxed) == 1);

        // As does a notifier that failed.
        lock(&hub.routes).route(Err(notify::Error::generic("read failed")));
        wait_until("both report it", || {
            dir_changes.load(Ordering::Relaxed) == 2 && repo_changes.load(Ordering::Relaxed) == 2
        });
    }

    #[test]
    fn a_folder_deleted_and_made_again_is_watched_again() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path()).unwrap();
        let src = repo.root.join("src");
        std::fs::create_dir_all(src.join("deep")).unwrap();
        std::fs::write(src.join("deep/main.rs"), "x").unwrap();
        // A hub of its own, with the system's notifier.
        let hub: &'static Hub = Box::leak(Box::new(Hub::new(make_watcher, POLL)));
        let (changes, on_change) = counter();
        let _watch = watch_on(hub, repo, None, on_change);
        let start = Instant::now();
        while !hub.is_watching(&src.join("deep")) {
            if lock(&hub.notifier).watcher.is_none() && start.elapsed() > Duration::from_secs(1) {
                // Every inotify instance the user may have is taken, by other programs.
                eprintln!("No notifier to test with");
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "the folders are watched");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Deleted, the folder and the one inside it are let go…
        std::fs::remove_dir_all(&src).unwrap();
        wait_until("the deleted folders are let go", || !hub.is_watching(&src) && !hub.is_watching(&src.join("deep")));
        // …and made again, they're watched again, and a file written in them is heard.
        std::fs::create_dir_all(src.join("deep")).unwrap();
        wait_until("the folders made again are watched", || {
            hub.is_watching(&src) && hub.is_watching(&src.join("deep"))
        });
        std::thread::sleep(SETTLE * 2);
        let before = changes.load(Ordering::Relaxed);
        std::fs::write(src.join("deep/main.rs"), "y").unwrap();
        wait_until("the file written is heard", || changes.load(Ordering::Relaxed) > before);
    }

    /// A notifier that records the paths it's asked to watch.
    struct Recording(Arc<Mutex<Vec<PathBuf>>>);

    impl Watcher for Recording {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            Err(notify::Error::generic("made by the test"))
        }

        fn watch(&mut self, path: &Path, _: RecursiveMode) -> notify::Result<()> {
            lock(&self.0).push(path.to_path_buf());
            Ok(())
        }

        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            Ok(())
        }

        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
    }

    /// A repo with `src/deep` and `docs` in it, each with a file, watched on a
    /// hub of its own whose notifier records the paths it's asked to watch.
    fn recorded_repo(dir: &Path) -> (RepoWatch, Watches, &'static Hub, Arc<Mutex<Vec<PathBuf>>>) {
        let repo = Repo::init(dir).unwrap();
        for name in ["src/deep", "docs"] {
            std::fs::create_dir_all(repo.root.join(name)).unwrap();
            std::fs::write(repo.root.join(name).join("file"), "x").unwrap();
        }
        let asked = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&asked);
        let make =
            move |_| -> notify::Result<Box<dyn Watcher + Send>> { Ok(Box::new(Recording(Arc::clone(&recorded)))) };
        let hub: &'static Hub = Box::leak(Box::new(Hub::new(make, POLL)));
        let mut watches = Watches::new(hub, channel().0);
        let mut target = RepoWatch { repo, common_dir: None, dirs: BTreeSet::new(), polled: None, looked: None };
        target.register(&mut watches).unwrap();
        assert!(["src", "src/deep", "docs"].iter().all(|name| hub.is_watching(&target.repo.root.join(name))));
        (target, watches, hub, asked)
    }

    #[test]
    fn a_folder_deleted_is_forgotten_and_made_again_watched_anew() {
        let dir = tempfile::tempdir().unwrap();
        let (mut target, mut watches, hub, asked) = recorded_repo(dir.path());
        let (src, deep) = (target.repo.root.join("src"), target.repo.root.join("src/deep"));

        // Deleted: the folder and the one inside it leave the watch and the notifier.
        std::fs::remove_dir_all(&src).unwrap();
        let removed = |path: &Path| Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(path.to_path_buf());
        assert!(target.accept(&mut watches, &removed(&deep)));
        assert!(target.accept(&mut watches, &removed(&src)));
        assert!(!target.dirs.contains(&src) && !target.dirs.contains(&deep));
        assert!(!hub.is_watching(&src) && !hub.is_watching(&deep));
        assert!(!lock(&hub.routes).by_path.contains_key(&src));

        // Made again, the system is asked to watch both again.
        std::fs::create_dir_all(&deep).unwrap();
        lock(&asked).clear();
        let made = Event::new(EventKind::Create(CreateKind::Folder)).add_path(src.clone());
        assert!(target.accept(&mut watches, &made));
        assert_eq!(*lock(&asked), [src.clone(), deep.clone()]);
        assert!(target.dirs.contains(&src) && hub.is_watching(&deep));
        assert_eq!(lock(&hub.routes).by_path[&src].len(), 1);
    }

    #[test]
    fn a_rescan_watches_the_folders_again_and_forgets_those_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (mut target, mut watches, hub, asked) = recorded_repo(dir.path());
        let root = target.repo.root.clone();

        // Events were missed: docs was deleted, and src deleted and made again,
        // which its old watch doesn't follow.
        std::fs::remove_dir_all(root.join("docs")).unwrap();
        std::fs::remove_dir_all(root.join("src")).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/file"), "x").unwrap();
        lock(&asked).clear();
        target.rescan(&mut watches);
        assert!(lock(&asked).contains(&root.join("src")), "src is target anew: {:?}", lock(&asked));
        for gone in ["docs", "src/deep"] {
            assert!(!target.dirs.contains(&root.join(gone)) && !hub.is_watching(&root.join(gone)), "{gone}");
        }
        // Watched anew, it isn't routed twice.
        assert_eq!(lock(&hub.routes).by_path[&root.join("src")].len(), 1);
    }

    #[test]
    fn a_repo_looks_the_same_until_something_in_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path()).unwrap();
        let root = repo.root.clone();
        std::fs::write(root.join("README.md"), "x").unwrap();
        let mut watched = RepoWatch { repo, common_dir: None, dirs: BTreeSet::new(), polled: None, looked: None };
        let first = watched.look();
        assert_eq!(watched.look(), first, "nothing changed");

        // A folder made with a file in it: the look changes once, and the new folder is looked into after.
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "x").unwrap();
        let second = watched.look();
        assert_ne!(second, first);
        assert_eq!(watched.look(), second);
        std::fs::write(root.join("src/main.rs"), "longer").unwrap();
        let third = watched.look();
        assert_ne!(third, second, "a file in the new folder is looked at");

        // Staging or committing rewrites the index.
        std::fs::write(watched.repo.git_dir.join("index"), "x").unwrap();
        assert_ne!(watched.look(), third);
    }
}
