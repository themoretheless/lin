//! Segmented WAL Archive (`wal_archive/seg-NNNNNN.wal`), `O(1)` Sparse Generation Index (`seg.idx`),
//! and Point-in-Time Recovery / Time-Travel (`Db::open_at_gen`, `Db::clone_at_gen`).
//!
//! Normally `checkpoint` truncates `<data>/log` to `0` once the new `snapshot` is durable.
//! When [`WalArchiveConfig`] (PITR mode) is enabled on [`super::OpenConfig`]:
//! 1. An initial baseline `wal_archive/base.snap` is captured once at attach time;
//! 2. Before `compact_log` truncates `<data>/log` on every checkpoint, all unarchived WAL frames
//!    are sealed into an immutable numbered segment `wal_archive/seg-000001.wal`, `seg-000002.wal`, …;
//! 3. `wal_archive/seg.idx` (`b"LIDX"`) maintains a sorted, CRC32C-protected `(gen, seg_id, offset, len)`
//!    index so [`export_archived_wal_since`] seeks directly in `O(log N)` without scanning old segments;
//! 4. [`recover_store_at_gen`] (exposed via `Db::open_at_gen` and `Db::clone_at_gen`) reconstructs
//!    the exact database state at **any** historical generation `0 <= target_gen <= current_gen`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;
use crate::error::Error;
use crate::store::Store;

use super::snapshot::{read_backup, write_backup};
use super::types::{
    LOG_MAGIC_CHAINED, LOG_MAGIC_CHECKSUM, LOG_MAGIC_ENCRYPTED, LOG_MAGIC_V1, LOG_MAGIC_V2,
    LogRecord, MAX_RECORD, Snapshot, SyncMode,
};
use super::wal::{
    atomic_write, decode_frame, ensure_dir, io_err, log_path, open_log_read, replay_log,
    sync_dir_checked, write_through_tmp,
};
use super::wal_redundant::{WAL_XXH_SEED, xxh32_avalanche};

pub const WAL_ARCHIVE_DIR: &str = "wal_archive";
pub const WAL_ARCHIVE_BASE_SNAP: &str = "base.snap";
pub const WAL_ARCHIVE_INDEX_NAME: &str = "seg.idx";

const SEG_IDX_MAGIC: [u8; 4] = *b"LIDX";
const SEG_IDX_VERSION: u8 = 1;

/// Configuration for Segmented WAL Archiving & Point-in-Time Recovery (`PITR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalArchiveConfig {
    /// Maximum number of sealed `seg-*.wal` files retained (`0` = unlimited full history for PITR).
    pub max_retained_segments: usize,
}

impl Default for WalArchiveConfig {
    fn default() -> Self {
        Self {
            max_retained_segments: 0,
        }
    }
}

impl WalArchiveConfig {
    pub const fn unlimited() -> Self {
        Self {
            max_retained_segments: 0,
        }
    }

    pub const fn with_max_segments(max_retained_segments: usize) -> Self {
        Self {
            max_retained_segments,
        }
    }
}

/// One indexed WAL frame entry inside `wal_archive/seg.idx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedFrameEntry {
    pub r#gen: u64,
    pub segment_id: u32,
    pub byte_offset: u64,
    pub byte_len: u32,
}

/// Persisted `seg.idx` metadata and sorted frame lookup table.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WalArchiveIndex {
    pub base_gen: u64,
    pub next_segment_id: u32,
    pub entries: Vec<ArchivedFrameEntry>,
}

pub fn archive_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(WAL_ARCHIVE_DIR)
}

pub fn base_snap_path(data_dir: &Path) -> PathBuf {
    archive_dir(data_dir).join(WAL_ARCHIVE_BASE_SNAP)
}

pub fn seg_index_path(data_dir: &Path) -> PathBuf {
    archive_dir(data_dir).join(WAL_ARCHIVE_INDEX_NAME)
}

pub fn segment_path(data_dir: &Path, segment_id: u32) -> PathBuf {
    archive_dir(data_dir).join(format!("seg-{segment_id:06}.wal"))
}

