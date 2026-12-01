//! Per-token server roles (`A-04`): `admin`, `read-only`, and `replica` tokens bound via
//! `ServerConfig::token_roles`, enforced per connection through the session capability
//! policy (including the zero-parse execute fast path) and at the opcode level for
//! `OP_INSERT_BATCH` (admin only) and `OP_PULL_SYNC` (admin/replica only).

use lin::security::CapabilityPolicy;
use lin::{
    Cell, ClientOpts, Db, LinServer, RecordBatch, ServerClient, ServerConfig, ServerHandle,
    ServerRole,
};

const ADMIN_TOKEN: &str = "adm-secret";
const RO_TOKEN: &str = "ro-secret";
const REPLICA_TOKEN: &str = "rep-secret";

fn role_config() -> ServerConfig {
    ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: Some(ADMIN_TOKEN.into()),
        token_roles: vec![
            (RO_TOKEN.into(), ServerRole::ReadOnly),
            (REPLICA_TOKEN.into(), ServerRole::Replica),
        ],
        ..Default::default()
    }
}

fn start(cfg: ServerConfig) -> (ServerHandle, String) {
    let handle = LinServer::start(Db::empty(), cfg).unwrap();
    let addr = handle.local_addr().to_string();
    (handle, addr)
}

fn client(addr: &str, token: &str) -> ServerClient {
    ServerClient::connect(
        addr,
        ClientOpts {
            token: Some(token.into()),
            ..ClientOpts::default()
        },
    )
    .unwrap_or_else(|e| panic!("connect with token `{token}` failed: {e}"))
}

fn expect_err<T>(res: Result<T, lin::Error>, what: &str) -> lin::Error {
    match res {
        Ok(_) => panic!("{what}: expected error, got Ok"),
        Err(e) => e,
    }
}

fn assert_unauthorized(res: Result<impl std::fmt::Debug, lin::Error>, what: &str) {
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("unauthorized"),
        "{what}: expected unauthorized error, got: {err}"
    );
}

