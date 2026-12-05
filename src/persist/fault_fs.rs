//! Deterministic pluggable filesystem & I/O fault-injection shim and crash-hook harness
//! (`D43`: `LIN-1705`, `LIN-1693`, `LIN-1694`, `LIN-1696`, `LIN-1707`, `LIN-1710`, `LIN-1712`,
//! `D03`: `LIN-0114`, `D36`: `LIN-1417`).
//!
//! Normal production paths check a single `Relaxed` atomic counter (`has_active_fault_fs()`),
//! paying zero locks, allocations, or syscalls when no [`FaultFs`] instance is active.

use std::fs::File;
use std::io::{self, IoSlice, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// Filesystem / durability operation categories interceptable by [`FaultFs`] (`LIN-1705`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FaultOp {
    Open,
    Append,
    Write,
    SyncData,
    SyncDir,
    Rename,
    Reopen,
}

/// Deterministic fault error kinds injectable by [`FaultFs`] (`LIN-1705`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FaultErrorKind {
    Enospc,
    Eio,
    Emfile,
    DirSyncFail,
    PartialWrite(usize),
}

impl FaultErrorKind {
    /// Convert this fault kind into a `std::io::Error` carrying the corresponding OS error kind/message.
    pub fn into_io_error(self, op: FaultOp, path: &Path) -> io::Error {
        let display = path.display();
        match self {
            FaultErrorKind::Enospc => {
                #[cfg(unix)]
                let kind = io::Error::from_raw_os_error(libc::ENOSPC).kind();
                #[cfg(not(unix))]
                let kind = io::ErrorKind::Other;
                io::Error::new(
                    kind,
                    format!("fault_fs ENOSPC: no space left on device during {op:?} on {display}"),
                )
            }
            FaultErrorKind::Eio => {
                #[cfg(unix)]
                let kind = io::Error::from_raw_os_error(libc::EIO).kind();
                #[cfg(not(unix))]
                let kind = io::ErrorKind::Other;
                io::Error::new(
                    kind,
                    format!("fault_fs EIO: input/output error during {op:?} on {display}"),
                )
            }
            FaultErrorKind::Emfile => {
                #[cfg(unix)]
                let kind = io::Error::from_raw_os_error(libc::EMFILE).kind();
                #[cfg(not(unix))]
                let kind = io::ErrorKind::Other;
                io::Error::new(
                    kind,
                    format!("fault_fs EMFILE: too many open files during {op:?} on {display}"),
                )
            }
            FaultErrorKind::DirSyncFail => io::Error::other(format!(
                "fault_fs DirSyncFail: directory sync failed during {op:?} on {display}"
            )),
            FaultErrorKind::PartialWrite(n) => io::Error::new(
                io::ErrorKind::WriteZero,
                format!(
                    "fault_fs PartialWrite({n}): ENOSPC/short write after {n} bytes during {op:?} on {display}"
                ),
            ),
        }
    }
}

/// Rule matching an I/O operation and injecting a deterministic [`FaultErrorKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultRule {
    /// Target operation (`None` matches every [`FaultOp`]).
    pub op: Option<FaultOp>,
    /// Optional substring filter matched against the target path (`None` matches every path).
    pub path_contains: Option<String>,
    /// Number of matching operations to allow before injecting `error`.
    pub skip: usize,
    /// Maximum number of times this rule triggers (`usize::MAX` for persistent).
    pub max_triggers: usize,
    /// Number of times this rule has triggered so far.
    pub triggered: usize,
    /// Error injected when the rule fires.
    pub error: FaultErrorKind,
}

impl FaultRule {
    pub fn always(op: FaultOp, error: FaultErrorKind) -> Self {
        Self {
            op: Some(op),
            path_contains: None,
            skip: 0,
            max_triggers: usize::MAX,
            triggered: 0,
            error,
        }
    }

    pub fn once(op: FaultOp, error: FaultErrorKind) -> Self {
        Self {
            op: Some(op),
            path_contains: None,
            skip: 0,
            max_triggers: 1,
            triggered: 0,
            error,
        }
    }

