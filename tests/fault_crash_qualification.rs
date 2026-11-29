//! Comprehensive Fault-Injection, Crash-Subprocess & Engine Qualification Suite (Wave 3A: 29 items).
//!
//! Covers:
//! - Group A (18 items):
//!   - `LIN-1705` (`D43`): Pluggable deterministic filesystem & I/O fault shim (`FaultFs`)
//!   - `LIN-1693` (`D43`): `ENOSPC` / `PartialWrite` during WAL append & tail recovery
//!   - `LIN-1694` (`D43`): `EIO` during WAL `SyncData` & durable prefix recovery
//!   - `LIN-1696` (`D43`) & `LIN-0114` (`D03`): `EMFILE` FD exhaustion across open/reopen/checkpoint
//!   - `LIN-1710` (`D43`): Group commit (`run_group`, `execute_group_sync`, `SharedDb`) sync failure
//!   - `LIN-1712` (`D43`): Checkpoint directory sync (`SyncDir`) failure & recovery
//!   - `LIN-1417` (`D36`): Follower `ENOSPC` during `bootstrap_follower` & `apply_wal`
//!   - `LIN-1707` (`D43`): Real child OS subprocess crash harness (`libc::_exit(9)`)
//!   - `LIN-1697` (`D43`): Network drop / checksum corruption mid-bootstrap
//!   - `LIN-1698` (`D43`): Network drop mid-catch-up (`pull`)
//!   - `LIN-1699` (`D43`): TLS failure on reconnect (`HandshakeFailureCategory::TlsError`)
//!   - `LIN-1700` (`D43`): Slow replica ack / stalled reader timeout & zero leaked hub slots
//!   - `LIN-1397` (`D35`): Deterministic `NetworkFaultCorpus` framing replay
//!   - `LIN-1715` (`D43`): Multi-round replication chaos matrix
//!   - `LIN-1716` (`D43`): Cross-version binary WAL/head crash fixtures (v0 JSON, v1, v2, v3/v6)
//! - Group B (11 items):
//!   - `LIN-0033` (`D01`): Deterministic seeded benchmark case-order shuffling (`--shuffle-seed`)
//!   - `LIN-0061` & `LIN-0062` (`D02`): Zero-copy `Cell::Vec` encode / single-alloc decode & exact WAL size
//!   - `LIN-0260`, `LIN-0275`, `LIN-0276` (`D07`): `shrink_buffers_to_fit`, `execute_returning`, saturating counters
//!   - `LIN-0357` (`D09`): Fallible allocation boundary helpers (`try_alloc_rows`, `try_alloc_bytes`)
//!   - `LIN-0936` (`D24`): Opt-in bounded Levenshtein fuzzy term search (`FtsIndex::search_fuzzy`)
//!   - `LIN-1111`, `LIN-1115`, `LIN-1116` (`D28`): Bounded embedder concurrency, RPC timeout & strict rollback
//!   - `LIN-1133`, `LIN-1134` (`D29`): GPU `map_async` failure & cancellation `GpuReadbackGuard` cleanup

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell as TlCell;
#[cfg(feature = "embed-ollama")]
use std::io::Read;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use lin::embed::{Embedder, HashingEmbedder, SafeEmbedderWrapper};
use lin::error::ErrorCode;
use lin::fts::{FuzzySearchConfig, bounded_levenshtein};
use lin::persist::{
    FaultErrorKind, FaultFs, FaultOp, FaultRule, LogRecord, OpenConfig, OpenMemOpts, Pack,
    decode_vec_cell_single_alloc, encode_row_wal_presized, encode_vec_cell_zero_copy,
    exact_row_wal_encoded_size, for_each_wal_frame, read_head, write_head,
};
use lin::store::value::row_pool_stats;
use lin::ship::{
    BootstrapStreamFault, HandshakeFailureCategory, LiveServeOpts, NetworkFaultCorpus, PullOpts,
    ReplicationChaosConfig, ServeOpts, ShipStreamFault, ShipWalHub, TlsClient, TlsServer,
    bootstrap_follower_over_tcp, pull, pull_with, pull_with_timeout, run_replication_chaos_matrix,
    serve_bootstrap_one_faulty, serve_dir_live_with_timeout, serve_one, serve_one_opts,
    serve_wal_one_faulty,
};
use lin::{Cell, Db, Error, InlineStr, Row, SharedDb, try_alloc_bytes, try_alloc_rows};

// ---------------------------------------------------------------------------
// Thread-local Counting Global Allocator for Zero-Realloc / Single-Alloc Proofs
// ---------------------------------------------------------------------------

struct ThreadCountingAlloc;

thread_local! {
    static TRACK_ALLOCS: TlCell<bool> = const { TlCell::new(false) };
    static THREAD_ALLOC_COUNT: TlCell<usize> = const { TlCell::new(0) };
    static THREAD_REALLOC_COUNT: TlCell<usize> = const { TlCell::new(0) };
}