fn seed_docs(admin: &ServerClient) {
    admin
        .execute("col rdocs { id: text, v: i64 }")
        .expect("admin create col");
    admin
        .execute(r#"insert rdocs { id: "d1", v: 42 }"#)
        .expect("admin insert");
}

#[test]
fn admin_role_allows_writes_and_pull_sync() {
    let (handle, addr) = start(role_config());
    let admin = client(&addr, ADMIN_TOKEN);

    seed_docs(&admin);

    let mut batch = RecordBatch::with_capacity(["id", "v"].map(str::to_string), 1);
    batch.push_row(&[Cell::from("d2"), Cell::Int(7)]);
    admin
        .insert_batch("rdocs", &batch)
        .expect("admin insert_batch");

    let cur_gen = admin.ping().expect("admin ping").1;
    let payload = admin.pull_sync(cur_gen, false).expect("admin pull_sync");
    assert!(matches!(
        payload,
        lin::PullSyncPayload::UpToDate { .. } | lin::PullSyncPayload::Wal { .. }
    ));

    handle.shutdown().unwrap();
}

#[test]
fn read_only_role_allows_queries_but_no_writes_or_pulls() {
    let (handle, addr) = start(role_config());
    let admin = client(&addr, ADMIN_TOKEN);
    seed_docs(&admin);

    let ro = client(&addr, RO_TOKEN);
    let batch = ro.query("rdocs | take 10").expect("read-only select");
    assert_eq!(batch.n(), 1);

    assert_unauthorized(
        ro.execute(r#"insert rdocs { id: "d2", v: 1 }"#),
        "read-only insert",
    );
    assert_unauthorized(ro.execute("col other { id: text }"), "read-only create col");

    let mut batch = RecordBatch::with_capacity(["id", "v"].map(str::to_string), 1);
    batch.push_row(&[Cell::from("d3"), Cell::Int(9)]);
    assert_unauthorized(ro.insert_batch("rdocs", &batch), "read-only insert_batch");

    assert_unauthorized(ro.pull_sync(0, false), "read-only pull_sync");

    // Reads still work after the denied writes (connection stays healthy).
    let batch = ro
        .query("rdocs | take 10")
        .expect("read-only select after denials");
    assert_eq!(batch.n(), 1);

    handle.shutdown().unwrap();
}

#[test]
fn read_only_fast_path_cached_selects_stay_allowed() {
    let (handle, addr) = start(role_config());
    let admin = client(&addr, ADMIN_TOKEN);
    seed_docs(&admin);

    let ro = client(&addr, RO_TOKEN);
    // Two identical selects: the second is served through the zero-parse fast path
    // (shared plan cache), which must enforce the session policy and stay allowed.
    for attempt in 0..3 {
        let batch = ro
            .query("rdocs | take 10")
            .unwrap_or_else(|e| panic!("read-only cached select {attempt} failed: {e}"));
        assert_eq!(batch.n(), 1);
    }

    // After an admin write the generation moves; the cached read-only select must still
    // pass the fast-path policy check against the refreshed reader.
    admin
        .execute(r#"insert rdocs { id: "d2", v: 43 }"#)
        .expect("admin insert");
    let batch = ro
        .query("rdocs | take 10")
        .expect("read-only select after admin insert");
    assert_eq!(batch.n(), 2);

    handle.shutdown().unwrap();
}

#[test]
fn replica_role_pulls_but_cannot_write() {
    let (handle, addr) = start(role_config());
    let admin = client(&addr, ADMIN_TOKEN);
    seed_docs(&admin);

    let replica = client(&addr, REPLICA_TOKEN);
    let batch = replica.query("rdocs | take 10").expect("replica select");
    assert_eq!(batch.n(), 1);

    let cur_gen = replica.ping().expect("replica ping").1;
    replica
        .pull_sync(cur_gen, false)
        .expect("replica pull_sync");

    assert_unauthorized(
        replica.execute(r#"insert rdocs { id: "d2", v: 1 }"#),
        "replica insert",
    );
    let mut batch = RecordBatch::with_capacity(["id", "v"].map(str::to_string), 1);
    batch.push_row(&[Cell::from("d3"), Cell::Int(9)]);
    assert_unauthorized(
        replica.insert_batch("rdocs", &batch),
        "replica insert_batch",
    );

    handle.shutdown().unwrap();
}

#[test]
fn wrong_token_is_rejected() {
    let (handle, addr) = start(role_config());
    let err = expect_err(
        ServerClient::connect(
            &addr,
            ClientOpts {
                token: Some("not-a-real-token".into()),
                ..ClientOpts::default()
            },
        ),
        "wrong token connect",
    );
    assert!(
        err.to_string().contains("unauthorized"),
        "expected unauthorized error, got: {err}"
    );
    handle.shutdown().unwrap();
}

#[test]
fn role_tokens_work_without_legacy_admin_token() {
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: None,
        token_roles: vec![(RO_TOKEN.into(), ServerRole::ReadOnly)],
        ..Default::default()
    };
    let (handle, addr) = start(cfg);

    // A configured role token authenticates with its role even when `token` is None.
    let ro = client(&addr, RO_TOKEN);
    ro.query("docs | take 10").expect("read-only select");
    assert_unauthorized(ro.execute("col docs { id: text }"), "read-only ddl");

    // With role tokens configured the server is no longer open: an empty token fails.
    let err = expect_err(
        ServerClient::connect(&addr, ClientOpts::default()),
        "tokenless connect",
    );
    assert!(
        err.to_string().contains("unauthorized"),
        "expected unauthorized error for tokenless client, got: {err}"
    );

    handle.shutdown().unwrap();
}

#[test]
fn token_conflicts_fail_server_startup() {
    // A role token equal to the legacy admin --token is a configuration error.
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: Some("same".into()),
        token_roles: vec![("same".into(), ServerRole::ReadOnly)],
        ..Default::default()
    };
    let err = expect_err(
        LinServer::start(Db::empty(), cfg),
        "conflicting token startup",
    );
    assert!(
        err.to_string().contains("token"),
        "expected token conflict error, got: {err}"
    );

    // Duplicate tokens inside token_roles are rejected too.
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: None,
        token_roles: vec![
            ("dup".into(), ServerRole::ReadOnly),
            ("dup".into(), ServerRole::Replica),
        ],
        ..Default::default()
    };
    let err = expect_err(
        LinServer::start(Db::empty(), cfg),
        "duplicate token startup",
    );
    assert!(
        err.to_string().contains("token"),
        "expected duplicate token error, got: {err}"
    );

    // Empty role tokens are rejected.
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: None,
        token_roles: vec![("   ".into(), ServerRole::Admin)],
        ..Default::default()
    };
    assert!(LinServer::start(Db::empty(), cfg).is_err());
}

#[test]
fn base_policy_is_intersected_with_role_policy() {
    // An operator base policy of strict_read_only must hold even for admin tokens:
    // the effective session policy is the intersection (strictest) of both.
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        token: Some(ADMIN_TOKEN.into()),
        ..Default::default()
    };
    let handle =
        LinServer::start_with_policy(Db::empty(), cfg, CapabilityPolicy::strict_read_only())
            .unwrap();
    let addr = handle.local_addr().to_string();

    let admin = client(&addr, ADMIN_TOKEN);
    admin.query("docs | take 10").expect("admin select");
    assert_unauthorized(
        admin.execute("col docs { id: text }"),
        "admin ddl under read-only base policy",
    );

    handle.shutdown().unwrap();
}
