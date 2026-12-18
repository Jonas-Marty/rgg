//! Optional in-memory copy of the files a search reads, kept current by a file watcher.
//!
//! Opening files is most of a search's cost (on Windows every open is also scanned by
//! Defender). With the contents in memory, a search is a plain scan over bytes. Used only
//! with selected file types, and only while the files fit under a size limit.

use crate::search::{self, CustomTypes, Feed, FeedItem, MemFile, repo_of};
use ignore::types::Types;
use ignore::{WalkBuilder, WalkState};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

/// Events that arrive within this time of each other are applied together.
const SETTLE: Duration = Duration::from_millis(50);
/// Longest a batch keeps collecting while events keep coming.
const MAX_WAIT: Duration = Duration::from_secs(1);
/// More changed paths than this in one batch (a branch switch, a build) reload everything.
const MAX_BATCH: usize = 2_000;

/// Everything that decides which files the cache holds. A different key needs a new cache.
#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub root: PathBuf,
    pub types: Vec<String>,
    pub custom: CustomTypes,
    pub hidden: bool,
    pub no_ignore: bool,
    pub max_filesize: u64,
    /// Total bytes the cache may hold.
    pub limit: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum State {
    Loading {
        files: usize,
        bytes: u64,
    },
    Ready {
        files: usize,
        bytes: u64,
    },
    /// The files are larger than the limit; searches read from disk.
    TooBig,
}

#[derive(Default)]
struct Data {
    files: HashMap<Arc<Path>, MemFile>,
    /// Every directory the walker enters. Changes anywhere else (ignored folders such as
    /// bin/ or obj/, hidden folders) are dropped without looking at them.
    dirs: HashSet<PathBuf>,
    bytes: u64,
    repos: HashMap<PathBuf, Arc<Path>>,
}

impl Data {
    fn insert(&mut self, path: &Path, bytes: Vec<u8>, fallback: &Arc<Path>) -> MemFile {
        let repo = repo_of(path.parent().unwrap_or(path), &mut self.repos, fallback);
        let path: Arc<Path> = Arc::from(path);
        let file = MemFile {
            path,
            bytes: Arc::from(bytes),
            repo,
        };
        self.put(file.clone());
        file
    }

    fn put(&mut self, file: MemFile) {
        self.remove_file(&file.path);
        self.bytes += file.bytes.len() as u64;
        self.files.insert(file.path.clone(), file);
    }

    fn remove_file(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.bytes -= old.bytes.len() as u64;
        }
    }

    /// Removes `path` and, if it was a directory, everything below it.
    fn remove_tree(&mut self, path: &Path) {
        self.remove_file(path);
        if self.dirs.remove(path) {
            self.dirs.retain(|d| !d.starts_with(path));
            let mut freed = 0;
            self.files.retain(|p, f| {
                let keep = !p.starts_with(path);
                if !keep {
                    freed += f.bytes.len() as u64;
                }
                keep
            });
            self.bytes -= freed;
        }
    }

    fn merge(&mut self, other: Data) {
        for (_, f) in other.files {
            self.put(f);
        }
        self.dirs.extend(other.dirs);
    }
}

/// Direct children of a directory that a search would enter or read.
#[derive(Default)]
struct Listing {
    files: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
}

/// The files of the first load in the order they were read, for searches that start
/// before loading has finished (see `Feed`).
#[derive(Default)]
struct Log {
    files: Vec<MemFile>,
    /// `Some(false)`: loading finished; `Some(true)`: it broke off (over the limit, or stopped).
    end: Option<bool>,
}

