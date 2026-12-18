//! Search backend built on ripgrep's crates (`ignore` + `grep-searcher` + `grep-regex`).

use crate::config::{Case, Mode, Scope};
use crate::expr::Filter;
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, sinks::Lossy};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::types::{Types, TypesBuilder};
use ignore::{WalkBuilder, WalkState};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// Maximum bytes of line text kept for list display.
const MAX_TEXT: usize = 240;
/// Maximum occurrences kept per file; files with more are marked `truncated`.
pub const MAX_PER_FILE: usize = 5_000;

/// Display text of a matching line, shared by all occurrences on that line.
#[derive(Debug)]
pub struct LineText {
    /// Line text with leading whitespace trimmed, cut to `MAX_TEXT` bytes.
    pub text: String,
    /// Byte ranges of the occurrences that are visible within `text`.
    pub ranges: Vec<(usize, usize)>,
}

/// One occurrence of the pattern.
#[derive(Debug, Clone)]
pub struct Occurrence {
    /// 1-based line number.
    pub line: u64,
    /// 1-based column in UTF-16 code units (what VS Code expects).
    pub col: usize,
    /// Byte range within the full line.
    pub start: usize,
    pub end: usize,
    pub text: Arc<LineText>,
    /// Index into `text.ranges` if this occurrence is visible in the display text.
    pub nth: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct FileResult {
    /// Path relative to the search root.
    pub rel: PathBuf,
    /// Repository the file belongs to: nearest ancestor containing `.git`,
    /// or the search root when there is none (same rule as folder settings).
    pub repo: Arc<Path>,
    pub matches: Vec<Occurrence>,
    /// More than `MAX_PER_FILE` occurrences exist; only the first ones are kept.
    pub truncated: bool,
}

pub enum Msg {
    File {
        generation: u64,
        file: FileResult,
    },
    Done {
        generation: u64,
        elapsed: Duration,
        limit_reached: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Params {
    pub root: PathBuf,
    pub hidden: bool,
    pub no_ignore: bool,
    pub max_filesize: u64,
    pub max_files: usize,
    /// Skip-list overrides (only when no file type is selected).
    pub skip: Option<Override>,
}

pub fn build_matcher(query: &str, mode: Mode, case: Case) -> Result<RegexMatcher, String> {
    let mut b = RegexMatcherBuilder::new();
    b.fixed_strings(mode == Mode::Literal);
    match case {
        Case::Smart => b.case_smart(true),
        Case::Insensitive => b.case_insensitive(true),
        Case::Sensitive => b.case_insensitive(false),
    };
    b.build(query).map_err(|e| one_line(&e.to_string()))
}

/// Types ripgrep doesn't ship but rgg's users need.
const EXTRA_TYPES: &[(&str, &[&str])] =
    &[("xaml", &["*.xaml", "*.axaml"]), ("props", &["*.props"])];

/// User-defined types from the config: name → globs. They add to or replace built-in types.
pub type CustomTypes = BTreeMap<String, Vec<String>>;

/// ripgrep's built-in types, rgg's extras, then the user's own (which win).
fn types_builder(custom: &CustomTypes) -> Result<TypesBuilder, String> {
    let mut b = TypesBuilder::new();
    b.add_defaults();
    let extras = EXTRA_TYPES.iter().map(|(n, g)| {
        (
            n.to_string(),
            g.iter().map(|g| g.to_string()).collect::<Vec<_>>(),
        )
    });
    for (name, globs) in extras.chain(custom.iter().map(|(n, g)| (n.clone(), g.clone()))) {
        b.clear(&name);
        for g in &globs {
            b.add(&name, g)
                .map_err(|e| format!("custom type {name}: {}", one_line(&e.to_string())))?;
        }
    }
    Ok(b)
}

pub fn build_types(selected: &[String], custom: &CustomTypes) -> Result<Types, String> {
    let mut b = types_builder(custom)?;
    for t in selected {
        b.select(t);
    }
    b.build().map_err(|e| one_line(&e.to_string()))
}

/// All known types as (name, globs joined).
pub fn type_definitions(custom: &CustomTypes) -> Vec<(String, String)> {
    let Ok(b) = types_builder(custom) else {
        return Vec::new();
    };
    b.definitions()
        .into_iter()
        .map(|d| (d.name().to_string(), d.globs().join(", ")))
        .collect()
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Ignore rules for the skip list: `!*.png` etc., matched case-insensitively.
/// Applied only while walking, before any file is opened.
pub fn build_skip(root: &Path, extensions: &[String]) -> Result<Option<Override>, String> {
    if extensions.is_empty() {
        return Ok(None);
    }
    let mut b = OverrideBuilder::new(root);
    b.case_insensitive(true)
        .map_err(|e| one_line(&e.to_string()))?;
    for ext in extensions {
        let ext = ext.trim().trim_start_matches("*.").trim_start_matches('.');
        if !ext.is_empty() {
            b.add(&format!("!*.{ext}"))
                .map_err(|e| format!("skip extension {ext}: {}", one_line(&e.to_string())))?;
        }
    }
    b.build().map(Some).map_err(|e| one_line(&e.to_string()))
}

/// A file held in memory by the cache (see `cache.rs`).
#[derive(Clone)]
pub struct MemFile {
    pub path: Arc<Path>,
    pub bytes: Arc<[u8]>,
    pub repo: Arc<Path>,
}

/// The walker every search and the cache use, so both see exactly the same files.
pub fn walk_builder(
    root: &Path,
    hidden: bool,
    no_ignore: bool,
    max_filesize: u64,
    types: Types,
    skip: Option<&Override>,
) -> WalkBuilder {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(!hidden)
        .max_filesize(Some(max_filesize))
        .types(types);
    if let Some(skip) = skip {
        wb.overrides(skip.clone());
    }
    if no_ignore {
        wb.ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false);
    }
    wb
}

/// Searches a file from disk, or its bytes when it is held in memory.
fn search_source<M: Matcher, S: Sink>(
    searcher: &mut Searcher,
    matcher: M,
    path: &Path,
    bytes: Option<&[u8]>,
    sink: S,
) {
    let _ = match bytes {
        Some(b) => searcher.search_slice(matcher, b, sink),
        None => searcher.search_path(matcher, path, sink),
    };
}

/// What every worker thread of one search shares.
#[derive(Clone)]
struct Shared {
    matcher: RegexMatcher,
    filter: Option<Arc<Filter>>,
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
    found: Arc<AtomicUsize>,
    limit: Arc<AtomicBool>,
    root: PathBuf,
    max_files: usize,
    generation: u64,
}

impl Shared {
    fn new(
        params: &Params,
        matcher: RegexMatcher,
        filter: Option<Arc<Filter>>,
        generation: u64,
        tx: Sender<Msg>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            matcher,
            filter,
            tx,
            cancel,
            found: Arc::new(AtomicUsize::new(0)),
            limit: Arc::new(AtomicBool::new(false)),
            root: params.root.clone(),
            max_files: params.max_files,
            generation,
        }
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.limit.load(Ordering::Relaxed)
    }

    fn finish(&self, start: Instant) {
        if !self.cancel.load(Ordering::Relaxed) {
            let _ = self.tx.send(Msg::Done {
                generation: self.generation,
                elapsed: start.elapsed(),
                limit_reached: self.limit.load(Ordering::Relaxed),
            });
        }
    }
}

/// Per-thread search state: one searcher and one repository cache per thread, no locks.
struct Worker {
    s: Shared,
    searcher: Searcher,
    fallback: Arc<Path>,
    repos: HashMap<PathBuf, Arc<Path>>,
}

impl Worker {
    fn new(s: &Shared) -> Self {
        Self {
            fallback: Arc::from(s.root.as_path()),
            s: s.clone(),
            searcher: SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .line_number(true)
                .build(),
            repos: HashMap::new(),
        }
    }

