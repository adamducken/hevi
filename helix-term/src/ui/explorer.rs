//! Docked Snacks.nvim-style file explorer sidebar for Hevi.
//!
//! Renders on the left (or right) side alongside the editor splits with:
//! - Rounded "Explorer" fuzzy filter input box (`>` prompt + `N/M` match count)
//! - Box-drawing file tree with Nerd Font icons & left accent bar on active row
//! - Multi-select (`<Tab>`) and Visual mode (`v` / `V`)
//! - File operations: move (`m`), copy (`c`), rename (`r`), add (`a`), delete/trash (`d`),
//!   persistent yank/paste register (`y` / `p`), open with system app (`o`), refresh (`u`)
//! - Git status indicators + directory aggregation + `]g` / `[g` navigation
//! - LSP diagnostic indicators + directory aggregation + `]d`/`[d`, `]e`/`[e`, `]w`/`[w`
//! - Quick actions: `<space>/` grep in dir, `<C-t>` terminal, `<C-c>` cd, `P` live preview

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use helix_core::{
    diagnostic::Severity,
    fuzzy::MATCHER,
    syntax::Loader as SyntaxLoader,
    text_annotations::TextAnnotations,
    unicode::width::UnicodeWidthStr,
    Position, Uri,
};
use helix_stdx::path::canonicalize;
use helix_view::{
    editor::{Action, ExplorerPosition, SnacksExplorerConfig},
    graphics::{Color, CursorKind, Modifier, Rect, Style},
    input::{KeyEvent, MouseButton, MouseEvent, MouseEventKind},
    keyboard::{KeyCode, KeyModifiers},
    view::ViewPosition,
    Document, Editor, Theme,
};
use ignore::WalkBuilder;
use nucleo::{
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
    Utf32Str,
};
use tui::{
    buffer::Buffer as Surface,
    widgets::{Block, BorderType, Borders, Widget},
};

use crate::{
    compositor::{Callback, Compositor, Context, Event, EventResult},
    ui::{
        self,
        document::render_document,
        explorer_watch::{self, ExplorerWatcher, WatchBatch, WatchSpec},
        icons,
        text_decorations::DecorationManager,
        EditorView, Popup, Prompt, PromptEvent, Text,
    },
};

/// Git status for a single file or aggregated over a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GitStatus {
    Ignored = 0,
    Untracked = 1,
    Added = 2,
    Staged = 3,
    Renamed = 4,
    Modified = 5,
    Deleted = 6,
    Conflict = 7,
}

impl GitStatus {
    fn badge(self, icons: bool) -> &'static str {
        if icons {
            // Matches `snacks.nvim` picker `icons.git`
            match self {
                Self::Ignored => "",
                Self::Untracked => "?",
                Self::Added => "",
                Self::Staged => "●",
                Self::Renamed => "",
                Self::Modified => "○",
                Self::Deleted => "",
                Self::Conflict => "",
            }
        } else {
            match self {
                Self::Ignored => "!",
                Self::Untracked => "?",
                Self::Added => "A",
                Self::Staged => "S",
                Self::Renamed => "R",
                Self::Modified => "M",
                Self::Deleted => "D",
                Self::Conflict => "U",
            }
        }
    }

    fn style(self, theme: &Theme) -> Style {
        match self {
            Self::Ignored => theme
                .try_get("ui.linenr")
                .unwrap_or_else(|| Style::default().fg(Color::Gray)),
            Self::Untracked | Self::Added => theme
                .try_get("diff.plus")
                .unwrap_or_else(|| Style::default().fg(Color::Green)),
            Self::Staged => theme
                .try_get("hint")
                .or_else(|| theme.try_get("diff.plus"))
                .unwrap_or_else(|| Style::default().fg(Color::Cyan)),
            Self::Modified | Self::Renamed => theme
                .try_get("warning")
                .or_else(|| theme.try_get("diff.delta"))
                .unwrap_or_else(|| Style::default().fg(Color::Yellow)),
            Self::Deleted => theme
                .try_get("diff.minus")
                .unwrap_or_else(|| Style::default().fg(Color::Red)),
            Self::Conflict => theme
                .try_get("error")
                .unwrap_or_else(|| Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)),
        }
    }
}

/// A flattened visible row in the explorer tree.
#[derive(Debug, Clone)]
pub struct ExplorerEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub is_root: bool,
    pub is_expanded: bool,
    pub is_ignored: bool,
    pub depth: usize,
    /// For each ancestor level `0..depth`, true if that ancestor has more siblings below.
    pub ancestor_has_next: Vec<bool>,
    /// True if this entry is the last sibling within its parent directory.
    pub is_last_sibling: bool,
}

/// Cached syntax-highlighted preview for `P` preview toggle.
enum ExplorerPreview {
    Document(Box<Document>),
    Directory(Vec<(PathBuf, String, bool)>),
    Binary,
    LargeFile,
    Error(String),
}

