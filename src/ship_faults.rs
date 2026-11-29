//! Deterministic replication transport fault injection, wire fault replay corpus,
//! streaming follower bootstrap fault handling, and multi-round replication chaos matrix
//! (`D35`: `LIN-1397`, `D43`: `LIN-1697`, `LIN-1698`, `LIN-1699`, `LIN-1700`, `LIN-1715`).

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::error::Error;
use crate::exec::Db;

use super::{
    MAX_PULL_BYTES, PullOpts, ServeOpts, ShipPullStatus, accept_net_stream, build_server_tls,
    connect_net_stream_addrs, io_err, pull_io, read_hello_any, token_eq, write_v6_response,
    write_v7_response,
};

const BOOTSTRAP_WIRE_MAGIC: &[u8; 8] = b"LINBKP01";

/// Faults injectable during a TCP follower bootstrap transfer (`LIN-1697`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapStreamFault {
    /// Clean, lossless transfer.
    None,
    /// Truncate/drop TCP connection after writing `n` payload bytes.
    DropAfterBytes(usize),
    /// Flip one bit in the trailing CRC32C checksum.
    CorruptChecksum,
}

/// Faults injectable on a WAL shipping response stream (`LIN-1698`, `LIN-1700`, `LIN-1397`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShipStreamFault {
    /// Clean, lossless response.
    None,
    /// Drop connection after sending `n` bytes of the response header.
    DropMidHeader(usize),
    /// Announce the full frame byte length, send `n` payload bytes, and drop the socket.
    DropMidPayload(usize),
    /// Flip bit `0` of byte `offset % len` inside the WAL frame payload.
    FlipPayloadBit(usize),
    /// Deliver the entire valid response 1 byte at a time with flushes.
    SplitOneByteChunks,
    /// Stall for `Duration` before sending response bytes (slow reader/replica ack test).
    StallBeforeSend(Duration),
}

