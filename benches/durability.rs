//! Durability-path benchmarks: LSM-FTS manifest commits, catalog replay with chained
//! `reverse` aliases, WAL AEAD frames, and the in-memory quorum coordinator.
//!
//! These are the paths the recent hardening touched (`save_manifest` now syncs the
//! segment directory before and after publishing the manifest; catalog replay retries
//! deferred `RelReverse` declarations). Each case is paired with an arm that does the
//! same user-visible work without that path, or with a size sweep whose slope isolates
//! the per-commit constant, so a number can be attributed rather than merely quoted.
//!
//! Effect proofs run **outside** the timer (`prove_*`): the manifest must reference only
//! files that exist, no orphaned segment may survive a durable save, chained aliases must
//! reopen with identical endpoints, AEAD must reject tampering, and the quorum barrier
//! must report both commit and timeout. A benchmark that cannot prove its path was taken
//! is not evidence.
//!
//! Run: `cargo bench --bench durability -- --profile quick`, or as an airbug experiment:
//! `cargo airbug-bench bench --target lin/durability -o <dir> --repetitions 6 -- --profile quick`
//! (effect proofs run before the harness; set `LIN_SKIP_DURABILITY_PROOF=1` to skip them).

use std::hint::black_box;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use airbug_bench::{BatchPolicy, DropPolicy, Suite};
use lin::persist::wal_crypto::decrypt_wal_frame_payload;
use lin::persist::{
    WAL_CHAIN_GENESIS, WalEncryptionConfig, encode_v7_chained_frame, seal_wal_frame_slice_if_needed,
};
use lin::{Cell, Db, LsmFtsIndex, ReplicationQuorum, Row, ShipWalHub};

/// One L0 run per flush; the suite compacts this tier.
const LSM_RUNS: usize = 8;
const LSM_DOCS_PER_RUN: usize = 16;

/// A batch of one operation: microsecond cases stay dominated by the work, not by a
/// buffered batch of 64 live fixtures (each LSM fixture holds mmap segments and files).
fn single() -> BatchPolicy {
    BatchPolicy::Iterations(NonZeroU64::new(1).expect("1"))
}

/// Self-cleaning scratch directory; `Drop` runs outside the timer for excluded inputs.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "lin-bench-{label}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ============================================================================
// LSM-FTS manifest commits
// ============================================================================

fn lsm_fields() -> Vec<String> {
    vec!["title".into(), "body".into()]
}

fn open_lsm(dir: &TempDir) -> LsmFtsIndex {
    LsmFtsIndex::open(dir.path(), "docs", lsm_fields())
        .expect("open lsm index")
        // Keep flushes from scheduling background compaction; every case drives the
        // tier it measures explicitly.
        .with_max_runs_per_level(4096)
}

fn lsm_rows(run: usize, n: usize) -> Vec<Row> {
    (0..n)
        .map(|i| {
            let mut row = Row::new();
            row.insert("title", Cell::from(format!("run {run} doc {i}")));
            row.insert(
                "body",
                Cell::from(format!(
                    "quorum durable manifest token run{run}tok{i} storage engine segment"
                )),
            );
            row
        })
        .collect()
}

/// Build a sealed index directory with `LSM_RUNS` L0 runs, then close it.
fn sealed_lsm_dir(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    let idx = open_lsm(&dir);
    for run in 0..LSM_RUNS {
        idx.flush_run(&lsm_rows(run, LSM_DOCS_PER_RUN))
            .expect("seed flush");
    }
    idx.wait_for_compaction().expect("settle compaction");
    drop(idx);
    dir
}