impl WalArchiveIndex {
    pub fn encode(&self) -> Vec<u8> {
        let cap = 4 + 1 + 8 + 4 + 4 + self.entries.len() * 24 + 8;
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&SEG_IDX_MAGIC);
        out.push(SEG_IDX_VERSION);
        out.extend_from_slice(&self.base_gen.to_le_bytes());
        out.extend_from_slice(&self.next_segment_id.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.r#gen.to_le_bytes());
            out.extend_from_slice(&e.segment_id.to_le_bytes());
            out.extend_from_slice(&e.byte_offset.to_le_bytes());
            out.extend_from_slice(&e.byte_len.to_le_bytes());
        }
        let xxh = xxh32_avalanche(WAL_XXH_SEED, &out);
        out.extend_from_slice(&xxh.to_le_bytes());
        let crc = crate::crc::hardware_crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < 29 || bytes[..4] != SEG_IDX_MAGIC || bytes[4] != SEG_IDX_VERSION {
            return Err(io_err("invalid wal_archive/seg.idx header"));
        }
        let crc_off = bytes.len() - 4;
        let xxh_off = bytes.len() - 8;
        let stored_crc = u32::from_le_bytes(bytes[crc_off..].try_into().unwrap());
        if crate::crc::hardware_crc32c(&bytes[..crc_off]) != stored_crc {
            return Err(io_err("corrupt wal_archive/seg.idx crc32c"));
        }
        let stored_xxh = u32::from_le_bytes(bytes[xxh_off..crc_off].try_into().unwrap());
        if xxh32_avalanche(WAL_XXH_SEED, &bytes[..xxh_off]) != stored_xxh {
            return Err(io_err("corrupt wal_archive/seg.idx xxh32"));
        }
        let base_gen = u64::from_le_bytes(bytes[5..13].try_into().unwrap());
        let next_segment_id = u32::from_le_bytes(bytes[13..17].try_into().unwrap());
        let count = u32::from_le_bytes(bytes[17..21].try_into().unwrap()) as usize;
        if 21 + count.saturating_mul(24) != xxh_off {
            return Err(io_err("corrupt wal_archive/seg.idx entry count"));
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = 21 + i * 24;
            entries.push(ArchivedFrameEntry {
                r#gen: u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()),
                segment_id: u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()),
                byte_offset: u64::from_le_bytes(bytes[off + 12..off + 20].try_into().unwrap()),
                byte_len: u32::from_le_bytes(bytes[off + 20..off + 24].try_into().unwrap()),
            });
        }
        Ok(Self {
            base_gen,
            next_segment_id,
            entries,
        })
    }
}

pub fn read_archive_index(data_dir: &Path) -> Result<Option<WalArchiveIndex>, Error> {
    let p = seg_index_path(data_dir);
    let bytes = match fs::read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(e)),
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    WalArchiveIndex::decode(&bytes).map(Some)
}

pub fn write_archive_index(data_dir: &Path, idx: &WalArchiveIndex) -> Result<(), Error> {
    ensure_dir(&archive_dir(data_dir))?;
    let bytes = idx.encode();
    atomic_write(&seg_index_path(data_dir), &bytes)
}