    /// Searches one file and sends its result. Returns false when the search must stop.
    /// `mem` holds the file's bytes and repository when it comes from the memory cache.
    fn file(&mut self, path: &Path, mem: Option<(&[u8], &Arc<Path>)>) -> bool {
        let s = &self.s;
        let bytes = mem.map(|(b, _)| b);
        let cancel = &s.cancel;
        let matcher = &s.matcher;
        let mut matches = Vec::new();
        let mut truncated = false;
        match s.filter.as_deref() {
            None => {
                search_source(
                    &mut self.searcher,
                    matcher,
                    path,
                    bytes,
                    Lossy(|lnum, line| {
                        matches.extend(occurrences(matcher, lnum, line));
                        if matches.len() > MAX_PER_FILE {
                            matches.truncate(MAX_PER_FILE);
                            truncated = true;
                            return Ok(false);
                        }
                        Ok(!cancel.load(Ordering::Relaxed))
                    }),
                );
            }
            // AND / NOT on the same line: lines with a positive term, then the expression.
            Some(f) if f.scope == Scope::Line => {
                search_source(
                    &mut self.searcher,
                    matcher,
                    path,
                    bytes,
                    Lossy(|lnum, line| {
                        if f.satisfied(f.mask(line.as_bytes())) != 0 {
                            matches.extend(occurrences(matcher, lnum, line));
                        }
                        if matches.len() > MAX_PER_FILE {
                            matches.truncate(MAX_PER_FILE);
                            truncated = true;
                            return Ok(false);
                        }
                        Ok(!cancel.load(Ordering::Relaxed))
                    }),
                );
            }
            // AND / NOT across the file: read it all, then keep the lines of the
            // groups the file as a whole satisfies.
            Some(f) => {
                let mut seen = 0u64;
                let mut lines: Vec<(u64, Vec<Occurrence>)> = Vec::new();
                let mut kept = 0;
                search_source(
                    &mut self.searcher,
                    &f.scan,
                    path,
                    bytes,
                    Lossy(|lnum, line| {
                        let mask = f.mask(line.as_bytes());
                        seen |= mask;
                        if f.hopeless(seen) {
                            return Ok(false);
                        }
                        if mask & f.positive != 0 {
                            if kept < MAX_PER_FILE {
                                let occ = occurrences(matcher, lnum, line);
                                kept += occ.len();
                                lines.push((mask, occ));
                            } else {
                                truncated = true;
                            }
                        }
                        Ok(!cancel.load(Ordering::Relaxed))
                    }),
                );
                let keep = f.satisfied(seen);
                if keep != 0 {
                    matches = lines
                        .into_iter()
                        .filter(|(m, _)| m & keep != 0)
                        .flat_map(|(_, o)| o)
                        .collect();
                    matches.truncate(MAX_PER_FILE);
                } else {
                    truncated = false;
                }
            }
        }
        if matches.is_empty() || cancel.load(Ordering::Relaxed) {
            return !cancel.load(Ordering::Relaxed);
        }
        if s.found.fetch_add(1, Ordering::Relaxed) >= s.max_files {
            s.limit.store(true, Ordering::Relaxed);
            return false;
        }
        let rel = path.strip_prefix(&s.root).unwrap_or(path).to_path_buf();
        let repo = match mem {
            Some((_, repo)) => repo.clone(),
            None => repo_of(
                path.parent().unwrap_or(&s.root),
                &mut self.repos,
                &self.fallback,
            ),
        };
        let file = FileResult {
            rel,
            repo,
            matches,
            truncated,
        };
        self.s
            .tx
            .send(Msg::File {
                generation: self.s.generation,
                file,
            })
            .is_ok()
    }
}

/// Runs a search on a background thread. Results stream through `tx`; setting `cancel` stops it.
pub fn spawn(
    params: Params,
    matcher: RegexMatcher,
    filter: Option<Arc<Filter>>,
    types: Types,
    generation: u64,
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let start = Instant::now();
        let wb = walk_builder(
            &params.root,
            params.hidden,
            params.no_ignore,
            params.max_filesize,
            types,
            params.skip.as_ref(),
        );
        let shared = Shared::new(&params, matcher, filter, generation, tx, cancel);
        wb.build_parallel().run(|| {
            let mut worker = Worker::new(&shared);
            Box::new(move |entry| {
                if worker.s.stopped() {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry else {
                    return WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    return WalkState::Continue;
                }
                if worker.file(entry.path(), None) {
                    WalkState::Continue
                } else {
                    WalkState::Quit
                }
            })
        });
        shared.finish(start);
    });
}

/// Like `spawn`, but searches only `files` (paths relative to the root) instead of walking.
/// Used to narrow a search to the files an earlier, broader search matched.
pub fn spawn_list(
    params: Params,
    matcher: RegexMatcher,
    files: Arc<Vec<PathBuf>>,
    generation: u64,
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
) {
    let shared = Shared::new(&params, matcher, None, generation, tx, cancel);
    spawn_each(shared, files.len(), move |worker, i| {
        let Some(rel) = files.get(i) else {
            return Step::End;
        };
        let path = worker.s.root.join(rel);
        Step::from(worker.file(&path, None))
    });
}

/// Like `spawn`, but searches files held in memory: no walking, no file opens.
pub fn spawn_memory(
    params: Params,
    matcher: RegexMatcher,
    filter: Option<Arc<Filter>>,
    files: Arc<Vec<MemFile>>,
    generation: u64,
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
) {
    let shared = Shared::new(&params, matcher, filter, generation, tx, cancel);
    spawn_each(shared, files.len(), move |worker, i| {
        let Some(f) = files.get(i) else {
            return Step::End;
        };
        Step::from(worker.file(&f.path, Some((&f.bytes, &f.repo))))
    });
}

/// Files that arrive one by one, e.g. while the memory cache is still loading.
pub trait Feed: Send + Sync {
    /// File number `i`, waiting until it is there. Waiting ends early when `stopped()`.
    fn next(&self, i: usize, stopped: &dyn Fn() -> bool) -> FeedItem;
}

pub enum FeedItem {
    File(MemFile),
    /// No file `i`: all files have arrived (or the search was stopped).
    End,
    /// The feed broke off before all files arrived; the search is incomplete.
    Aborted,
}

/// Like `spawn_memory`, but searches the files of `feed` as they arrive. When the feed
/// aborts, the search ends without `Msg::Done`, so the caller knows to search again.
pub fn spawn_feed(
    params: Params,
    matcher: RegexMatcher,
    filter: Option<Arc<Filter>>,
    feed: Arc<dyn Feed>,
    generation: u64,
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
) {
    let shared = Shared::new(&params, matcher, filter, generation, tx, cancel);
    spawn_each(shared, usize::MAX, move |worker, i| {
        let stopped = || worker.s.stopped();
        match feed.next(i, &stopped) {
            FeedItem::File(f) => Step::from(worker.file(&f.path, Some((&f.bytes, &f.repo)))),
            FeedItem::End => Step::End,
            FeedItem::Aborted => Step::Abort,
        }
    });
}

/// What a worker does after one item of `spawn_each`.
enum Step {
    Next,
    /// Nothing more for this worker (no items left, or the search must stop).
    End,
    /// Stop all workers, and don't report the search as done.
    Abort,
}

impl From<bool> for Step {
    fn from(go_on: bool) -> Self {
        if go_on { Step::Next } else { Step::End }
    }
}

/// Runs `search(worker, i)` for i = 0, 1, … on up to `n` cores, on a background thread,
/// until every worker got `Step::End` (or one got `Step::Abort`).
fn spawn_each<F>(shared: Shared, n: usize, search: F)
where
    F: Fn(&mut Worker, usize) -> Step + Send + Sync + 'static,
{
    std::thread::spawn(move || {
        let start = Instant::now();
        let threads = std::thread::available_parallelism()
            .map_or(4, |t| t.get())
            .min(n)
            .max(1);
        let next = AtomicUsize::new(0);
        let aborted = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut worker = Worker::new(&shared);
                    while !worker.s.stopped() && !aborted.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        match search(&mut worker, i) {
                            Step::Next => {}
                            Step::End => break,
                            Step::Abort => {
                                aborted.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                });
            }
        });
        if !aborted.load(Ordering::Relaxed) {
            shared.finish(start);
        }
    });
}

