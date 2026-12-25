//! Low-overhead OS-native filesystem watcher for the docked file explorer.
//!
//! Inspired by `snacks.nvim`'s `snacks/explorer/watch.lua`:
//! - **Zero polling**: on Linux uses `inotify(7)` + `eventfd(2)` + `poll(2)`, sleeping in
//!   the kernel at 0% CPU until an actual filesystem event arrives.
//! - **Non-recursive, visibility-scoped watches**: watches *only* the explorer root and
//!   currently visible expanded directories (never recursively traversing `target/` or
//!   `node_modules/`), plus at most 2 `.git` metadata watches (`<git-dir>` and the active
//!   branch ref directory) when `git_status` is enabled.
//! - **Bounded debouncing**: coalesces bursts (`rm -rf`, `git checkout`, atomic saves) over
//!   a 100ms trailing window (capped at 300ms max latency) into a single refresh batch.
//! - **Off-UI-thread git status**: computes `git status` on Tokio's blocking pool before
//!   dispatching the snapshot back to the editor event loop via [`crate::job::dispatch`].
//! - **Clean teardown**: drops all watches immediately when the explorer closes and joins
//!   its dormant worker thread cleanly on [`Drop`].

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::explorer::{compute_git_status, GitStatus};

/// Desired watch configuration synchronized from [`super::explorer::SnacksExplorer`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WatchSpec {
    /// Current explorer root directory (or `None` when explorer is closed / watching disabled).
    pub root: Option<PathBuf>,
    /// Currently visible expanded directories to watch (always includes `root` when open).
    pub tree_dirs: HashSet<PathBuf>,
    /// Resolved `.git` metadata directory (supports normal repos, worktrees, and submodules).
    pub git_dir: Option<PathBuf>,
    /// Whether git status badges are enabled.
    pub git_status: bool,
    /// Whether file content close-writes (`IN_CLOSE_WRITE`) should be watched (e.g. git or live preview).
    pub watch_file_writes: bool,
    /// Whether hidden dotfiles are currently displayed.
    pub show_hidden: bool,
}

/// Coalesced filesystem change batch delivered back to the UI thread.
#[derive(Debug)]
pub(crate) struct WatchBatch {
    pub root: PathBuf,
    pub tree_dirty: bool,
    pub git_update: Option<(HashMap<PathBuf, GitStatus>, HashSet<PathBuf>)>,
    pub written_paths: Vec<PathBuf>,
}

/// Discover the `.git` directory for `start` in pure Rust (no subprocess).
/// Handles standard `.git/` directories as well as worktree/submodule `.git` pointer files.
pub(crate) fn find_git_dir(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            if let Ok(contents) = fs::read_to_string(&dot_git) {
                if let Some(rest) = contents
                    .lines()
                    .next()
                    .and_then(|l| l.trim().strip_prefix("gitdir:"))
                {
                    let raw = PathBuf::from(rest.trim());
                    let resolved = if raw.is_absolute() {
                        raw
                    } else {
                        dir.join(raw)
                    };
                    if resolved.is_dir() {
                        return Some(resolved);
                    }
                }
            }
        }
        cur = dir.parent();
    }
    None
}

/// Read `<git_dir>/HEAD` and return `(parent_dir, ref_leaf_name)` for a symbolic ref
/// like `ref: refs/heads/main` so `git commit` updates are detected without watching
/// all of `.git/refs/` recursively.
fn resolve_head_ref_watch(git_dir: &Path) -> Option<(PathBuf, String)> {
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let rel_ref = head.trim().strip_prefix("ref:")?.trim();
    if rel_ref.is_empty() {
        return None;
    }
    // Worktrees store shared refs in `commondir` if present; fall back to `git_dir`.
    let base_git_dir = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|s| {
            let p = PathBuf::from(s.trim());
            if p.is_absolute() {
                p
            } else {
                git_dir.join(p)
            }
        })
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| git_dir.to_path_buf());

    let ref_path = base_git_dir.join(rel_ref);
    let parent = ref_path.parent()?.to_path_buf();
    let leaf = ref_path.file_name()?.to_str()?.to_string();
    if parent.is_dir() {
        Some((parent, leaf))
    } else {
        None
    }
}