/// Ensure `wal_archive/base.snap` and `wal_archive/seg.idx` exist when PITR archiving is attached.
pub fn ensure_archive_initialized(
    data_dir: &Path,
    store: &mut Store,
    catalog_hash: &str,
) -> Result<WalArchiveIndex, Error> {
    ensure_dir(&archive_dir(data_dir))?;
    if let Some(existing) = read_archive_index(data_dir)?
        && base_snap_path(data_dir).exists()
    {
        return Ok(existing);
    }
    // Capture baseline snapshot before any future WAL compactions discard history!
    // Note: if `data_dir` already has uncheckpointed `log` frames on disk, `store` already
    // includes them ONLY if we snapshot `store` right now; if `data_dir/snapshot` exists on disk,
    // use that earlier `snapshot` as `base.snap` so even pre-open `log` frames remain time-travelable!
    let base_gen = if let Some(mut disk_snap) = super::snapshot::read_snapshot(data_dir)? {
        let g = disk_snap.r#gen;
        if !disk_snap.cold_collections.is_empty() {
            // Materialize cold disk collections into `base.snap` so PITR baseline is 100%
            // self-contained even after later checkpoints drop/rewrite `cold/segments/`!
            let eng = crate::disk::DiskEngine::open_read_only(data_dir)?;
            for cname in std::mem::take(&mut disk_snap.cold_collections) {
                let mut rows = Vec::new();
                eng.scan_projected(&cname, None, |r| {
                    rows.push(r.clone());
                    Ok(true)
                })?;
                disk_snap.collections.insert(cname, rows);
            }
        }
        write_backup(&base_snap_path(data_dir), &disk_snap)?;
        g
    } else if log_path(data_dir).exists()
        && fs::metadata(log_path(data_dir)).map_or(0, |m| m.len()) > 0
    {
        // DB had only `log` and no prior snapshot -> genesis baseline is empty store at gen 0!
        let empty_snap = Snapshot {
            r#gen: 0,
            embed_id: store.embed_id.clone(),
            next_id: 1,
            catalog_hash: catalog_hash.to_string(),
            log_offset: 0,
            collections: Default::default(),
            edges: Vec::new(),
            extra_collections: Default::default(),
            extra_rels: Default::default(),
            extra_indexes: Default::default(),
            extra_filters: Default::default(),
            extra_owned: Default::default(),
            cold_collections: Vec::new(),
            extra_constraints: Default::default(),
        };
        write_backup(&base_snap_path(data_dir), &empty_snap)?;
        0
    } else {
        let snap = store.try_capture_snapshot(catalog_hash)?;
        let g = snap.r#gen;
        write_backup(&base_snap_path(data_dir), &snap)?;
        g
    };

    let idx = WalArchiveIndex {
        base_gen,
        next_segment_id: 1,
        entries: Vec::new(),
    };
    write_archive_index(data_dir, &idx)?;
    Ok(idx)
}

/// Rotate the active `<data>/log` into a numbered `wal_archive/seg-NNNNNN.wal` segment
/// and index every frame in `wal_archive/seg.idx` **before** `compact_log` truncates `log`!
pub fn archive_active_log_before_compact(
    data_dir: &Path,
    cfg: &WalArchiveConfig,
    sync: SyncMode,
) -> Result<Option<u32>, Error> {
    let dir_enc = super::wal_crypto::lookup_dir_wal_encryption(data_dir);
    super::wal_crypto::with_wal_encryption_scope(dir_enc.as_ref(), || {
        archive_active_log_before_compact_inner(data_dir, cfg, sync, dir_enc.as_ref())
    })
}