struct Inner {
    key: Key,
    types: Types,
    fallback: Arc<Path>,
    data: RwLock<Data>,
    /// What searches get; rebuilt after a change, on first use.
    snapshot: Mutex<Option<Arc<Vec<MemFile>>>>,
    ready: AtomicBool,
    too_big: AtomicBool,
    stop: AtomicBool,
    loaded_files: AtomicUsize,
    loaded_bytes: AtomicU64,
    log: Mutex<Log>,
    log_cv: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn read(&self) -> RwLockReadGuard<'_, Data> {
        self.data.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Data> {
        self.data.write().unwrap_or_else(|e| e.into_inner())
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn changed(&self) {
        *lock(&self.snapshot) = None;
    }

    /// The same walker a search uses, so the cache holds exactly the files a search would read.
    fn walker(&self, root: &Path, depth: Option<usize>) -> WalkBuilder {
        let k = &self.key;
        let mut wb = search::walk_builder(
            root,
            k.hidden,
            k.no_ignore,
            k.max_filesize,
            self.types.clone(),
            None,
        );
        wb.max_depth(depth);
        wb
    }

    /// Reads every file under `root`, in parallel. `None` when stopped, or when `used` bytes
    /// already held plus these would exceed the limit. With `publish`, every file is also
    /// handed to searches waiting on the log as soon as it is read.
    fn fill(&self, root: &Path, used: u64, publish: bool) -> Option<Data> {
        let out = Mutex::new(Data::default());
        let over = AtomicBool::new(false);
        self.walker(root, None).build_parallel().run(|| {
            Box::new(|entry| {
                if self.stopped() || over.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry else {
                    return WalkState::Continue;
                };
                match entry.file_type() {
                    Some(t) if t.is_dir() => {
                        lock(&out).dirs.insert(entry.into_path());
                    }
                    Some(t) if t.is_file() => {
                        let Ok(bytes) = std::fs::read(entry.path()) else {
                            return WalkState::Continue;
                        };
                        self.loaded_files.fetch_add(1, Ordering::Relaxed);
                        self.loaded_bytes
                            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                        let mut d = lock(&out);
                        let file = d.insert(entry.path(), bytes, &self.fallback);
                        if used + d.bytes > self.key.limit {
                            over.store(true, Ordering::Relaxed);
                            return WalkState::Quit;
                        }
                        drop(d);
                        if publish {
                            lock(&self.log).files.push(file);
                            self.log_cv.notify_all();
                        }
                    }
                    _ => {}
                }
                WalkState::Continue
            })
        });
        if self.stopped() || over.load(Ordering::Relaxed) {
            return None;
        }
        Some(out.into_inner().unwrap_or_else(|e| e.into_inner()))
    }

    fn give_up(&self) {
        if !self.stopped() {
            self.too_big.store(true, Ordering::Relaxed);
            *self.write() = Data::default();
            self.changed();
        }
    }

    /// Reads everything again. Returns false when it no longer fits (or was stopped).
    fn reload(&self, publish: bool) -> bool {
        match self.fill(&self.key.root, 0, publish) {
            Some(d) => {
                *self.write() = d;
                self.changed();
                true
            }
            None => {
                self.give_up();
                false
            }
        }
    }

    fn list(&self, dir: &Path) -> Listing {
        let mut l = Listing::default();
        for e in self.walker(dir, Some(1)).build().flatten() {
            match e.file_type() {
                _ if e.depth() == 0 => {}
                Some(t) if t.is_dir() => {
                    l.dirs.insert(e.into_path());
                }
                Some(t) if t.is_file() => {
                    l.files.insert(e.into_path());
                }
                _ => {}
            }
        }
        l
    }

    /// Loads everything, then keeps it current until the watcher goes away.
    fn run(&self, rx: Receiver<notify::Result<Event>>) {
        let complete = self.reload(true);
        self.ready.store(true, Ordering::Relaxed);
        lock(&self.log).end = Some(!complete);
        self.log_cv.notify_all();
        loop {
            let Ok(first) = rx.recv() else { return };
            let mut batch = vec![first];
            let start = Instant::now();
            while start.elapsed() < MAX_WAIT {
                match rx.recv_timeout(SETTLE) {
                    Ok(e) => batch.push(e),
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            if self.stopped() {
                return;
            }
            // Stays off until the settings change and a new cache is made.
            if !self.too_big.load(Ordering::Relaxed) {
                self.apply(batch);
            }
        }
    }

    fn apply(&self, batch: Vec<notify::Result<Event>>) {
        let mut rescan = false;
        let mut paths = Vec::new();
        for ev in batch {
            let Ok(ev) = ev else {
                rescan = true;
                continue;
            };
            rescan |= ev.need_rescan();
            if matches!(ev.kind, EventKind::Access(_)) {
                continue;
            }
            paths.extend(ev.paths);
        }
        {
            // Only folders a search enters matter: a build writing thousands of files into
            // obj/ must not count. A new folder's own files are read when the folder is.
            let data = self.read();
            paths.retain(|p| {
                !p.components().any(|c| c.as_os_str() == ".git")
                    && p.parent().is_some_and(|d| data.dirs.contains(d))
            });
        }
        // Changed ignore rules can include or exclude anything below them.
        rescan |= paths.iter().any(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            matches!(name, ".gitignore" | ".ignore" | ".rgignore")
        });
        if rescan || paths.len() > MAX_BATCH {
            self.reload(false);
            return;
        }
        // Parents before children, so a new folder is known before its files are looked at.
        paths.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });
        paths.dedup();
        let mut listings: HashMap<PathBuf, Listing> = HashMap::new();
        for p in paths {
            let Some(parent) = p.parent() else { continue };
            if !self.read().dirs.contains(parent) {
                continue;
            }
            let listing = listings
                .entry(parent.to_path_buf())
                .or_insert_with(|| self.list(parent));
            if listing.files.contains(&p) {
                match std::fs::read(&p) {
                    Ok(bytes) => {
                        self.write().insert(&p, bytes, &self.fallback);
                    }
                    Err(_) => self.write().remove_tree(&p),
                }
            } else if listing.dirs.contains(&p) {
                // A new or renamed folder: everything in it is new.
                if !self.read().dirs.contains(&p) {
                    let used = self.read().bytes;
                    match self.fill(&p, used, false) {
                        Some(d) => self.write().merge(d),
                        None => return self.give_up(),
                    }
                }
            } else {
                self.write().remove_tree(&p);
            }
        }
        if self.read().bytes > self.key.limit {
            return self.give_up();
        }
        self.changed();
    }
}

