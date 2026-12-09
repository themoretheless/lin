//! Durable store open, WAL replay orchestration, checkpointing, snapshots, and DiskEngine tiering.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast::{Decl, TypeExpr};
use crate::catalog::{Catalog, catalog_hash};
use crate::disk::{
    DiskColKind, DiskColSchema, DiskEngine, DiskTableSchema, MANIFEST_FILE, SEGMENTS_DIR,
    TOMBSTONES_FILE, WAL_FILE, infer_schema_from_rows, is_disk_dir,
};
use crate::error::Error;
use crate::persist::{
    self, ColSnap, Head, IndexSnap, LogRecord, OpenMemOpts, Pack, Persist, Snapshot, SnapshotRef,
};
pub use crate::persist::{CheckpointMetrics, CheckpointStageError, RecoveryProgress};

use super::columnar::DictColumn;
use super::value::next_docs_epoch;
use super::{COLD_MIN_ROWS, DiskColLazy, Store, StoreDiskTier};

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StoreOpenPhases {
    pub setup_ms: f64,
    pub snapshot_ms: f64,
    pub wal_ms: f64,
    pub metadata_ms: f64,
    pub indexes_ms: f64,
    pub row_maps_ms: f64,
    pub fts_ms: f64,
}

/// True when `dir` is a standalone `DiskEngine` directory (no legacy `head` or `snapshot` files).
pub(crate) fn is_pure_disk_dir(dir: &Path) -> bool {
    is_disk_dir(dir) && !persist::head_path(dir).exists() && !persist::snapshot_path(dir).exists()
}

fn cleanup_disk_files(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(MANIFEST_FILE));
    let _ = std::fs::remove_file(dir.join(WAL_FILE));
    let _ = std::fs::remove_file(dir.join(TOMBSTONES_FILE));
    let _ = std::fs::remove_dir_all(dir.join(SEGMENTS_DIR));
}

pub(crate) fn populate_store_from_native_engine(
    eng: DiskEngine,
    cat: &Catalog,
    writer_lock: Option<Arc<std::fs::File>>,
) -> Store {
    let mut store = Store::empty(eng.manifest.embed_id.clone());
    store.r#gen = eng.manifest.generation;

    let mut tables = BTreeMap::new();
    let mut max_numeric_id = 0u64;

    for (tname, schema) in &eng.manifest.tables {
        let nrows = eng.count_table(tname);
        store.collections.entry(tname.clone()).or_default();
        store.col_counts.insert(tname.clone(), nrows);

        let fields: Vec<(String, String)> = schema
            .columns
            .iter()
            .map(|c| {
                let ty = if c.name == "id" {
                    "id"
                } else {
                    match c.kind {
                        DiskColKind::Int64 => "i64",
                        DiskColKind::Float64 => "f64",
                        DiskColKind::Bool => "bool",
                        DiskColKind::Time64 => "time",
                        DiskColKind::TextZstd | DiskColKind::TextDict => "var",
                        DiskColKind::VecF32Sq8 { .. } => "vec",
                    }
                };
                (c.name.clone(), ty.to_string())
            })
            .collect();

        if let Some(saved_col) = eng.manifest.catalog_collections.get(tname) {
            store
                .extra_collections
                .insert(tname.clone(), saved_col.clone());
        } else {
            let needs_extra_col = match cat.collections.get(tname) {
                None => true,
                Some(cdef) => fields
                    .iter()
                    .any(|(fname, _)| !cdef.fields.contains_key(fname)),
            };
            if needs_extra_col {
                store.extra_collections.insert(
                    tname.clone(),
                    ColSnap {
                        name: tname.clone(),
                        append_only: false,
                        fields,
                    },
                );
            }
        }

        for idx_field in &schema.indexed_fields {
            if idx_field == "id" {
                continue;
            }
            let label = format!("{tname}[{idx_field}]");
            if !cat.indexes.contains_key(&label) {
                store.extra_indexes.insert(
                    label,
                    IndexSnap {
                        collection: tname.clone(),
                        unique: false,
                        fields: vec![idx_field.clone()],
                        pred_src: None,
                    },
                );
            }
        }

        let _ = eng.for_each_memtable_row(tname, |_, r| {
            if let Some(id_str) = r.get("id").and_then(|c| c.text())
                && let Some(num_s) = id_str.strip_prefix("id-")
                && let Ok(n) = num_s.parse::<u64>()
            {
                max_numeric_id = max_numeric_id.max(n);
            }
            Ok(true)
        });

        tables.insert(
            tname.clone(),
            DiskColLazy {
                row_count: nrows,
                materialized: OnceLock::new(),
            },
        );
    }

    for (name, c) in &eng.manifest.catalog_collections {
        store
            .extra_collections
            .entry(name.clone())
            .or_insert_with(|| c.clone());
    }
    for (name, r) in &eng.manifest.catalog_rels {
        store
            .extra_rels
            .entry(name.clone())
            .or_insert_with(|| r.clone());
    }
    store.extra_constraints = eng.manifest.constraints.clone();

    store.next_id = max_numeric_id
        .saturating_add(1)
        .max(eng.manifest.generation.saturating_add(1))
        .max(1);

    store.disk = Some(StoreDiskTier {
        engine: Arc::new(eng),
        tables,
        native_disk: true,
        writer_lock,
        read_error: OnceLock::new(),
    });
    store.rebuild_indexes();
    store
}

fn attach_cold_disk_engine(
    store: &mut Store,
    eng: DiskEngine,
    dir: &Path,
    cold_collections: &[String],
) -> Result<(), Error> {
    if let Some(missing) = cold_collections.iter().find(|name| !eng.has_table(name)) {
        return Err(Error::runtime(format!(
            "cold collection {missing} is missing from the disk tier in '{}'",
            dir.display()
        )));
    }
    let mut tables = BTreeMap::new();
    for name in cold_collections {
        if eng.has_table(name) {
            let nrows = eng.count_table(name);
            store.col_counts.insert(name.clone(), nrows);
            store.collections.insert(name.clone(), Vec::new());
            tables.insert(
                name.clone(),
                DiskColLazy {
                    row_count: nrows,
                    materialized: OnceLock::new(),
                },
            );
        }
    }
    if !tables.is_empty() {
        store.disk = Some(StoreDiskTier {
            engine: Arc::new(eng),
            tables,
            native_disk: false,
            writer_lock: None,
            read_error: OnceLock::new(),
        });
    }
    Ok(())
}