    pub fn after(op: FaultOp, skip: usize, max_triggers: usize, error: FaultErrorKind) -> Self {
        Self {
            op: Some(op),
            path_contains: None,
            skip,
            max_triggers,
            triggered: 0,
            error,
        }
    }

    pub fn for_path(mut self, needle: impl Into<String>) -> Self {
        self.path_contains = Some(needle.into());
        self
    }

    fn matches(&self, op: FaultOp, path: &Path) -> bool {
        if self.triggered >= self.max_triggers {
            return false;
        }
        if let Some(expected_op) = self.op
            && expected_op != op
        {
            return false;
        }
        if let Some(ref substr) = self.path_contains {
            let s = path.to_string_lossy();
            if !s.contains(substr.as_str()) {
                return false;
            }
        }
        true
    }
}

/// Recorded operation entry in [`FaultFs::operation_log`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultLogEntry {
    pub seq: u64,
    pub op: FaultOp,
    pub path: PathBuf,
    pub bytes: usize,
    pub injected: Option<FaultErrorKind>,
}

/// RAII lease tracking an open file descriptor against [`FaultFs`]'s open-FD quota.
#[derive(Debug)]
pub struct FdLease {
    fs: Arc<FaultFs>,
}

impl Drop for FdLease {
    fn drop(&mut self) {
        self.fs.open_fds.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Pluggable deterministic filesystem & I/O fault shim (`LIN-1705`).
#[derive(Debug)]
pub struct FaultFs {
    rules: Mutex<Vec<FaultRule>>,
    ops_log: Mutex<Vec<FaultLogEntry>>,
    next_seq: AtomicU64,
    disk_quota_bytes: AtomicU64,
    disk_used_bytes: AtomicU64,
    fd_quota: AtomicUsize,
    open_fds: AtomicUsize,
    peak_open_fds: AtomicUsize,
}

impl Default for FaultFs {
    fn default() -> Self {
        Self {
            rules: Mutex::new(Vec::new()),
            ops_log: Mutex::new(Vec::new()),
            next_seq: AtomicU64::new(1),
            disk_quota_bytes: AtomicU64::new(u64::MAX),
            disk_used_bytes: AtomicU64::new(0),
            fd_quota: AtomicUsize::new(usize::MAX),
            open_fds: AtomicUsize::new(0),
            peak_open_fds: AtomicUsize::new(0),
        }
    }
}

impl FaultFs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn add_rule(&self, rule: FaultRule) {
        let mut g = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        g.push(rule);
    }

    pub fn clear_rules(&self) {
        let mut g = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
    }

    pub fn set_disk_quota_bytes(&self, quota: Option<u64>) {
        self.disk_quota_bytes
            .store(quota.unwrap_or(u64::MAX), Ordering::Release);
    }

    pub fn disk_quota_bytes(&self) -> Option<u64> {
        let q = self.disk_quota_bytes.load(Ordering::Acquire);
        (q != u64::MAX).then_some(q)
    }

    pub fn disk_used_bytes(&self) -> u64 {
        self.disk_used_bytes.load(Ordering::Acquire)
    }

    pub fn reset_disk_used_bytes(&self, used: u64) {
        self.disk_used_bytes.store(used, Ordering::Release);
    }

    pub fn set_fd_quota(&self, quota: Option<usize>) {
        self.fd_quota
            .store(quota.unwrap_or(usize::MAX), Ordering::Release);
    }

    pub fn fd_quota(&self) -> Option<usize> {
        let q = self.fd_quota.load(Ordering::Acquire);
        (q != usize::MAX).then_some(q)
    }

    pub fn open_fds(&self) -> usize {
        self.open_fds.load(Ordering::Acquire)
    }

    pub fn peak_open_fds(&self) -> usize {
        self.peak_open_fds.load(Ordering::Acquire)
    }

    pub fn operation_log(&self) -> Vec<FaultLogEntry> {
        self.ops_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear_operation_log(&self) {
        self.ops_log.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Attach this [`FaultFs`] to a directory path for the lifetime of the returned [`DirFaultGuard`].
    pub fn attach_dir(dir: impl AsRef<Path>, fs: &Arc<Self>) -> DirFaultGuard {
        let norm = normalize_dir_key(dir.as_ref());
        ACTIVE_FAULT_SHIMS.fetch_add(1, Ordering::AcqRel);
        let mut reg = DIR_SHIMS.lock().unwrap_or_else(|e| e.into_inner());
        reg.push((norm.clone(), Arc::clone(fs)));
        DirFaultGuard { dir_key: norm, fs: Arc::clone(fs) }
    }

    fn record_op(&self, op: FaultOp, path: &Path, bytes: usize, injected: Option<FaultErrorKind>) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut log = self.ops_log.lock().unwrap_or_else(|e| e.into_inner());
        log.push(FaultLogEntry {
            seq,
            op,
            path: path.to_path_buf(),
            bytes,
            injected,
        });
    }

    fn eval_rule(&self, op: FaultOp, path: &Path) -> Option<FaultErrorKind> {
        let mut rules = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        for rule in rules.iter_mut() {
            if rule.matches(op, path) {
                if rule.skip > 0 {
                    rule.skip -= 1;
                    return None;
                }
                rule.triggered = rule.triggered.saturating_add(1);
                return Some(rule.error);
            }
        }
        None
    }

    /// Check rules (and disk byte quota for `Append`/`Write`) before executing `op`.
    pub fn check_op(&self, op: FaultOp, path: &Path, bytes: usize) -> Result<(), FaultErrorKind> {
        if let Some(err) = self.eval_rule(op, path) {
            self.record_op(op, path, bytes, Some(err));
            return Err(err);
        }
        if matches!(op, FaultOp::Append | FaultOp::Write) && bytes > 0 {
            let quota = self.disk_quota_bytes.load(Ordering::Acquire);
            if quota != u64::MAX {
                let add = bytes as u64;
                let mut cur = self.disk_used_bytes.load(Ordering::Acquire);
                loop {
                    let next = cur.saturating_add(add);
                    if next > quota {
                        let err = FaultErrorKind::Enospc;
                        self.record_op(op, path, bytes, Some(err));
                        return Err(err);
                    }
                    match self.disk_used_bytes.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => cur = actual,
                    }
                }
            } else {
                self.disk_used_bytes
                    .fetch_add(bytes as u64, Ordering::Relaxed);
            }
        }
        self.record_op(op, path, bytes, None);
        Ok(())
    }

    /// Check `Open`/`Reopen` rules and open-FD quota, returning an RAII [`FdLease`] on success.
    pub fn acquire_fd(self: &Arc<Self>, op: FaultOp, path: &Path) -> io::Result<FdLease> {
        if let Some(err) = self.eval_rule(op, path) {
            self.record_op(op, path, 0, Some(err));
            return Err(err.into_io_error(op, path));
        }
        let quota = self.fd_quota.load(Ordering::Acquire);
        let mut cur = self.open_fds.load(Ordering::Acquire);
        loop {
            if cur >= quota {
                let err = FaultErrorKind::Emfile;
                self.record_op(op, path, 0, Some(err));
                return Err(err.into_io_error(op, path));
            }
            let next = cur + 1;
            match self.open_fds.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.peak_open_fds.fetch_max(next, Ordering::Relaxed);
                    self.record_op(op, path, 0, None);
                    return Ok(FdLease {
                        fs: Arc::clone(self),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Zero-overhead Global Registration & Active FD Tracking
// ---------------------------------------------------------------------------

static ACTIVE_FAULT_SHIMS: AtomicUsize = AtomicUsize::new(0);

static DIR_SHIMS: Mutex<Vec<(PathBuf, Arc<FaultFs>)>> = Mutex::new(Vec::new());

#[derive(Clone)]
struct FdShimEntry {
    path: PathBuf,
    fs: Arc<FaultFs>,
    last_synced_len: u64,
}

static FD_SHIMS: OnceLock<Mutex<FxHashMap<usize, FdShimEntry>>> = OnceLock::new();

fn fd_shims() -> &'static Mutex<FxHashMap<usize, FdShimEntry>> {
    FD_SHIMS.get_or_init(|| Mutex::new(FxHashMap::default()))
}

fn normalize_dir_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let Some(parent) = path.parent()
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
        && let Some(name) = path.file_name()
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

/// Guard removing a directory-scoped [`FaultFs`] attachment on drop.
pub struct DirFaultGuard {
    dir_key: PathBuf,
    fs: Arc<FaultFs>,
}

impl Drop for DirFaultGuard {
    fn drop(&mut self) {
        let mut reg = DIR_SHIMS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = reg
            .iter()
            .rposition(|(k, f)| *k == self.dir_key && Arc::ptr_eq(f, &self.fs))
        {
            reg.remove(pos);
        }
        ACTIVE_FAULT_SHIMS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Fast-path inline check: returns `false` with a single `Relaxed` atomic load when no [`FaultFs`] is active.
#[inline(always)]
pub fn has_active_fault_fs() -> bool {
    ACTIVE_FAULT_SHIMS.load(Ordering::Relaxed) != 0
}

pub(crate) fn inc_active_shim() {
    ACTIVE_FAULT_SHIMS.fetch_add(1, Ordering::AcqRel);
}

pub(crate) fn dec_active_shim() {
    ACTIVE_FAULT_SHIMS.fetch_sub(1, Ordering::AcqRel);
}

/// Lookup an attached [`FaultFs`] covering `path` (either `path` itself or an ancestor directory).
pub fn lookup_fault_fs_for_path(path: &Path) -> Option<Arc<FaultFs>> {
    if !has_active_fault_fs() {
        return None;
    }
    let norm = normalize_dir_key(path);
    let reg = DIR_SHIMS.lock().unwrap_or_else(|e| e.into_inner());
    for (dir_key, fs) in reg.iter().rev() {
        if norm == *dir_key || norm.starts_with(dir_key) || path.starts_with(dir_key) {
            return Some(Arc::clone(fs));
        }
    }
    None
}

#[cfg(unix)]
#[inline]
fn file_key(file: &File) -> usize {
    use std::os::unix::io::AsRawFd;
    file.as_raw_fd() as usize
}

#[cfg(windows)]
#[inline]
fn file_key(file: &File) -> usize {
    use std::os::windows::io::AsRawHandle;
    file.as_raw_handle() as usize
}

#[cfg(not(any(unix, windows)))]
#[inline]
fn file_key(_file: &File) -> usize {
    usize::MAX
}

pub(crate) fn register_wal_fd(file: &File, path: PathBuf, fs: Arc<FaultFs>, synced_len: u64) {
    let fd = file_key(file);
    if fd != usize::MAX {
        let mut map = fd_shims().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            fd,
            FdShimEntry {
                path,
                fs,
                last_synced_len: synced_len,
            },
        );
    }
}

pub(crate) fn unregister_wal_fd(file: &File) {
    if !has_active_fault_fs() {
        return;
    }
    let fd = file_key(file);
    if fd != usize::MAX {
        let mut map = fd_shims().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&fd);
    }
}

pub(crate) fn note_wal_fd_synced(file: &File, synced_len: u64) {
    if !has_active_fault_fs() {
        return;
    }
    let fd = file_key(file);
    if fd != usize::MAX {
        let mut map = fd_shims().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&fd) {
            entry.last_synced_len = synced_len;
        }
    }
}

fn lookup_wal_fd(file: &File) -> Option<FdShimEntry> {
    if !has_active_fault_fs() {
        return None;
    }
    let fd = file_key(file);
    if fd == usize::MAX {
        return None;
    }
    let map = fd_shims().lock().unwrap_or_else(|e| e.into_inner());
    map.get(&fd).cloned()
}

/// Check `Open` or `Reopen` against an explicit or directory-registered [`FaultFs`].
#[inline]
pub(crate) fn check_open_path(
    op: FaultOp,
    path: &Path,
    explicit: Option<&Arc<FaultFs>>,
) -> io::Result<Option<FdLease>> {
    if !has_active_fault_fs() && explicit.is_none() {
        return Ok(None);
    }
    let owned;
    let fs = match explicit {
        Some(f) => f,
        None => {
            owned = lookup_fault_fs_for_path(path);
            let Some(ref f) = owned else {
                return Ok(None);
            };
            f
        }
    };
    fs.acquire_fd(op, path).map(Some)
}

/// Check non-FD operations (`Write`, `Rename`, `SyncDir`) against directory-registered [`FaultFs`].
#[inline]
pub(crate) fn check_path_op(op: FaultOp, path: &Path, bytes: usize) -> io::Result<()> {
    if !has_active_fault_fs() {
        return Ok(());
    }
    let Some(fs) = lookup_fault_fs_for_path(path) else {
        return Ok(());
    };
    fs.check_op(op, path, bytes)
        .map_err(|k| k.into_io_error(op, path))
}

/// Write WAL frame bytes, honoring crash hooks and [`FaultFs`] `Append` / `PartialWrite` / quota rules.
pub(crate) fn write_wal_slice(log: &mut File, bytes: &[u8], expected_offset: u64) -> io::Result<()> {
    maybe_crash_wal_write(log, bytes);
    if has_active_fault_fs() {
        if let Some(entry) = lookup_wal_fd(log) {
            // Ensure cursor & EOF match `expected_offset` if a prior injected PartialWrite left a torn tail.
            if let Ok(meta) = log.metadata()
                && meta.len() != expected_offset
            {
                let _ = log.set_len(expected_offset);
                let _ = log.seek(SeekFrom::Start(expected_offset));
            }
            match entry.fs.check_op(FaultOp::Append, &entry.path, bytes.len()) {
                Ok(()) => {}
                Err(FaultErrorKind::PartialWrite(n)) => {
                    let k = n.min(bytes.len());
                    if k > 0 {
                        let _ = log.write_all(&bytes[..k]);
                        let _ = log.flush();
                    }
                    return Err(FaultErrorKind::PartialWrite(n)
                        .into_io_error(FaultOp::Append, &entry.path));
                }
                Err(kind) => return Err(kind.into_io_error(FaultOp::Append, &entry.path)),
            }
        }
    }
    log.write_all(bytes)?;
    maybe_crash_point("post_wal_write_pre_sync");
    Ok(())
}

/// Vectored WAL write with [`FaultFs`] `Append` / `PartialWrite` / quota and crash-hook support.
pub(crate) fn write_wal_vectored_checked(
    log: &mut File,
    slices: &[IoSlice<'_>],
    expected_offset: u64,
    write_fn: impl FnOnce(&mut File, &[IoSlice<'_>]) -> io::Result<()>,
) -> io::Result<()> {
    let total: usize = slices.iter().map(|s| s.len()).sum();
    if has_crash_hook() {
        let mut flat = Vec::with_capacity(total);
        for s in slices {
            flat.extend_from_slice(s);
        }
        maybe_crash_wal_write(log, &flat);
    }
    if has_active_fault_fs() {
        if let Some(entry) = lookup_wal_fd(log) {
            if let Ok(meta) = log.metadata()
                && meta.len() != expected_offset
            {
                let _ = log.set_len(expected_offset);
                let _ = log.seek(SeekFrom::Start(expected_offset));
            }
            match entry.fs.check_op(FaultOp::Append, &entry.path, total) {
                Ok(()) => {}
                Err(FaultErrorKind::PartialWrite(n)) => {
                    let mut rem = n.min(total);
                    for s in slices {
                        if rem == 0 {
                            break;
                        }
                        let take = rem.min(s.len());
                        let _ = log.write_all(&s[..take]);
                        rem -= take;
                    }
                    let _ = log.flush();
                    return Err(
                        FaultErrorKind::PartialWrite(n).into_io_error(FaultOp::Append, &entry.path)
                    );
                }
                Err(kind) => return Err(kind.into_io_error(FaultOp::Append, &entry.path)),
            }
        }
    }
    write_fn(log, slices)?;
    maybe_crash_point("post_wal_write_pre_sync");
    Ok(())
}

/// Intercept `durable_sync(file)` when [`FaultFs`] is active.
///
/// Note: in `SharedDb`, `WalSyncGroup` syncs a `try_clone()`d file descriptor whose raw FD number
/// differs from `Persist.log`, so if `file` is not directly in `FD_SHIMS`, we also check whether any
/// registered WAL FD shares the same underlying OS inode `(dev, ino)`!
pub(crate) fn check_sync_data(file: &File) -> io::Result<Option<u64>> {
    if !has_active_fault_fs() {
        return Ok(None);
    }
    let entry_opt = lookup_wal_fd_or_inode(file);
    if let Some((fd_key, entry)) = entry_opt {
        if let Err(kind) = entry.fs.check_op(FaultOp::SyncData, &entry.path, 0) {
            // Simulate hardware writeback failure discarding dirty unsynced pages since last sync.
            let _ = file.set_len(entry.last_synced_len);
            if let Ok(mut f_clone) = file.try_clone() {
                let _ = f_clone.seek(SeekFrom::Start(entry.last_synced_len));
            }
            return Err(kind.into_io_error(FaultOp::SyncData, &entry.path));
        }
        let cur_len = file.metadata().map(|m| m.len()).unwrap_or(entry.last_synced_len);
        if let Some(k) = fd_key {
            let mut map = fd_shims().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = map.get_mut(&k) {
                e.last_synced_len = cur_len;
            }
        }
        return Ok(Some(cur_len));
    }
    Ok(None)
}

fn lookup_wal_fd_or_inode(file: &File) -> Option<(Option<usize>, FdShimEntry)> {
    let fd = file_key(file);
    let map = fd_shims().lock().unwrap_or_else(|e| e.into_inner());
    if fd != usize::MAX
        && let Some(e) = map.get(&fd)
    {
        return Some((Some(fd), e.clone()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = file.metadata() {
            let target_id = (meta.dev(), meta.ino());
            for (&k, entry) in map.iter() {
                if let Ok(em) = std::fs::metadata(&entry.path)
                    && (em.dev(), em.ino()) == target_id
                {
                    return Some((Some(k), entry.clone()));
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Deterministic Subprocess Crash Hooks (`LIN-1707`)
// ---------------------------------------------------------------------------

struct CrashHookSpec {
    point: String,
    skip_remaining: AtomicUsize,
}

static CRASH_HOOK: OnceLock<Option<CrashHookSpec>> = OnceLock::new();

fn crash_spec() -> Option<&'static CrashHookSpec> {
    CRASH_HOOK
        .get_or_init(|| {
            let raw = std::env::var("LIN_CRASH_HOOK_POINT").ok()?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (point, skip) = match trimmed.split_once(':') {
                Some((p, s)) => (p.trim().to_string(), s.trim().parse::<usize>().unwrap_or(0)),
                None => (trimmed.to_string(), 0),
            };
            Some(CrashHookSpec {
                point,
                skip_remaining: AtomicUsize::new(skip),
            })
        })
        .as_ref()
}

#[inline(always)]
fn consume_crash_skip(counter: &AtomicUsize) -> usize {
    let mut prev = counter.load(Ordering::Acquire);
    while prev > 0 {
        match counter.compare_exchange_weak(
            prev,
            prev - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(p) => return p,
            Err(actual) => prev = actual,
        }
    }
    0
}

#[inline(always)]
pub(crate) fn has_crash_hook() -> bool {
    crash_spec().is_some()
}

#[inline]
pub(crate) fn maybe_crash_point(point: &str) {
    let Some(spec) = crash_spec() else {
        return;
    };
    if spec.point == point && consume_crash_skip(&spec.skip_remaining) == 0 {
        immediate_process_crash();
    }
}

fn maybe_crash_wal_write(log: &mut File, bytes: &[u8]) {
    let Some(spec) = crash_spec() else {
        return;
    };
    if spec.point == "pre_wal_write" {
        if consume_crash_skip(&spec.skip_remaining) == 0 {
            immediate_process_crash();
        }
    } else if spec.point == "mid_wal_frame"
        && bytes.len() > 6
        && consume_crash_skip(&spec.skip_remaining) == 0
    {
        let half = (bytes.len() / 2).max(5).min(bytes.len() - 1);
        let _ = log.write_all(&bytes[..half]);
        let _ = log.flush();
        immediate_process_crash();
    }
}

#[inline(never)]
fn immediate_process_crash() -> ! {
    #[cfg(unix)]
    unsafe {
        libc::_exit(9);
    }
    #[cfg(not(unix))]
    {
        std::process::abort();
    }
}