fn manifest_stems(dir: &Path) -> (Vec<String>, usize) {
    let fts_dir = dir.join("fts");
    let mut manifest = None;
    let mut segments = 0usize;
    let mut tmp_files = 0usize;
    for entry in std::fs::read_dir(&fts_dir).expect("read fts dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with("_lsm_manifest.json") {
            assert!(
                manifest.is_none(),
                "more than one manifest in {}",
                fts_dir.display()
            );
            manifest = Some(entry.path());
        } else if name.ends_with(".json.tmp") {
            tmp_files += 1;
        } else if name.ends_with(".seg") {
            segments += 1;
        }
    }
    assert_eq!(tmp_files, 0, "a manifest temp file was left behind");
    let path = manifest.expect("no LSM manifest was published");
    let bytes = std::fs::read(&path).expect("read manifest");
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("parse manifest");
    let stems: Vec<String> = json["runs"]
        .as_array()
        .expect("manifest runs")
        .iter()
        .map(|r| r["seg_stem"].as_str().expect("seg_stem").to_owned())
        .collect();
    (stems, segments)
}

/// The manifest may only name files that exist, and a durable save must not leave
/// both a published segment and a victim that nothing references.
fn prove_lsm() {
    let dir = TempDir::new("lsm-proof");
    let idx = open_lsm(&dir);
    for run in 0..LSM_RUNS {
        idx.flush_run(&lsm_rows(run, LSM_DOCS_PER_RUN))
            .expect("flush");
    }
    idx.wait_for_compaction().expect("settle compaction");
    assert_eq!(idx.run_count(), LSM_RUNS, "one L0 run per flush");

    let merged = idx.compact_tier(0).expect("compact L0");
    assert_eq!(merged, LSM_RUNS, "compaction must consume every L0 victim");
    assert_eq!(
        idx.runs_at_level(0),
        0,
        "tier 0 must be empty after compaction"
    );
    assert_eq!(idx.run_count(), 1, "eight runs must merge into one");

    let (stems, segment_files) = manifest_stems(dir.path());
    assert_eq!(
        stems.len(),
        1,
        "the published manifest references one segment"
    );
    assert_eq!(
        segment_files,
        stems.len(),
        "every .seg file must be referenced by the manifest (no retired victim survived)"
    );
    for stem in &stems {
        let fts_dir = dir.path().join("fts");
        assert!(
            fts_dir.join(format!("{stem}.seg")).exists(),
            "manifest references missing segment {stem}"
        );
        assert!(
            fts_dir.join(format!("{stem}.seg.bak")).exists(),
            "manifest references a segment without its redundant copy {stem}"
        );
    }

    let hits = idx.search_bm25f("quorum", 1000).expect("search");
    assert_eq!(
        hits.len(),
        LSM_RUNS * LSM_DOCS_PER_RUN,
        "every merged document must be searchable"
    );
    assert_eq!(
        idx.search_bm25f("run3tok7", 10)
            .expect("unique token")
            .len(),
        1,
        "the merged segment must keep per-run terms"
    );
    drop(idx);

    // Recovery reads the manifest: the compacted tier must survive a reopen.
    let reopened = LsmFtsIndex::open(dir.path(), "docs", lsm_fields()).expect("reopen");
    assert_eq!(
        reopened.run_count(),
        1,
        "reopen must restore the compacted tier"
    );
    assert_eq!(
        reopened
            .search_bm25f("quorum", 1000)
            .expect("reopen search")
            .len(),
        LSM_RUNS * LSM_DOCS_PER_RUN
    );
    eprintln!(
        "durability bench: LSM manifest referenced only existing segments, victims retired, \
         compacted tier reopened"
    );
}

// ============================================================================
// Catalog replay: chained `reverse` aliases
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum AliasShape {
    Flat,
    Chain,
}

fn alias_name(i: usize) -> String {
    format!("a{i:02}")
}

/// `Flat`: every alias reverses one base relation. `Chain`: `a00 = reverse a01`,
/// `a01 = reverse a02`, …, `a31 = reverse zzz`; declarations are issued in dependency
/// order but replay applies them in lexical order, so every pass can resolve at most
/// one alias.
fn alias_fixture(shape: AliasShape, depth: usize, label: &str) -> TempDir {
    let dir = TempDir::new(label);
    let mut db = Db::open(dir.path()).expect("open");
    db.run("col sources { id: text }\ncol targets { id: text }")
        .expect("collections");
    db.run("rel zzz: sources -> targets").expect("base rel");
    match shape {
        AliasShape::Flat => {
            for i in 0..depth {
                db.run(&format!("rel {} = reverse zzz", alias_name(i)))
                    .expect("flat alias");
            }
        }
        AliasShape::Chain => {
            for i in (0..depth).rev() {
                let base = if i + 1 == depth {
                    "zzz".to_owned()
                } else {
                    alias_name(i + 1)
                };
                db.run(&format!("rel {} = reverse {base}", alias_name(i)))
                    .expect("chained alias");
            }
        }
    }
    db.checkpoint().expect("checkpoint");
    db.close().expect("close");
    dir
}