/// Trigger an off-UI-thread refresh batch (used by `FocusGained` fallback on non-Linux or
/// network mounts where `inotify` cannot observe server-side mutations).
pub(crate) fn spawn_background_refresh(root: PathBuf, git_status: bool) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    rt.spawn(async move {
        let git_update = if git_status {
            let r = root.clone();
            tokio::task::spawn_blocking(move || compute_git_status(&r))
                .await
                .ok()
        } else {
            None
        };
        let batch = WatchBatch {
            root,
            tree_dirty: true,
            git_update,
            written_paths: Vec::new(),
        };
        crate::job::dispatch(move |editor, compositor| {
            if let Some(ev) = compositor.find::<crate::ui::EditorView>() {
                ev.explorer.apply_watch_batch(editor, batch);
            }
        })
        .await;
    });
}

// ============================================================================
// Linux Native Implementation (`inotify` + `eventfd` + `poll`)
// ============================================================================

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;

    /// Trailing debounce window matching `snacks.nvim`'s 100ms batch timer.
    const DEBOUNCE_DELAY: Duration = Duration::from_millis(100);
    /// Upper bound on debounce deferral under continuous external filesystem bursts.
    const MAX_DEBOUNCE_WAIT: Duration = Duration::from_millis(300);

    const TREE_STRUCTURAL_MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;

    const TREE_BASE_MASK: u32 = TREE_STRUCTURAL_MASK | libc::IN_ONLYDIR | libc::IN_EXCL_UNLINK;

    const GIT_META_MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_TO
        | libc::IN_CLOSE_WRITE
        | libc::IN_ONLYDIR
        | libc::IN_EXCL_UNLINK;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WatchRole {
        Tree,
        GitDir,
        GitRefDir,
    }

    #[derive(Debug, Clone)]
    struct WatchRecord {
        paths: HashSet<PathBuf>,
        roles: u8, // bitmask: 1=Tree, 2=GitDir, 4=GitRefDir
        mask: u32,
    }

    impl WatchRecord {
        fn has_role(&self, role: WatchRole) -> bool {
            (self.roles & role_bit(role)) != 0
        }
    }

    fn role_bit(role: WatchRole) -> u8 {
        match role {
            WatchRole::Tree => 1,
            WatchRole::GitDir => 2,
            WatchRole::GitRefDir => 4,
        }
    }

    struct SharedState {
        desired: WatchSpec,
        spec_dirty: bool,
        shutdown: bool,
    }

    type EventSink = Arc<dyn Fn(PendingBatch, WatchSpec) + Send + Sync>;

    #[derive(Debug, Default)]
    struct PendingBatch {
        tree_dirty: bool,
        git_dirty: bool,
        head_changed: bool,
        written_paths: HashSet<PathBuf>,
    }

    impl PendingBatch {
        fn is_dirty(&self) -> bool {
            self.tree_dirty || self.git_dirty || !self.written_paths.is_empty()
        }
    }

    pub(crate) struct ExplorerWatcher {
        last_spec: WatchSpec,
        shared: Arc<Mutex<SharedState>>,
        wake_fd: Option<Arc<OwnedFd>>,
        worker: Option<JoinHandle<()>>,
        custom_sink: Option<EventSink>,
        debounce_delay: Duration,
        max_debounce_wait: Duration,
    }

    impl ExplorerWatcher {
        pub fn new() -> Self {
            Self {
                last_spec: WatchSpec::default(),
                shared: Arc::new(Mutex::new(SharedState {
                    desired: WatchSpec::default(),
                    spec_dirty: false,
                    shutdown: false,
                })),
                wake_fd: None,
                worker: None,
                custom_sink: None,
                debounce_delay: DEBOUNCE_DELAY,
                max_debounce_wait: MAX_DEBOUNCE_WAIT,
            }
        }

        #[cfg(test)]
        pub fn with_test_sink(
            debounce_delay: Duration,
            sink: impl Fn(bool, bool, Vec<PathBuf>) + Send + Sync + 'static,
        ) -> Self {
            let mut w = Self::new();
            w.debounce_delay = debounce_delay;
            w.max_debounce_wait = debounce_delay * 3;
            w.custom_sink = Some(Arc::new(move |batch, _spec| {
                sink(
                    batch.tree_dirty,
                    batch.git_dirty,
                    batch.written_paths.into_iter().collect(),
                );
            }));
            w
        }

        pub fn sync(&mut self, spec: WatchSpec) {
            if spec == self.last_spec {
                return;
            }
            let has_watches = !spec.tree_dirs.is_empty() || spec.git_dir.is_some();
            self.last_spec = spec.clone();

            // Lazy spawn: never allocate a thread or fds if the explorer hasn't watched anything yet.
            if self.worker.is_none() {
                if !has_watches {
                    return;
                }
                if let Err(err) = self.start_worker() {
                    log::warn!("explorer file watcher unavailable: {err}");
                    return;
                }
            }

            {
                let mut guard = self.shared.lock();
                guard.desired = spec;
                guard.spec_dirty = true;
            }
            self.signal_wake();
        }

        pub fn clear(&mut self) {
            self.sync(WatchSpec::default());
        }

        pub fn needs_config_resync(&self, watch: bool, git_status: bool) -> bool {
            let currently_watching = self.last_spec.root.is_some();
            if watch != currently_watching {
                return true;
            }
            watch && self.last_spec.git_status != git_status
        }

        fn start_worker(&mut self) -> io::Result<()> {
            // SAFETY: `inotify_init1` with valid flags returns a new fd or -1 with errno.
            let raw_inotify = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw_inotify < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw_inotify` is a freshly created owned fd.
            let inotify_fd = unsafe { OwnedFd::from_raw_fd(raw_inotify) };

            // SAFETY: `eventfd` with valid flags returns a new fd or -1 with errno.
            let raw_wake = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            if raw_wake < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw_wake` is a freshly created owned fd.
            let wake_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw_wake) });

            let sink: EventSink = if let Some(custom) = &self.custom_sink {
                custom.clone()
            } else {
                let rt = tokio::runtime::Handle::try_current().ok();
                let seq = Arc::new(AtomicU64::new(0));
                Arc::new(move |batch: PendingBatch, spec: WatchSpec| {
                    let Some(root) = spec.root else { return };
                    let Some(rt) = &rt else { return };
                    let my_seq = seq.fetch_add(1, Ordering::SeqCst) + 1;
                    let seq_ref = seq.clone();
                    let need_git = spec.git_status && (batch.git_dirty || batch.tree_dirty);
                    let tree_dirty = batch.tree_dirty;
                    let written_paths: Vec<PathBuf> = batch.written_paths.into_iter().collect();

                    rt.spawn(async move {
                        let git_update = if need_git {
                            let r = root.clone();
                            let computed =
                                tokio::task::spawn_blocking(move || compute_git_status(&r))
                                    .await
                                    .ok();
                            // If a newer batch superseded us while git ran, let the newer batch win
                            // unless we also carry a structural tree change.
                            if seq_ref.load(Ordering::SeqCst) != my_seq && !tree_dirty {
                                return;
                            }
                            computed
                        } else {
                            None
                        };

                        let payload = WatchBatch {
                            root,
                            tree_dirty,
                            git_update,
                            written_paths,
                        };
                        crate::job::dispatch(move |editor, compositor| {
                            if let Some(ev) = compositor.find::<crate::ui::EditorView>() {
                                ev.explorer.apply_watch_batch(editor, payload);
                            }
                        })
                        .await;
                    });
                })
            };

            let shared = self.shared.clone();
            let wake_clone = wake_fd.clone();
            let debounce_delay = self.debounce_delay;
            let max_debounce_wait = self.max_debounce_wait;

            let handle = thread::Builder::new()
                .name("hevi-explorer-watch".to_string())
                .spawn(move || {
                    run_inotify_loop(
                        inotify_fd,
                        wake_clone,
                        shared,
                        sink,
                        debounce_delay,
                        max_debounce_wait,
                    );
                })?;

            self.wake_fd = Some(wake_fd);
            self.worker = Some(handle);
            Ok(())
        }

        fn signal_wake(&self) {
            if let Some(fd) = &self.wake_fd {
                let val: u64 = 1;
                // SAFETY: writing an 8-byte u64 to an EFD_NONBLOCK eventfd is safe and non-blocking.
                unsafe {
                    libc::write(
                        fd.as_raw_fd(),
                        (&val as *const u64).cast::<libc::c_void>(),
                        std::mem::size_of::<u64>(),
                    );
                }
            }
        }
    }

    impl Drop for ExplorerWatcher {
        fn drop(&mut self) {
            {
                let mut guard = self.shared.lock();
                guard.shutdown = true;
                guard.desired = WatchSpec::default();
                guard.spec_dirty = true;
            }
            self.signal_wake();
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    struct InotifyState {
        fd: OwnedFd,
        path_to_wd: HashMap<PathBuf, i32>,
        wd_to_rec: HashMap<i32, WatchRecord>,
        active_spec: WatchSpec,
        head_ref_dir: Option<PathBuf>,
        head_ref_leaf: Option<String>,
    }

    impl InotifyState {
        fn new(fd: OwnedFd) -> Self {
            Self {
                fd,
                path_to_wd: HashMap::new(),
                wd_to_rec: HashMap::new(),
                active_spec: WatchSpec::default(),
                head_ref_dir: None,
                head_ref_leaf: None,
            }
        }

        fn apply_spec(&mut self, spec: WatchSpec) {
            self.active_spec = spec;
            self.reconcile_watches();
        }

        fn reconcile_watches(&mut self) {
            // Re-resolve active HEAD branch ref parent dir if watching git metadata.
            let (head_ref_dir, head_ref_leaf) = if self.active_spec.git_status {
                self.active_spec
                    .git_dir
                    .as_deref()
                    .and_then(resolve_head_ref_watch)
                    .map(|(d, l)| (Some(d), Some(l)))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            self.head_ref_dir = head_ref_dir.clone();
            self.head_ref_leaf = head_ref_leaf;

            let tree_mask = if self.active_spec.watch_file_writes {
                TREE_BASE_MASK | libc::IN_CLOSE_WRITE
            } else {
                TREE_BASE_MASK
            };

            // Build desired path -> (role_bits, mask) map.
            let mut desired_paths: HashMap<PathBuf, (u8, u32)> = HashMap::new();
            for dir in &self.active_spec.tree_dirs {
                let entry = desired_paths.entry(dir.clone()).or_insert((0, 0));
                entry.0 |= role_bit(WatchRole::Tree);
                entry.1 |= tree_mask;
            }
            if self.active_spec.git_status {
                if let Some(git_dir) = &self.active_spec.git_dir {
                    let entry = desired_paths.entry(git_dir.clone()).or_insert((0, 0));
                    entry.0 |= role_bit(WatchRole::GitDir);
                    entry.1 |= GIT_META_MASK;
                }
                if let Some(ref_dir) = head_ref_dir {
                    let entry = desired_paths.entry(ref_dir).or_insert((0, 0));
                    entry.0 |= role_bit(WatchRole::GitRefDir);
                    entry.1 |= GIT_META_MASK;
                }
            }

            // 1. Remove paths no longer desired.
            let stale_paths: Vec<PathBuf> = self
                .path_to_wd
                .keys()
                .filter(|p| !desired_paths.contains_key(*p))
                .cloned()
                .collect();

            for path in stale_paths {
                if let Some(wd) = self.path_to_wd.remove(&path) {
                    let remove_wd = if let Some(rec) = self.wd_to_rec.get_mut(&wd) {
                        rec.paths.remove(&path);
                        rec.paths.is_empty()
                    } else {
                        false
                    };
                    if remove_wd {
                        self.wd_to_rec.remove(&wd);
                        // SAFETY: `self.fd` is a valid inotify fd and `wd` is owned by it.
                        unsafe {
                            libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
                        }
                    }
                }
            }

            // 2. Ensure every desired path has an active wd, merging roles & masks per inode/wd.
            let mut updated_wds: HashMap<i32, WatchRecord> = HashMap::new();
            let mut installed_masks: HashMap<i32, u32> = self
                .wd_to_rec
                .iter()
                .map(|(&wd, rec)| (wd, rec.mask))
                .collect();

            for (path, (roles, mask)) in desired_paths {
                let wd_opt = if let Some(&wd) = self.path_to_wd.get(&path) {
                    Some(wd)
                } else if let Some(wd) = self.add_or_update_watch(&path, mask) {
                    self.path_to_wd.insert(path.clone(), wd);
                    installed_masks.insert(wd, mask);
                    Some(wd)
                } else {
                    None
                };

                if let Some(wd) = wd_opt {
                    let entry = updated_wds.entry(wd).or_insert_with(|| WatchRecord {
                        paths: HashSet::new(),
                        roles: 0,
                        mask: 0,
                    });
                    entry.paths.insert(path);
                    entry.roles |= roles;
                    entry.mask |= mask;
                }
            }

            // 3. Reconcile kernel masks once per wd whose final merged mask changed.
            for (&wd, rec) in &updated_wds {
                if installed_masks.get(&wd) != Some(&rec.mask) {
                    if let Some(rep_path) = rec.paths.iter().next() {
                        let _ = self.add_or_update_watch(rep_path, rec.mask);
                    }
                }
            }
            self.wd_to_rec = updated_wds;
        }

        fn add_or_update_watch(&self, path: &Path, mask: u32) -> Option<i32> {
            let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
            // SAFETY: `self.fd` is a valid inotify fd and `c_path` is a valid NUL-terminated string.
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_path.as_ptr(), mask) };
            if wd < 0 {
                let err = io::Error::last_os_error();
                log::debug!("inotify_add_watch({:?}) failed: {err}", path);
                None
            } else {
                Some(wd)
            }
        }

        fn remove_ignored_wd(&mut self, wd: i32) {
            if let Some(rec) = self.wd_to_rec.remove(&wd) {
                for p in rec.paths {
                    if self.path_to_wd.get(&p) == Some(&wd) {
                        self.path_to_wd.remove(&p);
                    }
                }
            }
        }

        fn handle_event(&mut self, wd: i32, mask: u32, name: Option<&OsStr>, pending: &mut PendingBatch) {
            if (mask & libc::IN_Q_OVERFLOW) != 0 {
                pending.tree_dirty = true;
                if self.active_spec.git_status {
                    pending.git_dirty = true;
                }
                return;
            }
            if (mask & libc::IN_IGNORED) != 0 {
                self.remove_ignored_wd(wd);
                return;
            }

            let Some(rec) = self.wd_to_rec.get(&wd) else {
                return;
            };
            let name_str = name.and_then(|n| n.to_str());

            // 1. Tree directory events
            if rec.has_role(WatchRole::Tree) {
                let is_self_event = (mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)) != 0;
                let is_structural = (mask & TREE_STRUCTURAL_MASK) != 0;
                let is_close_write = (mask & libc::IN_CLOSE_WRITE) != 0;

                if is_self_event {
                    pending.tree_dirty = true;
                    if self.active_spec.git_status {
                        pending.git_dirty = true;
                    }
                } else {
                    // Skip hidden dotfile noise when hidden files aren't shown (except `.gitignore`/`.ignore`)
                    let ignore_hidden_noise = !self.active_spec.show_hidden
                        && name_str.is_some_and(|n| {
                            n.starts_with('.') && n != ".gitignore" && n != ".ignore"
                        });

                    if !ignore_hidden_noise {
                        if is_structural {
                            pending.tree_dirty = true;
                            if self.active_spec.git_status {
                                pending.git_dirty = true;
                            }
                        } else if is_close_write && name_str != Some(".git") {
                            if self.active_spec.git_status {
                                pending.git_dirty = true;
                            }
                            if let Some(fname) = name {
                                for dir in &rec.paths {
                                    if self.active_spec.tree_dirs.contains(dir) {
                                        pending.written_paths.insert(dir.join(fname));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 2. `.git` metadata events (index, HEAD, merge/rebase state)
            if rec.has_role(WatchRole::GitDir) {
                if let Some(fname) = name_str {
                    if matches!(
                        fname,
                        "index"
                            | "HEAD"
                            | "MERGE_HEAD"
                            | "REBASE_HEAD"
                            | "CHERRY_PICK_HEAD"
                            | "ORIG_HEAD"
                            | "packed-refs"
                    ) {
                        pending.git_dirty = true;
                        if fname == "HEAD" {
                            pending.head_changed = true;
                        }
                    }
                }
            }

            // 3. `.git/refs/heads/<current_branch>` events (detects `git commit` immediately)
            if rec.has_role(WatchRole::GitRefDir) {
                if let (Some(fname), Some(expected)) = (name_str, self.head_ref_leaf.as_deref()) {
                    if fname == expected {
                        pending.git_dirty = true;
                    }
                }
            }
        }
    }

    #[repr(C, align(8))]
    struct AlignedBuf([u8; 8192]);

    fn drain_wake_fd(fd: i32) {
        let mut buf: u64 = 0;
        // SAFETY: draining an 8-byte u64 from an EFD_NONBLOCK eventfd.
        loop {
            let n = unsafe {
                libc::read(
                    fd,
                    (&mut buf as *mut u64).cast::<libc::c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    fn drain_inotify(state: &mut InotifyState, pending: &mut PendingBatch) {
        let mut buf = AlignedBuf([0u8; 8192]);
        let header_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            // SAFETY: reading into valid mutable buffer from non-blocking inotify fd.
            let n = unsafe {
                libc::read(
                    state.fd.as_raw_fd(),
                    buf.0.as_mut_ptr().cast::<libc::c_void>(),
                    buf.0.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // EAGAIN / EWOULDBLOCK -> drained completely
                break;
            }
            if n == 0 {
                break;
            }

            let total = n as usize;
            let mut offset = 0usize;
            while offset + header_size <= total {
                // SAFETY: `offset + header_size <= total <= buf.0.len()`.
                let ev = unsafe {
                    std::ptr::read_unaligned(
                        buf.0.as_ptr().add(offset).cast::<libc::inotify_event>(),
                    )
                };
                let name_len = ev.len as usize;
                let next_offset = offset.saturating_add(header_size).saturating_add(name_len);
                if next_offset > total {
                    break;
                }
                let name = if name_len > 0 {
                    let slice = &buf.0[offset + header_size..next_offset];
                    let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                    (nul > 0).then(|| OsStr::from_bytes(&slice[..nul]))
                } else {
                    None
                };

                state.handle_event(ev.wd, ev.mask, name, pending);
                offset = next_offset;
            }
        }
    }

    fn run_inotify_loop(
        inotify_fd: OwnedFd,
        wake_fd: Arc<OwnedFd>,
        shared: Arc<Mutex<SharedState>>,
        sink: EventSink,
        debounce_delay: Duration,
        max_debounce_wait: Duration,
    ) {
        let mut state = InotifyState::new(inotify_fd);
        let mut pending = PendingBatch::default();
        let mut debounce_deadline: Option<Instant> = None;
        let mut max_deadline: Option<Instant> = None;

        loop {
            // 1. Apply any pending spec update or shutdown request.
            let spec_update = {
                let mut guard = shared.lock();
                if guard.shutdown {
                    break;
                }
                if guard.spec_dirty {
                    guard.spec_dirty = false;
                    Some(guard.desired.clone())
                } else {
                    None
                }
            };
            if let Some(spec) = spec_update {
                state.apply_spec(spec);
            }

            // 2. Compute poll timeout: -1 (infinite sleep!) when idle, or remaining debounce ms.
            let timeout_ms: i32 = match (debounce_deadline, max_deadline) {
                (Some(d1), Some(d2)) => {
                    let target = d1.min(d2);
                    let now = Instant::now();
                    if now >= target {
                        0
                    } else {
                        target
                            .duration_since(now)
                            .as_millis()
                            .clamp(1, i32::MAX as u128) as i32
                    }
                }
                _ => -1,
            };

            let mut pollfds = [
                libc::pollfd {
                    fd: state.fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // SAFETY: `pollfds` points to a valid 2-element array of `libc::pollfd`.
            let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("explorer watcher poll failed: {err}");
                break;
            }

            if (pollfds[1].revents & libc::POLLIN) != 0 {
                drain_wake_fd(wake_fd.as_raw_fd());
            }

            if (pollfds[0].revents & libc::POLLIN) != 0 {
                let was_dirty = pending.is_dirty();
                drain_inotify(&mut state, &mut pending);

                if pending.head_changed {
                    pending.head_changed = false;
                    state.reconcile_watches();
                }

                if pending.is_dirty() {
                    let now = Instant::now();
                    debounce_deadline = Some(now + debounce_delay);
                    if !was_dirty {
                        max_deadline = Some(now + max_debounce_wait);
                    }
                }
            }

            // 3. Flush coalesced batch once debounce window (or max-wait cap) elapses.
            if let (Some(d1), Some(d2)) = (debounce_deadline, max_deadline) {
                if Instant::now() >= d1.min(d2) {
                    debounce_deadline = None;
                    max_deadline = None;
                    let batch = std::mem::take(&mut pending);
                    if batch.is_dirty() && state.active_spec.root.is_some() {
                        sink(batch, state.active_spec.clone());
                    }
                }
            }
        }
    }
}

// ============================================================================
// Non-Linux Fallback (relies on `FocusGained` + manual `u` refresh)
// ============================================================================

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::*;

    pub(crate) struct ExplorerWatcher;

    impl ExplorerWatcher {
        pub fn new() -> Self {
            Self
        }

        pub fn sync(&mut self, _spec: WatchSpec) {}

        pub fn clear(&mut self) {}

        pub fn needs_config_resync(&self, _watch: bool, _git_status: bool) -> bool {
            false
        }
    }
}

pub(crate) use platform::ExplorerWatcher;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn inotify_watcher_detects_create_delete_rename_and_ignores_unwatched_subdirs() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let unwatched = root.join("unwatched_dir");
        fs::create_dir(&unwatched).unwrap();

        let (tx, rx) = mpsc::channel();
        let mut watcher = ExplorerWatcher::with_test_sink(
            Duration::from_millis(25),
            move |tree_dirty, git_dirty, written| {
                let _ = tx.send((tree_dirty, git_dirty, written));
            },
        );

        let mut tree_dirs = HashSet::new();
        tree_dirs.insert(root.clone());
        watcher.sync(WatchSpec {
            root: Some(root.clone()),
            tree_dirs,
            git_dir: None,
            git_status: false,
            watch_file_writes: false,
            show_hidden: false,
        });

        // Give worker a tiny moment to install initial watch before mutating fs
        std::thread::sleep(Duration::from_millis(30));

        // 1. Events inside an unexpanded subdirectory MUST NOT trigger any notification
        fs::write(unwatched.join("deep.txt"), "ignored\n").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "unwatched subdirectory should not emit events"
        );

        // 2. Creating a file in the watched root emits a coalesced tree_dirty event
        let created = root.join("hello.rs");
        fs::write(&created, "fn main() {}\n").unwrap();
        let (tree_dirty, git_dirty, _) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected inotify event on file create");
        assert!(tree_dirty, "create should mark tree_dirty");
        assert!(!git_dirty, "git_status=false should not mark git_dirty");

        // 3. Removing the file emits a tree_dirty event
        fs::remove_file(&created).unwrap();
        let (tree_dirty, _, _) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected inotify event on file delete");
        assert!(tree_dirty, "delete should mark tree_dirty");

        // 4. Hidden dotfile noise is filtered out when show_hidden=false
        fs::write(root.join(".hidden_tmp"), "noise\n").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "hidden dotfile should be filtered when show_hidden=false"
        );

        // 5. After clear(), further changes produce zero notifications
        watcher.clear();
        std::thread::sleep(Duration::from_millis(30));
        fs::write(root.join("after_close.txt"), "quiet\n").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "cleared watcher should not emit events"
        );
    }

    #[test]
    fn inotify_watcher_detects_git_index_and_head_ref_updates() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let git_dir = root.join(".git");
        let refs_heads = git_dir.join("refs/heads");
        fs::create_dir_all(&refs_heads).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(refs_heads.join("main"), "0000000000000000000000000000000000000000\n").unwrap();
        fs::write(git_dir.join("index"), b"v1").unwrap();

        assert_eq!(find_git_dir(&root), Some(git_dir.clone()));

        let (tx, rx) = mpsc::channel();
        let mut watcher = ExplorerWatcher::with_test_sink(
            Duration::from_millis(25),
            move |tree_dirty, git_dirty, _| {
                let _ = tx.send((tree_dirty, git_dirty));
            },
        );

        let mut tree_dirs = HashSet::new();
        tree_dirs.insert(root.clone());
        watcher.sync(WatchSpec {
            root: Some(root.clone()),
            tree_dirs,
            git_dir: Some(git_dir.clone()),
            git_status: true,
            watch_file_writes: true,
            show_hidden: false,
        });
        std::thread::sleep(Duration::from_millis(30));

        // Simulate `git add` updating `.git/index`
        fs::write(git_dir.join("index"), b"v2").unwrap();
        let (tree_dirty, git_dirty) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected event on .git/index update");
        assert!(!tree_dirty);
        assert!(git_dirty);

        // Simulate `git commit` updating `.git/refs/heads/main` without touching index
        fs::write(
            refs_heads.join("main"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();
        let (tree_dirty, git_dirty) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected event on branch ref update");
        assert!(!tree_dirty);
        assert!(git_dirty);
    }
}