/// Nearest ancestor of `dir` (inclusive) containing `.git`, else `fallback`.
/// Every directory visited is cached, so each is checked at most once per worker.
pub fn repo_of(
    dir: &Path,
    cache: &mut HashMap<PathBuf, Arc<Path>>,
    fallback: &Arc<Path>,
) -> Arc<Path> {
    let mut visited = Vec::new();
    let mut found = None;
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if let Some(r) = cache.get(d) {
            found = Some(r.clone());
            break;
        }
        visited.push(d.to_path_buf());
        if d.join(".git").exists() {
            found = Some(Arc::from(d));
            break;
        }
        cur = d.parent();
    }
    let repo = found.unwrap_or_else(|| fallback.clone());
    for d in visited {
        cache.insert(d, repo.clone());
    }
    repo
}

/// All non-empty occurrences on one line.
pub fn occurrences(matcher: &RegexMatcher, lnum: u64, line: &str) -> Vec<Occurrence> {
    let line = line.trim_end_matches(['\n', '\r']);
    let mut full = Vec::new();
    let _ = matcher.find_iter(line.as_bytes(), |m| {
        if m.start() < m.end() {
            full.push((m.start(), m.end()));
        }
        true
    });
    if full.is_empty() {
        return Vec::new();
    }
    let trimmed = line.trim_start();
    let shift = line.len() - trimmed.len();
    let cut = floor_char(trimmed, MAX_TEXT);
    let text = trimmed[..cut].to_string();
    let mut ranges = Vec::new();
    let mut nths = Vec::with_capacity(full.len());
    for &(s, e) in &full {
        let ds = floor_char(&text, s.saturating_sub(shift).min(cut));
        let de = floor_char(&text, e.saturating_sub(shift).min(cut));
        if ds < de {
            nths.push(Some(ranges.len()));
            ranges.push((ds, de));
        } else {
            nths.push(None);
        }
    }
    let shared = Arc::new(LineText { text, ranges });
    full.into_iter()
        .zip(nths)
        .map(|((start, end), nth)| Occurrence {
            line: lnum,
            col: utf16_col(line, start),
            start,
            end,
            text: shared.clone(),
            nth,
        })
        .collect()
}