unsafe impl GlobalAlloc for ThreadCountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = TRACK_ALLOCS.try_with(|tracking| {
            if tracking.get() {
                let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get() + 1));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = TRACK_ALLOCS.try_with(|tracking| {
            if tracking.get() {
                let _ = THREAD_REALLOC_COUNT.try_with(|c| c.set(c.get() + 1));
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: ThreadCountingAlloc = ThreadCountingAlloc;

fn measure_thread_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    TRACK_ALLOCS.with(|t| t.set(true));
    THREAD_ALLOC_COUNT.with(|c| c.set(0));
    THREAD_REALLOC_COUNT.with(|c| c.set(0));
    let out = f();
    TRACK_ALLOCS.with(|t| t.set(false));
    let allocs = THREAD_ALLOC_COUNT.with(|c| c.get());
    let reallocs = THREAD_REALLOC_COUNT.with(|c| c.get());
    (out, allocs, reallocs)
}

// ---------------------------------------------------------------------------
// Shared Test Helpers & Independent State Oracle Verifier (`G-VERIFY`)
// ---------------------------------------------------------------------------

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "lin-qual-{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn count_process_open_fds() -> Option<usize> {
    #[cfg(target_os = "macos")]
    {
        std::fs::read_dir("/dev/fd")
            .ok()
            .map(|entries| entries.count())
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc/self/fd")
            .ok()
            .map(|entries| entries.count())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Assert 100% row, secondary index, FTS lexical search, and vector search parity
/// between `actual` and an independent `oracle` `Db` (`G-VERIFY`).
fn assert_db_matches_oracle(actual: &mut Db, oracle: &mut Db, lex_term: &str, vec_query: &str) {
    let actual_rows = actual.run("docs | sort id | take all").unwrap().into_rows();
    let oracle_rows = oracle.run("docs | sort id | take all").unwrap().into_rows();
    assert_eq!(
        actual_rows,
        oracle_rows,
        "full docs row parity mismatch (actual={}, oracle={})",
        actual_rows.len(),
        oracle_rows.len()
    );

    for wing in ["rag", "sys"] {
        let q = format!(r#"docs | wing == "{wing}" | sort id | {{ id, title }} | take all"#);
        assert_eq!(
            actual.run(&q).unwrap().into_rows(),
            oracle.run(&q).unwrap().into_rows(),
            "secondary index parity mismatch for wing={wing}"
        );
    }

    let lex_q = format!(r#"docs | search lex "{lex_term}" | sort id | {{ id }} | take 50"#);
    assert_eq!(
        actual.run(&lex_q).unwrap().into_rows(),
        oracle.run(&lex_q).unwrap().into_rows(),
        "FTS lexical search parity mismatch for term={lex_term}"
    );

    let vec_q = format!(r#"docs | search vec "{vec_query}" | {{ id }} | take 10"#);
    assert_eq!(
        actual.run(&vec_q).unwrap().into_rows(),
        oracle.run(&vec_q).unwrap().into_rows(),
        "vector search parity mismatch for query={vec_query}"
    );
}

// ===========================================================================
// 1. `LIN-1705` (`D43`): Pluggable Deterministic FS Shim (`FaultFs`)
// ===========================================================================

#[test]
fn qual_lin_1705_pluggable_fault_fs_shim() {
    // Fast-path invariant: when no FaultFs is attached anywhere in this thread/scope,
    // verify FaultFs rules, quotas, FD leases, and operation log deterministically.
    assert_eq!(std::mem::size_of::<Cell>(), 24, "Cell size must remain 24B");

    let tmp = TempTestDir::new("lin1705");
    let db_dir = tmp.path().join("db");

    let fs = FaultFs::new();
    assert_eq!(fs.open_fds(), 0);
    assert_eq!(fs.disk_quota_bytes(), None);
    assert_eq!(fs.fd_quota(), None);

    // Attach FaultFs via OpenConfig and verify Open/Append/SyncData/SyncDir/Write/Rename logging.
    let mut oracle = Db::empty().with_embedder(Arc::new(HashingEmbedder::new("h/16", 16)));
    oracle.run("index docs [wing]").unwrap();

    let _dir_guard = FaultFs::attach_dir(&db_dir, &fs);
    assert!(lin::persist::fault_fs::has_active_fault_fs());

    let cfg = OpenConfig::default().with_fault_fs(Arc::clone(&fs));
    let mut db = Db::open_with(&db_dir, cfg.clone())
        .unwrap()
        .with_embedder(Arc::new(HashingEmbedder::new("h/16", 16)));
    db.run("index docs [wing]").unwrap();

    for i in 0..4 {
        let stmt = format!(
            r#"insert docs {{ id: "d{i}", uri: "u://{i}", wing: "rag", title: "Doc {i}", body: "shimbody alpha {i}" }}"#
        );
        db.run(&stmt).unwrap();
        oracle.run(&stmt).unwrap();
    }
    db.checkpoint().unwrap();

    let log = fs.operation_log();
    assert!(
        log.iter().any(|e| e.op == FaultOp::Open),
        "expected Open in operation log: {log:?}"
    );
    assert!(
        log.iter().any(|e| e.op == FaultOp::Append && e.bytes > 0),
        "expected Append with >0 bytes in operation log"
    );
    assert!(
        log.iter().any(|e| e.op == FaultOp::SyncData),
        "expected SyncData in operation log"
    );
    assert!(
        log.iter().any(|e| e.op == FaultOp::Write),
        "expected Write in operation log during checkpoint"
    );
    assert!(
        log.iter().any(|e| e.op == FaultOp::Rename),
        "expected Rename in operation log during checkpoint"
    );
    assert!(
        log.iter().any(|e| e.op == FaultOp::SyncDir),
        "expected SyncDir in operation log during checkpoint"
    );
    assert!(fs.disk_used_bytes() > 0);
    assert!(fs.peak_open_fds() >= 1);

    drop(db);
    assert_eq!(fs.open_fds(), 0, "all FD leases must release on Db drop");

    // Reopen logs `FaultOp::Reopen` and matches independent oracle.
    let mut reopened = Db::open_with(&db_dir, cfg.clone())
        .unwrap()
        .with_embedder(Arc::new(HashingEmbedder::new("h/16", 16)));
    assert!(
        fs.operation_log().iter().any(|e| e.op == FaultOp::Reopen),
        "expected Reopen in operation log"
    );
    assert_db_matches_oracle(&mut reopened, &mut oracle, "shimbody", "shimbody alpha");
}

// ===========================================================================
// 2. `LIN-1693` (`D43`): Inject `ENOSPC` & `PartialWrite` During WAL Append
// ===========================================================================

#[test]
fn qual_lin_1693_wal_append_enospc_and_partial_write() {
    let tmp = TempTestDir::new("lin1693");
    let db_dir = tmp.path().join("db");
    let fs = FaultFs::new();
    let _guard = FaultFs::attach_dir(&db_dir, &fs);

    let emb = Arc::new(HashingEmbedder::new("h/16", 16));
    let mut oracle = Db::empty().with_embedder(emb.clone());
    oracle.run("index docs [wing]").unwrap();

    let cfg = OpenConfig::default().with_fault_fs(Arc::clone(&fs));
    let mut db = Db::open_with(&db_dir, cfg.clone())
        .unwrap()
        .with_embedder(emb.clone());
    db.run("index docs [wing]").unwrap();

    for i in 0..3 {
        let s = format!(
            r#"insert docs {{ id: "ok-{i}", uri: "ok://{i}", wing: "rag", title: "OK {i}", body: "enospcprobe item {i}" }}"#
        );
        db.run(&s).unwrap();
        oracle.run(&s).unwrap();
    }
    let durable_gen = db.r#gen();

    // Case A: Inject `ENOSPC` via FaultRule on `Append`.
    fs.add_rule(FaultRule::once(FaultOp::Append, FaultErrorKind::Enospc));
    let err = db
        .run(r#"insert docs { id: "fail-1", uri: "fail://1", wing: "sys", title: "Fail 1", body: "enospcprobe fail" }"#)
        .expect_err("ENOSPC rule must fail WAL append");
    assert_eq!(err.code(), ErrorCode::Io);
    assert!(err.message.contains("ENOSPC"), "unexpected error: {err}");
    assert_eq!(db.r#gen(), durable_gen);

    // Case B: Inject `ENOSPC` via strict disk byte quota.
    let used_now = fs.disk_used_bytes();
    fs.set_disk_quota_bytes(Some(used_now + 4));
    let err_q = db
        .run(r#"insert docs { id: "fail-2", uri: "fail://2", wing: "sys", title: "Fail 2", body: "enospcprobe quota" }"#)
        .expect_err("disk byte quota must trigger ENOSPC");
    assert_eq!(err_q.code(), ErrorCode::Io);
    fs.set_disk_quota_bytes(None);

    // Case C: Inject `PartialWrite(6)` leaving a half-written torn frame tail on disk!
    fs.add_rule(FaultRule::once(
        FaultOp::Append,
        FaultErrorKind::PartialWrite(6),
    ));
    let err_pw = db
        .run(r#"insert docs { id: "fail-3", uri: "fail://3", wing: "sys", title: "Fail 3", body: "enospcprobe partial" }"#)
        .expect_err("PartialWrite(6) must fail WAL append");
    assert_eq!(err_pw.code(), ErrorCode::Io);

    // Subsequent write on the SAME live Db instance must truncate the torn tail and succeed cleanly!
    let next_ok = r#"insert docs { id: "ok-3", uri: "ok://3", wing: "sys", title: "Recovered 3", body: "enospcprobe recovered" }"#;
    db.run(next_ok).expect("subsequent write after ENOSPC/PartialWrite must succeed");
    oracle.run(next_ok).unwrap();

    // Also inject PartialWrite(7) right before reopen to prove reopen tolerates a half-written tail!
    fs.add_rule(FaultRule::once(
        FaultOp::Append,
        FaultErrorKind::PartialWrite(7),
    ));
    assert!(
        db.run(r#"insert docs { id: "fail-4", uri: "fail://4", wing: "rag", title: "Fail 4", body: "torn" }"#)
            .is_err()
    );
    drop(db);

    let mut reopened = Db::open(&db_dir).unwrap().with_embedder(emb.clone());
    assert_db_matches_oracle(&mut reopened, &mut oracle, "enospcprobe", "enospcprobe recovered");

    // And writes after reopen continue working seamlessly.
    let post_reopen = r#"insert docs { id: "ok-4", uri: "ok://4", wing: "rag", title: "Post reopen", body: "enospcprobe post" }"#;
    reopened.run(post_reopen).unwrap();
    oracle.run(post_reopen).unwrap();
    assert_db_matches_oracle(&mut reopened, &mut oracle, "enospcprobe", "enospcprobe post");
}

// ===========================================================================
// 3. `LIN-1694` (`D43`): Inject `EIO` During WAL `SyncData`
// ===========================================================================

#[test]
fn qual_lin_1694_wal_sync_eio_durability() {
    let tmp = TempTestDir::new("lin1694");
    let db_dir = tmp.path().join("db");
    let fs = FaultFs::new();
    let _guard = FaultFs::attach_dir(&db_dir, &fs);

    let emb = Arc::new(HashingEmbedder::new("h/16", 16));
    let mut oracle = Db::empty().with_embedder(emb.clone());
    oracle.run("index docs [wing]").unwrap();

    let cfg = OpenConfig::default().with_fault_fs(Arc::clone(&fs));
    let mut db = Db::open_with(&db_dir, cfg.clone())
        .unwrap()
        .with_embedder(emb.clone());
    db.run("index docs [wing]").unwrap();

    for i in 0..3 {
        let s = format!(
            r#"insert docs {{ id: "s-{i}", uri: "s://{i}", wing: "rag", title: "Synced {i}", body: "eioprobe durable {i}" }}"#
        );
        db.run(&s).unwrap();
        oracle.run(&s).unwrap();
    }
    let durable_gen = db.r#gen();

    // Inject EIO on WAL `SyncData` during auto-commit `db.run(...)`.
    fs.add_rule(FaultRule::once(FaultOp::SyncData, FaultErrorKind::Eio));
    let err = db
        .run(r#"insert docs { id: "ghost-1", uri: "s://ghost1", wing: "sys", title: "Ghost", body: "eioprobe ghost" }"#)
        .expect_err("WAL SyncData EIO must return Err and never falsely acknowledge durability");
    assert_eq!(err.code(), ErrorCode::Io);
    assert!(err.message.contains("EIO"), "unexpected error: {err}");
    assert_eq!(db.r#gen(), durable_gen);

    // Inject EIO on WAL `SyncData` during explicit `Transaction::commit()`.
    fs.add_rule(FaultRule::once(FaultOp::SyncData, FaultErrorKind::Eio));
    {
        let mut tx = db.transaction().unwrap();
        tx.run(r#"insert docs { id: "ghost-2", uri: "s://ghost2", wing: "sys", title: "GhostTx", body: "eioprobe ghosttx" }"#)
            .unwrap();
        let tx_err = tx
            .commit()
            .expect_err("Transaction::commit must return Err on WAL SyncData EIO");
        assert_eq!(tx_err.code(), ErrorCode::Io);
    }

    // Verify in-memory live Db rolled back cleanly to oracle.
    assert_db_matches_oracle(&mut db, &mut oracle, "eioprobe", "eioprobe durable");

    // Reopen from disk and verify durable prefix matches oracle with zero ghost rows.
    drop(db);
    let mut reopened = Db::open_with(&db_dir, cfg.clone())
        .unwrap()
        .with_embedder(emb.clone());
    assert_eq!(reopened.r#gen(), durable_gen);
    assert_db_matches_oracle(&mut reopened, &mut oracle, "eioprobe", "eioprobe durable");

    // Once fault clears, subsequent writes commit and persist cleanly.
    let s_after = r#"insert docs { id: "s-3", uri: "s://3", wing: "sys", title: "After EIO", body: "eioprobe after" }"#;
    reopened.run(s_after).unwrap();
    oracle.run(s_after).unwrap();
    drop(reopened);

    let mut reopened2 = Db::open(&db_dir).unwrap().with_embedder(emb);
    assert_db_matches_oracle(&mut reopened2, &mut oracle, "eioprobe", "eioprobe after");
}

// ===========================================================================
// 4. `LIN-1696` (`D43`) & `LIN-0114` (`D03`): `EMFILE` FD Exhaustion
// ===========================================================================

#[test]
fn qual_lin_1696_0114_emfile_fd_exhaustion() {
    let is_isolated_fd_subproc = std::env::var("LIN_FD_LEAK_SUBPROCESS").as_deref() == Ok("1");
    let tmp = TempTestDir::new("lin1696");
    let fresh_dir = tmp.path().join("fresh");
    let existing_dir = tmp.path().join("existing");

    // Seed an existing durable DB with snapshot + WAL tail.
    let mut oracle = Db::empty();
    {
        let mut seed_db = Db::open(&existing_dir).unwrap();
        for i in 0..3 {
            let s = format!(
                r#"insert docs {{ id: "fd-{i}", uri: "fd://{i}", wing: "rag", title: "FD {i}", body: "fdprobe {i}" }}"#
            );
            seed_db.run(&s).unwrap();
            oracle.run(&s).unwrap();
        }
        seed_db.checkpoint().unwrap();
        let tail = r#"insert docs { id: "fd-3", uri: "fd://3", wing: "sys", title: "FD 3", body: "fdprobe 3" }"#;
        seed_db.run(tail).unwrap();
        oracle.run(tail).unwrap();
    }

    let fs = FaultFs::new();
    let _g1 = FaultFs::attach_dir(&fresh_dir, &fs);
    let _g2 = FaultFs::attach_dir(&existing_dir, &fs);
    let cfg = OpenConfig::default().with_fault_fs(Arc::clone(&fs));

    let baseline_os_fds = count_process_open_fds();

    // 1. EMFILE during initial WAL open (`FaultOp::Open`)
    fs.set_fd_quota(Some(0));
    for _ in 0..10 {
        let res = Db::open_with(&fresh_dir, cfg.clone());
        assert!(res.is_err(), "fd_quota=0 must fail initial Db::open_with");
        let err = res.err().unwrap();
        assert_eq!(err.code(), ErrorCode::Io);
        assert!(err.message.contains("EMFILE"), "expected EMFILE: {err}");
        assert_eq!(fs.open_fds(), 0, "failed open must leak 0 FaultFs FD leases");
    }

    // 2. EMFILE after writer lock acquired (`fd_quota = 1` allows `.lock` open, fails `log` open!)
    fs.set_fd_quota(Some(1));
    for _ in 0..10 {
        let res = Db::open_with(&fresh_dir, cfg.clone());
        assert!(res.is_err(), "fd_quota=1 must fail WAL log open after lock");
        assert_eq!(
            fs.open_fds(),
            0,
            "lock FD lease must be dropped cleanly when log open fails with EMFILE"
        );
    }

    // 3. EMFILE during reopen of existing DB (`FaultOp::Reopen` on snapshot / WAL)
    fs.set_fd_quota(None);
    fs.add_rule(FaultRule::always(FaultOp::Reopen, FaultErrorKind::Emfile));
    for _ in 0..10 {
        let res = Db::open_with(&existing_dir, cfg.clone());
        assert!(res.is_err(), "EMFILE on Reopen must fail Db::open_with");
        assert_eq!(res.err().unwrap().code(), ErrorCode::Io);
        assert_eq!(fs.open_fds(), 0);

        let r_ro = Db::open_read(&existing_dir);
        assert!(r_ro.is_err(), "EMFILE on Reopen must fail Db::open_read");
        assert_eq!(fs.open_fds(), 0);
    }
    fs.clear_rules();

    // 4. Open existing DB cleanly, then inject EMFILE during `checkpoint()` (`Open` of staged `.tmp`)
    {
        let mut db = Db::open_with(&existing_dir, cfg.clone()).unwrap();
        let active_before_ckpt = fs.open_fds();
        fs.add_rule(FaultRule::always(FaultOp::Open, FaultErrorKind::Emfile));
        for _ in 0..5 {
            let ck_err = db
                .checkpoint()
                .expect_err("EMFILE during checkpoint tmp open must return Err");
            assert!(
                ck_err.message.contains("EMFILE") || ck_err.code() == ErrorCode::Io,
                "unexpected checkpoint error: {ck_err}"
            );
            assert_eq!(
                fs.open_fds(),
                active_before_ckpt,
                "failed checkpoint must not leak FDs"
            );
        }
        fs.clear_rules();
        db.checkpoint().expect("checkpoint must succeed once EMFILE clears");
    }
    assert_eq!(fs.open_fds(), 0);

    // Verify OS file descriptor count did not leak across 35+ failed open/reopen/checkpoint attempts!
    // Run the `/dev/fd` check inside a dedicated single-threaded subprocess so sibling parallel tests
    // opening TCP sockets/files cannot perturb the process-wide `/dev/fd` count.
    if is_isolated_fd_subproc {
        if let (Some(before), Some(after)) = (baseline_os_fds, count_process_open_fds()) {
            assert!(
                after <= before + 1,
                "OS file descriptor leak detected in isolated process: before={before}, after={after}"
            );
        }
        return;
    } else {
        let exe = std::env::current_exe().expect("current test exe");
        let status = std::process::Command::new(exe)
            .arg("--exact")
            .arg("qual_lin_1696_0114_emfile_fd_exhaustion")
            .arg("--test-threads=1")
            .env("LIN_FD_LEAK_SUBPROCESS", "1")
            .status()
            .expect("spawn isolated FD leak check subprocess");
        assert!(
            status.success(),
            "isolated single-threaded EMFILE OS FD leak subprocess failed: {status:?}"
        );
    }

    // Verify existing DB matches oracle 100%.
    let mut reopened = Db::open(&existing_dir).unwrap();
    assert_eq!(
        reopened.run("docs | sort id | take all").unwrap().into_rows(),
        oracle.run("docs | sort id | take all").unwrap().into_rows()
    );
}

// ===========================================================================
// 5. `LIN-1710` (`D43`): Group Commit Sync Failure (`Db` & `SharedDb`)
// ===========================================================================

#[test]
fn qual_lin_1710_group_commit_sync_failure() {
    let tmp = TempTestDir::new("lin1710");
    let db_dir = tmp.path().join("single_group");
    let shared_dir = tmp.path().join("shared_group");

    // Part A: `Db::run_group` and `Db::execute_group_sync`
    let fs = FaultFs::new();
    let _g1 = FaultFs::attach_dir(&db_dir, &fs);
    let cfg = OpenConfig::default().with_fault_fs(Arc::clone(&fs));

    let mut oracle = Db::empty();
    let mut db = Db::open_with(&db_dir, cfg.clone()).unwrap();
    db.run(r#"insert docs { id: "base-0", uri: "g://0", title: "Base 0", body: "groupbase" }"#)
        .unwrap();
    oracle
        .run(r#"insert docs { id: "base-0", uri: "g://0", title: "Base 0", body: "groupbase" }"#)
        .unwrap();

    fs.add_rule(FaultRule::once(FaultOp::SyncData, FaultErrorKind::Eio));
    let group_err = db
        .run_group(&[
            r#"insert docs { id: "g-1", uri: "g://1", title: "G1", body: "uncommitted" }"#,
            r#"insert docs { id: "g-2", uri: "g://2", title: "G2", body: "uncommitted" }"#,
        ])
        .expect_err("run_group must fail when final group SyncData returns EIO");
    assert_eq!(group_err.code(), ErrorCode::Io);

    fs.add_rule(FaultRule::once(FaultOp::SyncData, FaultErrorKind::Eio));
    let exec_group_res = db.execute_group_sync(&[
        r#"insert docs { id: "g-3", uri: "g://3", title: "G3", body: "uncommitted" }"#,
        r#"insert docs { id: "g-4", uri: "g://4", title: "G4", body: "uncommitted" }"#,
    ]);
    assert_eq!(exec_group_res.len(), 2);
    for item in &exec_group_res {
        let err = item
            .as_ref()
            .expect_err("execute_group_sync must fail every item when final SyncData returns EIO");
        assert_eq!(err.code(), ErrorCode::Io);
    }

    // Zero uncommitted rows in live Db or reopened Db!
    assert_eq!(
        db.run("docs | sort id | take all").unwrap().into_rows(),
        oracle.run("docs | sort id | take all").unwrap().into_rows()
    );
    drop(db);
    let mut reopened = Db::open(&db_dir).unwrap();
    assert_eq!(
        reopened.run("docs | sort id | take all").unwrap().into_rows(),
        oracle.run("docs | sort id | take all").unwrap().into_rows()
    );

    // Part B: Multi-threaded `SharedDb` concurrent group commit (`WalSyncGroup`)!
    let sfs = FaultFs::new();
    let _g2 = FaultFs::attach_dir(&shared_dir, &sfs);
    let shared = SharedDb::open(&shared_dir).unwrap();
    shared.set_fault_fs(Some(Arc::clone(&sfs))).unwrap();

    shared
        .execute(r#"insert docs { id: "sb-0", uri: "sg://0", title: "SB0", body: "durable" }"#)
        .unwrap();
    let mut shared_oracle = Db::empty();
    shared_oracle
        .run(r#"insert docs { id: "sb-0", uri: "sg://0", title: "SB0", body: "durable" }"#)
        .unwrap();

    // Arm persistent SyncData EIO across the concurrent wave so EVERY thread in the group
    // (whether coalesced into 1 sync batch or 2 consecutive batches) receives `Err`!
    sfs.add_rule(FaultRule::always(FaultOp::SyncData, FaultErrorKind::Eio));
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4 {
        let sh = shared.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            sh.execute(&format!(
                r#"insert docs {{ id: "leak-{tid}", uri: "sg://leak-{tid}", title: "Leak {tid}", body: "must rollback" }}"#
            ))
        }));
    }
    for h in handles {
        let res = h.join().unwrap();
        assert!(
            res.is_err(),
            "every concurrent SharedDb writer in a failed SyncData wave must receive Err"
        );
    }
    sfs.clear_rules();

    // Verify SharedDb in-memory state has ZERO leaked rows!
    let live_rows = shared.run_read("docs | sort id | take all").unwrap().into_rows();
    assert_eq!(
        live_rows,
        shared_oracle.run("docs | sort id | take all").unwrap().into_rows(),
        "SharedDb leaked uncommitted rows after group commit sync failure"
    );

    // Verify subsequent concurrent commits succeed once fault clears!
    shared
        .execute(r#"insert docs { id: "sb-1", uri: "sg://1", title: "SB1", body: "recovered" }"#)
        .unwrap();
    shared_oracle
        .run(r#"insert docs { id: "sb-1", uri: "sg://1", title: "SB1", body: "recovered" }"#)
        .unwrap();
    drop(shared);

    let mut reopened_shared = Db::open(&shared_dir).unwrap();
    assert_eq!(
        reopened_shared.run("docs | sort id | take all").unwrap().into_rows(),
        shared_oracle.run("docs | sort id | take all").unwrap().into_rows()
    );
}

// ===========================================================================
// 6. `LIN-1712` (`D43`): Failed Directory Sync (`SyncDir`) During Checkpoint
// ===========================================================================

#[test]
fn qual_lin_1712_checkpoint_dir_sync_failure() {
    let tmp = TempTestDir::new("lin1712");
    let db_dir = tmp.path().join("db");
    let fs = FaultFs::new();
    let _guard = FaultFs::attach_dir(&db_dir, &fs);

    let emb = Arc::new(HashingEmbedder::new("h/16", 16));
    let mut oracle = Db::empty().with_embedder(emb.clone());
    oracle.run("index docs [wing]").unwrap();

    let cfg = OpenConfig::default().with_fault_fs(Arc::clone(&fs));
    let mut db = Db::open_with(&db_dir, cfg.clone())
        .unwrap()
        .with_embedder(emb.clone());
    db.run("index docs [wing]").unwrap();

    for i in 0..5 {
        let s = format!(
            r#"insert docs {{ id: "ck-{i}", uri: "ck://{i}", wing: "rag", title: "CK {i}", body: "dirsyncprobe {i}" }}"#
        );
        db.run(&s).unwrap();
        oracle.run(&s).unwrap();
    }

    // Inject `DirSyncFail` on `FaultOp::SyncDir` during `checkpoint()`.
    fs.add_rule(FaultRule::always(
        FaultOp::SyncDir,
        FaultErrorKind::DirSyncFail,
    ));
    let err = db
        .checkpoint()
        .expect_err("checkpoint must report error when directory sync fails");
    assert!(
        err.message.contains("dir_sync") || err.message.contains("DirSyncFail"),
        "expected dir_sync failure report, got: {err}"
    );
    fs.clear_rules();

    // Drop and reopen immediately after failed SyncDir — must recover 100% cleanly!
    drop(db);
    let mut reopened = Db::open(&db_dir).unwrap().with_embedder(emb.clone());
    assert_db_matches_oracle(&mut reopened, &mut oracle, "dirsyncprobe", "dirsyncprobe 2");

    // Subsequent checkpoint succeeds cleanly.
    reopened.checkpoint().unwrap();
    drop(reopened);
    let mut reopened2 = Db::open(&db_dir).unwrap().with_embedder(emb);
    assert_db_matches_oracle(&mut reopened2, &mut oracle, "dirsyncprobe", "dirsyncprobe 4");
}

// ===========================================================================
// 7. `LIN-1417` (`D36`): Follower `ENOSPC` During `bootstrap_follower` & `apply_wal`
// ===========================================================================

#[test]
fn qual_lin_1417_follower_enospc_recovery() {
    let tmp = TempTestDir::new("lin1417");
    let primary_dir = tmp.path().join("primary");
    let follower_dir = tmp.path().join("follower");
    let backup_file = tmp.path().join("seed.bkp");

    let emb = Arc::new(HashingEmbedder::new("h/16", 16));
    let mut primary = Db::open(&primary_dir).unwrap().with_embedder(emb.clone());
    primary.run("index docs [wing]").unwrap();
    for i in 0..3 {
        primary
            .run(&format!(
                r#"insert docs {{ id: "f-{i}", uri: "f://{i}", wing: "rag", title: "F {i}", body: "followerenospc {i}" }}"#
            ))
            .unwrap();
    }
    primary.export_backup(&backup_file).unwrap();

    let fs = FaultFs::new();
    let _guard = FaultFs::attach_dir(tmp.path(), &fs);

    // 1. Inject ENOSPC during `Db::bootstrap_follower` -> active `follower_dir` must not exist or be corrupt!
    fs.add_rule(FaultRule::once(FaultOp::Write, FaultErrorKind::Enospc));
    let boot_err = match Db::bootstrap_follower(&backup_file, &follower_dir) {
        Ok(_) => panic!("ENOSPC during bootstrap_follower must fail cleanly"),
        Err(e) => e,
    };
    assert!(boot_err.message.contains("ENOSPC") || boot_err.code() == ErrorCode::Io);
    assert!(
        !follower_dir.exists(),
        "failed bootstrap_follower must not leave half-populated follower_dir"
    );

    // Retry bootstrap once space returns -> succeeds!
    let mut follower = Db::bootstrap_follower(&backup_file, &follower_dir)
        .unwrap()
        .with_embedder(emb.clone());
    let base_gen = follower.r#gen();
    assert_eq!(base_gen, primary.r#gen());

    // Advance primary by 3 more generations.
    for i in 3..6 {
        primary
            .run(&format!(
                r#"insert docs {{ id: "f-{i}", uri: "f://{i}", wing: "sys", title: "F {i}", body: "followerenospc {i}" }}"#
            ))
            .unwrap();
    }
    let frames = primary.export_wal_since(base_gen).unwrap();

    // 2. Inject ENOSPC (and PartialWrite) during `follower.apply_wal(&frames)`.
    fs.add_rule(FaultRule::once(FaultOp::Append, FaultErrorKind::Enospc));
    let apply_err = follower
        .apply_wal(&frames)
        .expect_err("ENOSPC during follower.apply_wal must fail");
    assert_eq!(apply_err.code(), ErrorCode::Io);
    assert_eq!(
        follower.r#gen(),
        base_gen,
        "follower must NOT advance durable generation past unwritten bytes"
    );
    assert_eq!(follower.scalar("docs | count").unwrap(), Cell::Int(3));

    fs.add_rule(FaultRule::once(
        FaultOp::Append,
        FaultErrorKind::PartialWrite(8),
    ));
    assert!(follower.apply_wal(&frames).is_err());
    assert_eq!(follower.r#gen(), base_gen);

    // 3. Disk space returns -> `follower.apply_wal(&frames)` catches up cleanly to primary!
    let applied = follower.apply_wal(&frames).unwrap();
    assert_eq!(applied, 3);
    assert_eq!(follower.r#gen(), primary.r#gen());
    assert_db_matches_oracle(&mut follower, &mut primary, "followerenospc", "followerenospc 5");

    // Reopen follower from disk to prove durable WAL integrity.
    drop(follower);
    let mut follower_reopened = Db::open_follower(&follower_dir).unwrap().with_embedder(emb);
    assert_eq!(follower_reopened.r#gen(), primary.r#gen());
    assert_db_matches_oracle(
        &mut follower_reopened,
        &mut primary,
        "followerenospc",
        "followerenospc 4",
    );
}

// ===========================================================================
// 8. `LIN-1707` (`D43`): Real Child OS Subprocess Crash Harness (`libc::_exit(9)`)
// ===========================================================================

fn run_crash_child_worker(case: &str, dir_str: &str) {
    let dir = Path::new(dir_str);
    let emb = Arc::new(HashingEmbedder::new("crash/16", 16));
    let mut db = Db::open(dir).unwrap().with_embedder(emb);
    match case {
        "wal_write_fourth" => {
            // Baseline already has `index docs [wing]` + 3 docs (`gen == 4`).
            // Perform mutation #4 which triggers the configured `LIN_CRASH_HOOK_POINT`.
            let _ = db.run(
                r#"insert docs { id: "c-3", uri: "crash://3", wing: "sys", title: "Crash 3", body: "crashprobe fourth vector" }"#,
            );
        }
        "checkpoint_hook" => {
            let _ = db.checkpoint();
        }
        other => panic!("unknown LIN_CRASH_SUBPROCESS_CASE: {other}"),
    }
}

#[test]
fn qual_lin_1707_crash_subprocess_harness() {
    if let Ok(case) = std::env::var("LIN_CRASH_SUBPROCESS_CASE") {
        let dir = std::env::var("LIN_CRASH_SUBPROCESS_DIR")
            .expect("LIN_CRASH_SUBPROCESS_DIR required");
        run_crash_child_worker(&case, &dir);
        return;
    }

    let emb = Arc::new(HashingEmbedder::new("crash/16", 16));

    // Build two independent oracles: `oracle_3` (3 baseline rows) and `oracle_4` (4 rows).
    let mut oracle_3 = Db::empty().with_embedder(emb.clone());
    oracle_3.run("index docs [wing]").unwrap();
    for i in 0..3 {
        let wing = if i % 2 == 0 { "rag" } else { "sys" };
        oracle_3
            .run(&format!(
                r#"insert docs {{ id: "c-{i}", uri: "crash://{i}", wing: "{wing}", title: "Crash {i}", body: "crashprobe item {i}" }}"#
            ))
            .unwrap();
    }
    let mut oracle_4 = Db::empty().with_embedder(emb.clone());
    oracle_4.run("index docs [wing]").unwrap();
    for i in 0..3 {
        let wing = if i % 2 == 0 { "rag" } else { "sys" };
        oracle_4
            .run(&format!(
                r#"insert docs {{ id: "c-{i}", uri: "crash://{i}", wing: "{wing}", title: "Crash {i}", body: "crashprobe item {i}" }}"#
            ))
            .unwrap();
    }
    oracle_4
        .run(r#"insert docs { id: "c-3", uri: "crash://3", wing: "sys", title: "Crash 3", body: "crashprobe fourth vector" }"#)
        .unwrap();

    let exe = std::env::current_exe().expect("current test binary path");

    let seed_baseline_dir = |dir: &Path| {
        let mut db = Db::open(dir).unwrap().with_embedder(emb.clone());
        db.run("index docs [wing]").unwrap();
        for i in 0..3 {
            let wing = if i % 2 == 0 { "rag" } else { "sys" };
            db.run(&format!(
                r#"insert docs {{ id: "c-{i}", uri: "crash://{i}", wing: "{wing}", title: "Crash {i}", body: "crashprobe item {i}" }}"#
            ))
            .unwrap();
        }
    };

    let spawn_crash = |dir: &Path, case: &str, hook: &str| {
        let status = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("qual_lin_1707_crash_subprocess_harness")
            .arg("--nocapture")
            .env("LIN_CRASH_SUBPROCESS_CASE", case)
            .env("LIN_CRASH_SUBPROCESS_DIR", dir)
            .env("LIN_CRASH_HOOK_POINT", hook)
            .status()
            .expect("spawn crash child process");
        assert_eq!(
            status.code(),
            Some(9),
            "child process for hook={hook} must terminate via libc::_exit(9), got {status:?}"
        );
    };

    // 1. `pre_wal_write` -> 4th frame never written; recovered DB MUST equal `oracle_3`.
    {
        let tmp = TempTestDir::new("crash-pre-write");
        seed_baseline_dir(tmp.path());
        spawn_crash(tmp.path(), "wal_write_fourth", "pre_wal_write");
        let mut rec = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        assert_db_matches_oracle(&mut rec, &mut oracle_3, "crashprobe", "crashprobe item");
    }

    // 2. `mid_wal_frame` -> half of 4th frame written before `_exit(9)`; torn tail truncated on reopen, MUST equal `oracle_3`!
    {
        let tmp = TempTestDir::new("crash-mid-frame");
        seed_baseline_dir(tmp.path());
        spawn_crash(tmp.path(), "wal_write_fourth", "mid_wal_frame");
        let mut rec = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        assert_db_matches_oracle(&mut rec, &mut oracle_3, "crashprobe", "crashprobe item");
    }

    // 3. `post_wal_write_pre_sync` -> full frame written to OS kernel page cache before `_exit(9)`.
    // Must recover atomically (either `oracle_3` or `oracle_4`, never corrupt or half-applied).
    {
        let tmp = TempTestDir::new("crash-pre-sync");
        seed_baseline_dir(tmp.path());
        spawn_crash(tmp.path(), "wal_write_fourth", "post_wal_write_pre_sync");
        let mut rec = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        let n = rec
            .scalar("docs | count")
            .unwrap()
            .as_i64()
            .unwrap();
        if n == 3 {
            assert_db_matches_oracle(&mut rec, &mut oracle_3, "crashprobe", "crashprobe item");
        } else {
            assert_eq!(n, 4);
            assert_db_matches_oracle(&mut rec, &mut oracle_4, "crashprobe", "crashprobe fourth");
        }
    }

    // 4. `post_wal_sync` -> `fsync` completed before `_exit(9)`; recovered DB MUST equal `oracle_4`!
    {
        let tmp = TempTestDir::new("crash-post-sync");
        seed_baseline_dir(tmp.path());
        spawn_crash(tmp.path(), "wal_write_fourth", "post_wal_sync");
        let mut rec = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        assert_db_matches_oracle(&mut rec, &mut oracle_4, "crashprobe", "crashprobe fourth");
    }

    // 5. `pre_snapshot_rename` -> crash right before atomic `head.new -> head` swap during checkpoint!
    {
        let tmp = TempTestDir::new("crash-pre-rename");
        seed_baseline_dir(tmp.path());
        spawn_crash(tmp.path(), "checkpoint_hook", "pre_snapshot_rename");
        let mut rec = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        assert_db_matches_oracle(&mut rec, &mut oracle_3, "crashprobe", "crashprobe item");
    }

    // 6. `post_snapshot_rename_pre_dir_sync` -> crash after `head` rename and before log truncation!
    // ReplayOrder deduplicates WAL frames <= snapshot.gen, recovering `oracle_3` with 0 duplicates!
    {
        let tmp = TempTestDir::new("crash-post-rename");
        seed_baseline_dir(tmp.path());
        spawn_crash(
            tmp.path(),
            "checkpoint_hook",
            "post_snapshot_rename_pre_dir_sync",
        );
        let mut rec = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        assert_db_matches_oracle(&mut rec, &mut oracle_3, "crashprobe", "crashprobe item");
    }
}

// ===========================================================================
// 9. `LIN-1697`, `LIN-1698`, `LIN-1699`, `LIN-1700`, `LIN-1397`, `LIN-1715`:
//    Replication Transport Faults, TLS Reconnect, Stalled Readers & Chaos Matrix
// ===========================================================================

fn make_self_signed_tls(names: &[&str], expired: bool) -> TlsServer {
    let mut params =
        rcgen::CertificateParams::new(names.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .unwrap();
    if expired {
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2001, 1, 1);
    }
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    TlsServer {
        cert_pem: cert.pem().into_bytes(),
        key_pem: key.serialize_pem().into_bytes(),
    }
}

#[test]
fn qual_lin_1697_1698_bootstrap_and_catchup_network_drops() {
    let tmp = TempTestDir::new("lin1697-1698");
    let primary_dir = tmp.path().join("primary");
    let follower_dir = tmp.path().join("follower");

    let emb = Arc::new(HashingEmbedder::new("ship/16", 16));
    let mut primary = Db::open(&primary_dir).unwrap().with_embedder(emb.clone());
    primary.run("index docs [wing]").unwrap();
    for i in 0..4 {
        primary
            .run(&format!(
                r#"insert docs {{ id: "b-{i}", uri: "b://{i}", wing: "rag", title: "Boot {i}", body: "shipboot {i}" }}"#
            ))
            .unwrap();
    }

    // --- LIN-1697: Network drop & corrupt checksum mid-bootstrap ---
    for fault in [
        BootstrapStreamFault::DropAfterBytes(24),
        BootstrapStreamFault::CorruptChecksum,
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let _ = serve_bootstrap_one_faulty(&mut primary, &listener, fault);
            });
            let res = bootstrap_follower_over_tcp(addr, &follower_dir, Duration::from_secs(5));
            let _ = h.join();
            assert!(
                res.is_err(),
                "faulty bootstrap ({fault:?}) must return Err"
            );
        });
        assert!(
            !follower_dir.exists(),
            "failed bootstrap ({fault:?}) must leave zero corrupted active follower dir"
        );
    }

    // Retry bootstrap cleanly -> succeeds!
    let mut follower = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                serve_bootstrap_one_faulty(&mut primary, &listener, BootstrapStreamFault::None)
            });
            let f = bootstrap_follower_over_tcp(addr, &follower_dir, Duration::from_secs(5))
                .expect("clean bootstrap retry must succeed");
            h.join().unwrap().unwrap();
            f
        })
        .with_embedder(emb.clone())
    };
    assert_db_matches_oracle(&mut follower, &mut primary, "shipboot", "shipboot 2");

    // --- LIN-1698: Network drop mid-catch-up (`pull`) ---
    for i in 4..7 {
        primary
            .run(&format!(
                r#"insert docs {{ id: "b-{i}", uri: "b://{i}", wing: "sys", title: "Catch {i}", body: "shipboot {i}" }}"#
            ))
            .unwrap();
    }
    let before_pull_gen = follower.r#gen();
    for fault in [
        ShipStreamFault::DropMidHeader(3),
        ShipStreamFault::DropMidPayload(10),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let opts = ServeOpts::default();
        let res = std::thread::scope(|s| {
            let h = s.spawn(|| serve_wal_one_faulty(&primary, &listener, &opts, fault));
            let r = pull(addr, before_pull_gen);
            let _ = h.join();
            r
        });
        assert!(
            res.is_err(),
            "truncated catch-up ({fault:?}) must be rejected by pull"
        );
        assert_eq!(follower.r#gen(), before_pull_gen);
    }

    // Retry catch-up cleanly -> converges 100%!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let frames = std::thread::scope(|s| {
        let h = s.spawn(|| serve_one(&primary, &listener));
        let r = pull(addr, before_pull_gen).expect("retry pull must succeed");
        h.join().unwrap().unwrap();
        r
    });
    follower.apply_wal(&frames).unwrap();
    assert_eq!(follower.r#gen(), primary.r#gen());
    assert_db_matches_oracle(&mut follower, &mut primary, "shipboot", "shipboot 6");
}

#[test]
fn qual_lin_1699_tls_failure_on_reconnect() {
    let tmp = TempTestDir::new("lin1699");
    let primary_dir = tmp.path().join("primary");
    let follower_dir = tmp.path().join("follower");
    let bkp = tmp.path().join("init.bkp");

    let mut primary = Db::open(&primary_dir).unwrap();
    primary
        .run(r#"insert docs { id: "t-0", uri: "tls://0", title: "T0", body: "tlsbody 0" }"#)
        .unwrap();
    primary.export_backup(&bkp).unwrap();
    let mut follower = Db::bootstrap_follower(&bkp, &follower_dir).unwrap();

    primary
        .run(r#"insert docs { id: "t-1", uri: "tls://1", title: "T1", body: "tlsbody 1" }"#)
        .unwrap();

    let valid_srv = make_self_signed_tls(&["localhost"], false);
    let untrusted_srv = make_self_signed_tls(&["localhost"], false);
    let expired_srv = make_self_signed_tls(&["localhost"], true);
    let valid_client_ca = TlsClient::CaPem(valid_srv.cert_pem.clone());

    let run_tls_attempt = |srv_tls: Option<TlsServer>, client_opts: PullOpts| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sopts = ServeOpts {
            token: Some("sec-tok".into()),
            tls: srv_tls,
        };
        std::thread::scope(|s| {
            let h = s.spawn(|| serve_one_opts(&primary, &listener, &sopts));
            let c_res = pull_with(addr, follower.r#gen(), &client_opts);
            let s_res = h.join().unwrap();
            (c_res, s_res)
        })
    };

    // 1. Reconnect with untrusted server certificate -> TlsError
    let (c_err1, s_err1) = run_tls_attempt(
        Some(TlsServer {
            cert_pem: untrusted_srv.cert_pem.clone(),
            key_pem: untrusted_srv.key_pem.clone(),
        }),
        PullOpts {
            token: Some("sec-tok".into()),
            tls: valid_client_ca.clone(),
            server_name: Some("localhost".into()),
        },
    );
    let err1 = c_err1.expect_err("untrusted cert must fail reconnect");
    assert_eq!(
        HandshakeFailureCategory::from_error(&err1),
        Some(HandshakeFailureCategory::TlsError),
        "expected TlsError category for untrusted cert, got: {err1}"
    );
    assert!(s_err1.is_err());

    // 2. Reconnect with wrong server_name -> TlsError
    let (c_err2, _) = run_tls_attempt(
        Some(TlsServer {
            cert_pem: valid_srv.cert_pem.clone(),
            key_pem: valid_srv.key_pem.clone(),
        }),
        PullOpts {
            token: Some("sec-tok".into()),
            tls: valid_client_ca.clone(),
            server_name: Some("wrong.example.org".into()),
        },
    );
    let err2 = c_err2.expect_err("hostname mismatch must fail reconnect");
    assert_eq!(
        HandshakeFailureCategory::from_error(&err2),
        Some(HandshakeFailureCategory::TlsError),
        "expected TlsError category for hostname mismatch, got: {err2}"
    );

    // 3. Reconnect against expired certificate -> TlsError
    let (c_err3, _) = run_tls_attempt(
        Some(TlsServer {
            cert_pem: expired_srv.cert_pem.clone(),
            key_pem: expired_srv.key_pem.clone(),
        }),
        PullOpts {
            token: Some("sec-tok".into()),
            tls: TlsClient::CaPem(expired_srv.cert_pem.clone()),
            server_name: Some("localhost".into()),
        },
    );
    let err3 = c_err3.expect_err("expired cert must fail reconnect");
    assert_eq!(
        HandshakeFailureCategory::from_error(&err3),
        Some(HandshakeFailureCategory::TlsError),
        "expected TlsError category for expired cert, got: {err3}"
    );

    // 4. Next valid TLS reconnect succeeds cleanly and converges follower!
    let (c_ok, s_ok) = run_tls_attempt(
        Some(valid_srv),
        PullOpts {
            token: Some("sec-tok".into()),
            tls: valid_client_ca,
            server_name: Some("localhost".into()),
        },
    );
    s_ok.expect("valid TLS server must succeed");
    let frames = c_ok.expect("valid TLS reconnect must succeed");
    follower.apply_wal(&frames).unwrap();
    assert_eq!(follower.r#gen(), primary.r#gen());
    assert_eq!(
        follower.run("docs | sort id | take all").unwrap().into_rows(),
        primary.run("docs | sort id | take all").unwrap().into_rows()
    );
}

#[test]
fn qual_lin_1700_slow_replica_ack_and_stalled_reader() {
    let tmp = TempTestDir::new("lin1700");
    let primary_dir = tmp.path().join("primary");
    let follower_dir = tmp.path().join("follower");
    let bkp = tmp.path().join("seed.bkp");

    let mut primary = Db::open(&primary_dir).unwrap();
    primary
        .run(r#"insert docs { id: "sr-0", uri: "sr://0", title: "SR0", body: "slowack 0" }"#)
        .unwrap();
    primary.export_backup(&bkp).unwrap();
    let mut follower = Db::bootstrap_follower(&bkp, &follower_dir).unwrap();

    // Part A: Client `pull_with_timeout` against a stalled primary responder fires IoTimeout cleanly.
    primary
        .run(r#"insert docs { id: "sr-1", uri: "sr://1", title: "SR1", body: "slowack 1" }"#)
        .unwrap();
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let opts = ServeOpts::default();
        let res = std::thread::scope(|s| {
            let h = s.spawn(|| {
                serve_wal_one_faulty(
                    &primary,
                    &listener,
                    &opts,
                    ShipStreamFault::StallBeforeSend(Duration::from_millis(320)),
                )
            });
            let r = pull_with_timeout(
                addr,
                follower.r#gen(),
                &PullOpts::default(),
                Duration::from_millis(80),
            );
            let _ = h.join();
            r
        });
        let err = res.expect_err("stalled server must trigger pull_with_timeout Err");
        assert_eq!(
            HandshakeFailureCategory::from_error(&err),
            Some(HandshakeFailureCategory::IoTimeout),
            "expected IoTimeout on slow response, got: {err}"
        );
    }

    // Part B: Live fanout server (`serve_dir_live_with_timeout` + `ShipWalHub`) with stalled TCP readers
    // must NEVER wedge primary writes or leak hub connection slots!
    let hub = ShipWalHub::new();
    hub.notify_commit(primary.r#gen());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let live_addr = listener.local_addr().unwrap();

    let srv_dir = primary_dir.clone();
    let srv_hub = Arc::clone(&hub);
    let srv_handle = std::thread::spawn(move || {
        serve_dir_live_with_timeout(
            &srv_dir,
            &listener,
            &LiveServeOpts {
                serve: ServeOpts::default(),
                max_sinks: 2,
                hub: Some(srv_hub),
                max_lag_gens: None,
            },
            Duration::from_millis(120),
            Some(3),
        )
    });

    // Open two stalled raw TCP connections that occupy the 2 `max_sinks` slots without finishing hello!
    let mut stalled1 = TcpStream::connect(live_addr).unwrap();
    stalled1.write_all(b"LIN\x07").unwrap(); // partial hello, then stall!
    let _stalled2 = TcpStream::connect(live_addr).unwrap(); // 0 bytes, stall!

    // Primary writes MUST proceed immediately with zero blocking while stalled readers time out!
    let write_start = Instant::now();
    for i in 2..6 {
        primary
            .run(&format!(
                r#"insert docs {{ id: "sr-{i}", uri: "sr://{i}", title: "SR{i}", body: "slowack {i}" }}"#
            ))
            .unwrap();
        hub.notify_commit(primary.r#gen());
    }
    assert!(
        write_start.elapsed() < Duration::from_secs(2),
        "primary writes wedged by stalled replica readers!"
    );

    // Wait briefly for the 120ms server I/O timeout to evict the two stalled connections.
    let wait_slots = Instant::now();
    while hub.active_connections() > 0 && wait_slots.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        hub.active_connections(),
        0,
        "stalled replica readers must be timed out with 0 leaked ShipWalHub slots"
    );
    drop(stalled1);
    drop(_stalled2);

    // Healthy follower pulls (3rd accepted connection) and converges cleanly now that slots are free!
    let frames = pull_with_timeout(
        live_addr,
        follower.r#gen(),
        &PullOpts::default(),
        Duration::from_secs(2),
    )
    .expect("healthy follower pull after stalled-reader eviction must succeed");
    follower.apply_wal(&frames).unwrap();
    assert_eq!(follower.r#gen(), primary.r#gen());

    srv_handle.join().unwrap().unwrap();
    assert_eq!(hub.active_connections(), 0);
    assert_eq!(
        follower.run("docs | sort id | take all").unwrap().into_rows(),
        primary.run("docs | sort id | take all").unwrap().into_rows()
    );
}

#[test]
fn qual_lin_1397_1715_network_fault_corpus_and_chaos_matrix() {
    // --- LIN-1397: Deterministic NetworkFaultCorpus ---
    let tmp = TempTestDir::new("lin1397-1715");
    let p_dir = tmp.path().join("corpus_primary");
    let f_dir = tmp.path().join("corpus_follower");
    let bkp = tmp.path().join("corpus.bkp");

    let mut primary = Db::open(&p_dir).unwrap();
    primary
        .run(r#"insert docs { id: "nc-0", uri: "nc://0", title: "NC0", body: "corpus base" }"#)
        .unwrap();
    primary.export_backup(&bkp).unwrap();
    let mut follower = Db::bootstrap_follower(&bkp, &f_dir).unwrap();
    let base_gen = follower.r#gen();

    primary
        .run(r#"insert docs { id: "nc-1", uri: "nc://1", title: "NC1", body: "corpus delta 1" }"#)
        .unwrap();
    primary
        .run(r#"insert docs { id: "nc-2", uri: "nc://2", title: "NC2", body: "corpus delta 2" }"#)
        .unwrap();
    let valid_frames = primary.export_wal_since(base_gen).unwrap();

    let corpus = NetworkFaultCorpus::generate(&valid_frames);
    assert_eq!(corpus.cases.len(), 5);
    let verified = corpus
        .verify_all(&valid_frames)
        .expect("NetworkFaultCorpus::verify_all must pass all 5 framing cases");
    assert_eq!(verified, 5);

    // Also verify against live `follower.apply_wal`: all 4 negative cases fail without mutating follower,
    // and the positive `SplitOneByteChunks` case converges follower to exact primary state!
    for case in &corpus.cases {
        if !case.should_succeed {
            assert!(
                follower.apply_wal(&case.wal_frame_bytes).is_err(),
                "follower.apply_wal must reject fault case {}",
                case.name
            );
            assert_eq!(follower.r#gen(), base_gen);
        }
    }
    let split_case = corpus
        .cases
        .iter()
        .find(|c| c.should_succeed)
        .expect("split_1_byte_chunks case");
    follower.apply_wal(&split_case.wal_frame_bytes).unwrap();
    assert_eq!(
        follower.run("docs | sort id | take all").unwrap().into_rows(),
        primary.run("docs | sort id | take all").unwrap().into_rows()
    );

    // --- LIN-1715: Multi-round Replication Chaos Matrix ---
    let chaos_dir = tmp.path().join("chaos");
    let cfg = ReplicationChaosConfig {
        rounds: 12,
        seed: 0x2026_D43_1715_u64,
        slow_ack_delay: Duration::from_millis(10),
    };
    let report = run_replication_chaos_matrix(&chaos_dir, &cfg)
        .expect("replication chaos matrix must converge cleanly");
    assert_eq!(report.rounds_completed, 12);
    assert!(report.injected_drops >= 2, "report={report:?}");
    assert!(report.injected_crc_flips >= 2, "report={report:?}");
    assert!(report.injected_slow_acks >= 2, "report={report:?}");
    assert!(report.primary_checkpoints >= 2, "report={report:?}");
    assert!(report.follower_restarts >= 3, "report={report:?}");
    assert!(report.rebootstraps >= 2, "report={report:?}");
    assert!(report.verified_docs >= 10, "report={report:?}");
}

// ===========================================================================
// 10. `LIN-1716` (`D43`): Cross-Version Binary WAL/Head Crash Fixtures
// ===========================================================================

fn put_u32_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn wrap_v6_checksum_frame(codec_byte: u8, payload: &[u8]) -> Vec<u8> {
    let env_len = (1 + payload.len() + 4) as u32;
    let mut out = Vec::with_capacity(8 + env_len as usize);
    out.extend_from_slice(b"LIN\x06");
    out.extend_from_slice(&env_len.to_le_bytes());
    out.push(codec_byte);
    out.extend_from_slice(payload);
    let crc = lin::crc::hardware_crc32c(&out[8..]);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

#[test]
fn qual_lin_1716_cross_version_crash_fixtures() {
    assert_eq!(std::mem::size_of::<Cell>(), 24);
    let tmp = TempTestDir::new("lin1716");

    // Helper to build a baseline `head` file matching default catalog & embed_id.
    let base_head = {
        let seed_dir = tmp.path().join("_seed_head");
        let _seed_db = Db::open(&seed_dir).unwrap();
        read_head(&seed_dir).unwrap().unwrap()
    };

    // Fixture 1: v0 Legacy JSON WAL frames (`u32 len + JSON(LogRecord)`) + truncated JSON crash tail!
    {
        let dir = tmp.path().join("v0_json_crash");
        std::fs::create_dir_all(&dir).unwrap();
        write_head(&dir, &base_head).unwrap();

        let mut row1 = Row::new();
        row1.insert("id", Cell::from_text("j-1"));
        row1.insert("uri", Cell::from_text("json://1"));
        row1.insert("title", Cell::from_text("Legacy JSON 1"));
        row1.insert("body", Cell::from_text("legacyjson alpha"));
        row1.insert("hash", Cell::SmallText(lin::store::content_hash_inline("legacyjson alpha")));

        let rec1 = LogRecord {
            r#gen: 1,
            next_id: 1,
            pack: Pack::Insert {
                collection: "docs".into(),
                row: row1,
                edges: Vec::new(),
            },
        };
        let json1 = serde_json::to_vec(&rec1).unwrap();
        let mut wal_bytes = Vec::new();
        wal_bytes.extend_from_slice(&(json1.len() as u32).to_le_bytes());
        wal_bytes.extend_from_slice(&json1);

        // Append truncated crash tail announcing 200 bytes with only 19 bytes present!
        wal_bytes.extend_from_slice(&200u32.to_le_bytes());
        wal_bytes.extend_from_slice(b"{\"gen\":2,\"broken\":");
        std::fs::write(dir.join("log"), &wal_bytes).unwrap();

        let mut db = Db::open(&dir).unwrap();
        assert_eq!(db.r#gen(), 1);
        assert_eq!(
            db.run(r#"docs | search lex "legacyjson" | { id }"#)
                .unwrap()
                .rows[0]
                .get("id"),
            Some(&Cell::from_text("j-1"))
        );
        assert_eq!(
            std::fs::metadata(dir.join("log")).unwrap().len(),
            (4 + json1.len()) as u64,
            "reopen must truncate torn legacy JSON tail"
        );
    }

    // Fixture 2: v1 Raw `LIN\x01` MsgPack frames (with uncheckpointed `col` DDL + `Insert`) + truncated body!
    {
        let dir = tmp.path().join("v1_msgpack_crash");
        std::fs::create_dir_all(&dir).unwrap();
        write_head(&dir, &base_head).unwrap();

        let ddl_rec = LogRecord {
            r#gen: 1,
            next_id: 0,
            pack: Pack::SchemaCol {
                name: "metrics".into(),
                append: false,
                fields: vec![
                    ("id".into(), "text".into()),
                    ("val".into(), "i64".into()),
                ],
            },
        };
        let mut mrow = Row::new();
        mrow.insert("id", Cell::from_text("m-1"));
        mrow.insert("val", Cell::Int(42));
        let ins_rec = LogRecord {
            r#gen: 2,
            next_id: 1,
            pack: Pack::Insert {
                collection: "metrics".into(),
                row: mrow,
                edges: Vec::new(),
            },
        };

        let mut wal = Vec::new();
        for rec in [&ddl_rec, &ins_rec] {
            let p = rmp_serde::to_vec_named(rec).unwrap();
            wal.extend_from_slice(b"LIN\x01");
            wal.extend_from_slice(&(p.len() as u32).to_le_bytes());
            wal.extend_from_slice(&p);
        }
        let valid_len = wal.len();
        // Simulated crash mid-frame #3:
        wal.extend_from_slice(b"LIN\x01");
        wal.extend_from_slice(&128u32.to_le_bytes());
        wal.extend_from_slice(&[0x93, 0x03, 0x01]);
        std::fs::write(dir.join("log"), &wal).unwrap();

        let mut db = Db::open(&dir).unwrap();
        assert_eq!(db.r#gen(), 2);
        let rows = db.run("metrics | take all").unwrap().into_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("val"), Some(&Cell::Int(42)));
        assert_eq!(
            std::fs::metadata(dir.join("log")).unwrap().len(),
            valid_len as u64
        );
    }

    // Fixture 3: v2 Raw `LIN\x02` Columnar (`V2_INSERT_COLS` + `V2_FACTS_BULK` `append facts`) + truncated header!
    {
        let dir = tmp.path().join("v2_columnar_crash");
        std::fs::create_dir_all(&dir).unwrap();
        write_head(&dir, &base_head).unwrap();

        // Build V2_INSERT_COLS payload (tag=2)
        let mut p1 = Vec::new();
        p1.push(2u8); // V2_INSERT_COLS
        p1.extend_from_slice(&1u64.to_le_bytes()); // gen=1
        p1.extend_from_slice(&1u64.to_le_bytes()); // next_id=1
        put_u32_str(&mut p1, "docs");
        p1.extend_from_slice(&1u32.to_le_bytes()); // n=1 row
        p1.extend_from_slice(&3u32.to_le_bytes()); // 3 fields
        for (fname, val) in [
            ("id", "v2-1"),
            ("uri", "v2://1"),
            ("title", "Raw V2 Doc"),
        ] {
            put_u32_str(&mut p1, fname);
            p1.push(1u8); // Text col tag
            put_u32_str(&mut p1, val);
        }

        // Build V2_FACTS_BULK payload (tag=1: uncheckpointed `append facts`)
        let mut p2 = Vec::new();
        p2.push(1u8); // V2_FACTS_BULK
        p2.extend_from_slice(&2u64.to_le_bytes()); // gen=2
        p2.extend_from_slice(&1u64.to_le_bytes()); // next_id=1
        p2.extend_from_slice(&2u32.to_le_bytes()); // 2 facts
        for (s, p, o) in [("rust", "has", "safety"), ("lin", "uses", "wal")] {
            put_u32_str(&mut p2, s);
            put_u32_str(&mut p2, p);
            put_u32_str(&mut p2, o);
        }

        let mut wal = Vec::new();
        for p in [&p1, &p2] {
            wal.extend_from_slice(b"LIN\x02");
            wal.extend_from_slice(&(p.len() as u32).to_le_bytes());
            wal.extend_from_slice(p);
        }
        let valid_len = wal.len();
        // Append 5-byte truncated header crash tail!
        wal.extend_from_slice(b"LIN\x02\x40");
        std::fs::write(dir.join("log"), &wal).unwrap();

        let mut db = Db::open(&dir).unwrap();
        assert_eq!(db.r#gen(), 2);
        assert_eq!(db.scalar("docs | count").unwrap(), Cell::Int(1));
        assert_eq!(db.scalar("facts | count").unwrap(), Cell::Int(2));
        assert_eq!(
            std::fs::metadata(dir.join("log")).unwrap().len(),
            valid_len as u64
        );
    }

    // Fixture 4: Checksummed `LIN\x06` codecs (v1 MsgPack DDL, v2 dense + facts, v3 sparse vec, v5 dictionary)
    // followed by a torn CRC32C bit-flip tail!
    {
        struct Sparse256Embedder;
        impl Embedder for Sparse256Embedder {
            fn id(&self) -> &str {
                "sparse-test/256"
            }
            fn dim(&self) -> usize {
                256
            }
            fn embed(&self, _text: &str) -> Arc<[f32]> {
                let mut v = vec![0.0f32; 256];
                v[3] = 1.0;
                Arc::from(v)
            }
        }

        let sparse_emb: Arc<dyn Embedder> = Arc::new(Sparse256Embedder);
        let dir = tmp.path().join("v6_all_codecs_torn_crc");
        let mut oracle = Db::empty().with_embedder(Arc::clone(&sparse_emb));
        {
            let cfg = OpenConfig::new(OpenMemOpts::default()).with_wal_dictionary(true);
            let mut writer = Db::open_with(&dir, cfg)
                .unwrap()
                .with_embedder(Arc::clone(&sparse_emb));

            // Codec 1: SchemaCol DDL
            let ddl = "col events { id: text, kind: text, body: text, embedding: vec[256]@sparse-test }";
            writer.run(ddl).unwrap();
            oracle.run(ddl).unwrap();

            // Codec 3 (sparse vector: 72 rows * 256 * 4 = 73,728 >= SPARSE_VECTOR_THRESHOLD) & Codec 5 (dictionary)
            let mut batch_src = String::from("insert events [");
            for i in 0..72 {
                if i > 0 {
                    batch_src.push_str(", ");
                }
                batch_src.push_str(&format!(
                    r#"{{ id: "ev-{i:03}", kind: "repeated_dictionary_category", body: "event {i}" }}"#
                ));
            }
            batch_src.push(']');
            writer.run(&batch_src).unwrap();
            oracle.run(&batch_src).unwrap();

            // Codec 2: `append facts`
            let facts_src = r#"append facts [{ s: "ev-000", p: "kind", o: "sparse" }, { s: "ev-001", p: "kind", o: "dict" }]"#;
            writer.run(facts_src).unwrap();
            oracle.run(facts_src).unwrap();
        }

        let valid_len = std::fs::metadata(dir.join("log")).unwrap().len();
        // Append an extra `LIN\x06` frame with a TORN CRC32C trailer!
        let mut bogus_payload = Vec::new();
        bogus_payload.push(1u8); // V2_FACTS_BULK
        bogus_payload.extend_from_slice(&99u64.to_le_bytes());
        bogus_payload.extend_from_slice(&99u64.to_le_bytes());
        bogus_payload.extend_from_slice(&1u32.to_le_bytes());
        put_u32_str(&mut bogus_payload, "ghost_s");
        put_u32_str(&mut bogus_payload, "ghost_p");
        put_u32_str(&mut bogus_payload, "ghost_o");
        let mut torn_frame = wrap_v6_checksum_frame(2, &bogus_payload);

        // (a) Corrupt CRC in a complete-length frame MUST be caught as Error!
        let mut log_with_corrupt_crc = std::fs::read(dir.join("log")).unwrap();
        let last = torn_frame.len() - 1;
        torn_frame[last] ^= 0x80;
        log_with_corrupt_crc.extend_from_slice(&torn_frame);
        std::fs::write(dir.join("log"), &log_with_corrupt_crc).unwrap();

        let crc_res = Db::open(&dir);
        assert!(
            crc_res.is_err(),
            "corrupted full-length CRC frame must be caught as ErrorCode::Corrupt"
        );

        // (b) Simulate a genuine crash torn tail (frame cut 2 bytes short inside its 4-byte CRC trailer)!
        let mut log_with_torn_crc = std::fs::read(dir.join("log")).unwrap();
        log_with_torn_crc.truncate(valid_len as usize + torn_frame.len() - 2);
        std::fs::write(dir.join("log"), &log_with_torn_crc).unwrap();

        let mut recovered = Db::open(&dir)
            .expect("torn CRC tail must recover lossless prefix")
            .with_embedder(sparse_emb);
        assert_eq!(
            recovered.run("events | sort id | take all").unwrap().into_rows(),
            oracle.run("events | sort id | take all").unwrap().rows
        );
        assert_eq!(
            recovered.run("facts | sort s | take all").unwrap().into_rows(),
            oracle.run("facts | sort s | take all").unwrap().rows
        );
        assert_eq!(
            std::fs::metadata(dir.join("log")).unwrap().len(),
            valid_len,
            "reopen must truncate torn CRC tail back to exact valid_len"
        );
    }
}

// ===========================================================================
// 11. `LIN-0033` (`D01`): Seeded Benchmark Case-Order Shuffling
// ===========================================================================

#[test]
fn qual_lin_0033_seeded_case_order_shuffling() {
    let cases: Vec<&str> = vec![
        "point_get",
        "filtered_top_k",
        "grouped_agg",
        "fts_lex",
        "vec_cosine",
        "hybrid_rrf",
        "graph_2hop",
        "bulk_insert",
    ];

    // Same seed produces identical order; different seeds permute deterministically while preserving multiset.
    let s42_a = lin::telemetry::shuffle_comparable_cases(&cases, 42);
    let s42_b = lin::telemetry::shuffle_comparable_cases(&cases, 42);
    let s99 = lin::telemetry::shuffle_comparable_cases(&cases, 99);
    assert_eq!(s42_a, s42_b, "identical shuffle seed must be 100% deterministic");
    assert_ne!(s42_a, cases, "seed=42 must permute 8 cases");
    assert_ne!(s42_a, s99, "different seeds must produce distinct permutations");

    let mut sorted_42 = s42_a.clone();
    sorted_42.sort_unstable();
    let mut sorted_orig = cases.clone();
    sorted_orig.sort_unstable();
    assert_eq!(sorted_42, sorted_orig, "shuffled cases must preserve exact case set");

    // Qualify `scripts/bench-peers.py --shuffle-seed <int>` and per-case validation invariance!
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script_path = repo_root.join("scripts/bench-peers.py");
    let py_check = format!(
        r#"
import importlib.util, subprocess, sys
spec = importlib.util.spec_from_file_location("bench_peers", {script:?})
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

base = [f"case_{{i}}" for i in range(10)]
o1 = mod.shuffle_cases(base, 101)
o2 = mod.shuffle_cases(base, 101)
o3 = mod.shuffle_cases(base, 202)
assert o1 == o2, "same seed must match"
assert o1 != base and o1 != o3, "distinct seeds must permute"
assert sorted(o1) == sorted(base), "exact case set preserved"
assert mod.shuffle_cases(base, None) == base, "None seed preserves canonical order"

# Verify CLI --help exposes --shuffle-seed cleanly
out = subprocess.check_output([sys.executable, {script:?}, "--help"], text=True)
assert "--shuffle-seed" in out, "--shuffle-seed missing from CLI help"
"#,
        script = script_path.to_str().unwrap()
    );
    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(&py_check)
        .status()
        .expect("run python3 bench-peers shuffle qualification");
    assert!(status.success(), "bench-peers.py --shuffle-seed check failed");
}

// ===========================================================================
// 12. `LIN-0061` & `LIN-0062` (`D02`): Zero-Copy Vector Codec & Exact WAL Size
// ===========================================================================

#[test]
fn qual_lin_0061_0062_codec_zero_copy_vec_and_presized_wal() {
    // --- LIN-0061: Zero intermediate `Vec<f32>` clones on encode & single-alloc `Arc<[f32]>` decode ---
    let vec_data: Arc<[f32]> = Arc::from(vec![
        0.25f32,
        -0.0f32,
        std::f32::consts::PI,
        1e-38f32,
        -42.5f32,
        0.0f32,
        0.125f32,
        99.75f32,
    ]);
    let mut wal_buf = Vec::with_capacity(4 + vec_data.len() * 4);

    let ((), enc_allocs, enc_reallocs) = measure_thread_allocs(|| {
        encode_vec_cell_zero_copy(&vec_data, &mut wal_buf);
    });
    assert_eq!(
        enc_allocs, 0,
        "encode_vec_cell_zero_copy into pre-reserved buffer must perform 0 heap allocations"
    );
    assert_eq!(enc_reallocs, 0);
    assert_eq!(wal_buf.len(), 4 + vec_data.len() * 4);

    let (decoded_res, dec_allocs, dec_reallocs) =
        measure_thread_allocs(|| decode_vec_cell_single_alloc(&wal_buf));
    let decoded = decoded_res.expect("decode_vec_cell_single_alloc");
    assert_eq!(
        dec_allocs, 1,
        "decode_vec_cell_single_alloc must allocate Arc<[f32]> in a single heap allocation (got {dec_allocs})"
    );
    assert_eq!(dec_reallocs, 0);
    let orig_bits: Vec<u32> = vec_data.iter().map(|x| x.to_bits()).collect();
    let dec_bits: Vec<u32> = decoded.iter().map(|x| x.to_bits()).collect();
    assert_eq!(orig_bits, dec_bits, "bitwise IEEE-754 f32 parity mismatch");

    // Negative check (`G-VERIFY`): truncated or mismatched vector payload length is rejected cleanly!
    assert!(decode_vec_cell_single_alloc(&wal_buf[..3]).is_err());
    assert!(decode_vec_cell_single_alloc(&wal_buf[..wal_buf.len() - 1]).is_err());

    // --- LIN-0062: `exact_row_wal_encoded_size` & `encode_row_wal_presized` across ALL `Cell` variants ---
    let long_string = "x".repeat(300);
    let mut all_dense_row = Row::new();
    all_dense_row.insert("a_text", Cell::Text(Arc::from(long_string.as_str())));
    all_dense_row.insert("b_small", Cell::SmallText(InlineStr::try_new("inline-ok").unwrap()));
    all_dense_row.insert("c_int", Cell::Int(-9_876_543_210));
    all_dense_row.insert("d_float", Cell::Float(1234.56789));
    all_dense_row.insert("e_bool", Cell::Bool(true));
    all_dense_row.insert("f_time", Cell::Time(1_764_000_123_456));
    all_dense_row.insert("g_vec", Cell::Vec(Arc::clone(&vec_data)));

    let mut null_row = all_dense_row.clone();
    null_row.insert("h_null", Cell::Null);

    // Individual single-cell rows for every `Cell` variant + combined rows:
    let single_variant_rows: Vec<Row> = vec![
        Row::from([("v", Cell::Null)]),
        Row::from([("v", Cell::Text(Arc::from("hello world unicode Ёж")))]),
        Row::from([("v", Cell::SmallText(InlineStr::try_new("tiny").unwrap()))]),
        Row::from([("v", Cell::Int(i64::MIN + 7))]),
        Row::from([("v", Cell::Float(-0.000_123))]),
        Row::from([("v", Cell::Bool(false))]),
        Row::from([("v", Cell::Time(42_000_000))]),
        Row::from([("v", Cell::Vec(Arc::clone(&vec_data)))]),
        all_dense_row,
        null_row,
    ];

    for (idx, row) in single_variant_rows.iter().enumerate() {
        let gen_no = (idx + 1) as u64;
        let expected_size = exact_row_wal_encoded_size(gen_no, 100 + gen_no, "probe", row);
        let (res, allocs, reallocs) = measure_thread_allocs(|| {
            encode_row_wal_presized(gen_no, 100 + gen_no, "probe", row)
        });
        let (frame, reported_reallocs) = res.expect("encode_row_wal_presized");
        assert_eq!(
            frame.len(),
            expected_size,
            "precomputed WAL frame size != actual written bytes on row variant #{idx}"
        );
        assert_eq!(reported_reallocs, 0, "buffer reallocated on variant #{idx}");
        assert_eq!(reallocs, 0, "allocator recorded realloc on variant #{idx}");
        assert_eq!(
            allocs, 1,
            "encode_row_wal_presized must perform exactly 1 allocation (the pre-sized Vec<u8>) on variant #{idx}, got {allocs}"
        );

        // Verify frame decodes back via `for_each_wal_frame` to the exact original `Row`!
        let mut decoded_rows = Vec::new();
        for_each_wal_frame(&frame, |rec| {
            assert_eq!(rec.r#gen, gen_no);
            assert_eq!(rec.next_id, 100 + gen_no);
            match rec.pack {
                Pack::Insert { row: r, .. } => decoded_rows.push(r),
                Pack::InsertCols { fields, cols, n, .. } => {
                    decoded_rows.extend(lin::persist::cols_to_rows(&fields, &cols, n as usize));
                }
                other => panic!("unexpected decoded pack: {other:?}"),
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(decoded_rows.len(), 1);
        assert_eq!(&decoded_rows[0], row, "round-trip row mismatch on variant #{idx}");
    }
}

// ===========================================================================
// 13. `LIN-0260`, `LIN-0275`, `LIN-0276` (`D07`):
//     Memory Shrink, `execute_returning`, and Saturating Counter Arithmetic
// ===========================================================================

#[test]
fn qual_lin_0260_shrink_buffers_to_fit() {
    let tmp = TempTestDir::new("lin0260");
    let mut db = Db::open(tmp.path()).unwrap();
    let mut oracle = Db::empty();

    db.run("col logs_mem { id: text, payload: text }").unwrap();
    oracle.run("col logs_mem { id: text, payload: text }").unwrap();

    // Bulk insert 3,000 rows so collection + WAL scratch + row pools grow substantially.
    let big_payload = "p".repeat(128);
    let mut ins = String::from("insert logs_mem [");
    for i in 0..3_000 {
        if i > 0 {
            ins.push_str(", ");
        }
        ins.push_str(&format!(r#"{{ id: "m-{i}", payload: "{big_payload}" }}"#));
    }
    ins.push(']');
    db.run(&ins).unwrap();

    // Keep only 5 rows in oracle, delete 2,995 rows from `db`!
    for i in 0..5 {
        oracle
            .run(&format!(r#"insert logs_mem {{ id: "m-{i}", payload: "{big_payload}" }}"#))
            .unwrap();
    }
    for i in 5..3_000 {
        db.run(&format!(r#"delete logs_mem [id == "m-{i}"] cas """#))
            .unwrap();
    }
    assert_eq!(db.store.collection("logs_mem").len(), 5);
    assert!(
        db.store.collection_capacity("logs_mem") >= 1_000,
        "expected excess collection capacity before shrink"
    );

    let released = db.shrink_buffers_to_fit();
    assert!(
        released > 40_000,
        "shrink_buffers_to_fit must release substantial excess capacity + pooled rows (released={released})"
    );
    assert_eq!(db.store.collection_capacity("logs_mem"), 5);
    assert_eq!(
        row_pool_stats().retained_bytes_approx,
        0,
        "thread-local row pools must be purged by shrink_buffers_to_fit"
    );

    // Remaining rows must match oracle 100%.
    assert_eq!(
        db.run("logs_mem | sort id | take all").unwrap().into_rows(),
        oracle.run("logs_mem | sort id | take all").unwrap().into_rows()
    );
}

#[test]
fn qual_lin_0275_execute_returning_receipts() {
    let tmp = TempTestDir::new("lin0275");
    let mut db = Db::open(tmp.path()).unwrap();
    let mut oracle = Db::empty();

    // 1. Non-DML query / DDL rejected cleanly (`G-VERIFY` negative check).
    assert!(db.execute_returning("docs | take 5").is_err());
    assert!(db.execute_returning("col bad_ret { id: text }").is_err());

    // 2. Bulk `insert` (> 220 rows to prove no 200-row truncation cap!).
    let mut bulk = String::from("insert docs [");
    for i in 0..230 {
        if i > 0 {
            bulk.push_str(", ");
        }
        bulk.push_str(&format!(
            r#"{{ id: "r-{i:03}", uri: "ret://{i}", wing: "rag", title: "Ret {i}", body: "body {i}" }}"#
        ));
    }
    bulk.push(']');
    let ins_rec = db.execute_returning(&bulk).unwrap();
    oracle.run(&bulk).unwrap();
    assert_eq!(ins_rec.affected, 230);
    assert!(ins_rec.old_rows.is_empty());
    assert_eq!(ins_rec.new_rows.len(), 230);
    assert_eq!(ins_rec.new_rows[0].get("id"), Some(&Cell::from_text("r-000")));
    assert_eq!(ins_rec.new_rows[229].get("id"), Some(&Cell::from_text("r-229")));

    // 3. `update` with CAS: verify exact pre-mutation `old_rows` & post-mutation `new_rows` + CAS mismatch rejection!
    let target_hash = ins_rec.new_rows[10]
        .get("hash")
        .and_then(Cell::text)
        .unwrap()
        .to_string();
    assert!(
        db.execute_returning(
            r#"update docs [id == "r-010"] cas "wrong_hash" { title: "Bad", snippet: "bad" }"#
        )
        .is_err(),
        "CAS mismatch must fail execute_returning"
    );

    let upd_src = format!(
        r#"update docs [id == "r-010"] cas "{target_hash}" {{ title: "Updated 10", snippet: "fresh snippet 10" }}"#
    );
    let upd_rec = db.execute_returning(&upd_src).unwrap();
    oracle.run(&upd_src).unwrap();
    assert_eq!(upd_rec.affected, 1);
    assert_eq!(upd_rec.old_rows.len(), 1);
    assert_eq!(upd_rec.new_rows.len(), 1);
    assert_eq!(upd_rec.old_rows[0].get("title"), Some(&Cell::from_text("Ret 10")));
    assert_eq!(upd_rec.new_rows[0].get("title"), Some(&Cell::from_text("Updated 10")));
    assert_ne!(upd_rec.old_rows[0].get("snippet"), upd_rec.new_rows[0].get("snippet"));

    // 4. `delete` with CAS: verify `old_rows` has deleted row and `new_rows` is empty!
    let updated_hash = upd_rec.new_rows[0]
        .get("hash")
        .and_then(Cell::text)
        .unwrap()
        .to_string();
    let del_src = format!(r#"delete docs [id == "r-010"] cas "{updated_hash}""#);
    let del_rec = db.execute_returning(&del_src).unwrap();
    oracle.run(&del_src).unwrap();
    assert_eq!(del_rec.affected, 1);
    assert_eq!(del_rec.old_rows.len(), 1);
    assert!(del_rec.new_rows.is_empty());
    assert_eq!(del_rec.old_rows[0].get("title"), Some(&Cell::from_text("Updated 10")));

    // 5. Interactive `Transaction::execute_returning` + rollback leaves DB completely untouched!
    {
        let mut tx = db.transaction().unwrap();
        let tx_ins = tx
            .execute_returning(
                r#"insert docs { id: "r-tx-temp", uri: "ret://tx", wing: "sys", title: "Temp", body: "rollback me" }"#,
            )
            .unwrap();
        assert_eq!(tx_ins.affected, 1);
        assert_eq!(tx_ins.new_rows.len(), 1);
        let temp_hash = tx_ins.new_rows[0]
            .get("hash")
            .and_then(Cell::text)
            .unwrap()
            .to_string();
        let tx_upd = tx
            .execute_returning(&format!(
                r#"update docs [id == "r-tx-temp"] cas "{temp_hash}" {{ title: "Temp2" }}"#
            ))
            .unwrap();
        assert_eq!(tx_upd.old_rows[0].get("title"), Some(&Cell::from_text("Temp")));
        assert_eq!(tx_upd.new_rows[0].get("title"), Some(&Cell::from_text("Temp2")));
        tx.rollback().unwrap();
    }

    assert_eq!(
        db.run("docs | sort id | take all").unwrap().into_rows(),
        oracle.run("docs | sort id | take all").unwrap().into_rows(),
        "rolled back Transaction::execute_returning must match oracle"
    );

    // 6. Also verify `SharedTransaction::execute_returning` commit!
    drop(db);
    let shared = SharedDb::open(tmp.path()).unwrap();
    {
        let mut stx = shared.transaction().unwrap();
        let srec = stx
            .execute_returning(
                r#"insert docs { id: "r-shared", uri: "ret://sh", wing: "sys", title: "Shared", body: "committed" }"#,
            )
            .unwrap();
        assert_eq!(srec.affected, 1);
        assert_eq!(srec.new_rows[0].get("id"), Some(&Cell::from_text("r-shared")));
        stx.commit().unwrap();
    }
    oracle
        .run(r#"insert docs { id: "r-shared", uri: "ret://sh", wing: "sys", title: "Shared", body: "committed" }"#)
        .unwrap();
    assert_eq!(
        shared.run_read("docs | sort id | take all").unwrap().into_rows(),
        oracle.run("docs | sort id | take all").unwrap().into_rows()
    );
}

#[test]
fn qual_lin_0276_saturating_counter_arithmetic() {
    // Part A: In-memory `Db` near `u64::MAX` (`r#gen` & `next_id`).
    let mut db = Db::empty();
    db.store.r#gen = u64::MAX - 2;
    db.store.next_id = u64::MAX - 2;

    let mut observed_gens = Vec::new();
    // First 3 rows omit `id` to exercise `Store::alloc_id()` saturation (`MAX-2`, `MAX-1`, `MAX`).
    for i in 0..3 {
        db.run(&format!(
            r#"insert docs {{ uri: "sat://mem-{i}", title: "Sat {i}", body: "b{i}" }}"#
        ))
        .unwrap();
        observed_gens.push(db.r#gen());
    }
    assert_eq!(db.store.next_id, u64::MAX);

    // A 4th auto-ID insert at `next_id == u64::MAX` must NOT wrap to `id-0` — it saturates and
    // fails cleanly with `UniqueViolation`!
    let auto_exhaust = db
        .run(r#"insert docs { uri: "sat://exhaust", title: "Exhaust", body: "ex" }"#)
        .expect_err("auto-ID exhaustion at u64::MAX must not wrap to id-0");
    assert_eq!(auto_exhaust.code(), ErrorCode::UniqueViolation);
    assert_eq!(db.store.next_id, u64::MAX);

    // Explicit-ID mutations continue saturating `r#gen` cleanly at `u64::MAX` without overflow!
    for i in 3..6 {
        db.run(&format!(
            r#"insert docs {{ id: "sat-exp-{i}", uri: "sat://mem-{i}", title: "Sat {i}", body: "b{i}" }}"#
        ))
        .unwrap();
        observed_gens.push(db.r#gen());
    }
    assert_eq!(
        observed_gens,
        vec![
            u64::MAX - 1,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX
        ],
        "generation counter must saturate cleanly at u64::MAX without panic or wrap to 0"
    );
    assert_eq!(db.store.next_id, u64::MAX);

    // Interactive transaction near `u64::MAX` must also never panic or wrap!
    {
        let mut tx = db.transaction().unwrap();
        tx.run(r#"insert docs { id: "explicit-max", uri: "sat://tx", title: "Tx", body: "tx" }"#)
            .unwrap();
        assert_eq!(tx.db().r#gen(), u64::MAX);
        tx.commit().unwrap();
    }
    assert_eq!(db.r#gen(), u64::MAX);

    // Part B: Durable `Db` near `u64::MAX` across checkpoint + WAL mutations!
    let tmp = TempTestDir::new("lin0276");
    {
        let mut ddb = Db::open(tmp.path()).unwrap();
        ddb.store.r#gen = u64::MAX - 2;
        ddb.store.next_id = u64::MAX - 2;
        ddb.checkpoint().unwrap();

        ddb.run(r#"insert docs { id: "d-max-1", uri: "sat://d1", title: "D1", body: "d1" }"#)
            .unwrap();
        assert_eq!(ddb.r#gen(), u64::MAX - 1);

        ddb.run(r#"insert docs { id: "d-max-2", uri: "sat://d2", title: "D2", body: "d2" }"#)
            .unwrap();
        assert_eq!(ddb.r#gen(), u64::MAX);

        // At `u64::MAX`, further durable commits saturate at `u64::MAX` without overflow panic!
        ddb.run(r#"insert docs { id: "d-max-3", uri: "sat://d3", title: "D3", body: "d3" }"#)
            .unwrap();
        assert_eq!(ddb.r#gen(), u64::MAX);
    }
}

// ===========================================================================
// 14. `LIN-0357` (`D09`): Fallible Allocation Boundary Helpers
// ===========================================================================

#[test]
fn qual_lin_0357_fallible_allocation_boundaries() {
    assert_eq!(ErrorCode::ResourceLimitExceeded, ErrorCode::ResourceLimit);

    // 1. Valid bounded reservations succeed with exact capacity.
    let rows = try_alloc_rows(32, 64 * 1024).expect("valid try_alloc_rows");
    assert!(rows.capacity() >= 32);
    let bytes = try_alloc_bytes(4096, 64 * 1024).expect("valid try_alloc_bytes");
    assert!(bytes.capacity() >= 4096);

    // 2. Exceeding `max_bytes` fails cleanly with `ErrorCode::ResourceLimitExceeded` (`ResourceLimit`).
    let err_r = try_alloc_rows(10_000, 1024).expect_err("must reject row count over max_bytes");
    assert_eq!(err_r.code(), ErrorCode::ResourceLimitExceeded);

    let err_b = try_alloc_bytes(10_000, 1024).expect_err("must reject byte len over max_bytes");
    assert_eq!(err_b.code(), ErrorCode::ResourceLimitExceeded);

    // 3. `usize::MAX` arithmetic overflow fails cleanly without panic or abort.
    let err_ovf = try_alloc_rows(usize::MAX, usize::MAX).expect_err("usize::MAX rows must fail");
    assert_eq!(err_ovf.code(), ErrorCode::ResourceLimitExceeded);

    // 4. Huge unbacked OS allocation (`isize::MAX as usize` with `max_bytes = usize::MAX`)
    // exercises `Vec::try_reserve_exact` and returns `ErrorCode::AllocationFailure` WITHOUT aborting!
    let err_oom =
        try_alloc_bytes(isize::MAX as usize, usize::MAX).expect_err("huge reserve must return Err");
    assert_eq!(err_oom.code(), ErrorCode::AllocationFailure);

    // 5. Untrusted `LINIPC01` columnar IPC stream with forged 512 MiB frame length is rejected cleanly!
    let mut forged_ipc = Vec::new();
    forged_ipc.extend_from_slice(b"LINIPC01");
    forged_ipc.extend_from_slice(&1u32.to_le_bytes()); // batch_count = 1
    forged_ipc.extend_from_slice(&(512u32 * 1024 * 1024).to_le_bytes()); // frame_len > 64 MiB limit
    forged_ipc.extend_from_slice(&[0u8; 16]);
    let ipc_limits = lin::io_formats::ImportLimits {
        max_total_bytes: 64 * 1024 * 1024,
        ..lin::io_formats::ImportLimits::default()
    };
    let ipc_err = lin::io_formats::import_columnar_ipc_batches(&mut forged_ipc.as_slice(), &ipc_limits)
        .expect_err("forged huge IPC frame must be rejected");
    assert_eq!(ipc_err.code(), ErrorCode::ResourceLimitExceeded);
}

// ===========================================================================
// 15. `LIN-0936` (`D24`): Opt-In Bounded Fuzzy Term Matching (`search_fuzzy`)
// ===========================================================================

#[test]
fn qual_lin_0936_fts_bounded_fuzzy_search() {
    assert_eq!(bounded_levenshtein("postgres", "postgres", 2, 1), Some(0));
    assert_eq!(bounded_levenshtein("postgres", "postgers", 2, 1), Some(2));
    assert_eq!(bounded_levenshtein("postgres", "postgras", 1, 1), Some(1));
    assert_eq!(bounded_levenshtein("postgres", "xostgres", 1, 1), None); // prefix_lock=1 blocks first-char mismatch
    assert_eq!(bounded_levenshtein("ёжик", "ёжык", 1, 1), Some(1)); // Unicode Cyrillic support

    let mut db = Db::empty();
    let docs = [
        ("d0", "postgresql durability architecture", "exact match target"),
        ("d1", "postgrasql migration notes", "one edit substitution"),
        ("d2", "postgersql replication log", "two edit transposition"),
        ("d3", "unrelated networking topic", "completely different tokens"),
        ("d4", "алгоритм консенсуса", "unicode russian document"),
    ];
    for (id, title, body) in docs {
        db.run(&format!(
            r#"insert docs {{ id: "{id}", uri: "fz://{id}", title: "{title}", body: "{body}" }}"#
        ))
        .unwrap();
    }

    // 1. Default `search lex` contract MUST remain strictly exact/prefix (never matches typo `"postgrasql"` -> `"postgresql"`):
    let strict_hits = db
        .run(r#"docs | search lex "postgrxsql" | { id }"#)
        .unwrap()
        .into_rows();
    assert!(
        strict_hits.is_empty(),
        "default `search lex` must NOT perform implicit fuzzy matching"
    );

    // 2. Opt-in `FtsIndex::search_fuzzy` with `max_edits = 1`:
    let fts = db.store.fts_index("docs").expect("docs FtsIndex");
    let cfg_d1 = FuzzySearchConfig {
        max_edits: 1,
        min_term_len: 4,
        prefix_lock: 2,
        max_expanded_terms: 16,
    };
    // Query `"postgresql"`: matches `d0` (exact, distance 0) AND `d1` (`"postgrasql"`, distance 1),
    // with `d0` ranked strictly above `d1`, and `d2` (`"postgersql"`, distance 2) excluded!
    let hits_d1 = fts.search_fuzzy("postgresql", &cfg_d1, 10);
    assert_eq!(hits_d1.len(), 2, "expected d0 (exact) and d1 (dist 1): {hits_d1:?}");
    assert_eq!(hits_d1[0].0, 0, "exact match d0 must rank #1");
    assert_eq!(hits_d1[1].0, 1, "1-edit match d1 must rank #2");
    assert!(hits_d1[0].1 > hits_d1[1].1, "exact-match boost must beat 1-edit match");

    // 3. With `max_edits = 2`, `d2` (distance 2) is also included and ranked `d0 > d1 > d2`!
    let cfg_d2 = FuzzySearchConfig {
        max_edits: 2,
        min_term_len: 4,
        prefix_lock: 2,
        max_expanded_terms: 16,
    };
    let hits_d2 = fts.search_fuzzy("postgresql", &cfg_d2, 10);
    assert_eq!(hits_d2.len(), 3, "expected d0, d1, d2: {hits_d2:?}");
    assert_eq!(hits_d2[0].0, 0);
    assert_eq!(hits_d2[1].0, 1);
    assert_eq!(hits_d2[2].0, 2);
    assert!(hits_d2[1].1 > hits_d2[2].1, "1-edit match must beat 2-edit match");

    // 4. Unicode fuzzy query (`"алгоритн"` -> `"алгоритм"`, distance 1):
    let uni_hits = fts.search_fuzzy("алгоритн", &cfg_d1, 5);
    assert_eq!(uni_hits.len(), 1);
    assert_eq!(uni_hits[0].0, 4);

    // 5. `min_term_len` & `max_expanded_terms` bounds respected deterministically:
    let cfg_short = FuzzySearchConfig {
        max_edits: 2,
        min_term_len: 20, // longer than `"postgresql"` -> exact only!
        prefix_lock: 1,
        max_expanded_terms: 4,
    };
    let exact_only = fts.search_fuzzy("postgresql", &cfg_short, 10);
    assert_eq!(exact_only.len(), 1);
    assert_eq!(exact_only[0].0, 0);
}

// ===========================================================================
// 16. `LIN-1111`, `LIN-1115`, `LIN-1116` (`D28`):
//     Embedder Concurrency Limiter, RPC Timeout & Strict Remote Failure Cleanup
// ===========================================================================

struct SlowControllableEmbedder {
    dim: usize,
    delay: Duration,
    fail_on_call: Option<usize>,
    calls: AtomicUsize,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
}

impl SlowControllableEmbedder {
    fn new(dim: usize, delay: Duration, fail_on_call: Option<usize>) -> Self {
        Self {
            dim,
            delay,
            fail_on_call,
            calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }
}

impl Embedder for SlowControllableEmbedder {
    fn id(&self) -> &str {
        "mock-remote/8"
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, text: &str) -> Arc<[f32]> {
        self.try_embed_strict(text)
            .unwrap_or_else(|_| Arc::from(vec![0.0f32; self.dim]))
    }

    fn try_embed_strict(&self, text: &str) -> Result<Arc<[f32]>, Error> {
        let cur = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak.fetch_max(cur, Ordering::Relaxed);
        let call_idx = self.calls.fetch_add(1, Ordering::AcqRel);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        if self.fail_on_call == Some(call_idx) {
            return Err(Error::runtime("simulated remote HTTP 500 Internal Server Error"));
        }
        let mut v = vec![0.0f32; self.dim];
        v[0] = (text.len().max(1)) as f32;
        v[1] = 1.0;
        Ok(Arc::from(v))
    }
}

#[test]
fn qual_lin_1111_1115_1116_safe_embedder_wrapper() {
    // --- LIN-1115: Bounded concurrency limiter (`active_in_flight <= 3`) ---
    let inner = SlowControllableEmbedder::new(8, Duration::from_millis(20), None);
    let safe = Arc::new(
        SafeEmbedderWrapper::new(inner, 4096, 1024 * 1024).with_max_concurrency(3),
    );
    let bar = Arc::new(Barrier::new(12));
    let mut threads = Vec::new();
    for t in 0..12 {
        let s = Arc::clone(&safe);
        let b = Arc::clone(&bar);
        threads.push(std::thread::spawn(move || {
            b.wait();
            s.try_embed_strict(&format!("concurrent text {t}")).unwrap()
        }));
    }
    for th in threads {
        assert_eq!(th.join().unwrap().len(), 8);
    }
    assert!(
        safe.peak_in_flight() <= 3 && safe.peak_in_flight() >= 2,
        "SafeEmbedderWrapper peak_in_flight={} violated concurrency cap 3",
        safe.peak_in_flight()
    );
    assert_eq!(safe.inner().peak.load(Ordering::Acquire), safe.peak_in_flight());
    assert_eq!(safe.active_in_flight(), 0);

    // --- LIN-1116: Timeout enforcement in `SafeEmbedderWrapper` ---
    let stalled = SafeEmbedderWrapper::new(
        SlowControllableEmbedder::new(8, Duration::from_millis(180), None),
        4096,
        1024 * 1024,
    )
    .with_max_concurrency(1)
    .with_timeout(Duration::from_millis(50));
    let timeout_err = stalled
        .try_embed_strict("slow query")
        .expect_err("SafeEmbedderWrapper must enforce timeout");
    assert_eq!(timeout_err.code(), ErrorCode::DeadlineExceeded);
    assert_eq!(stalled.active_in_flight(), 0);

    // --- LIN-1111: Strict remote embedder mid-batch failure rolls back Db transaction cleanly! ---
    let failing = Arc::new(
        SafeEmbedderWrapper::new(
            SlowControllableEmbedder::new(8, Duration::ZERO, Some(2)), // fails on 3rd row!
            4096,
            1024 * 1024,
        )
        .with_max_concurrency(4)
        .with_strict_mode(true),
    );
    let tmp = TempTestDir::new("lin1111-safe");
    let mut db = Db::open(tmp.path()).unwrap().with_embedder(failing.clone());
    db.run("col notes_vec { id: text, body: text, embedding: vec[8]@mock-remote }")
        .unwrap();
    // Baseline committed row (`call_idx == 0`)
    db.run(r#"insert notes_vec { id: "n-0", body: "baseline ok" }"#)
        .unwrap();

    // Multi-row transaction where item #2 (`call_idx == 2`) fails mid-batch:
    {
        let mut tx = db.transaction().unwrap();
        let res = tx.run(
            r#"insert notes_vec [
                { id: "n-1", body: "batch item one" },
                { id: "n-2", body: "batch item two fails" },
                { id: "n-3", body: "batch item three" }
            ]"#,
        );
        assert!(
            res.is_err(),
            "strict remote embedder failure mid-batch must return Err"
        );
    }
    assert_eq!(failing.active_in_flight(), 0);

    // Verify 0 partial rows leaked into memory or disk!
    let rows = db.run("notes_vec | sort id | take all").unwrap().into_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("id"), Some(&Cell::from_text("n-0")));
}

#[cfg(feature = "embed-ollama")]
#[test]
fn qual_lin_1111_1115_1116_ollama_remote_http_qualification() {
    use lin::OllamaEmbedder;

    // 1. `LIN-1116`: Deliberately stalled local TCP listener (accepts socket, never responds) -> RPC timeout!
    {
        let stalled_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = stalled_listener.local_addr().unwrap();
        let hold_open = std::thread::spawn(move || {
            if let Ok((_sock, _)) = stalled_listener.accept() {
                std::thread::sleep(Duration::from_millis(450));
            }
        });

        let emb = OllamaEmbedder::with_timeout(
            format!("http://{addr}"),
            "nomic-embed-text/4",
            Duration::from_millis(120),
        )
        .unwrap()
        .with_max_concurrency(2)
        .with_strict_mode(true);

        let t0 = Instant::now();
        let err = emb
            .try_embed_strict("stalled rpc probe")
            .expect_err("stalled TCP listener must time out");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "OllamaEmbedder::with_timeout hung for {:?}",
            t0.elapsed()
        );
        assert!(err.message.contains("ollama embed"), "unexpected err: {err}");
        assert_eq!(emb.active_in_flight(), 0);
        let _ = hold_open.join();
    }

    // 2. `LIN-1115`: Multi-threaded HTTP load against `OllamaEmbedder::with_max_concurrency(3)`!
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for _ in 0..9 {
                let (mut stream, _) = listener.accept().unwrap();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf);
                    std::thread::sleep(Duration::from_millis(25));
                    let body = r#"{"embedding":[0.5,0.5,0.5,0.5]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });

        let emb = Arc::new(
            OllamaEmbedder::with_timeout(
                format!("http://{addr}"),
                "nomic-embed-text/4",
                Duration::from_secs(3),
            )
            .unwrap()
            .with_max_concurrency(3),
        );
        let bar = Arc::new(Barrier::new(9));
        let mut workers = Vec::new();
        for i in 0..9 {
            let e = Arc::clone(&emb);
            let b = Arc::clone(&bar);
            workers.push(std::thread::spawn(move || {
                b.wait();
                e.try_embed_strict(&format!("doc {i}")).unwrap()
            }));
        }
        for w in workers {
            assert_eq!(w.join().unwrap().len(), 4);
        }
        srv.join().unwrap();
        assert!(
            emb.peak_in_flight() <= 3 && emb.peak_in_flight() >= 2,
            "OllamaEmbedder peak_in_flight={} violated cap 3",
            emb.peak_in_flight()
        );
        assert_eq!(emb.active_in_flight(), 0);
    }

    // 3. `LIN-1111`: Mid-batch HTTP 500 AND connection reset during Db transaction -> 0 partial rows!
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let req_seq = Arc::new(AtomicUsize::new(0));
        let req_seq_srv = Arc::clone(&req_seq);

        // Serve 7 requests:
        // req 0 -> 200 OK (seed row)
        // req 1 -> 200 OK, req 2 -> HTTP 500 (aborts tx #1!)
        // req 3 -> 200 OK, req 4 -> abrupt TCP close / connection reset (aborts tx #2!)
        // req 5, 6 -> 200 OK (tx #3 commits!)
        let srv = std::thread::spawn(move || {
            for _ in 0..7 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let idx = req_seq_srv.fetch_add(1, Ordering::AcqRel);
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                match idx {
                    2 => {
                        let body = r#"{"error":"model overloaded"}"#;
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    4 => {
                        // Abrupt drop / EOF mid-status line!
                        let _ = stream.write_all(b"HTTP/1.1 ");
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                    _ => {
                        let body = r#"{"embedding":[0.6,0.8,0.0,0.0]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
            }
        });

        let emb = Arc::new(
            OllamaEmbedder::with_timeout(
                format!("http://{addr}"),
                "nomic-embed-text/4",
                Duration::from_secs(3),
            )
            .unwrap()
            .with_max_concurrency(2)
            .with_strict_mode(true),
        );

        let tmp = TempTestDir::new("lin1111-ollama");
        let mut db = Db::open(tmp.path()).unwrap().with_embedder(emb.clone());
        db.run("col remote_docs { id: text, body: text, embedding: vec[4]@nomic-embed-text }")
            .unwrap();
        db.run(r#"insert remote_docs { id: "r-0", body: "seed zero" }"#)
            .unwrap();

        // Tx #1: fails on HTTP 500 at 2nd item of batch!
        {
            let mut tx = db.transaction().unwrap();
            let err500 = tx
                .run(
                    r#"insert remote_docs [
                        { id: "r-1", body: "ok item" },
                        { id: "r-2", body: "triggers 500" },
                        { id: "r-3", body: "never reached" }
                    ]"#,
                )
                .expect_err("HTTP 500 mid-batch must fail strict OllamaEmbedder");
            assert!(err500.message.contains("500"), "unexpected error: {err500}");
        }
        assert_eq!(db.scalar("remote_docs | count").unwrap(), Cell::Int(1));

        // Tx #2: fails on abrupt connection reset at 2nd item of batch!
        {
            let mut tx = db.transaction().unwrap();
            assert!(
                tx.run(
                    r#"insert remote_docs [
                        { id: "r-4", body: "ok item" },
                        { id: "r-5", body: "triggers reset" }
                    ]"#
                )
                .is_err(),
                "connection reset mid-batch must fail strict OllamaEmbedder"
            );
        }
        assert_eq!(db.scalar("remote_docs | count").unwrap(), Cell::Int(1));
        assert_eq!(emb.active_in_flight(), 0);

        // Tx #3: healthy 2-row batch commits and persists cleanly!
        {
            let mut tx = db.transaction().unwrap();
            tx.run(
                r#"insert remote_docs [
                    { id: "r-6", body: "healthy six" },
                    { id: "r-7", body: "healthy seven" }
                ]"#,
            )
            .unwrap();
            tx.commit().unwrap();
        }
        srv.join().unwrap();
        assert_eq!(emb.active_in_flight(), 0);

        drop(db);
        let mut reopened = Db::open(tmp.path()).unwrap();
        let ids: Vec<String> = reopened
            .run("remote_docs | sort id | { id } | take all")
            .unwrap()
            .into_rows()
            .into_iter()
            .map(|r| r.get("id").unwrap().text().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["r-0", "r-6", "r-7"]);
    }
}

// ===========================================================================
// 17. `LIN-1133`, `LIN-1134` (`D29`):
//     GPU `map_async` Failure & Cancellation Cleanup on Apple Silicon Metal
// ===========================================================================

#[cfg(feature = "gpu")]
#[test]
fn qual_lin_1133_1134_gpu_readback_fault_and_cancel_cleanup() {
    use lin::{GpuCancelToken, GpuCompute, GpuReadbackFaultMode};

    let gpu = GpuCompute::new().expect("Apple Silicon Metal GpuCompute::new() must succeed");
    assert_eq!(gpu.readback_fault_mode(), GpuReadbackFaultMode::None);

    let query = [1.0f32, 0.0, 0.0, 0.0, 0.5, -0.5, 0.25, 0.75];
    let v0 = [1.0f32, 0.0, 0.0, 0.0, 0.5, -0.5, 0.25, 0.75];
    let v1 = [0.0f32, 1.0, 0.0, 0.0, -0.5, 0.5, 0.75, -0.25];
    let v2 = [0.5f32, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5];
    let vecs: Vec<&[f32]> = vec![&v0, &v1, &v2];

    // Independent CPU cosine oracle (`G-VERIFY`):
    let cpu_oracle: Vec<f32> = vecs
        .iter()
        .map(|v| lin::cosine(&query, v) as f32)
        .collect();

    // Baseline GPU execution matches CPU oracle.
    let base_scores = gpu.cosine_batch(&query, &vecs).unwrap();
    for (g, c) in base_scores.iter().zip(&cpu_oracle) {
        assert!((g - c).abs() < 1e-5, "baseline GPU {g} != CPU {c}");
    }

    let query_bytes: Vec<u8> = query.iter().flat_map(|x| x.to_le_bytes()).collect();
    let uploaded = gpu.storage_buffer(&query_bytes).unwrap();

    // --- LIN-1133: Inject `FailMapAsync` & `FailCallbackMissing` on `cosine_batch` & `read_buffer` ---
    for mode in [
        GpuReadbackFaultMode::FailMapAsync,
        GpuReadbackFaultMode::FailCallbackMissing,
    ] {
        gpu.set_readback_fault_mode(mode);
        assert_eq!(gpu.readback_fault_mode(), mode);

        let err_cos = gpu
            .cosine_batch(&query, &vecs)
            .expect_err("injected map_async fault must fail cosine_batch cleanly");
        assert_eq!(err_cos.code(), ErrorCode::Gpu, "unexpected code: {err_cos}");

        let err_rb = gpu
            .read_buffer(&uploaded)
            .expect_err("injected map_async fault must fail read_buffer cleanly");
        assert_eq!(err_rb.code(), ErrorCode::Gpu, "unexpected code: {err_rb}");
    }
    gpu.set_readback_fault_mode(GpuReadbackFaultMode::None);

    // Immediately reuse the SAME `GpuCompute` instance & pooled readback buffers!
    // If `GpuReadbackGuard` failed to call `buffer.unmap()`, wgpu's error scope would trap a
    // validation error when encoding `copy_buffer_to_buffer` onto a still-mapped pooled buffer!
    let recovered_scores = gpu
        .cosine_batch(&query, &vecs)
        .expect("pooled readback buffer must be cleanly unmapped after LIN-1133 fault");
    for (g, c) in recovered_scores.iter().zip(&cpu_oracle) {
        assert!((g - c).abs() < 1e-5, "recovered GPU {g} != CPU {c}");
    }
    let raw_bytes = gpu
        .read_buffer(&uploaded)
        .expect("read_buffer must succeed cleanly after LIN-1133 fault");
    assert_eq!(raw_bytes.len(), query.len() * 4);

    // --- LIN-1134: Cooperative cancellation pre-flight AND while mapped (`arm_cancel_while_mapped`) ---
    // Case A: Pre-cancelled token
    let pre_tok = GpuCancelToken::new();
    pre_tok.cancel();
    assert!(pre_tok.is_cancelled());
    let pre_err = gpu
        .cosine_batch_cancellable(&query, &vecs, Some(&pre_tok))
        .expect_err("pre-cancelled token must abort cosine_batch_cancellable");
    assert_eq!(pre_err.code(), ErrorCode::Canceled);

    // Case B: Cancelled WHILE buffer is mapped (`arm_cancel_while_mapped`) on both `cosine_batch` & `read_buffer`!
    let mapped_tok1 = GpuCancelToken::new();
    mapped_tok1.arm_cancel_while_mapped();
    let map_cancel_err1 = gpu
        .cosine_batch_cancellable(&query, &vecs, Some(&mapped_tok1))
        .expect_err("cancel while mapped must abort cosine_batch_cancellable cleanly");
    assert_eq!(map_cancel_err1.code(), ErrorCode::Canceled);
    assert!(mapped_tok1.is_cancelled());

    let mapped_tok2 = GpuCancelToken::new();
    mapped_tok2.arm_cancel_while_mapped();
    let map_cancel_err2 = gpu
        .read_buffer_cancellable(&uploaded, Some(&mapped_tok2))
        .expect_err("cancel while mapped must abort read_buffer_cancellable cleanly");
    assert_eq!(map_cancel_err2.code(), ErrorCode::Canceled);

    // Verify pooled readback buffer was deterministically unmapped on drop of `GpuReadbackGuard`
    // by running 5 consecutive clean dispatches + readbacks on the same `GpuCompute`!
    for _ in 0..5 {
        let post_cancel_scores = gpu
            .cosine_batch_cancellable(&query, &vecs, None)
            .expect("clean dispatch after cancelled mapped readback must succeed with 0 wgpu errors");
        for (g, c) in post_cancel_scores.iter().zip(&cpu_oracle) {
            assert!((g - c).abs() < 1e-5);
        }
        let post_rb = gpu
            .read_buffer_cancellable(&uploaded, None)
            .expect("clean read_buffer after cancelled mapped readback must succeed");
        let decoded_f32: Vec<f32> = post_rb
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(decoded_f32, query);
    }
}