impl Feed for Inner {
    fn next(&self, i: usize, stopped: &dyn Fn() -> bool) -> FeedItem {
        let mut log = lock(&self.log);
        loop {
            if let Some(f) = log.files.get(i) {
                return FeedItem::File(f.clone());
            }
            match log.end {
                Some(false) => return FeedItem::End,
                Some(true) => return FeedItem::Aborted,
                // A stopped search is cancelled: it reports nothing either way.
                None if stopped() || self.stopped() => return FeedItem::End,
                None => {
                    log = self
                        .log_cv
                        .wait_timeout(log, SETTLE)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            }
        }
    }
}

/// The cache of one search setup. Dropping it stops the watcher and its thread.
pub struct Cache {
    inner: Arc<Inner>,
    _watcher: RecommendedWatcher,
}

impl Cache {
    /// Starts watching `key.root` and loading the files in the background.
    pub fn start(key: Key) -> Result<Cache, String> {
        let types = search::build_types(&key.types, &key.custom)?;
        let (tx, rx) = channel();
        let mut watcher = notify::recommended_watcher(move |ev| {
            let _ = tx.send(ev);
        })
        .map_err(|e| e.to_string())?;
        // Watch before loading, so nothing that changes during the load is missed.
        watcher
            .watch(&key.root, RecursiveMode::Recursive)
            .map_err(|e| e.to_string())?;
        let inner = Arc::new(Inner {
            fallback: Arc::from(key.root.as_path()),
            key,
            types,
            data: RwLock::new(Data::default()),
            snapshot: Mutex::new(None),
            ready: AtomicBool::new(false),
            too_big: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            loaded_files: AtomicUsize::new(0),
            loaded_bytes: AtomicU64::new(0),
            log: Mutex::new(Log::default()),
            log_cv: Condvar::new(),
        });
        let worker = inner.clone();
        std::thread::spawn(move || worker.run(rx));
        Ok(Cache {
            inner,
            _watcher: watcher,
        })
    }

    pub fn key(&self) -> &Key {
        &self.inner.key
    }

    pub fn state(&self) -> State {
        let i = &self.inner;
        if i.too_big.load(Ordering::Relaxed) {
            State::TooBig
        } else if i.ready.load(Ordering::Relaxed) {
            let d = i.read();
            State::Ready {
                files: d.files.len(),
                bytes: d.bytes,
            }
        } else {
            State::Loading {
                files: i.loaded_files.load(Ordering::Relaxed),
                bytes: i.loaded_bytes.load(Ordering::Relaxed),
            }
        }
    }

    /// Loaded and under the limit: searches can run from memory.
    pub fn ready(&self) -> bool {
        self.inner.ready.load(Ordering::Relaxed) && !self.inner.too_big.load(Ordering::Relaxed)
    }

