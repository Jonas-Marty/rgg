//! Application state and input handling.

use crate::cache::{self, Cache};
use crate::config::{Case, Config, FolderSettings, ListMode, Mode, Scope, Store};
use crate::history;
use crate::preview::Preview;
use crate::search::{self, FileResult, Msg, Occurrence};
use grep_regex::RegexMatcher;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(150);
/// A finished search is used for narrowing for at most this long (files may change on disk).
const NARROW_MAX_AGE: Duration = Duration::from_secs(300);

/// Everything besides the query that decides which files a literal search can match.
#[derive(Debug, Clone, PartialEq)]
struct NarrowKey {
    case: Case,
    types: Vec<String>,
    hidden: bool,
    no_ignore: bool,
    max_size: u64,
    skip: Vec<String>,
}

/// A finished literal search that hit no limit. Any longer query containing its text can
/// only match inside `files`, so the next search reads just those instead of walking the tree.
struct Completed {
    key: NarrowKey,
    query: String,
    files: Arc<Vec<PathBuf>>,
    at: Instant,
}

/// Whether a literal search for `query` ignores case.
fn ignores_case(case: Case, query: &str) -> bool {
    match case {
        Case::Insensitive => true,
        Case::Sensitive => false,
        Case::Smart => !query.chars().any(char::is_uppercase),
    }
}
/// Default share of the left pane, in per mille of the width.
const SPLIT_DEFAULT: u16 = 400;
/// Narrowest a pane gets while the terminal is wide enough for both.
const PANE_MIN: u16 = 20;
/// Two clicks on the split handle within this time reset the split.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

pub enum Status {
    Idle,
    Searching,
    Done {
        elapsed: Duration,
        limit_reached: bool,
    },
    Error(String),
}

pub struct TypePicker {
    pub all: Vec<(String, String)>,
    pub filter: String,
    pub selected: BTreeSet<String>,
    pub cursor: usize,
    pub offset: usize,
}

impl TypePicker {
    pub fn visible(&self) -> Vec<usize> {
        // Names first, then types whose globs match, so "props" also finds `msbuild`.
        let f = self.filter.to_lowercase();
        let by_name = (0..self.all.len()).filter(|&i| self.all[i].0.contains(&f));
        let by_glob = (0..self.all.len())
            .filter(|&i| !self.all[i].0.contains(&f) && self.all[i].1.to_lowercase().contains(&f));
        by_name.chain(by_glob).collect()
    }

    /// A new type to offer when the filter is a file extension (`props`, `.props` or
    /// `*.props`) that no type has: (name, glob). Shown as an extra row after the list.
    pub fn proposal(&self) -> Option<(String, String)> {
        let f = self.filter.trim();
        let ext = f
            .strip_prefix("*.")
            .or_else(|| f.strip_prefix('.'))
            .unwrap_or(f);
        if ext.is_empty()
            || !ext
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
        {
            return None;
        }
        let name = ext.to_ascii_lowercase();
        let glob = format!("*.{name}");
        let taken = self.all.iter().any(|(n, globs)| {
            *n == name || globs.split(", ").any(|g| g.eq_ignore_ascii_case(&glob))
        });
        (!taken).then_some((name, glob))
    }

    /// Rows in the list: the visible types plus the proposal, if any.
    pub fn rows(&self) -> usize {
        self.visible().len() + usize::from(self.proposal().is_some())
    }
}

pub struct SettingsState {
    pub cursor: usize,
    /// Text buffer while editing a text/number item.
    pub editing: Option<String>,
}

/// Indices of the entries in `SETTINGS`.
pub mod item {
    pub const MODE: usize = 0;
    pub const CASE: usize = 1;
    pub const HIDDEN: usize = 2;
    pub const IGNORED: usize = 3;
    pub const SCOPE: usize = 4;
    pub const LIST: usize = 5;
    pub const GROUP: usize = 6;
    pub const WRAP: usize = 7;
    pub const AFTER_OPEN: usize = 8;
    pub const MAX_SIZE: usize = 9;
    pub const SKIP_EXT: usize = 10;
    pub const MEMORY: usize = 11;
    pub const MAX_FILES: usize = 12;
    pub const MIN_QUERY: usize = 13;
    pub const RESIZE_STEP: usize = 14;
    pub const HISTORY_SIZE: usize = 15;
    pub const THEME: usize = 16;
    pub const EDITOR: usize = 17;
    pub const RESET: usize = 18;
    pub const CLEAR_HISTORY: usize = 19;
    pub const CONFIG: usize = 20;
}

pub const SETTINGS: &[&str] = &[
    "Search mode",
    "Case",
    "Include hidden",
    "Include ignored",
    "AND / NOT apply to same",
    "List mode",
    "Group by repository",
    "Wrap preview",
    "After opening",
    "Max file size (MB)",
    "Skip extensions (all types)",
    "Memory cache MB (types, 0 = off)",
    "Max files",
    "Min query length",
    "Resize step (columns)",
    "History size (0 = off)",
    "Theme",
    "Editor command",
    "Reset folder to defaults",
    "Clear history of this repository",
    "Config file",
];
/// Settings that are stored per folder.
pub const FOLDER_SETTINGS: &[usize] = &[item::MODE, item::HIDDEN, item::IGNORED];
/// Settings shown as plain values instead of ‹ choices ›.
pub const VALUE_SETTINGS: &[usize] = &[
    item::MAX_SIZE,
    item::SKIP_EXT,
    item::MEMORY,
    item::MAX_FILES,
    item::MIN_QUERY,
    item::RESIZE_STEP,
    item::HISTORY_SIZE,
    item::EDITOR,
    item::RESET,
    item::CLEAR_HISTORY,
    item::CONFIG,
];

pub enum Popup {
    None,
    Types(TypePicker),
    Settings(SettingsState),
    Help,
}

#[derive(Default, Clone, Copy)]
pub struct Areas {
    /// Both panes together (everything above the footer).
    pub main: Rect,
    pub list: Rect,
    /// Empty while the preview is hidden.
    pub preview: Rect,
}

/// A row of the result list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowRef {
    /// Repository header above file `.0`.
    Header(usize),
    /// File index and occurrence index.
    Item(usize, usize),
}

/// Identity of an occurrence that survives re-sorting and re-searching.
type OccKey = (PathBuf, u64, usize);

pub struct App {
    pub cfg: Config,
    store: Store,
    /// Config differs from what is on disk.
    cfg_dirty: bool,
    pub search_root: PathBuf,
    folder_key: String,
    /// Effective per-folder settings (saved values plus run-only CLI overrides).
    pub folder: FolderSettings,
    /// Per-folder settings as they are (or will be) persisted; never contains CLI overrides.
    saved_folder: FolderSettings,
    /// True when a folder entry exists in the config.
    pub folder_saved: bool,

    pub query: String,
    /// Byte index of the cursor in `query`.
    pub cursor: usize,

    pub files: Vec<FileResult>,
    offsets: Vec<usize>,
    offsets_dirty: bool,
    grouped: bool,
    pub total_matches: usize,
    pub truncated_files: usize,
    pub sel_file: usize,
    pub sel_match: usize,
    /// Occurrence selected before the current search started; re-selected when it reappears,
    /// unless the user picks something else first.
    sticky: Option<OccKey>,
    pub list_offset: usize,

    pub status: Status,
    pub message: Option<String>,
    generation: u64,
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pending_since: Option<Instant>,
    /// Matcher of the search whose results are shown (used to highlight the preview).
    pub matcher: Option<RegexMatcher>,
    /// The shown results come from a query with AND / OR / NOT.
    pub expression: bool,
    /// Last narrowing-capable search that finished (see `Completed`).
    completed: Option<Completed>,
    /// Key and query of the running search if it can become `completed` when it finishes.
    running_narrowable: Option<(NarrowKey, String)>,
    /// The running/shown search read only the files of the previous one.
    pub narrowed: bool,
    /// Files of the selected types held in memory (see `cache.rs`).
    cache: Option<Cache>,
    /// The running/shown search read from the memory cache.
    pub from_memory: bool,
    /// The running search follows the cache while it loads (see `search::Feed`).
    following: bool,
    /// Files the shown (empty, exact-case) result would have ignoring case; counted from memory.
    pub ignore_case_hits: Option<usize>,
    /// Counting search for `ignore_case_hits`: generation it belongs to, results, files so far.
    probe: Option<(u64, Receiver<Msg>, usize)>,

    pub preview: Option<Preview>,
    /// First source line shown in the preview.
    pub preview_top: usize,
    /// Visual row within `preview_top` where the view starts (wrap mode only).
    pub preview_sub: usize,
    /// Width of the preview text column (without gutter), from the last draw.
    pub preview_text_w: usize,
    synced: Option<OccKey>,

    pub popup: Popup,
    pub areas: Areas,
    /// Left pane share in per mille. Session only, never saved.
    split: u16,
    pub show_preview: bool,
    /// The mouse is over the split handle (or dragging it).
    pub split_hover: bool,
    split_drag: bool,
    /// Dragging the preview scrollbar.
    scroll_drag: bool,
    last_split_click: Option<Instant>,

    /// Search history file; `None` keeps history in memory only (tests).
    history_path: Option<PathBuf>,
    /// History of this repository, newest first.
    history: Vec<history::Entry>,
    /// Alt+Up/Down browsing: index into `history`, and what was typed before browsing started.
    history_pos: Option<usize>,
    history_draft: Option<history::Entry>,
    pub quit: bool,
}

impl App {
    pub fn new(
        cfg: Config,
        store: Store,
        search_root: PathBuf,
        git_root: PathBuf,
        cli_types: Vec<String>,
        cli_regex: bool,
    ) -> Self {
        let folder_key = git_root.to_string_lossy().into_owned();
        let (saved_folder, folder_saved) = match cfg.folders.get(&folder_key) {
            Some(f) => (f.clone(), true),
            None => (cfg.global_folder_defaults(), false),
        };
        let mut folder = saved_folder.clone();
        if !cli_types.is_empty() {
            folder.types = cli_types;
        }
        if cli_regex {
            folder.mode = Mode::Regex;
        }
        let (tx, rx) = channel();
        Self {
            cfg,
            store,
            cfg_dirty: false,
            search_root,
            folder_key,
            folder,
            saved_folder,
            folder_saved,
            query: String::new(),
            cursor: 0,
            files: Vec::new(),
            offsets: vec![0],
            offsets_dirty: false,
            grouped: false,
            total_matches: 0,
            truncated_files: 0,
            sel_file: 0,
            sel_match: 0,
            sticky: None,
            list_offset: 0,
            status: Status::Idle,
            message: None,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
            pending_since: None,
            matcher: None,
            expression: false,
            completed: None,
            running_narrowable: None,
            narrowed: false,
            cache: None,
            from_memory: false,
            following: false,
            ignore_case_hits: None,
            probe: None,
            preview: None,
            preview_top: 0,
            preview_sub: 0,
            preview_text_w: 80,
            synced: None,
            popup: Popup::None,
            areas: Areas::default(),
            split: SPLIT_DEFAULT,
            show_preview: true,
            split_hover: false,
            split_drag: false,
            scroll_drag: false,
            last_split_click: None,
            history_path: None,
            history: Vec::new(),
            history_pos: None,
            history_draft: None,
            quit: false,
        }
    }

