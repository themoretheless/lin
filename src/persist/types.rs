//! Core persistence data structures, WAL record envelopes, and snapshot schemas.

use std::fs::File;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::store::{Edge, Row};

use super::codec::EncoderWorker;

pub const HEAD_NAME: &str = "head";
pub const LOG_NAME: &str = "log";
pub const SNAPSHOT_NAME: &str = "snapshot";
pub const LOCK_NAME: &str = "LOCK";
/// Shared fence for multi-process readers; writer takes exclusive only during checkpoint.
pub const FENCE_NAME: &str = "FENCE";
/// On-disk snapshot: `LIN\x04` + MessagePack(`Snapshot`). Legacy JSON still reads.
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"LIN\x04";
/// Portable backup uses the same MessagePack envelope (self-contained, no cold refs).
#[allow(dead_code)]
pub const BACKUP_MAGIC: [u8; 4] = *b"LIN\x04";
pub const SNAPSHOT_EVERY: u32 = 32;
pub(super) const MAX_RECORD: u32 = 16 * 1024 * 1024;
/// New WAL framing magic (`LIN` + version).
/// `\x01` = MessagePack(LogRecord); `\x02` = raw columnar hot packs.
pub(super) const LOG_MAGIC_V1: [u8; 4] = *b"LIN\x01";
pub(super) const LOG_MAGIC_V2: [u8; 4] = *b"LIN\x02";
// Internal codec identity; new sparse records are only written inside LIN\x06.
pub(super) const LOG_MAGIC_SPARSE: [u8; 4] = *b"LIN\x03";
// Read capability only; default writers do not emit this codec yet.
pub(super) const LOG_MAGIC_DICTIONARY: [u8; 4] = *b"LIN\x05";
pub(super) const MAX_SPARSE_DECODED_BYTES: usize = 64 * 1024 * 1024;
pub(super) const SPARSE_VECTOR_THRESHOLD: usize = 64 * 1024;
/// Checksummed envelope: codec byte (1/2/3), encoded record, CRC32 of codec + record.
pub(super) const LOG_MAGIC_CHECKSUM: [u8; 4] = *b"LIN\x06";
/// Hash-chained dual-CRC envelope (`lsn` + `prev_chain_crc` + `xxh_tag` + `crc32c`).
pub const LOG_MAGIC_CHAINED: [u8; 4] = *b"LIN\x07";
/// ChaCha20-Poly1305 AEAD encrypted WAL envelope (`key_id` + `nonce` + `ciphertext` + `tag` + `crc32c`).
pub const LOG_MAGIC_ENCRYPTED: [u8; 4] = *b"LIN\x08";
pub(super) const V2_FACTS_BULK: u8 = 1;
pub(super) const V2_INSERT_COLS: u8 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Head {
    pub r#gen: u64,
    pub catalog_hash: String,
    pub embed_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRecord {
    pub r#gen: u64,
    pub next_id: u64,
    pub pack: Pack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Pack {
    Insert {
        collection: String,
        row: Row,
        edges: Vec<Edge>,
    },
    /// One durable record for many inserts (avoids Batch-of-N JSON tax).
    InsertBulk {
        collection: String,
        rows: Vec<Row>,
        edges: Vec<Edge>,
    },
    /// Columnar insert — denser WAL than N× row maps (MessagePack / JSON).
    InsertCols {
        collection: String,
        /// Parallel field names / column payloads; all columns length `n`.
        fields: Vec<String>,
        cols: Vec<ColData>,
        n: u32,
        edges: Vec<Edge>,
    },
    AppendFact {
        row: Row,
    },
    /// Columnar facts — far denser than N× `{s,p,o}` Cell maps.
    AppendFactsBulk {
        s: Vec<std::sync::Arc<str>>,
        p: Vec<std::sync::Arc<str>>,
        o: Vec<std::sync::Arc<str>>,
    },
    AppendEdge {
        rel: String,
        from: String,
        to: String,
    },
    AppendEdgesBulk {
        rel: Vec<String>,
        from: Vec<String>,
        to: Vec<String>,
    },
    Update {
        collection: String,
        rows: Vec<Row>,
    },
    Reembed,
    Delete {
        collection: String,
        rows: Vec<Row>,
    },
    DeleteEdge {
        rel: String,
        from: String,
        to: String,
    },
    SchemaCol {
        name: String,
        append: bool,
        fields: Vec<(String, String)>,
    },
    SchemaRel {
        name: String,
        stub: bool,
        reverse_of: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_col: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_col: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<(String, String)>,
    },
    SchemaIndex {
        collection: String,
        unique: bool,
        fields: Vec<String>,
        #[serde(default)]
        pred_src: Option<String>,
    },
    SchemaFilter {
        collection: String,
        /// `None` drops the catalog filter (`unfilter`).
        pred_src: Option<String>,
    },
    SchemaOwned {
        name: String,
        fields: Vec<(String, String)>,
    },
    /// Registers an immutable cold `DiskSegment` written directly by `insert_batch` under an
    /// active `Persist` WAL without staging rows through the memtable overlay.
    RegisterSegment {
        collection: String,
        schema: crate::disk::DiskTableSchema,
        meta: crate::disk::SegmentMeta,
    },
    Batch {
        packs: Vec<Pack>,
    },
    /// Declarative schema constraint registered via `Db::add_constraint` / `mark_validated`.
    SchemaConstraint {
        constraint: crate::constraints::NamedConstraint,
    },
    /// Removal of a declarative schema constraint via `Db::drop_constraint`.
    DropConstraint {
        name: String,
    },
}

impl Pack {
    pub fn byte_size(&self) -> usize {
        match self {
            Pack::Insert {
                collection,
                row,
                edges,
            } => collection.len() + crate::store::row_byte_size(row) + edges.len() * 64,
            Pack::InsertBulk {
                collection,
                rows,
                edges,
            } => {
                collection.len()
                    + rows.iter().map(crate::store::row_byte_size).sum::<usize>()
                    + edges.len() * 64
            }
            Pack::InsertCols {
                collection,
                fields,
                cols,
                edges,
                ..
            } => {
                collection.len()
                    + fields.iter().map(|f| f.len()).sum::<usize>()
                    + cols
                        .iter()
                        .map(|c| match c {
                            ColData::Text(v) => v.iter().map(|s| s.len()).sum(),
                            ColData::Int(v) => v.len() * 8,
                            ColData::Float(v) => v.len() * 8,
                            ColData::Bool(v) => v.len(),
                            ColData::Time(v) => v.len() * 8,
                            ColData::Vec(v) => v.len() * 32,
                            ColData::Null => 0,
                        })
                        .sum::<usize>()
                    + edges.len() * 64
            }
            Pack::AppendFact { row } => crate::store::row_byte_size(row),
            Pack::AppendFactsBulk { s, p, o } => {
                s.iter().map(|x| x.len()).sum::<usize>()
                    + p.iter().map(|x| x.len()).sum::<usize>()
                    + o.iter().map(|x| x.len()).sum::<usize>()
            }
            Pack::AppendEdge { rel, from, to } => rel.len() + from.len() + to.len(),
            Pack::AppendEdgesBulk { rel, from, to } => {
                rel.iter().map(|x| x.len()).sum::<usize>()
                    + from.iter().map(|x| x.len()).sum::<usize>()
                    + to.iter().map(|x| x.len()).sum::<usize>()
            }
            Pack::Update { collection, rows } | Pack::Delete { collection, rows } => {
                collection.len() + rows.iter().map(crate::store::row_byte_size).sum::<usize>()
            }
            Pack::DeleteEdge { rel, from, to } => rel.len() + from.len() + to.len(),
            Pack::Batch { packs } => packs.iter().map(|p| p.byte_size()).sum(),
            _ => 128,
        }
    }
}

/// Parallel column payload for [`Pack::InsertCols`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum ColData {
    Text(Vec<std::sync::Arc<str>>),
    Int(Vec<i64>),
    Float(Vec<f64>),
    Bool(Vec<bool>),
    Time(Vec<i64>),
    /// Per-row dense vectors (`None` / empty = null).
    Vec(Vec<Option<std::sync::Arc<[f32]>>>),
    /// Homogeneous null column of length `n` (n stored in InsertCols.n).
    Null,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColSnap {
    pub name: String,
    pub append_only: bool,
    pub fields: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelSnap {
    pub name: String,
    pub stub: bool,
    pub reverse_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_col: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_col: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexSnap {
    pub collection: String,
    pub unique: bool,
    pub fields: Vec<String>,
    #[serde(default)]
    pub pred_src: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub r#gen: u64,
    pub embed_id: String,
    pub next_id: u64,
    pub catalog_hash: String,
    pub log_offset: u64,
    pub collections: std::collections::BTreeMap<String, Vec<Row>>,
    pub edges: Vec<Edge>,
    #[serde(default)]
    pub extra_collections: std::collections::BTreeMap<String, ColSnap>,
    #[serde(default)]
    pub extra_rels: std::collections::BTreeMap<String, RelSnap>,
    #[serde(default)]
    pub extra_indexes: std::collections::BTreeMap<String, IndexSnap>,
    #[serde(default)]
    pub extra_filters: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub extra_owned: std::collections::BTreeMap<String, Vec<(String, String)>>,
    /// Names that also have a `cold/<name>.bin` mmap cache. Rows stay inlined
    /// in the snapshot (self-contained); cold files are optional decode accel.
    #[serde(default)]
    pub cold_collections: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_constraints: std::collections::BTreeMap<String, crate::constraints::NamedConstraint>,
}

/// Zero-copy borrowed snapshot view for serialization without cloning collections.
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotRef<'a> {
    pub r#gen: u64,
    pub embed_id: &'a str,
    pub next_id: u64,
    pub catalog_hash: &'a str,
    pub log_offset: u64,
    pub collections: &'a std::collections::BTreeMap<String, Vec<Row>>,
    pub edges: &'a [Edge],
    #[serde(default)]
    pub extra_collections: &'a std::collections::BTreeMap<String, ColSnap>,
    #[serde(default)]
    pub extra_rels: &'a std::collections::BTreeMap<String, RelSnap>,
    #[serde(default)]
    pub extra_indexes: &'a std::collections::BTreeMap<String, IndexSnap>,
    #[serde(default)]
    pub extra_filters: &'a std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub extra_owned: &'a std::collections::BTreeMap<String, Vec<(String, String)>>,
    #[serde(default)]
    pub cold_collections: &'a [String],
    #[serde(default, skip_serializing_if = "BTreeMapRefEmpty::is_empty_ref")]
    pub extra_constraints:
        &'a std::collections::BTreeMap<String, crate::constraints::NamedConstraint>,
}

trait BTreeMapRefEmpty {
    fn is_empty_ref(&self) -> bool;
}
impl<K, V> BTreeMapRefEmpty for &std::collections::BTreeMap<K, V> {
    fn is_empty_ref(&self) -> bool {
        self.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SnapshotHeader {
    pub r#gen: u64,
    pub embed_id: String,
    pub next_id: u64,
    pub catalog_hash: String,
    pub log_offset: u64,
    pub edges: Vec<Edge>,
    #[serde(default)]
    pub extra_collections: std::collections::BTreeMap<String, ColSnap>,
    #[serde(default)]
    pub extra_rels: std::collections::BTreeMap<String, RelSnap>,
    #[serde(default)]
    pub extra_indexes: std::collections::BTreeMap<String, IndexSnap>,
    #[serde(default)]
    pub extra_filters: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub extra_owned: std::collections::BTreeMap<String, Vec<(String, String)>>,
    #[serde(default)]
    pub cold_collections: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_constraints: std::collections::BTreeMap<String, crate::constraints::NamedConstraint>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct SnapshotHeaderRef<'a> {
    pub r#gen: u64,
    pub embed_id: &'a str,
    pub next_id: u64,
    pub catalog_hash: &'a str,
    pub log_offset: u64,
    pub edges: &'a [Edge],
    #[serde(default)]
    pub extra_collections: &'a std::collections::BTreeMap<String, ColSnap>,
    #[serde(default)]
    pub extra_rels: &'a std::collections::BTreeMap<String, RelSnap>,
    #[serde(default)]
    pub extra_indexes: &'a std::collections::BTreeMap<String, IndexSnap>,
    #[serde(default)]
    pub extra_filters: &'a std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub extra_owned: &'a std::collections::BTreeMap<String, Vec<(String, String)>>,
    #[serde(default)]
    pub cold_collections: &'a [String],
    #[serde(default, skip_serializing_if = "BTreeMapRefEmpty::is_empty_ref")]
    pub extra_constraints:
        &'a std::collections::BTreeMap<String, crate::constraints::NamedConstraint>,
}

/// When to durability-flush the WAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Flush after every commit frame (default; crash-safe when `run` returns).
    #[default]
    Full,
    /// Flush only on checkpoint / close. Faster; **crash may lose uncheckpointed
    /// commits**. Opt-in via [`crate::OpenOpts`] / [`crate::exec::Db::with_sync_mode`] —
    /// do not treat as default durable.
    Normal,
}

/// Options for durable [`crate::Store::open_with`] / [`crate::exec::Db::open_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenMemOpts {
    pub sync: SyncMode,
    /// Spill large collections to `cold/*.bin` on checkpoint; load via mmap.
    pub cold: bool,
}

impl OpenMemOpts {
    /// Override per-database WAL dictionary vector codec (codec 5) writing without mutating
    /// the process-wide [`super::set_wal_dictionary_writer`] flag.
    pub const fn with_wal_dictionary(self, enabled: bool) -> OpenConfig {
        OpenConfig {
            opts: self,
            wal_dictionary: Some(enabled),
            fault_fs: None,
            wal_redundancy: None,
            wal_archive: None,
            wal_encryption: None,
        }
    }

    /// Attach a deterministic [`super::fault_fs::FaultFs`] I/O fault shim to this open config.
    pub fn with_fault_fs(self, fault_fs: std::sync::Arc<super::fault_fs::FaultFs>) -> OpenConfig {
        OpenConfig {
            opts: self,
            wal_dictionary: None,
            fault_fs: Some(fault_fs),
            wal_redundancy: None,
            wal_archive: None,
            wal_encryption: None,
        }
    }

    /// Enable redundant self-healing WAL (`LIN\x07` hash chain, `RS(K,2)` FEC parity, `head.bak`, optional mirror).
    pub fn with_wal_redundancy(
        self,
        redundancy: super::wal_redundant::WalRedundancyConfig,
    ) -> OpenConfig {
        OpenConfig {
            opts: self,
            wal_dictionary: None,
            fault_fs: None,
            wal_redundancy: Some(redundancy),
            wal_archive: None,
            wal_encryption: None,
        }
    }

    /// Enable segmented WAL archiving & Point-in-Time Recovery (`PITR`).
    pub const fn with_wal_archive(
        self,
        archive: super::wal_archive::WalArchiveConfig,
    ) -> OpenConfig {
        OpenConfig {
            opts: self,
            wal_dictionary: None,
            fault_fs: None,
            wal_redundancy: None,
            wal_archive: Some(archive),
            wal_encryption: None,
        }
    }

    /// Enable at-rest ChaCha20-Poly1305 AEAD encryption for WAL frames (`LIN\x08`) and snapshots (`LENC`).
    pub fn with_wal_encryption(
        self,
        encryption: super::wal_crypto::WalEncryptionConfig,
    ) -> OpenConfig {
        OpenConfig {
            opts: self,
            wal_dictionary: None,
            fault_fs: None,
            wal_redundancy: None,
            wal_archive: None,
            wal_encryption: Some(encryption),
        }
    }

    /// Enable unlimited PITR WAL segment archiving (`Db::open_at_gen` / `Db::clone_at_gen`).
    pub const fn with_pitr(self) -> OpenConfig {
        self.with_wal_archive(super::wal_archive::WalArchiveConfig::unlimited())
    }

    /// Enable maximum local + Dual-WAL synchronous mirroring to `mirror_dir`.
    pub fn with_wal_mirror(self, mirror_dir: impl Into<PathBuf>) -> OpenConfig {
        self.with_wal_redundancy(super::wal_redundant::WalRedundancyConfig::mirrored(
            mirror_dir,
        ))
    }
}

/// Extended durable open configuration preserving struct-literal compatibility for [`OpenMemOpts`].
#[derive(Debug, Clone, Default)]
pub struct OpenConfig {
    pub opts: OpenMemOpts,
    /// Per-instance override for writing WAL dictionary codec 5 (`None` inherits process setting).
    pub wal_dictionary: Option<bool>,
    /// Optional pluggable filesystem & I/O fault-injection shim (`LIN-1705`).
    pub fault_fs: Option<std::sync::Arc<super::fault_fs::FaultFs>>,
    /// Optional redundant self-healing WAL configuration (`LIN\x07` chain + FEC + mirror).
    pub wal_redundancy: Option<super::wal_redundant::WalRedundancyConfig>,
    /// Optional segmented WAL archive configuration for Point-in-Time Recovery (`PITR`).
    pub wal_archive: Option<super::wal_archive::WalArchiveConfig>,
    /// Optional ChaCha20-Poly1305 AEAD keyring for at-rest WAL & snapshot encryption.
    pub wal_encryption: Option<super::wal_crypto::WalEncryptionConfig>,
}

impl PartialEq for OpenConfig {
    fn eq(&self, other: &Self) -> bool {
        self.opts == other.opts
            && self.wal_dictionary == other.wal_dictionary
            && self.wal_redundancy == other.wal_redundancy
            && self.wal_archive == other.wal_archive
            && self.wal_encryption == other.wal_encryption
            && match (&self.fault_fs, &other.fault_fs) {
                (None, None) => true,
                (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for OpenConfig {}

impl OpenConfig {
    pub const fn new(opts: OpenMemOpts) -> Self {
        Self {
            opts,
            wal_dictionary: None,
            fault_fs: None,
            wal_redundancy: None,
            wal_archive: None,
            wal_encryption: None,
        }
    }

    pub const fn with_wal_dictionary(mut self, enabled: bool) -> Self {
        self.wal_dictionary = Some(enabled);
        self
    }

    pub fn with_fault_fs(mut self, fault_fs: std::sync::Arc<super::fault_fs::FaultFs>) -> Self {
        self.fault_fs = Some(fault_fs);
        self
    }

    pub fn with_wal_redundancy(
        mut self,
        redundancy: super::wal_redundant::WalRedundancyConfig,
    ) -> Self {
        self.wal_redundancy = Some(redundancy);
        self
    }

    pub const fn with_wal_archive(mut self, archive: super::wal_archive::WalArchiveConfig) -> Self {
        self.wal_archive = Some(archive);
        self
    }

    pub const fn with_pitr(self) -> Self {
        self.with_wal_archive(super::wal_archive::WalArchiveConfig::unlimited())
    }

    pub fn with_wal_mirror(self, mirror_dir: impl Into<PathBuf>) -> Self {
        self.with_wal_redundancy(super::wal_redundant::WalRedundancyConfig::mirrored(
            mirror_dir,
        ))
    }

    pub fn with_wal_encryption(
        mut self,
        encryption: super::wal_crypto::WalEncryptionConfig,
    ) -> Self {
        self.wal_encryption = Some(encryption);
        self
    }
}

impl From<OpenMemOpts> for OpenConfig {
    fn from(opts: OpenMemOpts) -> Self {
        Self {
            opts,
            wal_dictionary: None,
            fault_fs: None,
            wal_redundancy: None,
            wal_archive: None,
            wal_encryption: None,
        }
    }
}

#[derive(Debug)]
pub struct Persist {
    pub dir: PathBuf,
    pub log: File,
    /// Advisory exclusive flock on `LOCK` — released when Persist drops.
    pub lock: File,
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) lock_owner_pid: u32,
    pub catalog_hash: String,
    pub writes_since_snapshot: u32,
    /// Reused WAL encode buffer (avoids per-commit alloc).
    pub(crate) encode_buf: Vec<u8>,
    pub(crate) encoder: Option<std::sync::Arc<EncoderWorker>>,
    pub sync: SyncMode,
    /// Spill large collections to mmap cold files on checkpoint.
    pub cold: bool,
    /// Per-database WAL dictionary codec 5 override (`None` falls back to process global).
    pub wal_dictionary: Option<bool>,
    /// Cached `log` file length (avoids metadata() on every commit).
    pub log_bytes: u64,
    /// Monotonic `(gen, file_offset)` index of frames currently in `log` (cleared on compact).
    pub(crate) wal_index: Vec<(u64, u64)>,
    /// True when `log` contains one or more `Pack::RegisterSegment` frames since the last
    /// checkpoint (so remote WAL export re-materializes them into `Pack::InsertCols`).
    pub(crate) has_segment_packs: bool,
    /// Optional pluggable filesystem fault shim (`None` on normal fast path).
    pub fault_fs: Option<std::sync::Arc<super::fault_fs::FaultFs>>,
    /// RAII open-FD leases held by `lock` + `log` when `fault_fs` is active.
    pub(crate) fault_fd_leases: Vec<super::fault_fs::FdLease>,
    /// Optional active redundant self-healing WAL state (`LIN\x07`, `RS(K,2)` FEC, Dual-WAL mirror).
    pub(crate) redundancy: Option<super::wal_redundant::WalRedundancyState>,
    /// Optional segmented WAL archive & PITR configuration.
    pub(crate) wal_archive: Option<super::wal_archive::WalArchiveConfig>,
    /// Optional active ChaCha20-Poly1305 AEAD encryption keyring (`LIN\x08` + `LENC`).
    pub(crate) encryption: Option<super::wal_crypto::WalEncryptionConfig>,
}

impl Persist {
    /// Sync mode used by the raw frame-append helpers. With AEAD enabled the plaintext frame
    /// is only staged in the page cache and `note_frames_appended` fsyncs the sealed `LIN\x08`
    /// frame, so a crash can never make a plaintext commit durable.
    #[inline]
    pub(crate) fn append_sync(&self) -> SyncMode {
        if self.encryption.is_some() {
            SyncMode::Normal
        } else {
            self.sync
        }
    }

    #[inline]
    pub(crate) fn note_frames_appended(
        &mut self,
        prev_log_bytes: u64,
    ) -> Result<(), crate::error::Error> {
        if let Some(ref enc_cfg) = self.encryption {
            super::wal_crypto::seal_appended_wal_frames_in_place(
                enc_cfg,
                &mut self.log,
                prev_log_bytes,
                &mut self.log_bytes,
                &mut self.wal_index,
            )?;
        }
        if let Some(mut red) = self.redundancy.take() {
            let res = red.on_frames_appended(
                &self.dir,
                &mut self.log,
                prev_log_bytes,
                &mut self.log_bytes,
                &mut self.wal_index,
                self.sync,
            );
            self.redundancy = Some(red);
            res?;
        }
        // An already-encrypted frame (e.g. shipped from an encrypted primary) is not rewritten
        // by the seal step, so the post-seal fsync must be explicit for `SyncMode::Full`.
        if self.encryption.is_some() && self.sync == SyncMode::Full {
            super::wal::durable_sync(&mut self.log)
                .map_err(super::wal::io_err_from_os)?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn note_checkpoint_compacted(
        &mut self,
        head: &Head,
    ) -> Result<(), crate::error::Error> {
        let Some(mut red) = self.redundancy.take() else {
            // Even when opened without `WalRedundancyConfig`, remove any stale `log.fec`
            // from an earlier redundant session and keep `head.bak` (if present) current!
            let _ = std::fs::remove_file(super::wal_redundant::wal_fec_path(&self.dir));
            let bak_path = super::wal_redundant::head_bak_path(&self.dir);
            if bak_path.exists() {
                let _ = super::wal_redundant::write_head_redundant(&self.dir, head);
            }
            return Ok(());
        };
        let res = red.on_checkpoint_compacted(&self.dir, head, self.sync);
        self.redundancy = Some(red);
        res
    }

    pub(crate) fn rollback_to_offset(
        &mut self,
        saved_log_bytes: u64,
        sync: SyncMode,
    ) -> Result<(), crate::error::Error> {
        let mirrored = self
            .redundancy
            .as_ref()
            .is_some_and(|r| r.cfg.mirror_dir.is_some());
        if mirrored {
            // Persist the target length before touching either log; a crash between the
            // primary and mirror truncations must not let heal resurrect the rolled-back tail.
            // The watermark itself must survive a crash even on a Normal-sync rollback;
            // otherwise heal could see a longer mirror with no marker and restore it.
            super::wal_redundant::write_rollback_marker(
                &self.dir,
                saved_log_bytes,
                SyncMode::Full,
            )?;
        }
        super::wal::truncate_log_with_sync(&mut self.log, saved_log_bytes, sync)?;
        self.log_bytes = saved_log_bytes;
        if let Some(mut red) = self.redundancy.take() {
            let res = red.on_wal_rolled_back(&self.dir, saved_log_bytes, sync);
            self.redundancy = Some(red);
            res?;
        }
        if mirrored {
            super::wal_redundant::clear_rollback_marker(&self.dir, sync)?;
        }
        Ok(())
    }

    /// Attach or clear a [`super::fault_fs::FaultFs`] shim on an open `Persist` handle.
    pub fn set_fault_fs(&mut self, fs: Option<std::sync::Arc<super::fault_fs::FaultFs>>) {
        if self.fault_fs.is_some() {
            super::fault_fs::unregister_wal_fd(&self.log);
            self.fault_fd_leases.clear();
            super::fault_fs::dec_active_shim();
            self.fault_fs = None;
        }
        if let Some(new_fs) = fs {
            super::fault_fs::inc_active_shim();
            super::fault_fs::register_wal_fd(
                &self.log,
                self.dir.join(LOG_NAME),
                std::sync::Arc::clone(&new_fs),
                self.log_bytes,
            );
            self.fault_fs = Some(new_fs);
        }
    }

    /// Cached physical preallocation ceiling for `self.log` (skips `fstat`/`F_PREALLOCATE`
    /// while `log_bytes + additional <= reserved_bytes`).
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn reserved_bytes(&self) -> u64 {
        super::wal::wal_reserved_bytes(&self.log)
    }

    pub(super) fn release_writer_lock(&self) {
        // flock belongs to the open file description, which fork inherits.
        // Closing our File alone leaves the lock held by a child until exec/exit.
        // Only the process that acquired it may explicitly release it: a child
        // dropping its inherited copy must not unlock the parent's writer.
        #[cfg(unix)]
        if std::process::id() == self.lock_owner_pid {
            use std::os::fd::AsRawFd;
            unsafe {
                libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

impl Drop for Persist {
    fn drop(&mut self) {
        if self.encryption.is_some() {
            super::wal_crypto::register_dir_wal_encryption(&self.dir, None);
        }
        if self.fault_fs.is_some() {
            super::fault_fs::unregister_wal_fd(&self.log);
            self.fault_fd_leases.clear();
            super::fault_fs::dec_active_shim();
        }
        super::wal::clear_wal_reserved(&self.log);
        self.release_writer_lock();
    }
}