    /// While loading: the files as they are read, for a search that can't wait (see `Feed`).
    pub fn feed(&self) -> Option<Arc<dyn Feed>> {
        let i = &self.inner;
        let loading = !i.ready.load(Ordering::Relaxed) && !i.too_big.load(Ordering::Relaxed);
        loading.then(|| i.clone() as Arc<dyn Feed>)
    }

    /// All cached files, once loading has finished and they fit under the limit.
    pub fn snapshot(&self) -> Option<Arc<Vec<MemFile>>> {
        if !self.ready() {
            return None;
        }
        let i = &self.inner;
        let mut snap = lock(&i.snapshot);
        if let Some(s) = &*snap {
            return Some(s.clone());
        }
        let s = Arc::new(i.read().files.values().cloned().collect::<Vec<_>>());
        *snap = Some(s.clone());
        Some(s)
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(root: &Path, limit: u64) -> Key {
        Key {
            root: root.to_path_buf(),
            types: vec!["cs".into()],
            custom: CustomTypes::new(),
            hidden: false,
            no_ignore: false,
            max_filesize: 10 << 20,
            limit,
        }
    }

    /// Waits until `f` holds (the watcher works in the background).
    fn eventually(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for: {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn names(c: &Cache) -> Vec<String> {
        let root = &c.key().root;
        let mut v: Vec<String> = c
            .snapshot()
            .map(|s| {
                s.iter()
                    .map(|f| {
                        f.path
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    fn content(c: &Cache, name: &str) -> Option<String> {
        let path = c.key().root.join(name);
        c.snapshot()?
            .iter()
            .find(|f| *f.path == *path)
            .map(|f| String::from_utf8_lossy(&f.bytes).into_owned())
    }

    #[test]
    fn holds_the_files_a_search_reads_and_follows_changes() {
        let dir = search::temp_dir("cache");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("obj")).unwrap();
        std::fs::write(dir.join(".gitignore"), "obj/\n").unwrap();
        std::fs::write(dir.join("src/a.cs"), "class A {}").unwrap();
        std::fs::write(dir.join("src/b.py"), "b = 1").unwrap();
        std::fs::write(dir.join("obj/gen.cs"), "class Gen {}").unwrap();

        let c = Cache::start(key(&dir, 1 << 20)).unwrap();
        eventually("loaded", || matches!(c.state(), State::Ready { .. }));
        assert_eq!(names(&c), ["src/a.cs"], "type filter and .gitignore apply");
        let never = || false;
        assert!(
            matches!(c.inner.next(0, &never), FeedItem::File(f) if f.path.ends_with("a.cs")),
            "load order log"
        );
        assert!(matches!(c.inner.next(1, &never), FeedItem::End));
        assert!(c.feed().is_none(), "loaded: searches use the snapshot");
        assert_eq!(c.snapshot().unwrap()[0].repo.as_ref(), dir.as_path());

        std::fs::write(dir.join("src/a.cs"), "class A2 {}").unwrap();
        eventually("edit seen", || {
            content(&c, "src/a.cs").as_deref() == Some("class A2 {}")
        });

        std::fs::write(dir.join("src/new.cs"), "class N {}").unwrap();
        std::fs::write(dir.join("obj/gen2.cs"), "class Gen2 {}").unwrap();
        eventually("new file seen", || {
            names(&c).contains(&"src/new.cs".to_string())
        });

        std::fs::create_dir_all(dir.join("lib/deep")).unwrap();
        std::fs::write(dir.join("lib/deep/d.cs"), "class D {}").unwrap();
        eventually("new folder seen", || {
            names(&c).contains(&"lib/deep/d.cs".to_string())
        });

        std::fs::remove_file(dir.join("src/new.cs")).unwrap();
        std::fs::rename(dir.join("lib"), dir.join("lib2")).unwrap();
        eventually("delete and rename seen", || {
            names(&c) == ["lib2/deep/d.cs", "src/a.cs"]
        });
        assert!(
            !names(&c).iter().any(|n| n.starts_with("obj")),
            "ignored folder stays out"
        );
        drop(c);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn too_big_turns_itself_off() {
        let dir = search::temp_dir("cache-big");
        std::fs::write(dir.join("a.cs"), "x".repeat(2000)).unwrap();
        let c = Cache::start(key(&dir, 1000)).unwrap();
        eventually("gave up", || c.state() == State::TooBig);
        assert!(c.snapshot().is_none());
        eventually("log closed", || {
            matches!(c.inner.next(5, &|| false), FeedItem::Aborted)
        });
        drop(c);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