/// Pending multi-key sequence inside the explorer (`g`, `]`, `[`, ` `, `<C-w>`, `y`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingPrefix {
    G,
    NextBracket,
    PrevBracket,
    Leader,
    Window,
    /// Pending `y` waiting for `yy` (copy full path), `yr` (relative path), `yn` (name),
    /// or falling through to single-`y` explorer register yank.
    Y(Vec<PathBuf>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathCopyMode {
    Absolute,
    Relative,
    Name,
}

pub struct SnacksExplorer {
    open: bool,
    root: PathBuf,
    /// Expanded directories (canonical paths).
    expanded: HashSet<PathBuf>,
    /// All currently displayed rows (including root row 0 when unfiltered).
    entries: Vec<ExplorerEntry>,
    /// Total count of unfiltered entries (for `filtered/total` display).
    total_count: usize,
    /// Cursor index into `entries`.
    cursor: usize,
    /// Vertical scroll offset (first visible index in `entries`).
    scroll: usize,
    /// Multi-selected paths via `<Tab>`.
    selected: HashSet<PathBuf>,
    /// Visual selection anchor index (`v` / `V`), if visual mode is active.
    visual_anchor: Option<usize>,
    /// Whether the top filter input box currently has typing focus (`/` or `i`).
    input_focused: bool,
    /// Tracks consecutive `'j'` keystrokes in filter input so `jj` exits back to list navigation.
    input_last_j: bool,
    /// Remembers highlighted path prior to entering filter input so aborting with `jj` restores cursor.
    pre_input_path: Option<PathBuf>,
    /// Current filter query text in the top rounded box.
    filter_query: String,
    /// Toggle states initialized from `config.explorer`.
    show_hidden: bool,
    show_ignored: bool,
    /// Preview pane toggle (`P`).
    show_preview: bool,
    /// Cached preview `(path, preview)`.
    preview_cache: Option<(PathBuf, ExplorerPreview)>,
    /// Pending prefix key (`g`, `]`, `[`, ` `, `<C-w>`).
    pending: Option<PendingPrefix>,
    /// Git status per file + aggregated for parent directories.
    git_statuses: HashMap<PathBuf, GitStatus>,
    /// Set of ignored paths reported by git (used to dim entries when `show_ignored` is true).
    git_ignored: HashSet<PathBuf>,
    /// Highest diagnostic severity per file + aggregated for parent directories.
    diag_severities: HashMap<PathBuf, Severity>,
    /// Last rendered outer area (for mouse hit testing).
    last_area: Rect,
    /// Last rendered list area (for mouse hit testing and scroll height).
    last_list_area: Rect,
    /// Last rendered input box area (for mouse hit testing).
    last_input_area: Rect,
    /// Whether the explorer needs its tree/git state initialized from config.
    initialized: bool,
    /// Low-overhead OS-native filesystem watcher for open directories and `.git` metadata.
    watcher: ExplorerWatcher,
}

impl Default for SnacksExplorer {
    fn default() -> Self {
        Self::new()
    }
}

impl SnacksExplorer {
    pub fn new() -> Self {
        let root = canonicalize(helix_stdx::env::current_working_dir());
        Self {
            open: false,
            root,
            expanded: HashSet::new(),
            entries: Vec::new(),
            total_count: 0,
            cursor: 0,
            scroll: 0,
            selected: HashSet::new(),
            visual_anchor: None,
            input_focused: false,
            input_last_j: false,
            pre_input_path: None,
            filter_query: String::new(),
            show_hidden: false,
            show_ignored: false,
            show_preview: false,
            preview_cache: None,
            pending: None,
            git_statuses: HashMap::new(),
            git_ignored: HashSet::new(),
            diag_severities: HashMap::new(),
            last_area: Rect::default(),
            last_list_area: Rect::default(),
            last_input_area: Rect::default(),
            initialized: false,
            watcher: ExplorerWatcher::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn is_input_focused(&self) -> bool {
        self.input_focused
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn last_area(&self) -> Rect {
        self.last_area
    }

    /// Open explorer at optional `root` directory and refresh tree/git/diagnostics.
    pub fn open(&mut self, editor: &Editor, root: Option<PathBuf>) {
        if !self.initialized {
            let cfg = &editor.config().explorer;
            self.show_hidden = cfg.hidden;
            self.show_ignored = cfg.ignored;
            self.initialized = true;
        }
        if let Some(dir) = root {
            let canon = canonicalize(dir);
            if canon.is_dir() && canon != self.root {
                self.root = canon;
                self.expanded.clear();
                self.selected.clear();
                self.visual_anchor = None;
                self.filter_query.clear();
            }
        }
        self.open = true;
        self.input_focused = false;
        self.input_last_j = false;
        self.pre_input_path = None;
        self.pending = None;
        self.refresh(editor);
        // Move cursor to first child if root is row 0 and has children
        if self.cursor == 0 && self.entries.len() > 1 {
            self.cursor = 1;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.input_focused = false;
        self.input_last_j = false;
        self.pre_input_path = None;
        self.visual_anchor = None;
        self.pending = None;
        self.show_preview = false;
        self.watcher.clear();
    }

    /// Reveal a file path in the tree, expanding ancestor directories as needed.
    pub fn reveal(&mut self, editor: &Editor, path: &Path) {
        let target = canonicalize(path);
        if !self.initialized {
            let cfg = &editor.config().explorer;
            self.show_hidden = cfg.hidden;
            self.show_ignored = cfg.ignored;
            self.initialized = true;
        }

        // If the target isn't under current root, re-root to its parent directory (or workspace root).
        if !target.starts_with(&self.root) {
            if let Some(parent) = target.parent() {
                self.root = parent.to_path_buf();
                self.expanded.clear();
            }
        }

        // Expand every ancestor directory between root and target
        let mut cur = target.parent();
        while let Some(dir) = cur {
            if dir == self.root {
                break;
            }
            if dir.starts_with(&self.root) {
                self.expanded.insert(dir.to_path_buf());
            } else {
                break;
            }
            cur = dir.parent();
        }

        // If target itself is hidden, make sure hidden files are shown so it's visible
        if let Some(name) = target.file_name().and_then(|n| n.to_str()) {
            if name.starts_with('.') {
                self.show_hidden = true;
            }
        }

        self.filter_query.clear();
        self.open = true;
        self.refresh(editor);

        if let Some(idx) = self.entries.iter().position(|e| e.path == target) {
            self.cursor = idx;
            self.ensure_cursor_visible();
        }
    }

    /// Gently follow active buffer without stealing focus or clearing filters.
    pub fn follow_file(&mut self, editor: &Editor, path: &Path) {
        if !self.open || !self.filter_query.is_empty() {
            return;
        }
        let target = canonicalize(path);
        if !target.starts_with(&self.root) {
            return;
        }
        let mut expanded_any = false;
        let mut cur = target.parent();
        while let Some(dir) = cur {
            if dir == self.root {
                break;
            }
            if dir.starts_with(&self.root) {
                expanded_any |= self.expanded.insert(dir.to_path_buf());
            } else {
                break;
            }
            cur = dir.parent();
        }
        if expanded_any {
            self.rebuild_entries(editor);
        }
        if let Some(idx) = self.entries.iter().position(|e| e.path == target) {
            self.cursor = idx;
            self.ensure_cursor_visible();
        }
    }

    /// Full refresh of git status, diagnostics, and directory entries.
    pub fn refresh(&mut self, editor: &Editor) {
        let prev_path = self.current_entry().map(|e| e.path.clone());
        let cfg = &editor.config().explorer;

        if cfg.git_status {
            self.refresh_git_status();
        } else {
            self.git_statuses.clear();
            self.git_ignored.clear();
        }

        if cfg.diagnostics {
            self.refresh_diagnostics(editor);
        } else {
            self.diag_severities.clear();
        }

        self.rebuild_entries(editor);

        // Preserve cursor on previously selected path if still present
        if let Some(prev) = prev_path {
            if let Some(idx) = self.entries.iter().position(|e| e.path == prev) {
                self.cursor = idx;
            }
        }
        if !self.entries.is_empty() {
            self.cursor = self.cursor.min(self.entries.len() - 1);
        } else {
            self.cursor = 0;
        }
        // Invalidate preview cache on refresh
        self.preview_cache = None;
        self.ensure_cursor_visible();
    }

    fn refresh_git_status(&mut self) {
        let (statuses, ignored) = compute_git_status(&self.root);
        self.git_statuses = statuses;
        self.git_ignored = ignored;
    }

    /// Synchronize the OS filesystem watcher with the currently visible expanded directories
    /// and `.git` metadata directory (zero watches when closed or disabled).
    fn sync_watcher(&mut self, editor: &Editor) {
        let cfg = &editor.config().explorer;
        if !self.open || !cfg.watch {
            self.watcher.clear();
            return;
        }

        let mut tree_dirs = HashSet::new();
        if self.root.is_dir() {
            tree_dirs.insert(self.root.clone());
        }
        if self.filter_query.trim().is_empty() {
            for entry in &self.entries {
                if entry.is_dir && entry.is_expanded {
                    tree_dirs.insert(entry.path.clone());
                }
            }
        } else {
            for dir in &self.expanded {
                if dir.is_dir() && self.is_dir_ancestor_chain_expanded(dir) {
                    tree_dirs.insert(dir.clone());
                }
            }
        }

        let git_dir = if cfg.git_status {
            explorer_watch::find_git_dir(&self.root)
        } else {
            None
        };

        self.watcher.sync(WatchSpec {
            root: Some(self.root.clone()),
            tree_dirs,
            git_dir,
            git_status: cfg.git_status,
            watch_file_writes: cfg.git_status || self.show_preview,
            show_hidden: self.show_hidden,
        });
    }

    fn is_dir_ancestor_chain_expanded(&self, dir: &Path) -> bool {
        if dir == self.root {
            return true;
        }
        if !dir.starts_with(&self.root) {
            return false;
        }
        let mut cur = dir.parent();
        while let Some(parent) = cur {
            if parent == self.root {
                return true;
            }
            if !self.expanded.contains(parent) {
                return false;
            }
            cur = parent.parent();
        }
        false
    }

    /// Apply a debounced filesystem watch batch delivered from the background watcher thread.
    pub(crate) fn apply_watch_batch(&mut self, editor: &Editor, batch: WatchBatch) {
        if !self.open || self.root != batch.root {
            return;
        }

        let prev_path = self.current_entry().map(|e| e.path.clone());
        let cfg = &editor.config().explorer;

        // Prune any directories/selections that were externally deleted or moved away.
        self.expanded.retain(|p| p.is_dir());
        self.selected.retain(|p| p.exists());

        let mut git_ignored_changed = false;
        if cfg.git_status {
            if let Some((statuses, ignored)) = batch.git_update {
                if ignored != self.git_ignored {
                    git_ignored_changed = true;
                }
                self.git_statuses = statuses;
                self.git_ignored = ignored;
            }
        } else {
            self.git_statuses.clear();
            self.git_ignored.clear();
        }

        if cfg.diagnostics {
            self.refresh_diagnostics(editor);
        }

        if batch.tree_dirty || git_ignored_changed {
            self.rebuild_entries(editor);
            if let Some(prev) = prev_path {
                if let Some(idx) = self.entries.iter().position(|e| e.path == prev) {
                    self.cursor = idx;
                }
            }
            if !self.entries.is_empty() {
                self.cursor = self.cursor.min(self.entries.len() - 1);
            } else {
                self.cursor = 0;
            }
            if let Some((ref preview_path, _)) = self.preview_cache {
                if !preview_path.exists()
                    || preview_path.is_dir()
                    || batch.written_paths.iter().any(|p| p == preview_path)
                {
                    self.preview_cache = None;
                }
            }
            self.ensure_cursor_visible();
        } else {
            if let Some((ref preview_path, _)) = self.preview_cache {
                if batch.written_paths.iter().any(|p| p == preview_path) {
                    self.preview_cache = None;
                }
            }
            self.sync_watcher(editor);
        }
    }

    /// Trigger an off-UI-thread refresh when the terminal regains focus (helps on non-Linux
    /// platforms and remote mounts like NFS/SSHFS where `inotify` cannot see remote edits).
    pub fn on_focus_gained(&mut self, editor: &Editor) {
        let cfg = &editor.config().explorer;
        if self.open && cfg.watch {
            explorer_watch::spawn_background_refresh(self.root.clone(), cfg.git_status);
        }
    }

    pub fn refresh_diagnostics(&mut self, editor: &Editor) {
        self.diag_severities.clear();
        if !editor.config().explorer.diagnostics {
            return;
        }

        let mut record = |path: PathBuf, sev: Severity| {
            let path = canonicalize(path);
            self.diag_severities
                .entry(path.clone())
                .and_modify(|cur| *cur = (*cur).max(sev))
                .or_insert(sev);
            let mut parent = path.parent();
            while let Some(dir) = parent {
                self.diag_severities
                    .entry(dir.to_path_buf())
                    .and_modify(|cur| *cur = (*cur).max(sev))
                    .or_insert(sev);
                if dir == self.root {
                    break;
                }
                parent = dir.parent();
            }
        };

        // 1. Workspace diagnostics map
        for (uri, diags) in &editor.diagnostics {
            if let Uri::File(path) = uri {
                for (diag, _) in diags {
                    let sev = match diag.severity {
                        Some(helix_lsp::lsp::DiagnosticSeverity::ERROR) => Severity::Error,
                        Some(helix_lsp::lsp::DiagnosticSeverity::WARNING) => Severity::Warning,
                        Some(helix_lsp::lsp::DiagnosticSeverity::INFORMATION) => Severity::Info,
                        _ => Severity::Hint,
                    };
                    record(path.to_path_buf(), sev);
                }
            }
        }

        // 2. Active documents' diagnostics (in case any aren't mirrored yet)
        for doc in editor.documents() {
            if let Some(path) = doc.path() {
                for diag in doc.diagnostics() {
                    if let Some(sev) = diag.severity {
                        record(path.to_path_buf(), sev);
                    }
                }
            }
        }
    }

    /// Rebuild `self.entries` from filesystem (either tree view or live fuzzy-filtered view).
    fn rebuild_entries(&mut self, editor: &Editor) {
        self.entries.clear();

        if self.filter_query.trim().is_empty() {
            // Tree mode
            let root_name = self
                .root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.root.to_string_lossy().into_owned());

            self.entries.push(ExplorerEntry {
                path: self.root.clone(),
                name: root_name,
                is_dir: true,
                is_symlink: false,
                is_root: true,
                is_expanded: true,
                is_ignored: false,
                depth: 0,
                ancestor_has_next: Vec::new(),
                is_last_sibling: true,
            });

            let mut ancestors = Vec::new();
            let root = self.root.clone();
            self.collect_tree_children(&root, 0, &mut ancestors);
            self.total_count = self.entries.len();
        } else {
            // Live fuzzy filter mode using ignore::WalkBuilder + nucleo!
            let mut candidates: Vec<(PathBuf, String, bool, bool, bool)> = Vec::new();
            let mut walker = WalkBuilder::new(&self.root);
            walker
                .hidden(!self.show_hidden)
                .git_ignore(!self.show_ignored)
                .git_global(!self.show_ignored)
                .git_exclude(!self.show_ignored)
                .ignore(!self.show_ignored)
                .max_depth(Some(8));

            for result in walker.build().flatten() {
                let p = result.path();
                if p == self.root {
                    continue;
                }
                let is_dir = result.file_type().is_some_and(|ft| ft.is_dir());
                let is_symlink = result.file_type().is_some_and(|ft| ft.is_symlink());
                let rel = p
                    .strip_prefix(&self.root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .into_owned();
                let is_ignored = self.is_path_ignored(p);
                candidates.push((p.to_path_buf(), rel, is_dir, is_symlink, is_ignored));
                if candidates.len() >= 10_000 {
                    break;
                }
            }

            self.total_count = candidates.len();
            let pattern = Pattern::new(
                &self.filter_query,
                CaseMatching::Smart,
                Normalization::Smart,
                AtomKind::Fuzzy,
            );
            let mut matcher = MATCHER.lock();
            let mut buf = Vec::new();
            let mut scored: Vec<(u32, (PathBuf, String, bool, bool, bool))> = candidates
                .into_iter()
                .filter_map(|item| {
                    let hay = Utf32Str::new(&item.1, &mut buf);
                    pattern.score(hay, &mut matcher).map(|score| (score, item))
                })
                .collect();

            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1 .1.cmp(&b.1 .1)));

            let total_matches = scored.len();
            for (idx, (_, (path, rel, is_dir, is_symlink, is_ignored))) in
                scored.into_iter().enumerate()
            {
                let is_expanded = is_dir && self.expanded.contains(&path);
                self.entries.push(ExplorerEntry {
                    path,
                    name: rel,
                    is_dir,
                    is_symlink,
                    is_root: false,
                    is_expanded,
                    is_ignored,
                    depth: 0,
                    ancestor_has_next: Vec::new(),
                    is_last_sibling: idx + 1 == total_matches,
                });
            }
        }

        self.sync_watcher(editor);
    }

    fn is_path_ignored(&self, path: &Path) -> bool {
        if self.git_ignored.contains(path) {
            return true;
        }
        // Also check ancestors for ignored directory markers
        let mut cur = path.parent();
        while let Some(dir) = cur {
            if self.git_ignored.contains(dir) {
                return true;
            }
            if dir == self.root {
                break;
            }
            cur = dir.parent();
        }
        false
    }

    fn collect_tree_children(
        &mut self,
        dir: &Path,
        depth: usize,
        ancestor_has_next: &mut Vec<bool>,
    ) {
        // Use WalkBuilder with max_depth(1) so `.gitignore` rules are respected automatically!
        let mut walker = WalkBuilder::new(dir);
        walker
            .max_depth(Some(1))
            .hidden(!self.show_hidden)
            .git_ignore(!self.show_ignored)
            .git_global(!self.show_ignored)
            .git_exclude(!self.show_ignored)
            .ignore(!self.show_ignored)
            .parents(true)
            .follow_links(false);

        let mut children: Vec<(PathBuf, String, bool, bool)> = Vec::new();
        for res in walker.build().flatten() {
            let path = res.path();
            if path == dir {
                continue;
            }
            let Some(name_os) = path.file_name() else {
                continue;
            };
            let name = name_os.to_string_lossy().into_owned();
            // Always hide `.git` metadata directory unless hidden AND ignored are both toggled on
            if name == ".git" && !self.show_ignored {
                continue;
            }
            let is_symlink = res.file_type().is_some_and(|ft| ft.is_symlink());
            let is_dir = if is_symlink {
                path.is_dir()
            } else {
                res.file_type().is_some_and(|ft| ft.is_dir())
            };
            children.push((path.to_path_buf(), name, is_dir, is_symlink));
        }

        // Sort: directories first, then case-insensitive alphabetical (matching snacks.nvim)
        children.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
                .then_with(|| a.1.cmp(&b.1))
        });

        let len = children.len();
        for (idx, (path, name, is_dir, is_symlink)) in children.into_iter().enumerate() {
            let is_last = idx + 1 == len;
            let is_expanded = is_dir && self.expanded.contains(&path);
            let is_ignored = self.is_path_ignored(&path);

            self.entries.push(ExplorerEntry {
                path: path.clone(),
                name,
                is_dir,
                is_symlink,
                is_root: false,
                is_expanded,
                is_ignored,
                depth,
                ancestor_has_next: ancestor_has_next.clone(),
                is_last_sibling: is_last,
            });

            if is_expanded {
                ancestor_has_next.push(!is_last);
                self.collect_tree_children(&path, depth + 1, ancestor_has_next);
                ancestor_has_next.pop();
            }
        }
    }

    pub fn current_entry(&self) -> Option<&ExplorerEntry> {
        self.entries.get(self.cursor)
    }

    /// Directory target for operations (`a`, `p`, `m`, `c`, `<space>/`, `<C-t>`, `<C-c>`):
    /// if cursor is on a directory, returns that directory; otherwise its parent directory.
    pub fn current_dir(&self) -> PathBuf {
        match self.current_entry() {
            Some(e) if e.is_dir => e.path.clone(),
            Some(e) => e
                .path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.root.clone()),
            None => self.root.clone(),
        }
    }

    /// Collect paths targeted by an operation:
    /// visual selection range > `<Tab>` multi-selection > current entry under cursor.
    fn action_targets(&self) -> Vec<PathBuf> {
        if let Some(anchor) = self.visual_anchor {
            let (lo, hi) = (anchor.min(self.cursor), anchor.max(self.cursor));
            return self.entries[lo..=hi.min(self.entries.len().saturating_sub(1))]
                .iter()
                .filter(|e| !e.is_root)
                .map(|e| e.path.clone())
                .collect();
        }
        if !self.selected.is_empty() {
            let mut paths: Vec<PathBuf> = self
                .entries
                .iter()
                .filter(|e| self.selected.contains(&e.path))
                .map(|e| e.path.clone())
                .collect();
            // Include any selected paths currently hidden in collapsed folders
            for p in &self.selected {
                if !paths.contains(p) {
                    paths.push(p.clone());
                }
            }
            return paths;
        }
        self.current_entry()
            .filter(|e| !e.is_root)
            .map(|e| vec![e.path.clone()])
            .unwrap_or_default()
    }

    /// Collect paths for clipboard path copying (`yy`, `yr`, `yn`), allowing the root dir too.
    fn path_copy_targets(&self) -> Vec<PathBuf> {
        if let Some(anchor) = self.visual_anchor {
            let (lo, hi) = (anchor.min(self.cursor), anchor.max(self.cursor));
            return self.entries[lo..=hi.min(self.entries.len().saturating_sub(1))]
                .iter()
                .map(|e| e.path.clone())
                .collect();
        }
        if !self.selected.is_empty() {
            let mut paths: Vec<PathBuf> = self
                .entries
                .iter()
                .filter(|e| self.selected.contains(&e.path))
                .map(|e| e.path.clone())
                .collect();
            for p in &self.selected {
                if !paths.contains(p) {
                    paths.push(p.clone());
                }
            }
            return paths;
        }
        self.current_entry()
            .map(|e| vec![e.path.clone()])
            .unwrap_or_default()
    }

    fn copy_paths_to_registers(
        &self,
        editor: &mut Editor,
        paths: &[PathBuf],
        mode: PathCopyMode,
    ) {
        if paths.is_empty() {
            return;
        }
        let formatted: Vec<String> = paths
            .iter()
            .map(|p| match mode {
                PathCopyMode::Absolute => p.to_string_lossy().into_owned(),
                PathCopyMode::Relative => {
                    let rel = p.strip_prefix(&self.root).unwrap_or(p);
                    let s = rel.to_string_lossy();
                    if s.is_empty() {
                        ".".to_string()
                    } else {
                        s.into_owned()
                    }
                }
                PathCopyMode::Name => p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned()),
            })
            .collect();

        let joined = formatted.join("\n");
        let default_reg = editor.config().default_yank_register;
        if let Err(err) = editor.registers.write_yank(default_reg, vec![joined]) {
            editor.set_error(err.to_string());
            return;
        }

        let label = match mode {
            PathCopyMode::Absolute => "path",
            PathCopyMode::Relative => "relative path",
            PathCopyMode::Name => "name",
        };
        if formatted.len() == 1 {
            editor.set_status(format!("Copied {label}: {}", formatted[0]));
        } else {
            editor.set_status(format!("Copied {} {label}s to clipboard", formatted.len()));
        }
    }

    fn has_explicit_selection(&self) -> bool {
        self.visual_anchor.is_some() || !self.selected.is_empty()
    }

    fn is_index_selected(&self, idx: usize) -> bool {
        if let Some(anchor) = self.visual_anchor {
            let (lo, hi) = (anchor.min(self.cursor), anchor.max(self.cursor));
            if idx >= lo && idx <= hi {
                return true;
            }
        }
        self.entries
            .get(idx)
            .is_some_and(|e| self.selected.contains(&e.path))
    }

    fn ensure_cursor_visible(&mut self) {
        let height = self.last_list_area.height as usize;
        if height == 0 {
            return;
        }
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + height {
            self.scroll = self.cursor + 1 - height;
        }
    }

    // ========================================================================
    // Event Handling
    // ========================================================================

    /// Handle keyboard events while the explorer sidebar is focused.
    /// Returns `(EventResult, should_unfocus_explorer)`.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        cx: &mut Context,
    ) -> (EventResult, bool) {
        if self.input_focused {
            return self.handle_input_key(key, cx);
        }

        // Handle pending multi-key prefixes first (`g`, `]`, `[`, ` `, `<C-w>`)
        if let Some(prefix) = self.pending.take() {
            return self.handle_prefixed_key(prefix, key, cx);
        }

        match (key.code, key.modifiers) {
            // --- Window focus & close ---
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.close();
                return (EventResult::Consumed(None), true);
            }
            (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                return (EventResult::Consumed(None), true);
            }
            (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                self.pending = Some(PendingPrefix::Window);
                return (EventResult::Consumed(None), false);
            }
            (KeyCode::Esc, _) => {
                if self.visual_anchor.is_some() {
                    self.visual_anchor = None;
                } else if !self.selected.is_empty() {
                    self.selected.clear();
                    cx.editor.set_status("Cleared explorer selection");
                } else if !self.filter_query.is_empty() {
                    self.filter_query.clear();
                    self.refresh(cx.editor);
                } else {
                    return (EventResult::Consumed(None), true);
                }
            }

            // --- Navigation ---
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                if self.cursor + 1 < self.entries.len() {
                    self.cursor += 1;
                    self.ensure_cursor_visible();
                }
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.ensure_cursor_visible();
                }
            }
            (KeyCode::Char('G'), _) => {
                if !self.entries.is_empty() {
                    self.cursor = self.entries.len() - 1;
                    self.ensure_cursor_visible();
                }
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.pending = Some(PendingPrefix::G);
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::PageDown, _) => {
                let half = (self.last_list_area.height as usize / 2).max(1);
                if !self.entries.is_empty() {
                    self.cursor = (self.cursor + half).min(self.entries.len() - 1);
                    self.ensure_cursor_visible();
                }
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) | (KeyCode::PageUp, _) => {
                let half = (self.last_list_area.height as usize / 2).max(1);
                self.cursor = self.cursor.saturating_sub(half);
                self.ensure_cursor_visible();
            }

            // Open file or toggle directory (`<CR>` or `l` / `<Right>`)
            (KeyCode::Enter, KeyModifiers::NONE)
            | (KeyCode::Char('l'), KeyModifiers::NONE)
            | (KeyCode::Right, _) => {
                return self.activate_current(cx, Action::Replace);
            }
            // Open in vertical split (`<S-CR>` or `<C-v>`)
            (KeyCode::Enter, KeyModifiers::SHIFT) | (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                return self.activate_current(cx, Action::VerticalSplit);
            }
            // Open in horizontal split (`<C-s>`)
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                return self.activate_current(cx, Action::HorizontalSplit);
            }

            // `h` / `<Left>`: Close directory or jump to parent directory
            (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.close_or_parent(cx.editor);
            }
            // `<BS>`: Go up one directory (parent becomes explorer root)
            (KeyCode::Backspace, _) => {
                if let Some(parent) = self.root.parent().map(Path::to_path_buf) {
                    let old_root = self.root.clone();
                    self.root = parent;
                    self.expanded.insert(old_root.clone());
                    self.filter_query.clear();
                    self.refresh(cx.editor);
                    if let Some(idx) = self.entries.iter().position(|e| e.path == old_root) {
                        self.cursor = idx;
                        self.ensure_cursor_visible();
                    }
                }
            }
            // `.`: Focus on current directory (set as explorer root & cwd)
            (KeyCode::Char('.'), _) => {
                let dir = self.current_dir();
                if dir != self.root && dir.is_dir() {
                    self.root = dir;
                    self.expanded.clear();
                    self.filter_query.clear();
                    self.cursor = 0;
                    self.scroll = 0;
                    self.refresh(cx.editor);
                    if self.entries.len() > 1 {
                        self.cursor = 1;
                    }
                }
            }
            // `H`: Toggle hidden files
            (KeyCode::Char('H'), _) => {
                self.show_hidden = !self.show_hidden;
                self.refresh(cx.editor);
                cx.editor.set_status(format!(
                    "Explorer hidden files: {}",
                    if self.show_hidden { "shown" } else { "hidden" }
                ));
            }
            // `I`: Toggle gitignored files
            (KeyCode::Char('I'), _) => {
                self.show_ignored = !self.show_ignored;
                self.refresh(cx.editor);
                cx.editor.set_status(format!(
                    "Explorer ignored files: {}",
                    if self.show_ignored { "shown" } else { "hidden" }
                ));
            }
            // `Z`: Close all expanded directories
            (KeyCode::Char('Z'), _) => {
                self.expanded.clear();
                self.refresh(cx.editor);
                cx.editor.set_status("Closed all directories");
            }
            // `u`: Update / refresh tree
            (KeyCode::Char('u'), KeyModifiers::NONE) => {
                self.refresh(cx.editor);
                cx.editor.set_status("Refreshed explorer");
            }

            // --- Selection & Visual mode ---
            (KeyCode::Tab, KeyModifiers::NONE) => {
                if let Some(entry) = self.entries.get(self.cursor) {
                    if !entry.is_root {
                        let path = entry.path.clone();
                        if !self.selected.remove(&path) {
                            self.selected.insert(path);
                        }
                    }
                    if self.cursor + 1 < self.entries.len() {
                        self.cursor += 1;
                        self.ensure_cursor_visible();
                    }
                }
            }
            (KeyCode::Tab, KeyModifiers::SHIFT) => {
                if let Some(entry) = self.entries.get(self.cursor) {
                    if !entry.is_root {
                        let path = entry.path.clone();
                        if !self.selected.remove(&path) {
                            self.selected.insert(path);
                        }
                    }
                    if self.cursor > 0 {
                        self.cursor -= 1;
                        self.ensure_cursor_visible();
                    }
                }
            }
            (KeyCode::Char('v'), KeyModifiers::NONE) | (KeyCode::Char('V'), _) => {
                if self.visual_anchor.is_some() {
                    self.visual_anchor = None;
                } else {
                    self.visual_anchor = Some(self.cursor);
                }
            }

            // --- Filter Input ---
            (KeyCode::Char('/'), KeyModifiers::NONE)
            | (KeyCode::Char('i'), KeyModifiers::NONE) => {
                self.pre_input_path = self.current_entry().map(|e| e.path.clone());
                self.input_last_j = false;
                self.input_focused = true;
            }

            // --- File Operations ---
            // `a`: Add new file or directory (trailing `/` creates dir)
            (KeyCode::Char('a'), KeyModifiers::NONE) => {
                let cb = self.prompt_add_file();
                return (EventResult::Consumed(Some(cb)), false);
            }
            // `r`: Rename current file
            (KeyCode::Char('r'), KeyModifiers::NONE) => {
                if let Some(cb) = self.prompt_rename_current() {
                    return (EventResult::Consumed(Some(cb)), false);
                }
            }
            // `m`: Move selected files to current directory, OR rename single file if no selection
            (KeyCode::Char('m'), KeyModifiers::NONE) => {
                if self.has_explicit_selection() {
                    self.move_selected_to_current_dir(cx.editor);
                } else if let Some(cb) = self.prompt_rename_current() {
                    return (EventResult::Consumed(Some(cb)), false);
                }
            }
            // `c`: Copy selected files to current directory, OR prompt new name to copy single file
            (KeyCode::Char('c'), KeyModifiers::NONE) => {
                if self.has_explicit_selection() {
                    self.copy_selected_to_current_dir(cx.editor);
                } else if let Some(cb) = self.prompt_copy_current() {
                    return (EventResult::Consumed(Some(cb)), false);
                }
            }
            // `y` / `yy` / `yr` / `yn`:
            // `y` copies full paths and fills the explorer register for file paste.
            // In normal mode, follow with `r` or `n` to copy relative paths or names.
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                let copy_targets = self.path_copy_targets();
                let file_targets = self.action_targets();
                if !file_targets.is_empty() {
                    cx.editor.explorer_register = file_targets;
                }
                self.copy_paths_to_registers(cx.editor, &copy_targets, PathCopyMode::Absolute);
                if self.visual_anchor.is_some() {
                    self.visual_anchor = None;
                    self.selected.clear();
                } else if !copy_targets.is_empty() {
                    self.pending = Some(PendingPrefix::Y(copy_targets));
                }
            }
            // `p`: Paste (copy) files from persistent explorer register into current directory
            (KeyCode::Char('p'), KeyModifiers::NONE) => {
                self.paste_from_register(cx.editor);
            }
            // `d`: Delete current/selected files (with confirmation + system trash)
            (KeyCode::Char('d'), KeyModifiers::NONE) => {
                if let Some(cb) = self.prompt_delete_targets(cx.editor) {
                    return (EventResult::Consumed(Some(cb)), false);
                }
            }
            // `o`: Open file/dir with system application
            (KeyCode::Char('o'), KeyModifiers::NONE) => {
                if let Some(entry) = self.current_entry() {
                    match open::that_detached(&entry.path) {
                        Ok(()) => cx
                            .editor
                            .set_status(format!("Opened '{}' with system app", entry.name)),
                        Err(err) => cx.editor.set_error(format!("Failed to open: {err}")),
                    }
                }
            }

            // `:`: Open Hevi command mode (e.g. `:q`, `:q!`, `:qa`, `:wq`, `:e`, `:theme`, ...)
            (KeyCode::Char(':'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::command_mode,
                    ))),
                    false,
                );
            }
            // `<C-z>`: Suspend Hevi
            (KeyCode::Char('z'), KeyModifiers::CONTROL) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::suspend,
                    ))),
                    false,
                );
            }

            // --- Quick Actions ---
            // `<space>/`: Grep in current directory
            (KeyCode::Char(' '), KeyModifiers::NONE) => {
                self.pending = Some(PendingPrefix::Leader);
            }
            // `<C-t>`: Open terminal in current directory
            (KeyCode::Char('t'), KeyModifiers::CONTROL) => {
                let dir = self.current_dir();
                spawn_terminal_in_dir(cx.editor, &dir);
            }
            // `<C-c>`: Change editor working directory to current directory
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                let dir = self.current_dir();
                match cx.editor.set_cwd(&dir) {
                    Ok(()) => cx
                        .editor
                        .set_status(format!("Changed directory to {}", dir.display())),
                    Err(err) => cx.editor.set_error(format!("Failed to cd: {err}")),
                }
            }
            // `P`: Toggle preview pane
            (KeyCode::Char('P'), _) => {
                self.show_preview = !self.show_preview;
                self.preview_cache = None;
                self.sync_watcher(cx.editor);
            }
            // `]` / `[`: Next/previous git change or diagnostic
            (KeyCode::Char(']'), _) => {
                self.pending = Some(PendingPrefix::NextBracket);
            }
            (KeyCode::Char('['), _) => {
                self.pending = Some(PendingPrefix::PrevBracket);
            }
            // `?`: Help popup
            (KeyCode::Char('?'), _) => {
                let cb = self.show_help_popup();
                return (EventResult::Consumed(Some(cb)), false);
            }

            _ => {}
        }

        (EventResult::Consumed(None), false)
    }

    fn handle_prefixed_key(
        &mut self,
        prefix: PendingPrefix,
        key: KeyEvent,
        cx: &mut Context,
    ) -> (EventResult, bool) {
        if let PendingPrefix::Y(paths) = prefix {
            match (key.code, key.modifiers) {
                (KeyCode::Char('y'), KeyModifiers::NONE) => {
                    self.selected.clear();
                    self.visual_anchor = None;
                    return (EventResult::Consumed(None), false);
                }
                (KeyCode::Char('r'), KeyModifiers::NONE) => {
                    self.copy_paths_to_registers(cx.editor, &paths, PathCopyMode::Relative);
                    self.selected.clear();
                    self.visual_anchor = None;
                    return (EventResult::Consumed(None), false);
                }
                (KeyCode::Char('n'), KeyModifiers::NONE) => {
                    self.copy_paths_to_registers(cx.editor, &paths, PathCopyMode::Name);
                    self.selected.clear();
                    self.visual_anchor = None;
                    return (EventResult::Consumed(None), false);
                }
                (KeyCode::Esc, _) => {
                    return (EventResult::Consumed(None), false);
                }
                _ => {
                    self.selected.clear();
                    self.visual_anchor = None;
                    return self.handle_key(key, cx);
                }
            }
        }

        match (prefix, key.code) {
            (PendingPrefix::G, KeyCode::Char('g')) => {
                self.cursor = 0;
                self.ensure_cursor_visible();
            }
            (PendingPrefix::Window, KeyCode::Char('l') | KeyCode::Char('w') | KeyCode::Right) => {
                return (EventResult::Consumed(None), true);
            }
            (PendingPrefix::Window, KeyCode::Char('q')) => {
                self.close();
                return (EventResult::Consumed(None), true);
            }
            (PendingPrefix::Leader, KeyCode::Char('/')) => {
                let dir = self.current_dir();
                let cb: Callback = Box::new(move |compositor, cx| {
                    let mut cmd_cx = crate::commands::Context {
                        register: None,
                        count: None,
                        editor: cx.editor,
                        callback: Vec::new(),
                        on_next_key_callback: None,
                        jobs: cx.jobs,
                    };
                    crate::commands::global_search_in_dir(&mut cmd_cx, Some(dir));
                    for c in cmd_cx.callback {
                        c(compositor, cx);
                    }
                });
                return (EventResult::Consumed(Some(cb)), false);
            }
            (PendingPrefix::Leader, KeyCode::Char('e')) => {
                self.close();
                return (EventResult::Consumed(None), true);
            }
            (PendingPrefix::Leader, KeyCode::Char('?')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::command_palette,
                    ))),
                    false,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('f')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::file_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('F')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::file_picker_in_current_directory,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('b')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::buffer_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('j')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::jumplist_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('g')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::changed_file_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('d')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::diagnostics_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('D')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::workspace_diagnostics_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('s')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::lsp_or_syntax_symbol_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('S')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::lsp_or_syntax_workspace_symbol_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::Leader, KeyCode::Char('\'')) => {
                return (
                    EventResult::Consumed(Some(Self::run_editor_command(
                        crate::commands::MappableCommand::last_picker,
                    ))),
                    true,
                );
            }
            (PendingPrefix::NextBracket, KeyCode::Char('g')) => {
                self.jump_matching(true, |s, e| s.git_statuses.contains_key(&e.path));
            }
            (PendingPrefix::PrevBracket, KeyCode::Char('g')) => {
                self.jump_matching(false, |s, e| s.git_statuses.contains_key(&e.path));
            }
            (PendingPrefix::NextBracket, KeyCode::Char('d')) => {
                self.jump_matching(true, |s, e| s.diag_severities.contains_key(&e.path));
            }
            (PendingPrefix::PrevBracket, KeyCode::Char('d')) => {
                self.jump_matching(false, |s, e| s.diag_severities.contains_key(&e.path));
            }
            (PendingPrefix::NextBracket, KeyCode::Char('e')) => {
                self.jump_matching(true, |s, e| {
                    s.diag_severities.get(&e.path) == Some(&Severity::Error)
                });
            }
            (PendingPrefix::PrevBracket, KeyCode::Char('e')) => {
                self.jump_matching(false, |s, e| {
                    s.diag_severities.get(&e.path) == Some(&Severity::Error)
                });
            }
            (PendingPrefix::NextBracket, KeyCode::Char('w')) => {
                self.jump_matching(true, |s, e| {
                    s.diag_severities.get(&e.path) == Some(&Severity::Warning)
                });
            }
            (PendingPrefix::PrevBracket, KeyCode::Char('w')) => {
                self.jump_matching(false, |s, e| {
                    s.diag_severities.get(&e.path) == Some(&Severity::Warning)
                });
            }
            _ => {}
        }
        (EventResult::Consumed(None), false)
    }

    fn jump_matching(&mut self, forward: bool, pred: impl Fn(&Self, &ExplorerEntry) -> bool) {
        let len = self.entries.len();
        if len == 0 {
            return;
        }
        for step in 1..=len {
            let idx = if forward {
                (self.cursor + step) % len
            } else {
                (self.cursor + len - step) % len
            };
            let entry = &self.entries[idx];
            if !entry.is_root && pred(self, entry) {
                self.cursor = idx;
                self.ensure_cursor_visible();
                return;
            }
        }
    }

    fn handle_input_key(&mut self, key: KeyEvent, cx: &mut Context) -> (EventResult, bool) {
        // `jj` in the top filter box exits back to normal tree navigation (just like Vim insert mode)
        if key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::NONE {
            if self.input_last_j {
                self.filter_query.pop();
                self.input_last_j = false;
                self.input_focused = false;
                self.rebuild_entries(cx.editor);
                if self.filter_query.is_empty() {
                    if let Some(prev) = self.pre_input_path.take() {
                        if let Some(idx) = self.entries.iter().position(|e| e.path == prev) {
                            self.cursor = idx;
                        }
                    }
                }
                if !self.entries.is_empty() {
                    self.cursor = self.cursor.min(self.entries.len() - 1);
                } else {
                    self.cursor = 0;
                }
                self.ensure_cursor_visible();
                return (EventResult::Consumed(None), false);
            }
            self.filter_query.push('j');
            self.input_last_j = true;
            self.cursor = 0;
            self.scroll = 0;
            self.rebuild_entries(cx.editor);
            return (EventResult::Consumed(None), false);
        }

        self.input_last_j = false;

        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.input_focused = false;
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                self.input_focused = false;
                if let Some(entry) = self.current_entry() {
                    if !entry.is_dir {
                        return self.activate_current(cx, Action::Replace);
                    }
                }
            }
            (KeyCode::Down, _)
            | (KeyCode::Char('n'), KeyModifiers::CONTROL)
            | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                if self.cursor + 1 < self.entries.len() {
                    self.cursor += 1;
                    self.ensure_cursor_visible();
                }
            }
            (KeyCode::Up, _)
            | (KeyCode::Char('p'), KeyModifiers::CONTROL)
            | (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.ensure_cursor_visible();
                }
            }
            (KeyCode::Backspace, _) | (KeyCode::Char('h'), KeyModifiers::CONTROL) => {
                self.filter_query.pop();
                self.cursor = 0;
                self.scroll = 0;
                self.rebuild_entries(cx.editor);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.filter_query.clear();
                self.cursor = 0;
                self.scroll = 0;
                self.rebuild_entries(cx.editor);
            }
            (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                let trimmed = self.filter_query.trim_end();
                let new_len = trimmed
                    .rfind(|c: char| c.is_whitespace() || c == '/' || c == '_' || c == '-')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                self.filter_query.truncate(new_len);
                self.cursor = 0;
                self.scroll = 0;
                self.rebuild_entries(cx.editor);
            }
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.filter_query.push(c);
                self.cursor = 0;
                self.scroll = 0;
                self.rebuild_entries(cx.editor);
            }
            _ => {}
        }
        (EventResult::Consumed(None), false)
    }

    pub fn handle_mouse(&mut self, event: &MouseEvent, cx: &mut Context) -> (EventResult, bool) {
        let col = event.column;
        let row = event.row;
        match event.kind {
            MouseEventKind::ScrollDown => {
                if self.cursor + 3 < self.entries.len() {
                    self.cursor += 3;
                } else if !self.entries.is_empty() {
                    self.cursor = self.entries.len() - 1;
                }
                self.ensure_cursor_visible();
                (EventResult::Consumed(None), false)
            }
            MouseEventKind::ScrollUp => {
                self.cursor = self.cursor.saturating_sub(3);
                self.ensure_cursor_visible();
                (EventResult::Consumed(None), false)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if rect_contains(self.last_input_area, col, row) {
                    self.pre_input_path = self.current_entry().map(|e| e.path.clone());
                    self.input_last_j = false;
                    self.input_focused = true;
                    return (EventResult::Consumed(None), false);
                }
                if rect_contains(self.last_list_area, col, row) {
                    self.input_focused = false;
                    self.input_last_j = false;
                    let idx = self.scroll + (row - self.last_list_area.y) as usize;
                    if idx < self.entries.len() {
                        self.cursor = idx;
                        return self.activate_current(cx, Action::Replace);
                    }
                }
                (EventResult::Consumed(None), false)
            }
            _ => (EventResult::Ignored(None), false),
        }
    }

    fn activate_current(&mut self, cx: &mut Context, action: Action) -> (EventResult, bool) {
        let Some(entry) = self.current_entry().cloned() else {
            return (EventResult::Consumed(None), false);
        };

        if entry.is_dir {
            if entry.is_root {
                return (EventResult::Consumed(None), false);
            }
            if !self.filter_query.is_empty() {
                // In fuzzy search mode, pressing Enter on a directory reveals & expands it in tree view
                self.filter_query.clear();
                self.expanded.insert(entry.path.clone());
                self.reveal(cx.editor, &entry.path);
            } else if self.expanded.contains(&entry.path) {
                self.expanded.remove(&entry.path);
                self.rebuild_entries(cx.editor);
            } else {
                self.expanded.insert(entry.path.clone());
                self.rebuild_entries(cx.editor);
            }
            return (EventResult::Consumed(None), false);
        }

        // Open file in the editor
        match cx.editor.open(&entry.path, action) {
            Ok(_) => {
                if cx.editor.config().explorer.auto_close {
                    self.close();
                }
                (EventResult::Consumed(None), true)
            }
            Err(err) => {
                cx.editor
                    .set_error(format!("Failed to open '{}': {err}", entry.name));
                (EventResult::Consumed(None), false)
            }
        }
    }

    fn close_or_parent(&mut self, editor: &Editor) {
        let Some(entry) = self.current_entry().cloned() else {
            return;
        };
        if entry.is_dir && !entry.is_root && self.expanded.contains(&entry.path) {
            self.expanded.remove(&entry.path);
            self.rebuild_entries(editor);
            if let Some(idx) = self.entries.iter().position(|e| e.path == entry.path) {
                self.cursor = idx;
                self.ensure_cursor_visible();
            }
        } else if let Some(parent) = entry.path.parent() {
            if let Some(idx) = self.entries.iter().position(|e| e.path == parent) {
                self.cursor = idx;
                self.ensure_cursor_visible();
            }
        }
    }

    // ========================================================================
    // File Operations (Add, Rename, Move, Copy, Paste, Delete/Trash)
    // ========================================================================

    fn prompt_add_file(&self) -> Callback {
        let base_dir = self.current_dir();
        Box::new(move |compositor, cx| {
            let dir_for_cb = base_dir.clone();
            let prompt = Prompt::new(
                Cow::Owned(format!("Add (end with / for dir) in {}: ", short_dir_name(&base_dir))),
                None,
                ui::completers::none,
                move |cx, input, event| {
                    if event != PromptEvent::Validate {
                        return;
                    }
                    let trimmed = input.trim();
                    if trimmed.is_empty() {
                        return;
                    }
                    let is_dir = trimmed.ends_with('/') || trimmed.ends_with(std::path::MAIN_SEPARATOR);
                    let clean = trimmed.trim_end_matches(['/', '\\']);
                    if clean.is_empty() {
                        return;
                    }
                    let target = dir_for_cb.join(clean);
                    match cx.editor.create_path(&target, is_dir) {
                        Ok(()) => {
                            let target_clone = target.clone();
                            cx.editor.set_status(format!(
                                "Created {} '{}'",
                                if is_dir { "directory" } else { "file" },
                                trimmed
                            ));
                            if !is_dir {
                                let _ = cx.editor.open(&target, Action::Replace);
                            }
                            schedule_explorer_reveal(cx, target_clone);
                        }
                        Err(err) => {
                            cx.editor.set_error(format!("Failed to create '{trimmed}': {err}"));
                        }
                    }
                },
            );
            compositor.push(Box::new(prompt));
            let _ = cx;
        })
    }

    fn prompt_rename_current(&self) -> Option<Callback> {
        let entry = self.current_entry()?;
        if entry.is_root {
            return None;
        }
        let old_path = entry.path.clone();
        let current_name = entry.name.clone();
        Some(Box::new(move |compositor, cx| {
            let old_for_cb = old_path.clone();
            let prompt = Prompt::new(
                Cow::Borrowed("Rename to: "),
                None,
                ui::completers::none,
                move |cx, input, event| {
                    if event != PromptEvent::Validate {
                        return;
                    }
                    let new_name = input.trim();
                    if new_name.is_empty() {
                        return;
                    }
                    let Some(parent) = old_for_cb.parent() else {
                        return;
                    };
                    let new_path = parent.join(new_name);
                    if new_path == old_for_cb {
                        return;
                    }
                    if new_path.exists() {
                        cx.editor
                            .set_error(format!("Destination '{}' already exists", new_path.display()));
                        return;
                    }
                    if let Some(p) = new_path.parent() {
                        if let Err(err) = fs::create_dir_all(p) {
                            cx.editor.set_error(format!("Rename failed: {err}"));
                            return;
                        }
                    }
                    match cx.editor.move_path(&old_for_cb, &new_path) {
                        Ok(()) => {
                            cx.editor.set_status(format!("Renamed to '{new_name}'"));
                            schedule_explorer_reveal(cx, new_path);
                        }
                        Err(err) => cx.editor.set_error(format!("Rename failed: {err}")),
                    }
                },
            )
            .with_line(current_name, cx.editor);
            compositor.push(Box::new(prompt));
        }))
    }

    fn prompt_copy_current(&self) -> Option<Callback> {
        let entry = self.current_entry()?;
        if entry.is_root {
            return None;
        }
        let src_path = entry.path.clone();
        let current_name = entry.name.clone();
        Some(Box::new(move |compositor, cx| {
            let src_for_cb = src_path.clone();
            let prompt = Prompt::new(
                Cow::Borrowed("Copy to: "),
                None,
                ui::completers::none,
                move |cx, input, event| {
                    if event != PromptEvent::Validate {
                        return;
                    }
                    let new_name = input.trim();
                    if new_name.is_empty() {
                        return;
                    }
                    let Some(parent) = src_for_cb.parent() else {
                        return;
                    };
                    let dest = parent.join(new_name);
                    if dest.exists() {
                        cx.editor
                            .set_error(format!("Destination '{}' already exists", dest.display()));
                        return;
                    }
                    match copy_recursive(&src_for_cb, &dest) {
                        Ok(()) => {
                            cx.editor.set_status(format!("Copied to '{new_name}'"));
                            schedule_explorer_reveal(cx, dest);
                        }
                        Err(err) => cx.editor.set_error(format!("Copy failed: {err}")),
                    }
                },
            )
            .with_line(current_name, cx.editor);
            compositor.push(Box::new(prompt));
        }))
    }

    fn move_selected_to_current_dir(&mut self, editor: &mut Editor) {
        let dest_dir = self.current_dir();
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        let mut moved = 0usize;
        let mut last_err: Option<String> = None;

        for src in targets {
            let Some(file_name) = src.file_name() else {
                continue;
            };
            let dest = dest_dir.join(file_name);
            if dest == src {
                continue;
            }
            if dest.starts_with(&src) {
                last_err = Some(format!("Cannot move '{}' into itself", src.display()));
                continue;
            }
            if dest.exists() {
                last_err = Some(format!("Destination '{}' already exists", dest.display()));
                continue;
            }
            match editor.move_path(&src, &dest) {
                Ok(()) => moved += 1,
                Err(err) => last_err = Some(format!("Move failed: {err}")),
            }
        }

        self.selected.clear();
        self.visual_anchor = None;
        self.expanded.insert(dest_dir);
        self.refresh(editor);

        if let Some(err) = last_err {
            editor.set_error(err);
        } else if moved > 0 {
            editor.set_status(format!(
                "Moved {} item{}",
                moved,
                if moved == 1 { "" } else { "s" }
            ));
        }
    }

    fn copy_selected_to_current_dir(&mut self, editor: &mut Editor) {
        let dest_dir = self.current_dir();
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        self.copy_paths_into_dir(editor, &targets, &dest_dir, "Copied");
        self.selected.clear();
        self.visual_anchor = None;
    }

    fn paste_from_register(&mut self, editor: &mut Editor) {
        let sources = editor.explorer_register.clone();
        if sources.is_empty() {
            editor.set_status("Explorer register is empty (yank files with 'y')");
            return;
        }
        let dest_dir = self.current_dir();
        self.copy_paths_into_dir(editor, &sources, &dest_dir, "Pasted");
    }

    fn copy_paths_into_dir(
        &mut self,
        editor: &mut Editor,
        sources: &[PathBuf],
        dest_dir: &Path,
        verb: &str,
    ) {
        let mut copied = 0usize;
        let mut last_err: Option<String> = None;

        for src in sources {
            if !src.exists() {
                last_err = Some(format!("Source '{}' no longer exists", src.display()));
                continue;
            }
            let dest = unique_copy_destination(src, dest_dir);
            if dest.starts_with(src) {
                last_err = Some(format!("Cannot copy '{}' into itself", src.display()));
                continue;
            }
            match copy_recursive(src, &dest) {
                Ok(()) => copied += 1,
                Err(err) => last_err = Some(format!("{verb} failed: {err}")),
            }
        }

        self.expanded.insert(dest_dir.to_path_buf());
        self.refresh(editor);

        if let Some(err) = last_err {
            editor.set_error(err);
        } else if copied > 0 {
            editor.set_status(format!(
                "{verb} {} item{}",
                copied,
                if copied == 1 { "" } else { "s" }
            ));
        }
    }

    fn prompt_delete_targets(&self, editor: &Editor) -> Option<Callback> {
        let targets = self.action_targets();
        if targets.is_empty() {
            return None;
        }
        let use_trash = editor.config().explorer.trash;
        let action_label = if use_trash { "Trash" } else { "Permanently delete" };
        let summary = if targets.len() == 1 {
            targets[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| targets[0].display().to_string())
        } else {
            format!("{} items", targets.len())
        };

        Some(Box::new(move |compositor, _cx| {
            let targets_for_cb = targets.clone();
            let prompt = Prompt::new(
                Cow::Owned(format!("{action_label} {summary}? (y/N): ")),
                None,
                ui::completers::none,
                move |cx, input, event| {
                    if event != PromptEvent::Validate {
                        return;
                    }
                    if !matches!(input.trim().to_lowercase().as_str(), "y" | "yes") {
                        cx.editor.set_status("Delete cancelled");
                        return;
                    }
                    let mut deleted = 0usize;
                    let mut last_err: Option<String> = None;
                    for path in &targets_for_cb {
                        let res = if use_trash {
                            trash_path(cx.editor, path)
                        } else {
                            cx.editor.delete_path(path, true)
                        };
                        match res {
                            Ok(()) => deleted += 1,
                            Err(err) => last_err = Some(format!("Delete failed: {err}")),
                        }
                    }
                    if let Some(err) = last_err {
                        cx.editor.set_error(err);
                    } else {
                        cx.editor.set_status(format!(
                            "{} {} item{}",
                            if use_trash { "Trashed" } else { "Deleted" },
                            deleted,
                            if deleted == 1 { "" } else { "s" }
                        ));
                    }
                    schedule_explorer_refresh_and_clear_selection(cx);
                },
            );
            compositor.push(Box::new(prompt));
        }))
    }

    fn run_editor_command(cmd: crate::commands::MappableCommand) -> Callback {
        Box::new(move |compositor, cx| {
            let mut cmd_cx = crate::commands::Context {
                register: None,
                count: None,
                editor: cx.editor,
                callback: Vec::new(),
                on_next_key_callback: None,
                jobs: cx.jobs,
            };
            cmd.execute(&mut cmd_cx);
            for c in cmd_cx.callback {
                c(compositor, cx);
            }
        })
    }

    fn show_help_popup(&self) -> Callback {
        Box::new(|compositor, _cx| {
            let help = "\
Explorer Keybindings (Snacks-style)
────────────────────────────────────────────
Navigation:
  j / k / ↑ / ↓    Move down / up
  gg / G           Top / bottom
  <CR> / l         Open file or toggle dir
  <S-CR> / C-v     Open file in vertical split
  C-s              Open file in horizontal split
  h                Close dir or jump to parent
  <BS>             Go up one directory (parent root)
  .                Focus current directory as root
  H / I            Toggle hidden / gitignored files
  Z / u            Close all dirs / refresh tree
  / or i           Fuzzy filter input (jj or Esc to exit)

Selection & File Operations:
  <Tab> / v / V    Multi-select / Visual select
  a                Add file or dir (end with /)
  r                Rename current file/dir
  m                Move selected (or rename single)
  c                Copy selected (or copy single)
  yy / yr / yn     Copy full / relative path / name to clipboard
  y / p            Yank / paste files via explorer register
  d                Delete (system trash by default)
  o                Open with system application

Quick Actions & Jumps:
  :                Open command mode (:q, :wq, :qa, :e, ...)
  <space>/         Grep in current directory
  <space>f / b / ? File picker / buffers / command palette
  C-t / C-c        Open terminal / cd to dir
  P                Toggle live preview
  ]g / [g          Next / prev git change
  ]d / [d          Next / prev diagnostic
  ]e / [e          Next / prev error
  ]w / [w          Next / prev warning
  C-l / q / Esc    Focus editor / close explorer";
            let popup = Popup::new("explorer-help", Text::new(help.to_string())).auto_close(true);
            compositor.replace_or_push("explorer-help", popup);
        })
    }

    // ========================================================================
    // Rendering (matching Snacks.nvim Explorer visual layout & screenshot!)
    // ========================================================================

    pub fn render(
        &mut self,
        area: Rect,
        editor_area: Rect,
        surface: &mut Surface,
        cx: &mut Context,
        focused: bool,
    ) {
        self.last_area = area;
        if area.width < 6 || area.height < 5 {
            return;
        }

        // Refresh diagnostics dynamically (fast O(diags)) so badges stay live
        self.refresh_diagnostics(cx.editor);
        let explorer_cfg = &cx.editor.config().explorer;
        if self
            .watcher
            .needs_config_resync(explorer_cfg.watch, explorer_cfg.git_status)
        {
            self.sync_watcher(cx.editor);
        }

        let theme = &cx.editor.theme;
        let bg_style = theme.get("ui.background");
        surface.set_style(area, bg_style);

        // --- 1. Top Rounded Filter Box ("Explorer", ">", "N/M") ---
        let input_area = Rect::new(area.x, area.y, area.width, 3);
        self.last_input_area = input_area;
        self.render_input_box(input_area, surface, theme, focused);

        // --- 2. File Tree List ---
        let list_area = Rect::new(
            area.x,
            area.y + 3,
            area.width,
            area.height.saturating_sub(3),
        );
        self.last_list_area = list_area;
        self.ensure_cursor_visible();
        self.render_tree_list(list_area, surface, cx.editor, focused);

        // --- 3. Optional Preview Popup (`P`) ---
        if self.show_preview && focused && editor_area.width >= 24 && editor_area.height >= 6 {
            self.render_preview(editor_area, surface, cx.editor);
        }
    }

    fn render_input_box(
        &self,
        area: Rect,
        surface: &mut Surface,
        theme: &Theme,
        focused: bool,
    ) {
        // Keep the top search bar border visibly outlined whether or not the
        // Explorer sidebar has focus (matching Snacks.nvim), using only `fg` so
        // the border sits cleanly on `ui.background` without a tinted halo.
        let border_fg = if self.input_focused && focused {
            theme
                .try_get_exact("ui.window.focus")
                .and_then(|s| s.fg)
                .or_else(|| theme.try_get("keyword").and_then(|s| s.fg))
                .unwrap_or(Color::LightBlue)
        } else {
            theme
                .try_get_exact("ui.background.separator")
                .and_then(|s| s.fg)
                .or_else(|| theme.try_get("ui.popup.info").and_then(|s| s.fg))
                .or_else(|| theme.try_get("ui.text.focus").and_then(|s| s.fg))
                .or_else(|| theme.try_get("ui.text").and_then(|s| s.fg))
                .unwrap_or(Color::Blue)
        };
        let border_style = Style::default().fg(border_fg);

        let title = if self.visual_anchor.is_some() {
            " Explorer [VIS] ".to_string()
        } else if !self.selected.is_empty() {
            format!(" Explorer [{}] ", self.selected.len())
        } else {
            " Explorer ".to_string()
        };

        // Keep `Explorer` title styling consistent whether focused or not (matching Snacks.nvim)
        let title_style = theme.get("ui.text").add_modifier(Modifier::BOLD);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style);
        block.render(area, surface);

        // Draw centered title directly on top border (matching `╭──── Explorer ────╮`)
        let title_w = title.width() as u16;
        if area.width > title_w + 2 {
            let title_x = area.x + (area.width - title_w) / 2;
            surface.set_stringn(title_x, area.y, &title, title_w as usize, title_style);
        }

        let inner = area.inner(helix_view::graphics::Margin::all(1));
        if inner.width < 3 || inner.height == 0 {
            return;
        }

        // Left `>` prompt glyph (stays consistent whether focused or not, matching Snacks.nvim)
        let prompt_style = theme
            .try_get("special")
            .or_else(|| theme.try_get("keyword"))
            .unwrap_or_else(|| Style::default().fg(Color::LightMagenta));
        surface.set_stringn(inner.x, inner.y, "> ", 2, prompt_style);

        // Right-aligned match counter e.g. "7/7"
        let count_str = format!("{}/{}", self.entries.len(), self.total_count);
        let count_width = count_str.width() as u16;
        let count_style = theme
            .try_get("ui.linenr")
            .unwrap_or_else(|| Style::default().fg(Color::Gray));
        if inner.width > count_width + 3 {
            let count_x = inner.right().saturating_sub(count_width + 1);
            surface.set_stringn(
                count_x,
                inner.y,
                &count_str,
                count_width as usize,
                count_style,
            );
        }

        // Filter query text
        let max_query_w = inner
            .width
            .saturating_sub(count_width + 4) as usize;
        if max_query_w > 0 && !self.filter_query.is_empty() {
            let text_style = theme.get("ui.text");
            let disp: &str = if self.filter_query.width() > max_query_w {
                let skip = self.filter_query.len().saturating_sub(max_query_w);
                let mut start = skip;
                while start < self.filter_query.len() && !self.filter_query.is_char_boundary(start) {
                    start += 1;
                }
                &self.filter_query[start..]
            } else {
                &self.filter_query
            };
            surface.set_stringn(inner.x + 2, inner.y, disp, max_query_w, text_style);
        }
    }

    fn render_tree_list(
        &self,
        area: Rect,
        surface: &mut Surface,
        editor: &Editor,
        focused: bool,
    ) {
        let theme = &editor.theme;
        let cfg = &editor.config().explorer;
        let use_icons = cfg.icons;
        let syn_loader = editor.syn_loader.load();

        let active_doc_path = editor
            .tree
            .try_get(editor.tree.focus)
            .and_then(|v| editor.document(v.doc))
            .and_then(|d| d.path())
            .map(canonicalize);
        let yanked_set: HashSet<&Path> = editor
            .explorer_register
            .iter()
            .map(PathBuf::as_path)
            .collect();

        let dir_style = theme
            .try_get("ui.text.directory")
            .or_else(|| theme.try_get("function"))
            .or_else(|| theme.try_get("keyword"))
            .unwrap_or_else(|| Style::default().fg(Color::LightBlue));
        let file_style = theme.get("ui.text");
        let ignored_style = theme
            .try_get("ui.linenr")
            .unwrap_or_else(|| Style::default().fg(Color::Gray));
        let tree_line_style = theme
            .try_get("ui.linenr")
            .or_else(|| theme.try_get("comment"))
            .unwrap_or_else(|| Style::default().fg(Color::Gray));

        // Cursor row highlight (subtle full-width selection bar + bright left vertical accent bar!)
        let cursor_bg_style = if focused {
            theme
                .try_get("ui.selection")
                .or_else(|| theme.try_get("ui.cursorline.primary"))
                .unwrap_or_else(|| Style::default().bg(Color::Gray))
        } else {
            theme
                .try_get("ui.cursorline.secondary")
                .or_else(|| theme.try_get("ui.cursorline.primary"))
                .unwrap_or_else(|| Style::default().bg(Color::Black))
        };
        let multi_sel_bg = theme
            .try_get("ui.selection.primary")
            .or_else(|| theme.try_get("ui.highlight"))
            .unwrap_or_else(|| Style::default().bg(Color::Blue));
        let accent_bar_style = if focused {
            theme
                .try_get("ui.cursor.primary")
                .or_else(|| theme.try_get("ui.text.focus"))
                .map(|s| {
                    // Use bright foreground for the left block bar `█`/`▌`
                    let color = s.bg.or(s.fg).unwrap_or(Color::White);
                    Style::default().fg(color)
                })
                .unwrap_or_else(|| Style::default().fg(Color::White))
        } else {
            tree_line_style
        };

        let is_filtered = !self.filter_query.trim().is_empty();
        let height = area.height as usize;

        for row_idx in 0..height {
            let entry_idx = self.scroll + row_idx;
            let y = area.y + row_idx as u16;
            let Some(entry) = self.entries.get(entry_idx) else {
                break;
            };

            let is_cursor = entry_idx == self.cursor;
            let is_selected = self.is_index_selected(entry_idx);
            let is_yanked = yanked_set.contains(entry.path.as_path());
            let is_active_doc = active_doc_path
                .as_ref()
                .is_some_and(|p| *p == entry.path);

            let row_rect = Rect::new(area.x, y, area.width, 1);
            let row_bg = if is_cursor {
                Some(cursor_bg_style)
            } else if is_selected {
                Some(multi_sel_bg)
            } else {
                None
            };
            if let Some(bg) = row_bg {
                surface.set_style(row_rect, bg);
            }

            let patch_bg = |st: Style| -> Style {
                if let Some(bg) = row_bg {
                    if let Some(bg_col) = bg.bg {
                        return st.bg(bg_col);
                    }
                }
                st
            };

            // Column 0: Left accent bar (matches screenshot!), selection marker, or margin
            if is_cursor {
                surface.set_stringn(area.x, y, "█", 1, patch_bg(accent_bar_style));
            } else if is_selected {
                let sel_marker = theme
                    .try_get("warning")
                    .unwrap_or_else(|| Style::default().fg(Color::Yellow));
                surface.set_stringn(area.x, y, "▎", 1, patch_bg(sel_marker));
            } else if is_yanked {
                let yank_style = theme
                    .try_get("diff.plus")
                    .unwrap_or_else(|| Style::default().fg(Color::Green));
                surface.set_stringn(area.x, y, "+", 1, patch_bg(yank_style));
            }

            // Compute right-aligned badges (diagnostics + git status)
            let mut right_used: u16 = 0;
            let git_st = cfg
                .git_status
                .then(|| self.git_statuses.get(&entry.path).copied())
                .flatten();
            let diag_sev = cfg
                .diagnostics
                .then(|| self.diag_severities.get(&entry.path).copied())
                .flatten();

            if let Some(st) = git_st {
                let badge = st.badge(use_icons);
                let badge_w = badge.width().max(1) as u16;
                let x = area.right().saturating_sub(badge_w + 1);
                if x > area.x + 4 {
                    surface.set_stringn(x, y, badge, badge_w as usize, patch_bg(st.style(theme)));
                    right_used += badge_w + 1;
                }
            }
            if let Some(sev) = diag_sev {
                let (glyph, style) = diagnostic_badge(sev, theme, use_icons);
                let x = area.right().saturating_sub(right_used + 2);
                if x > area.x + 4 {
                    surface.set_stringn(x, y, glyph, 2, patch_bg(style));
                    right_used += 2;
                }
            }

            let max_x = area.right().saturating_sub(right_used + 1);
            let mut x = area.x + 1;

            // Tree connectors matching `snacks.nvim` (`│ `, `├╴`, `└╴`)
            if !entry.is_root && !is_filtered {
                for &has_next in &entry.ancestor_has_next {
                    if x + 2 >= max_x {
                        break;
                    }
                    let seg = if has_next { "│ " } else { "  " };
                    surface.set_stringn(x, y, seg, 2, patch_bg(tree_line_style));
                    x += 2;
                }
                if x + 2 < max_x {
                    let branch = if entry.is_last_sibling { "└╴" } else { "├╴" };
                    surface.set_stringn(x, y, branch, 2, patch_bg(tree_line_style));
                    x += 2;
                }
            } else {
                x += 1;
            }

            // Icon (LazyVim `mini.icons` + `snacks.nvim`)
            let (icon, icon_style) =
                entry_icon(entry, cfg, dir_style, theme, Some(&syn_loader));
            let icon_w = icon.width() as u16;
            if x + icon_w < max_x {
                surface.set_stringn(x, y, &icon, icon_w as usize, patch_bg(icon_style));
                x += icon_w;
            }

            // Name
            let mut name_style = if entry.is_ignored {
                ignored_style
            } else if entry.is_dir {
                if entry.is_root || entry.is_expanded {
                    dir_style.add_modifier(Modifier::BOLD)
                } else {
                    dir_style
                }
            } else if let Some(st) = git_st {
                st.style(theme)
            } else {
                file_style
            };
            if is_active_doc {
                name_style = name_style
                    .add_modifier(Modifier::BOLD)
                    .underline_style(helix_view::graphics::UnderlineStyle::Line);
            }
            if is_cursor && focused {
                name_style = name_style.add_modifier(Modifier::BOLD);
            }

            let avail = max_x.saturating_sub(x) as usize;
            if avail > 0 {
                let display_name = if entry.is_symlink {
                    Cow::Owned(format!("{}@", entry.name))
                } else {
                    Cow::Borrowed(entry.name.as_str())
                };
                surface.set_stringn(x, y, &display_name, avail, patch_bg(name_style));
            }
        }
    }

    fn render_preview(&mut self, editor_area: Rect, surface: &mut Surface, editor: &Editor) {
        let Some(entry) = self.current_entry().cloned() else {
            return;
        };

        // Update preview cache if cursor moved to a new path
        let needs_load = self
            .preview_cache
            .as_ref()
            .is_none_or(|(p, _)| p != &entry.path);
        if needs_load {
            let preview = load_preview(&entry.path, editor);
            self.preview_cache = Some((entry.path.clone(), preview));
        }

        // Float preview neatly on the left half/60% of the editor area
        let w = ((editor_area.width as u32 * 65) / 100)
            .max(30)
            .min(editor_area.width as u32) as u16;
        let h = editor_area.height.saturating_sub(2).max(6);
        let x = match editor.config().explorer.position {
            ExplorerPosition::Left => editor_area.x + 1,
            ExplorerPosition::Right => editor_area.right().saturating_sub(w + 1),
        };
        let preview_rect = Rect::new(x, editor_area.y + 1, w.min(editor_area.width.saturating_sub(2)), h);
        if preview_rect.width < 10 || preview_rect.height < 4 {
            return;
        }

        let theme = &editor.theme;
        surface.clear_with(preview_rect, theme.get("ui.popup"));
        let title = format!(" Preview: {} ", entry.name);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.get("ui.window"))
            .title(title);
        let inner = block.inner(preview_rect);
        block.render(preview_rect, surface);

        let Some((_, preview)) = &self.preview_cache else {
            return;
        };

        match preview {
            ExplorerPreview::Document(doc) => {
                let loader = editor.syn_loader.load();
                let view_pos = ViewPosition::default();
                let text_annotations = TextAnnotations::default();
                let highlighter =
                    EditorView::doc_syntax_highlighter(doc, 0, inner.height, &loader);
                let decorations = DecorationManager::default();
                render_document(
                    surface,
                    inner,
                    doc,
                    view_pos,
                    &text_annotations,
                    highlighter,
                    Vec::new(),
                    theme,
                    decorations,
                );
            }
            ExplorerPreview::Directory(items) => {
                let cfg = &editor.config().explorer;
                let syn_loader = editor.syn_loader.load();
                let dir_style = theme
                    .try_get("ui.text.directory")
                    .unwrap_or_else(|| Style::default().fg(Color::LightBlue));
                let file_style = theme.get("ui.text");
                for (i, (item_path, name, is_dir)) in
                    items.iter().take(inner.height as usize).enumerate()
                {
                    let row_y = inner.y + i as u16;
                    let mut x = inner.x;
                    if cfg.icons {
                        let (icon, icon_st) = preview_item_icon(
                            item_path,
                            name,
                            *is_dir,
                            cfg,
                            dir_style,
                            theme,
                            Some(&syn_loader),
                        );
                        let icon_w = icon.width() as u16;
                        if x + icon_w < inner.right() {
                            surface.set_stringn(x, row_y, &icon, icon_w as usize, icon_st);
                            x += icon_w;
                        }
                    }
                    let st = if *is_dir { dir_style } else { file_style };
                    let label = if *is_dir {
                        format!("{name}/")
                    } else {
                        name.clone()
                    };
                    let avail = inner.right().saturating_sub(x) as usize;
                    if avail > 0 {
                        surface.set_stringn(x, row_y, &label, avail, st);
                    }
                }
            }
            ExplorerPreview::Binary => {
                surface.set_stringn(
                    inner.x,
                    inner.y,
                    "<Binary file>",
                    inner.width as usize,
                    theme.get("ui.text.inactive"),
                );
            }
            ExplorerPreview::LargeFile => {
                surface.set_stringn(
                    inner.x,
                    inner.y,
                    "<File too large to preview>",
                    inner.width as usize,
                    theme.get("ui.text.inactive"),
                );
            }
            ExplorerPreview::Error(msg) => {
                surface.set_stringn(
                    inner.x,
                    inner.y,
                    msg,
                    inner.width as usize,
                    theme.get("error"),
                );
            }
        }
    }

    pub fn cursor(&self) -> (Option<Position>, CursorKind) {
        if !self.open || !self.input_focused {
            return (None, CursorKind::Hidden);
        }
        let inner_x = self.last_input_area.x + 3; // border + "> "
        let inner_y = self.last_input_area.y + 1;
        let max_x = self.last_input_area.right().saturating_sub(2);
        let col = (inner_x + self.filter_query.width() as u16).min(max_x);
        (
            Some(Position::new(inner_y as usize, col as usize)),
            CursorKind::Bar,
        )
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.visual_anchor = None;
    }
}