    /// Loads the search history of this repository from `path` and saves to it from now on.
    pub fn use_history(&mut self, path: Option<PathBuf>) {
        self.history = history::load(path.as_deref(), &self.folder_key);
        self.history_path = path;
    }

    fn current_entry(&self) -> history::Entry {
        history::Entry {
            query: self.query.clone(),
            regex: self.folder.mode == Mode::Regex,
        }
    }

    /// Alt+Up (`older` = true) / Alt+Down through the history.
    fn recall_history(&mut self, older: bool) {
        let pos = match (self.history_pos, older) {
            (None, true) if !self.history.is_empty() => {
                self.history_draft = Some(self.current_entry());
                Some(0)
            }
            (None, _) => return,
            (Some(p), true) => Some((p + 1).min(self.history.len() - 1)),
            (Some(0), false) => None,
            (Some(p), false) => Some(p - 1),
        };
        let entry = match pos {
            Some(p) => self.history[p].clone(),
            None => self
                .history_draft
                .take()
                .unwrap_or_else(|| self.current_entry()),
        };
        self.history_pos = pos;
        self.query = entry.query;
        self.cursor = self.query.len();
        // Session only, like --regex: the folder's saved mode stays as it is.
        self.folder.mode = if entry.regex {
            Mode::Regex
        } else {
            Mode::Literal
        };
        self.start_search();
    }

    /// Remembers the current query (on open and on quit) if it is a real search with results.
    pub fn record_history(&mut self) {
        if self.cfg.history_size == 0
            || self.query.trim().chars().count() < self.cfg.min_query_len.max(1)
            || self.files.is_empty()
        {
            return;
        }
        let entry = self.current_entry();
        let limit = self.cfg.history_size;
        match &self.history_path {
            Some(path) => {
                match history::update(path, &self.folder_key, |l| history::push(l, entry, limit)) {
                    Ok(list) => self.history = list,
                    Err(e) => self.message = Some(format!("cannot save history: {e}")),
                }
            }
            None => history::push(&mut self.history, entry, limit),
        }
        self.history_pos = None;
        self.history_draft = None;
    }

    fn clear_history(&mut self) {
        if let Some(path) = &self.history_path
            && let Err(e) = history::update(path, &self.folder_key, |l| l.clear())
        {
            self.message = Some(format!("cannot clear history: {e}"));
            return;
        }
        self.history.clear();
        self.history_pos = None;
        self.history_draft = None;
        self.message = Some("history cleared".into());
    }

    /// Width of the left pane for a main area `total` columns wide.
    pub fn left_width(&self, total: u16) -> u16 {
        if !self.show_preview {
            return total;
        }
        let w = (total as u32 * self.split as u32 / 1000) as u16;
        if total >= 2 * PANE_MIN {
            w.clamp(PANE_MIN, total - PANE_MIN)
        } else {
            w
        }
    }

    /// Moves the split by `delta` columns, showing the preview again if it was hidden.
    fn nudge_split(&mut self, delta: i32) {
        if !self.show_preview {
            self.show_preview = true;
            return;
        }
        // Start from the width actually shown, so a clamped split moves at once.
        let total = self.areas.main.width.max(1);
        let left = (self.left_width(total) as i32 + delta).clamp(0, total as i32);
        // Round up so `left_width` gives back exactly `left` columns.
        self.split = ((left * 1000 + total as i32 - 1) / total as i32) as u16;
    }

    fn on_split_handle(&self, pos: Position) -> bool {
        let (main, preview) = (self.areas.main, self.areas.preview);
        self.show_preview
            && preview.width > 0
            && main.contains(pos)
            && (pos.x == preview.x || pos.x + 1 == preview.x)
    }

    /// The preview's right border, which doubles as its scrollbar.
    fn on_scrollbar(&self, pos: Position) -> bool {
        let p = self.areas.preview;
        self.show_preview
            && self.preview.is_some()
            && p.width >= 3
            && pos.x + 1 == p.right()
            && pos.y > p.y
            && pos.y + 1 < p.bottom()
    }

    /// Centres the preview on the file position under scrollbar row `y` (screen coordinates).
    fn jump_preview(&mut self, y: u16) {
        let Some(p) = &self.preview else { return };
        let area = self.areas.preview;
        let h = area.height.saturating_sub(2).max(1) as usize;
        let r = (y.saturating_sub(area.y + 1) as usize).min(h - 1);
        let total = p.lines.len();
        // Middle of the file range this track row stands for.
        let line = ((2 * r + 1) * total / (2 * h)).min(total.saturating_sub(1));
        self.preview_top = line.saturating_sub(h / 2);
        self.preview_sub = 0;
    }

    pub fn is_busy(&self) -> bool {
        self.pending_since.is_some() || matches!(self.status, Status::Searching)
    }

