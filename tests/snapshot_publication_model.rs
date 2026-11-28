//! `LIN-1357` (`D34`): Exhaustive deterministic `loom`-style schedule-interleaving model
//! checker + real `SharedDb` concurrent stress verification for snapshot publication,
//! WAL group-commit sync barriers, checkpoint swaps, and concurrent `ReadDb` acquire/drop.

use std::collections::HashSet;

use lin::{Cell, Db, SharedDb, SyncMode};

/// Immutable snapshot representation modeled after `ReadDb` (`Arc<Db>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ModelSnapshot {
    r#gen: u64,
    checkpoint_epoch: u64,
    /// `(row_gen, payload_tag)` tuples visible in this snapshot.
    rows: Vec<(u64, u64)>,
}

impl ModelSnapshot {
    fn assert_no_torn_read(&self) {
        assert_eq!(
            self.rows.len() as u64,
            self.r#gen,
            "torn snapshot detected: rows.len()={} != gen={}",
            self.rows.len(),
            self.r#gen
        );
        for (idx, &(row_gen, payload)) in self.rows.iter().enumerate() {
            let want_gen = (idx + 1) as u64;
            assert_eq!(row_gen, want_gen, "non-contiguous row generation at {idx}");
            assert_eq!(
                payload,
                want_gen * 1000 + 7,
                "corrupted row payload in snapshot gen={}",
                self.r#gen
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum WriterPc {
    Idle,
    /// Write applied under `db` mutex (`written_seq = target_seq`, `db_gen = new_gen`),
    /// lock released, waiting to run durable `WalSyncGroup` flush.
    PendingSync {
        target_seq: u64,
        committed_gen: u64,
    },
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CkptPc {
    Idle,
    /// Acquired `db` mutex after `wait_idle`, compacted WAL, about to publish `note_checkpointed`.
    CompactedInLock {
        at_gen: u64,
    },
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ReaderPc {
    Idle,
    /// Fast path missed; acquired `db` mutex and cloned `ModelSnapshot`, waiting on `WalSyncGroup`.
    WaitingSync {
        snap: ModelSnapshot,
        target_seq: u64,
        cur_gen: u64,
        min_linearizable_gen: u64,
    },
    /// Sync barrier satisfied; about to write `(synced_seq, cur_gen, snap)` into `cached_reader`.
    ReadyToCache {
        snap: ModelSnapshot,
        synced_seq: u64,
        cur_gen: u64,
        min_linearizable_gen: u64,
    },
    /// Holding live `ReadDb` (`Arc`) while concurrent writers/checkpoints proceed; next step reads & drops.
    HoldingReadDb {
        snap: ModelSnapshot,
        min_linearizable_gen: u64,
    },
    Done {
        observed_gen: u64,
    },
}

/// Complete shared + per-thread state of the publication protocol (`src/exec/shared.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PublicationModelState {
    // Mutable writer `Db` state protected by mutex
    store_gen: u64,
    store_rows: Vec<(u64, u64)>,
    checkpoint_epoch: u64,
    log_bytes: u64,

    // Atomic / RwLock publication coordination fields
    atomic_db_gen: u64,
    written_seq: u64,
    synced_seq: u64,
    /// Highest generation whose full write + durable sync has completed globally (`linearization watermark`).
    durable_published_gen: u64,
    cached_reader: Option<(u64, u64, ModelSnapshot)>,
    active_pinned_arcs: usize,

    // Thread program counters
    writes_remaining: u8,
    writer: WriterPc,
    ckpt: CkptPc,
    readers: [ReaderPc; 2],
}

impl PublicationModelState {
    fn initial(total_writes: u8) -> Self {
        Self {
            store_gen: 0,
            store_rows: Vec::new(),
            checkpoint_epoch: 0,
            log_bytes: 0,
            atomic_db_gen: 0,
            written_seq: 0,
            synced_seq: 0,
            durable_published_gen: 0,
            cached_reader: None,
            active_pinned_arcs: 0,
            writes_remaining: total_writes,
            writer: WriterPc::Idle,
            ckpt: CkptPc::Idle,
            readers: [ReaderPc::Idle, ReaderPc::Idle],
        }
    }

    fn is_terminal(&self) -> bool {
        self.writes_remaining == 0
            && matches!(self.writer, WriterPc::Done | WriterPc::Idle)
            && matches!(self.ckpt, CkptPc::Done)
            && self
                .readers
                .iter()
                .all(|r| matches!(r, ReaderPc::Done { .. }))
    }

    /// Enumerate all enabled atomic transitions from `self`, checking safety & linearizability on every step.
    fn next_states(&self) -> Vec<PublicationModelState> {
        let mut out = Vec::with_capacity(6);

        // 1. Writer transitions
        match &self.writer {
            WriterPc::Idle if self.writes_remaining > 0 => {
                // Step W0: Lock `db`, mutate rows + gen, record unsynced write, store `atomic_db_gen`, unlock.
                let mut next = self.clone();
                next.writes_remaining -= 1;
                let g = next.store_gen + 1;
                next.store_gen = g;
                next.store_rows.push((g, g * 1000 + 7));
                next.log_bytes += 64;
                next.written_seq += 1;
                next.atomic_db_gen = g;
                next.writer = WriterPc::PendingSync {
                    target_seq: next.written_seq,
                    committed_gen: g,
                };
                out.push(next);
            }
            WriterPc::Idle if self.writes_remaining == 0 => {
                let mut next = self.clone();
                next.writer = WriterPc::Done;
                out.push(next);
            }
            WriterPc::PendingSync {
                target_seq,
                committed_gen,
            } => {
                // Step W1: `WalSyncGroup::wait_synced` flushes up to `written_seq` and advances `synced_seq`.
                let mut next = self.clone();
                next.synced_seq = next.synced_seq.max(next.written_seq.max(*target_seq));
                next.durable_published_gen = next.durable_published_gen.max(*committed_gen);
                next.writer = if next.writes_remaining == 0 {
                    WriterPc::Done
                } else {
                    WriterPc::Idle
                };
                out.push(next);
            }
            WriterPc::Done | WriterPc::Idle => {}
        }

        // 2. Checkpoint transitions
        match &self.ckpt {
            CkptPc::Idle => {
                // `wait_idle()` + lock `db` + compact snapshot swap
                let mut next = self.clone();
                next.checkpoint_epoch += 1;
                next.log_bytes = 0;
                next.atomic_db_gen = next.store_gen;
                next.ckpt = CkptPc::CompactedInLock {
                    at_gen: next.store_gen,
                };
                out.push(next);
            }
            CkptPc::CompactedInLock { at_gen } => {
                // `note_checkpointed()` marks all written_seq durable and wakes waiters
                let mut next = self.clone();
                next.synced_seq = next.written_seq;
                next.durable_published_gen = next.durable_published_gen.max(*at_gen);
                next.ckpt = CkptPc::Done;
                out.push(next);
            }
            CkptPc::Done => {}
        }

        // 3. Concurrent Readers 0 and 1 transitions
        for r_idx in 0..2 {
            match &self.readers[r_idx] {
                ReaderPc::Idle => {
                    // Record the linearization floor at the moment `reader()` is invoked!
                    let min_gen = self.durable_published_gen;

                    // Check lock-free fast path (`SharedDb::reader` lines 378-385):
                    let s_seq = self.synced_seq;
                    let w_seq = self.written_seq;
                    let cur_gen = self.atomic_db_gen;
                    if let Some((cached_seq, cached_gen, ref cached_snap)) = self.cached_reader
                        && s_seq >= w_seq
                        && cached_seq == s_seq
                        && cached_gen == cur_gen
                    {
                        let mut next = self.clone();
                        next.active_pinned_arcs += 1;
                        next.readers[r_idx] = ReaderPc::HoldingReadDb {
                            snap: cached_snap.clone(),
                            min_linearizable_gen: min_gen,
                        };
                        out.push(next);
                    } else {
                        // Slow path: acquire `db` lock, clone CoW snapshot, release lock, wait for sync!
                        let mut next = self.clone();
                        let snap = ModelSnapshot {
                            r#gen: next.store_gen,
                            checkpoint_epoch: next.checkpoint_epoch,
                            rows: next.store_rows.clone(),
                        };
                        next.atomic_db_gen = next.store_gen;
                        next.active_pinned_arcs += 1;
                        next.readers[r_idx] = ReaderPc::WaitingSync {
                            snap,
                            target_seq: next.written_seq,
                            cur_gen: next.store_gen,
                            min_linearizable_gen: min_gen,
                        };
                        out.push(next);
                    }
                }
                ReaderPc::WaitingSync {
                    snap,
                    target_seq,
                    cur_gen,
                    min_linearizable_gen,
                } => {
                    // Reader either helps flush as leader or observes `synced_seq >= target_seq`.
                    let mut next = self.clone();
                    if next.synced_seq < *target_seq {
                        next.synced_seq = next.written_seq.max(*target_seq);
                        next.durable_published_gen =
                            next.durable_published_gen.max(next.store_gen);
                    }
                    let observed_synced = next.synced_seq;
                    next.readers[r_idx] = ReaderPc::ReadyToCache {
                        snap: snap.clone(),
                        synced_seq: observed_synced,
                        cur_gen: *cur_gen,
                        min_linearizable_gen: *min_linearizable_gen,
                    };
                    out.push(next);
                }
                ReaderPc::ReadyToCache {
                    snap,
                    synced_seq,
                    cur_gen,
                    min_linearizable_gen,
                } => {
                    // Populate `cached_reader.write()` — even if delayed behind another writer/checkpoint!
                    let mut next = self.clone();
                    next.cached_reader = Some((*synced_seq, *cur_gen, snap.clone()));
                    next.readers[r_idx] = ReaderPc::HoldingReadDb {
                        snap: snap.clone(),
                        min_linearizable_gen: *min_linearizable_gen,
                    };
                    out.push(next);
                }
                ReaderPc::HoldingReadDb {
                    snap,
                    min_linearizable_gen,
                } => {
                    // Verify snapshot invariants while live `store_rows` may have mutated & checkpointed!
                    snap.assert_no_torn_read();
                    assert!(
                        snap.r#gen >= *min_linearizable_gen,
                        "linearizability violation: reader observed gen={} < durable_published_gen={} at acquire start",
                        snap.r#gen,
                        min_linearizable_gen
                    );
                    assert!(
                        snap.r#gen <= self.store_gen,
                        "future read violation: reader observed gen={} > store_gen={}",
                        snap.r#gen,
                        self.store_gen
                    );
                    let mut next = self.clone();
                    assert!(next.active_pinned_arcs > 0);
                    next.active_pinned_arcs -= 1;
                    next.readers[r_idx] = ReaderPc::Done {
                        observed_gen: snap.r#gen,
                    };
                    out.push(next);
                }
                ReaderPc::Done { .. } => {}
            }
        }

        out
    }
}

#[test]
fn lin_1357_exhaustive_loom_publication_interleaving_model() {
    let init = PublicationModelState::initial(2);
    let mut visited: HashSet<PublicationModelState> = HashSet::new();
    let mut stack = vec![init.clone()];
    visited.insert(init);

    let mut transitions_checked = 0usize;
    let mut terminal_schedules = 0usize;
    let mut saw_stale_cache_race = false;

    while let Some(state) = stack.pop() {
        if let Some((c_seq, c_gen, _)) = &state.cached_reader
            && (*c_seq < state.synced_seq || *c_gen < state.atomic_db_gen)
        {
            saw_stale_cache_race = true;
        }
        if state.is_terminal() {
            assert_eq!(
                state.active_pinned_arcs, 0,
                "all ReadDb Arc handles must release cleanly on drop"
            );
            assert_eq!(state.store_gen, 2);
            assert_eq!(state.durable_published_gen, 2);
            terminal_schedules += 1;
            continue;
        }
        let nexts = state.next_states();
        assert!(
            !nexts.is_empty(),
            "deadlock detected in non-terminal publication state: {state:?}"
        );
        for ns in nexts {
            transitions_checked += 1;
            if visited.insert(ns.clone()) {
                stack.push(ns);
            }
        }
    }

    assert!(
        visited.len() > 500 && transitions_checked > 1_500 && terminal_schedules > 20,
        "expected rich state-space exploration, got states={}, transitions={}, terminals={}",
        visited.len(),
        transitions_checked,
        terminal_schedules
    );
    assert!(
        saw_stale_cache_race,
        "state space must cover delayed reader cache-write racing with newer writer/checkpoint"
    );
}

#[test]
fn lin_1357_real_shared_db_concurrent_publish_checkpoint_and_readdb_drop() {
    let tmp = std::env::temp_dir().join(format!(
        "lin_1357_model_real_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&tmp);

    let mut db = Db::open(&tmp).unwrap().with_sync_mode(SyncMode::Full);
    db.execute("col ledger { id: text, seq: i64, check_sum: i64 }")
        .unwrap();
    let shared = SharedDb::new(db);
    let base_gen = shared.reader().unwrap().run("ledger").unwrap().done.r#gen;

    std::thread::scope(|scope| {
        let s_writer = shared.clone();
        scope.spawn(move || {
            for i in 1..=40i64 {
                s_writer
                    .execute(&format!(
                        r#"insert ledger {{ id: "r-{i}", seq: {i}, check_sum: {} }}"#,
                        i * 97
                    ))
                    .unwrap();
            }
        });

        let s_ckpt = shared.clone();
        scope.spawn(move || {
            for _ in 0..6 {
                s_ckpt.checkpoint().unwrap();
                std::thread::yield_now();
            }
        });

        for _ in 0..4 {
            let s_reader = shared.clone();
            scope.spawn(move || {
                let mut prev_gen = base_gen;
                let mut held_snapshots = Vec::new();
                for step in 0..60 {
                    let rdb = s_reader.reader().unwrap();
                    let h = rdb.run("ledger").unwrap();
                    let obs_gen = h.done.r#gen;
                    assert!(
                        obs_gen >= prev_gen,
                        "monotonic snapshot visibility violated: {} < {}",
                        obs_gen,
                        prev_gen
                    );
                    prev_gen = obs_gen;
                    let mut rows = h.into_rows();
                    rows.sort_by_key(|r| match r.get("seq") {
                        Some(Cell::Int(v)) => *v,
                        _ => 0,
                    });
                    // Verify zero torn reads: every row present has coherent `seq` and `check_sum = seq * 97`.
                    for (idx, row) in rows.iter().enumerate() {
                        let expected_seq = (idx + 1) as i64;
                        assert_eq!(row.get("seq"), Some(&Cell::Int(expected_seq)));
                        assert_eq!(
                            row.get("check_sum"),
                            Some(&Cell::Int(expected_seq * 97))
                        );
                    }
                    if step % 10 == 0 {
                        held_snapshots.push((rows.len(), rdb));
                    }
                }
                // Verify pinned `ReadDb` snapshots stayed completely immutable across subsequent writes & checkpoints!
                for (pinned_count, pinned_rdb) in held_snapshots {
                    let after = pinned_rdb.run("ledger").unwrap();
                    assert_eq!(after.rows.len(), pinned_count);
                    drop(pinned_rdb);
                }
            });
        }
    });

    let final_rows = shared.run_read("ledger").unwrap().into_rows();
    assert_eq!(final_rows.len(), 40);
    let _ = std::fs::remove_dir_all(&tmp);
}
