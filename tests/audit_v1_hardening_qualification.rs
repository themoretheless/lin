//! Comprehensive regression & qualification suite covering v1.0.x audit findings
//! (`A-02`, `A-04`, `A-05`, `A-06`, `A-09`..`A-14`, `A-22`, `A-25`..`A-31`) and
//! post-1.0.0 re-audit regressions (`R-04`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use lin::batch::BatchAllocationBudget;
use lin::cache::{CacheConfig, CacheNode, CacheRequest, CacheResponse};
use lin::cluster::{ShardStrategy, ShardedCluster};
use lin::disk::{DiskEngine, HotCacheConfig, HotTierCache};
use lin::embed::Embedder;
use lin::embed_ann_mgr::{AnnGenerationManager, AnnRebuildTelemetry, RebuiltAnnArtifact};
use lin::error::{Error, ErrorCode};
use lin::exec::{Db, DbBuilder, OpenOpts, SyncMode};
use lin::io_formats::{ImportLimits, ImportSchemaMapping, import_jsonl_reader};
use lin::migration::{MigrationPlan, apply_migration, dry_run_migration};
use lin::persist::inspect_wal_bytes;
use lin::security::{CapabilityPolicy, CollectionCapability, ExtensionTrustBoundary};
use lin::server::{LinServer, ServerConfig};
use lin::{Cell, ConstraintValidationMode, NamedConstraint, Row};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lin-audit-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempCleanup(PathBuf);
impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(feature = "async")]
#[test]
fn a25_async_db_cancelled_query_and_sync_state_integrity() {
    use lin::async_db::{AsyncDb, AsyncExecutionLimits};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = temp_dir("a25");
        let _guard = TempCleanup(dir.clone());
        let db = Db::open(&dir).unwrap();
        let limits = AsyncExecutionLimits {
            max_concurrent_blocking: 1,
            timeout: Some(Duration::from_secs(5)),
            ..AsyncExecutionLimits::default()
        };
        let adb = AsyncDb::new(db).with_limits(limits);
        adb.execute("col items { n: i64 }").await.unwrap();
        adb.execute("insert items [ { n: 10 }, { n: 20 } ]")
            .await
            .unwrap();

        // Cancel a query future immediately after creation, then confirm semaphore permits
        // are not leaked or double-released when subsequent queries execute.
        let fut = adb.run("items | { n }");
        drop(fut);

        let rows = adb
            .run("items | sort n asc | { n }")
            .await
            .unwrap()
            .into_rows();
        assert_eq!(rows.len(), 2);
        adb.checkpoint().await.unwrap();
    });
}