fn expected_endpoints(
    shape: AliasShape,
    depth: usize,
) -> Vec<(String, Option<String>, String, String)> {
    (0..depth)
        .map(|i| {
            let (reverse_of, steps) = match shape {
                AliasShape::Flat => ("zzz".to_owned(), 1usize),
                AliasShape::Chain => {
                    let base = if i + 1 == depth {
                        "zzz".to_owned()
                    } else {
                        alias_name(i + 1)
                    };
                    (base, depth - i)
                }
            };
            // Reversing the base flips endpoints; each additional link flips again.
            let (from, to) = if steps % 2 == 1 {
                ("targets", "sources")
            } else {
                ("sources", "targets")
            };
            (
                alias_name(i),
                Some(reverse_of),
                from.to_owned(),
                to.to_owned(),
            )
        })
        .collect()
}

fn assert_alias_catalog(db: &Db, shape: AliasShape, depth: usize) {
    for (name, reverse_of, from, to) in expected_endpoints(shape, depth) {
        let rel = db
            .catalog
            .rel(&name)
            .unwrap_or_else(|| panic!("missing rel {name}"));
        assert_eq!(
            rel.reverse_of.as_deref(),
            reverse_of.as_deref(),
            "{name} base"
        );
        assert_eq!(rel.from_col.as_deref(), Some(from.as_str()), "{name} from");
        assert_eq!(rel.to_col.as_deref(), Some(to.as_str()), "{name} to");
    }
}

fn prove_aliases() {
    for (shape, depth, label) in [
        (AliasShape::Flat, 32, "flat"),
        (AliasShape::Chain, 3, "chain3"),
        (AliasShape::Chain, 32, "chain32"),
        (AliasShape::Chain, 64, "chain64"),
    ] {
        let dir = alias_fixture(shape, depth, "alias-proof");
        let db = Db::open(dir.path()).expect("reopen catalog");
        assert_alias_catalog(&db, shape, depth);
        drop(db);
        eprintln!("durability bench: {label} alias replay reproduced {depth} relations");
    }
}

// ============================================================================
// WAL AEAD frames
// ============================================================================

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect()
}

fn aead_key(seed: u8) -> [u8; 32] {
    [seed; 32]
}

fn seal_frame(cfg: &WalEncryptionConfig, payload: &[u8]) -> Vec<u8> {
    let (frame, _) = encode_v7_chained_frame(2, 1, WAL_CHAIN_GENESIS, payload)
        .expect("encode plaintext v7 frame");
    seal_wal_frame_slice_if_needed(cfg, &frame)
        .expect("seal frame")
        .expect("plaintext frame must be sealed")
}

fn prove_aead() {
    let cfg = WalEncryptionConfig::new(1, aead_key(0x5A));
    let body = payload(4096);
    let sealed = seal_frame(&cfg, &body);
    assert_eq!(&sealed[0..4], lin::persist::LOG_MAGIC_ENCRYPTED);
    let (key_id, codec, inner) =
        decrypt_wal_frame_payload(&sealed[8..], Some(&cfg)).expect("authenticated open");
    assert_eq!(key_id, 1);
    assert_eq!(codec, 2);
    assert_eq!(inner, body, "AEAD roundtrip must preserve the payload");

    // A single flipped ciphertext bit must fail authentication, not decrypt garbage.
    let mut tampered = sealed.clone();
    let bit = tampered.len() / 2;
    tampered[bit] ^= 0x01;
    assert!(
        decrypt_wal_frame_payload(&tampered[8..], Some(&cfg)).is_err(),
        "tampered AEAD frame must be rejected"
    );

    // Rotation keeps historical frames readable through the retained key.
    let mut rotated = cfg.clone();
    rotated.rotate_key(2, aead_key(0x77));
    decrypt_wal_frame_payload(&sealed[8..], Some(&rotated)).expect("historical key must open");
    assert!(
        decrypt_wal_frame_payload(
            &sealed[8..],
            Some(&WalEncryptionConfig::new(2, aead_key(0x77)))
        )
        .is_err(),
        "a keyring without the historical key must not open the frame"
    );
    eprintln!("durability bench: AEAD roundtrip, tamper rejection and rotation proven");
}