fn archive_active_log_before_compact_inner(
    data_dir: &Path,
    cfg: &WalArchiveConfig,
    sync: SyncMode,
    dir_enc: Option<&super::wal_crypto::WalEncryptionConfig>,
) -> Result<Option<u32>, Error> {
    let lp = log_path(data_dir);
    let raw = match fs::read(&lp) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(e)),
    };
    if raw.is_empty() || raw.iter().all(|&b| b == 0) {
        return Ok(None);
    }

    let mut idx = match read_archive_index(data_dir)? {
        Some(i) => i,
        None => WalArchiveIndex {
            base_gen: 0,
            next_segment_id: 1,
            entries: Vec::new(),
        },
    };

    // Scan valid frames in `raw` and extract `(gen, offset, len)`:
    let mut seg_bytes = Vec::with_capacity(raw.len());
    let mut new_entries = Vec::new();
    let seg_id = idx.next_segment_id.max(1);
    let last_archived_gen = idx.entries.last().map_or(idx.base_gen, |e| e.r#gen);

    let mut pos = 0usize;
    while pos < raw.len() {
        if raw[pos..].iter().all(|&b| b == 0) || pos + 8 > raw.len() {
            break;
        }
        let head: [u8; 4] = raw[pos..pos + 4].try_into().unwrap();
        if head != LOG_MAGIC_CHAINED
            && head != LOG_MAGIC_CHECKSUM
            && head != LOG_MAGIC_ENCRYPTED
            && head != LOG_MAGIC_V1
            && head != LOG_MAGIC_V2
        {
            break;
        }
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_RECORD as usize || pos + 8 + len > raw.len() {
            break;
        }
        let frame = &raw[pos..pos + 8 + len];
        let Ok(rec) = decode_frame(&head, &frame[8..]) else {
            break;
        };
        if rec.r#gen > last_archived_gen {
            let seg_off = seg_bytes.len() as u64;
            if let Some(expanded_pack) =
                super::wal::expand_segment_pack_for_export(data_dir, &rec.pack)?
            {
                let expanded_rec = LogRecord {
                    r#gen: rec.r#gen,
                    next_id: rec.next_id,
                    pack: expanded_pack,
                };
                if let Some(enc) = dir_enc {
                    let mut inner = Vec::with_capacity(4096);
                    rmp_serde::encode::write_named(&mut inner, &expanded_rec).map_err(io_err)?;
                    let sealed = super::wal_crypto::encode_encrypted_wal_frame(
                        enc,
                        LOG_MAGIC_V1[3],
                        &inner,
                    )?;
                    super::wal_crypto::zeroize_bytes(&mut inner);
                    let total_frame_len = sealed.len() as u32;
                    seg_bytes.extend_from_slice(&sealed);
                    new_entries.push(ArchivedFrameEntry {
                        r#gen: rec.r#gen,
                        segment_id: seg_id,
                        byte_offset: seg_off,
                        byte_len: total_frame_len,
                    });
                } else {
                    let start = seg_bytes.len();
                    seg_bytes.extend_from_slice(&[0u8; 9]);
                    rmp_serde::encode::write_named(&mut seg_bytes, &expanded_rec)
                        .map_err(io_err)?;
                    let payload_len = seg_bytes.len() - start - 9;
                    let exp_len = payload_len
                        .checked_add(5)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n <= MAX_RECORD)
                        .ok_or_else(|| io_err("archived segment record exceeds 16MiB"))?;
                    seg_bytes[start..start + 4].copy_from_slice(&LOG_MAGIC_CHECKSUM);
                    seg_bytes[start + 4..start + 8].copy_from_slice(&exp_len.to_le_bytes());
                    seg_bytes[start + 8] = LOG_MAGIC_V1[3];
                    let crc = crate::crc::hardware_crc32c(&seg_bytes[start + 8..]).to_le_bytes();
                    seg_bytes.extend_from_slice(&crc);
                    let total_frame_len = (seg_bytes.len() - start) as u32;
                    new_entries.push(ArchivedFrameEntry {
                        r#gen: rec.r#gen,
                        segment_id: seg_id,
                        byte_offset: seg_off,
                        byte_len: total_frame_len,
                    });
                }
            } else if let Some(enc) = dir_enc
                && let Some(sealed) =
                    super::wal_crypto::seal_wal_frame_slice_if_needed(enc, frame)?
            {
                let total_frame_len = sealed.len() as u32;
                seg_bytes.extend_from_slice(&sealed);
                new_entries.push(ArchivedFrameEntry {
                    r#gen: rec.r#gen,
                    segment_id: seg_id,
                    byte_offset: seg_off,
                    byte_len: total_frame_len,
                });
            } else {
                seg_bytes.extend_from_slice(frame);
                new_entries.push(ArchivedFrameEntry {
                    r#gen: rec.r#gen,
                    segment_id: seg_id,
                    byte_offset: seg_off,
                    byte_len: frame.len() as u32,
                });
            }
        }
        pos += 8 + len;
    }

    if new_entries.is_empty() {
        return Ok(None);
    }

    ensure_dir(&archive_dir(data_dir))?;
    let seg_p = segment_path(data_dir, seg_id);
    write_through_tmp(&seg_p, &seg_p.with_extension("wal.tmp"), &seg_bytes)?;
    idx.next_segment_id = seg_id.saturating_add(1);
    idx.entries.extend(new_entries);

    // Optional bounded segment retention (`max_retained_segments > 0`):
    if cfg.max_retained_segments > 0 {
        let min_keep_seg = idx
            .next_segment_id
            .saturating_sub(cfg.max_retained_segments as u32);
        if min_keep_seg > 1 {
            for old_seg in 1..min_keep_seg {
                let _ = fs::remove_file(segment_path(data_dir, old_seg));
            }
            idx.entries.retain(|e| e.segment_id >= min_keep_seg);
        }
    }

    write_archive_index(data_dir, &idx)?;
    if sync == SyncMode::Full {
        sync_dir_checked(&archive_dir(data_dir))?;
    }
    Ok(Some(seg_id))
}