    pub fn preview_pending(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| p.pending())
    }

    /// Continues preview highlighting in the background of the event loop.
    pub fn advance_preview(&mut self, budget: Duration) -> bool {
        self.preview.as_mut().is_some_and(|p| p.advance(budget))
    }

    // ---------------------------------------------------------------- search

    /// Runs the debounce timer and drains search results. Returns true if something changed.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        // From memory a search takes a few ms: start it right after the queued keys are
        // handled. From disk, wait until typing pauses.
        let debounce = if self.cache_ready() {
            Duration::ZERO
        } else {
            DEBOUNCE
        };
        if self.pending_since.is_some_and(|t| t.elapsed() >= debounce) {
            self.start_search();
            changed = true;
        }
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::File { generation, file } if generation == self.generation => {
                    self.insert_file(file);
                    changed = true;
                }
                Msg::Done {
                    generation,
                    elapsed,
                    limit_reached,
                } if generation == self.generation => {
                    self.status = Status::Done {
                        elapsed,
                        limit_reached,
                    };
                    self.start_probe();
                    // Only a complete result set can bound later searches.
                    match self.running_narrowable.take() {
                        Some((key, query)) if !limit_reached => {
                            let files = self.files.iter().map(|f| f.rel.clone()).collect();
                            self.completed = Some(Completed {
                                key,
                                query,
                                files: Arc::new(files),
                                at: Instant::now(),
                            });
                        }
                        _ => {}
                    }
                    changed = true;
                }
                _ => {}
            }
        }
        // The cache gave up loading (over the limit) under a search that followed it: that
        // search never finishes, so run it again from disk.
        if self.following
            && matches!(self.status, Status::Searching)
            && matches!(self.cache_state(), Some(cache::State::TooBig))
        {
            self.start_search();
            changed = true;
        }
        changed | self.tick_probe()
    }

    /// Drains the ignore-case counting search.
    fn tick_probe(&mut self) -> bool {
        let Some((generation, rx, count)) = &mut self.probe else {
            return false;
        };
        if *generation != self.generation {
            self.probe = None;
            return false;
        }
        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::File { .. } => *count += 1,
                Msg::Done { .. } => {
                    self.ignore_case_hits = Some(*count);
                    self.probe = None;
                    return true;
                }
            }
        }
        false
    }

    /// Whether the current query is matched with exact case, and why: `Some(Some(c))` when
    /// smart case saw the upper-case letter `c`, `Some(None)` in case-sensitive mode.
    pub fn exact_case(&self) -> Option<Option<char>> {
        match self.cfg.case {
            Case::Sensitive => Some(None),
            Case::Insensitive => None,
            Case::Smart => crate::expr::smart_case_trigger(&self.query, self.folder.mode).map(Some),
        }
    }

    /// After an exact-case search from memory found nothing, counts the files it would
    /// find ignoring case (a few ms), so the hint can say whether case is the reason.
    fn start_probe(&mut self) {
        if !self.files.is_empty() || !self.from_memory || self.exact_case().is_none() {
            return;
        }
        let Some(files) = self.cache.as_ref().and_then(|c| c.snapshot()) else {
            return;
        };
        let Ok((matcher, filter)) = crate::expr::compile(
            &self.query,
            self.folder.mode,
            Case::Insensitive,
            self.cfg.scope,
        ) else {
            return;
        };
        let (tx, rx) = channel();
        search::spawn_memory(
            self.params(None),
            matcher,
            filter.map(Arc::new),
            files,
            self.generation,
            tx,
            self.cancel.clone(),
        );
        self.probe = Some((self.generation, rx, 0));
    }

    /// Alt+C: smart → ignore case → case-sensitive. Leaving smart case usually means
    /// "find it regardless of case", so that comes first. Saved like the other global toggles.
    fn cycle_case(&mut self) {
        self.cfg.case = match self.cfg.case {
            Case::Smart => Case::Insensitive,
            Case::Insensitive => Case::Sensitive,
            Case::Sensitive => Case::Smart,
        };
        self.cfg_dirty = true;
        self.save_config();
        self.start_search();
    }

    fn params(&self, skip: Option<ignore::overrides::Override>) -> search::Params {
        search::Params {
            root: self.search_root.clone(),
            hidden: self.folder.hidden,
            no_ignore: self.folder.no_ignore,
            max_filesize: self.cfg.max_file_size_mb.max(1) * 1024 * 1024,
            max_files: self.cfg.max_files.max(1),
            skip,
        }
    }

    fn query_changed(&mut self) {
        // Editing ends history browsing: the text is a new query.
        self.history_pos = None;
        self.history_draft = None;
        self.pending_since = Some(Instant::now());
    }

    pub fn start_search(&mut self) {
        self.pending_since = None;
        self.ensure_cache();
        if self.query.chars().count() < self.cfg.min_query_len.max(1) {
            self.cancel_running();
            self.clear_results();
            self.matcher = None;
            self.status = Status::Idle;
            return;
        }
        // The skip list only applies to "all types": selected types already limit what is opened.
        let skip = if self.folder.types.is_empty() {
            search::build_skip(&self.search_root, &self.cfg.skip_extensions)
        } else {
            Ok(None)
        };
        let built =
            crate::expr::compile(&self.query, self.folder.mode, self.cfg.case, self.cfg.scope)
                .and_then(|m| {
                    search::build_types(&self.folder.types, &self.cfg.custom_types).map(|t| (m, t))
                })
                .and_then(|mt| skip.map(|s| (mt, s)));
        let (((matcher, filter), types), skip) = match built {
            Ok(v) => v,
            Err(e) => {
                // The running search belongs to an older query: stop it so it can neither
                // change the list nor replace this error, but keep what is on screen.
                self.cancel_running();
                self.status = Status::Error(e);
                return;
            }
        };
        self.cancel_running();
        self.ignore_case_hits = None;
        if self.sticky.is_none() {
            self.sticky = self.selected_key();
        }
        self.clear_results();
        self.matcher = Some(matcher.clone());
        self.status = Status::Searching;
        let params = self.params(skip);
        self.expression = filter.is_some();
        let filter = filter.map(Arc::new);
        if let Some(files) = self.cache.as_ref().and_then(|c| c.snapshot()) {
            // Everything is in memory: faster than narrowing, and always current.
            self.from_memory = true;
            self.following = false;
            self.narrowed = false;
            self.running_narrowable = None;
            search::spawn_memory(
                params,
                matcher,
                filter,
                files,
                self.generation,
                self.tx.clone(),
                self.cancel.clone(),
            );
            return;
        }
        if let Some(feed) = self.cache.as_ref().and_then(|c| c.feed()) {
            // Still loading: search the files as the cache reads them instead of reading
            // them a second time from disk.
            self.from_memory = true;
            self.following = true;
            self.narrowed = false;
            self.running_narrowable = None;
            search::spawn_feed(
                params,
                matcher,
                filter,
                feed,
                self.generation,
                self.tx.clone(),
                self.cancel.clone(),
            );
            return;
        }
        self.from_memory = false;
        self.following = false;
        let literal = self.folder.mode == Mode::Literal && filter.is_none();
        let narrow_to = if literal { self.narrow_files() } else { None };
        self.running_narrowable = literal.then(|| (self.narrow_key(), self.query.clone()));
        self.narrowed = narrow_to.is_some();
        match narrow_to {
            Some(files) => search::spawn_list(
                params,
                matcher,
                files,
                self.generation,
                self.tx.clone(),
                self.cancel.clone(),
            ),
            None => search::spawn(
                params,
                matcher,
                filter,
                types,
                self.generation,
                self.tx.clone(),
                self.cancel.clone(),
            ),
        }
    }

    /// What the memory cache should hold now, if anything: only with file types selected.
    fn cache_key(&self) -> Option<cache::Key> {
        if self.cfg.memory_cache_mb == 0 || self.folder.types.is_empty() {
            return None;
        }
        let mut types = self.folder.types.clone();
        types.sort();
        Some(cache::Key {
            root: self.search_root.clone(),
            types,
            custom: self.cfg.custom_types.clone(),
            hidden: self.folder.hidden,
            no_ignore: self.folder.no_ignore,
            max_filesize: self.cfg.max_file_size_mb.max(1) * 1024 * 1024,
            limit: self.cfg.memory_cache_mb.saturating_mul(1024 * 1024),
        })
    }

    /// Starts, replaces or drops the memory cache to match the current settings.
    pub fn ensure_cache(&mut self) {
        let key = self.cache_key();
        if key.as_ref() == self.cache.as_ref().map(|c| c.key()) {
            return;
        }
        self.cache = None;
        if let Some(key) = key {
            match Cache::start(key) {
                Ok(c) => self.cache = Some(c),
                Err(e) => self.message = Some(format!("memory cache off: {e}")),
            }
        }
    }

    /// Searches run from memory now.
    pub fn cache_ready(&self) -> bool {
        self.cache.as_ref().is_some_and(|c| c.ready())
    }

    /// The cache is still reading files (its spinner needs redraws).
    pub fn cache_loading(&self) -> bool {
        matches!(self.cache_state(), Some(cache::State::Loading { .. }))
    }

    pub fn cache_state(&self) -> Option<cache::State> {
        self.cache.as_ref().map(|c| c.state())
    }

    fn narrow_key(&self) -> NarrowKey {
        NarrowKey {
            case: self.cfg.case,
            types: self.folder.types.clone(),
            hidden: self.folder.hidden,
            no_ignore: self.folder.no_ignore,
            max_size: self.cfg.max_file_size_mb,
            skip: if self.folder.types.is_empty() {
                self.cfg.skip_extensions.clone()
            } else {
                Vec::new()
            },
        }
    }

    /// The files the current literal query can match in, if a finished search bounds it:
    /// same settings, recent, and the new query contains the old one.
    fn narrow_files(&self) -> Option<Arc<Vec<PathBuf>>> {
        let c = self.completed.as_ref()?;
        if c.key != self.narrow_key() || c.at.elapsed() > NARROW_MAX_AGE {
            return None;
        }
        let contains = if ignores_case(self.cfg.case, &c.query) {
            self.query.to_lowercase().contains(&c.query.to_lowercase())
        } else {
            self.query.contains(&c.query)
        };
        contains.then(|| c.files.clone())
    }

    /// Files may have changed while the terminal was in the background (e.g. edited in VS Code):
    /// stop narrowing from results found before.
    pub fn on_focus_gained(&mut self) {
        self.completed = None;
    }

    fn cancel_running(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.generation += 1;
    }

    fn clear_results(&mut self) {
        self.files.clear();
        self.offsets_dirty = true;
        self.total_matches = 0;
        self.truncated_files = 0;
        self.sel_file = 0;
        self.sel_match = 0;
        self.list_offset = 0;
    }

    fn insert_file(&mut self, file: FileResult) {
        // Sorted by repository first so nested repositories stay contiguous groups.
        let pos = self
            .files
            .binary_search_by(|f| (&f.repo, &f.rel).cmp(&(&file.repo, &file.rel)))
            .unwrap_or_else(|e| e);
        self.total_matches += file.matches.len();
        self.truncated_files += file.truncated as usize;
        let sticky_hit = match &self.sticky {
            Some((rel, line, start)) if *rel == file.rel => Some(
                file.matches
                    .iter()
                    .position(|m| m.line == *line && m.start == *start)
                    .or_else(|| file.matches.iter().position(|m| m.line == *line))
                    .unwrap_or(0),
            ),
            _ => None,
        };
        let was_empty = self.files.is_empty();
        self.files.insert(pos, file);
        self.offsets_dirty = true;
        if let Some(m) = sticky_hit {
            self.sel_file = pos;
            self.sel_match = m;
            self.sticky = None;
        } else if !was_empty && pos <= self.sel_file {
            // Keep the same occurrence selected while results stream in.
            self.sel_file += 1;
        }
    }

    // ------------------------------------------------------------- selection

    fn rows_of(&self, f: &FileResult) -> usize {
        match self.cfg.list_mode {
            ListMode::File => 1,
            ListMode::Match => f.matches.len(),
        }
    }

    /// Recomputes row positions: `offsets[i]` is the first row of file `i`'s items, the last
    /// entry is the total row count. A header row precedes each repository group when grouped.
    fn ensure_offsets(&mut self) {
        if !self.offsets_dirty {
            return;
        }
        let multi = self.files.windows(2).any(|w| w[0].repo != w[1].repo);
        self.grouped = self.cfg.group_by_repo && multi;
        let mut offsets = Vec::with_capacity(self.files.len() + 1);
        let mut acc = 0;
        for (i, f) in self.files.iter().enumerate() {
            if self.grouped && (i == 0 || self.files[i - 1].repo != f.repo) {
                acc += 1;
            }
            offsets.push(acc);
            acc += self.rows_of(f);
        }
        offsets.push(acc);
        self.offsets = offsets;
        self.offsets_dirty = false;
    }

    /// True when the list shows repository headers (results span several repositories).
    #[cfg(test)]
    pub fn is_grouped(&mut self) -> bool {
        self.ensure_offsets();
        self.grouped
    }

    pub fn row_count(&mut self) -> usize {
        self.ensure_offsets();
        *self.offsets.last().unwrap_or(&0)
    }

    pub fn sel_row(&mut self) -> usize {
        self.ensure_offsets();
        let base = self.offsets.get(self.sel_file).copied().unwrap_or(0);
        match self.cfg.list_mode {
            ListMode::File => base,
            ListMode::Match => base + self.sel_match,
        }
    }

    /// What is shown on a list row.
    pub fn row_ref(&mut self, row: usize) -> RowRef {
        self.ensure_offsets();
        let n = self.files.len();
        let f = self.offsets[..n].partition_point(|&o| o <= row);
        if f == 0 {
            return RowRef::Header(0);
        }
        let f = f - 1;
        let within = row - self.offsets[f];
        if within < self.rows_of(&self.files[f]) {
            RowRef::Item(
                f,
                if self.cfg.list_mode == ListMode::Match {
                    within
                } else {
                    0
                },
            )
        } else {
            RowRef::Header(f + 1)
        }
    }

    /// Selects the item on `row`. A header row selects the item below it, or with
    /// `upward` the item above it (headers are never selected).
    fn set_row(&mut self, row: usize, upward: bool) {
        let count = self.row_count();
        if count == 0 {
            return;
        }
        let row = row.min(count - 1);
        let (f, m) = match self.row_ref(row) {
            RowRef::Item(f, m) => (f, m),
            RowRef::Header(f) if upward && row > 0 => match self.row_ref(row - 1) {
                RowRef::Item(f, m) => (f, m),
                RowRef::Header(_) => (f, 0),
            },
            RowRef::Header(f) => (f.min(self.files.len() - 1), 0),
        };
        self.sel_file = f;
        self.sel_match = m;
        self.sticky = None; // the user's choice wins over the previous search's selection
    }

    fn move_rows(&mut self, delta: isize) {
        let row = self.sel_row() as isize + delta;
        self.set_row(row.max(0) as usize, delta < 0);
    }

    /// Path shown in the list: relative to its repository when grouped and the repository
    /// lies below the search root, otherwise relative to the search root.
    pub fn display_path(&self, f: &FileResult) -> String {
        if self.grouped
            && *f.repo != *self.search_root
            && f.repo.starts_with(&self.search_root)
            && let Ok(p) = self.search_root.join(&f.rel).strip_prefix(&f.repo)
        {
            return p.to_string_lossy().into_owned();
        }
        f.rel.to_string_lossy().into_owned()
    }

    /// Header text for a repository group.
    pub fn repo_label(&self, repo: &std::path::Path) -> String {
        match repo.strip_prefix(&self.search_root) {
            Ok(p) if !p.as_os_str().is_empty() => p.to_string_lossy().into_owned(),
            _ => repo.file_name().map_or_else(
                || repo.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            ),
        }
    }

    fn step_match(&mut self, delta: isize) {
        if let Some(f) = self.files.get(self.sel_file) {
            let n = f.matches.len() as isize;
            self.sel_match = (self.sel_match as isize + delta).rem_euclid(n.max(1)) as usize;
            self.sticky = None;
        }
    }

    pub fn selected(&self) -> Option<(&FileResult, &Occurrence)> {
        let f = self.files.get(self.sel_file)?;
        Some((f, f.matches.get(self.sel_match)?))
    }

    fn selected_key(&self) -> Option<OccKey> {
        self.selected()
            .map(|(f, m)| (f.rel.clone(), m.line, m.start))
    }

    // --------------------------------------------------------------- preview

    /// Loads the selected file into the preview and re-centres on a newly selected occurrence.
    /// `width` is the preview's inner width including the gutter.
    pub fn sync_preview(&mut self, height: usize, width: usize) {
        let Some(key) = self.selected_key() else {
            self.preview = None;
            self.synced = None;
            return;
        };
        let abs = self.search_root.join(&key.0);
        let reload = self
            .preview
            .as_ref()
            .is_none_or(|p| p.path != abs || p.theme_name() != self.cfg.theme);
        if reload {
            self.preview = Some(Preview::load(&abs, &self.cfg.theme));
        }
        let Some(p) = &self.preview else { return };
        self.preview_text_w = width.saturating_sub(p.gutter_digits() + 3).max(1);
        if self.synced.as_ref() != Some(&key) {
            self.recenter(height, (key.1 as usize).saturating_sub(1), key.2);
            self.synced = Some(key);
        }
    }

    /// Puts the occurrence at (line, byte) in the middle of the preview.
    fn recenter(&mut self, height: usize, line: usize, byte: usize) {
        let Some(p) = &self.preview else { return };
        let mut up = height / 2;
        if !self.cfg.wrap {
            self.preview_top = line.saturating_sub(up);
            self.preview_sub = 0;
            return;
        }
        let w = self.preview_text_w;
        let row = p.row_of(line, byte, w);
        if row >= up {
            (self.preview_top, self.preview_sub) = (line, row - up);
            return;
        }
        up -= row;
        (self.preview_top, self.preview_sub) = (line, 0);
        let mut i = line;
        while up > 0 && i > 0 {
            i -= 1;
            let rows = p.rows(i, w);
            if rows > up {
                (self.preview_top, self.preview_sub) = (i, rows - up);
                up = 0;
            } else {
                up -= rows;
                (self.preview_top, self.preview_sub) = (i, 0);
            }
        }
    }

    /// Scrolls the preview by visual rows (wrap mode) or source lines.
    fn scroll_preview(&mut self, delta: isize) {
        let Some(p) = &self.preview else { return };
        let last = p.lines.len().saturating_sub(1);
        if !self.cfg.wrap {
            self.preview_top = (self.preview_top as isize + delta).clamp(0, last as isize) as usize;
            self.preview_sub = 0;
            return;
        }
        let w = self.preview_text_w;
        for _ in 0..delta.unsigned_abs() {
            if delta > 0 {
                if self.preview_sub + 1 < p.rows(self.preview_top, w) {
                    self.preview_sub += 1;
                } else if self.preview_top < last {
                    self.preview_top += 1;
                    self.preview_sub = 0;
                } else {
                    break;
                }
            } else if self.preview_sub > 0 {
                self.preview_sub -= 1;
            } else if self.preview_top > 0 {
                self.preview_top -= 1;
                self.preview_sub = p.rows(self.preview_top, w) - 1;
            } else {
                break;
            }
        }
    }

    // ----------------------------------------------------------------- input

    pub fn on_key(&mut self, key: KeyEvent) {
        self.message = None;
        match self.popup {
            Popup::None => self.key_main(key),
            Popup::Types(_) => self.key_types(key),
            Popup::Settings(_) => self.key_settings(key),
            Popup::Help => self.popup = Popup::None,
        }
    }

    fn key_main(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let page = self.areas.list.height.saturating_sub(2).max(1) as isize;
        let preview_page = self.areas.preview.height.saturating_sub(2).max(1) as isize;
        match key.code {
            KeyCode::Esc => self.quit = true,
            // AltGr arrives as Ctrl+Alt on Windows: treat it as a normal character.
            KeyCode::Char(c) if ctrl == alt => self.insert_char(c),
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('r') if ctrl => {
                let mode = if self.folder.mode == Mode::Literal {
                    Mode::Regex
                } else {
                    Mode::Literal
                };
                self.update_folder(|f| f.mode = mode);
            }
            KeyCode::Char('t') if ctrl => self.open_types(),
            KeyCode::Char('o') if ctrl => {
                self.popup = Popup::Settings(SettingsState {
                    cursor: 0,
                    editing: None,
                })
            }
            KeyCode::Char('n') if ctrl => self.step_match(1),
            KeyCode::Char('p') if ctrl => self.step_match(-1),
            KeyCode::Char('l') if ctrl => self.toggle_list_mode(),
            KeyCode::Char('f') if ctrl => self.toggle_scope(),
            KeyCode::Char('u') if ctrl => {
                self.query.clear();
                self.cursor = 0;
                self.query_changed();
            }
            KeyCode::Char('w') | KeyCode::Char('W') if alt => {
                self.toggle_wrap();
                self.save_config();
            }
            KeyCode::Char('p') | KeyCode::Char('P') if alt => {
                self.show_preview = !self.show_preview
            }
            KeyCode::Char('c') | KeyCode::Char('C') if alt => self.cycle_case(),
            KeyCode::Left if alt => self.nudge_split(-(self.cfg.resize_step.max(1) as i32)),
            KeyCode::Right if alt => self.nudge_split(self.cfg.resize_step.max(1) as i32),
            KeyCode::Up if alt => self.recall_history(true),
            KeyCode::Down if alt => self.recall_history(false),
            // Ctrl+Backspace arrives as Ctrl+H, Ctrl+W (VS Code terminal) or Ctrl+_ (mintty), depending on the terminal.
            KeyCode::Char('w' | 'h' | '_' | '7') if ctrl => self.delete_word(),
            KeyCode::Backspace if ctrl || alt => self.delete_word(),
            KeyCode::Backspace => {
                if let Some(c) = self.query[..self.cursor].chars().next_back() {
                    self.cursor -= c.len_utf8();
                    self.query.remove(self.cursor);
                    self.query_changed();
                }
            }
            // Alt+D / Alt+B / Alt+F: what some terminals (e.g. VS Code's) send for Ctrl+Delete / Ctrl+← / Ctrl+→.
            KeyCode::Delete if ctrl || alt => self.delete_word_right(),
            KeyCode::Char('d' | 'D') if alt => self.delete_word_right(),
            KeyCode::Left if ctrl => self.cursor = word_part_start(&self.query[..self.cursor]),
            KeyCode::Right if ctrl => self.cursor += word_part_end(&self.query[self.cursor..]),
            KeyCode::Char('b' | 'B') if alt => {
                self.cursor = word_part_start(&self.query[..self.cursor])
            }
            KeyCode::Char('f' | 'F') if alt => {
                self.cursor += word_part_end(&self.query[self.cursor..])
            }
            KeyCode::Delete => {
                if self.cursor < self.query.len() {
                    self.query.remove(self.cursor);
                    self.query_changed();
                }
            }
            KeyCode::Left => {
                if let Some(c) = self.query[..self.cursor].chars().next_back() {
                    self.cursor -= c.len_utf8();
                }
            }
            KeyCode::Right => {
                if let Some(c) = self.query[self.cursor..].chars().next() {
                    self.cursor += c.len_utf8();
                }
            }
            KeyCode::Up if ctrl => self.scroll_preview(-1),
            KeyCode::Down if ctrl => self.scroll_preview(1),
            KeyCode::PageUp if ctrl => self.scroll_preview(-preview_page),
            KeyCode::PageDown if ctrl => self.scroll_preview(preview_page),
            KeyCode::Up => self.move_rows(-1),
            KeyCode::Down => self.move_rows(1),
            KeyCode::PageUp => self.move_rows(-page),
            KeyCode::PageDown => self.move_rows(page),
            KeyCode::Home if ctrl => self.set_row(0, false),
            KeyCode::End if ctrl => self.set_row(usize::MAX, false),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.query.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.query.len(),
            KeyCode::Enter => self.open_editor(),
            KeyCode::F(1) => self.popup = Popup::Help,
            _ => {}
        }
    }

    fn insert_char(&mut self, c: char) {
        self.query.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.query_changed();
    }

    fn delete_word_right(&mut self) {
        let end = self.cursor + word_part_end(&self.query[self.cursor..]);
        if end > self.cursor {
            self.query.replace_range(self.cursor..end, "");
            self.query_changed();
        }
    }

    fn delete_word(&mut self) {
        let start = word_part_start(&self.query[..self.cursor]);
        if start < self.cursor {
            self.query.replace_range(start..self.cursor, "");
            self.cursor = start;
            self.query_changed();
        }
    }

    fn toggle_list_mode(&mut self) {
        self.cfg.list_mode = match self.cfg.list_mode {
            ListMode::File => ListMode::Match,
            ListMode::Match => ListMode::File,
        };
        self.offsets_dirty = true;
        self.cfg_dirty = true;
        self.save_config();
    }

    fn toggle_scope(&mut self) {
        self.cfg.scope = match self.cfg.scope {
            Scope::Line => Scope::File,
            Scope::File => Scope::Line,
        };
        self.cfg_dirty = true;
        self.save_config();
        if crate::expr::parse(&self.query, self.folder.mode).is_ok_and(|e| e.is_some()) {
            self.start_search();
        } else {
            self.message = Some(format!(
                "AND / NOT now apply to the same {}",
                self.scope_name()
            ));
        }
    }

    pub fn scope_name(&self) -> &'static str {
        match self.cfg.scope {
            Scope::Line => "line",
            Scope::File => "file",
        }
    }

    fn toggle_wrap(&mut self) {
        self.cfg.wrap = !self.cfg.wrap;
        self.cfg_dirty = true;
        self.synced = None; // re-centre with the new layout
    }

    /// What the editor is opened with for the selected occurrence:
    /// (folder = the file's repository, file, line, UTF-16 column).
    pub fn editor_target(&self) -> Option<(PathBuf, PathBuf, u64, usize)> {
        let (file, m) = self.selected()?;
        Some((
            file.repo.to_path_buf(),
            self.search_root.join(&file.rel),
            m.line,
            m.col,
        ))
    }

    fn open_editor(&mut self) {
        let Some((root, abs, line, col)) = self.editor_target() else {
            return;
        };
        let opened = crate::editor::open(&self.cfg.editor_command, &root, &abs, line, col);
        if opened.is_ok() {
            self.record_history();
        }
        match opened {
            Ok(()) if self.cfg.quit_after_open => self.quit = true,
            Ok(()) => self.message = Some(format!("opened {}:{line}:{col}", abs.display())),
            Err(e) => self.message = Some(e),
        }
    }

    pub fn on_mouse(&mut self, ev: MouseEvent) {
        if !matches!(self.popup, Popup::None) {
            self.split_hover = false;
            self.split_drag = false;
            self.scroll_drag = false;
            return;
        }
        let pos = Position::new(ev.column, ev.row);
        let on_handle = self.on_split_handle(pos);
        let in_list = self.areas.list.contains(pos);
        let in_preview = self.areas.preview.contains(pos);
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) if on_handle => {
                let now = Instant::now();
                if self
                    .last_split_click
                    .is_some_and(|t| now - t < DOUBLE_CLICK)
                {
                    self.split = SPLIT_DEFAULT;
                    self.last_split_click = None;
                } else {
                    self.last_split_click = Some(now);
                    self.split_drag = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.split_drag => {
                let main = self.areas.main;
                // Put the left pane's right border under the pointer.
                let left = (ev.column.saturating_sub(main.x) as u32 + 1).min(main.width as u32);
                self.split = (left * 1000 / main.width.max(1) as u32) as u16;
            }
            MouseEventKind::Up(MouseButton::Left) if self.split_drag => self.split_drag = false,
            MouseEventKind::Down(MouseButton::Left) if self.on_scrollbar(pos) => {
                self.scroll_drag = true;
                self.jump_preview(ev.row);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.scroll_drag => {
                self.jump_preview(ev.row)
            }
            MouseEventKind::Up(MouseButton::Left) if self.scroll_drag => self.scroll_drag = false,
            MouseEventKind::ScrollDown if in_list => self.move_rows(1),
            MouseEventKind::ScrollUp if in_list => self.move_rows(-1),
            MouseEventKind::ScrollDown if in_preview => self.scroll_preview(3),
            MouseEventKind::ScrollUp if in_preview => self.scroll_preview(-3),
            MouseEventKind::Down(MouseButton::Left) if in_list && ev.row > self.areas.list.y => {
                // Inner area starts one cell inside the border.
                let row = self.list_offset + (ev.row - self.areas.list.y - 1) as usize;
                if row < self.row_count() {
                    self.set_row(row, false);
                }
            }
            _ => {}
        }
        self.split_hover = self.split_drag || on_handle;
    }

    // -------------------------------------------------------------- settings

    /// Changes per-folder settings: applied to the effective settings and to the persisted
    /// ones, so run-only CLI overrides of *other* fields are never saved.
    fn update_folder(&mut self, change: impl Fn(&mut FolderSettings)) {
        change(&mut self.folder);
        change(&mut self.saved_folder);
        self.cfg
            .folders
            .insert(self.folder_key.clone(), self.saved_folder.clone());
        self.folder_saved = true;
        self.cfg_dirty = true;
        self.save_config();
        self.start_search();
    }

    /// Writes the config if it changed and the file may be written.
    fn save_config(&mut self) {
        if !self.cfg_dirty {
            return;
        }
        if !self.store.writable {
            self.message = Some(
                "config file is invalid: changes are not saved (Ctrl+O → Config file to overwrite)"
                    .into(),
            );
            return;
        }
        let Some(path) = &self.store.path else {
            self.cfg_dirty = false;
            return;
        };
        match self.cfg.save_to(path) {
            Ok(()) => self.cfg_dirty = false,
            Err(e) => self.message = Some(format!("cannot save config: {e}")),
        }
    }

    fn open_types(&mut self) {
        self.popup = Popup::Types(TypePicker {
            all: search::type_definitions(&self.cfg.custom_types),
            filter: String::new(),
            selected: self.folder.types.iter().cloned().collect(),
            cursor: 0,
            offset: 0,
        });
    }

    fn key_types(&mut self, key: KeyEvent) {
        let Popup::Types(p) = &mut self.popup else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let visible = p.visible();
        let rows = p.rows();
        let on_proposal = p.cursor == visible.len() && rows > visible.len();
        if on_proposal && matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
            self.create_proposed_type();
            if key.code == KeyCode::Char(' ') {
                return;
            }
        }
        let Popup::Types(p) = &mut self.popup else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.popup = Popup::None,
            KeyCode::Enter => {
                let types: Vec<String> = p.selected.iter().cloned().collect();
                self.popup = Popup::None;
                if types != self.folder.types {
                    self.update_folder(|f| f.types = types.clone());
                }
            }
            KeyCode::Up => p.cursor = p.cursor.saturating_sub(1),
            KeyCode::Down => p.cursor = (p.cursor + 1).min(rows.saturating_sub(1)),
            KeyCode::PageUp => p.cursor = p.cursor.saturating_sub(10),
            KeyCode::PageDown => p.cursor = (p.cursor + 10).min(rows.saturating_sub(1)),
            KeyCode::Char('a') if ctrl && !alt => p.selected.clear(),
            KeyCode::Char(' ') => {
                if let Some(&i) = visible.get(p.cursor) {
                    let name = p.all[i].0.clone();
                    if !p.selected.remove(&name) {
                        p.selected.insert(name);
                    }
                }
            }
            KeyCode::Char(c) if ctrl == alt => {
                p.filter.push(c.to_ascii_lowercase());
                p.cursor = 0;
                p.offset = 0;
            }
            KeyCode::Backspace => {
                p.filter.pop();
                p.cursor = 0;
                p.offset = 0;
            }
            _ => {}
        }
    }

    /// Saves the type the picker offers for its filter to `[custom_types]` and selects it.
    /// The filter is cleared, so the list shows the new type among the others.
    fn create_proposed_type(&mut self) {
        let Popup::Types(p) = &self.popup else { return };
        let Some((name, glob)) = p.proposal() else {
            return;
        };
        self.cfg.custom_types.insert(name.clone(), vec![glob]);
        self.cfg_dirty = true;
        self.save_config();
        let all = search::type_definitions(&self.cfg.custom_types);
        let Popup::Types(p) = &mut self.popup else {
            return;
        };
        p.all = all;
        p.selected.insert(name.clone());
        p.filter.clear();
        p.cursor = p
            .visible()
            .iter()
            .position(|&i| p.all[i].0 == name)
            .unwrap_or(0);
        p.offset = 0;
    }

    pub fn setting_value(&self, i: usize) -> String {
        let on_off = |b: bool| if b { "on" } else { "off" }.to_string();
        match i {
            item::MODE => match self.folder.mode {
                Mode::Literal => "literal".into(),
                Mode::Regex => "regex".into(),
            },
            item::CASE => match self.cfg.case {
                Case::Smart => "smart".into(),
                Case::Sensitive => "sensitive".into(),
                Case::Insensitive => "insensitive".into(),
            },
            item::HIDDEN => on_off(self.folder.hidden),
            item::IGNORED => on_off(self.folder.no_ignore),
            item::SCOPE => self.scope_name().into(),
            item::LIST => match self.cfg.list_mode {
                ListMode::File => "per file".into(),
                ListMode::Match => "per match".into(),
            },
            item::GROUP => on_off(self.cfg.group_by_repo),
            item::WRAP => on_off(self.cfg.wrap),
            item::AFTER_OPEN => if self.cfg.quit_after_open {
                "quit"
            } else {
                "stay open"
            }
            .into(),
            item::MAX_SIZE => self.cfg.max_file_size_mb.to_string(),
            item::SKIP_EXT => self.cfg.skip_extensions.join(", "),
            item::MEMORY => self.cfg.memory_cache_mb.to_string(),
            item::MAX_FILES => self.cfg.max_files.to_string(),
            item::MIN_QUERY => self.cfg.min_query_len.to_string(),
            item::RESIZE_STEP => self.cfg.resize_step.to_string(),
            item::HISTORY_SIZE => self.cfg.history_size.to_string(),
            item::CLEAR_HISTORY => if self.history.is_empty() {
                "(empty)"
            } else {
                "press Enter"
            }
            .into(),
            item::THEME => self.cfg.theme.clone(),
            item::EDITOR => self.cfg.editor_command.clone(),
            item::RESET => if self.folder_saved {
                "press Enter"
            } else {
                "(using defaults)"
            }
            .into(),
            item::CONFIG => if self.store.writable {
                "ok"
            } else {
                "INVALID - Enter overwrites it"
            }
            .into(),
            _ => String::new(),
        }
    }

    fn change_setting(&mut self, i: usize, dir: i64) {
        match i {
            item::MODE => {
                let mode = if self.folder.mode == Mode::Literal {
                    Mode::Regex
                } else {
                    Mode::Literal
                };
                self.update_folder(|f| f.mode = mode);
            }
            item::HIDDEN => {
                let v = !self.folder.hidden;
                self.update_folder(|f| f.hidden = v);
            }
            item::IGNORED => {
                let v = !self.folder.no_ignore;
                self.update_folder(|f| f.no_ignore = v);
            }
            item::LIST => self.toggle_list_mode(),
            item::SCOPE => self.toggle_scope(),
            item::RESET => {
                if self.folder_saved {
                    self.cfg.folders.remove(&self.folder_key);
                    self.saved_folder = self.cfg.global_folder_defaults();
                    self.folder = self.saved_folder.clone();
                    self.folder_saved = false;
                    self.cfg_dirty = true;
                    self.save_config();
                    self.start_search();
                }
            }
            item::CLEAR_HISTORY => {
                if !self.history.is_empty() {
                    self.clear_history();
                }
            }
            item::CONFIG => {
                if !self.store.writable {
                    self.store.writable = true;
                    self.cfg_dirty = true;
                    self.save_config();
                    self.message = Some("config file overwritten".into());
                }
            }
            _ => self.change_global(i, dir),
        }
    }

    fn change_global(&mut self, i: usize, dir: i64) {
        match i {
            item::CASE => {
                let all = [Case::Smart, Case::Sensitive, Case::Insensitive];
                let cur = all.iter().position(|c| *c == self.cfg.case).unwrap_or(0) as i64;
                self.cfg.case = all[(cur + dir).rem_euclid(3) as usize];
            }
            item::GROUP => {
                self.cfg.group_by_repo = !self.cfg.group_by_repo;
                self.offsets_dirty = true;
            }
            item::WRAP => self.toggle_wrap(),
            item::AFTER_OPEN => self.cfg.quit_after_open = !self.cfg.quit_after_open,
            item::MAX_SIZE => {
                self.cfg.max_file_size_mb = (self.cfg.max_file_size_mb as i64 + dir).max(1) as u64
            }
            item::MAX_FILES => {
                self.cfg.max_files = (self.cfg.max_files as i64 + dir * 1000).max(100) as usize
            }
            item::MIN_QUERY => {
                self.cfg.min_query_len = (self.cfg.min_query_len as i64 + dir).max(1) as usize
            }
            item::RESIZE_STEP => {
                self.cfg.resize_step = (self.cfg.resize_step as i64 + dir).clamp(1, 200) as u16
            }
            item::HISTORY_SIZE => {
                self.cfg.history_size =
                    (self.cfg.history_size as i64 + dir * 10).clamp(0, 10_000) as usize
            }
            item::THEME => {
                let names = crate::preview::theme_names();
                if names.is_empty() {
                    return;
                }
                let cur = names.iter().position(|n| *n == self.cfg.theme).unwrap_or(0) as i64;
                self.cfg.theme = names[(cur + dir).rem_euclid(names.len() as i64) as usize].clone();
            }
            _ => return,
        }
        self.cfg_dirty = true;
        if matches!(
            i,
            item::CASE | item::MAX_SIZE | item::MAX_FILES | item::MIN_QUERY
        ) {
            self.start_search();
        }
    }

    fn apply_edit(&mut self, i: usize, text: &str) {
        let text = text.trim();
        let num = text.parse::<u64>();
        match (i, num) {
            (item::MAX_SIZE, Ok(n)) if n > 0 => self.cfg.max_file_size_mb = n,
            (item::MAX_FILES, Ok(n)) if n > 0 => self.cfg.max_files = n as usize,
            (item::MEMORY, Ok(n)) => self.cfg.memory_cache_mb = n,
            (item::MIN_QUERY, Ok(n)) if n > 0 => self.cfg.min_query_len = n as usize,
            (item::RESIZE_STEP, Ok(n)) if (1..=200).contains(&n) => self.cfg.resize_step = n as u16,
            (item::HISTORY_SIZE, Ok(n)) if n <= 10_000 => self.cfg.history_size = n as usize,
            (item::EDITOR, _) if !text.is_empty() => self.cfg.editor_command = text.to_string(),
            (item::SKIP_EXT, _) => {
                let exts: Vec<String> = text
                    .split([',', ' ', ';'])
                    .map(|e| {
                        e.trim()
                            .trim_start_matches("*.")
                            .trim_start_matches('.')
                            .to_lowercase()
                    })
                    .filter(|e| !e.is_empty())
                    .collect();
                if let Err(e) = search::build_skip(&self.search_root, &exts) {
                    self.message = Some(e);
                    return;
                }
                self.cfg.skip_extensions = exts;
            }
            _ => {
                self.message = Some(format!("invalid value: {text}"));
                return;
            }
        }
        self.cfg_dirty = true;
        if !matches!(i, item::EDITOR | item::RESIZE_STEP | item::HISTORY_SIZE) {
            self.start_search();
        }
    }

    fn key_settings(&mut self, key: KeyEvent) {
        let Popup::Settings(s) = &mut self.popup else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let cursor = s.cursor;
        if let Some(buf) = &mut s.editing {
            match key.code {
                KeyCode::Esc => s.editing = None,
                KeyCode::Enter => {
                    let text = std::mem::take(buf);
                    s.editing = None;
                    self.apply_edit(cursor, &text);
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if ctrl == alt => buf.push(c),
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.popup = Popup::None;
                self.save_config();
            }
            KeyCode::Up => s.cursor = s.cursor.saturating_sub(1),
            KeyCode::Down => s.cursor = (s.cursor + 1).min(SETTINGS.len() - 1),
            KeyCode::Left if !VALUE_SETTINGS.contains(&cursor) => self.change_setting(cursor, -1),
            KeyCode::Right | KeyCode::Char(' ') if !VALUE_SETTINGS.contains(&cursor) => {
                self.change_setting(cursor, 1)
            }
            KeyCode::Enter => match cursor {
                item::MAX_SIZE
                | item::SKIP_EXT
                | item::MEMORY
                | item::MAX_FILES
                | item::MIN_QUERY
                | item::RESIZE_STEP
                | item::HISTORY_SIZE
                | item::EDITOR => {
                    let v = self.setting_value(cursor);
                    if let Popup::Settings(s) = &mut self.popup {
                        s.editing = Some(v);
                    }
                }
                _ => self.change_setting(cursor, 1),
            },
            _ => {}
        }
    }
}