// ============================================================================
// Quorum coordinator (in-memory; no transport)
// ============================================================================

const QUORUM_GEN: u64 = 1_000;

fn acks(hub: &ShipWalHub, n: usize) {
    for i in 0..n {
        hub.record_ack(&format!("replica-{i}"), QUORUM_GEN);
    }
}

fn prove_quorum() {
    let hub = ShipWalHub::new();
    hub.notify_commit(QUORUM_GEN);
    acks(&hub, 5);
    assert_eq!(hub.count_acked_replicas(QUORUM_GEN), 5);
    let acks = hub
        .wait_for_quorum(
            QUORUM_GEN,
            ReplicationQuorum::new(3, Duration::from_secs(5)),
        )
        .expect("3-of-5 must commit");
    assert!(acks >= 3, "3-of-5 must report at least 3 acks, got {acks}");
    let err = hub
        .wait_for_quorum(
            QUORUM_GEN,
            ReplicationQuorum::new(6, Duration::from_millis(40)),
        )
        .expect_err("6-of-5 must time out");
    assert_eq!(err.code(), lin::error::ErrorCode::DeadlineExceeded);
    eprintln!("durability bench: quorum commit and deadline proven");
}

/// Directory-sync primitives behind the manifest commit, measured with the same airbug
/// harness as the product path. macOS-only: `F_FULLFSYNC`/`F_BARRIERFSYNC` are Darwin
/// `fcntl`s, and this is where the commit cost is paid.
#[cfg(target_vendor = "apple")]
mod dir_sync {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::io::AsRawFd;

    use super::*;

    const F_FULLFSYNC: libc::c_int = 51;
    const F_BARRIERFSYNC: libc::c_int = 85;

    /// A directory with one pending rename — the state a manifest commit syncs.
    pub(super) struct Pending {
        _dir: TempDir,
        handle: File,
    }

    fn pending() -> Pending {
        let dir = TempDir::new("sync");
        let path = dir.path().join("entry");
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .expect("create pending entry");
            file.write_all(&[0x5A; 4096]).expect("write pending entry");
            assert_eq!(
                unsafe { libc::fcntl(file.as_raw_fd(), F_BARRIERFSYNC) },
                0,
                "file barrier before rename"
            );
        }
        std::fs::rename(&path, dir.path().join("entry.renamed")).expect("pending rename");
        let handle = File::open(dir.path()).expect("open directory");
        Pending { _dir: dir, handle }
    }

    fn sync_all(case: &Pending) -> i32 {
        match case.handle.sync_all() {
            Ok(()) => 0,
            Err(err) => err.raw_os_error().unwrap_or(-1),
        }
    }
    fn raw_fsync(case: &Pending) -> i32 {
        unsafe { libc::fsync(case.handle.as_raw_fd()) }
    }
    fn full_fsync(case: &Pending) -> i32 {
        unsafe { libc::fcntl(case.handle.as_raw_fd(), F_FULLFSYNC) }
    }
    fn barrier_fsync(case: &Pending) -> i32 {
        unsafe { libc::fcntl(case.handle.as_raw_fd(), F_BARRIERFSYNC) }
    }

    pub(super) fn register(suite: &mut Suite<'static>) {
        let arms: [(&str, fn(&Pending) -> i32); 4] = [
            ("sync/dir_sync_all", sync_all),
            ("sync/dir_raw_fsync", raw_fsync),
            ("sync/dir_fcntl_fullfsync", full_fsync),
            ("sync/dir_fcntl_barrierfsync", barrier_fsync),
        ];
        for (name, op) in arms {
            suite
                .bench_batched_ref(
                    name,
                    pending,
                    move |case| black_box(op(case)),
                    DropPolicy::OutsideTiming,
                    single(),
                )
                .tag("durability")
                .tag("sync")
                .parameter("platform", "apple");
        }
    }

    pub(super) fn prove() {
        for (name, op) in [
            ("sync_all", sync_all as fn(&Pending) -> i32),
            ("raw fsync", raw_fsync),
            ("F_FULLFSYNC", full_fsync),
            ("F_BARRIERFSYNC", barrier_fsync),
        ] {
            let case = pending();
            assert_eq!(op(&case), 0, "{name} must succeed on a pending directory");
        }
        eprintln!("durability bench: all four directory sync variants succeed on a pending rename");
    }
}