/// Export raw WAL frames with `gen > since_gen` in `O(log N)` using `wal_archive/seg.idx`
/// plus any newer uncheckpointed frames in the live `<data>/log`!
pub fn export_archived_wal_since(data_dir: &Path, since_gen: u64) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    let mut highest_emitted = since_gen;

    if let Some(idx) = read_archive_index(data_dir)? {
        let start = idx.entries.partition_point(|e| e.r#gen <= since_gen);
        let mut open_seg: Option<(u32, File)> = None;
        for entry in &idx.entries[start..] {
            if entry.r#gen <= highest_emitted {
                continue;
            }
            let need_open = open_seg
                .as_ref()
                .is_none_or(|(id, _)| *id != entry.segment_id);
            if need_open {
                let f = OpenOptions::new()
                    .read(true)
                    .open(segment_path(data_dir, entry.segment_id))
                    .map_err(io_err)?;
                open_seg = Some((entry.segment_id, f));
            }
            let (_, f) = open_seg.as_mut().unwrap();
            f.seek(SeekFrom::Start(entry.byte_offset)).map_err(io_err)?;
            let prev_len = out.len();
            out.resize(prev_len + entry.byte_len as usize, 0);
            f.read_exact(&mut out[prev_len..]).map_err(io_err)?;
            highest_emitted = entry.r#gen;
        }
    }

    let live_tail = super::wal::export_wal_since(data_dir, highest_emitted)?;
    out.extend_from_slice(&live_tail);
    Ok(out)
}

/// Reconstruct an exact [`Store`] as of `target_gen` (`Point-in-Time Recovery / Time-Travel`)
/// using `wal_archive/base.snap` + archived segments + live `<data>/log`!
pub fn recover_store_at_gen(
    data_dir: &Path,
    cat: &Catalog,
    target_gen: u64,
) -> Result<Store, Error> {
    let dir_enc = super::wal_crypto::lookup_dir_wal_encryption(data_dir);
    super::wal_crypto::with_wal_encryption_scope(dir_enc.as_ref(), || {
        recover_store_at_gen_inner(data_dir, cat, target_gen)
    })
}

/// Re-key `wal_archive/base.snap` and all `wal_archive/seg-*.wal` segments (plus `seg.idx`
/// offsets/lengths) under `cfg.active_key_id` during `Db::rotate_wal_key`.
pub fn rekey_wal_archive_if_present(
    data_dir: &Path,
    cfg: &super::wal_crypto::WalEncryptionConfig,
    sync: SyncMode,
) -> Result<(), Error> {
    let base_p = base_snap_path(data_dir);
    let _ = super::wal_crypto::rekey_snapshot_file_if_present(&base_p, cfg, sync)?;
    let Some(mut idx) = read_archive_index(data_dir)? else {
        return Ok(());
    };
    let mut seg_ids: Vec<u32> = idx.entries.iter().map(|e| e.segment_id).collect();
    seg_ids.sort_unstable();
    seg_ids.dedup();
    for sid in seg_ids {
        let seg_p = segment_path(data_dir, sid);
        let (_, spans) = super::wal_crypto::rekey_wal_path_with_offsets(&seg_p, cfg, sync)?;
        let mut span_iter = spans.into_iter();
        for entry in idx.entries.iter_mut().filter(|e| e.segment_id == sid) {
            if let Some((off, len)) = span_iter.next() {
                entry.byte_offset = off;
                entry.byte_len = len;
            }
        }
    }
    write_archive_index(data_dir, &idx)?;
    if sync == SyncMode::Full && archive_dir(data_dir).exists() {
        sync_dir_checked(&archive_dir(data_dir))?;
    }
    Ok(())
}