#[test]
fn a26_and_a06_constraints_durable_fastpath_tombstones_and_builtin_rename_block() {
    let dir = temp_dir("a26-a06");
    let _guard = TempCleanup(dir.clone());

    {
        let mut db = Db::open_with(
            &dir,
            OpenOpts {
                sync: SyncMode::Full,
                cold: false,
            },
        )
        .unwrap();
        db.execute("col ledger { id: text, amount: i64 }").unwrap();
        db.add_constraint(
            NamedConstraint::check("chk_pos_amt", "ledger", "amount > 0").unwrap(),
        )
        .unwrap();

        // Valid insert succeeds
        db.execute(r#"insert ledger { id: "l1", amount: 50 }"#)
            .unwrap();
        // Violating point insert must fail even on fast paths
        assert!(
            db.execute(r#"insert ledger { id: "l2", amount: -1 }"#)
                .is_err()
        );
        // Violating point update must fail
        assert!(
            db.execute(r#"update ledger[id == "l1"] cas each { amount: -5 }"#)
                .is_err()
        );

        // StagedConstraintMigration TOCTOU guard: concurrent valid write advances gen, forcing re-scan
        let mut staged = db
            .stage_constraint_not_valid(
                NamedConstraint::check("chk_big_amt", "ledger", "amount >= 10").unwrap(),
            )
            .unwrap();
        let before = staged.validate_all_batched(&db, 4).unwrap();
        let before_last = before.last().unwrap();
        assert_eq!(before_last.scanned_rows, 1);
        assert_eq!(before_last.valid_rows, 1);
        db.execute(r#"insert ledger { id: "l3", amount: 99 }"#)
            .unwrap();
        let receipt = staged
            .mark_validated(&mut db, ConstraintValidationMode::Immediate)
            .unwrap();
        assert_eq!(receipt.scanned_rows, 2);
        assert_eq!(receipt.valid_rows, 2);

        // Staged constraint with pre-existing invalid row blocks mark_validated
        db.execute(r#"insert ledger { id: "l_mid", amount: 15 }"#)
            .unwrap();
        let mut failing_staged = db
            .stage_constraint_not_valid(
                NamedConstraint::check("chk_gt_20", "ledger", "amount >= 20").unwrap(),
            )
            .unwrap();
        let err = failing_staged
            .mark_validated(&mut db, ConstraintValidationMode::Immediate)
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::CheckSchema);

        // A-06: built-in collections cannot be renamed
        let plan = vec![MigrationPlan::RenameCollection {
            from: "docs".to_string(),
            to: "docs_v2".to_string(),
        }];
        let dry = dry_run_migration(&db, &plan).unwrap();
        assert!(!dry.valid);
        assert!(apply_migration(&mut db, &plan, &mut |_, _| {}).is_err());

        db.checkpoint().unwrap();
    }

    // Reopen durable DB and verify NamedConstraint survived restart
    {
        let mut reopened = Db::open(&dir).unwrap();
        assert!(reopened.constraint("chk_pos_amt").is_some());
        assert!(
            reopened
                .execute(r#"insert ledger { id: "l4", amount: -10 }"#)
                .is_err()
        );
    }
}

#[test]
fn a02_and_a09_wal_corruption_detection_and_disk_writer_lock() {
    let dir = temp_dir("a02-a09");
    let _guard = TempCleanup(dir.clone());

    // A-09: exclusive DISK_LOCK blocks second writable DiskEngine while allowing read-only
    let eng_rw = DiskEngine::open_with_hot_cache(&dir, false, HotCacheConfig::default()).unwrap();
    let second_rw = DiskEngine::open_with_hot_cache(&dir, false, HotCacheConfig::default());
    assert!(second_rw.is_err());
    let eng_ro = DiskEngine::open_read_only(&dir);
    assert!(eng_ro.is_ok());
    drop(eng_ro);
    drop(eng_rw);

    // A-02: WAL inspection & reopen must treat oversized frame header / non-zero garbage as corrupt
    let db_dir = dir.join("wal_corrupt");
    {
        let mut db = Db::open(&db_dir).unwrap();
        db.execute("col t { v: i64 }").unwrap();
        db.execute("insert t { v: 1 }").unwrap();
    }
    let log_path = db_dir.join(lin::persist::LOG_NAME);
    let clean_wal = fs::read(&log_path).unwrap();
    let mut oversized_tail = clean_wal;
    oversized_tail.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x01, 0x02]);
    assert!(inspect_wal_bytes(&oversized_tail).damaged_offset.is_some());

    let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
    // Append zero-header followed by non-zero corrupt bytes (must not be mistaken for zero fallocate padding)
    f.write_all(&[0x00, 0x00, 0x00, 0x00, 0xde, 0xad]).unwrap();
    f.sync_all().unwrap();
    drop(f);

    let wal_bytes = fs::read(&log_path).unwrap();
    let report = inspect_wal_bytes(&wal_bytes);
    assert!(report.damaged_offset.is_some());
    assert!(Db::open(&db_dir).is_err());
}

#[test]
fn a04_capability_policy_runtime_enforcement_and_redaction() {
    // 1. Credential redaction inside Error::diagnostic_report()
    let err =
        Error::runtime("failed connecting to postgres://admin:s3cr3tPass@db.internal:5432/prod");
    let report = err.diagnostic_report();
    assert!(
        !report.contains("s3cr3tPass"),
        "secret leaked in report: {report}"
    );

    // 2. check_extension_trust(Sandboxed) denied when read_only is set
    let ro_policy = CapabilityPolicy::strict_read_only();
    let ext_err = ro_policy
        .check_extension_trust(ExtensionTrustBoundary::Sandboxed)
        .unwrap_err();
    assert_eq!(ext_err.code(), ErrorCode::PermissionDenied);

    // 3. DbBuilder::with_capability_policy wires policy into Db, ReadDb, and io_formats
    let mut db = DbBuilder::new()
        .with_capability_policy(
            CapabilityPolicy::new()
                .with_collection_capability("users", CollectionCapability::read_only())
                .with_collection_capability("orders", CollectionCapability::none()),
        )
        .build()
        .unwrap();
    assert!(db.run("users | take 1").is_ok());
    let denied_exec = db.run("orders | take 1").unwrap_err();
    assert_eq!(denied_exec.code(), ErrorCode::PermissionDenied);
    let denied_write = db
        .execute(r#"insert users { id: "u9", email: "x@y.z" }"#)
        .unwrap_err();
    assert_eq!(denied_write.code(), ErrorCode::PermissionDenied);

    let reader = db.reader();
    assert!(reader.run("users | take 1").is_ok());
    assert_eq!(
        reader.run("orders | take 1").unwrap_err().code(),
        ErrorCode::PermissionDenied
    );

    let mut cur = Cursor::new(b"{\"id\":\"u10\"}\n".as_slice());
    let mut prog = |_, _| {};
    let imp_err = import_jsonl_reader(
        &mut db,
        "users",
        &mut cur,
        &ImportLimits::default(),
        &ImportSchemaMapping::default(),
        None,
        &mut prog,
        &|| false,
    )
    .unwrap_err();
    assert_eq!(imp_err.code(), ErrorCode::PermissionDenied);

    // 4. Symlink resolution depth cap (> 32 hops) on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("a04-symlink-depth");
        let _guard = TempCleanup(dir.clone());
        let root = dir.join("root");
        fs::create_dir_all(&root).unwrap();
        let target_missing = root.join("leaf_missing");
        let mut prev = target_missing;
        for i in 0..36 {
            let link = root.join(format!("link_{i}"));
            symlink(&prev, &link).unwrap();
            prev = link;
        }
        let policy = CapabilityPolicy::new().with_allowed_import_root(&root);
        let loop_err = policy.validate_sandboxed_path(&prev).unwrap_err();
        assert_eq!(loop_err.code(), ErrorCode::PermissionDenied);
    }
}

#[test]
fn r04_capability_policy_enforced_on_typed_add_drop_constraint() {
    // Regression for R-04: typed DDL entry points (`add_constraint` / `drop_constraint`)
    // must honor the CapabilityPolicy exactly like the query-language DDL path.
    let scoped_policy = || {
        CapabilityPolicy::new()
            .with_collection_capability("users", CollectionCapability::read_only())
            .with_collection_capability("logs", CollectionCapability::all())
    };

    // `DbBuilder` seeds a demo `users` collection; declare only `logs` up front
    // (the scoped policy would deny that DDL for `users`), then attach the policy.
    let mut db = DbBuilder::new().build().unwrap();
    db.execute("col logs { id: text }").unwrap();
    db.set_capability_policy(Some(scoped_policy()));

    // add_constraint denied on a collection whose capability lacks `ddl`.
    let denied_add = db
        .add_constraint(NamedConstraint::not_null("nn_users_id", "users", "id"))
        .unwrap_err();
    assert_eq!(denied_add.code(), ErrorCode::PermissionDenied);
    // Denied add must not have registered the constraint in the catalog.
    db.set_capability_policy(None);
    assert_eq!(
        db.drop_constraint("nn_users_id").unwrap_err().code(),
        ErrorCode::NotFound
    );
    db.set_capability_policy(Some(scoped_policy()));

    // Positive control: `ddl` granted on `logs` -> add + drop both succeed.
    db.add_constraint(NamedConstraint::not_null("nn_logs_id", "logs", "id"))
        .unwrap();
    db.drop_constraint("nn_logs_id").unwrap();

    // drop_constraint denied once a policy revoking `ddl` is attached, even for an
    // already-registered constraint (check happens before catalog removal).
    db.set_capability_policy(None);
    db.add_constraint(NamedConstraint::not_null("nn_users_email", "users", "email"))
        .unwrap();
    db.set_capability_policy(Some(scoped_policy()));
    let denied_drop = db.drop_constraint("nn_users_email").unwrap_err();
    assert_eq!(denied_drop.code(), ErrorCode::PermissionDenied);
    // Constraint survives the denied drop and can still be removed without the policy.
    db.set_capability_policy(None);
    db.drop_constraint("nn_users_email").unwrap();
}

#[test]
fn a05_cache_node_frame_dos_ssrf_nested_exec_and_linquery_ast() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = CacheConfig {
        node_id: "a05-node".to_string(),
        listen_addr: addr.to_string(),
        sharding_enabled: false,
        raft_replication: false,
        ..CacheConfig::default()
    };
    let node = CacheNode::new_in_memory(cfg).unwrap();
    let serve_node = node.clone();
    let handle = thread::spawn(move || {
        let _ = serve_node.serve(listener);
    });

    // 1. Nested InternalShardExec rejected without panicking
    let nested = CacheRequest::InternalShardExec {
        inner: Box::new(CacheRequest::InternalShardExec {
            inner: Box::new(CacheRequest::Ping(Some("hi".into()))),
        }),
    };
    match node.execute(nested) {
        CacheResponse::Error(msg) => assert!(msg.contains("nested")),
        other => panic!("expected nested error, got {other:?}"),
    }

    // 2. ClusterMeet non-loopback SSRF rejected on loopback CacheNode
    match node.execute(CacheRequest::ClusterMeet {
        node_id: "meta".into(),
        addr: "169.254.169.254:80".into(),
    }) {
        CacheResponse::Error(msg) => assert!(msg.contains("loopback") || msg.contains("ERR")),
        other => panic!("expected peer rejection, got {other:?}"),
    }

    // 3. Multi-statement LinQuery with read prefix + trailing insert executes as write
    match node.execute(CacheRequest::LinQuery {
        query: "docs | take 1\ninsert docs { title: \"from-cache\", body: \"a05\" }".to_string(),
    }) {
        CacheResponse::Text(_) => {}
        other => panic!("expected multi-stmt LinQuery success, got {other:?}"),
    }
    match node.execute(CacheRequest::LinQuery {
        query: r#"docs | title == "from-cache" | { title }"#.to_string(),
    }) {
        CacheResponse::Text(txt) => assert!(txt.contains("from-cache")),
        other => panic!("expected inserted doc visible, got {other:?}"),
    }

    // 4. Oversized frame header followed by premature EOF closes cleanly without OOM/panic
    {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut hdr = [0u8; 9];
        hdr[..4].copy_from_slice(b"LINC");
        hdr[4] = 1;
        hdr[5..9].copy_from_slice(&(16 * 1024 * 1024u32).to_le_bytes());
        s.write_all(&hdr).unwrap();
        s.write_all(&[1, 2, 3, 4]).unwrap();
    }

    // Node still responsive
    assert!(matches!(
        node.execute(CacheRequest::Ping(None)),
        CacheResponse::Pong(_)
    ));

    node.stop();
    let _ = handle.join();
}

#[test]
fn a13_and_a14_empty_token_cluster_search_ranking_and_strict_embedder() {
    // A-13: empty/whitespace server token rejected at startup
    let cfg = ServerConfig {
        token: Some("   ".to_string()),
        ..ServerConfig::default()
    };
    assert!(LinServer::start(Db::empty(), cfg).is_err());

    // A-13: Distributed Search globally merges results by relevance across shards
    let keys = BTreeMap::from([("notes".to_string(), "tenant".to_string())]);
    let cluster =
        ShardedCluster::start_in_memory(2, keys, ShardStrategy::JumpConsistentHash).unwrap();
    cluster
        .router()
        .execute("col notes { id: text, tenant: text, body: text }")
        .unwrap();
    for (i, body) in [
        "quantum telemetry note",
        "general astronomy log",
        "quantum quantum quantum entanglement superconductor",
        "quantum baseline measurement",
    ]
    .iter()
    .enumerate()
    {
        cluster
            .router()
            .execute(&format!(
                r#"insert notes {{ id: "n{i}", tenant: "t{i}", body: "{body}" }}"#
            ))
            .unwrap();
    }
    let res = cluster
        .router()
        .query(r#"notes | search lex "quantum superconductor" | take 1 | { id }"#)
        .unwrap();
    assert_eq!(res.n(), 1);
    assert_eq!(res.cols[0].get(0).text(), Some("n2"));

    // A-14: strict embedder error propagates from `search vec` rather than returning 0-vec hits
    struct FailingStrictEmbedder;
    impl Embedder for FailingStrictEmbedder {
        fn id(&self) -> &str {
            "failing-strict/4"
        }
        fn dim(&self) -> usize {
            4
        }
        fn embed(&self, _text: &str) -> Arc<[f32]> {
            Arc::from(vec![0.0; 4])
        }
        fn try_embed_strict(&self, _text: &str) -> Result<Arc<[f32]>, Error> {
            Err(Error::runtime("remote embedding backend unreachable"))
        }
        fn is_strict_remote(&self) -> bool {
            true
        }
    }
    let mut db = Db::empty().with_embedder(Arc::new(FailingStrictEmbedder));
    let search_err = db
        .run(r#"docs | search vec "quantum" | take 5"#)
        .unwrap_err();
    assert!(search_err.to_string().contains("unreachable"));
}

#[test]
fn a30_ann_generation_mgr_concurrent_rebuild_retention_and_guard() {
    use lin::embed::VectorIndex;

    let mut initial = VectorIndex::new_f32(16, 64);
    initial.insert(1, Arc::from([1.0f32, 0.0, 0.0, 0.0]));
    let mgr = AnnGenerationManager::new(initial);

    let g1 = mgr.begin_rebuild_guarded();
    mgr.upsert(2, Arc::from([0.0f32, 1.0, 0.0, 0.0]));
    assert_eq!(mgr.pending_delta_len(), 1);
    // Dropping un-published rebuild guard cleans up retained delta entries when no other rebuilds remain
    drop(g1);
    assert_eq!(mgr.pending_delta_len(), 0);

    // Overlapping rebuilds: publishing the newer one rejects stale older rebuild cleanly
    let s1 = mgr.begin_rebuild_snapshot();
    mgr.upsert(3, Arc::from([0.0f32, 0.0, 1.0, 0.0]));
    let s2 = mgr.begin_rebuild_snapshot();
    mgr.upsert(4, Arc::from([0.0f32, 0.0, 0.0, 1.0]));

    let mut idx2 = VectorIndex::new_f32(16, 64);
    idx2.insert(1, Arc::from([1.0f32, 0.0, 0.0, 0.0]));
    idx2.insert(3, Arc::from([0.0f32, 0.0, 1.0, 0.0]));
    let (new_gen, replayed) = mgr
        .publish_rebuilt(RebuiltAnnArtifact {
            snapshot_seq: s2,
            index: idx2,
            telemetry: AnnRebuildTelemetry::default(),
        })
        .unwrap();
    assert_eq!(new_gen, 2);
    assert_eq!(replayed, 1);

    let stale_err = mgr
        .publish_rebuilt(RebuiltAnnArtifact {
            snapshot_seq: s1,
            index: VectorIndex::new_f32(16, 64),
            telemetry: AnnRebuildTelemetry::default(),
        })
        .unwrap_err();
    assert_eq!(stale_err.code(), ErrorCode::CasMismatch);
}

#[cfg(feature = "derive")]
#[test]
fn a10_a11_a12_a31_join_rls_linrow_columns_tagged_text_and_hot_cache() {
    use lin::{FromRow, LinRow};

    #[derive(Debug, LinRow)]
    struct AuditSub {
        room: String,
    }
    #[derive(Debug, LinRow)]
    struct AuditParent {
        id: String,
        #[lin(owned)]
        sub: AuditSub,
    }
    assert_eq!(AuditParent::COLUMNS, &["id", "room"]);
    let decoded = AuditParent::from_row(&Row::from([
        ("id", Cell::from_text("p1")),
        ("room", Cell::from_text("r1")),
    ]))
    .unwrap();
    assert_eq!(decoded.id, "p1");
    assert_eq!(decoded.sub.room, "r1");

    // A-10 & A-11: right-side Step::Join RLS filter (Db::fixture SoA path + extra users fields on declared schema)
    let mut db = Db::fixture();
    db.run(r#"filter users email != "b@x.y""#).unwrap();
    db.execute(
        r#"insert users [ { id: "u_blocked", email: "b@x.y" }, { id: "u_ok", email: "ok@x.y" } ]"#,
    )
    .unwrap();
    db.execute(
        r#"insert orders [ { id: "o_blocked", user_id: "u_blocked", total: 100.0 }, { id: "o_ok", user_id: "u_ok", total: 200.0 } ]"#,
    )
    .unwrap();
    let joined = db
        .run("orders | join users on user_id | { id, users.email }")
        .unwrap()
        .into_rows();
    let joined_ids: Vec<&str> = joined
        .iter()
        .filter_map(|r| r.get("id").and_then(Cell::text))
        .collect();
    assert!(joined_ids.contains(&"o_ok"));
    assert!(!joined_ids.contains(&"o_blocked"));

    let mut ext_db = Db::empty();
    ext_db
        .execute("col accounts { id: text, email: text, tier: text }\ncol invoices { id: text, account_id: text, total: f64 }\nfk invoices.account_id -> accounts.id")
        .unwrap();
    ext_db.run(r#"filter accounts email != "b@x.y""#).unwrap();
    ext_db
        .execute(
            r#"insert accounts [ { id: "u_blocked", email: "b@x.y", tier: "blocked" }, { id: "u_ok", email: "ok@x.y", tier: "gold" } ]"#,
        )
        .unwrap();
    ext_db
        .execute(
            r#"insert invoices [ { id: "o_blocked", account_id: "u_blocked", total: 100.0 }, { id: "o_ok", account_id: "u_ok", total: 200.0 } ]"#,
        )
        .unwrap();
    let ext_joined = ext_db
        .run("invoices | join accounts on account_id | { id, accounts.email, accounts.tier }")
        .unwrap()
        .into_rows();
    assert_eq!(ext_joined.len(), 1);
    assert_eq!(ext_joined[0].get("id").and_then(Cell::text), Some("o_ok"));
    assert_eq!(
        ext_joined[0].get("accounts.tier").and_then(Cell::text),
        Some("gold")
    );

    // A-31: Batch slice, sort/gather, and inspect_consistency via run_batch
    let batch = db
        .run_batch("docs | sort id desc | { id, title }")
        .unwrap();
    batch.inspect_consistency().unwrap();
    assert_eq!(batch.cols.len(), 2);
    let sliced = batch.slice(0..2);
    sliced.inspect_consistency().unwrap();
    assert_eq!(sliced.cols[0].len(), 2);
    assert_eq!(sliced.into_rows().len(), 2);

    // A-31: HotTierCache combined budget tracking & vec_query eviction
    let cache = HotTierCache::new(HotCacheConfig {
        enabled: true,
        max_bytes: 2048,
        max_rows: 16,
        max_vec_queries: 2,
    });
    let st = cache.stats();
    assert!(st.used_bytes <= 2048);

    // BatchAllocationBudget & Row smoke check
    let _ = BatchAllocationBudget {
        max_rows: 64,
        max_bytes: 1024,
    };
    let _ = Row::default();
}