// ============================================================================
// Suite
// ============================================================================

fn build_suite() -> Suite<'static> {
    let mut suite = Suite::new("durability");

    // --- LSM-FTS manifest commits -------------------------------------------------
    // Size sweep: the per-commit constant (two directory syncs + rename) is the gap
    // between the 1-doc and 128-doc flush, while segment building scales with docs.
    for docs in [1usize, LSM_DOCS_PER_RUN, LSM_RUNS * LSM_DOCS_PER_RUN] {
        suite
            .bench_batched_ref(
                &format!("lsm_manifest/flush_{docs}_docs"),
                move || {
                    let dir = TempDir::new("lsm-flush");
                    let idx = open_lsm(&dir);
                    (dir, idx, lsm_rows(0, docs))
                },
                |(_, idx, rows)| black_box(idx.flush_run(rows).expect("flush").1),
                DropPolicy::OutsideTiming,
                single(),
            )
            .tag("durability")
            .tag("lsm")
            .parameter("docs", docs)
            .work_units("docs", docs as u64);
    }

    suite
        .bench_batched_ref(
            "lsm_manifest/compact_l0_8_runs",
            || {
                let dir = TempDir::new("lsm-compact");
                let idx = open_lsm(&dir);
                for run in 0..LSM_RUNS {
                    idx.flush_run(&lsm_rows(run, LSM_DOCS_PER_RUN))
                        .expect("seed flush");
                }
                idx.wait_for_compaction().expect("settle compaction");
                (dir, idx)
            },
            |(_, idx)| black_box(idx.compact_tier(0).expect("compact L0")),
            DropPolicy::OutsideTiming,
            single(),
        )
        .tag("durability")
        .tag("lsm")
        .parameter("runs", LSM_RUNS)
        .parameter("docs_per_run", LSM_DOCS_PER_RUN);

    suite
        .bench_batched(
            "lsm_manifest/reopen_8_runs",
            || sealed_lsm_dir("lsm-reopen"),
            |dir| {
                let idx =
                    LsmFtsIndex::open(dir.path(), "docs", lsm_fields()).expect("reopen index");
                let hits = idx.search_bm25f("quorum", 1000).expect("search").len();
                (hits, idx, dir)
            },
            DropPolicy::OutsideTiming,
            single(),
        )
        .tag("durability")
        .tag("lsm")
        .parameter("runs", LSM_RUNS)
        .parameter("docs", LSM_RUNS * LSM_DOCS_PER_RUN);

    // --- Catalog replay -----------------------------------------------------------
    for (shape, depth, label) in [
        (AliasShape::Flat, 32, "flat_32"),
        (AliasShape::Chain, 8, "chain_8"),
        (AliasShape::Chain, 32, "chain_32"),
        (AliasShape::Chain, 64, "chain_64"),
    ] {
        suite
            .bench_batched(
                &format!("reverse_alias/open_{label}"),
                move || alias_fixture(shape, depth, "alias-open"),
                |dir| {
                    let db = Db::open(dir.path()).expect("open db");
                    (db, dir)
                },
                DropPolicy::OutsideTiming,
                single(),
            )
            .tag("durability")
            .tag("catalog")
            .parameter("aliases", depth)
            .parameter("shape", label);
    }

    // --- WAL AEAD frames ----------------------------------------------------------
    let aead_cfg = WalEncryptionConfig::new(1, aead_key(0x5A));

    // Plain chained-frame encode as the paired reference for the AEAD seal (4 KiB).
    let plain_encode = payload(4096);
    suite
        .bench("wal_frame/plain_encode_4kb", move || {
            black_box(
                encode_v7_chained_frame(2, 1, WAL_CHAIN_GENESIS, black_box(&plain_encode))
                    .expect("encode")
                    .0
                    .len(),
            )
        })
        .tag("durability")
        .tag("wal");

    for (label, size) in [("4kb", 4096usize), ("64kb", 64 * 1024)] {
        let body = payload(size);
        let sealed = seal_frame(&aead_cfg, &body);

        let seal_cfg = aead_cfg.clone();
        let seal_body = body.clone();
        suite
            .bench(&format!("wal_frame/aead_seal_{label}"), move || {
                let (frame, _) =
                    encode_v7_chained_frame(2, 1, WAL_CHAIN_GENESIS, &seal_body).expect("encode");
                black_box(
                    seal_wal_frame_slice_if_needed(&seal_cfg, &frame)
                        .expect("seal")
                        .expect("sealed")
                        .len(),
                )
            })
            .tag("durability")
            .tag("wal")
            .parameter("bytes", size)
            .work_units("bytes", size as u64);

        let open_cfg = aead_cfg.clone();
        let open_frame = sealed.clone();
        suite
            .bench(&format!("wal_frame/aead_open_{label}"), move || {
                let (_, _, inner) =
                    decrypt_wal_frame_payload(&open_frame[8..], Some(&open_cfg)).expect("open");
                black_box(inner.len())
            })
            .tag("durability")
            .tag("wal")
            .parameter("bytes", size)
            .work_units("bytes", size as u64);
    }

    // --- Quorum coordinator -------------------------------------------------------
    let hub = ShipWalHub::new();
    hub.notify_commit(QUORUM_GEN);
    acks(&hub, 5);
    let ids: Vec<String> = (0..5).map(|i| format!("replica-{i}")).collect();

    let ack_hub = std::sync::Arc::clone(&hub);
    let ack_ids = ids.clone();
    suite
        .bench("quorum/record_ack_5_of_5", move || {
            for id in &ack_ids {
                ack_hub.record_ack(id, QUORUM_GEN);
            }
            black_box(ack_hub.count_acked_replicas(QUORUM_GEN))
        })
        .tag("durability")
        .tag("quorum")
        .parameter("followers", 5)
        .work_units("acks", 5);

    let wait_hub = std::sync::Arc::clone(&hub);
    suite
        .bench("quorum/wait_satisfied_3_of_5", move || {
            black_box(
                wait_hub
                    .wait_for_quorum(
                        QUORUM_GEN,
                        ReplicationQuorum::new(3, Duration::from_secs(5)),
                    )
                    .expect("satisfied quorum"),
            )
        })
        .tag("durability")
        .tag("quorum")
        .parameter("followers", 5)
        .parameter("min_acks", 3);

    #[cfg(target_vendor = "apple")]
    dir_sync::register(&mut suite);

    suite
}

fn main() -> airbug_bench::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let informational = args.iter().any(|a| {
        matches!(a.as_str(), "--list" | "--version" | "-V") || a.starts_with("--help") || a == "-h"
    });
    let skip = std::env::var_os("LIN_SKIP_DURABILITY_PROOF").is_some();
    if !informational && !skip {
        eprintln!("durability bench: proving LSM manifest, alias replay, AEAD and quorum paths");
        prove_lsm();
        prove_aliases();
        prove_aead();
        prove_quorum();
        #[cfg(target_vendor = "apple")]
        dir_sync::prove();
        eprintln!("durability bench: every measured path was taken and its invariant holds");
    }
    // airbug-bench supplies the executable harness: --list/--filter/--tag/--samples/
    // --sample-ms/--warmup-ms/--json/--output, per-case statistics, baselines, history and
    // report.html. `cargo airbug-bench bench --target lin/durability` drives the same
    // `--json` worker protocol across independent processes.
    build_suite().main()
}
