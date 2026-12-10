//! Watches a repository and reports when its changes may need refreshing,
//! and watches a directory's files.
//!
//! Only directories git cares about are watched (one inotify watch each), so
//! large ignored trees such as `node_modules` or `target` cost nothing.
//!
//! Every watch shares one notifier (on Linux, one inotify instance: a
//! per-user resource, 128 by default, that every other program on the desktop
//! draws on too), whatever the number of repositories open. When none can be
//! had, a watch looks again every few seconds instead.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind};
use notify::{Event, EventKind, RecursiveMode, Watcher};

use crate::git::Repo;

/// Wait for this much quiet before reporting a change…
const SETTLE: Duration = Duration::from_millis(250);
/// …but never delay a report longer than this while changes keep coming.
const MAX_DELAY: Duration = Duration::from_secs(1);
/// How often a watch reports a possible change when it has no notifier.
const POLL: Duration = Duration::from_secs(3);

/// Stops watching when dropped.
pub struct WatchHandle {
    stop: Arc<AtomicBool>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts watching `repo`; `on_change` is called from a background thread.
pub fn watch(repo: Repo, common_dir: Option<PathBuf>, on_change: impl Fn() + Send + 'static) -> WatchHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let handle = WatchHandle { stop: Arc::clone(&stop) };
    std::thread::Builder::new()
        .name("repo-watcher".into())
        .spawn(move || run(&repo, common_dir.as_deref(), &stop, &on_change))
        .ok();
    handle
}

/// Starts watching the files directly inside `dir`, creating it if needed;
/// `on_change` is called from a background thread.
pub fn watch_dir(dir: PathBuf, on_change: impl Fn() + Send + 'static) -> WatchHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let handle = WatchHandle { stop: Arc::clone(&stop) };
    std::thread::Builder::new()
        .name("dir-watcher".into())
        .spawn(move || {
            if let Err(err) = std::fs::create_dir_all(&dir) {
                tracing::warn!("Not watching {}: {err}", dir.display());
                return;
            }
            let (mut watches, rx) = Watches::new();
            match watches.add(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => debounce(&rx, &stop, &on_change, |event| is_write(event.kind)),
                Err(err) => {
                    tracing::warn!("Looking at {} every {}s, not watching it: {err}", dir.display(), POLL.as_secs());
                    poll(&stop, &on_change);
                }
            }
        })
        .ok();
    handle
}

fn run(repo: &Repo, common_dir: Option<&Path>, stop: &AtomicBool, on_change: &dyn Fn()) {
    let (mut watches, rx) = Watches::new();
    let mut watched_dirs = BTreeSet::new();

    // HEAD and index changes (commits, staging, checkouts) live in the git dir.
    if let Err(err) = watches.add(&repo.git_dir, RecursiveMode::NonRecursive) {
        tracing::warn!("Looking at {} every {}s, not watching it: {err}", repo.root.display(), POLL.as_secs());
        drop(watches);
        poll(stop, on_change);
        return;
    }
    // The reflog is appended on every commit, even when the index is untouched.
    let _ = watches.add(&repo.git_dir.join("logs"), RecursiveMode::NonRecursive);
    if let Some(common_dir) = common_dir {
        let _ = watches.add(common_dir, RecursiveMode::NonRecursive);
        let _ = watches.add(&common_dir.join("refs"), RecursiveMode::Recursive);
    }
    for dir in repo.watched_dirs().unwrap_or_default() {
        if watches.add(&dir, RecursiveMode::NonRecursive).is_ok() {
            watched_dirs.insert(dir);
        }
    }

    debounce(&rx, stop, on_change, |event| {
        if is_write(event.kind)
            && common_dir.is_some_and(|dir| {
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
        if !is_relevant(repo, event) {
            return false;
        }
        if matches!(event.kind, EventKind::Create(CreateKind::Folder | CreateKind::Any)) {
            for path in &event.paths {
                watch_new_dir(repo, &mut watches, &mut watched_dirs, path);
            }
        }
        true
    });
}

/// Calls `on_change` once events accepted by `accept` settle, until `stop` is set.
fn debounce(
    rx: &Receiver<notify::Result<Event>>,
    stop: &AtomicBool,
    on_change: &dyn Fn(),
    mut accept: impl FnMut(&Event) -> bool,
) {
    let mut first_pending: Option<Instant> = None;
    let mut last_event = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(event)) => {
                if !accept(&event) {
                    continue;
                }
                last_event = Instant::now();
                first_pending.get_or_insert(last_event);
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if let Some(first) = first_pending
            && (last_event.elapsed() >= SETTLE || first.elapsed() >= MAX_DELAY)
        {
            first_pending = None;
            on_change();
        }
    }
}

/// Without a notifier: calls `on_change` every [`POLL`], until `stop` is set.
fn poll(stop: &AtomicBool, on_change: &dyn Fn()) {
    let mut last = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        if last.elapsed() >= POLL {
            last = Instant::now();
            on_change();
        }
    }
}

fn watch_new_dir(repo: &Repo, watches: &mut Watches, dirs: &mut BTreeSet<PathBuf>, path: &Path) {
    if !path.is_dir() || dirs.contains(path) || repo.is_ignored(path) {
        return;
    }
    if watches.add(path, RecursiveMode::NonRecursive).is_ok() {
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

/// The process's one notifier and what it watches for whom. Two locks, never
/// taken the other way round: the notifier's thread hands events over while
/// holding [`ROUTES`], and adding a path to the notifier may wait on that thread.
static NOTIFIER: LazyLock<Mutex<Notifier>> = LazyLock::new(Mutex::default);
static ROUTES: LazyLock<Mutex<Routes>> = LazyLock::new(Mutex::default);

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

fn make_watcher() -> notify::Result<Box<dyn Watcher + Send>> {
    // Headless checks exercise registrations even if the kernel has no free instances.
    #[cfg(debug_assertions)]
    if std::env::var_os("AR_TEST_NULL_WATCHER").is_some() {
        return Ok(Box::new(notify::NullWatcher));
    }
    let watcher = notify::recommended_watcher(|event| lock(&ROUTES).route(event))?;
    Ok(Box::new(watcher))
}

#[derive(Default)]
struct Routes {
    next: u64,
    /// Each watched path (as asked for, and as the system names it), with the
    /// watches that asked for it and how.
    by_path: HashMap<PathBuf, Vec<(u64, RecursiveMode)>>,
    senders: HashMap<u64, Sender<notify::Result<Event>>>,
}

impl Routes {
    /// Hands `event` to the watches whose paths it's in.
    fn route(&self, event: notify::Result<Event>) {
        let Ok(event) = event else {
            for sender in self.senders.values() {
                let _ = sender.send(Err(notify::Error::generic("the notifier failed")));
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
        // events with no path (a rescan), every watch hears it rather than none.
        if to.is_empty() && (event.paths.is_empty() || cfg!(not(target_os = "linux"))) {
            to.extend(self.senders.keys());
        }
        for id in to {
            if let Some(sender) = self.senders.get(&id) {
                let _ = sender.send(Ok(event.clone()));
            }
        }
    }
}

/// One watch's paths on the shared notifier; they're let go when it drops.
struct Watches {
    id: u64,
    paths: Vec<PathBuf>,
}

impl Watches {
    fn new() -> (Self, Receiver<notify::Result<Event>>) {
        let (tx, rx) = channel();
        let mut routes = lock(&ROUTES);
        routes.next += 1;
        let id = routes.next;
        routes.senders.insert(id, tx);
        (Self { id, paths: Vec::new() }, rx)
    }

    /// Watches `path` too; fails when the notifier can't watch it, or there's none.
    fn add(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        let names = names_of(path);
        let mut notifier = lock(&NOTIFIER);
        {
            let mut routes = lock(&ROUTES);
            for name in &names {
                routes.by_path.entry(name.clone()).or_default().push((self.id, mode));
            }
        }
        self.paths.push(path.to_path_buf());
        if notifier.watcher.is_none() {
            notifier.watcher = Some(make_watcher()?);
            #[cfg(test)]
            {
                notifier.made += 1;
            }
        }
        // A path watched already stays as it is, unless this watch needs what's under it too.
        let needed = match notifier.watching.get(path) {
            None => true,
            Some(watched) => *watched == RecursiveMode::NonRecursive && mode == RecursiveMode::Recursive,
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
}

impl Drop for Watches {
    fn drop(&mut self) {
        // Serialize route removal and native unwatching with additions.
        let mut notifier = lock(&NOTIFIER);
        let mut unwatched = Vec::new();
        {
            let mut routes = lock(&ROUTES);
            routes.senders.remove(&self.id);
            for path in &self.paths {
                for name in names_of(path) {
                    if let Some(watching) = routes.by_path.get_mut(&name) {
                        watching.retain(|(id, _)| *id != self.id);
                        if watching.is_empty() {
                            routes.by_path.remove(&name);
                        }
                    }
                }
                if !routes.by_path.contains_key(path) {
                    unwatched.push(path.clone());
                }
            }
        }
        for path in unwatched {
            if notifier.watching.remove(&path).is_some()
                && let Some(watcher) = notifier.watcher.as_mut()
            {
                let _ = watcher.unwatch(&path);
                tracing::debug!(path = %path.display(), "Released watch path");
            }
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

    /// The next event `rx` gets within a few seconds, if any.
    fn next(rx: &Receiver<notify::Result<Event>>) -> Option<Event> {
        rx.recv_timeout(Duration::from_secs(5)).ok().and_then(Result::ok)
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
        let paths = |rx: &Receiver<notify::Result<Event>>| {
            rx.try_iter().filter_map(Result::ok).flat_map(|event| event.paths).collect::<Vec<_>>()
        };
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

        let (mut one, heard_one) = Watches::new();
        if let Err(err) = one.add(&first, RecursiveMode::Recursive) {
            // Every inotify instance the user may have is taken, by other programs.
            eprintln!("No notifier to test with: {err}");
            return;
        }
        let (mut two, heard_two) = Watches::new();
        two.add(&second, RecursiveMode::NonRecursive).unwrap();
        assert_eq!(lock(&NOTIFIER).made, 1, "one notifier for every watch");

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
        assert!(
            heard_one
                .try_iter()
                .filter_map(Result::ok)
                .all(|event| { event.paths.iter().all(|path| !path.starts_with(&second)) })
        );

        // Let go, a watch's paths leave the notifier, unless another watch still wants them.
        let (mut three, _heard_three) = Watches::new();
        three.add(&second, RecursiveMode::NonRecursive).unwrap();
        drop(two);
        assert!(lock(&NOTIFIER).watching.contains_key(&second));
        drop(three);
        assert!(!lock(&NOTIFIER).watching.contains_key(&second));
        drop(one);
        assert!(!lock(&NOTIFIER).watching.contains_key(&first));
        assert!(!lock(&ROUTES).by_path.keys().any(|path| path.starts_with(dir.path())));
    }
}