/// Serve one portable backup bootstrap stream from `primary` over `listener`, optionally
/// injecting a mid-stream drop or checksum corruption (`LIN-1697`).
pub fn serve_bootstrap_one_faulty(
    primary: &mut Db,
    listener: &TcpListener,
    fault: BootstrapStreamFault,
) -> Result<(), Error> {
    let tmp_backup = std::env::temp_dir().join(format!(
        "lin-ship-bkp-srv-{}-{}.bin",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_file(&tmp_backup);
    primary.export_backup(&tmp_backup)?;
    let bytes = std::fs::read(&tmp_backup).map_err(io_err)?;
    let _ = std::fs::remove_file(&tmp_backup);

    let (mut stream, _) = listener.accept().map_err(io_err)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut crc = crate::crc::hardware_crc32c(&bytes);
    if fault == BootstrapStreamFault::CorruptChecksum {
        crc ^= 0x01;
    }

    stream.write_all(BOOTSTRAP_WIRE_MAGIC).map_err(io_err)?;
    stream
        .write_all(&(bytes.len() as u64).to_le_bytes())
        .map_err(io_err)?;

    match fault {
        BootstrapStreamFault::DropAfterBytes(n) => {
            let cut = n.min(bytes.len().saturating_sub(1));
            if cut > 0 {
                let _ = stream.write_all(&bytes[..cut]);
                let _ = stream.flush();
            }
            let _ = stream.shutdown(Shutdown::Both);
            return Err(Error::io(format!(
                "wal ship: injected bootstrap network drop after {cut} of {} bytes",
                bytes.len()
            )));
        }
        BootstrapStreamFault::None | BootstrapStreamFault::CorruptChecksum => {
            stream.write_all(&bytes).map_err(io_err)?;
            stream.write_all(&crc.to_le_bytes()).map_err(io_err)?;
            stream.flush().map_err(io_err)?;
        }
    }
    Ok(())
}

/// Pull a portable backup stream from `addr` into a temporary staging file, verify length + CRC32C,
/// and atomically initialize `follower_dir` via [`Db::bootstrap_follower`] (`LIN-1697`).
///
/// If the network drops mid-bootstrap or CRC validation fails, `follower_dir` is never created or
/// modified, leaving zero corrupted files behind.
pub fn bootstrap_follower_over_tcp(
    addr: impl ToSocketAddrs,
    follower_dir: impl AsRef<Path>,
    timeout: Duration,
) -> Result<Db, Error> {
    let dir = follower_dir.as_ref();
    crate::persist::validate_data_dir(dir)?;
    let mut stream = connect_net_stream_addrs(addr, &PullOpts::default(), timeout)?;

    let mut magic = [0u8; 8];
    stream.read_exact(&mut magic).map_err(io_err)?;
    if &magic != BOOTSTRAP_WIRE_MAGIC {
        return Err(Error::corrupt("wal ship: invalid bootstrap wire magic"));
    }
    let mut len_buf = [0u8; 8];
    stream.read_exact(&mut len_buf).map_err(io_err)?;
    let expected_len = u64::from_le_bytes(len_buf);
    if expected_len == 0 || expected_len > MAX_PULL_BYTES {
        return Err(Error::resource_limit(format!(
            "wal ship: invalid bootstrap length {expected_len}"
        )));
    }

    let mut payload = Vec::with_capacity((expected_len as usize).min(1 << 20));
    Read::take(&mut stream, expected_len)
        .read_to_end(&mut payload)
        .map_err(io_err)?;
    if payload.len() as u64 != expected_len {
        return Err(Error::io(format!(
            "wal ship: bootstrap stream truncated at {} of {expected_len} bytes",
            payload.len()
        )));
    }
    let mut crc_buf = [0u8; 4];
    stream.read_exact(&mut crc_buf).map_err(|e| {
        Error::io(format!(
            "wal ship: bootstrap stream truncated before checksum: {e}"
        ))
    })?;
    let expected_crc = u32::from_le_bytes(crc_buf);
    let actual_crc = crate::crc::hardware_crc32c(&payload);
    if actual_crc != expected_crc {
        return Err(Error::corrupt(
            "wal ship: bootstrap checksum mismatch (corrupted wire payload)",
        ));
    }

    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(io_err)?;
    let staged_bkp = parent.join(format!(
        ".{}.net-bkp-{}-{}.tmp",
        dir.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("follower"),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&staged_bkp, &payload).map_err(io_err)?;
    let res = Db::bootstrap_follower(&staged_bkp, dir);
    let _ = std::fs::remove_file(&staged_bkp);
    res
}

/// Accept and handle one WAL pull request against `db`, injecting deterministic wire faults (`LIN-1698`).
pub fn serve_wal_one_faulty(
    db: &Db,
    listener: &TcpListener,
    opts: &ServeOpts,
    fault: ShipStreamFault,
) -> Result<(), Error> {
    if !db.is_durable() {
        return Err(Error::runtime("wal ship: serve requires durable primary"));
    }
    let tls = match &opts.tls {
        Some(t) => Some(build_server_tls(t)?),
        None => None,
    };
    let (raw_tcp, _) = listener.accept().map_err(io_err)?;
    let mut stream = accept_net_stream(raw_tcp, tls, Duration::from_secs(10))?;
    let hello = read_hello_any(&mut stream)?;
    let want = opts.token.as_deref().unwrap_or("");
    if !token_eq(&hello.token, want) {
        return Err(Error::runtime("wal ship: bad token"));
    }
    let mut frames = db.export_wal_since(hello.since)?;
    if let ShipStreamFault::StallBeforeSend(dur) = fault {
        std::thread::sleep(dur);
    }
    match fault {
        ShipStreamFault::None | ShipStreamFault::StallBeforeSend(_) => {
            if hello.v7 {
                write_v7_response(&mut stream, ShipPullStatus::Ok, db.r#gen(), &frames)
            } else {
                write_v6_response(&mut stream, &frames)
            }
        }
        ShipStreamFault::DropMidHeader(n) => {
            let mut wire = Vec::new();
            if hello.v7 {
                write_v7_response(&mut wire, ShipPullStatus::Ok, db.r#gen(), &frames)?;
            } else {
                write_v6_response(&mut wire, &frames)?;
            }
            let hdr_len: usize = if hello.v7 { 17 } else { 8 };
            let cut = n.min(hdr_len.saturating_sub(1));
            if cut > 0 {
                let _ = stream.write_all(&wire[..cut]);
                let _ = stream.flush();
            }
            stream.shutdown_both();
            Err(Error::io("wal ship: injected mid-header drop"))
        }
        ShipStreamFault::DropMidPayload(n) => {
            let mut wire = Vec::new();
            if hello.v7 {
                write_v7_response(&mut wire, ShipPullStatus::Ok, db.r#gen(), &frames)?;
            } else {
                write_v6_response(&mut wire, &frames)?;
            }
            let hdr_len: usize = if hello.v7 { 17 } else { 8 };
            let payload_cut = if frames.is_empty() {
                0
            } else {
                n.min(frames.len().saturating_sub(1))
            };
            let total_send = (hdr_len + payload_cut).min(wire.len());
            let _ = stream.write_all(&wire[..total_send]);
            let _ = stream.flush();
            stream.shutdown_both();
            Err(Error::io("wal ship: injected mid-payload drop"))
        }
        ShipStreamFault::FlipPayloadBit(offset) => {
            if !frames.is_empty() {
                let idx = offset % frames.len();
                frames[idx] ^= 0x01;
            }
            if hello.v7 {
                write_v7_response(&mut stream, ShipPullStatus::Ok, db.r#gen(), &frames)
            } else {
                write_v6_response(&mut stream, &frames)
            }
        }
        ShipStreamFault::SplitOneByteChunks => {
            let mut wire = Vec::new();
            if hello.v7 {
                write_v7_response(&mut wire, ShipPullStatus::Ok, db.r#gen(), &frames)?;
            } else {
                write_v6_response(&mut wire, &frames)?;
            }
            for &b in &wire {
                stream.write_all(&[b]).map_err(io_err)?;
                stream.flush().map_err(io_err)?;
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic Network Fault Replay Corpus (`LIN-1397`)
// ---------------------------------------------------------------------------

/// Anomaly classes in [`NetworkFaultCorpus`] (`LIN-1397`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetworkFaultKind {
    TruncatedHeader,
    TruncatedFrameBody,
    FlippedCrcBit,
    SplitOneByteChunks,
    UnexpectedEof,
}

/// Single deterministic wire replay test case in [`NetworkFaultCorpus`].
#[derive(Debug, Clone)]
pub struct NetworkFaultCase {
    pub name: &'static str,
    pub kind: NetworkFaultKind,
    /// Raw v6 wire response bytes (`u64 len` + WAL payload).
    pub v6_wire_bytes: Vec<u8>,
    /// Raw WAL frame bytes as seen by `for_each_wal_frame_raw` / `apply_wal`.
    pub wal_frame_bytes: Vec<u8>,
    /// Read chunk size (`1` for `SplitOneByteChunks`, `usize::MAX` otherwise).
    pub read_chunk_size: usize,
    /// True iff the replay must succeed without error and yield the original frames.
    pub should_succeed: bool,
}

/// Deterministic network fault replay corpus (`LIN-1397`).
#[derive(Debug, Clone)]
pub struct NetworkFaultCorpus {
    pub cases: Vec<NetworkFaultCase>,
}

struct ChunkedMemStream<'a> {
    read_data: &'a [u8],
    read_pos: usize,
    chunk_size: usize,
    written: Vec<u8>,
}

impl Read for ChunkedMemStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read_pos >= self.read_data.len() || buf.is_empty() {
            return Ok(0);
        }
        let max_n = buf
            .len()
            .min(self.chunk_size.max(1))
            .min(self.read_data.len() - self.read_pos);
        buf[..max_n].copy_from_slice(&self.read_data[self.read_pos..self.read_pos + max_n]);
        self.read_pos += max_n;
        Ok(max_n)
    }
}

impl Write for ChunkedMemStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl NetworkFaultCorpus {
    /// Build the canonical 5-case wire fault corpus from a non-empty valid WAL frame slice.
    pub fn generate(valid_wal_frames: &[u8]) -> Self {
        assert!(
            valid_wal_frames.len() >= 14,
            "NetworkFaultCorpus::generate requires at least one valid checksummed WAL frame"
        );
        let mut full_v6 = Vec::with_capacity(8 + valid_wal_frames.len());
        full_v6.extend_from_slice(&(valid_wal_frames.len() as u64).to_le_bytes());
        full_v6.extend_from_slice(valid_wal_frames);

        // 1. TruncatedHeader: 5 bytes of the 8-byte v6 length header, and 5 bytes of WAL header.
        let truncated_header = NetworkFaultCase {
            name: "truncated_header",
            kind: NetworkFaultKind::TruncatedHeader,
            v6_wire_bytes: full_v6[..5].to_vec(),
            wal_frame_bytes: valid_wal_frames[..5].to_vec(),
            read_chunk_size: usize::MAX,
            should_succeed: false,
        };

        // 2. TruncatedFrameBody: full 8-byte header announcing `len`, but body cut mid-first-frame
        // (guaranteed never to land on an exact inter-frame boundary in multi-frame WAL buffers).
        let first_frame_end = if valid_wal_frames.len() >= 8 && &valid_wal_frames[..4] == b"LIN\x06" {
            let env_len = u32::from_le_bytes(valid_wal_frames[4..8].try_into().unwrap()) as usize;
            (8 + env_len).min(valid_wal_frames.len())
        } else {
            valid_wal_frames.len()
        };
        let half_body = (9 + (first_frame_end.saturating_sub(9)) / 2)
            .max(9)
            .min(first_frame_end.saturating_sub(1));
        let truncated_body = NetworkFaultCase {
            name: "truncated_frame_body",
            kind: NetworkFaultKind::TruncatedFrameBody,
            v6_wire_bytes: full_v6[..8 + half_body].to_vec(),
            wal_frame_bytes: valid_wal_frames[..half_body].to_vec(),
            read_chunk_size: usize::MAX,
            should_succeed: false,
        };

        // 3. FlippedCrcBit: flip lowest bit of last byte (CRC32C trailer of last frame).
        let mut flipped_frames = valid_wal_frames.to_vec();
        let last_idx = flipped_frames.len() - 1;
        flipped_frames[last_idx] ^= 0x01;
        let mut flipped_v6 = Vec::with_capacity(8 + flipped_frames.len());
        flipped_v6.extend_from_slice(&(flipped_frames.len() as u64).to_le_bytes());
        flipped_v6.extend_from_slice(&flipped_frames);
        let flipped_crc = NetworkFaultCase {
            name: "flipped_crc_bit",
            kind: NetworkFaultKind::FlippedCrcBit,
            v6_wire_bytes: flipped_v6,
            wal_frame_bytes: flipped_frames,
            read_chunk_size: usize::MAX,
            should_succeed: false,
        };

        // 4. SplitOneByteChunks: 100% valid wire stream read 1 byte at a time.
        let split_1b = NetworkFaultCase {
            name: "split_1_byte_chunks",
            kind: NetworkFaultKind::SplitOneByteChunks,
            v6_wire_bytes: full_v6,
            wal_frame_bytes: valid_wal_frames.to_vec(),
            read_chunk_size: 1,
            should_succeed: true,
        };

        // 5. UnexpectedEof: 0 bytes before EOF on wire, and 1-byte truncated tail on WAL stream.
        let unexpected_eof = NetworkFaultCase {
            name: "unexpected_eof",
            kind: NetworkFaultKind::UnexpectedEof,
            v6_wire_bytes: Vec::new(),
            wal_frame_bytes: valid_wal_frames[..1].to_vec(),
            read_chunk_size: usize::MAX,
            should_succeed: false,
        };

        Self {
            cases: vec![
                truncated_header,
                truncated_body,
                flipped_crc,
                split_1b,
                unexpected_eof,
            ],
        }
    }

    /// Replay every case in this corpus against the `ship` v6 wire client framing + WAL frame validator,
    /// returning `(passed_cases, total_cases)` or an `Error` if any case violates its contract.
    pub fn verify_all(&self, expected_valid_frames: &[u8]) -> Result<usize, Error> {
        for case in &self.cases {
            let mut mem = ChunkedMemStream {
                read_data: &case.v6_wire_bytes,
                read_pos: 0,
                chunk_size: case.read_chunk_size,
                written: Vec::new(),
            };
            let pull_res = pull_io(&mut mem, 0, None).and_then(|pulled| {
                crate::persist::for_each_wal_frame_raw(&pulled, |_, _| Ok(()))?;
                Ok(pulled)
            });

            let wal_direct_res =
                crate::persist::for_each_wal_frame_raw(&case.wal_frame_bytes, |_, _| Ok(()));

            if case.should_succeed {
                let pulled = pull_res.map_err(|e| {
                    Error::runtime(format!(
                        "NetworkFaultCorpus case '{}' unexpectedly failed: {e}",
                        case.name
                    ))
                })?;
                if pulled != expected_valid_frames {
                    return Err(Error::runtime(format!(
                        "NetworkFaultCorpus case '{}' payload mismatch ({} vs {} bytes)",
                        case.name,
                        pulled.len(),
                        expected_valid_frames.len()
                    )));
                }
                wal_direct_res.map_err(|e| {
                    Error::runtime(format!(
                        "NetworkFaultCorpus case '{}' direct WAL validation failed: {e}",
                        case.name
                    ))
                })?;
            } else {
                if pull_res.is_ok() {
                    return Err(Error::runtime(format!(
                        "NetworkFaultCorpus fault case '{}' was NOT rejected by ship framing",
                        case.name
                    )));
                }
                if wal_direct_res.is_ok() {
                    return Err(Error::runtime(format!(
                        "NetworkFaultCorpus fault case '{}' was NOT rejected by WAL frame validator",
                        case.name
                    )));
                }
            }
        }
        Ok(self.cases.len())
    }
}

// ---------------------------------------------------------------------------
// Multi-round Replication Chaos Matrix (`LIN-1715`)
// ---------------------------------------------------------------------------

/// Configuration for [`run_replication_chaos_matrix`] (`LIN-1715`).
#[derive(Debug, Clone)]
pub struct ReplicationChaosConfig {
    pub rounds: usize,
    pub seed: u64,
    pub slow_ack_delay: Duration,
}

impl Default for ReplicationChaosConfig {
    fn default() -> Self {
        Self {
            rounds: 12,
            seed: 0xC4A0_5eed_2026_u64,
            slow_ack_delay: Duration::from_millis(12),
        }
    }
}

/// Summary receipt returned by [`run_replication_chaos_matrix`] (`LIN-1715`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationChaosReport {
    pub rounds_completed: usize,
    pub converged_gen: u64,
    pub injected_drops: usize,
    pub injected_crc_flips: usize,
    pub injected_slow_acks: usize,
    pub primary_checkpoints: usize,
    pub follower_restarts: usize,
    pub rebootstraps: usize,
    pub verified_docs: usize,
}

fn next_chaos_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Execute a deterministic multi-round replication chaos matrix combining primary writes
/// (inserts, CAS updates, deletes, secondary index & FTS & vector updates), checkpoints,
/// mid-stream drops, flipped CRCs, 1-byte chunk splits, slow acks, and follower restarts,
/// asserting 100% primary == follower state at convergence (`LIN-1715`).
pub fn run_replication_chaos_matrix(
    work_dir: impl AsRef<Path>,
    cfg: &ReplicationChaosConfig,
) -> Result<ReplicationChaosReport, Error> {
    let root = work_dir.as_ref();
    let primary_dir = root.join("chaos_primary");
    let follower_dir = root.join("chaos_follower");
    let _ = std::fs::remove_dir_all(&primary_dir);
    let _ = std::fs::remove_dir_all(&follower_dir);
    std::fs::create_dir_all(&primary_dir).map_err(io_err)?;

    let emb = Arc::new(crate::embed::HashingEmbedder::new("chaos-hash/32", 32));
    let mut primary = Db::open(&primary_dir)?.with_embedder(emb.clone());
    primary.run("index docs [wing]")?;
    for i in 0..6 {
        let wing = if i % 2 == 0 { "rag" } else { "sys" };
        primary.run(&format!(
            r#"insert docs {{ id: "c-{i}", uri: "chaos://{i}", wing: "{wing}", title: "Chaos seed {i}", body: "distributed wal durability token{i}" }}"#
        ))?;
    }

    // Initial TCP bootstrap: first inject a mid-stream drop, verify zero corruption, then succeed.
    {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(io_err)?;
        let addr = listener.local_addr().map_err(io_err)?;
        std::thread::scope(|s| -> Result<(), Error> {
            let h = s.spawn(|| {
                let _ =
                    serve_bootstrap_one_faulty(&mut primary, &listener, BootstrapStreamFault::DropAfterBytes(32));
            });
            let drop_res =
                bootstrap_follower_over_tcp(addr, &follower_dir, Duration::from_secs(5));
            let _ = h.join();
            if drop_res.is_ok() {
                return Err(Error::runtime("chaos: mid-bootstrap drop unexpectedly succeeded"));
            }
            Ok(())
        })?;
        if follower_dir.exists() {
            return Err(Error::runtime(
                "chaos: failed mid-bootstrap left active follower_dir behind",
            ));
        }
        let listener = TcpListener::bind("127.0.0.1:0").map_err(io_err)?;
        let addr = listener.local_addr().map_err(io_err)?;
        std::thread::scope(|s| -> Result<(), Error> {
            let h = s.spawn(|| {
                serve_bootstrap_one_faulty(&mut primary, &listener, BootstrapStreamFault::None)
            });
            let f = bootstrap_follower_over_tcp(addr, &follower_dir, Duration::from_secs(5))?;
            drop(f);
            h.join()
                .map_err(|_| Error::runtime("bootstrap thread panicked"))??;
            Ok(())
        })?;
    }

    let mut follower = Db::open_follower(&follower_dir)?.with_embedder(emb.clone());
    let mut rng = cfg.seed;
    let mut next_doc_seq = 6usize;
    let mut report = ReplicationChaosReport {
        rounds_completed: 0,
        converged_gen: follower.r#gen(),
        injected_drops: 1,
        injected_crc_flips: 0,
        injected_slow_acks: 0,
        primary_checkpoints: 0,
        follower_restarts: 0,
        rebootstraps: 0,
        verified_docs: 0,
    };

    for round in 0..cfg.rounds {
        // 1. Mutate primary (insert + conditional CAS update or delete).
        let writes_in_round = 1 + (next_chaos_u64(&mut rng) % 3) as usize;
        for _ in 0..writes_in_round {
            let id_num = next_doc_seq;
            next_doc_seq += 1;
            let wing = if id_num % 2 == 0 { "rag" } else { "sys" };
            primary.run(&format!(
                r#"insert docs {{ id: "c-{id_num}", uri: "chaos://{id_num}", wing: "{wing}", title: "Round {round} doc {id_num}", body: "chaos replication body round{round} item{id_num} lexprobe" }}"#
            ))?;
        }
        if round % 2 == 1 {
            let h = primary.run("docs | take 2")?;
            let rows = &h.rows;
            if let Some(target) = rows.first()
                && let Some(id) = target.get("id").and_then(|c| c.text())
                && let Some(hash) = target.get("hash").and_then(|c| c.text())
            {
                let upd_stmt = format!(
                    r#"update docs [id == "{id}"] cas "{hash}" {{ title: "Updated round {round}", snippet: "patched chaos snippet round{round} lexprobe" }}"#
                );
                drop(h);
                primary.run(&upd_stmt)?;
            }
        }
        if round % 4 == 3 {
            let h = primary.run("docs | take 3")?;
            let rows = &h.rows;
            if let Some(target) = rows.last()
                && let Some(id) = target.get("id").and_then(|c| c.text())
                && let Some(hash) = target.get("hash").and_then(|c| c.text())
            {
                let del_stmt = format!(r#"delete docs [id == "{id}"] cas "{hash}""#);
                drop(h);
                primary.run(&del_stmt)?;
            }
        }

        // Occasionally checkpoint primary (compacting primary WAL and requiring follower re-bootstrap).
        let did_primary_ckpt = round > 0 && round % 5 == 0;
        if did_primary_ckpt {
            primary.checkpoint()?;
            report.primary_checkpoints += 1;
        }

        // 2. Inject a deterministic transport fault before converging this round.
        if !did_primary_ckpt {
            let fault_choice = round % 4;
            let fault = match fault_choice {
                0 => {
                    report.injected_drops += 1;
                    ShipStreamFault::DropMidPayload(10)
                }
                1 => {
                    report.injected_crc_flips += 1;
                    ShipStreamFault::FlipPayloadBit(19)
                }
                2 => {
                    report.injected_slow_acks += 1;
                    ShipStreamFault::StallBeforeSend(cfg.slow_ack_delay)
                }
                _ => ShipStreamFault::SplitOneByteChunks,
            };

            let since = follower.r#gen();
            let listener = TcpListener::bind("127.0.0.1:0").map_err(io_err)?;
            let addr = listener.local_addr().map_err(io_err)?;
            let serve_opts = ServeOpts::default();
            let pull_res = std::thread::scope(|s| -> Result<Vec<u8>, Error> {
                let h = s.spawn(|| serve_wal_one_faulty(&primary, &listener, &serve_opts, fault));
                let r = super::pull(addr, since);
                let _ = h.join();
                r
            });

            match fault {
                ShipStreamFault::DropMidPayload(_) | ShipStreamFault::DropMidHeader(_) => {
                    if pull_res.is_ok() {
                        return Err(Error::runtime(
                            "chaos: DropMidPayload was not rejected by pull",
                        ));
                    }
                    if follower.r#gen() != since {
                        return Err(Error::runtime(
                            "chaos: follower generation mutated on dropped pull",
                        ));
                    }
                }
                ShipStreamFault::FlipPayloadBit(_) => {
                    let corrupted = pull_res?;
                    if follower.apply_wal(&corrupted).is_ok() {
                        return Err(Error::runtime(
                            "chaos: FlipPayloadBit was not rejected by follower.apply_wal",
                        ));
                    }
                    if follower.r#gen() != since {
                        return Err(Error::runtime(
                            "chaos: follower generation mutated on corrupt CRC frame",
                        ));
                    }
                }
                ShipStreamFault::StallBeforeSend(_) | ShipStreamFault::SplitOneByteChunks => {
                    let frames = pull_res?;
                    follower.apply_wal(&frames)?;
                }
                ShipStreamFault::None => unreachable!(),
            }
        }

        // 3. Converge follower with primary (either incremental WAL pull or re-bootstrap after primary checkpoint).
        if follower.r#gen() < primary.r#gen() {
            if did_primary_ckpt {
                drop(follower);
                let _ = std::fs::remove_dir_all(&follower_dir);
                let listener = TcpListener::bind("127.0.0.1:0").map_err(io_err)?;
                let addr = listener.local_addr().map_err(io_err)?;
                std::thread::scope(|s| -> Result<(), Error> {
                    let h = s.spawn(|| {
                        serve_bootstrap_one_faulty(
                            &mut primary,
                            &listener,
                            BootstrapStreamFault::None,
                        )
                    });
                    let _f =
                        bootstrap_follower_over_tcp(addr, &follower_dir, Duration::from_secs(5))?;
                    h.join()
                        .map_err(|_| Error::runtime("rebootstrap thread panicked"))??;
                    Ok(())
                })?;
                follower = Db::open_follower(&follower_dir)?.with_embedder(emb.clone());
                report.rebootstraps += 1;
            } else {
                let since = follower.r#gen();
                let listener = TcpListener::bind("127.0.0.1:0").map_err(io_err)?;
                let addr = listener.local_addr().map_err(io_err)?;
                let frames = std::thread::scope(|s| -> Result<Vec<u8>, Error> {
                    let h = s.spawn(|| super::serve_one(&primary, &listener));
                    let r = super::pull(addr, since);
                    h.join()
                        .map_err(|_| Error::runtime("serve_one thread panicked"))??;
                    r
                })?;
                follower.apply_wal(&frames)?;
            }
        }

        // 4. Periodically restart follower (with and without follower checkpoint) to verify crash/reopen durability.
        if round % 3 == 2 {
            if round % 6 == 5 {
                follower.checkpoint()?;
            }
            drop(follower);
            follower = Db::open_follower(&follower_dir)?.with_embedder(emb.clone());
            report.follower_restarts += 1;
        }

        if follower.r#gen() != primary.r#gen() {
            return Err(Error::runtime(format!(
                "chaos round {round}: generation mismatch (primary={}, follower={})",
                primary.r#gen(),
                follower.r#gen()
            )));
        }
        report.rounds_completed += 1;
    }

    // Final invariant verification across rows, secondary indexes, FTS, and vector search.
    let p_rows = primary.run("docs | sort id | take all")?.rows.clone();
    let f_rows = follower.run("docs | sort id | take all")?.rows.clone();
    if p_rows != f_rows {
        return Err(Error::runtime(format!(
            "chaos convergence mismatch: primary rows ({}) != follower rows ({})",
            p_rows.len(),
            f_rows.len()
        )));
    }
    let p_idx = primary.run(r#"docs | wing == "rag" | sort id | { id, title } | take all"#)?.rows.clone();
    let f_idx = follower.run(r#"docs | wing == "rag" | sort id | { id, title } | take all"#)?.rows.clone();
    if p_idx != f_idx {
        return Err(Error::runtime(
            "chaos convergence mismatch: secondary index query diverged",
        ));
    }
    let p_lex = primary.run(r#"docs | search lex "lexprobe" | sort id | { id } | take 20"#)?.rows.clone();
    let f_lex = follower.run(r#"docs | search lex "lexprobe" | sort id | { id } | take 20"#)?.rows.clone();
    if p_lex != f_lex {
        return Err(Error::runtime(
            "chaos convergence mismatch: FTS lexical search diverged",
        ));
    }
    let p_vec = primary.run(r#"docs | search vec "chaos durability" | { id } | take 5"#)?.rows.clone();
    let f_vec = follower.run(r#"docs | search vec "chaos durability" | { id } | take 5"#)?.rows.clone();
    if p_vec != f_vec {
        return Err(Error::runtime(
            "chaos convergence mismatch: vector search diverged",
        ));
    }

    report.converged_gen = follower.r#gen();
    report.verified_docs = f_rows.len();
    Ok(report)
}

impl super::NetStream {
    pub(crate) fn shutdown_both(&self) {
        let _ = self.tcp().shutdown(Shutdown::Both);
    }
}