// ============================================================================
// Helper Functions (Git Status, Icons, Preview, Trash, Recursive Copy, Terminal)
// ============================================================================

/// Compute git status badges (aggregated up to parent directories) and ignored path set
/// for `root`. Safe to invoke off the UI thread.
pub(crate) fn compute_git_status(root: &Path) -> (HashMap<PathBuf, GitStatus>, HashSet<PathBuf>) {
    let mut git_statuses: HashMap<PathBuf, GitStatus> = HashMap::new();
    let mut git_ignored: HashSet<PathBuf> = HashSet::new();

    let top_out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    let Ok(top_out) = top_out else {
        return (git_statuses, git_ignored);
    };
    if !top_out.status.success() {
        return (git_statuses, git_ignored);
    }
    let git_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());
    let git_root = canonicalize(git_root);

    let status_out = Command::new("git")
        .arg("-C")
        .arg(&git_root)
        .args(["status", "--porcelain=v1", "-z", "-uall", "--ignored=matching"])
        .output();
    let Ok(status_out) = status_out else {
        return (git_statuses, git_ignored);
    };
    if !status_out.status.success() {
        return (git_statuses, git_ignored);
    }

    let bytes = status_out.stdout;
    let mut parts = bytes.split(|&b| b == 0).peekable();
    while let Some(rec) = parts.next() {
        if rec.len() < 4 {
            continue;
        }
        let x = rec[0] as char;
        let y = rec[1] as char;
        let rel_str = String::from_utf8_lossy(&rec[3..]);
        // For rename/copy entries (`R`/`C`), git outputs an extra NUL-terminated source path
        if matches!(x, 'R' | 'C') {
            let _ = parts.next();
        }

        let abs_path = git_root.join(rel_str.trim_end_matches('/'));

        let st = match (x, y) {
            ('!', '!') => {
                git_ignored.insert(abs_path.clone());
                GitStatus::Ignored
            }
            ('?', '?') => GitStatus::Untracked,
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => GitStatus::Conflict,
            ('M' | 'A' | 'D' | 'R' | 'C', ' ') => GitStatus::Staged,
            (_, 'D') => GitStatus::Deleted,
            (_, 'R') => GitStatus::Renamed,
            (_, 'M') => GitStatus::Modified,
            (_, 'A') => GitStatus::Added,
            _ => GitStatus::Modified,
        };

        if st == GitStatus::Ignored {
            continue;
        }

        git_statuses
            .entry(abs_path.clone())
            .and_modify(|cur| *cur = (*cur).max(st))
            .or_insert(st);

        let mut parent = abs_path.parent();
        while let Some(dir) = parent {
            git_statuses
                .entry(dir.to_path_buf())
                .and_modify(|cur| *cur = (*cur).max(st))
                .or_insert(st);
            if dir == root || dir == git_root {
                break;
            }
            parent = dir.parent();
        }
    }

    (git_statuses, git_ignored)
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.left() && col < rect.right() && row >= rect.top() && row < rect.bottom()
}

