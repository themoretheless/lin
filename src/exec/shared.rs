//! Thread-safe concurrent writer handle [`SharedDb`] and interactive [`SharedTransaction`]
//! with pipelined WAL group-commit durability (`SyncMode::Full`).
//!
//! Each writer thread acquires the execution lock only for fast in-memory mutation and
//! OS page-cache WAL append (`write_all_vectored`), releases the execution lock immediately,
//! and joins a leader-follower [`WalSyncGroup`] barrier so concurrent interactive
//! transactions (`shared.transaction()? ... tx.commit()?`) and single statements share a
//! single `F_BARRIERFSYNC` / `fdatasync` flush without weakening crash durability.

use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};

use crate::batch::RecordBatch;
use crate::catalog::Catalog;
use crate::error::Error;
use crate::persist::{OpenConfig, Pack, SyncMode};
use crate::store::Cell;

use super::prepared::Prepared;
use super::tx::{Transaction, Undo};
use super::{Db, Done, Handle, ReadDb, Stats};

struct SyncState {
    written_seq: u64,
    synced_seq: u64,
    syncing: bool,
    sync_calls: u64,
    last_error: Option<(u64, u64, Error)>,
}

pub(crate) struct WalSyncGroup {
    written_seq: AtomicU64,
    synced_seq: AtomicU64,
    durable_log_bytes: AtomicU64,
    state: Mutex<SyncState>,
    cv: Condvar,
}

impl WalSyncGroup {
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    pub(crate) fn new() -> Self {
        Self::with_initial_log_bytes(0)
    }

