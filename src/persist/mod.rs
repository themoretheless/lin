//! On-disk layout of a durable Lin data dir (default `./.lin`):
//!
//! ```text
//! <data>/
//!   head       JSON object: gen, catalog_hash, embed_id
//!   log        append-only checksummed records (`LIN\x06`; reads v1/v2)
//!   snapshot   `LIN\x04` + MessagePack(Snapshot); legacy JSON still reads
//!   fts/       posting lists per collection (`LIN\x05`), written on checkpoint
//!   cold/      optional mmap cache of large collections (same rows also inlined
//!              in snapshot — self-contained)
//! ```
//!
//! Log record framing (v1 binary, dual-read with legacy JSON):
//! - **v1:** magic `LIN\x01` + `u32` LE payload length + MessagePack(`LogRecord`)
//! - **v2:** magic `LIN\x02` + raw columnar hot packs
//! - **v3:** magic `LIN\x06` + `u32` LE envelope length + codec byte (1/2/3)
//!   + encoded payload + CRC32 LE of codec/payload; all new writes use v3
//! - **legacy:** `u32` LE length + JSON(`LogRecord`) — still replayed on open
//!
//! A truncated trailing record is ignored. After replay the log is truncated
//! to the last complete record. Checkpoint compacts the log to empty.
//! Portable backup = self-contained `LIN\x04` MessagePack (never cold stubs).
//! FTS blobs are local accel; missing/stale files rebuild on open.


mod codec;
pub mod fault_fs;
pub mod inspect;
mod snapshot;
pub mod spill;
pub use fault_fs::{
    DirFaultGuard, FaultErrorKind, FaultFs, FaultLogEntry, FaultOp, FaultRule, FdLease,
};
pub use inspect::*;
pub use spill::Spillable;
mod types;
mod wal;
pub mod wal_archive;
pub mod wal_crypto;
pub mod wal_redundant;

#[cfg(test)]
mod tests;

pub use codec::{
    cols_to_rows, decode_le_f32_arc, decode_vec_cell_single_alloc, encode_row_wal_presized,
    encode_vec_cell_zero_copy, exact_dense_v2_wal_frame_size, exact_row_wal_encoded_size,
    rows_to_insert_cols, rows_to_insert_pack, set_wal_dictionary_writer, wal_dictionary_writer,
};
pub(crate) use codec::insert_cols_lossless;
pub(crate) use codec::{
    PreparedEncoding, PreparedInsert, acquire_encoder, append_facts_v2_preencoded,
    append_prepared_record, encode_insert_rows_direct, encode_insert_rows_direct_ext,
    encode_insert_rows_lcol, prepare_insert_columns_ext, put_str, start_insert_encoding,
    with_dictionary_writer_opt,
};

pub use snapshot::{
    MAX_SNAPSHOT_COLLECTIONS, MAX_SNAPSHOT_EDGES, MAX_SNAPSHOT_SECTION_BYTES,
    decode_snapshot_bytes_checked, encode_snapshot_ref_to_writer, read_backup, read_snapshot,
    write_backup, write_snapshot, write_snapshot_ref, write_snapshot_ref_to_file,
};
#[allow(unused_imports)]
pub(crate) use snapshot::{decode_snapshot_bytes, write_snapshot_ref_to_file_ext};
#[cfg(test)]
pub use snapshot::encode_snapshot_ref_bytes;
#[cfg(all(
    test,
    any(
        feature = "compress-flate",
        feature = "compress-lz4",
        feature = "compress-zstd"
    )
))]
pub use snapshot::encode_snapshot_compressed;

pub use types::{
    BACKUP_MAGIC, ColData, ColSnap, FENCE_NAME, HEAD_NAME, Head, IndexSnap, LOCK_NAME,
    LOG_MAGIC_CHAINED, LOG_MAGIC_ENCRYPTED, LOG_NAME, LogRecord, OpenConfig, OpenMemOpts, Pack,
    Persist, RelSnap, SNAPSHOT_EVERY, SNAPSHOT_MAGIC, SNAPSHOT_NAME, Snapshot, SnapshotRef,
    SyncMode,
};
pub use wal_crypto::{
    SNAPSHOT_ENCRYPTED_MAGIC, SNAPSHOT_ENCRYPTED_VERSION, WalEncryptionConfig, chacha20_block,
    chacha20_poly1305_open, chacha20_poly1305_seal, encode_encrypted_wal_frame,
    generate_aead_nonce_96, lookup_dir_wal_encryption, register_dir_wal_encryption,
    rekey_snapshot_file_if_present, rekey_wal_file_if_present, rekey_wal_path_with_offsets,
    seal_snapshot_bytes, seal_wal_frame_slice_if_needed, with_wal_encryption_scope, zeroize_bytes,
};
pub use wal_archive::{
    ArchivedFrameEntry, WAL_ARCHIVE_BASE_SNAP, WAL_ARCHIVE_DIR, WAL_ARCHIVE_INDEX_NAME,
    WalArchiveConfig, WalArchiveIndex, archive_active_log_before_compact, archive_dir,
    base_snap_path, ensure_archive_initialized, export_archived_wal_since, read_archive_index,
    recover_store_at_gen, rekey_wal_archive_if_present, seg_index_path, segment_path,
    write_archive_index,
};
pub use wal_redundant::{
    FecFrameMeta, FecStripeRecord, HEAD_BAK_NAME, V7FrameEnvelope, WAL_CHAIN_GENESIS,
    WAL_FEC_NAME, WAL_XXH_SEED, WalChainAuditReport, WalHealReport, WalRedundancyConfig,
    WalRedundancyState, check_raw_wal_frame, encode_v7_chained_frame, gf256_generator, gf256_inv,
    gf256_mul, head_bak_path, heal_wal_dir, is_data_dir_healthy, next_chain_crc, read_fec_file,
    read_head_redundant, rebuild_fec_from_log, sync_directory_to_mirror, upgrade_v6_frame_to_v7,
    verify_v7_frame_payload, verify_wal_chain, wal_fec_path, write_fec_file,
    write_head_redundant, xxh32_avalanche,
};

pub(crate) use wal::open_writer_lock;
pub use wal::{
    acquire_fence_exclusive, acquire_reader_lock, acquire_writer_lock, append_raw_frames,
    append_record, compact_log, ensure_dir, export_wal_since, export_wal_since_indexed, fence_path,
    for_each_wal_frame, for_each_wal_frame_raw, head_path, io_err, lock_path, log_len, log_path,
    open_log, open_log_read, peek_wal_bounds, read_head, replay_log, snapshot_path, truncate_log,
    validate_data_dir, write_head, write_head_soft, write_through_tmp,
};
#[cfg(all(test, feature = "parallel"))]
pub use wal::append_batch_records;
pub(crate) use wal::{
    acquire_writer_lock_with_fault, append_record_v1_ref, append_validated_frame_slices,
    append_validated_frames, compute_frame_checksum, durable_sync, io_err_from_os,
    open_log_unreserved, open_log_unreserved_with_fault, prune_bins, replay_log_indexed,
    replay_log_indexed_with_offset, reserve_wal_space, sync_dir_checked, sync_file_durable,
    truncate_log_with_sync, write_frame, write_frame_precomputed, write_head_no_dir_sync,
};
#[allow(unused_imports)]
pub(crate) use wal::{
    clear_wal_reserved, note_wal_reserved, reserve_wal_space_at, reserve_wal_space_tracked,
    wal_reserved_bytes,
};