fn short_dir_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn diagnostic_badge(sev: Severity, theme: &Theme, icons: bool) -> (&'static str, Style) {
    match sev {
        Severity::Error => (
            if icons { "" } else { "E" },
            theme
                .try_get("error")
                .unwrap_or_else(|| Style::default().fg(Color::Red)),
        ),
        Severity::Warning => (
            if icons { "" } else { "W" },
            theme
                .try_get("warning")
                .unwrap_or_else(|| Style::default().fg(Color::Yellow)),
        ),
        Severity::Info => (
            if icons { "" } else { "I" },
            theme
                .try_get("info")
                .unwrap_or_else(|| Style::default().fg(Color::Blue)),
        ),
        Severity::Hint => (
            if icons { "" } else { "H" },
            theme
                .try_get("hint")
                .unwrap_or_else(|| Style::default().fg(Color::Cyan)),
        ),
    }
}

fn entry_icon<'a>(
    entry: &ExplorerEntry,
    cfg: &'a SnacksExplorerConfig,
    dir_style: Style,
    theme: &Theme,
    syn_loader: Option<&SyntaxLoader>,
) -> (Cow<'a, str>, Style) {
    if !cfg.icons {
        return if entry.is_dir {
            (
                Cow::Borrowed(if entry.is_expanded { "▾ " } else { "▸ " }),
                dir_style,
            )
        } else {
            (Cow::Borrowed("  "), theme.get("ui.text"))
        };
    }

    if entry.is_dir {
        if entry.is_expanded {
            if let Some(custom) = cfg.dir_open_icon.as_deref().or(cfg.dir_icon.as_deref()) {
                return (icons::align_icon(custom), dir_style);
            }
        } else if let Some(custom) = cfg.dir_icon.as_deref() {
            return (icons::align_icon(custom), dir_style);
        }

        let dir_name = entry
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&entry.name);
        let ic = icons::directory_icon(dir_name, entry.is_expanded);
        return (icons::align_icon(ic.glyph), ic.color.style(theme));
    }

    let ic = icons::file_icon(&entry.path, &entry.name, syn_loader);
    (icons::align_icon(ic.glyph), ic.color.style(theme))
}

