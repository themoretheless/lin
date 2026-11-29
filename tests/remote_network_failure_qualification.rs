//! The object-store cold tier when the network fails mid-operation: a failed GET during
//! hydration is an error (no panic), leaves no partly hydrated table in the local cache,
//! and the same reader hydrates correctly once the store answers again; a push whose
//! PUTs fail part-way is an error, and retrying it leaves a store a fresh reader opens
//! with every row.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use lin::{Cell, ColdObjectStore, Db, Error, MemoryObjectStore, OpenOpts, RemoteCacheConfig};

/// Fails the next `fail_gets` GETs with a network error, and every PUT once
/// `puts_left` successful ones have gone through.
struct Flaky {
    inner: MemoryObjectStore,
    fail_gets: AtomicU32,
    puts_left: AtomicU32,
}

fn flaky() -> Arc<Flaky> {
    Arc::new(Flaky { inner: MemoryObjectStore::new(), fail_gets: AtomicU32::new(0), puts_left: AtomicU32::new(u32::MAX) })
}

fn dec_if_nonzero(a: &AtomicU32, keep_max: bool) -> bool {
    let mut cur = a.load(Ordering::SeqCst);
    loop {
        if keep_max && cur == u32::MAX {
            return true;
        }
        if cur == 0 {
            return false;
        }
        match a.compare_exchange_weak(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
}

impl ColdObjectStore for Flaky {
    fn put(&self, key: &str, bytes: &[u8]) -> Result<(), Error> {
        if !dec_if_nonzero(&self.puts_left, true) {
            return Err(Error::runtime("network: connection reset"));
        }
        self.inner.put(key, bytes)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        if dec_if_nonzero(&self.fail_gets, false) {
            return Err(Error::runtime("network: timed out"));
        }
        self.inner.get(key)
    }
    fn list(&self, prefix: &str) -> Result<Vec<String>, Error> {
        self.inner.list(prefix)
    }
    fn delete(&self, key: &str) -> Result<(), Error> {
        self.inner.delete(key)
    }
}

fn tmp(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!("lin-remote-net-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn seed(dir: &std::path::Path) -> Db {
    let mut db = Db::open_with(dir, OpenOpts { cold: true, ..Default::default() }).unwrap();
    db.run("col logs { id: text, region: text, code: i64 }").unwrap();
    let rows = (0..120).map(|i| format!(r#"{{ id: "l{i:03}", region: "{}", code: {i} }}"#, if i % 2 == 0 { "us" } else { "eu" })).collect::<Vec<_>>().join(",");
    db.run(&format!("insert logs [{rows}]")).unwrap();
    db.checkpoint().unwrap();
    db
}

fn lazy() -> RemoteCacheConfig {
    RemoteCacheConfig { lazy: true, max_local_bytes: u64::MAX }
}

#[test]
fn failed_hydration_leaves_no_partial_cache_and_recovers() {
    let store = flaky();
    let mut src = seed(&tmp("src"));
    src.push_cold_to_object_store(store.as_ref(), "net/a", true).unwrap();
    src.close().unwrap();

    let mut reader = Db::open_cold_from_object_store(&tmp("cache"), store.clone(), "net/a", lazy()).unwrap();
    assert_eq!(reader.cold_local_cache_bytes(), 0);
    store.fail_gets.store(u32::MAX, Ordering::SeqCst);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.run_remote("logs | count")));
    let res = res.expect("panicked on a network failure");
    assert!(res.is_err(), "query succeeded with the store unreachable");
    assert_eq!(reader.cold_local_cache_bytes(), 0, "partial table left in the local cache");
    store.fail_gets.store(0, Ordering::SeqCst);
    let h = reader.run_remote(r#"logs | region == "us" | count"#).expect("hydration after recovery");
    assert_eq!(h.rows[0].get("hits"), Some(&Cell::Int(60)));
    assert_eq!(reader.run_remote("logs | count").unwrap().rows[0].get("hits"), Some(&Cell::Int(120)));
}

#[test]
fn interrupted_push_can_be_retried() {
    let mut src = seed(&tmp("src2"));
    // Count the PUTs of a complete push, then cut the connection after each prefix of them.
    let probe = Arc::new(MemoryObjectStore::new());
    src.push_cold_to_object_store(probe.as_ref(), "net/b", true).unwrap();
    let total = probe.counters().puts as u32;
    assert!(total >= 2, "push made {total} PUTs");
    for allowed in 0..total {
        let s = flaky();
        s.puts_left.store(allowed, Ordering::SeqCst);
        assert!(src.push_cold_to_object_store(s.as_ref(), "net/b", true).is_err(), "push survived a cut after {allowed} PUTs");
        s.puts_left.store(u32::MAX, Ordering::SeqCst);
        src.push_cold_to_object_store(s.as_ref(), "net/b", true).unwrap_or_else(|e| panic!("retry after {allowed} PUTs: {e}"));
        let mut reader = Db::open_cold_from_object_store(&tmp("cache2"), s.clone(), "net/b", lazy()).unwrap();
        assert_eq!(reader.run_remote("logs | count").unwrap().rows[0].get("hits"), Some(&Cell::Int(120)), "after a cut at {allowed}");
    }
}