/// 1-based UTF-16 column of byte offset `byte` in `line`.
pub fn utf16_col(line: &str, byte: usize) -> usize {
    line[..floor_char(line, byte)].encode_utf16().count() + 1
}

/// Largest char boundary <= i.
pub fn floor_char(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Fresh, empty temp directory for tests.
#[cfg(test)]
pub fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rgg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn run(root: &std::path::Path, q: &str, mode: Mode, types: &[String]) -> Vec<FileResult> {
        run_in(root, q, mode, types, Scope::Line)
    }

    fn params(root: &std::path::Path, skip: &[&str]) -> Params {
        let skip: Vec<String> = skip.iter().map(|s| s.to_string()).collect();
        Params {
            root: root.to_path_buf(),
            hidden: false,
            no_ignore: false,
            max_filesize: 10 << 20,
            max_files: 100,
            skip: build_skip(root, &skip).unwrap(),
        }
    }

    fn collect(rx: mpsc::Receiver<Msg>) -> Vec<FileResult> {
        let mut out = Vec::new();
        for msg in rx {
            match msg {
                Msg::File { file, .. } => out.push(file),
                Msg::Done { .. } => break,
            }
        }
        out.sort_by(|a, b| a.rel.cmp(&b.rel));
        out
    }

    fn run_in(
        root: &std::path::Path,
        q: &str,
        mode: Mode,
        types: &[String],
        scope: Scope,
    ) -> Vec<FileResult> {
        let (matcher, filter) = crate::expr::compile(q, mode, Case::Smart, scope).unwrap();
        let (tx, rx) = mpsc::channel();
        spawn(
            params(root, &[]),
            matcher,
            filter.map(Arc::new),
            build_types(types, &CustomTypes::new()).unwrap(),
            1,
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        collect(rx)
    }

    #[test]
    fn skipped_extensions_are_never_searched() {
        let dir = temp_dir("skip");
        std::fs::write(dir.join("a.txt"), "foo").unwrap();
        std::fs::write(dir.join("b.dat"), "foo").unwrap();
        std::fs::write(dir.join("C.PNG"), "foo").unwrap();
        let (tx, rx) = mpsc::channel();
        let (matcher, _) =
            crate::expr::compile("foo", Mode::Literal, Case::Smart, Scope::Line).unwrap();
        let types = build_types(&[], &CustomTypes::new()).unwrap();
        spawn(
            params(&dir, &["dat", ".png"]),
            matcher,
            None,
            types,
            1,
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let names: Vec<_> = collect(rx).into_iter().map(|f| f.rel).collect();
        assert_eq!(
            names,
            vec![PathBuf::from("a.txt")],
            "case-insensitive, with or without the dot"
        );
        assert!(build_skip(&dir, &[]).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn list_search_only_reads_the_given_files() {
        let dir = temp_dir("list");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(name), "foobar").unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let (matcher, _) =
            crate::expr::compile("foob", Mode::Literal, Case::Smart, Scope::Line).unwrap();
        let files = Arc::new(vec![PathBuf::from("a.txt"), PathBuf::from("c.txt")]);
        spawn_list(
            params(&dir, &[]),
            matcher,
            files,
            1,
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let res = collect(rx);
        let names: Vec<_> = res.iter().map(|f| f.rel.clone()).collect();
        assert_eq!(names, vec![PathBuf::from("a.txt"), PathBuf::from("c.txt")]);
        assert_eq!(res[0].matches[0].col, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Files handed out one at a time from another thread, like a loading cache.
    struct SlowFeed {
        files: std::sync::Mutex<(Vec<MemFile>, Option<bool>)>, // files, finished (Some(true) = aborted)
        cv: std::sync::Condvar,
    }

    impl Feed for SlowFeed {
        fn next(&self, i: usize, stopped: &dyn Fn() -> bool) -> FeedItem {
            let mut g = self.files.lock().unwrap();
            loop {
                if let Some(f) = g.0.get(i) {
                    return FeedItem::File(f.clone());
                }
                match g.1 {
                    Some(false) => return FeedItem::End,
                    Some(true) => return FeedItem::Aborted,
                    None if stopped() => return FeedItem::End,
                    None => {
                        g = self
                            .cv
                            .wait_timeout(g, Duration::from_millis(20))
                            .unwrap()
                            .0
                    }
                }
            }
        }
    }

    fn feed_run(abort: bool) -> (Vec<String>, bool) {
        let root = std::env::temp_dir();
        let feed = Arc::new(SlowFeed {
            files: std::sync::Mutex::new((Vec::new(), None)),
            cv: std::sync::Condvar::new(),
        });
        let (tx, rx) = mpsc::channel();
        let (matcher, _) =
            crate::expr::compile("foo", Mode::Literal, Case::Smart, Scope::Line).unwrap();
        spawn_feed(
            params(&root, &[]),
            matcher,
            None,
            feed.clone(),
            1,
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        for (name, text) in [("a.cs", "foo"), ("b.cs", "bar"), ("c.cs", "foo foo")] {
            std::thread::sleep(Duration::from_millis(30));
            let path: Arc<Path> = Arc::from(root.join(name).as_path());
            let bytes: Arc<[u8]> = Arc::from(text.as_bytes());
            feed.files.lock().unwrap().0.push(MemFile {
                path,
                bytes,
                repo: Arc::from(root.as_path()),
            });
            feed.cv.notify_all();
        }
        feed.files.lock().unwrap().1 = Some(abort);
        feed.cv.notify_all();
        let mut names = Vec::new();
        let mut done = false;
        while let Ok(msg) = rx.recv_timeout(Duration::from_secs(5)) {
            match msg {
                Msg::File { file, .. } => names.push(file.rel.to_string_lossy().into_owned()),
                Msg::Done { .. } => {
                    done = true;
                    break;
                }
            }
        }
        names.sort();
        (names, done)
    }

    #[test]
    fn feed_search_follows_files_as_they_arrive() {
        assert_eq!(
            feed_run(false),
            (vec!["a.cs".to_string(), "c.cs".to_string()], true)
        );
        let (_, done) = feed_run(true);
        assert!(!done, "an aborted feed never reports the search as done");
    }

    #[test]
    fn expressions_apply_to_lines_or_files() {
        let dir = temp_dir("expr");
        std::fs::write(
            dir.join("both_lines.cs"),
            "IFoo x;
Bar y;
",
        )
        .unwrap();
        std::fs::write(
            dir.join("one_line.cs"),
            "IFoo x = new Bar();
",
        )
        .unwrap();
        std::fs::write(
            dir.join("disposed.cs"),
            "IFoo x;
Bar y;
x.Dispose();
",
        )
        .unwrap();
        std::fs::write(
            dir.join("foo_only.cs"),
            "IFoo z;
",
        )
        .unwrap();
        let names = |scope, q: &str| {
            let mut v: Vec<(String, usize)> = run_in(&dir, q, Mode::Literal, &[], scope)
                .into_iter()
                .map(|f| (f.rel.to_string_lossy().into_owned(), f.matches.len()))
                .collect();
            v.sort();
            v
        };
        let s = |v: &[(&str, usize)]| {
            v.iter()
                .map(|(a, b)| (a.to_string(), *b))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(Scope::Line, "IFoo AND Bar"), s(&[("one_line.cs", 2)]));
        assert_eq!(
            names(Scope::File, "IFoo AND Bar"),
            s(&[("both_lines.cs", 2), ("disposed.cs", 2), ("one_line.cs", 2)])
        );
        assert_eq!(
            names(Scope::File, "IFoo AND NOT Dispose"),
            s(&[("both_lines.cs", 1), ("foo_only.cs", 1), ("one_line.cs", 1)])
        );
        assert_eq!(
            names(Scope::Line, "Bar OR Dispose"),
            s(&[("both_lines.cs", 1), ("disposed.cs", 2), ("one_line.cs", 1)])
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_literal_regex_and_filters_types() {
        let dir = temp_dir("search");
        std::fs::write(dir.join("a.cs"), "class Foo {}\n  var x = foo.bar;\n").unwrap();
        std::fs::write(dir.join("b.py"), "foo = 1\n").unwrap();

        let all = run(&dir, "foo", Mode::Literal, &[]);
        assert_eq!(all.len(), 2);
        let cs = &all[0];
        assert_eq!(cs.matches.len(), 2, "smart case matches Foo and foo");
        let m = &cs.matches[1];
        assert_eq!((m.line, m.col, m.start, m.end), (2, 11, 10, 13));
        assert_eq!(m.text.text, "var x = foo.bar;");
        assert_eq!(m.text.ranges, vec![(8, 11)]);
        assert!(!cs.truncated);

        assert_eq!(run(&dir, "foo", Mode::Literal, &["cs".into()]).len(), 1);
        assert_eq!(run(&dir, "o.b", Mode::Literal, &[]).len(), 1);
        assert_eq!(run(&dir, r"fo+\b", Mode::Regex, &[]).len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_occurrence_on_a_line_is_a_match() {
        let m = build_matcher("foo", Mode::Literal, Case::Smart).unwrap();
        let occ = occurrences(&m, 1, "foo foo\n");
        assert_eq!(occ.len(), 2);
        assert_eq!((occ[0].col, occ[0].start, occ[0].nth), (1, 0, Some(0)));
        assert_eq!((occ[1].col, occ[1].start, occ[1].nth), (5, 4, Some(1)));
        assert!(
            Arc::ptr_eq(&occ[0].text, &occ[1].text),
            "line text is shared"
        );
    }

    #[test]
    fn columns_are_utf16_for_the_editor() {
        let m = build_matcher("foo", Mode::Literal, Case::Smart).unwrap();
        let occ = occurrences(&m, 1, "😀foo");
        assert_eq!(occ[0].col, 3);
        assert_eq!(utf16_col("äfoo", 2), 2);
    }

    #[test]
    fn files_over_the_cap_are_marked_truncated() {
        let dir = temp_dir("cap");
        std::fs::write(dir.join("many.txt"), "foo\n".repeat(MAX_PER_FILE + 1)).unwrap();
        std::fs::write(dir.join("exact.txt"), "foo\n".repeat(MAX_PER_FILE)).unwrap();
        let res = run(&dir, "foo", Mode::Literal, &[]);
        let exact = res.iter().find(|f| f.rel.ends_with("exact.txt")).unwrap();
        let many = res.iter().find(|f| f.rel.ends_with("many.txt")).unwrap();
        assert_eq!(
            (exact.matches.len(), exact.truncated),
            (MAX_PER_FILE, false)
        );
        assert_eq!((many.matches.len(), many.truncated), (MAX_PER_FILE, true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_know_their_repository() {
        let dir = temp_dir("repos");
        for sub in ["alpha", "beta", "beta/nested"] {
            std::fs::create_dir_all(dir.join(sub).join(".git")).unwrap();
        }
        std::fs::create_dir_all(dir.join("alpha/src")).unwrap();
        std::fs::create_dir_all(dir.join("loose")).unwrap();
        std::fs::write(dir.join("alpha/src/a.cs"), "foo").unwrap();
        std::fs::write(dir.join("beta/b.cs"), "foo").unwrap();
        std::fs::write(dir.join("beta/nested/n.cs"), "foo").unwrap();
        std::fs::write(dir.join("loose/l.cs"), "foo").unwrap();
        let res = run(&dir, "foo", Mode::Literal, &[]);
        let repo = |name: &str| {
            res.iter()
                .find(|f| f.rel.ends_with(name))
                .unwrap()
                .repo
                .to_path_buf()
        };
        assert_eq!(repo("a.cs"), dir.join("alpha"));
        assert_eq!(repo("b.cs"), dir.join("beta"));
        assert_eq!(repo("n.cs"), dir.join("beta/nested"));
        // No repository above the temp dir: falls back to the search root.
        assert_eq!(repo("l.cs"), dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bad_regex_and_type_report_errors() {
        assert!(build_matcher("foo(", Mode::Regex, Case::Smart).is_err());
        assert!(build_matcher("foo(", Mode::Literal, Case::Smart).is_ok());
        let none = CustomTypes::new();
        assert!(build_types(&["nope-not-a-type".into()], &none).is_err());
        assert!(type_definitions(&none).iter().any(|(n, _)| n == "cs"));
        let bad = CustomTypes::from([("x".to_string(), vec!["a{".to_string()])]);
        assert!(
            build_types(&["x".into()], &bad).is_err(),
            "invalid custom glob"
        );
    }

    #[test]
    fn xaml_and_custom_types() {
        let dir = temp_dir("types");
        for f in ["View.xaml", "App.axaml", "a.cs", "b.razor", "c.xml"] {
            std::fs::write(dir.join(f), "Grid\n").unwrap();
        }
        let names = |types: &[&str], custom: &CustomTypes| {
            let types: Vec<String> = types.iter().map(|s| s.to_string()).collect();
            let (tx, rx) = mpsc::channel();
            let params = params(&dir, &[]);
            let m = build_matcher("Grid", Mode::Literal, Case::Smart).unwrap();
            spawn(
                params,
                m,
                None,
                build_types(&types, custom).unwrap(),
                1,
                tx,
                Arc::new(AtomicBool::new(false)),
            );
            let mut v: Vec<String> = rx
                .iter()
                .map_while(|m| match m {
                    Msg::File { file, .. } => Some(file.rel.to_string_lossy().into_owned()),
                    Msg::Done { .. } => None,
                })
                .collect();
            v.sort();
            v
        };
        let none = CustomTypes::new();
        assert_eq!(names(&["xaml"], &none), ["App.axaml", "View.xaml"]);
        let custom = CustomTypes::from([
            ("razor".to_string(), vec!["*.razor".to_string()]),
            ("xaml".to_string(), vec!["*.xaml".to_string()]),
        ]);
        assert_eq!(
            names(&["razor", "xaml"], &custom),
            ["View.xaml", "b.razor"],
            "custom types add and override"
        );
        assert!(
            type_definitions(&custom)
                .iter()
                .any(|(n, g)| n == "razor" && g == "*.razor")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