/// Start of the word part that Ctrl+Backspace deletes from the end of `s`:
/// trailing spaces plus one CamelCase / snake_case part, or one run of punctuation.
/// `fooBar` → `foo`, `foo_bar` → `foo_`, `parseHTTP` → `parse`, `HTTPServer` → `HTTP`.
fn word_part_start(s: &str) -> usize {
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut i = chars.len();
    let prev = |i: usize| chars[i - 1].1;
    while i > 0 && prev(i).is_whitespace() {
        i -= 1;
    }
    if i == 0 {
        return 0;
    }
    let c = prev(i);
    let skip = |i: &mut usize, f: &dyn Fn(char) -> bool| {
        while *i > 0 && f(prev(*i)) {
            *i -= 1;
        }
    };
    if c.is_numeric() {
        skip(&mut i, &|c| c.is_numeric());
    } else if c.is_lowercase() {
        skip(&mut i, &|c| c.is_lowercase());
        // The capital that starts a CamelCase part belongs to it.
        if i > 0 && prev(i).is_uppercase() {
            i -= 1;
        }
    } else if c.is_uppercase() {
        skip(&mut i, &|c| c.is_uppercase());
    } else if c.is_alphabetic() {
        // Scripts without case: the whole run.
        skip(&mut i, &|c| {
            c.is_alphabetic() && !c.is_lowercase() && !c.is_uppercase()
        });
    } else {
        skip(&mut i, &|c| !c.is_alphanumeric() && !c.is_whitespace());
    }
    chars.get(i).map_or(s.len(), |(b, _)| *b)
}