fn preview_item_icon<'a>(
    path: &Path,
    name: &str,
    is_dir: bool,
    cfg: &'a SnacksExplorerConfig,
    dir_style: Style,
    theme: &Theme,
    syn_loader: Option<&SyntaxLoader>,
) -> (Cow<'a, str>, Style) {
    if is_dir {
        if let Some(custom) = cfg.dir_icon.as_deref() {
            return (icons::align_icon(custom), dir_style);
        }
        let ic = icons::directory_icon(name, false);
        return (icons::align_icon(ic.glyph), ic.color.style(theme));
    }
    let ic = icons::file_icon(path, name, syn_loader);
    (icons::align_icon(ic.glyph), ic.color.style(theme))
}

fn load_preview(path: &Path, editor: &Editor) -> ExplorerPreview {
    if path.is_dir() {
        match fs::read_dir(path) {
            Ok(rd) => {
                let mut items: Vec<(PathBuf, String, bool)> = rd
                    .flatten()
                    .map(|e| {
                        let is_dir = e.file_type().is_ok_and(|ft| ft.is_dir());
                        (
                            e.path(),
                            e.file_name().to_string_lossy().into_owned(),
                            is_dir,
                        )
                    })
                    .collect();
                items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
                ExplorerPreview::Directory(items)
            }
            Err(err) => ExplorerPreview::Error(format!("Cannot read dir: {err}")),
        }
    } else {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(err) => return ExplorerPreview::Error(format!("Error: {err}")),
        };
        if meta.len() > 2 * 1024 * 1024 {
            return ExplorerPreview::LargeFile;
        }
        // Quick binary check on first 4KB
        if let Ok(mut file) = fs::File::open(path) {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            if let Ok(n) = file.read(&mut buf) {
                if buf[..n].contains(&0) {
                    return ExplorerPreview::Binary;
                }
            }
        }
        match Document::open(
            path,
            None,
            true,
            editor.config.clone(),
            editor.syn_loader.clone(),
        ) {
            Ok(doc) => ExplorerPreview::Document(Box::new(doc)),
            Err(err) => ExplorerPreview::Error(format!("Preview error: {err}")),
        }
    }
}