fn recover_store_at_gen_inner(
    data_dir: &Path,
    cat: &Catalog,
    target_gen: u64,
) -> Result<Store, Error> {
    let base_p = base_snap_path(data_dir);
    let isolated_pitr_dir = archive_dir(data_dir).join("__pitr_mem_view__");
    let mut store = if base_p.exists() {
        let base_snap = read_backup(&base_p)?;
        if target_gen < base_snap.r#gen {
            return Err(Error::runtime(format!(
                "requested PITR generation {target_gen} precedes baseline archive generation {}",
                base_snap.r#gen
            )));
        }
        let mut st = Store::from_snapshot(&isolated_pitr_dir, base_snap)?;
        st.data_dir = Some(data_dir.to_path_buf());
        st
    } else if let Some(snap) = super::snapshot::read_snapshot(data_dir)? {
        if target_gen >= snap.r#gen {
            let mut st = Store::from_snapshot(data_dir, snap)?;
            st.promote_cold_graph();
            st.rebuild_indexes();
            st.rebuild_row_maps();
            if let Some(mut log) = open_log_read(data_dir)? {
                let min_g = st.r#gen;
                replay_log(&mut log, min_g, 0, |rec| {
                    if rec.r#gen > target_gen {
                        return Ok(());
                    }
                    if rec.r#gen != st.r#gen + 1 {
                        return Err(Error::runtime(format!(
                            "PITR replay gap: have generation {}, next frame is {} (target {target_gen})",
                            st.r#gen, rec.r#gen
                        )));
                    }
                    st.apply_pack_mem_and_advance(&rec)?;
                    Ok(())
                })?;
            }
            if st.r#gen != target_gen {
                return Err(Error::runtime(format!(
                    "PITR requested generation {target_gen}, but only generation {} is available",
                    st.r#gen
                )));
            }
            let mut live = cat.clone();
            st.merge_extras_into(&mut live);
            st.rebuild_fts(&live);
            return Ok(st);
        }
        return Err(Error::runtime(format!(
            "PITR archive is not enabled on '{}' and snapshot generation {} is already newer than target_gen {target_gen}",
            data_dir.display(),
            snap.r#gen
        )));
    } else {
        let mut st = Store::empty(cat.embed_id.clone());
        st.data_dir = Some(data_dir.to_path_buf());
        st
    };

    store.rebuild_indexes();
    store.rebuild_row_maps();

    // Replay archived frames `(store.gen < rec.gen <= target_gen)` via `seg.idx`:
    if let Some(idx) = read_archive_index(data_dir)? {
        let start = idx.entries.partition_point(|e| e.r#gen <= store.r#gen);
        let mut open_seg: Option<(u32, File)> = None;
        let mut frame_buf = Vec::new();
        for entry in &idx.entries[start..] {
            if entry.r#gen > target_gen {
                break;
            }
            if entry.r#gen <= store.r#gen {
                continue;
            }
            let need_open = open_seg
                .as_ref()
                .is_none_or(|(id, _)| *id != entry.segment_id);
            if need_open {
                let f = OpenOptions::new()
                    .read(true)
                    .open(segment_path(data_dir, entry.segment_id))
                    .map_err(io_err)?;
                open_seg = Some((entry.segment_id, f));
            }
            let (_, f) = open_seg.as_mut().unwrap();
            f.seek(SeekFrom::Start(entry.byte_offset)).map_err(io_err)?;
            frame_buf.resize(entry.byte_len as usize, 0);
            f.read_exact(&mut frame_buf).map_err(io_err)?;
            let magic: [u8; 4] = frame_buf[0..4].try_into().unwrap();
            let rec: LogRecord = decode_frame(&magic, &frame_buf[8..])?;
            if rec.r#gen != store.r#gen + 1 {
                return Err(Error::runtime(format!(
                    "PITR archive gap: have generation {}, next archived frame is {} (target {target_gen})",
                    store.r#gen, rec.r#gen
                )));
            }
            store.apply_pack_mem_and_advance(&rec)?;
        }
    }

    // Replay any remaining frames `<= target_gen` from live `<data>/log`:
    if store.r#gen < target_gen
        && let Some(mut log) = open_log_read(data_dir)?
    {
        let min_g = store.r#gen;
        replay_log(&mut log, min_g, 0, |rec| {
            if rec.r#gen > target_gen {
                return Ok(());
            }
            if rec.r#gen > store.r#gen {
                if rec.r#gen != store.r#gen + 1 {
                    return Err(Error::runtime(format!(
                        "PITR live-log gap: have generation {}, next frame is {} (target {target_gen})",
                        store.r#gen, rec.r#gen
                    )));
                }
                store.apply_pack_mem_and_advance(&rec)?;
            }
            Ok(())
        })?;
    }

    if store.r#gen != target_gen {
        return Err(Error::runtime(format!(
            "PITR requested generation {target_gen}, but only generation {} is available",
            store.r#gen
        )));
    }

    let mut live_cat = cat.clone();
    store.merge_extras_into(&mut live_cat);
    store.rebuild_fts(&live_cat);
    Ok(store)
}