    pub(crate) fn with_initial_log_bytes(init_bytes: u64) -> Self {
        Self {
            written_seq: AtomicU64::new(0),
            synced_seq: AtomicU64::new(0),
            durable_log_bytes: AtomicU64::new(init_bytes),
            state: Mutex::new(SyncState {
                written_seq: 0,
                synced_seq: 0,
                syncing: false,
                sync_calls: 0,
                last_error: None,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn durable_log_bytes(&self) -> u64 {
        self.durable_log_bytes.load(Ordering::Acquire)
    }

    pub(crate) fn set_durable_log_bytes(&self, bytes: u64) {
        self.durable_log_bytes.store(bytes, Ordering::Release);
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn is_all_synced(&self) -> bool {
        let (s, w) = self.synced_and_written();
        s >= w
    }

    #[inline]
    fn synced_and_written(&self) -> (u64, u64) {
        // Read `synced_seq` before `written_seq`: since `written_seq` is monotonic and
        // `synced_seq <= written_seq`, `s >= w` guarantees `synced_seq == written_seq == s`.
        let s = self.synced_seq.load(Ordering::Acquire);
        let w = self.written_seq.load(Ordering::Acquire);
        (s, w)
    }

    /// Record a deferred `SyncMode::Full` WAL append while holding `db` mutex.
    fn note_unsynced_write(&self) -> u64 {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.written_seq += 1;
        let seq = g.written_seq;
        self.written_seq.store(seq, Ordering::Release);
        seq
    }

    /// Mark all writes up to `written_seq` as already durable (e.g. after a full checkpoint).
    pub(crate) fn note_checkpointed(&self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.synced_seq = g.written_seq;
        self.durable_log_bytes.store(0, Ordering::Release);
        self.synced_seq.store(g.synced_seq, Ordering::Release);
        self.cv.notify_all();
    }

    /// The WAL was cut back to its last durable byte after a failed sync, so every write
    /// that was waiting for a sync is gone: nothing is pending any more and the failure no
    /// longer applies. Without this, the next reader waits for those rolled-back writes and
    /// gets the old sync error even after the fault has cleared.
    pub(crate) fn note_rolled_back_to_durable(&self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while g.syncing {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.synced_seq = g.written_seq;
        g.last_error = None;
        self.synced_seq.store(g.synced_seq, Ordering::Release);
        self.cv.notify_all();
    }

    /// Wait until no background `durable_sync` is mid-flight (called before log compaction).
    pub(crate) fn wait_idle(&self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while g.syncing {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wait until all previously written WAL frames have been synced (used by durable readers).
    pub(crate) fn wait_all_written_synced(&self, sync_file: Option<File>) -> Result<u64, Error> {
        let (s, w) = self.synced_and_written();
        if s >= w {
            return Ok(s);
        }
        let target = {
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.synced_seq >= g.written_seq {
                return Ok(g.synced_seq);
            }
            g.written_seq
        };
        if let Some(file) = sync_file {
            self.wait_synced(target, file)?;
        } else {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while g.synced_seq < target && g.syncing {
                g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        }
        Ok(self.synced_seq.load(Ordering::Acquire))
    }

    /// Leader-follower group sync barrier: guarantees `target_seq` is durably flushed on disk
    /// before returning `Ok(())`.
    pub(crate) fn wait_synced(&self, target_seq: u64, sync_file: File) -> Result<(), Error> {
        struct SyncingResetGuard<'a>(&'a WalSyncGroup, bool);
        impl Drop for SyncingResetGuard<'_> {
            fn drop(&mut self) {
                if self.1 {
                    let mut g = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                    g.syncing = false;
                    self.0.cv.notify_all();
                }
            }
        }

        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((lo, hi, ref err)) = g.last_error
                && target_seq > lo
                && target_seq <= hi
                && !g.syncing
            {
                return Err(err.clone());
            }
            if g.synced_seq >= target_seq {
                return Ok(());
            }
            if g.syncing {
                g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            g.syncing = true;
            let batch_lo = g.synced_seq;
            let batch_hi = g.written_seq.max(target_seq);
            drop(g);

            let mut panic_guard = SyncingResetGuard(self, true);
            let sync_res = crate::persist::durable_sync(&sync_file)
                .map_err(|e| Error::runtime(format!("group commit sync failed: {e}")));
            panic_guard.1 = false;

            g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.syncing = false;
            g.sync_calls += 1;
            match sync_res {
                Ok(()) => {
                    if let Ok(meta) = sync_file.metadata() {
                        self.durable_log_bytes.store(meta.len(), Ordering::Release);
                    }
                    g.synced_seq = g.synced_seq.max(batch_hi);
                    if g.last_error.as_ref().is_some_and(|(_, hi, _)| *hi <= batch_lo) {
                        g.last_error = None;
                    }
                    self.synced_seq.store(g.synced_seq, Ordering::Release);
                    self.cv.notify_all();
                }
                Err(err) => {
                    g.last_error = Some((batch_lo, batch_hi, err.clone()));
                    self.cv.notify_all();
                    return Err(err);
                }
            }
        }
    }

    fn sync_calls(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync_calls
    }
}

#[inline]
fn persist_will_auto_ckpt(db: &Db) -> bool {
    db.persist.as_ref().is_some_and(|p| {
        (p.writes_since_snapshot + 1 >= crate::persist::SNAPSHOT_EVERY
            && p.log_bytes >= 4 * 1024 * 1024)
            || p.writes_since_snapshot + 1 >= 4096
            || p.log_bytes > db.quotas.max_log_bytes
    })
}

struct SharedDbInner {
    db: Mutex<Db>,
    db_gen: AtomicU64,
    sync_group: WalSyncGroup,
    cached_reader: RwLock<Option<(u64, u64, ReadDb)>>,
}

/// Concurrent multi-thread handle over [`Db`] supporting pipelined group commit for both
/// interactive transactions ([`SharedDb::transaction`]) and single statements
/// ([`SharedDb::execute`], [`SharedDb::run`]), plus lock-free snapshot reads
/// ([`SharedDb::reader`], [`SharedDb::run_read`]).
#[derive(Clone)]
pub struct SharedDb {
    inner: Arc<SharedDbInner>,
}

impl SharedDb {
    pub fn new(db: Db) -> Self {
        let init_gen = db.store.r#gen;
        let init_bytes = db.persist.as_ref().map_or(0, |p| p.log_bytes);
        Self {
            inner: Arc::new(SharedDbInner {
                db: Mutex::new(db),
                db_gen: AtomicU64::new(init_gen),
                sync_group: WalSyncGroup::with_initial_log_bytes(init_bytes),
                cached_reader: RwLock::new(None),
            }),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Ok(Self::new(Db::open(path)?))
    }

    pub fn open_with(path: impl AsRef<Path>, opts: impl Into<OpenConfig>) -> Result<Self, Error> {
        Ok(Self::new(Db::open_with(path, opts)?))
    }

    /// Number of physical `durable_sync` barriers executed across all group-committed writes.
    pub fn group_sync_count(&self) -> u64 {
        self.inner.sync_group.sync_calls()
    }

    fn lock_db(&self) -> Result<MutexGuard<'_, Db>, Error> {
        self.inner
            .db
            .lock()
            .map_err(|_| Error::runtime("SharedDb lock poisoned"))
    }

    /// Prepare an interactive ACID [`SharedTransaction`] whose [`SharedTransaction::commit`]
    /// automatically coalesces its WAL `fsync` with concurrent writers.
    pub fn transaction(&self) -> Result<SharedTransaction<'_>, Error> {
        let mut guard = self.lock_db()?;
        if !guard.store.fts_deferred_doc_swaps.is_empty() {
            guard.store.flush_fts_deferred_docs();
        }
        let base_gen = guard.store.r#gen;
        let base_next_id = guard.store.next_id;
        Ok(SharedTransaction {
            shared: self,
            guard: Some(guard),
            base_gen,
            base_next_id,
            committed: false,
            undo: Undo::None,
            cat_backup: None,
            packs: Vec::new(),
            schema_changed: false,
            disk_savepoint: false,
            mutation_count: 0,
            journal_bytes: 0,
        })
    }

    /// Run a closure inside an interactive group-committed transaction, committing on `Ok`
    /// and rolling back on `Err` or panic.
    pub fn transaction_fn<T, F>(&self, f: F) -> Result<T, Error>
    where
        F: FnOnce(&mut SharedTransaction<'_>) -> Result<T, Error>,
    {
        let mut tx = self.transaction()?;
        let out = f(&mut tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Execute a statement on the writer, coalescing `SyncMode::Full` WAL flushes across
    /// concurrent threads.
    pub fn run(&self, src: &str) -> Result<Handle, Error> {
        self.run_write_op(|db| db.run(src))
    }

    /// Execute a write statement without materializing output rows, coalescing `SyncMode::Full`
    /// WAL flushes across concurrent threads.
    pub fn execute(&self, src: &str) -> Result<Done, Error> {
        self.run_write_op(|db| db.execute(src))
    }

    pub fn run_prepared(&self, prep: &Prepared) -> Result<Handle, Error> {
        if !prep.writes {
            return self.reader()?.run_prepared(prep);
        }
        self.run_write_op(|db| db.run_prepared(prep))
    }

    pub fn execute_prepared(&self, prep: &Prepared) -> Result<Done, Error> {
        if !prep.writes {
            return self.reader()?.run_prepared(prep).map(|h| h.done);
        }
        self.run_write_op(|db| db.execute_prepared(prep))
    }
}

/// Execute `op` under an already-held [`Db`] lock with `SyncMode::Full` temporarily
/// downgraded to `SyncMode::Normal` so the caller can release the execution lock and flush
/// the WAL through `sync_group`.
pub(crate) fn defer_db_write_op<T>(
    db: &mut Db,
    sync_group: &WalSyncGroup,
    op: impl FnOnce(&mut Db) -> Result<T, Error>,
) -> (Result<T, Error>, Option<(u64, File)>) {
    let prev_gen = db.store.r#gen;
    let prev_log_bytes = db.persist.as_ref().map(|p| p.log_bytes).unwrap_or(0);
    let will_auto_ckpt = persist_will_auto_ckpt(db);
    if will_auto_ckpt {
        sync_group.wait_idle();
    }
    let defer_sync = !will_auto_ckpt
        && db.persist.as_mut().is_some_and(|p| {
            if p.sync == SyncMode::Full {
                p.sync = SyncMode::Normal;
                true
            } else {
                false
            }
        });
    let out = op(db);
    if defer_sync && let Some(p) = db.persist.as_mut() {
        p.sync = SyncMode::Full;
    }
    let pending = match (&out, defer_sync, db.persist.as_ref()) {
        (Ok(_), true, Some(p)) if db.store.r#gen > prev_gen || p.log_bytes != prev_log_bytes => {
            if p.log_bytes == 0 {
                sync_group.note_checkpointed();
                None
            } else {
                match p.log.try_clone() {
                    Ok(f) => {
                        let seq = sync_group.note_unsynced_write();
                        Some((seq, f))
                    }
                    Err(_) => {
                        if let Err(e) = crate::persist::durable_sync(&p.log) {
                            return (
                                Err(Error::runtime(format!("group commit sync failed: {e}"))),
                                None,
                            );
                        }
                        sync_group.note_checkpointed();
                        None
                    }
                }
            }
        }
        (Ok(_), false, Some(p)) if p.log_bytes == 0 && prev_log_bytes > 0 => {
            sync_group.note_checkpointed();
            None
        }
        _ => None,
    };
    (out, pending)
}

impl SharedDb {
    pub(crate) fn recover_after_sync_failure(&self) {
        let Ok(mut db) = self.lock_db() else {
            return;
        };
        let durable_bytes = self.inner.sync_group.durable_log_bytes();
        let Some(dir) = db.persist.as_ref().map(|p| p.dir.clone()) else {
            return;
        };
        let need_rollback = db
            .persist
            .as_ref()
            .is_some_and(|p| p.log_bytes != durable_bytes);
        if !need_rollback {
            // The log holds only durable bytes: nothing is waiting for a sync.
            self.inner.sync_group.note_rolled_back_to_durable();
            return;
        }
        if let Some(p) = db.persist.as_mut() {
            let _ = p.log.set_len(durable_bytes);
            let _ = std::io::Seek::seek(&mut p.log, std::io::SeekFrom::Start(durable_bytes));
            crate::persist::fault_fs::note_wal_fd_synced(&p.log, durable_bytes);
            p.log_bytes = durable_bytes;
        }
        let base_cat = crate::catalog::fixture();
        let snap_opt = crate::persist::read_snapshot(&dir).ok().flatten();
        let start = snap_opt.as_ref().map_or(0, |s| s.log_offset);
        let mut restored = match snap_opt {
            Some(s) => match crate::store::Store::from_snapshot(&dir, s) {
                Ok(st) => st,
                Err(_) => return,
            },
            None => {
                let mut st = crate::store::Store::empty(base_cat.embed_id.clone());
                st.data_dir = Some(dir.clone());
                st
            }
        };
        let min_gen = restored.r#gen;
        let mut wal_index = Vec::new();
        if let Some(p) = db.persist.as_mut() {
            let _ = crate::persist::replay_log_indexed(
                &mut p.log,
                min_gen,
                start,
                Some(&mut wal_index),
                &mut |rec| {
                    if rec.r#gen > restored.r#gen {
                        restored.apply_pack_mem_only(&rec.pack);
                        restored.next_id = rec.next_id;
                        restored.r#gen = rec.r#gen;
                    }
                    Ok(())
                },
            );
            let _ = std::io::Seek::seek(&mut p.log, std::io::SeekFrom::Start(durable_bytes));
            p.wal_index = wal_index;
        }
        let mut live_cat = base_cat;
        restored.merge_extras_into(&mut live_cat);
        restored.ensure_fts(&live_cat);
        db.store = restored;
        db.catalog = live_cat;
        db.reader_cache = None;
        db.clear_plan_cache();
        let cat_hash = db.catalog.hash_str().to_string();
        if let Some(p) = db.persist.as_mut() {
            p.catalog_hash = cat_hash;
        }
        self.inner.db_gen.store(db.store.r#gen, Ordering::Release);
        if let Ok(mut wg) = self.inner.cached_reader.write() {
            *wg = None;
        }
        self.inner.sync_group.note_rolled_back_to_durable();
    }

    /// Attach or remove a pluggable [`crate::persist::FaultFs`] I/O fault shim on the underlying writer.
    pub fn set_fault_fs(&self, fault_fs: Option<Arc<crate::persist::FaultFs>>) -> Result<(), Error> {
        let mut db = self.lock_db()?;
        let cur_bytes = db.persist.as_ref().map_or(0, |p| p.log_bytes);
        self.inner.sync_group.set_durable_log_bytes(cur_bytes);
        db.set_fault_fs(fault_fs);
        Ok(())
    }

    fn run_write_op<T>(&self, op: impl FnOnce(&mut Db) -> Result<T, Error>) -> Result<T, Error> {
        let (res, pending_sync) = {
            let mut db = self.lock_db()?;
            let out = defer_db_write_op(&mut db, &self.inner.sync_group, op);
            self.inner.db_gen.store(db.store.r#gen, Ordering::Release);
            out
        };
        let val = res?;
        if let Some((seq, file)) = pending_sync
            && let Err(e) = self.inner.sync_group.wait_synced(seq, file)
        {
            self.recover_after_sync_failure();
            return Err(e);
        }
        Ok(val)
    }

    /// Obtain a durable [`ReadDb`] snapshot (shared across concurrent readers without holding
    /// the writer lock).
    pub fn reader(&self) -> Result<ReadDb, Error> {
        // Lock-free fast path: read cached snapshot first, then verify atomic sync & gen watermarks.
        if let Ok(rg) = self.inner.cached_reader.read()
            && let Some((cached_seq, cached_gen, ref rdb)) = *rg
        {
            let (s_seq, w_seq) = self.inner.sync_group.synced_and_written();
            let cur_gen = self.inner.db_gen.load(Ordering::Acquire);
            if s_seq >= w_seq && cached_seq == s_seq && cached_gen == cur_gen {
                return Ok(rdb.clone());
            }
        }
        let mut db = self.lock_db()?;
        let sync_file = db.persist.as_ref().and_then(|p| {
            (p.sync == SyncMode::Full && p.log_bytes > 0)
                .then(|| p.log.try_clone().ok())
                .flatten()
        });
        let cur_gen = db.store.r#gen;
        self.inner.db_gen.store(cur_gen, Ordering::Release);
        let rdb = db.reader();
        drop(db);
        let synced_seq = self.inner.sync_group.wait_all_written_synced(sync_file)?;
        if let Ok(mut wg) = self.inner.cached_reader.write() {
            *wg = Some((synced_seq, cur_gen, rdb.clone()));
        }
        Ok(rdb)
    }

    pub fn run_read(&self, src: &str) -> Result<Handle, Error> {
        self.reader()?.run(src)
    }

    pub fn run_batch(&self, src: &str) -> Result<RecordBatch, Error> {
        self.reader()?.run_batch(src)
    }

    pub fn prepare(&self, src: &str) -> Result<Prepared, Error> {
        self.reader()?.prepare(src)
    }

    pub fn checkpoint(&self) -> Result<(), Error> {
        let mut db = self.lock_db()?;
        self.inner.sync_group.wait_idle();
        db.checkpoint()?;
        self.inner.db_gen.store(db.store.r#gen, Ordering::Release);
        self.inner.sync_group.note_checkpointed();
        Ok(())
    }

    pub fn close(&self) -> Result<(), Error> {
        let mut db = self.lock_db()?;
        self.inner.sync_group.wait_idle();
        db.close()?;
        self.inner.db_gen.store(db.store.r#gen, Ordering::Release);
        self.inner.sync_group.note_checkpointed();
        Ok(())
    }

    pub fn stats(&self) -> Result<Stats, Error> {
        Ok(self.lock_db()?.stats())
    }
}

/// Interactive ACID transaction created by [`SharedDb::transaction`].
///
/// Supports read-your-own-writes (`run`, `execute`, `run_prepared`, `run_with`), automatic
/// rollback on `Drop` if uncommitted, and pipelined group-commit WAL durability on [`Self::commit`].
pub struct SharedTransaction<'a> {
    shared: &'a SharedDb,
    guard: Option<MutexGuard<'a, Db>>,
    base_gen: u64,
    base_next_id: u64,
    committed: bool,
    undo: Undo,
    cat_backup: Option<Box<Catalog>>,
    packs: Vec<Pack>,
    schema_changed: bool,
    disk_savepoint: bool,
    mutation_count: usize,
    journal_bytes: usize,
}

impl SharedTransaction<'_> {
    #[inline]
    fn take_into_tx<'b>(&mut self, db: &'b mut Db) -> Transaction<'b> {
        Transaction {
            db,
            base_gen: self.base_gen,
            base_next_id: self.base_next_id,
            committed: false,
            undo: std::mem::replace(&mut self.undo, Undo::None),
            cat_backup: self.cat_backup.take(),
            packs: std::mem::take(&mut self.packs),
            schema_changed: self.schema_changed,
            disk_savepoint: self.disk_savepoint,
            mutation_count: self.mutation_count,
            journal_bytes: self.journal_bytes,
        }
    }

    fn with_tx<R>(&mut self, f: impl FnOnce(&mut Transaction<'_>) -> R) -> Result<R, Error> {
        let Some(mut guard) = self.guard.take() else {
            return Err(Error::runtime("transaction already finished"));
        };
        let mut tmp = self.take_into_tx(&mut guard);
        let out = f(&mut tmp);
        self.base_gen = tmp.base_gen;
        self.base_next_id = tmp.base_next_id;
        self.undo = std::mem::replace(&mut tmp.undo, Undo::None);
        self.cat_backup = tmp.cat_backup.take();
        self.packs = std::mem::take(&mut tmp.packs);
        self.schema_changed = tmp.schema_changed;
        self.disk_savepoint = tmp.disk_savepoint;
        self.mutation_count = tmp.mutation_count;
        self.journal_bytes = tmp.journal_bytes;
        // Suppress tmp's Drop rollback; SharedTransaction owns the lifecycle.
        tmp.committed = true;
        drop(tmp);
        self.guard = Some(guard);
        Ok(out)
    }

    pub fn run(&mut self, src: &str) -> Result<Handle, Error> {
        self.with_tx(|tx| tx.run(src))?
    }

    pub fn execute(&mut self, src: &str) -> Result<Done, Error> {
        self.with_tx(|tx| tx.execute(src))?
    }

    pub fn execute_returning(&mut self, src: &str) -> Result<super::ReturningReceipt, Error> {
        self.with_tx(|tx| tx.execute_returning(src))?
    }

    pub fn scalar(&mut self, src: &str) -> Result<Cell, Error> {
        self.with_tx(|tx| tx.scalar(src))?
    }

    pub fn prepare(&mut self, src: &str) -> Result<Prepared, Error> {
        self.with_tx(|tx| tx.prepare(src))?
    }

    pub fn run_prepared(&mut self, prep: &Prepared) -> Result<Handle, Error> {
        self.with_tx(|tx| tx.run_prepared(prep))?
    }

    pub fn execute_prepared(&mut self, prep: &Prepared) -> Result<Done, Error> {
        self.with_tx(|tx| tx.execute_prepared(prep))?
    }

    pub fn run_with(&mut self, prep: &Prepared, params: &[(&str, Cell)]) -> Result<Handle, Error> {
        self.with_tx(|tx| tx.run_with(prep, params))?
    }

    pub fn execute_with(
        &mut self,
        prep: &Prepared,
        params: &[(&str, Cell)],
    ) -> Result<Done, Error> {
        self.with_tx(|tx| tx.execute_with(prep, params))?
    }

    /// Commit this interactive transaction, releasing the execution lock immediately after
    /// appending to the OS page cache and coalescing the durable WAL barrier (`SyncMode::Full`)
    /// with concurrent writers.
    pub fn commit(mut self) -> Result<(), Error> {
        if self.committed {
            return Ok(());
        }
        let Some(mut guard) = self.guard.take() else {
            return Ok(());
        };
        let had_packs = !self.packs.is_empty();
        let prev_log_bytes = guard.persist.as_ref().map(|p| p.log_bytes).unwrap_or(0);
        let will_auto_ckpt = had_packs && persist_will_auto_ckpt(&guard);
        if will_auto_ckpt {
            self.shared.inner.sync_group.wait_idle();
        }
        let defer_sync = had_packs
            && !will_auto_ckpt
            && guard.persist.as_mut().is_some_and(|p| {
                if p.sync == SyncMode::Full {
                    p.sync = SyncMode::Normal;
                    true
                } else {
                    false
                }
            });

        let tmp = self.take_into_tx(&mut guard);
        let commit_res = tmp.commit();
        if defer_sync && let Some(p) = guard.persist.as_mut() {
            p.sync = SyncMode::Full;
        }
        self.shared
            .inner
            .db_gen
            .store(guard.store.r#gen, Ordering::Release);
        self.committed = true;

        let pending_sync = match (&commit_res, defer_sync, guard.persist.as_ref()) {
            (Ok(()), true, Some(p)) => {
                if p.log_bytes == 0 {
                    self.shared.inner.sync_group.note_checkpointed();
                    None
                } else {
                    let f = p.log.try_clone().map_err(crate::persist::io_err)?;
                    let seq = self.shared.inner.sync_group.note_unsynced_write();
                    Some((seq, f))
                }
            }
            (Ok(()), false, Some(p)) if p.log_bytes == 0 && prev_log_bytes > 0 => {
                self.shared.inner.sync_group.note_checkpointed();
                None
            }
            _ => None,
        };
        // Release execution lock BEFORE durable_sync so concurrent writers pipeline behind us.
        drop(guard);

        commit_res?;
        if let Some((seq, file)) = pending_sync
            && let Err(e) = self.shared.inner.sync_group.wait_synced(seq, file)
        {
            self.shared.recover_after_sync_failure();
            return Err(e);
        }
        Ok(())
    }

    pub fn rollback(mut self) -> Result<(), Error> {
        if self.committed {
            return Err(Error::runtime("transaction already committed"));
        }
        let Some(mut guard) = self.guard.take() else {
            return Err(Error::runtime("transaction already finished"));
        };
        let tmp = self.take_into_tx(&mut guard);
        self.committed = true;
        let res = tmp.rollback();
        self.shared
            .inner
            .db_gen
            .store(guard.store.r#gen, Ordering::Release);
        res
    }
}

impl Drop for SharedTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(mut guard) = self.guard.take()
        {
            let tmp = self.take_into_tx(&mut guard);
            drop(tmp);
            self.shared
                .inner
                .db_gen
                .store(guard.store.r#gen, Ordering::Release);
            self.committed = true;
        }
    }
}