/// End (byte length) of the word part that Ctrl+→ / Ctrl+Delete moves over from the start of
/// `s`, mirroring `word_part_start`: `getUserName` → `get`, `HTTPServer` → `HTTP`.
fn word_part_end(s: &str) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i == chars.len() {
        return s.len();
    }
    let skip = |i: &mut usize, f: &dyn Fn(char) -> bool| {
        while *i < chars.len() && f(chars[*i]) {
            *i += 1;
        }
    };
    let c = chars[i];
    if c.is_numeric() {
        skip(&mut i, &|c| c.is_numeric());
    } else if c.is_uppercase() {
        let start = i;
        skip(&mut i, &|c| c.is_uppercase());
        if i < chars.len() && chars[i].is_lowercase() {
            if i - start > 1 {
                // `HTTPServer`: the last capital starts the next part.
                i -= 1;
            } else {
                skip(&mut i, &|c| c.is_lowercase());
            }
        }
    } else if c.is_lowercase() {
        skip(&mut i, &|c| c.is_lowercase());
    } else if c.is_alphabetic() {
        skip(&mut i, &|c| {
            c.is_alphabetic() && !c.is_lowercase() && !c.is_uppercase()
        });
    } else {
        skip(&mut i, &|c| !c.is_alphanumeric() && !c.is_whitespace());
    }
    chars[..i].iter().map(|c| c.len_utf8()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_backspace_deletes_one_word_part() {
        let steps = |s: &str| {
            let mut s = s.to_string();
            let mut out = vec![];
            while !s.is_empty() {
                s.truncate(word_part_start(&s));
                out.push(s.clone());
            }
            out
        };
        assert_eq!(steps("getUserName"), ["getUser", "get", ""]);
        assert_eq!(
            steps("max_file_size"),
            ["max_file_", "max_file", "max_", "max", ""]
        );
        assert_eq!(steps("HTTPServer"), ["HTTP", ""]);
        assert_eq!(steps("parseHTTP2"), ["parseHTTP", "parse", ""]);
        assert_eq!(steps("foo(bar) "), ["foo(bar", "foo(", "foo", ""]);
        assert_eq!(steps("a.ÄrgerÜber"), ["a.Ärger", "a.", "a", ""]);
    }

    #[test]
    fn ctrl_right_moves_over_one_word_part() {
        let stops = |s: &str| {
            let mut pos = 0;
            let mut out = vec![];
            while pos < s.len() {
                pos += word_part_end(&s[pos..]);
                out.push(s[..pos].to_string());
            }
            out
        };
        assert_eq!(stops("getUserName"), ["get", "getUser", "getUserName"]);
        assert_eq!(stops("max_file"), ["max", "max_", "max_file"]);
        assert_eq!(
            stops("HTTPServer x2"),
            ["HTTP", "HTTPServer", "HTTPServer x", "HTTPServer x2"]
        );
        assert_eq!(stops("ÄrgerÜber"), ["Ärger", "ÄrgerÜber"]);
    }

    #[test]
    fn ctrl_keys_move_and_delete_by_word_part() {
        let mut app = App::new(
            Config::default(),
            no_store(),
            "/r".into(),
            "/r".into(),
            vec![],
            false,
        );
        app.query = "getUserName".into();
        app.cursor = app.query.len();
        let ctrl = |c| key(c, KeyModifiers::CONTROL);
        app.on_key(ctrl(KeyCode::Left));
        assert_eq!(app.cursor, "getUser".len());
        app.on_key(ctrl(KeyCode::Left));
        app.on_key(ctrl(KeyCode::Delete));
        assert_eq!((app.query.as_str(), app.cursor), ("getName", 3));
        app.on_key(ctrl(KeyCode::Right));
        assert_eq!(app.cursor, "getName".len());
    }
    use crate::search::temp_dir;
    use ratatui::crossterm::event::KeyEvent;
    use std::path::Path;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn app_in(dir: &Path, store: Store, cfg: Config, types: Vec<String>, regex: bool) -> App {
        App::new(
            cfg,
            store,
            dir.to_path_buf(),
            dir.to_path_buf(),
            types,
            regex,
        )
    }

    fn no_store() -> Store {
        Store {
            path: None,
            writable: true,
        }
    }

    fn search(app: &mut App, q: &str) {
        app.query = q.into();
        app.cursor = q.len();
        app.start_search();
        let start = Instant::now();
        while matches!(app.status, Status::Searching) && start.elapsed().as_secs() < 10 {
            app.tick();
        }
    }

    fn file(rel: &str) -> FileResult {
        file_in(Path::new("/repo"), rel)
    }

    fn names(app: &App) -> Vec<String> {
        app.files
            .iter()
            .map(|f| f.rel.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn typing_searches_at_once_when_files_are_in_memory() {
        let dir = temp_dir("instant");
        std::fs::write(dir.join("a.cs"), "class OrderService {}\n").unwrap();
        let typed = |app: &mut App| {
            app.on_key(key(KeyCode::Char('O'), KeyModifiers::NONE));
            app.on_key(key(KeyCode::Char('r'), KeyModifiers::NONE));
            app.tick();
            matches!(app.status, Status::Searching)
        };
        let mut disk = app_in(&dir, no_store(), Config::default(), vec![], false);
        assert!(!typed(&mut disk), "from disk: waits for typing to pause");

        let mut app = app_in(
            &dir,
            no_store(),
            Config::default(),
            vec!["cs".into()],
            false,
        );
        app.ensure_cache();
        let start = Instant::now();
        while !app.cache_ready() {
            assert!(start.elapsed().as_secs() < 10, "cache did not load");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(typed(&mut app), "from memory: the next tick searches");
        while matches!(app.status, Status::Searching) {
            app.tick();
        }
        assert!(app.from_memory);
        assert_eq!(names(&app), ["a.cs"]);
        drop(app);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn longer_literal_query_searches_only_previous_matches() {
        let dir = temp_dir("narrow");
        std::fs::write(dir.join("a.txt"), "OrderService\n").unwrap();
        std::fs::write(dir.join("b.txt"), "OrderSet\n").unwrap();
        std::fs::write(dir.join("c.txt"), "nothing\n").unwrap();
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        search(&mut app, "order");
        assert!(!app.narrowed);
        assert_eq!(names(&app), ["a.txt", "b.txt"]);

        // A file created after the first search: a narrowed search does not see it,
        // which proves only the previous matches are read.
        std::fs::write(dir.join("d.txt"), "OrderService\n").unwrap();
        search(&mut app, "orderserv");
        assert!(app.narrowed);
        assert_eq!(names(&app), ["a.txt"]);

        // Smart case: an uppercase letter makes it case-sensitive, still a subset.
        search(&mut app, "OrderServi");
        assert!(app.narrowed);
        assert_eq!(names(&app), ["a.txt"]);

        // Coming back to the terminal drops the cached results: a full search again.
        app.on_focus_gained();
        search(&mut app, "OrderServic");
        assert!(!app.narrowed);
        assert_eq!(names(&app), ["a.txt", "d.txt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn narrowing_only_when_the_result_set_is_a_superset() {
        let dir = temp_dir("narrow-no");
        std::fs::write(dir.join("a.txt"), "foobar Foo\n").unwrap();
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);

        search(&mut app, "foob");
        search(&mut app, "foo");
        assert!(!app.narrowed, "shorter query");

        search(&mut app, "Foo");
        search(&mut app, "Fob");
        assert!(!app.narrowed, "does not contain the previous text");
        search(&mut app, "Foo");
        search(&mut app, "xFoo");
        assert!(app.narrowed, "extension at the front still contains it");

        search(&mut app, "foo");
        app.folder.hidden = true;
        search(&mut app, "foob");
        assert!(!app.narrowed, "different settings");

        app.folder.hidden = false;
        app.folder.mode = Mode::Regex;
        search(&mut app, "foo");
        search(&mut app, "foob");
        assert!(!app.narrowed, "regex mode");

        app.folder.mode = Mode::Literal;
        app.cfg.case = Case::Sensitive;
        search(&mut app, "Foo");
        search(&mut app, "fooFoo");
        assert!(app.narrowed, "contains the previous text exactly");
        search(&mut app, "foo");
        search(&mut app, "Foob");
        assert!(
            !app.narrowed,
            "case-sensitive: different case is not a subset"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn limited_search_is_not_used_for_narrowing() {
        let dir = temp_dir("narrow-limit");
        for i in 0..5 {
            std::fs::write(dir.join(format!("{i}.txt")), "foobar\n").unwrap();
        }
        let cfg = Config {
            max_files: 2,
            ..Default::default()
        };
        let mut app = app_in(&dir, no_store(), cfg, vec![], false);
        search(&mut app, "foo");
        assert!(matches!(
            app.status,
            Status::Done {
                limit_reached: true,
                ..
            }
        ));
        search(&mut app, "foob");
        assert!(!app.narrowed);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skip_list_applies_only_to_all_types() {
        let dir = temp_dir("skip-app");
        std::fs::write(dir.join("a.txt"), "foo\n").unwrap();
        std::fs::write(dir.join("b.dat"), "foo\n").unwrap();
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        search(&mut app, "foo");
        assert_eq!(names(&app), ["a.txt"], ".dat is on the default skip list");

        // With a custom type covering .dat selected, the skip list does not interfere.
        app.cfg
            .custom_types
            .insert("data".into(), vec!["*.dat".into()]);
        app.folder.types = vec!["data".into()];
        search(&mut app, "foo");
        assert_eq!(names(&app), ["b.dat"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn type_picker_offers_a_new_type_for_an_unknown_extension() {
        let dir = temp_dir("new-type");
        std::fs::write(
            dir.join("a.slnx"),
            "foo
",
        )
        .unwrap();
        std::fs::write(
            dir.join("b.txt"),
            "foo
",
        )
        .unwrap();
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        let types = |app: &mut App, text: &str| {
            app.on_key(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
            for c in text.chars() {
                app.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
            }
        };
        let proposal = |app: &App| match &app.popup {
            Popup::Types(p) => p.proposal(),
            _ => panic!("picker not open"),
        };

        // Known name or a glob some type has: nothing to offer.
        for known in ["props", "*.props", "rust", ".csproj"] {
            types(&mut app, known);
            assert_eq!(proposal(&app), None, "{known}");
            app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        }
        types(&mut app, "a/b");
        assert_eq!(proposal(&app), None, "not an extension");
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));

        types(&mut app, "*.slnx");
        assert_eq!(proposal(&app), Some(("slnx".into(), "*.slnx".into())));
        // No type matches, so the proposal is the only row; Enter adds it and applies.
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.popup, Popup::None));
        assert_eq!(
            app.cfg.custom_types.get("slnx"),
            Some(&vec!["*.slnx".to_string()])
        );
        assert_eq!(app.folder.types, ["slnx"]);
        search(&mut app, "foo");
        assert_eq!(names(&app), ["a.slnx"]);

        // Space adds it and keeps the picker open, with the filter cleared.
        types(&mut app, "abc");
        let rows = match &app.popup {
            Popup::Types(p) => p.rows(),
            _ => unreachable!(),
        };
        for _ in 1..rows {
            app.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        }
        app.on_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
        let Popup::Types(p) = &app.popup else {
            panic!("picker closed")
        };
        assert!(p.filter.is_empty());
        assert!(p.selected.contains("abc") && p.selected.contains("slnx"));
        assert!(app.cfg.custom_types.contains_key("abc"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn file_in(repo: &Path, rel: &str) -> FileResult {
        let m = search::build_matcher("x", Mode::Literal, Case::Smart).unwrap();
        FileResult {
            rel: rel.into(),
            repo: Arc::from(repo),
            matches: search::occurrences(&m, 1, "x"),
            truncated: false,
        }
    }

    #[test]
    fn results_are_grouped_by_repository() {
        let root = PathBuf::from("/git");
        let alpha = root.join("alpha");
        let beta = root.join("beta");
        let mut app = App::new(
            Config::default(),
            no_store(),
            root.clone(),
            root.clone(),
            vec![],
            false,
        );
        let rel = |r: &str, p: &str| Path::new(r).join(p).to_string_lossy().into_owned();
        app.insert_file(file_in(&beta, &rel("beta", "b.cs")));
        app.insert_file(file_in(&alpha, &rel("alpha", "src/a.cs")));
        app.insert_file(file_in(&alpha, &rel("alpha", "z.cs")));

        assert!(app.is_grouped());
        let rows: Vec<RowRef> = (0..app.row_count()).map(|r| app.row_ref(r)).collect();
        use RowRef::{Header, Item};
        assert_eq!(
            rows,
            vec![Header(0), Item(0, 0), Item(1, 0), Header(2), Item(2, 0)]
        );
        assert_eq!(app.repo_label(&alpha), "alpha");
        assert_eq!(
            app.display_path(&app.files[0]),
            Path::new("src/a.cs").to_string_lossy()
        );

        // Navigation never lands on a header.
        app.on_key(key(KeyCode::Home, KeyModifiers::CONTROL));
        assert_eq!(app.sel_row(), 1);
        app.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        app.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            (app.sel_file, app.sel_row()),
            (2, 4),
            "skips the beta header going down"
        );
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!((app.sel_file, app.sel_row()), (1, 2), "skips it going up");
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.sel_row(), 1, "stays on the first item");

        // Enter opens the file's own repository.
        let (folder, abs, ..) = app.editor_target().unwrap();
        assert_eq!(folder, alpha);
        assert_eq!(abs, root.join(rel("alpha", "src/a.cs")));

        // Grouping can be switched off.
        app.cfg.group_by_repo = false;
        app.offsets_dirty = true;
        assert!(!app.is_grouped());
        assert_eq!(app.row_count(), 3);
    }

    #[test]
    fn single_repository_has_no_headers() {
        let mut app = App::new(
            Config::default(),
            no_store(),
            "/r".into(),
            "/r".into(),
            vec![],
            false,
        );
        app.insert_file(file("a.rs"));
        app.insert_file(file("b.rs"));
        assert!(!app.is_grouped());
        assert_eq!(app.row_count(), 2);
        assert_eq!(app.display_path(&app.files[0]), "a.rs");
    }

    #[test]
    fn next_match_selects_the_second_occurrence_on_a_line() {
        let dir = temp_dir("occ");
        std::fs::write(dir.join("a.txt"), "foo foo\n").unwrap();
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        search(&mut app, "foo");
        assert_eq!(app.total_matches, 2);
        assert_eq!(app.editor_target().unwrap().3, 1);
        app.on_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        let (_, _, line, col) = app.editor_target().unwrap();
        assert_eq!((line, col), (1, 5));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_search_cannot_replace_a_validation_error() {
        let dir = temp_dir("stale");
        std::fs::write(dir.join("a.txt"), "foo\n").unwrap();
        let cfg = Config {
            mode: Mode::Regex,
            ..Default::default()
        };
        let mut app = app_in(&dir, no_store(), cfg, vec![], false);
        search(&mut app, "foo");
        assert_eq!(app.files.len(), 1);

        // A new valid search shows rows, then the query becomes an invalid regex.
        app.query = "fo".into();
        app.start_search();
        let old_generation = app.generation;
        let start = Instant::now();
        while app.files.is_empty() && start.elapsed().as_secs() < 10 {
            app.tick();
        }
        app.query = "foo(".into();
        app.start_search();
        assert!(matches!(app.status, Status::Error(_)));
        let shown = app.files.len();
        assert_eq!(shown, 1);

        // Late messages from the old search arrive afterwards.
        app.tx
            .send(Msg::File {
                generation: old_generation,
                file: file("late.txt"),
            })
            .unwrap();
        app.tx
            .send(Msg::Done {
                generation: old_generation,
                elapsed: Duration::ZERO,
                limit_reached: false,
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        app.tick();
        assert!(
            matches!(app.status, Status::Error(_)),
            "error stays visible"
        );
        assert_eq!(app.files.len(), shown, "rows are unchanged");
        assert!(app.files.iter().all(|f| f.rel != Path::new("late.txt")));
        assert!(
            app.matcher.is_some(),
            "matcher of the shown results is kept"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_esc_leaves_malformed_config_untouched() {
        let dir = temp_dir("badcfg");
        let path = dir.join("config.toml");
        let original = b"wrap = [broken\n";
        std::fs::write(&path, original).unwrap();
        let (cfg, store, _) = Config::load_from(Some(path.clone()));
        let mut app = app_in(&dir, store, cfg, vec![], false);

        app.on_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // Even a real change is not written while the file is invalid...
        app.on_key(key(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // ...until the user explicitly overwrites it.
        app.on_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        if let Popup::Settings(s) = &mut app.popup {
            s.cursor = item::CONFIG;
        }
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let (cfg, store, _) = Config::load_from(Some(path.clone()));
        assert!(store.writable);
        assert_eq!(cfg.list_mode, ListMode::Match);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn alt_arrows_move_the_split_by_the_configured_columns() {
        let dir = temp_dir("resize");
        let cfg = Config {
            resize_step: 3,
            ..Config::default()
        };
        let mut app = app_in(
            &dir,
            Store {
                path: None,
                writable: true,
            },
            cfg,
            vec![],
            false,
        );
        for total in [137u16, 200] {
            app.areas.main = Rect::new(0, 0, total, 30);
            let before = app.left_width(total);
            app.on_key(key(KeyCode::Right, KeyModifiers::ALT));
            assert_eq!(app.left_width(total), before + 3, "width {total}");
            app.on_key(key(KeyCode::Left, KeyModifiers::ALT));
            app.on_key(key(KeyCode::Left, KeyModifiers::ALT));
            assert_eq!(app.left_width(total), before - 3, "width {total}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn history_is_recorded_recalled_and_kept_per_repository() {
        let dir = temp_dir("hist");
        std::fs::write(dir.join("a.txt"), "alpha beta\nfoo(1)\n").unwrap();
        let path = dir.join("history.toml");
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        app.use_history(Some(path.clone()));

        // No results: not recorded. Results: recorded once, newest first.
        search(&mut app, "zzz");
        app.record_history();
        search(&mut app, "alpha");
        app.record_history();
        app.folder.mode = Mode::Regex;
        search(&mut app, r"foo\(\d\)");
        app.record_history();
        app.folder.mode = Mode::Literal;
        search(&mut app, "alpha");
        app.record_history();
        let q = |a: &App| {
            a.history
                .iter()
                .map(|e| e.query.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(q(&app), ["alpha", r"foo\(\d\)"]);

        // Browsing: draft is kept, regex mode comes back with the entry, Alt+Down returns to the draft.
        app.query = "bet".into();
        app.cursor = 3;
        let alt = |c| key(c, KeyModifiers::ALT);
        app.on_key(alt(KeyCode::Up));
        assert_eq!(app.query, "alpha");
        app.on_key(alt(KeyCode::Up));
        assert_eq!(
            (app.query.as_str(), app.folder.mode),
            (r"foo\(\d\)", Mode::Regex)
        );
        app.on_key(alt(KeyCode::Up));
        assert_eq!(app.query, r"foo\(\d\)", "stops at the oldest entry");
        assert_eq!(
            app.saved_folder.mode,
            Mode::Literal,
            "recalled mode is not saved for the folder"
        );
        app.on_key(alt(KeyCode::Down));
        app.on_key(alt(KeyCode::Down));
        assert_eq!(
            (app.query.as_str(), app.folder.mode),
            ("bet", Mode::Literal)
        );

        // Typing ends browsing.
        app.on_key(alt(KeyCode::Up));
        app.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.query, "alphax");
        app.on_key(alt(KeyCode::Down));
        assert_eq!(app.query, "alphax");

        // Persisted per repository.
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let mut elsewhere = app_in(&other, no_store(), Config::default(), vec![], false);
        elsewhere.use_history(Some(path.clone()));
        assert!(elsewhere.history.is_empty());
        let mut again = app_in(&dir, no_store(), Config::default(), vec![], false);
        again.use_history(Some(path.clone()));
        assert_eq!(q(&again), ["alpha", r"foo\(\d\)"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn home_end_move_the_text_cursor() {
        let mut app = App::new(
            Config::default(),
            no_store(),
            "/r".into(),
            "/r".into(),
            vec![],
            false,
        );
        for c in "foo".chars() {
            app.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.on_key(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.cursor, 0);
        app.on_key(key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.cursor, 3);
        app.on_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.cursor, 0);
        app.on_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(app.cursor, 3);
    }

    #[test]
    fn unchanged_settings_are_not_written() {
        let dir = temp_dir("cleancfg");
        let path = dir.join("config.toml");
        let mut app = app_in(
            &dir,
            Store {
                path: Some(path.clone()),
                writable: true,
            },
            Config::default(),
            vec![],
            false,
        );
        app.on_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cli_overrides_are_not_persisted() {
        let dir = temp_dir("cli");
        let path = dir.join("config.toml");
        let store = || Store {
            path: Some(path.clone()),
            writable: true,
        };
        let mut app = app_in(&dir, store(), Config::default(), vec!["cs".into()], true);
        assert_eq!(app.folder.mode, Mode::Regex);
        app.on_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        if let Popup::Settings(s) = &mut app.popup {
            s.cursor = item::HIDDEN;
        }
        app.on_key(key(KeyCode::Right, KeyModifiers::NONE));
        assert!(
            app.folder.hidden && app.folder.mode == Mode::Regex,
            "override still active this run"
        );
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));

        // Restart without flags.
        let (cfg, st, _) = Config::load_from(Some(path.clone()));
        assert!(st.writable);
        let app = app_in(&dir, store(), cfg, vec![], false);
        assert!(app.folder.hidden, "explicit change is remembered");
        assert_eq!(app.folder.mode, Mode::Literal, "--regex is not");
        assert!(app.folder.types.is_empty(), "-t is not");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn streaming_results_keep_the_selected_occurrence() {
        let dir = temp_dir("stream");
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        app.insert_file(file("z.rs"));
        app.insert_file(file("a.rs"));
        assert_eq!(app.selected().unwrap().0.rel, Path::new("z.rs"));
        app.insert_file(file("b.rs"));
        assert_eq!(app.selected().unwrap().0.rel, Path::new("z.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn user_selection_beats_previous_search_selection() {
        let dir = temp_dir("sticky");
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        app.sticky = Some((PathBuf::from("m.rs"), 1, 0));
        app.insert_file(file("a.rs"));
        app.insert_file(file("b.rs"));
        app.on_key(key(KeyCode::Down, KeyModifiers::NONE)); // user picks b.rs
        app.insert_file(file("m.rs"));
        assert_eq!(app.selected().unwrap().0.rel, Path::new("b.rs"));

        // Without user input, the previous selection is restored when it arrives.
        let mut app = app_in(&dir, no_store(), Config::default(), vec![], false);
        app.sticky = Some((PathBuf::from("m.rs"), 1, 0));
        app.insert_file(file("a.rs"));
        app.insert_file(file("m.rs"));
        assert_eq!(app.selected().unwrap().0.rel, Path::new("m.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wrapped_long_line_is_scrollable_to_its_middle() {
        let dir = temp_dir("wrap");
        let long = format!("{}needle{}", "a".repeat(300), "b".repeat(300));
        std::fs::write(dir.join("long.txt"), format!("first\n{long}\nlast\n")).unwrap();
        let cfg = Config {
            wrap: true,
            ..Default::default()
        };
        let mut app = app_in(&dir, no_store(), cfg, vec![], false);
        search(&mut app, "needle");
        // Text column of 20 cells, 6 rows high: the line needs 31 rows.
        app.sync_preview(6, 20 + 3 + 3);
        assert_eq!(app.preview_text_w, 20);
        assert_eq!(app.preview_top, 1);
        assert_eq!(
            app.preview_sub,
            300 / 20 - 3,
            "match row is centred inside the long line"
        );
        let before = app.preview_sub;
        app.scroll_preview(5);
        assert_eq!((app.preview_top, app.preview_sub), (1, before + 5));
        app.scroll_preview(100);
        assert_eq!(
            (app.preview_top, app.preview_sub),
            (2, 0),
            "stops at the last line"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