impl Store {
    /// Load snapshot+log into memory (no writer lock / no Persist).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let dir = path.as_ref();
        let cat = crate::catalog::fixture();
        if is_pure_disk_dir(dir) {
            return Ok(Self::open_native_disk(dir, &cat, false)?.0);
        }
        Ok(Self::open_with(dir, &cat, OpenMemOpts::default())?.0)
    }

    pub(crate) fn open_native_disk(
        dir: &Path,
        cat: &Catalog,
        sync_full: bool,
    ) -> Result<(Self, StoreOpenPhases), Error> {
        let mut phases = StoreOpenPhases::default();
        let t0 = Instant::now();
        persist::validate_data_dir(dir)?;
        let lock = persist::acquire_writer_lock(dir)?;
        phases.setup_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let eng = DiskEngine::open(dir, sync_full)?;
        phases.snapshot_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        let mut store = populate_store_from_native_engine(eng, cat, Some(Arc::new(lock)));
        store.data_dir = Some(dir.to_path_buf());
        let native_edges_path = dir.join("edges.seg");
        if native_edges_path.exists() {
            let seg = super::DiskGraphSegment::open_mmap(&native_edges_path)?;
            for e in seg.materialize_edges() {
                if !cat.rels.contains_key(&e.rel) {
                    store
                        .extra_rels
                        .entry(e.rel.clone())
                        .or_insert_with(|| persist::RelSnap {
                            name: e.rel.clone(),
                            stub: false,
                            reverse_of: None,
                            from_col: None,
                            to_col: None,
                            fields: Vec::new(),
                        });
                }
                store.append_edge_parts(&e.rel, &e.from, &e.to);
            }
        }
        phases.indexes_ms = t2.elapsed().as_secs_f64() * 1000.0;
        Ok((store, phases))
    }

    pub(crate) fn open_native_disk_read(
        dir: &Path,
        cat: &Catalog,
    ) -> Result<(Self, std::fs::File, StoreOpenPhases), Error> {
        let mut phases = StoreOpenPhases::default();
        let t0 = Instant::now();
        persist::validate_data_dir(dir)?;
        let lock = persist::acquire_reader_lock(dir)?;
        phases.setup_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let eng = DiskEngine::open_read_only(dir)?;
        phases.snapshot_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        let mut store = populate_store_from_native_engine(eng, cat, None);
        store.data_dir = Some(dir.to_path_buf());
        let native_edges_path = dir.join("edges.seg");
        if native_edges_path.exists() {
            let seg = super::DiskGraphSegment::open_mmap(&native_edges_path)?;
            for e in seg.materialize_edges() {
                if !cat.rels.contains_key(&e.rel) {
                    store
                        .extra_rels
                        .entry(e.rel.clone())
                        .or_insert_with(|| persist::RelSnap {
                            name: e.rel.clone(),
                            stub: false,
                            reverse_of: None,
                            from_col: None,
                            to_col: None,
                            fields: Vec::new(),
                        });
                }
                store.append_edge_parts(&e.rel, &e.from, &e.to);
            }
        }
        phases.indexes_ms = t2.elapsed().as_secs_f64() * 1000.0;
        Ok((store, lock, phases))
    }

    /// Recompute and rewrite `head` (and `snapshot` when present) with the current [`Catalog`]
    /// hash after replaying any uncheckpointed WAL frames. Used to migrate pre-2026-11-14
    /// databases whose `catalog_hash` included session `fk` / `guard` clauses.
    pub fn repair_catalog_hash(path: impl AsRef<Path>, cat: &Catalog) -> Result<String, Error> {
        let dir = path.as_ref();
        persist::validate_data_dir(dir)?;
        if !dir.exists() {
            return Err(Error::runtime(format!(
                "data dir not found: {}",
                dir.display()
            )));
        }
        let _lock = persist::acquire_writer_lock(dir)?;
        let _fence = persist::acquire_fence_exclusive(dir)?;

        let snap = persist::read_snapshot(dir)?;
        let start = snap.as_ref().map(|s| s.log_offset).unwrap_or(0);
        let prev_snap_hash = snap.as_ref().map(|s| s.catalog_hash.clone());
        let mut store = match snap {
            Some(s) => Self::from_snapshot_unindexed(dir, s)?,
            None => {
                let embed = persist::read_head(dir)?
                    .map(|h| h.embed_id)
                    .unwrap_or_else(|| cat.embed_id.clone());
                let mut st = Self::empty(embed);
                st.data_dir = Some(dir.to_path_buf());
                st
            }
        };
        store.rebuild_indexes();
        store.rebuild_row_maps();

        if let Some(mut log) = persist::open_log_read(dir)? {
            let min_gen = store.r#gen;
            let mut order = ReplayOrder::new(min_gen);
            let end = persist::replay_log(&mut log, min_gen, start, |rec| {
                if order.admit(rec.r#gen)? {
                    store.try_apply_record(&rec)?;
                }
                Ok(())
            })?;
            drop(log);
            let mut wlog = persist::open_log_unreserved(dir)?;
            persist::truncate_log_with_sync(&mut wlog, end, persist::SyncMode::Full)?;
        }

        let mut live = cat.clone();
        store.merge_extras_into(&mut live);
        let live_hash = catalog_hash(&live);

        if let Some(old_hash) = prev_snap_hash
            && old_hash != live_hash
            && let Some(mut snap_val) = persist::read_snapshot(dir)?
        {
            snap_val.catalog_hash = live_hash.clone();
            persist::write_snapshot(dir, &snap_val)?;
        }
        persist::write_head(
            dir,
            &Head {
                r#gen: store.r#gen,
                catalog_hash: live_hash.clone(),
                embed_id: store.embed_id.clone(),
            },
        )?;
        persist::sync_dir_checked(dir)?;
        Ok(live_hash)
    }

    /// Open durable data dir: memory image + exclusive Persist for writes.
    pub fn open_with(
        path: impl AsRef<Path>,
        cat: &Catalog,
        opts: impl Into<persist::OpenConfig>,
    ) -> Result<(Self, Persist), Error> {
        let (store, persist, _) = Self::open_with_profiled(path, cat, opts.into())?;
        Ok((store, persist))
    }

    /// Open durable data dir with per-frame recovery progress callbacks and cooperative
    /// cancellation (`LIN-0149`, `LIN-0150`).
    ///
    /// If `is_cancelled()` returns `true` before or during WAL replay, recovery aborts
    /// immediately with `Error::runtime("recovery canceled")` **without** truncating `log`,
    /// rewriting `head`, or mutating any files on disk.
    pub fn open_with_recovery_hooks<P, FProg, FCancel>(
        path: P,
        cat: &Catalog,
        opts: impl Into<persist::OpenConfig>,
        mut on_progress: FProg,
        mut is_cancelled: FCancel,
    ) -> Result<(Self, Persist), Error>
    where
        P: AsRef<Path>,
        FProg: FnMut(RecoveryProgress),
        FCancel: FnMut() -> bool,
    {
        let cfg = opts.into();
        let mem_opts = cfg.opts;
        let dir = path.as_ref();
        persist::validate_data_dir(dir)?;
        if is_cancelled() {
            return Err(Error::runtime("recovery canceled"));
        }

        // If `LOCK` already exists on disk, take the non-blocking exclusive flock without
        // creating or modifying any files so another live writer is rejected upfront while a
        // cancelled recovery leaves directory contents 100% untouched.
        let existing_lock = if dir.exists() && persist::lock_path(dir).exists() {
            Some(persist::open_writer_lock(dir, false)?)
        } else {
            None
        };

        let fixture_hash = catalog_hash(cat);
        let prev_dir_enc = persist::lookup_dir_wal_encryption(dir);
        persist::register_dir_wal_encryption(dir, cfg.wal_encryption.clone());
        struct RestoreEncGuard<'a> {
            dir: &'a Path,
            prev: Option<persist::WalEncryptionConfig>,
            armed: bool,
        }
        impl Drop for RestoreEncGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    persist::register_dir_wal_encryption(self.dir, self.prev.take());
                }
            }
        }
        let mut enc_guard = RestoreEncGuard {
            dir,
            prev: prev_dir_enc,
            armed: true,
        };
        let _tls_enc_res = persist::with_wal_encryption_scope(
            cfg.wal_encryption.as_ref(),
            || -> Result<(Self, Persist), Error> {
                if !is_cancelled() {
            if let Some(ref rcfg) = cfg.wal_redundancy {
                let _ = persist::heal_wal_dir(dir, rcfg)?;
            } else if dir.exists()
                && (persist::wal_fec_path(dir).exists() || persist::head_bak_path(dir).exists())
            {
                let _ = persist::heal_wal_dir(dir, &persist::WalRedundancyConfig::default())?;
            }
        }
        let snap = if dir.exists() {
            persist::read_snapshot(dir)?
        } else {
            None
        };
        if is_cancelled() {
            return Err(Error::runtime("recovery canceled"));
        }

        let start = snap.as_ref().map(|s| s.log_offset).unwrap_or(0);
        let snap_catalog_hash = snap.as_ref().map(|s| s.catalog_hash.clone());
        let snap_has_extras = snap
            .as_ref()
            .map(|s| {
                !s.extra_collections.is_empty()
                    || !s.extra_rels.is_empty()
                    || !s.extra_indexes.is_empty()
                    || !s.extra_filters.is_empty()
                    || !s.extra_owned.is_empty()
                    || !s.extra_constraints.is_empty()
            })
            .unwrap_or(false);

        let mut store = match snap {
            Some(s) => Self::from_snapshot_unindexed(dir, s)?,
            None => {
                let embed = if dir.exists() {
                    persist::read_head(dir)?
                        .map(|h| h.embed_id)
                        .unwrap_or_else(|| cat.embed_id.clone())
                } else {
                    cat.embed_id.clone()
                };
                let mut st = Self::empty(embed);
                st.data_dir = Some(dir.to_path_buf());
                st
            }
        };
        store.rebuild_indexes();
        store.rebuild_row_maps();
        if dir.exists() {
            let mut fts_cat = cat.clone();
            store.merge_extras_into(&mut fts_cat);
            store.try_load_fts(dir, &fts_cat);
        }

        let min_gen = store.r#gen;
        let mut wal_index = Vec::new();
        let hash_now = |store: &Store| -> String {
            let mut seen = cat.clone();
            store.merge_extras_into(&mut seen);
            catalog_hash(&seen)
        };
        let mut replay_hashes: Vec<String> = vec![hash_now(&store)];
        let mut order = ReplayOrder::new(min_gen);
        let mut has_segment_packs = false;
        let mut frames_replayed = 0usize;

        if dir.exists() {
            let chain_audit = persist::verify_wal_chain(dir)?;
            if !chain_audit.valid && chain_audit.v7_chained_frames > 0 {
                return Err(persist::io_err(
                    chain_audit
                        .error_reason
                        .unwrap_or_else(|| "broken LIN\\x07 wal hash chain".to_string()),
                ));
            }
        }

        let end = if dir.exists()
            && let Some(mut ro_log) = persist::open_log_read(dir)?
        {
            persist::replay_log_indexed_with_offset(
                &mut ro_log,
                min_gen,
                start,
                Some(&mut wal_index),
                &mut |rec, bytes_offset| {
                    if is_cancelled() {
                        return Err(Error::runtime("recovery canceled"));
                    }
                    if !order.admit(rec.r#gen)? {
                        return Ok(());
                    }
                    if pack_has_segment(&rec.pack) {
                        has_segment_packs = true;
                    }
                    store.try_apply_record(&rec)?;
                    if pack_changes_schema(&rec.pack) {
                        replay_hashes.push(hash_now(&store));
                    }
                    frames_replayed += 1;
                    on_progress(RecoveryProgress {
                        frames_replayed,
                        current_gen: store.r#gen,
                        bytes_offset,
                    });
                    if is_cancelled() {
                        return Err(Error::runtime("recovery canceled"));
                    }
                    Ok(())
                },
            )?
        } else {
            0
        };

        if is_cancelled() {
            return Err(Error::runtime("recovery canceled"));
        }

        let mut live = cat.clone();
        store.merge_extras_into(&mut live);
        let live_hash = catalog_hash(&live);

        let head_disk = if dir.exists() {
            persist::read_head(dir)?
        } else {
            None
        };
        let head_is_stale = head_disk.as_ref().is_some_and(|h| h.r#gen < min_gen);
        let mut caller_embed = live.clone();
        caller_embed.set_embed_id(cat.embed_id.clone());
        replay_hashes.push(catalog_hash(&caller_embed));
        if let Some(ref head) = head_disk
            && !head_is_stale
            && head.catalog_hash != live_hash
            && !replay_hashes.contains(&head.catalog_hash)
        {
            return Err(Error::runtime(format!(
                "catalog_hash mismatch: store={} catalog={}",
                head.catalog_hash, live_hash
            )));
        }
        if let Some(snap_hash) = snap_catalog_hash
            && snap_hash != live_hash
            && !snap_has_extras
            && snap_hash != fixture_hash
            && !replay_hashes.contains(&snap_hash)
        {
            return Err(Error::runtime(format!(
                "catalog_hash mismatch: snapshot={} catalog={}",
                snap_hash, live_hash
            )));
        }

        // Recovery succeeded and was not cancelled: finalize lock, WAL truncation, and `head`.
        drop(existing_lock);
        persist::ensure_dir(dir)?;
        let active_fault = cfg
            .fault_fs
            .clone()
            .or_else(|| persist::fault_fs::lookup_fault_fs_for_path(dir));
        let (lock, lock_lease) =
            persist::acquire_writer_lock_with_fault(dir, active_fault.as_ref())?;
        let (mut log, log_lease) =
            persist::open_log_unreserved_with_fault(dir, active_fault.as_ref())?;
        persist::truncate_log_with_sync(&mut log, end, mem_opts.sync)?;

        let head_needs_write = match &head_disk {
            Some(head) => {
                head.r#gen != store.r#gen
                    || head.catalog_hash != live_hash
                    || head.embed_id != store.embed_id
            }
            None => true,
        };
        if head_needs_write {
            persist::write_head(
                dir,
                &Head {
                    r#gen: store.r#gen,
                    catalog_hash: live_hash.clone(),
                    embed_id: store.embed_id.clone(),
                },
            )?;
        }
        store.ensure_fts(&live);

        let mut fault_fd_leases = Vec::new();
        if let Some(l) = lock_lease {
            fault_fd_leases.push(l);
        }
        if let Some(l) = log_lease {
            fault_fd_leases.push(l);
        }
        if let Some(ref fs) = active_fault {
            persist::fault_fs::inc_active_shim();
            persist::fault_fs::register_wal_fd(
                &log,
                dir.join(persist::LOG_NAME),
                Arc::clone(fs),
                end,
            );
        }

        let redundancy = match cfg.wal_redundancy {
            Some(rcfg) => Some(persist::WalRedundancyState::attach(
                dir,
                rcfg,
                mem_opts.sync,
            )?),
            None => None,
        };
        if cfg.wal_archive.is_some() {
            let _ = persist::ensure_archive_initialized(dir, &mut store, &live_hash)?;
        }

        let persist = Persist {
            dir: dir.to_path_buf(),
            log,
            lock,
            lock_owner_pid: std::process::id(),
            catalog_hash: live_hash,
            writes_since_snapshot: 0,
            encode_buf: Vec::with_capacity(64 * 1024),
            encoder: persist::acquire_encoder(),
            sync: mem_opts.sync,
            cold: mem_opts.cold,
            wal_dictionary: cfg.wal_dictionary,
            log_bytes: end,
            wal_index,
            has_segment_packs,
            fault_fs: active_fault,
            fault_fd_leases,
            redundancy,
            wal_archive: cfg.wal_archive,
            encryption: cfg.wal_encryption.clone(),
        };
        Ok((store, persist))
            },
        )?;
        enc_guard.armed = false;
        Ok(_tls_enc_res)
    }

    pub(crate) fn open_with_profiled(
        path: impl AsRef<Path>,
        cat: &Catalog,
        cfg: persist::OpenConfig,
    ) -> Result<(Self, Persist, StoreOpenPhases), Error> {
        let opts = cfg.opts;
        let mut phases = StoreOpenPhases::default();
        let phase = Instant::now();
        let dir = path.as_ref();
        let had_existing_files = dir.exists()
            && (persist::head_path(dir).exists()
                || persist::snapshot_path(dir).exists()
                || persist::log_path(dir).exists());
        persist::ensure_dir(dir)?;
        let active_fault = cfg
            .fault_fs
            .clone()
            .or_else(|| persist::fault_fs::lookup_fault_fs_for_path(dir));
        if had_existing_files && let Some(ref fs) = active_fault {
            fs.check_op(persist::FaultOp::Reopen, dir, 0).map_err(|k| {
                persist::io_err_from_os(k.into_io_error(persist::FaultOp::Reopen, dir))
            })?;
        }
        let (lock, lock_lease) =
            persist::acquire_writer_lock_with_fault(dir, active_fault.as_ref())?;
        let prev_dir_enc = persist::lookup_dir_wal_encryption(dir);
        persist::register_dir_wal_encryption(dir, cfg.wal_encryption.clone());
        struct RestoreEncGuard<'a> {
            dir: &'a Path,
            prev: Option<persist::WalEncryptionConfig>,
            armed: bool,
        }
        impl Drop for RestoreEncGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    persist::register_dir_wal_encryption(self.dir, self.prev.take());
                }
            }
        }
        let mut enc_guard = RestoreEncGuard {
            dir,
            prev: prev_dir_enc,
            armed: true,
        };
        let open_res = persist::with_wal_encryption_scope(
            cfg.wal_encryption.as_ref(),
            || -> Result<(Self, Persist, StoreOpenPhases), Error> {
                if let Some(ref rcfg) = cfg.wal_redundancy {
            let _ = persist::heal_wal_dir(dir, rcfg)?;
        } else if had_existing_files
            && (persist::wal_fec_path(dir).exists() || persist::head_bak_path(dir).exists())
        {
            let _ = persist::heal_wal_dir(dir, &persist::WalRedundancyConfig::default())?;
        }
        let fixture_hash = catalog_hash(cat);
        phases.setup_ms = phase.elapsed().as_secs_f64() * 1000.0;

        let phase = Instant::now();
        let snap = persist::read_snapshot(dir)?;
        let start = snap.as_ref().map(|s| s.log_offset).unwrap_or(0);
        let snap_catalog_hash = snap.as_ref().map(|s| s.catalog_hash.clone());
        let snap_has_extras = snap
            .as_ref()
            .map(|s| {
                !s.extra_collections.is_empty()
                    || !s.extra_rels.is_empty()
                    || !s.extra_indexes.is_empty()
                    || !s.extra_filters.is_empty()
                    || !s.extra_owned.is_empty()
                    || !s.extra_constraints.is_empty()
            })
            .unwrap_or(false);

        let mut store = match snap {
            Some(s) => Self::from_snapshot_unindexed(dir, s)?,
            None => {
                let embed = persist::read_head(dir)?
                    .map(|h| h.embed_id)
                    .unwrap_or_else(|| cat.embed_id.clone());
                let mut st = Self::empty(embed);
                st.data_dir = Some(dir.to_path_buf());
                st
            }
        };
        phases.snapshot_ms = phase.elapsed().as_secs_f64() * 1000.0;

        let phase = Instant::now();
        store.rebuild_indexes();
        phases.indexes_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();
        store.rebuild_row_maps();
        phases.row_maps_ms = phase.elapsed().as_secs_f64() * 1000.0;

        let mut fts_cat = cat.clone();
        store.merge_extras_into(&mut fts_cat);
        let fts_t0 = Instant::now();
        store.try_load_fts(dir, &fts_cat);
        let mut fts_ms = fts_t0.elapsed().as_secs_f64() * 1000.0;

        let phase = Instant::now();
        let chain_audit = persist::verify_wal_chain(dir)?;
        if !chain_audit.valid && chain_audit.v7_chained_frames > 0 {
            return Err(persist::io_err(
                chain_audit
                    .error_reason
                    .unwrap_or_else(|| "broken LIN\\x07 wal hash chain".to_string()),
            ));
        }
        let (mut log, log_lease) =
            persist::open_log_unreserved_with_fault(dir, active_fault.as_ref())?;
        let min_gen = store.r#gen;
        let mut wal_index = Vec::new();
        // Every catalog hash the store goes through while the log is replayed. `head` is
        // refreshed only on checkpoint, open and close (the log is authoritative), so
        // when the log carries schema records it may describe any of these states, not
        // only the final one.
        let hash_now = |store: &Store| -> String {
            let mut seen = cat.clone();
            store.merge_extras_into(&mut seen);
            catalog_hash(&seen)
        };
        let mut replay_hashes: Vec<String> = vec![hash_now(&store)];
        let mut order = ReplayOrder::new(min_gen);
        let mut has_segment_packs = false;
        let end = persist::replay_log_indexed(
            &mut log,
            min_gen,
            start,
            Some(&mut wal_index),
            &mut |rec| {
                if !order.admit(rec.r#gen)? {
                    return Ok(());
                }
                if pack_has_segment(&rec.pack) {
                    has_segment_packs = true;
                }
                store.try_apply_record(&rec)?;
                if pack_changes_schema(&rec.pack) {
                    replay_hashes.push(hash_now(&store));
                }
                Ok(())
            },
        )?;
        persist::truncate_log_with_sync(&mut log, end, opts.sync)?;
        phases.wal_ms = phase.elapsed().as_secs_f64() * 1000.0;

        let phase = Instant::now();
        let mut live = cat.clone();
        store.merge_extras_into(&mut live);
        let live_hash = catalog_hash(&live);

        let head_disk = persist::read_head(dir)?;
        // `head` is rewritten after the snapshot it describes, so a crash in between leaves
        // a head older than the snapshot. Its catalog hash then describes a catalog from
        // before the snapshot and proves nothing; the snapshot's own hash is checked below.
        let head_is_stale = head_disk.as_ref().is_some_and(|h| h.r#gen < min_gen);
        // Releases before the embedder id was kept in step wrote `head` with the hash of
        // the catalog as opened (the caller's embedder id) next to a different embedder
        // id; that pairing describes the same catalog.
        let mut caller_embed = live.clone();
        caller_embed.set_embed_id(cat.embed_id.clone());
        replay_hashes.push(catalog_hash(&caller_embed));
        if let Some(ref head) = head_disk
            && !head_is_stale
            && head.catalog_hash != live_hash
            && !replay_hashes.contains(&head.catalog_hash)
        {
            return Err(Error::runtime(format!(
                "catalog_hash mismatch: store={} catalog={}",
                head.catalog_hash, live_hash
            )));
        }
        if let Some(snap_hash) = snap_catalog_hash
            && snap_hash != live_hash
            && !snap_has_extras
            && snap_hash != fixture_hash
            && !replay_hashes.contains(&snap_hash)
        {
            return Err(Error::runtime(format!(
                "catalog_hash mismatch: snapshot={} catalog={}",
                snap_hash, live_hash
            )));
        }

        let head_needs_write = match &head_disk {
            Some(head) => {
                head.r#gen != store.r#gen
                    || head.catalog_hash != live_hash
                    || head.embed_id != store.embed_id
            }
            None => true,
        };
        if head_needs_write {
            persist::write_head(
                dir,
                &Head {
                    r#gen: store.r#gen,
                    catalog_hash: live_hash.clone(),
                    embed_id: store.embed_id.clone(),
                },
            )?;
        }
        phases.metadata_ms = phase.elapsed().as_secs_f64() * 1000.0;

        let fts_t1 = Instant::now();
        store.ensure_fts(&live);
        fts_ms += fts_t1.elapsed().as_secs_f64() * 1000.0;
        phases.fts_ms = fts_ms;

        let mut fault_fd_leases = Vec::new();
        if let Some(l) = lock_lease {
            fault_fd_leases.push(l);
        }
        if let Some(l) = log_lease {
            fault_fd_leases.push(l);
        }
        if let Some(ref fs) = active_fault {
            persist::fault_fs::inc_active_shim();
            persist::fault_fs::register_wal_fd(
                &log,
                dir.join(persist::LOG_NAME),
                Arc::clone(fs),
                end,
            );
        }

        let redundancy = match cfg.wal_redundancy {
            Some(rcfg) => Some(persist::WalRedundancyState::attach(dir, rcfg, opts.sync)?),
            None => None,
        };
        if cfg.wal_archive.is_some() {
            let _ = persist::ensure_archive_initialized(dir, &mut store, &live_hash)?;
        }

        let persist = Persist {
            dir: dir.to_path_buf(),
            log,
            lock,
            lock_owner_pid: std::process::id(),
            catalog_hash: live_hash,
            writes_since_snapshot: 0,
            encode_buf: Vec::with_capacity(64 * 1024),
            encoder: persist::acquire_encoder(),
            sync: opts.sync,
            cold: opts.cold,
            wal_dictionary: cfg.wal_dictionary,
            log_bytes: end,
            wal_index,
            has_segment_packs,
            fault_fs: active_fault,
            fault_fd_leases,
            redundancy,
            wal_archive: cfg.wal_archive,
            encryption: cfg.wal_encryption.clone(),
        };
        Ok((store, persist, phases))
            },
        )?;
        enc_guard.armed = false;
        Ok(open_res)
    }

    /// Read-only open: replay into memory, do not truncate log or write head.
    pub fn open_read_with(
        path: impl AsRef<Path>,
        cat: &Catalog,
    ) -> Result<(Self, std::fs::File), Error> {
        let (store, lock, _) = Self::open_read_with_profiled(path, cat)?;
        Ok((store, lock))
    }

    pub(crate) fn open_read_with_profiled(
        path: impl AsRef<Path>,
        cat: &Catalog,
    ) -> Result<(Self, std::fs::File, StoreOpenPhases), Error> {
        let dir = path.as_ref();
        if is_pure_disk_dir(dir) {
            return Self::open_native_disk_read(dir, cat);
        }
        let mut phases = StoreOpenPhases::default();
        let phase = Instant::now();
        persist::validate_data_dir(dir)?;
        if !dir.exists() {
            return Err(Error::runtime(format!(
                "data dir not found: {}",
                dir.display()
            )));
        }
        let lock = persist::acquire_reader_lock(dir)?;
        phases.setup_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();
        let snap = persist::read_snapshot(dir)?;
        let start = snap.as_ref().map(|s| s.log_offset).unwrap_or(0);
        let mut store = match snap {
            Some(s) => Self::from_snapshot_unindexed(dir, s)?,
            None => {
                let embed = persist::read_head(dir)?
                    .map(|h| h.embed_id)
                    .unwrap_or_else(|| cat.embed_id.clone());
                let mut st = Self::empty(embed);
                st.data_dir = Some(dir.to_path_buf());
                st
            }
        };
        phases.snapshot_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();
        store.rebuild_indexes();
        phases.indexes_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();
        store.rebuild_row_maps();
        phases.row_maps_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let mut fts_cat = cat.clone();
        store.merge_extras_into(&mut fts_cat);
        let fts_t0 = Instant::now();
        store.try_load_fts(dir, &fts_cat);
        let mut fts_ms = fts_t0.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();
        let mut log = persist::open_log_read(dir)?;
        let min_gen = store.r#gen;
        if let Some(log) = log.as_mut() {
            let dir_enc = persist::lookup_dir_wal_encryption(dir);
            let mut order = ReplayOrder::new(min_gen);
            let _ = persist::with_wal_encryption_scope(dir_enc.as_ref(), || {
                persist::replay_log(log, min_gen, start, |rec| {
                    if order.admit(rec.r#gen)? {
                        store.try_apply_record(&rec)?;
                    }
                    Ok(())
                })
            })?;
        }
        phases.wal_ms = phase.elapsed().as_secs_f64() * 1000.0;
        let mut live = cat.clone();
        store.merge_extras_into(&mut live);
        let fts_t1 = Instant::now();
        store.ensure_fts(&live);
        fts_ms += fts_t1.elapsed().as_secs_f64() * 1000.0;
        phases.fts_ms = fts_ms;
        Ok((store, lock, phases))
    }

    pub(crate) fn from_snapshot(dir: &Path, s: Snapshot) -> Result<Self, Error> {
        let mut store = Self::from_snapshot_unindexed(dir, s)?;
        store.rebuild_indexes();
        store.rebuild_row_maps();
        Ok(store)
    }

    pub(crate) fn from_snapshot_with_disk_engine(
        dir: &Path,
        mut s: Snapshot,
        eng: Option<DiskEngine>,
    ) -> Result<Self, Error> {
        let cold = std::mem::take(&mut s.cold_collections);
        let mut store = Self::from_snapshot_unindexed(dir, s)?;
        if !cold.is_empty()
            && let Some(eng) = eng
        {
            attach_cold_disk_engine(&mut store, eng, dir, &cold)?;
        }
        store.rebuild_indexes();
        store.rebuild_row_maps();
        Ok(store)
    }

    pub(super) fn from_snapshot_unindexed(dir: &Path, mut s: Snapshot) -> Result<Self, Error> {
        let col_counts = {
            let mut counts = FxHashMap::default();
            for (name, rows) in &s.collections {
                counts.insert(name.clone(), rows.len());
            }
            counts
        };
        let edges = super::EdgeList::from(std::mem::take(&mut s.edges));
        let mut store = Self {
            r#gen: s.r#gen,
            embed_id: std::mem::take(&mut s.embed_id),
            next_id: s.next_id,
            collections: std::mem::take(&mut s.collections).into(),
            edges,
            extra_collections: std::mem::take(&mut s.extra_collections),
            extra_rels: std::mem::take(&mut s.extra_rels),
            extra_indexes: std::mem::take(&mut s.extra_indexes),
            extra_filters: std::mem::take(&mut s.extra_filters),
            extra_owned: std::mem::take(&mut s.extra_owned),
            extra_constraints: std::mem::take(&mut s.extra_constraints),
            indexes: BTreeMap::new(),
            fts: BTreeMap::new(),
            hnsw: BTreeMap::new(),
            filtered_hnsw_enabled: false,
            by_id: BTreeMap::new(),
            docs_by_uri: FxHashMap::default(),
            facts_by_spo: FxHashMap::default(),
            graph_adj: super::edges::GraphAdjIndex::unsynced(),
            cold_graph: None,
            docs_id: Vec::new(),
            docs_title: Vec::new(),
            docs_title_packed: OnceLock::new(),
            docs_epoch: next_docs_epoch(),
            docs_layer: DictColumn::new(),
            docs_wing: DictColumn::new(),
            last_doc_id_idx: std::sync::atomic::AtomicUsize::new(usize::MAX),
            docs_moved_ids: smallvec::SmallVec::new(),
            docs_moved_idxs: smallvec::SmallVec::new(),
            retired_doc_ids: smallvec::SmallVec::new(),
            retired_arcs: smallvec::SmallVec::new(),
            fts_deferred_doc_swaps: smallvec::SmallVec::new(),
            deferred_doc_wing_updates: smallvec::SmallVec::new(),
            retired_rows: smallvec::SmallVec::new(),
            retired_cells: smallvec::SmallVec::new(),
            orders_id: Vec::new(),
            orders_user_id: Vec::new(),
            orders_total: Vec::new(),
            orders_total_tag: Vec::new(),
            users_id: Vec::new(),
            users_email: Vec::new(),
            facts_s: Vec::new(),
            facts_p: Vec::new(),
            facts_o: Vec::new(),
            facts_rows_stale: false,
            col_counts,
            disk: None,
            cold_fts_disk: BTreeMap::new(),
            dirty_fts_disk: BTreeMap::new(),
            overlay_savepoint_fts: None,
            overlay_savepoint_edges: None,
            disk_cluster_keys: BTreeMap::new(),
            disk_compact_requests: Vec::new(),
            data_dir: Some(dir.to_path_buf()),
        };
        for name in store.extra_collections.keys() {
            store.collections.entry(name.clone()).or_default();
        }
        // The snapshot holds no rows for its cold collections: they must come from the
        // disk tier. Treating a missing manifest or table as an empty collection would
        // lose the data silently, and the next checkpoint would make that permanent.
        if !s.cold_collections.is_empty() && !is_disk_dir(dir) {
            return Err(Error::runtime(format!(
                "snapshot lists cold collections {:?} but the disk manifest is missing in '{}'",
                s.cold_collections,
                dir.display()
            )));
        }
        if !s.cold_collections.is_empty() {
            let eng = DiskEngine::open_read_only(dir)?;
            attach_cold_disk_engine(&mut store, eng, dir, &s.cold_collections)?;
        }
        // Re-attach cold `mmap` graph segment (`cold/graph.seg`) if persisted on checkpoint
        // AND its exact edge multiset matches `store.edges`:
        let cold_graph_path = dir.join("cold").join("graph.seg");
        if !store.edges.is_empty()
            && cold_graph_path.exists()
            && let Ok(seg) = super::DiskGraphSegment::open_mmap(&cold_graph_path)
            && seg.total_edges() == store.edges.len()
            && seg.matches_edges(&store.edges)
        {
            store.edges.clear();
            store.edges.shrink_to_fit();
            store.graph_adj = super::edges::GraphAdjIndex::empty_at(store.edges.epoch());
            store.cold_graph = Some(Arc::new(seg));
            store.edges.invalidate_csr();
        }
        Ok(store)
    }

    /// Capture current memory image (for backup / checkpoint payload).
    pub fn capture_snapshot(&mut self, catalog_hash: impl Into<String>) -> Snapshot {
        self.capture_snapshot_at(catalog_hash, 0)
    }

    pub fn capture_snapshot_at(
        &mut self,
        catalog_hash: impl Into<String>,
        log_offset: u64,
    ) -> Snapshot {
        self.ensure_facts_rows();
        let disk_names: Vec<String> = self
            .disk
            .as_ref()
            .map(|d| d.tables.keys().cloned().collect())
            .unwrap_or_default();
        for name in disk_names {
            self.promote_disk_col(&name);
        }
        self.promote_cold_graph();
        self.capture_promoted_snapshot(catalog_hash.into(), log_offset)
    }

    /// Strict snapshot capture for durability-critical internal paths. Unlike the legacy
    /// compatibility API above, a damaged cold segment must not become an empty backup.
    pub fn try_capture_snapshot(
        &mut self,
        catalog_hash: impl Into<String>,
    ) -> Result<Snapshot, Error> {
        self.try_capture_snapshot_at(catalog_hash, 0)
    }

    pub fn try_capture_snapshot_at(
        &mut self,
        catalog_hash: impl Into<String>,
        log_offset: u64,
    ) -> Result<Snapshot, Error> {
        self.ensure_facts_rows();
        self.check_cold_read_health()?;
        let disk_names: Vec<String> = self
            .disk
            .as_ref()
            .map(|d| d.tables.keys().cloned().collect())
            .unwrap_or_default();
        for name in disk_names {
            self.try_promote_disk_col(&name)?;
        }
        self.promote_cold_graph();
        Ok(self.capture_promoted_snapshot(catalog_hash.into(), log_offset))
    }

    fn capture_promoted_snapshot(&mut self, catalog_hash: String, log_offset: u64) -> Snapshot {
        Snapshot {
            r#gen: self.r#gen,
            embed_id: self.embed_id.clone(),
            next_id: self.next_id,
            catalog_hash,
            log_offset,
            collections: (*self.collections).clone(),
            edges: self.edges.to_vec(),
            extra_collections: self.extra_collections.clone(),
            extra_rels: self.extra_rels.clone(),
            extra_indexes: self.extra_indexes.clone(),
            extra_filters: self.extra_filters.clone(),
            extra_owned: self.extra_owned.clone(),
            cold_collections: Vec::new(),
            extra_constraints: self.extra_constraints.clone(),
        }
    }

    pub fn merge_extras_into(&self, cat: &mut Catalog) {
        for (name, fields) in &self.extra_owned {
            let fields = fields
                .iter()
                .map(|(n, t)| (n.clone(), TypeExpr::from_schema_snap_str(t)))
                .collect();
            let _ = cat.apply_decl(&Decl::Owned {
                name: name.clone(),
                fields,
            });
        }
        for c in self.extra_collections.values() {
            let is_exact = c.fields.iter().any(|(n, _)| n == "__lin_exact__");
            if let Some(existing) = cat.collections.get_mut(&c.name) {
                if is_exact {
                    existing.append_only = c.append_only;
                    if c.fields.iter().any(|(n, _)| n == "__lin_strict__") {
                        existing.schema_mode = Some(crate::catalog::SchemaMode::Strict);
                    }
                    let mut next_fields = BTreeMap::new();
                    for (fname, tname) in &c.fields {
                        if fname == "__lin_exact__" || fname == "__lin_strict__" {
                            continue;
                        }
                        let expr = TypeExpr::from_schema_snap_str(tname);
                        if let Ok(mut finfo) =
                            crate::catalog::field_info_from_type_expr(fname, &expr)
                        {
                            if let Some(prev) = existing.fields.get(fname)
                                && prev.ty == finfo.ty
                                && prev.union == finfo.union
                            {
                                finfo.fts = prev.fts;
                                finfo.unique = prev.unique;
                            }
                            next_fields.insert(fname.clone(), finfo);
                        }
                    }
                    if !next_fields.is_empty() {
                        existing.fields = next_fields;
                    }
                    continue;
                }
                for (fname, tname) in &c.fields {
                    if fname == "__lin_strict__" || fname == "__lin_exact__" {
                        continue;
                    }
                    if !existing.fields.contains_key(fname) {
                        let expr = TypeExpr::from_schema_snap_str(tname);
                        if let Ok(finfo) = crate::catalog::field_info_from_type_expr(fname, &expr) {
                            existing.fields.insert(fname.clone(), finfo);
                        }
                    }
                }
                continue;
            }
            let mut strict = false;
            let fields = c
                .fields
                .iter()
                .filter_map(|(n, t)| {
                    if n == "__lin_strict__" {
                        strict = true;
                        return None;
                    }
                    if n == "__lin_exact__" {
                        return None;
                    }
                    Some((n.clone(), TypeExpr::from_schema_snap_str(t)))
                })
                .collect();
            let _ = cat.apply_decl(&Decl::Col {
                name: c.name.clone(),
                append: c.append_only,
                strict,
                fields,
            });
        }
        // Apply base relations before `RelReverse` backlinks so lexicographically earlier
        // reverse aliases (`cited_by < cites`) never fail `apply_decl` during catalog replay.
        for r in self.extra_rels.values().filter(|r| r.reverse_of.is_none()) {
            let fields = r
                .fields
                .iter()
                .map(|(fk, fty)| (fk.clone(), TypeExpr::from_schema_snap_str(fty)))
                .collect();
            let _ = cat.apply_decl(&Decl::Rel {
                name: r.name.clone(),
                stub: r.stub,
                from_col: r.from_col.clone(),
                to_col: r.to_col.clone(),
                fields,
            });
        }
        // Reverse aliases may depend on other aliases that sort after them. Retry
        // deferred declarations until resolved, stopping if no progress is possible.
        let mut pending: Vec<_> = self
            .extra_rels
            .values()
            .filter_map(|r| r.reverse_of.as_ref().map(|of| (r, of)))
            .collect();
        while !pending.is_empty() {
            let before = pending.len();
            pending.retain(|(r, of)| {
                cat.apply_decl(&Decl::RelReverse {
                    name: r.name.clone(),
                    of: (*of).clone(),
                })
                .is_err()
            });
            if pending.len() == before {
                break;
            }
        }
        for idx in self.extra_indexes.values() {
            let pred = idx
                .pred_src
                .as_deref()
                .and_then(|src| crate::parse::parse_pred_src(src).ok());
            let _ = cat.apply_decl(&Decl::Index {
                collection: idx.collection.clone(),
                unique: idx.unique,
                fields: idx.fields.clone(),
                pred,
            });
        }
        for (collection, src) in &self.extra_filters {
            if let Ok(pred) = crate::parse::parse_pred_src(src) {
                let _ = cat.apply_decl(&Decl::Filter {
                    collection: collection.clone(),
                    pred: Some(pred),
                    src: src.clone(),
                });
            }
        }
        for (name, constraint) in &self.extra_constraints {
            cat.constraints.insert(name.clone(), constraint.clone());
        }
        if !self.extra_constraints.is_empty() {
            cat.refresh_hash();
        }
        if cat.embed_id != self.embed_id {
            cat.set_embed_id(self.embed_id.clone());
        }
    }

    pub(crate) fn durable_commit_facts_preencoded(
        &self,
        persist: &mut Persist,
        n: u32,
        encoded_spo: &[u8],
    ) -> Result<(), Error> {
        let rec_gen = self.r#gen.saturating_add(1);
        let prev_log_bytes = persist.log_bytes;
        let append_sync = persist.append_sync();
        let enc_cfg = persist.encryption.clone();
        persist::with_wal_encryption_scope(enc_cfg.as_ref(), || -> Result<(), Error> {
            let Persist {
                log,
                encode_buf,
                log_bytes,
                ..
            } = persist;
            persist::append_facts_v2_preencoded(
                log,
                rec_gen,
                self.next_id,
                n,
                encoded_spo,
                encode_buf,
                append_sync,
                log_bytes,
            )
        })?;
        if persist.encode_buf.capacity() > 1024 * 1024 {
            persist.encode_buf.clear();
            persist.encode_buf.shrink_to(256 * 1024);
        }
        persist.wal_index.push((rec_gen, prev_log_bytes));
        persist.note_frames_appended(prev_log_bytes)?;
        persist.writes_since_snapshot = persist.writes_since_snapshot.saturating_add(1);
        Ok(())
    }

    /// Flush one committed pack to the log (data sync). Head is updated durably
    /// on checkpoint/close only (soft head skipped on the hot path).
    pub fn durable_commit(&self, persist: &mut Persist, pack: Pack) -> Result<(), Error> {
        self.durable_commit_prepared(persist, pack, None)
    }

    pub(crate) fn durable_commit_ref(
        &self,
        persist: &mut Persist,
        pack: &Pack,
    ) -> Result<(), Error> {
        let prev_log_bytes = persist.log_bytes;
        let rec_gen = self.r#gen.saturating_add(1);
        let append_sync = persist.append_sync();
        let enc_cfg = persist.encryption.clone();
        persist::with_wal_encryption_scope(enc_cfg.as_ref(), || -> Result<(), Error> {
            let Persist {
                log,
                encode_buf,
                log_bytes,
                ..
            } = persist;
            persist::append_record_v1_ref(
                log,
                rec_gen,
                self.next_id,
                pack,
                encode_buf,
                append_sync,
                log_bytes,
            )
        })?;
        if persist.encode_buf.capacity() > 1024 * 1024 {
            persist.encode_buf.clear();
            persist.encode_buf.shrink_to(256 * 1024);
        }
        persist.wal_index.push((rec_gen, prev_log_bytes));
        persist.note_frames_appended(prev_log_bytes)?;
        persist.writes_since_snapshot = persist.writes_since_snapshot.saturating_add(1);
        Ok(())
    }

    pub(crate) fn durable_commit_prepared(
        &self,
        persist: &mut Persist,
        pack: Pack,
        prepared: Option<crate::persist::PreparedEncoding>,
    ) -> Result<(), Error> {
        let mut pack = pack;
        slim_delete_rows(&mut pack);
        let rec = LogRecord {
            r#gen: self.r#gen.saturating_add(1),
            next_id: self.next_id,
            pack,
        };
        let sync = persist.append_sync();
        let wal_dict = persist.wal_dictionary;
        let prev_log_bytes = persist.log_bytes;
        let rec_gen = rec.r#gen;
        let enc_cfg = persist.encryption.clone();
        persist::with_wal_encryption_scope(enc_cfg.as_ref(), || {
            persist::with_dictionary_writer_opt(wal_dict, || -> Result<(), Error> {
                let Persist {
                    log,
                    encode_buf,
                    log_bytes,
                    ..
                } = persist;
                match prepared {
                    Some(persist::PreparedEncoding::Direct {
                        generation,
                        next_id,
                        collection,
                        fields,
                        rows,
                        magic,
                        checksum,
                    }) => {
                        let valid = rec.r#gen == generation
                            && rec.next_id == next_id
                            && matches!(&rec.pack, Pack::InsertCols { collection: c, fields: f, n, edges, .. }
                                if c == &collection && f == &fields && *n == rows && edges.is_empty());
                        if valid {
                            if let Some(csum) = checksum {
                                persist::write_frame_precomputed(
                                    log, &magic, encode_buf, csum, sync, log_bytes,
                                )?;
                            } else {
                                persist::write_frame(log, &magic, encode_buf, sync, log_bytes)?;
                            }
                        } else {
                            persist::append_record(log, &rec, encode_buf, sync, log_bytes)?;
                        }
                    }
                    Some(persist::PreparedEncoding::Ready(encoded)) => {
                        persist::append_prepared_record(
                            log, &rec, encoded, encode_buf, sync, log_bytes,
                        )?;
                    }
                    Some(persist::PreparedEncoding::Failed(error)) => return Err(error),
                    Some(persist::PreparedEncoding::Panicked(payload)) => {
                        std::panic::resume_unwind(payload)
                    }
                    None => persist::append_record(log, &rec, encode_buf, sync, log_bytes)?,
                }
                Ok(())
            })
        })?;
        if persist.encode_buf.capacity() > 1024 * 1024 {
            persist.encode_buf.clear();
            persist.encode_buf.shrink_to(256 * 1024);
        }
        persist.wal_index.push((rec_gen, prev_log_bytes));
        persist.note_frames_appended(prev_log_bytes)?;
        persist.writes_since_snapshot = persist.writes_since_snapshot.saturating_add(1);
        Ok(())
    }

    pub fn maybe_checkpoint(&mut self, persist: &mut Persist) -> Result<(), Error> {
        if (persist.writes_since_snapshot >= persist::SNAPSHOT_EVERY
            && persist.log_bytes >= 4 * 1024 * 1024)
            || persist.writes_since_snapshot >= 4096
        {
            self.write_snapshot(persist)?;
        }
        Ok(())
    }

    /// Return current uncheckpointed WAL byte debt accumulated since the last snapshot (`LIN-0190`).
    pub fn checkpoint_debt_bytes(&self, persist: &Persist) -> u64 {
        let _ = self;
        persist.log_bytes
    }

    /// Estimate the serialized `0x03` snapshot byte size without allocating or mutating state (`LIN-0191`).
    pub fn forecast_checkpoint_bytes(&self) -> u64 {
        // 0x03 magic (5) + header_len (4) + base msgpack header (~96) + chunk_count (4) + LCRC trailer (8)
        let mut est: u64 = 117;
        est = est.saturating_add((self.edges.len() as u64).saturating_mul(48));
        est = est.saturating_add((self.extra_collections.len() as u64).saturating_mul(64));
        est = est.saturating_add((self.extra_rels.len() as u64).saturating_mul(32));
        est = est.saturating_add((self.extra_indexes.len() as u64).saturating_mul(48));
        est = est.saturating_add((self.extra_filters.len() as u64).saturating_mul(48));
        est = est.saturating_add((self.extra_owned.len() as u64).saturating_mul(48));

        for (name, rows) in &self.collections {
            let chunk_hdr = 6u64 + name.len() as u64;
            if self.is_disk_backed(name) {
                est = est.saturating_add(chunk_hdr);
                continue;
            }
            if name == "facts"
                && rows.is_empty()
                && self.facts_rows_stale
                && !self.facts_s.is_empty()
            {
                let n = self.facts_s.len();
                let sample_n = n.min(16);
                let mut sample_bytes = 0usize;
                for i in 0..sample_n {
                    sample_bytes +=
                        self.facts_s[i].len() + self.facts_p[i].len() + self.facts_o[i].len() + 18;
                }
                let avg = (sample_bytes / sample_n).max(24) as u64;
                let chunks = n.div_ceil(512).max(1) as u64;
                let raw = (n as u64).saturating_mul(avg);
                let encoded = if cfg!(feature = "compress-zstd") {
                    (raw / 2).max(16)
                } else {
                    raw
                };
                est = est
                    .saturating_add(chunks.saturating_mul(chunk_hdr))
                    .saturating_add(encoded);
                continue;
            }
            if rows.is_empty() {
                est = est.saturating_add(chunk_hdr);
                continue;
            }
            let sample_n = rows.len().min(16);
            let step = (rows.len() / sample_n).max(1);
            let mut sample_bytes = 0usize;
            let mut taken = 0usize;
            let mut idx = 0usize;
            while idx < rows.len() && taken < sample_n {
                sample_bytes += crate::store::row_byte_size(&rows[idx]).saturating_add(16);
                taken += 1;
                idx += step;
            }
            let avg = (sample_bytes / taken.max(1)).max(16) as u64;
            let chunks = rows.len().div_ceil(512).max(1) as u64;
            let raw = (rows.len() as u64).saturating_mul(avg);
            let encoded = if cfg!(feature = "compress-zstd") {
                (raw * 3 / 5).max(16)
            } else {
                raw
            };
            est = est
                .saturating_add(chunks.saturating_mul(chunk_hdr))
                .saturating_add(encoded);
        }
        est
    }

    /// Force a durable checkpoint (snapshot + head fsync).
    pub fn checkpoint(&mut self, persist: &mut Persist) -> Result<(), Error> {
        self.write_snapshot(persist)
    }

    /// Force a durable checkpoint and return execution, size, and tiering metrics (`LIN-0189`, `LIN-0192`).
    pub fn checkpoint_with_metrics(
        &mut self,
        persist: &mut Persist,
    ) -> Result<CheckpointMetrics, Error> {
        let t0 = Instant::now();
        let wal_bytes_before = self.checkpoint_debt_bytes(persist);
        let forecast_snapshot_bytes = self.forecast_checkpoint_bytes();
        let (cold_tables, in_memory_rows) = self.write_snapshot_staged(persist)?;
        let duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(CheckpointMetrics {
            generation: self.r#gen,
            wal_bytes_before,
            forecast_snapshot_bytes,
            duration_ms,
            cold_tables,
            in_memory_rows,
        })
    }

    pub fn write_snapshot(&mut self, persist: &mut Persist) -> Result<(), Error> {
        self.checkpoint_with_metrics(persist).map(|_| ())
    }

    fn write_snapshot_staged(&mut self, persist: &mut Persist) -> Result<(usize, usize), Error> {
        let stage_err =
            |stage: &'static str| move |e: Error| CheckpointStageError::new(stage, e).into_error();

        // Exclude open_read processes while publishing snapshot + compacting log.
        let _fence =
            persist::acquire_fence_exclusive(&persist.dir).map_err(stage_err("fence_acquire"))?;
        // While we hold the fence exclusively, readers are excluded; let the disk engine
        // remove obsolete segment dirs without re-probing the lock we already hold.
        // Declared after `_fence`, so the flag clears before the fence is released.
        let _fence_held = self
            .disk
            .as_ref()
            .map(|d| d.engine.mark_fence_exclusive_held());
        persist::sync_file_durable(&persist.log)
            .map_err(persist::io_err_from_os)
            .map_err(stage_err("wal_sync"))?;
        self.ensure_facts_rows();

        let mut cold_names = Vec::new();
        let mut defer_cleanup_disk = false;
        let allow_cold_spill = persist.cold && persist.encryption.is_none();
        if !allow_cold_spill {
            let disk_names: Vec<String> = self
                .disk
                .as_ref()
                .map(|d| d.tables.keys().cloned().collect())
                .unwrap_or_default();
            for name in disk_names {
                self.try_promote_disk_col(&name)
                    .map_err(stage_err("promote_disk"))?;
            }
            self.disk = None;
            self.cold_fts_disk.clear();
            self.overlay_savepoint_fts = None;
            self.overlay_savepoint_edges = None;
            if is_disk_dir(&persist.dir) {
                defer_cleanup_disk = true;
            }
        } else {
            (|| -> Result<(), Error> {
                // Preserve already-unmodified (or overlay-dirty) disk-backed tables without re-materializing them!
                let untouched_disk: FxHashSet<String> = self
                    .disk
                    .as_ref()
                    .map(|d| {
                        d.tables
                            .iter()
                            .filter(|(_, lazy)| lazy.row_count >= COLD_MIN_ROWS)
                            .map(|(k, _)| k.clone())
                            .collect()
                    })
                    .unwrap_or_default();

                // Promote any tiny (< COLD_MIN_ROWS) disk-backed table back into inline snapshot.
                let tiny_disk: Vec<String> = self
                    .disk
                    .as_ref()
                    .map(|d| {
                        d.tables
                            .iter()
                            .filter(|(_, lazy)| lazy.row_count < COLD_MIN_ROWS)
                            .map(|(k, _)| k.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                for name in &tiny_disk {
                    self.try_promote_disk_col(name)?;
                }

                // Drain any cold overlay mutations (new/updated memtable rows + tombstones) before releasing `ro`.
                let (mut dirty_mem_rows, dirty_tombstones) = if let Some(d) = self.disk.as_mut()
                    && d.engine.has_dirty_overlay()
                {
                    let (mr, ts) = d.engine_mut().drain_dirty_overlays();
                    (mr, Some(ts))
                } else {
                    (BTreeMap::new(), None)
                };
                for name in &tiny_disk {
                    dirty_mem_rows.remove(name);
                }

                // Preserve any registered table schemas & segments in `self.disk`'s manifest
                // (e.g. from WAL `Pack::RegisterSegment` replay) across `self.disk = None`.
                let preserved_disk_tables = self
                    .disk
                    .as_ref()
                    .map(|d| d.engine.registered_table_snapshots(&untouched_disk))
                    .unwrap_or_default();

                // Close read-only mmap handles before opening DiskEngine writer to rewrite segments.
                self.disk = None;
                self.cold_fts_disk.retain(|k, _| untouched_disk.contains(k));
                self.overlay_savepoint_fts = None;
                self.overlay_savepoint_edges = None;

                for (name, rows) in &self.collections {
                    if untouched_disk.contains(name) || rows.len() >= COLD_MIN_ROWS {
                        cold_names.push(name.clone());
                    }
                }

                if cold_names.is_empty() {
                    if is_disk_dir(&persist.dir) {
                        defer_cleanup_disk = true;
                    }
                } else {
                    let mut eng = DiskEngine::open(&persist.dir, false)?;
                    // `_fence` (exclusive) is held for the whole checkpoint, so this fresh
                    // writer may drop obsolete segment dirs without re-probing the lock.
                    let _eng_fence_held = eng.mark_fence_exclusive_held();
                    eng.manifest.embed_id = self.embed_id.clone();

                    for (tname, schema, segs) in preserved_disk_tables {
                        if untouched_disk.contains(&tname) {
                            for meta in segs {
                                let _ =
                                    eng.attach_registered_segment(&tname, schema.clone(), meta)?;
                            }
                        }
                    }

                    // Cluster keys already in the manifest must survive a table being dropped
                    // and spilled again below; keys declared this session win. An empty string
                    // records an explicit "no key".
                    for (t, schema) in &eng.manifest.tables {
                        if let Some(k) = &schema.cluster_by {
                            self.disk_cluster_keys
                                .entry(t.clone())
                                .or_insert_with(|| k.clone());
                        }
                    }
                    let cluster_keys = self.disk_cluster_keys.clone();
                    let apply_cluster_keys = |eng: &mut DiskEngine| {
                        for (t, key) in &cluster_keys {
                            if let Some(schema) = eng.manifest.tables.get_mut(t) {
                                schema.cluster_by = (!key.is_empty()
                                    && schema.columns.iter().any(|c| &c.name == key))
                                .then(|| key.clone());
                            }
                        }
                    };
                    apply_cluster_keys(&mut eng);

                    // Drop any stale table from DiskEngine that is no longer cold or was promoted & modified in RAM.
                    let existing_tables: Vec<String> =
                        eng.manifest.tables.keys().cloned().collect();
                    for t in existing_tables {
                        if !untouched_disk.contains(&t) {
                            eng.drop_table(&t)?;
                        }
                    }

                    // Flush incremental cold overlay mutations (delta segments + tombstones) for untouched disk tables.
                    if let Some(ts) = dirty_tombstones {
                        let filtered_rows: BTreeMap<String, _> = dirty_mem_rows
                            .into_iter()
                            .filter(|(k, _)| untouched_disk.contains(k))
                            .collect();
                        eng.merge_overlay_and_flush(filtered_rows, &ts)?;
                    }

                    // Spill newly hot/modified large collections into columnar mmap segments.
                    for name in &cold_names {
                        if untouched_disk.contains(name) {
                            continue;
                        }
                        let Some(rows) = self.collections.get(name) else {
                            continue;
                        };
                        if rows.is_empty() {
                            continue;
                        }
                        let mut schema = infer_schema_from_rows(name, rows);
                        if name == "docs" && !schema.indexed_fields.iter().any(|f| f == "uri") {
                            schema.indexed_fields.push("uri".to_string());
                        }
                        if name == "orders" && !schema.indexed_fields.iter().any(|f| f == "user_id")
                        {
                            schema.indexed_fields.push("user_id".to_string());
                        }
                        for idx_snap in self.extra_indexes.values() {
                            if idx_snap.collection == *name {
                                for f in &idx_snap.fields {
                                    if f != "id" && !schema.indexed_fields.contains(f) {
                                        schema.indexed_fields.push(f.clone());
                                    }
                                }
                            }
                        }
                        let cluster_key = cluster_keys
                            .get(name)
                            .filter(|k| {
                                !k.is_empty() && schema.columns.iter().any(|c| &c.name == *k)
                            })
                            .cloned();
                        schema.cluster_by = cluster_key.clone();
                        eng.manifest.tables.insert(name.clone(), schema);
                        match cluster_key {
                            // Spill a clustered collection in key order (the in-memory copy
                            // keeps its own order).
                            Some(key) => {
                                // Sort positions, then copy one segment's worth of rows
                                // at a time instead of cloning the whole collection.
                                let order = crate::disk::cluster_key_order(rows, &key);
                                let mut chunk: Vec<crate::Row> = Vec::new();
                                for positions in order.chunks(65_536) {
                                    chunk.clear();
                                    chunk.extend(
                                        positions.iter().map(|&i| rows[i as usize].clone()),
                                    );
                                    eng.write_bulk_segment(name, &chunk)?;
                                }
                            }
                            None => {
                                for chunk in rows.chunks(65_536) {
                                    eng.write_bulk_segment(name, chunk)?;
                                }
                            }
                        }
                    }
                    apply_cluster_keys(&mut eng);

                    // Requested compactions: reclaim dead rows and merge segments; a clustered
                    // table comes out globally ordered by its key.
                    for t in std::mem::take(&mut self.disk_compact_requests) {
                        let key = eng
                            .manifest
                            .tables
                            .get(&t)
                            .and_then(|s| s.cluster_by.clone());
                        if eng.manifest.tables.contains_key(&t) {
                            match key {
                                Some(key) => eng.compact_table_clustered(&t, &key)?,
                                None => eng.compact_table(&t, true)?,
                            };
                        }
                    }

                    eng.manifest.generation = self.r#gen;
                    eng.save_tombstones_and_manifest()?;
                    persist::sync_dir_checked(&persist.dir.join(SEGMENTS_DIR))?;
                    drop(eng);

                    // Re-attach read-only mmap view for any previously untouched disk tables!
                    if !untouched_disk.is_empty() {
                        let ro = DiskEngine::open_read_only(&persist.dir)?;
                        let mut tables = BTreeMap::new();
                        for name in &untouched_disk {
                            let nrows = ro.count_table(name);
                            self.col_counts.insert(name.clone(), nrows);
                            tables.insert(
                                name.clone(),
                                DiskColLazy {
                                    row_count: nrows,
                                    materialized: OnceLock::new(),
                                },
                            );
                        }
                        let dirty_fts = std::mem::take(&mut self.dirty_fts_disk);
                        for (name, fields) in dirty_fts {
                            if !untouched_disk.contains(&name) {
                                continue;
                            }
                            let mut proj: Vec<&str> = Vec::with_capacity(fields.len() + 1);
                            proj.push("id");
                            for f in &fields {
                                if f != "id" {
                                    proj.push(f.as_str());
                                }
                            }
                            let mut rows = Vec::new();
                            ro.scan_projected(&name, Some(&proj), |row| {
                                rows.push(row.clone());
                                Ok(true)
                            })?;
                            let idx = crate::fts::FtsIndex::build(&rows, &fields);
                            let nrows = ro.count_table(&name) as u64;
                            self.cold_fts_disk.insert(
                                name,
                                crate::store::ColdFtsDisk {
                                    dir: persist.dir.clone(),
                                    generation: self.r#gen,
                                    expected_rows: nrows,
                                    fields,
                                    index: OnceLock::from(Arc::new(idx)),
                                },
                            );
                        }
                        self.disk = Some(StoreDiskTier {
                            engine: Arc::new(ro),
                            tables,
                            native_disk: false,
                            writer_lock: None,
                read_error: OnceLock::new(),
                        });
                    }
                }
                Ok(())
            })()
            .map_err(stage_err("cold_spill"))?;
        }

        // Write FTS files after all promoted/dirty tables have rebuilt indexes and accurate counts.
        // Skip plaintext `fts/*.bin` acceleration files when at-rest encryption is active so zero
        // plaintext tokens ever touch disk.
        if persist.encryption.is_none() {
            self.write_fts_files(&persist.dir)
                .map_err(stage_err("fts_write"))?;
        } else {
            let _ = std::fs::remove_dir_all(persist.dir.join(crate::fts::FTS_DIR));
        }

        // Materialize complete edge slice across hot + cold_graph so the `LIN\x04` snapshot is
        // always 100% self-contained, and persist `cold/graph.seg` whenever `cold_graph` is active
        // (unless at-rest encryption is enabled, which keeps all graph state inside `0x05 LENC`).
        let all_edges = self.all_edges_cow();
        let cold_graph_path = persist.dir.join("cold").join("graph.seg");
        if persist.encryption.is_none()
            && (self.cold_graph.is_some() || (persist.cold && !all_edges.is_empty()))
        {
            if all_edges.is_empty() {
                let _ = std::fs::remove_file(&cold_graph_path);
            } else {
                std::fs::create_dir_all(persist.dir.join("cold"))
                    .map_err(persist::io_err)
                    .map_err(stage_err("cold_spill"))?;
                let csr = self.csr_graph();
                super::DiskGraphSegment::write_from_csr(&cold_graph_path, &csr)
                    .map_err(stage_err("cold_spill"))?;
            }
        } else if cold_graph_path.exists() {
            let _ = std::fs::remove_file(&cold_graph_path);
        }

        let head = Head {
            r#gen: self.r#gen,
            catalog_hash: persist.catalog_hash.clone(),
            embed_id: self.embed_id.clone(),
        };
        let snap_path = persist::snapshot_path(&persist.dir);
        if cold_names.is_empty() {
            let snap_ref = SnapshotRef {
                r#gen: self.r#gen,
                embed_id: &self.embed_id,
                next_id: self.next_id,
                catalog_hash: &persist.catalog_hash,
                log_offset: 0,
                collections: &self.collections,
                edges: all_edges.as_ref(),
                extra_collections: &self.extra_collections,
                extra_rels: &self.extra_rels,
                extra_indexes: &self.extra_indexes,
                extra_filters: &self.extra_filters,
                extra_owned: &self.extra_owned,
                cold_collections: &cold_names,
                extra_constraints: &self.extra_constraints,
            };
            persist::with_wal_encryption_scope(persist.encryption.as_ref(), || {
                persist::write_snapshot_ref_to_file_ext(&snap_path, &snap_ref, false)
            })
            .map_err(stage_err("snapshot_write"))?;
        } else {
            write_snapshot_stubbing_cold(
                &snap_path,
                self,
                all_edges.as_ref(),
                &persist.catalog_hash,
                &cold_names,
                persist.encryption.as_ref(),
            )
            .map_err(stage_err("snapshot_write"))?;
        }
        persist::write_head_no_dir_sync(&persist.dir, &head).map_err(stage_err("head_write"))?;
        persist::sync_dir_checked(&persist.dir).map_err(stage_err("dir_sync"))?;
        if defer_cleanup_disk && is_disk_dir(&persist.dir) {
            cleanup_disk_files(&persist.dir);
        }
        // Seal active WAL frames into `wal_archive/seg-NNNNNN.wal` + `seg.idx` before truncating `log`:
        if let Some(ref archive_cfg) = persist.wal_archive {
            persist::with_wal_encryption_scope(persist.encryption.as_ref(), || {
                persist::archive_active_log_before_compact(&persist.dir, archive_cfg, persist.sync)
            })
            .map_err(stage_err("wal_archive"))?;
        }
        persist::compact_log(&mut persist.log).map_err(stage_err("log_compact"))?;
        persist.writes_since_snapshot = 0;
        persist.log_bytes = 0;
        persist.wal_index.clear();
        persist.has_segment_packs = false;
        persist
            .note_checkpoint_compacted(&head)
            .map_err(stage_err("redundant_wal_sync"))?;

        let cold_set: FxHashSet<&str> = cold_names.iter().map(String::as_str).collect();
        let in_memory_rows: usize = self
            .collections
            .iter()
            .filter(|(name, _)| !cold_set.contains(name.as_str()))
            .map(|(_, rows)| rows.len())
            .sum();
        Ok((cold_names.len(), in_memory_rows))
    }

    pub(crate) fn apply_pack_mem_and_advance(&mut self, rec: &LogRecord) -> Result<(), Error> {
        self.try_apply_record(rec)
    }

    pub(super) fn try_apply_record(&mut self, rec: &LogRecord) -> Result<(), Error> {
        self.try_apply_pack_mem_only(&rec.pack)?;
        self.next_id = rec.next_id;
        self.r#gen = rec.r#gen;
        Ok(())
    }

    pub(crate) fn commit_pack_to_native_disk(&mut self, pack: &Pack) -> Result<(), Error> {
        let mut ops = Vec::new();
        pack_to_disk_wal_ops(pack, &mut ops);
        let touches_edges = pack_mutates_edges(pack);
        let touches_schema = pack_changes_schema(pack);
        if ops.is_empty() && !touches_edges && !touches_schema {
            return Ok(());
        }
        let is_valid_native = self
            .disk
            .as_ref()
            .is_some_and(|d| d.native_disk && d.writer_lock.is_some());
        if !is_valid_native {
            return Ok(());
        }
        if !ops.is_empty()
            && let Some(d) = self.disk.as_mut()
        {
            // Invalidate any stale OnceLock materializations on still-lazy tables.
            for op in &ops {
                let tbl = match op {
                    crate::disk::DiskWalOp::EnsureTable { schema } => &schema.name,
                    crate::disk::DiskWalOp::UpsertBatch { table, .. }
                    | crate::disk::DiskWalOp::DeleteIds { table, .. }
                    | crate::disk::DiskWalOp::EnsureIndex { table, .. } => table,
                };
                if let Some(lazy) = d.tables.get_mut(tbl) {
                    lazy.materialized = OnceLock::new();
                }
                if let Some(cold) = self.cold_fts_disk.remove(tbl) {
                    self.dirty_fts_disk
                        .entry(tbl.clone())
                        .or_insert(cold.fields);
                }
                if let Some(fts_idx) = self.fts.remove(tbl) {
                    self.dirty_fts_disk
                        .insert(tbl.clone(), fts_idx.fields.clone());
                }
            }
            d.engine_mut().commit_ops(ops)?;
            let table_names: Vec<String> = d.tables.keys().cloned().collect();
            let eng_ref = &*d.engine;
            for tname in table_names {
                let nrows = eng_ref.count_table(&tname);
                if let Some(lazy) = d.tables.get_mut(&tname) {
                    lazy.row_count = nrows;
                }
                self.col_counts.insert(tname, nrows);
            }
        }
        if touches_schema && let Some(d) = self.disk.as_mut() {
            let eng = d.engine_mut();
            eng.manifest.catalog_collections = self.extra_collections.clone();
            eng.manifest.catalog_rels = self.extra_rels.clone();
            eng.manifest.constraints = self.extra_constraints.clone();
            eng.manifest.generation = self.r#gen.saturating_add(1);
            eng.save_tombstones_and_manifest()?;
        }
        if touches_edges && let Some(ref dir) = self.data_dir {
            let edges_path = dir.join("edges.seg");
            if !self.has_any_edges() {
                let _ = std::fs::remove_file(&edges_path);
            } else {
                let csr = self.csr_graph();
                super::DiskGraphSegment::write_from_csr(&edges_path, &csr)?;
            }
        }
        Ok(())
    }

    pub(crate) fn bulk_load_native_disk_batch(
        &mut self,
        table: &str,
        batch: &crate::batch::RecordBatch,
    ) -> Result<(), Error> {
        let Some(d) = self.disk.as_mut() else {
            return Err(Error::runtime("database has no native DiskEngine"));
        };
        if !d.native_disk || d.writer_lock.is_none() {
            return Err(Error::runtime("database is not writable native disk"));
        }
        if let Some(lazy) = d.tables.get_mut(table) {
            lazy.materialized = OnceLock::new();
        }
        let nrows = {
            let eng = d.engine_mut();
            if eng.wal_bytes > 0 {
                eng.checkpoint()?;
            }
            eng.write_bulk_segment_batch(table, batch).map_err(|e| {
                let msg = e.to_string();
                if let Some(rest) = msg.strip_prefix("bulk batch: ") {
                    Error::runtime(rest.to_string())
                } else {
                    e
                }
            })?;
            eng.save_tombstones_and_manifest()?;
            eng.count_table(table)
        };
        d.tables
            .entry(table.to_string())
            .and_modify(|lazy| {
                lazy.row_count = nrows;
                lazy.materialized = OnceLock::new();
            })
            .or_insert_with(|| DiskColLazy {
                row_count: nrows,
                materialized: OnceLock::new(),
            });
        self.col_counts.insert(table.to_string(), nrows);
        Ok(())
    }

    /// Replays a `Pack::RegisterSegment` record by attaching its immutable segment directly
    /// into `self.disk` (lazily opening a read-only `DiskEngine` on `self.data_dir` if the
    /// snapshot did not yet list any cold collections).
    pub(crate) fn apply_register_segment_pack(
        &mut self,
        table: &str,
        schema: DiskTableSchema,
        meta: crate::disk::SegmentMeta,
    ) -> Result<(), Error> {
        if self.disk.is_none() {
            let Some(ref dir) = self.data_dir else {
                return Err(Error::runtime(
                    "RegisterSegment cannot replay without a data directory",
                ));
            };
            let eng = if is_disk_dir(dir) {
                DiskEngine::open_read_only(dir)?
            } else {
                DiskEngine::open(dir, false)?
            };
            self.disk = Some(StoreDiskTier {
                engine: Arc::new(eng),
                tables: BTreeMap::new(),
                native_disk: false,
                writer_lock: None,
                read_error: OnceLock::new(),
            });
        }
        let d = self.disk.as_mut().expect("disk tier initialized");
        let nrows = {
            let eng = d.engine_mut();
            eng.attach_registered_segment(table, schema, meta)?;
            eng.count_table(table)
        };
        self.collections.insert(table.to_string(), Vec::new());
        d.tables
            .entry(table.to_string())
            .and_modify(|lazy| {
                lazy.row_count = nrows;
                lazy.materialized = OnceLock::new();
            })
            .or_insert_with(|| DiskColLazy {
                row_count: nrows,
                materialized: OnceLock::new(),
            });
        self.col_counts.insert(table.to_string(), nrows);
        Ok(())
    }

    /// Writes `batch` directly into an immutable `DiskSegment` under an active `Persist` WAL
    /// and logs `Pack::RegisterSegment`, completely bypassing the memtable overlay.
    pub(crate) fn bulk_load_persisted_disk_batch(
        &mut self,
        persist: &mut Persist,
        table: &str,
        batch: &crate::batch::RecordBatch,
    ) -> Result<(), Error> {
        if self.disk.is_none() {
            let eng = if is_disk_dir(&persist.dir) {
                DiskEngine::open_read_only(&persist.dir)?
            } else {
                let mut e =
                    DiskEngine::open(&persist.dir, persist.sync == persist::SyncMode::Full)?;
                e.manifest.embed_id = self.embed_id.clone();
                e.save_tombstones_and_manifest()?;
                e
            };
            self.disk = Some(StoreDiskTier {
                engine: Arc::new(eng),
                tables: BTreeMap::new(),
                native_disk: false,
                writer_lock: None,
                read_error: OnceLock::new(),
            });
        }
        let (schema, meta) = {
            let d = self.disk.as_ref().expect("disk tier initialized");
            // `prepare_bulk_segment_batch` fsyncs the segment files and directories
            // before returning, so this `RegisterSegment` WAL commit can never become
            // durable ahead of the segment it points at (any `SyncMode`).
            d.engine.prepare_bulk_segment_batch(table, batch)?
        };
        let pack = Pack::RegisterSegment {
            collection: table.to_string(),
            schema: schema.clone(),
            meta: meta.clone(),
        };
        self.durable_commit_ref(persist, &pack)?;
        persist.has_segment_packs = true;
        let nrows = {
            let d = self.disk.as_mut().expect("disk tier initialized");
            let eng = d.engine_mut();
            eng.attach_registered_segment(table, schema, meta)?;
            // Persist `manifest.json` soft-atomically so readers see the new segment without a
            // second barrier fsync (the segment + `persist.log` are already crash-durable).
            let _ = eng.save_tombstones_and_manifest_soft();
            eng.count_table(table)
        };
        self.collections.insert(table.to_string(), Vec::new());
        if let Some(d) = self.disk.as_mut() {
            d.tables
                .entry(table.to_string())
                .and_modify(|lazy| {
                    lazy.row_count = nrows;
                    lazy.materialized = OnceLock::new();
                })
                .or_insert_with(|| DiskColLazy {
                    row_count: nrows,
                    materialized: OnceLock::new(),
                });
        }
        self.col_counts.insert(table.to_string(), nrows);
        self.r#gen = self.r#gen.saturating_add(1);
        self.maybe_checkpoint(persist)?;
        Ok(())
    }

    pub(crate) fn rewrite_native_disk_after_migration(
        &mut self,
        cat: &Catalog,
    ) -> Result<(), Error> {
        let existing_tables: Vec<String> = match self.disk {
            Some(ref d) if d.native_disk && d.writer_lock.is_some() => {
                d.engine.manifest.tables.keys().cloned().collect()
            }
            _ => return Ok(()),
        };
        // Promote any untouched disk-backed tables into `self.collections` BEFORE dropping
        // tables in `DiskEngine` so unmigrated tables (and `AddFieldWithDefault(Null)`)
        // never lose their rows (`G-01` / `A-06`).
        for t in &existing_tables {
            if self.is_disk_backed(t) {
                self.try_promote_disk_col(t)?;
            }
        }
        let Some(ref mut d) = self.disk else {
            return Ok(());
        };
        let eng = d.engine_mut();
        for t in existing_tables {
            eng.drop_table(&t)?;
        }
        let col_names: Vec<String> = self.collections.keys().cloned().collect();
        let mut updated_counts: Vec<(String, usize)> = Vec::new();
        for cname in col_names {
            let rows = self.collections.get(&cname).cloned().unwrap_or_default();
            if rows.is_empty() && !cat.collections.contains_key(&cname) {
                continue;
            }
            let mut schema = infer_schema_from_rows(&cname, &rows);
            if let Some(cdef) = cat.collections.get(&cname) {
                for (fname, finfo) in &cdef.fields {
                    if !schema.columns.iter().any(|c| &c.name == fname) {
                        let kind = match finfo.ty {
                            crate::catalog::Type::I64 | crate::catalog::Type::Dur => {
                                DiskColKind::Int64
                            }
                            crate::catalog::Type::F64 => DiskColKind::Float64,
                            crate::catalog::Type::Bool => DiskColKind::Bool,
                            crate::catalog::Type::Time => DiskColKind::Time64,
                            crate::catalog::Type::Vec => DiskColKind::VecF32Sq8 { dim: 0 },
                            _ => DiskColKind::TextZstd,
                        };
                        schema.columns.push(DiskColSchema {
                            name: fname.clone(),
                            kind,
                        });
                    }
                }
            }
            for ix in cat.indexes_on(&cname) {
                for f in &ix.fields {
                    if f != "id" && !schema.indexed_fields.contains(f) {
                        schema.indexed_fields.push(f.clone());
                    }
                }
            }
            eng.manifest.tables.insert(cname.clone(), schema);
            for chunk in rows.chunks(65_536) {
                if !chunk.is_empty() {
                    eng.write_bulk_segment(&cname, chunk)?;
                }
            }
            let nrows = eng.count_table(&cname);
            updated_counts.push((cname, nrows));
        }
        eng.manifest.catalog_collections = self.extra_collections.clone();
        eng.manifest.catalog_rels = self.extra_rels.clone();
        eng.manifest.constraints = cat.constraints.clone();
        eng.manifest.generation = self.r#gen;
        eng.save_tombstones_and_manifest()?;
        for (cname, nrows) in updated_counts {
            d.tables.insert(
                cname,
                DiskColLazy {
                    row_count: nrows,
                    materialized: OnceLock::new(),
                },
            );
        }
        // Clear promoted RAM copies so subsequent queries scan migrated disk segments.
        for tname in d.tables.keys() {
            if let Some(v) = self.collections.get_mut(tname) {
                v.clear();
            }
        }
        self.rebuild_indexes();
        self.rebuild_row_maps();
        Ok(())
    }
}

/// Write a `0x03` chunked snapshot stubbing out `cold_names` to empty row slices without
/// cloning non-cold `Vec<Row>` collections.
fn write_snapshot_stubbing_cold(
    path: &Path,
    store: &Store,
    all_edges: &[super::Edge],
    catalog_hash: &str,
    cold_names: &[String],
    encryption: Option<&persist::WalEncryptionConfig>,
) -> Result<(), Error> {
    use std::io::Write as _;

    #[derive(serde::Serialize)]
    struct SnapshotHeaderOut<'a> {
        r#gen: u64,
        embed_id: &'a str,
        next_id: u64,
        catalog_hash: &'a str,
        log_offset: u64,
        edges: &'a [super::Edge],
        extra_collections: &'a BTreeMap<String, ColSnap>,
        extra_rels: &'a BTreeMap<String, persist::RelSnap>,
        extra_indexes: &'a BTreeMap<String, IndexSnap>,
        extra_filters: &'a BTreeMap<String, String>,
        extra_owned: &'a BTreeMap<String, Vec<(String, String)>>,
        cold_collections: &'a [String],
        #[serde(skip_serializing_if = "is_empty_constraints_ref")]
        extra_constraints: &'a BTreeMap<String, crate::constraints::NamedConstraint>,
    }
    fn is_empty_constraints_ref(
        m: &&BTreeMap<String, crate::constraints::NamedConstraint>,
    ) -> bool {
        m.is_empty()
    }

    struct CrcWriter<'a, W: std::io::Write + ?Sized> {
        inner: &'a mut W,
        crc: crate::crc::Hasher,
    }
    impl<W: std::io::Write + ?Sized> std::io::Write for CrcWriter<'_, W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.crc.update(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    let cold_set: FxHashSet<&str> = cold_names.iter().map(String::as_str).collect();
    let tmp = path.with_extension("bin.tmp");
    let result = (|| -> Result<(), Error> {
        let _lease = persist::fault_fs::check_open_path(persist::FaultOp::Open, &tmp, None)
            .map_err(persist::io_err_from_os)?;
        persist::fault_fs::check_path_op(persist::FaultOp::Write, &tmp, 64)
            .map_err(persist::io_err_from_os)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(persist::io_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        let mut plain_buf: Option<Vec<u8>> = encryption.map(|_| Vec::with_capacity(128 * 1024));
        let mut buf_writer: Option<std::io::BufWriter<std::fs::File>> = if encryption.is_none() {
            Some(std::io::BufWriter::with_capacity(128 * 1024, file.try_clone().map_err(persist::io_err)?))
        } else {
            None
        };
        {
            let sink: &mut dyn std::io::Write = match (&mut plain_buf, &mut buf_writer) {
                (Some(v), _) => v,
                (_, Some(w)) => w,
                _ => unreachable!(),
            };
            let mut hashing = CrcWriter {
                inner: sink,
                crc: crate::crc::Hasher::new(),
            };
            hashing.write_all(&[0x03]).map_err(persist::io_err)?;
            hashing
                .write_all(&persist::SNAPSHOT_MAGIC)
                .map_err(persist::io_err)?;

            let header = SnapshotHeaderOut {
                r#gen: store.r#gen,
                embed_id: &store.embed_id,
                next_id: store.next_id,
                catalog_hash,
                log_offset: 0,
                edges: all_edges,
                extra_collections: &store.extra_collections,
                extra_rels: &store.extra_rels,
                extra_indexes: &store.extra_indexes,
                extra_filters: &store.extra_filters,
                extra_owned: &store.extra_owned,
                cold_collections: cold_names,
                extra_constraints: &store.extra_constraints,
            };
            let header_bytes = rmp_serde::encode::to_vec_named(&header).map_err(persist::io_err)?;
            hashing
                .write_all(&(header_bytes.len() as u32).to_le_bytes())
                .map_err(persist::io_err)?;
            hashing.write_all(&header_bytes).map_err(persist::io_err)?;

            const CHUNK_ROWS: usize = 512;
            struct ChunkDef<'a> {
                name: &'a str,
                rows: &'a [super::Row],
            }
            let mut chunk_defs = Vec::new();
            for (name, rows) in &store.collections {
                if cold_set.contains(name.as_str()) || rows.is_empty() {
                    chunk_defs.push(ChunkDef {
                        name: name.as_str(),
                        rows: &[],
                    });
                } else {
                    for chunk in rows.chunks(CHUNK_ROWS) {
                        chunk_defs.push(ChunkDef {
                            name: name.as_str(),
                            rows: chunk,
                        });
                    }
                }
            }

            let encode_chunk = |rows: &[super::Row]| -> Result<Vec<u8>, Error> {
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                let mut col_buf = Vec::new();
                let raw = if persist::encode_insert_rows_lcol(rows, &mut col_buf) {
                    col_buf
                } else {
                    rmp_serde::encode::to_vec_named(rows).map_err(persist::io_err)?
                };
                #[cfg(feature = "compress-zstd")]
                {
                    zstd::encode_all(&raw[..], 1).map_err(persist::io_err)
                }
                #[cfg(not(feature = "compress-zstd"))]
                {
                    Ok(raw)
                }
            };

            let encoded_chunks: Vec<Result<Vec<u8>, Error>> = if chunk_defs.len() > 1 {
                #[cfg(feature = "parallel")]
                {
                    use rayon::prelude::*;
                    chunk_defs
                        .par_iter()
                        .map(|c| encode_chunk(c.rows))
                        .collect()
                }
                #[cfg(not(feature = "parallel"))]
                {
                    std::thread::scope(|s| {
                        let mut handles = Vec::with_capacity(chunk_defs.len());
                        for c in &chunk_defs {
                            handles.push(s.spawn(move || encode_chunk(c.rows)));
                        }
                        handles.into_iter().map(|h| h.join().unwrap()).collect()
                    })
                }
            } else {
                chunk_defs.iter().map(|c| encode_chunk(c.rows)).collect()
            };

            hashing
                .write_all(&(chunk_defs.len() as u32).to_le_bytes())
                .map_err(persist::io_err)?;
            for (c, encoded) in chunk_defs.iter().zip(encoded_chunks) {
                let data = encoded?;
                let name_bytes = c.name.as_bytes();
                hashing
                    .write_all(&(name_bytes.len() as u16).to_le_bytes())
                    .map_err(persist::io_err)?;
                hashing.write_all(name_bytes).map_err(persist::io_err)?;
                hashing
                    .write_all(&(data.len() as u32).to_le_bytes())
                    .map_err(persist::io_err)?;
                if !data.is_empty() {
                    hashing.write_all(&data).map_err(persist::io_err)?;
                }
            }
            hashing.write_all(b"LCRC").map_err(persist::io_err)?;
            let crc = hashing.crc.finalize();
            hashing
                .inner
                .write_all(&crc.to_le_bytes())
                .map_err(persist::io_err)?;
        }
        if let (Some(cfg), Some(plain)) = (encryption, plain_buf) {
            let sealed = persist::seal_snapshot_bytes(cfg, plain)?;
            file.write_all(&sealed).map_err(persist::io_err)?;
            persist::sync_file_durable(&file).map_err(persist::io_err_from_os)?;
            drop(file);
        } else if let Some(mut writer) = buf_writer {
            writer.flush().map_err(persist::io_err)?;
            let inner = writer.into_inner().map_err(persist::io_err)?;
            persist::sync_file_durable(&inner).map_err(persist::io_err_from_os)?;
            drop(inner);
            drop(file);
        }
        persist::fault_fs::maybe_crash_point("pre_snapshot_rename");
        persist::fault_fs::check_path_op(persist::FaultOp::Rename, path, 0)
            .map_err(persist::io_err_from_os)?;
        std::fs::rename(&tmp, path).map_err(persist::io_err)?;
        persist::fault_fs::maybe_crash_point("post_snapshot_rename_pre_dir_sync");
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// A logged delete only has to identify its rows: replay finds them by `id` (or `uri`), and
/// facts by their `s` / `p` / `o` triple. Dropping every other field keeps the record small —
/// whole rows carry bodies and embeddings, and a few thousand documents overflow the WAL
/// record limit. Rows without any key field are logged unchanged.
fn slim_delete_rows(pack: &mut Pack) {
    static SHAPE_URI: std::sync::LazyLock<Arc<super::RowShape>> =
        std::sync::LazyLock::new(|| super::Row::shape_of(&["uri"]));
    static SHAPE_ID_URI: std::sync::LazyLock<Arc<super::RowShape>> =
        std::sync::LazyLock::new(|| super::Row::shape_of(&["id", "uri"]));

    match pack {
        Pack::Delete { collection, rows } => {
            if collection == "facts" {
                let ops_shape = super::edges::facts_ops_shape();
                for row in rows.iter_mut() {
                    if row.shape_arc().is_some_and(|s| Arc::ptr_eq(s, ops_shape)) {
                        continue;
                    }
                    let o = row.get_str("o").map(super::Cell::clone_for_borrow);
                    let p = row.get_str("p").map(super::Cell::clone_for_borrow);
                    let s = row.get_str("s").map(super::Cell::clone_for_borrow);
                    match (o, p, s) {
                        (Some(o), Some(p), Some(s)) => {
                            *row = super::Row::from_parts(Arc::clone(ops_shape), [o, p, s]);
                        }
                        (None, None, None) => {}
                        _ => {
                            row.retain(|k, _| matches!(k.as_str(), "s" | "p" | "o"));
                        }
                    }
                }
            } else {
                let id_shape = super::value::shape_id();
                for row in rows.iter_mut() {
                    let id = row.get_str("id");
                    let uri = row.get_str("uri");
                    match (id, uri) {
                        (Some(_), None) if row.len() == 1 => {}
                        (Some(c), None) => {
                            let c0 = c.clone_for_borrow();
                            *row = super::Row::from_single(Arc::clone(id_shape), c0);
                        }
                        (None, Some(_)) if row.len() == 1 => {}
                        (None, Some(c)) => {
                            let c0 = c.clone_for_borrow();
                            *row = super::Row::from_single(Arc::clone(&SHAPE_URI), c0);
                        }
                        (Some(_), Some(_)) if row.len() == 2 => {}
                        (Some(c0), Some(c1)) => {
                            let (c0, c1) = (c0.clone_for_borrow(), c1.clone_for_borrow());
                            *row = super::Row::from_pair(Arc::clone(&SHAPE_ID_URI), c0, c1);
                        }
                        (None, None) => {}
                    }
                }
            }
        }
        Pack::Batch { packs } => packs.iter_mut().for_each(slim_delete_rows),
        _ => {}
    }
}

pub(crate) fn pack_into_disk_wal_ops(pack: Pack, out: &mut Vec<crate::disk::DiskWalOp>) {
    use crate::disk::DiskWalOp;
    match pack {
        Pack::Update { collection, rows } => {
            if !rows.is_empty() {
                out.push(DiskWalOp::UpsertBatch {
                    table: collection,
                    rows,
                });
            }
        }
        Pack::Delete { collection, rows } => {
            let ids: Vec<String> = rows
                .iter()
                .filter_map(|r| r.get("id").and_then(|c| c.text()).map(str::to_string))
                .collect();
            if !ids.is_empty() {
                out.push(DiskWalOp::DeleteIds {
                    table: collection,
                    ids,
                });
            }
        }
        Pack::Batch { packs } => {
            for p in packs {
                pack_into_disk_wal_ops(p, out);
            }
        }
        other => pack_to_disk_wal_ops(&other, out),
    }
}

pub(crate) fn pack_to_disk_wal_ops(pack: &Pack, out: &mut Vec<crate::disk::DiskWalOp>) {
    use crate::disk::DiskWalOp;
    match pack {
        Pack::Insert {
            collection, row, ..
        } => {
            out.push(DiskWalOp::UpsertBatch {
                table: collection.clone(),
                rows: vec![row.clone()],
            });
        }
        Pack::InsertBulk {
            collection, rows, ..
        } => {
            if !rows.is_empty() {
                out.push(DiskWalOp::UpsertBatch {
                    table: collection.clone(),
                    rows: rows.clone(),
                });
            }
        }
        Pack::InsertCols {
            collection,
            fields,
            cols,
            n,
            ..
        } => {
            if *n > 0 {
                let rows = persist::cols_to_rows(fields, cols, *n as usize);
                out.push(DiskWalOp::UpsertBatch {
                    table: collection.clone(),
                    rows,
                });
            }
        }
        Pack::Update { collection, rows } => {
            if !rows.is_empty() {
                out.push(DiskWalOp::UpsertBatch {
                    table: collection.clone(),
                    rows: rows.clone(),
                });
            }
        }
        Pack::Delete { collection, rows } => {
            let ids: Vec<String> = rows
                .iter()
                .filter_map(|r| r.get("id").and_then(|c| c.text()).map(str::to_string))
                .collect();
            if !ids.is_empty() {
                out.push(DiskWalOp::DeleteIds {
                    table: collection.clone(),
                    ids,
                });
            }
        }
        Pack::SchemaCol { name, fields, .. } => {
            let mut columns = Vec::with_capacity(fields.len() + 1);
            if !fields.iter().any(|(n, _)| n == "id") {
                columns.push(DiskColSchema {
                    name: "id".to_string(),
                    kind: DiskColKind::TextZstd,
                });
            }
            for (fname, tname) in fields {
                let kind = match tname.as_str() {
                    "i64" | "dur" => DiskColKind::Int64,
                    "f64" => DiskColKind::Float64,
                    "bool" => DiskColKind::Bool,
                    "time" => DiskColKind::Time64,
                    t if t == "vec" || t.starts_with("vec@") => DiskColKind::VecF32Sq8 { dim: 0 },
                    _ => DiskColKind::TextZstd,
                };
                columns.push(DiskColSchema {
                    name: fname.clone(),
                    kind,
                });
            }
            out.push(DiskWalOp::EnsureTable {
                schema: DiskTableSchema {
                    name: name.clone(),
                    columns,
                    indexed_fields: Vec::new(),
                    cluster_by: None,
                },
            });
        }
        Pack::SchemaIndex {
            collection, fields, ..
        } => {
            if fields.len() == 1 && fields[0] != "id" {
                out.push(DiskWalOp::EnsureIndex {
                    table: collection.clone(),
                    field: fields[0].clone(),
                });
            }
        }
        Pack::Batch { packs } => {
            for p in packs {
                pack_to_disk_wal_ops(p, out);
            }
        }
        Pack::AppendFact { .. }
        | Pack::AppendFactsBulk { .. }
        | Pack::AppendEdge { .. }
        | Pack::AppendEdgesBulk { .. }
        | Pack::DeleteEdge { .. }
        | Pack::Reembed
        | Pack::RegisterSegment { .. }
        | Pack::SchemaRel { .. }
        | Pack::SchemaFilter { .. }
        | Pack::SchemaOwned { .. }
        | Pack::SchemaConstraint { .. }
        | Pack::DropConstraint { .. } => {}
    }
}

fn pack_mutates_edges(pack: &Pack) -> bool {
    match pack {
        Pack::Insert { edges, .. }
        | Pack::InsertBulk { edges, .. }
        | Pack::InsertCols { edges, .. } => !edges.is_empty(),
        Pack::AppendEdge { .. } | Pack::AppendEdgesBulk { .. } | Pack::DeleteEdge { .. } => true,
        Pack::Batch { packs } => packs.iter().any(pack_mutates_edges),
        _ => false,
    }
}

fn pack_has_segment(pack: &Pack) -> bool {
    match pack {
        Pack::RegisterSegment { .. } => true,
        Pack::Batch { packs } => packs.iter().any(pack_has_segment),
        _ => false,
    }
}

/// True when applying `pack` can change the catalog (collections, relations, indexes,
/// filters, ownership, constraints).
fn pack_changes_schema(pack: &Pack) -> bool {
    match pack {
        Pack::SchemaCol { .. }
        | Pack::SchemaRel { .. }
        | Pack::SchemaIndex { .. }
        | Pack::SchemaFilter { .. }
        | Pack::SchemaOwned { .. }
        | Pack::SchemaConstraint { .. }
        | Pack::DropConstraint { .. } => true,
        Pack::Batch { packs } => packs.iter().any(pack_changes_schema),
        _ => false,
    }
}

/// Generation order of log records during replay. Every committed write appends exactly
/// one record with the next generation, so a valid log continues the snapshot's
/// generation without holes. A record at or below the last applied generation is a
/// repeat of one already applied (a duplicated frame) and is skipped instead of being
/// applied twice; a hole means a committed record is missing, and opening stops before
/// anything is truncated, as a follower does on the same condition.
struct ReplayOrder {
    applied: u64,
}

impl ReplayOrder {
    fn new(min_gen: u64) -> Self {
        ReplayOrder { applied: min_gen }
    }

    /// `Ok(true)` to apply the record, `Ok(false)` to skip it.
    fn admit(&mut self, generation: u64) -> Result<bool, Error> {
        if generation <= self.applied {
            return Ok(false);
        }
        let expected = self.applied.saturating_add(1);
        if generation != expected {
            return Err(Error::runtime(format!(
                "corrupt log: generation gap, expected {expected} after {}, found {}",
                self.applied, generation
            )));
        }
        self.applied = generation;
        Ok(true)
    }
}