fn copy_recursive(src: &Path, dest: &Path) -> io::Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dest = dest.join(entry.file_name());
            copy_recursive(&child_src, &child_dest)?;
        }
        Ok(())
    } else {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dest)?;
        Ok(())
    }
}

/// Produce a non-colliding destination path inside `dest_dir` when pasting/copying.
fn unique_copy_destination(src: &Path, dest_dir: &Path) -> PathBuf {
    let file_name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "copy".to_string());
    let candidate = dest_dir.join(&file_name);
    if !candidate.exists() {
        return candidate;
    }

    let (stem, ext) = if src.is_dir() {
        (file_name.as_str(), None)
    } else {
        let s = src.file_stem().and_then(|s| s.to_str()).unwrap_or(&file_name);
        let e = src.extension().and_then(|e| e.to_str());
        (s, e)
    };

    for idx in 1..1000 {
        let suffix = if idx == 1 {
            "_copy".to_string()
        } else {
            format!("_copy{idx}")
        };
        let new_name = match ext {
            Some(e) => format!("{stem}{suffix}.{e}"),
            None => format!("{stem}{suffix}"),
        };
        let p = dest_dir.join(new_name);
        if !p.exists() {
            return p;
        }
    }
    dest_dir.join(format!("{file_name}_copy"))
}

/// Move a path to the system trash (Linux `gio trash` / `trash-put` / XDG Trash spec fallback),
/// and notify active Helix language servers about the deletion.
fn trash_path(editor: &mut Editor, path: &Path) -> io::Result<()> {
    let path = canonicalize(path);
    let is_dir = path.is_dir();

    // 1. Try `gio trash`
    let gio_ok = Command::new("gio")
        .arg("trash")
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());

    // 2. Fallback to `trash-put`
    let trash_put_ok = !gio_ok
        && Command::new("trash-put")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());

    // 3. Pure-Rust FreeDesktop XDG Trash spec fallback (`~/.local/share/Trash`)
    if !gio_ok && !trash_put_ok {
        move_to_xdg_trash(&path)?;
    }

    for ls in editor.language_servers.iter_clients() {
        if ls.is_initialized() {
            ls.did_delete(&path, is_dir);
        }
    }
    editor
        .language_servers
        .file_event_handler
        .file_changed(path);
    Ok(())
}

fn move_to_xdg_trash(path: &Path) -> io::Result<()> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Cannot locate XDG data dir"))?;

    let trash_files = data_home.join("Trash/files");
    let trash_info = data_home.join("Trash/info");
    fs::create_dir_all(&trash_files)?;
    fs::create_dir_all(&trash_info)?;

    let orig_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut trash_name = orig_name.clone();
    let mut counter = 0usize;
    while trash_files.join(&trash_name).exists()
        || trash_info.join(format!("{trash_name}.trashinfo")).exists()
    {
        counter += 1;
        trash_name = format!("{orig_name}.{ts}.{counter}");
    }

    let dest_file = trash_files.join(&trash_name);
    let info_file = trash_info.join(format!("{trash_name}.trashinfo"));

    // Write .trashinfo metadata
    let encoded_path = percent_encode_path(&path.to_string_lossy());
    let info_contents = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate=1970-01-01T00:00:00\n");
    fs::write(&info_file, info_contents)?;

    // Move across or within filesystem
    if fs::rename(path, &dest_file).is_err() {
        copy_recursive(path, &dest_file)?;
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn spawn_terminal_in_dir(editor: &mut Editor, dir: &Path) {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(term) = std::env::var("TERMINAL") {
        if !term.trim().is_empty() {
            candidates.push(term);
        }
    }
    for term in [
        "x-terminal-emulator",
        "ghostty",
        "kitty",
        "alacritty",
        "wezterm",
        "foot",
        "gnome-terminal",
        "konsole",
        "xfce4-terminal",
        "xterm",
    ] {
        candidates.push(term.to_string());
    }

    for term in candidates {
        let mut cmd = Command::new(&term);
        cmd.current_dir(dir);
        if term == "wezterm" {
            cmd.args(["start", "--cwd"]).arg(dir);
        } else if term == "kitty" {
            cmd.arg("--directory").arg(dir);
        } else if term == "alacritty" {
            cmd.arg("--working-directory").arg(dir);
        }
        if cmd.spawn().is_ok() {
            editor.set_status(format!("Opened {term} in {}", dir.display()));
            return;
        }
    }
    editor.set_error("No terminal emulator found (set $TERMINAL to configure)");
}

fn schedule_explorer_reveal(cx: &mut Context, target: PathBuf) {
    let cb = async move {
        let call = crate::job::Callback::EditorCompositor(Box::new(
            move |editor: &mut Editor, compositor: &mut Compositor| {
                if let Some(ev) = compositor.find::<EditorView>() {
                    ev.explorer.reveal(editor, &target);
                }
            },
        ));
        Ok(call)
    };
    cx.jobs.callback(cb);
}

fn schedule_explorer_refresh_and_clear_selection(cx: &mut Context) {
    let cb = async move {
        let call = crate::job::Callback::EditorCompositor(Box::new(
            move |editor: &mut Editor, compositor: &mut Compositor| {
                if let Some(ev) = compositor.find::<EditorView>() {
                    ev.explorer.clear_selection();
                    ev.explorer.refresh(editor);
                }
            },
        ));
        Ok(call)
    };
    cx.jobs.callback(cb);
}

/// Suppress unused import warnings when Event isn't referenced directly.
const _: Option<Event> = None;

#[cfg(test)]
mod tests {
    use super::*;

    fn theme_from_toml(src: &str) -> Theme {
        let value: toml::Value = toml::from_str(src).expect("valid theme toml");
        Theme::from(value)
    }

    #[test]
    fn input_box_border_stays_visible_when_unfocused() {
        // Mirrors catppuccin_mocha_nvim: ui.window matches ui.background.bg (crust),
        // while ui.background.separator defines the visible lavender border.
        let theme = theme_from_toml(
            r##"
            "ui.background" = { fg = "text", bg = "crust" }
            "ui.background.separator" = { fg = "lavender" }
            "ui.popup" = { fg = "text", bg = "mantle" }
            "ui.window" = { fg = "crust" }
            "ui.text" = "text"
            "ui.text.inactive" = { fg = "overlay1" }
            "ui.linenr" = { fg = "surface1" }
            "special" = { fg = "pink" }
            "keyword" = { fg = "mauve" }

            [palette]
            crust = "#11111b"
            mantle = "#181825"
            surface1 = "#45475a"
            text = "#cdd6f4"
            overlay1 = "#7f849c"
            lavender = "#b4befe"
            pink = "#f5c2e7"
            mauve = "#cba6f7"
            "##,
        );

        let mut explorer = SnacksExplorer::new();
        let area = Rect::new(0, 0, 30, 3);
        let bg_style = theme.get("ui.background");

        let mut focused_surface = Surface::empty(area);
        focused_surface.set_style(area, bg_style);
        explorer.render_input_box(area, &mut focused_surface, &theme, true);

        let mut unfocused_surface = Surface::empty(area);
        unfocused_surface.set_style(area, bg_style);
        explorer.render_input_box(area, &mut unfocused_surface, &theme, false);

        let expected_fg = Color::Rgb(0xb4, 0xbe, 0xfe);
        let expected_bg = Color::Rgb(0x11, 0x11, 0x1b);
        let expected_title_fg = Color::Rgb(0xcd, 0xd6, 0xf4);
        let expected_prompt_fg = Color::Rgb(0xf5, 0xc2, 0xe7);
        // " Explorer " is 10 cols wide centered in 30 cols -> starts at x=10, 'E' at x=11.
        let title_e_x = (area.width - " Explorer ".len() as u16) / 2 + 1;

        for (label, surf) in [("focused", &focused_surface), ("unfocused", &unfocused_surface)] {
            let corner = &surf[(0, 0)];
            assert_eq!(corner.symbol.as_str(), "╭", "{label}: expected rounded top-left border");
            assert_eq!(corner.fg, expected_fg, "{label}: border fg should stay visible");
            assert_eq!(corner.bg, expected_bg, "{label}: border should preserve sidebar bg");

            let title_cell = &surf[(title_e_x, 0)];
            assert_eq!(title_cell.symbol.as_str(), "E", "{label}: expected Explorer title");
            assert_eq!(title_cell.fg, expected_title_fg, "{label}: title fg should not dim");
            assert!(
                title_cell.modifier.contains(Modifier::BOLD),
                "{label}: title modifier should stay consistent"
            );

            let prompt_cell = &surf[(1, 1)];
            assert_eq!(prompt_cell.symbol.as_str(), ">", "{label}: expected > prompt");
            assert_eq!(prompt_cell.fg, expected_prompt_fg, "{label}: > fg should not dim");
        }

        // Typing in the search input should highlight with `keyword` rather than falling
        // back from `ui.window.focus` to dark `ui.window`.
        explorer.input_focused = true;
        let mut input_surface = Surface::empty(area);
        input_surface.set_style(area, bg_style);
        explorer.render_input_box(area, &mut input_surface, &theme, true);
        assert_eq!(input_surface[(0, 0)].fg, Color::Rgb(0xcb, 0xa6, 0xf7));
        assert_eq!(input_surface[(0, 0)].bg, expected_bg);

        // If explorer loses focus while input_focused was still set, keep normal border fg.
        let mut blurred_input_surface = Surface::empty(area);
        blurred_input_surface.set_style(area, bg_style);
        explorer.render_input_box(area, &mut blurred_input_surface, &theme, false);
        assert_eq!(blurred_input_surface[(0, 0)].fg, expected_fg);
    }

    #[test]
    fn input_box_border_falls_back_cleanly_without_separator_scope() {
        // Mirrors stock catppuccin_mocha: no ui.background.separator, dark ui.window.
        let theme = theme_from_toml(
            r##"
            "ui.background" = { fg = "text", bg = "base" }
            "ui.popup" = { fg = "text", bg = "surface0" }
            "ui.window" = { fg = "crust" }
            "ui.text" = "text"

            [palette]
            crust = "#11111b"
            base = "#1e1e2e"
            surface0 = "#313244"
            text = "#cdd6f4"
            "##,
        );

        let explorer = SnacksExplorer::new();
        let area = Rect::new(0, 0, 30, 3);
        let mut surface = Surface::empty(area);
        surface.set_style(area, theme.get("ui.background"));
        explorer.render_input_box(area, &mut surface, &theme, false);

        assert_eq!(surface[(0, 0)].fg, Color::Rgb(0xcd, 0xd6, 0xf4));
        assert_eq!(surface[(0, 0)].bg, Color::Rgb(0x1e, 0x1e, 0x2e));
    }

    #[test]
    fn explorer_uses_mini_icons_and_custom_dir_icon_override() {
        let theme = theme_from_toml(
            r##"
            "ui.text" = "text"
            "ui.text.directory" = "lavender"
            "constructor" = "sapphire"
            "constant" = "peach"
            "keyword" = "mauve"
            "string" = "green"

            [palette]
            text = "#cdd6f4"
            lavender = "#b4befe"
            sapphire = "#74c7ec"
            peach = "#fab387"
            mauve = "#cba6f7"
            green = "#a6e3a1"
            "##,
        );
        let dir_style = theme.get("ui.text.directory");
        let cfg = SnacksExplorerConfig::default();

        let make_entry = |name: &str, is_dir: bool, is_expanded: bool| ExplorerEntry {
            path: PathBuf::from(name),
            name: name.to_string(),
            is_dir,
            is_symlink: false,
            is_root: false,
            is_expanded,
            is_ignored: false,
            depth: 0,
            ancestor_has_next: Vec::new(),
            is_last_sibling: true,
        };

        // Rust file uses mini.icons glyph & themed orange (peach)
        let (rs_glyph, rs_style) =
            entry_icon(&make_entry("main.rs", false, false), &cfg, dir_style, &theme, None);
        assert_eq!(rs_glyph.as_ref(), "󱘗 ");
        assert_eq!(rs_style.fg, Some(Color::Rgb(0xfa, 0xb3, 0x87)));

        // Special directory `src` uses mini.icons purple closed and snacks open folder
        let (src_closed, src_style) =
            entry_icon(&make_entry("src", true, false), &cfg, dir_style, &theme, None);
        assert_eq!(src_closed.as_ref(), "󰴉 ");
        assert_eq!(src_style.fg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));

        let (src_open, src_open_style) =
            entry_icon(&make_entry("src", true, true), &cfg, dir_style, &theme, None);
        assert_eq!(src_open.as_ref(), "󰝰 ");
        assert_eq!(src_open_style.fg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));

        // Custom `dir_icon` override (e.g. Yazi-style ``) applies uniformly with `dir_style`
        let custom_cfg = SnacksExplorerConfig {
            dir_icon: Some("".to_string()),
            ..Default::default()
        };
        let (custom_closed, custom_style) =
            entry_icon(&make_entry("src", true, false), &custom_cfg, dir_style, &theme, None);
        assert_eq!(custom_closed.as_ref(), " ");
        assert_eq!(custom_style, dir_style);
        let (custom_open, _) =
            entry_icon(&make_entry("src", true, true), &custom_cfg, dir_style, &theme, None);
        assert_eq!(custom_open.as_ref(), " ");

        // Explicit `dir_open_icon` overrides only open state
        let split_cfg = SnacksExplorerConfig {
            dir_icon: Some("".to_string()),
            dir_open_icon: Some("".to_string()),
            ..Default::default()
        };
        assert_eq!(
            entry_icon(&make_entry("src", true, false), &split_cfg, dir_style, &theme, None)
                .0
                .as_ref(),
            " "
        );
        assert_eq!(
            entry_icon(&make_entry("src", true, true), &split_cfg, dir_style, &theme, None)
                .0
                .as_ref(),
            " "
        );

        // `icons = false` uses plain arrows
        let no_icons_cfg = SnacksExplorerConfig {
            icons: false,
            ..Default::default()
        };
        assert_eq!(
            entry_icon(&make_entry("src", true, false), &no_icons_cfg, dir_style, &theme, None)
                .0
                .as_ref(),
            "▸ "
        );
        assert_eq!(
            entry_icon(&make_entry("main.rs", false, false), &no_icons_cfg, dir_style, &theme, None)
                .0
                .as_ref(),
            "  "
        );

        // Git badges switch cleanly between Snacks icons and ASCII
        assert_eq!(GitStatus::Modified.badge(true), "○");
        assert_eq!(GitStatus::Staged.badge(true), "●");
        assert_eq!(GitStatus::Added.badge(true), "");
        assert_eq!(GitStatus::Deleted.badge(true), "");
        assert_eq!(GitStatus::Modified.badge(false), "M");
        assert_eq!(GitStatus::Staged.badge(false), "S");
    }
}
