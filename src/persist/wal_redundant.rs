//! Redundant & self-healing WAL engine (`LIN\x07` hash-chained dual-CRC frames,
//! Reed-Solomon `RS(K, 2)` XOR+GF(256) parity stripes, double-buffered sealed `head`,
//! and synchronous Dual-WAL directory mirroring with bidirectional failover/healing).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Error;

use super::types::{
    Head, LOG_MAGIC_CHAINED, LOG_MAGIC_CHECKSUM, LOG_MAGIC_ENCRYPTED, LOG_MAGIC_V1, LOG_MAGIC_V2,
    MAX_RECORD, SyncMode,
};
use super::wal::{
    atomic_write, decode_frame, durable_sync, ensure_dir, head_path, io_err, io_err_from_os,
    log_path, peek_column_gen, read_head, snapshot_path, sync_dir_checked, sync_file_durable,
    write_head,
};

/// File name for the Reed-Solomon `RS(K, 2)` FEC parity sidecar inside a data directory.
pub const WAL_FEC_NAME: &str = "log.fec";
/// File name for the sealed double-buffered `head` backup inside a data directory.
pub const HEAD_BAK_NAME: &str = "head.bak";

/// Genesis rolling chain seed for `LIN\x07` frame `lsn == 1`.
pub const WAL_CHAIN_GENESIS: u32 = 0x4C49_4E37; // "LIN7"
/// Seed for the orthogonal 32-bit avalanche digest (`xxh_tag`) paired with `CRC32C`.
pub const WAL_XXH_SEED: u32 = 0x9E37_79B1;

const FEC_FILE_MAGIC: [u8; 4] = *b"LFEC";
const FEC_RECORD_MAGIC: [u8; 4] = *b"LSTR";
const FEC_VERSION: u8 = 1;
const HEAD_BAK_MAGIC: [u8; 4] = *b"LHD7";
const HEAD_BAK_VERSION: u8 = 1;

/// File name for the durable rollback watermark inside a data directory.
pub const ROLLBACK_MARKER_NAME: &str = "rollback.len";

/// Durable rollback watermark: written before either WAL is truncated so `heal_wal_dir` never
/// restores a longer, pre-rollback mirror tail after a crash in the middle of rollback.
pub fn rollback_marker_path(dir: &Path) -> PathBuf {
    dir.join(ROLLBACK_MARKER_NAME)
}

pub(crate) fn write_rollback_marker(
    dir: &Path,
    log_bytes: u64,
    sync: SyncMode,
) -> Result<(), Error> {
    let path = rollback_marker_path(dir);
    let tmp = path.with_extension("len.tmp");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(io_err)?;
        f.write_all(&log_bytes.to_le_bytes()).map_err(io_err)?;
        if sync == SyncMode::Full {
            sync_file_durable(&f).map_err(io_err_from_os)?;
        }
    }
    std::fs::rename(&tmp, &path).map_err(io_err)?;
    if sync == SyncMode::Full {
        let _ = sync_dir_checked(dir);
    }
    Ok(())
}

pub(crate) fn clear_rollback_marker(dir: &Path, sync: SyncMode) -> Result<(), Error> {
    match std::fs::remove_file(rollback_marker_path(dir)) {
        Ok(()) => {
            if sync == SyncMode::Full {
                let _ = sync_dir_checked(dir);
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err(e)),
    }
}

fn read_rollback_marker(dir: &Path) -> Option<u64> {
    let bytes = std::fs::read(rollback_marker_path(dir)).ok()?;
    let arr: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    Some(u64::from_le_bytes(arr))
}

/// Configuration for redundant, self-healing WAL durability (`OpenConfig::with_wal_redundancy`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalRedundancyConfig {
    /// Emit `LIN\x07` hash-chained frames (`lsn` + `prev_chain_crc` + `xxh_tag` + `crc32c`).
    pub chained_v7: bool,
    /// Number of WAL frames grouped into each `RS(K, 2)` dual-parity FEC stripe (`0` disables FEC;
    /// values `1..=64` enable `log.fec` recovery of up to 2 destroyed frames/sectors per stripe).
    pub fec_stripe_frames: usize,
    /// Maintain a sealed `head.bak` alongside `head` for automatic metadata bit-rot healing.
    pub double_head: bool,
    /// Optional secondary directory (e.g. on a separate disk/volume) receiving synchronous
    /// mirrored writes of `log`, `log.fec`, `head`, `head.bak`, and `snapshot`.
    pub mirror_dir: Option<PathBuf>,
}

impl Default for WalRedundancyConfig {
    fn default() -> Self {
        Self {
            chained_v7: true,
            fec_stripe_frames: 4,
            double_head: true,
            mirror_dir: None,
        }
    }
}

impl WalRedundancyConfig {
    /// Maximum single-directory protection: `LIN\x07` hash chain + `RS(4, 2)` FEC + `head.bak`.
    pub fn local_max() -> Self {
        Self::default()
    }

    /// Maximum dual-directory protection: `local_max()` + synchronous mirror directory.
    pub fn mirrored(mirror_dir: impl Into<PathBuf>) -> Self {
        Self {
            mirror_dir: Some(mirror_dir.into()),
            ..Self::default()
        }
    }

    pub fn with_stripe_frames(mut self, k: usize) -> Self {
        self.fec_stripe_frames = k.min(64);
        self
    }

    pub fn with_mirror_dir(mut self, mirror_dir: impl Into<PathBuf>) -> Self {
        self.mirror_dir = Some(mirror_dir.into());
        self
    }
}

/// Audit summary returned by [`verify_wal_chain`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WalChainAuditReport {
    pub valid: bool,
    pub total_frames: usize,
    pub v7_chained_frames: usize,
    pub legacy_frames: usize,
    pub first_lsn: Option<u64>,
    pub last_lsn: Option<u64>,
    pub terminal_chain_crc: u32,
    pub broken_at_offset: Option<u64>,
    pub error_reason: Option<String>,
}

/// Diagnostic and recovery counters returned by [`heal_wal_dir`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WalHealReport {
    pub head_healed_from_bak: bool,
    pub head_bak_refreshed: bool,
    pub frames_healed_via_fec: usize,
    pub stripes_verified: usize,
    pub fec_rebuilt_from_log: bool,
    pub primary_restored_from_mirror: bool,
    pub mirror_restored_from_primary: bool,
}

// ============================================================================
// Orthogonal 32-bit Prime-Avalanche Digest (`xxh_tag`) + Rolling Chain Step
// ============================================================================

const PRIME32_1: u32 = 0x9E37_79B1;
const PRIME32_2: u32 = 0x85EB_CA77;
const PRIME32_3: u32 = 0xC2B2_AE3D;
const PRIME32_4: u32 = 0x27D4_EB2F;
const PRIME32_5: u32 = 0x1656_67B1;

/// Fast XXH32-inspired 4-lane avalanche digest. Paired with hardware Castagnoli `CRC32C`
/// so linear GF(2) multi-bit collisions in CRC32 cannot masquerade as valid frames.
#[inline]
pub fn xxh32_avalanche(seed: u32, data: &[u8]) -> u32 {
    let len = data.len() as u32;
    let mut h32: u32;
    let mut chunks = data.chunks_exact(16);
    if data.len() >= 16 {
        let mut v1 = seed.wrapping_add(PRIME32_1).wrapping_add(PRIME32_2);
        let mut v2 = seed.wrapping_add(PRIME32_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME32_1);
        for chunk in &mut chunks {
            let p1 = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let p2 = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let p3 = u32::from_le_bytes(chunk[8..12].try_into().unwrap());
            let p4 = u32::from_le_bytes(chunk[12..16].try_into().unwrap());
            v1 = v1
                .wrapping_add(p1.wrapping_mul(PRIME32_2))
                .rotate_left(13)
                .wrapping_mul(PRIME32_1);
            v2 = v2
                .wrapping_add(p2.wrapping_mul(PRIME32_2))
                .rotate_left(13)
                .wrapping_mul(PRIME32_1);
            v3 = v3
                .wrapping_add(p3.wrapping_mul(PRIME32_2))
                .rotate_left(13)
                .wrapping_mul(PRIME32_1);
            v4 = v4
                .wrapping_add(p4.wrapping_mul(PRIME32_2))
                .rotate_left(13)
                .wrapping_mul(PRIME32_1);
        }
        h32 = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
    } else {
        h32 = seed.wrapping_add(PRIME32_5);
    }

    h32 = h32.wrapping_add(len);
    let rem = chunks.remainder();
    let mut rem_chunks = rem.chunks_exact(4);
    for c4 in &mut rem_chunks {
        let k1 = u32::from_le_bytes(c4.try_into().unwrap());
        h32 = h32
            .wrapping_add(k1.wrapping_mul(PRIME32_3))
            .rotate_left(17)
            .wrapping_mul(PRIME32_4);
    }
    for &b in rem_chunks.remainder() {
        h32 = h32
            .wrapping_add((b as u32).wrapping_mul(PRIME32_5))
            .rotate_left(11)
            .wrapping_mul(PRIME32_1);
    }

    h32 ^= h32 >> 15;
    h32 = h32.wrapping_mul(PRIME32_2);
    h32 ^= h32 >> 13;
    h32 = h32.wrapping_mul(PRIME32_3);
    h32 ^= h32 >> 16;
    h32
}

/// Non-commutative chain link derivation from `(prev_chain_crc, lsn, xxh_tag, crc32c)`.
#[inline]
pub fn next_chain_crc(prev_chain_crc: u32, lsn: u64, xxh_tag: u32, crc32c: u32) -> u32 {
    let mut buf = [0u8; 20];
    buf[0..4].copy_from_slice(&prev_chain_crc.to_le_bytes());
    buf[4..12].copy_from_slice(&lsn.to_le_bytes());
    buf[12..16].copy_from_slice(&xxh_tag.to_le_bytes());
    buf[16..20].copy_from_slice(&crc32c.to_le_bytes());
    let c = crate::crc::hardware_crc32c(&buf);
    let x = xxh32_avalanche(WAL_CHAIN_GENESIS, &buf);
    c ^ x.rotate_left(7)
}

// ============================================================================
// Compile-Time GF(2^8) Reed-Solomon Dual-Parity Arithmetic (`0x11D`)
// ============================================================================

const GF_POLY: u16 = 0x11D;

const GF_TABLES: ([u8; 512], [u8; 256]) = {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= GF_POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    (exp, log)
};

#[inline]
pub const fn gf256_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let la = GF_TABLES.1[a as usize] as usize;
    let lb = GF_TABLES.1[b as usize] as usize;
    GF_TABLES.0[la + lb]
}

#[inline]
pub const fn gf256_inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    let la = GF_TABLES.1[a as usize] as usize;
    GF_TABLES.0[255 - la]
}

#[inline]
pub const fn gf256_generator(slot: usize) -> u8 {
    // Distinct non-zero generators alpha^(slot + 1) for slot in 0..254
    GF_TABLES.0[(slot % 254) + 1]
}

#[inline]
fn xor_slice_into(dst: &mut [u8], src: &[u8]) {
    let n = dst.len().min(src.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let a = u64::from_le_bytes(dst[i..i + 8].try_into().unwrap());
        let b = u64::from_le_bytes(src[i..i + 8].try_into().unwrap());
        dst[i..i + 8].copy_from_slice(&(a ^ b).to_le_bytes());
        i += 8;
    }
    while i < n {
        dst[i] ^= src[i];
        i += 1;
    }
}

#[inline]
fn gf256_mul_xor_slice_into(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        xor_slice_into(dst, src);
        return;
    }
    let log_c = GF_TABLES.1[coeff as usize] as usize;
    let exp = &GF_TABLES.0;
    let log = &GF_TABLES.1;
    let n = dst.len().min(src.len());
    for i in 0..n {
        let s = src[i];
        if s != 0 {
            dst[i] ^= exp[log[s as usize] as usize + log_c];
        }
    }
}

// ============================================================================
// `LIN\x07` Hash-Chained Dual-Checksum Frame Encoding & Verification
// ============================================================================

/// Parsed metadata from a `LIN\x07` frame envelope (`payload` starts after the 8-byte `magic+len`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V7FrameEnvelope<'a> {
    pub codec: u8,
    pub lsn: u64,
    pub prev_chain_crc: u32,
    pub inner_payload: &'a [u8],
    pub xxh_tag: u32,
    pub crc32c: u32,
    pub next_chain_crc: u32,
}

/// Encode a `LIN\x07` hash-chained WAL frame (`magic + len + codec + lsn + prev_chain_crc + payload + xxh_tag + crc32c`).
/// Returns `(framed_bytes, next_chain_crc)`.
pub fn encode_v7_chained_frame(
    codec: u8,
    lsn: u64,
    prev_chain_crc: u32,
    inner_payload: &[u8],
) -> Result<(Vec<u8>, u32), Error> {
    let Some(envelope_len) = inner_payload
        .len()
        .checked_add(21)
        .filter(|&n| n <= MAX_RECORD as usize)
    else {
        return Err(io_err("v7 log record exceeds 16MiB"));
    };
    let mut out = Vec::with_capacity(8 + envelope_len);
    out.extend_from_slice(&LOG_MAGIC_CHAINED);
    out.extend_from_slice(&(envelope_len as u32).to_le_bytes());
    out.push(codec);
    out.extend_from_slice(&lsn.to_le_bytes());
    out.extend_from_slice(&prev_chain_crc.to_le_bytes());
    out.extend_from_slice(inner_payload);
    let xxh = xxh32_avalanche(WAL_XXH_SEED, &out[8..]);
    out.extend_from_slice(&xxh.to_le_bytes());
    let crc = crate::crc::hardware_crc32c(&out[8..]);
    out.extend_from_slice(&crc.to_le_bytes());
    let next_crc = next_chain_crc(prev_chain_crc, lsn, xxh, crc);
    Ok((out, next_crc))
}

/// Verify and unpack a `LIN\x07` payload slice (`frame[8..]`, i.e. after `magic + u32 len`).
pub fn verify_v7_frame_payload(payload: &[u8]) -> Result<V7FrameEnvelope<'_>, Error> {
    // Minimum payload: 1 (codec) + 8 (lsn) + 4 (prev_chain_crc) + 1 (body) + 4 (xxh) + 4 (crc32c) = 22
    if payload.len() < 22 {
        return Err(io_err("truncated v7 wal payload"));
    }
    let crc_off = payload.len() - 4;
    let xxh_off = payload.len() - 8;
    let stored_crc = u32::from_le_bytes(payload[crc_off..].try_into().unwrap());
    let calc_crc = crate::crc::hardware_crc32c(&payload[..crc_off]);
    if calc_crc != stored_crc {
        return Err(io_err("bad v7 wal crc32c"));
    }
    let stored_xxh = u32::from_le_bytes(payload[xxh_off..crc_off].try_into().unwrap());
    let calc_xxh = xxh32_avalanche(WAL_XXH_SEED, &payload[..xxh_off]);
    if calc_xxh != stored_xxh {
        return Err(io_err("bad v7 wal xxh32 tag"));
    }
    let codec = payload[0];
    let lsn = u64::from_le_bytes(payload[1..9].try_into().unwrap());
    let prev_chain_crc = u32::from_le_bytes(payload[9..13].try_into().unwrap());
    let inner_payload = &payload[13..xxh_off];
    let next_crc = next_chain_crc(prev_chain_crc, lsn, stored_xxh, stored_crc);
    Ok(V7FrameEnvelope {
        codec,
        lsn,
        prev_chain_crc,
        inner_payload,
        xxh_tag: stored_xxh,
        crc32c: stored_crc,
        next_chain_crc: next_crc,
    })
}

/// Peek `rec_gen` from a `LIN\x07` frame payload (`frame[8..]`) for fast skip during WAL replay/export.
#[inline]
pub(crate) fn peek_v7_column_gen(payload: &[u8]) -> Option<u64> {
    if payload.len() >= 22 && matches!(payload[0], 2 | 3 | 5) {
        peek_column_gen(&payload[13..payload.len() - 8])
    } else {
        None
    }
}

/// Convert a valid `LIN\x06` frame (`magic + len + codec + inner + crc32c`) into a `LIN\x07`
/// hash-chained dual-CRC frame without re-serializing the inner payload.
pub fn upgrade_v6_frame_to_v7(
    v6_frame: &[u8],
    lsn: u64,
    prev_chain_crc: u32,
) -> Result<(Vec<u8>, u32), Error> {
    if v6_frame.len() < 14 || v6_frame[..4] != LOG_MAGIC_CHECKSUM {
        return Err(io_err("expected LIN\\x06 frame to upgrade"));
    }
    let len = u32::from_le_bytes(v6_frame[4..8].try_into().unwrap()) as usize;
    if v6_frame.len() != 8 + len {
        return Err(io_err("mismatched LIN\\x06 frame length"));
    }
    let codec = v6_frame[8];
    let inner = &v6_frame[9..v6_frame.len() - 4];
    encode_v7_chained_frame(codec, lsn, prev_chain_crc, inner)
}

/// Verify any single raw WAL frame (`LIN\x07`, `LIN\x06`, `LIN\x01`, `LIN\x02`) and return `(crc32c, xxh_tag)`.
pub fn check_raw_wal_frame(frame: &[u8]) -> Result<(u32, u32), Error> {
    if frame.len() < 9 {
        return Err(io_err("frame shorter than header"));
    }
    let magic: [u8; 4] = frame[0..4].try_into().unwrap();
    let len = u32::from_le_bytes(frame[4..8].try_into().unwrap()) as usize;
    if len == 0 || len > MAX_RECORD as usize || frame.len() != 8 + len {
        return Err(io_err("frame length mismatch"));
    }
    if magic == LOG_MAGIC_CHAINED {
        let env = verify_v7_frame_payload(&frame[8..])?;
        // Ensure inner codec tag is recognized:
        if !matches!(env.codec, 1..=5) {
            return Err(io_err("unknown v7 inner codec"));
        }
    } else {
        decode_frame(&magic, &frame[8..])?;
    }
    let full_crc = crate::crc::hardware_crc32c(frame);
    let full_xxh = xxh32_avalanche(WAL_XXH_SEED, frame);
    Ok((full_crc, full_xxh))
}

/// Audit the hash chain, monotonic LSNs, and dual checksums across an entire WAL file.
pub fn verify_wal_chain(dir: &Path) -> Result<WalChainAuditReport, Error> {
    let dir_enc = super::wal_crypto::lookup_dir_wal_encryption(dir);
    super::wal_crypto::with_wal_encryption_scope(dir_enc.as_ref(), || verify_wal_chain_inner(dir))
}

fn verify_wal_chain_inner(dir: &Path) -> Result<WalChainAuditReport, Error> {
    let lp = log_path(dir);
    let bytes = match fs::read(&lp) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WalChainAuditReport {
                valid: true,
                terminal_chain_crc: WAL_CHAIN_GENESIS,
                ..Default::default()
            });
        }
        Err(e) => return Err(io_err(e)),
    };

    let mut report = WalChainAuditReport {
        valid: true,
        terminal_chain_crc: WAL_CHAIN_GENESIS,
        ..Default::default()
    };
    let mut pos = 0usize;
    let mut expected_prev = WAL_CHAIN_GENESIS;
    let mut expected_lsn = 1u64;

    while pos < bytes.len() {
        if bytes[pos..].iter().all(|&b| b == 0) {
            break;
        }
        if pos + 8 > bytes.len() {
            report.valid = false;
            report.broken_at_offset = Some(pos as u64);
            report.error_reason = Some("truncated frame header".to_string());
            return Ok(report);
        }
        let head: [u8; 4] = bytes[pos..pos + 4].try_into().unwrap();
        if head != LOG_MAGIC_CHAINED
            && head != LOG_MAGIC_CHECKSUM
            && head != LOG_MAGIC_ENCRYPTED
            && head != LOG_MAGIC_V1
            && head != LOG_MAGIC_V2
        {
            report.valid = false;
            report.broken_at_offset = Some(pos as u64);
            report.error_reason = Some("unknown frame magic".to_string());
            return Ok(report);
        }
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_RECORD as usize || pos + 8 + len > bytes.len() {
            report.valid = false;
            report.broken_at_offset = Some(pos as u64);
            report.error_reason = Some("invalid or truncated frame length".to_string());
            return Ok(report);
        }
        let payload = &bytes[pos + 8..pos + 8 + len];
        if head == LOG_MAGIC_CHAINED {
            match verify_v7_frame_payload(payload) {
                Ok(env) => {
                    if env.lsn != expected_lsn {
                        report.valid = false;
                        report.broken_at_offset = Some(pos as u64);
                        report.error_reason = Some(format!(
                            "lsn discontinuity: expected {expected_lsn}, got {}",
                            env.lsn
                        ));
                        return Ok(report);
                    }
                    if env.prev_chain_crc != expected_prev {
                        report.valid = false;
                        report.broken_at_offset = Some(pos as u64);
                        report.error_reason = Some(format!(
                            "broken prev_chain_crc at lsn {}: expected {:#010x}, got {:#010x}",
                            env.lsn, expected_prev, env.prev_chain_crc
                        ));
                        return Ok(report);
                    }
                    if report.first_lsn.is_none() {
                        report.first_lsn = Some(env.lsn);
                    }
                    report.last_lsn = Some(env.lsn);
                    expected_prev = env.next_chain_crc;
                    expected_lsn += 1;
                    report.terminal_chain_crc = expected_prev;
                    report.v7_chained_frames += 1;
                }
                Err(e) => {
                    report.valid = false;
                    report.broken_at_offset = Some(pos as u64);
                    report.error_reason = Some(e.message);
                    return Ok(report);
                }
            }
        } else {
            if let Err(e) = decode_frame(&head, payload) {
                report.valid = false;
                report.broken_at_offset = Some(pos as u64);
                report.error_reason = Some(e.message);
                return Ok(report);
            }
            report.legacy_frames += 1;
        }
        report.total_frames += 1;
        pos += 8 + len;
    }

    Ok(report)
}

// ============================================================================
// Double-Buffered Sealed `Head` (`head` + `head.bak`)
// ============================================================================

pub fn head_bak_path(dir: &Path) -> PathBuf {
    dir.join(HEAD_BAK_NAME)
}

fn encode_head_bak(head: &Head) -> Result<Vec<u8>, Error> {
    let json = serde_json::to_vec(head).map_err(io_err)?;
    let mut out = Vec::with_capacity(4 + 1 + 8 + 4 + json.len() + 8);
    out.extend_from_slice(&HEAD_BAK_MAGIC);
    out.push(HEAD_BAK_VERSION);
    out.extend_from_slice(&head.r#gen.to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    let xxh = xxh32_avalanche(WAL_XXH_SEED, &out);
    out.extend_from_slice(&xxh.to_le_bytes());
    let crc = crate::crc::hardware_crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

fn decode_head_bak(bytes: &[u8]) -> Result<Head, Error> {
    if bytes.len() < 25 || bytes[..4] != HEAD_BAK_MAGIC || bytes[4] != HEAD_BAK_VERSION {
        return Err(io_err("invalid head.bak magic or version"));
    }
    let crc_off = bytes.len() - 4;
    let xxh_off = bytes.len() - 8;
    let stored_crc = u32::from_le_bytes(bytes[crc_off..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&bytes[..crc_off]) != stored_crc {
        return Err(io_err("corrupt head.bak crc32c"));
    }
    let stored_xxh = u32::from_le_bytes(bytes[xxh_off..crc_off].try_into().unwrap());
    if xxh32_avalanche(WAL_XXH_SEED, &bytes[..xxh_off]) != stored_xxh {
        return Err(io_err("corrupt head.bak xxh32"));
    }
    let recorded_gen = u64::from_le_bytes(bytes[5..13].try_into().unwrap());
    let json_len = u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize;
    if 17 + json_len != xxh_off {
        return Err(io_err("corrupt head.bak payload length"));
    }
    let head: Head = serde_json::from_slice(&bytes[17..xxh_off]).map_err(io_err)?;
    if head.r#gen != recorded_gen {
        return Err(io_err("corrupt head.bak generation mismatch"));
    }
    Ok(head)
}

/// Write both `head` and dual-CRC sealed `head.bak` atomically.
pub fn write_head_redundant(dir: &Path, head: &Head) -> Result<(), Error> {
    let bak_bytes = encode_head_bak(head)?;
    atomic_write(&head_bak_path(dir), &bak_bytes)?;
    write_head(dir, head)
}

/// Read `head` with automatic verification and self-healing against `head.bak`.
pub fn read_head_redundant(dir: &Path) -> Result<(Option<Head>, bool, bool), Error> {
    let primary = read_head(dir);
    let bak = match fs::read(head_bak_path(dir)) {
        Ok(b) if !b.is_empty() => decode_head_bak(&b).ok(),
        _ => None,
    };

    match (primary, bak) {
        (Ok(Some(p)), Some(b)) => {
            let snap_gen = super::snapshot::read_snapshot(dir)
                .ok()
                .flatten()
                .map(|s| s.r#gen)
                .unwrap_or(0);
            if p.r#gen == b.r#gen && p.catalog_hash == b.catalog_hash && p.embed_id == b.embed_id {
                Ok((Some(p), false, false))
            } else if b.r#gen > p.r#gen && b.r#gen >= snap_gen {
                // `head` reverted or suffered bit-rot lowering gen; heal `head` from sealed `head.bak`.
                let _ = write_head(dir, &b);
                Ok((Some(b), true, false))
            } else {
                // `head` is newer than `head.bak` (or `snapshot` already advanced past `head.bak`); refresh `head.bak`.
                if let Ok(enc) = encode_head_bak(&p) {
                    let _ = atomic_write(&head_bak_path(dir), &enc);
                }
                Ok((Some(p), false, true))
            }
        }
        (Ok(Some(p)), None) => {
            // `head` is healthy; `head.bak` missing or damaged -> refresh `head.bak`.
            let refreshed = if let Ok(enc) = encode_head_bak(&p) {
                atomic_write(&head_bak_path(dir), &enc).is_ok()
            } else {
                false
            };
            Ok((Some(p), false, refreshed))
        }
        (Err(_) | Ok(None), Some(b)) => {
            let snap_gen = super::snapshot::read_snapshot(dir)
                .ok()
                .flatten()
                .map(|s| s.r#gen)
                .unwrap_or(0);
            if snap_gen > b.r#gen {
                if let Ok(Some(snap)) = super::snapshot::read_snapshot(dir) {
                    let recovered_head = Head {
                        r#gen: snap.r#gen,
                        catalog_hash: snap.catalog_hash,
                        embed_id: snap.embed_id,
                    };
                    write_head(dir, &recovered_head)?;
                    if let Ok(enc) = encode_head_bak(&recovered_head) {
                        let _ = atomic_write(&head_bak_path(dir), &enc);
                    }
                    return Ok((Some(recovered_head), true, true));
                }
            }
            // `head` corrupted or missing -> heal `head` from verified `head.bak`!
            write_head(dir, &b)?;
            Ok((Some(b), true, false))
        }
        (Ok(None), None) => Ok((None, false, false)),
        (Err(e), None) => Err(e),
    }
}

// ============================================================================
// Reed-Solomon `RS(K, 2)` Dual-Parity (`P = XOR` + `Q = GF(256)`) FEC Sidecar
// ============================================================================

pub fn wal_fec_path(dir: &Path) -> PathBuf {
    dir.join(WAL_FEC_NAME)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecFrameMeta {
    pub offset: u64,
    pub len: u32,
    pub crc32c: u32,
    pub xxh_tag: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FecStripeRecord {
    pub stripe_id: u64,
    pub k_cap: u16,
    pub frames: Vec<FecFrameMeta>,
    pub max_len: u32,
    pub p_parity: Vec<u8>,
    pub q_parity: Vec<u8>,
}

impl FecStripeRecord {
    pub fn build(stripe_id: u64, k_cap: usize, raw_frames: &[(u64, &[u8])]) -> Self {
        let max_len = raw_frames.iter().map(|(_, b)| b.len()).max().unwrap_or(0);
        let mut p_parity = vec![0u8; max_len];
        let mut q_parity = vec![0u8; max_len];
        let mut metas = Vec::with_capacity(raw_frames.len());

        for (slot, &(offset, bytes)) in raw_frames.iter().enumerate() {
            let crc32c = crate::crc::hardware_crc32c(bytes);
            let xxh_tag = xxh32_avalanche(WAL_XXH_SEED, bytes);
            xor_slice_into(&mut p_parity, bytes);
            gf256_mul_xor_slice_into(&mut q_parity, bytes, gf256_generator(slot));
            metas.push(FecFrameMeta {
                offset,
                len: bytes.len() as u32,
                crc32c,
                xxh_tag,
            });
        }

        Self {
            stripe_id,
            k_cap: k_cap as u16,
            frames: metas,
            max_len: max_len as u32,
            p_parity,
            q_parity,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let m = self.frames.len();
        let max_len = self.max_len as usize;
        let body_len = 8 + 2 + 2 + m * 20 + 4 + max_len * 2;
        let mut out = Vec::with_capacity(4 + 4 + body_len + 8);
        out.extend_from_slice(&FEC_RECORD_MAGIC);
        out.extend_from_slice(&((body_len + 8) as u32).to_le_bytes());
        out.extend_from_slice(&self.stripe_id.to_le_bytes());
        out.extend_from_slice(&self.k_cap.to_le_bytes());
        out.extend_from_slice(&(m as u16).to_le_bytes());
        for meta in &self.frames {
            out.extend_from_slice(&meta.offset.to_le_bytes());
            out.extend_from_slice(&meta.len.to_le_bytes());
            out.extend_from_slice(&meta.crc32c.to_le_bytes());
            out.extend_from_slice(&meta.xxh_tag.to_le_bytes());
        }
        out.extend_from_slice(&self.max_len.to_le_bytes());
        out.extend_from_slice(&self.p_parity[..max_len]);
        out.extend_from_slice(&self.q_parity[..max_len]);
        let xxh = xxh32_avalanche(WAL_XXH_SEED, &out[8..]);
        out.extend_from_slice(&xxh.to_le_bytes());
        let crc = crate::crc::hardware_crc32c(&out[8..]);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode_at(bytes: &[u8], pos: &mut usize) -> Result<Option<Self>, Error> {
        if *pos >= bytes.len() {
            return Ok(None);
        }
        if *pos + 8 > bytes.len() {
            return Err(io_err("truncated fec stripe header"));
        }
        if bytes[*pos..*pos + 4] != FEC_RECORD_MAGIC {
            return Err(io_err("bad fec stripe magic"));
        }
        let rec_len = u32::from_le_bytes(bytes[*pos + 4..*pos + 8].try_into().unwrap()) as usize;
        if rec_len < 24 || *pos + 8 + rec_len > bytes.len() {
            return Err(io_err("invalid fec stripe length"));
        }
        let body = &bytes[*pos + 8..*pos + 8 + rec_len];
        let crc_off = body.len() - 4;
        let xxh_off = body.len() - 8;
        let stored_crc = u32::from_le_bytes(body[crc_off..].try_into().unwrap());
        if crate::crc::hardware_crc32c(&body[..crc_off]) != stored_crc {
            return Err(io_err("corrupt fec stripe crc32c"));
        }
        let stored_xxh = u32::from_le_bytes(body[xxh_off..crc_off].try_into().unwrap());
        if xxh32_avalanche(WAL_XXH_SEED, &body[..xxh_off]) != stored_xxh {
            return Err(io_err("corrupt fec stripe xxh32"));
        }
        let stripe_id = u64::from_le_bytes(body[0..8].try_into().unwrap());
        let k_cap = u16::from_le_bytes(body[8..10].try_into().unwrap());
        let m = u16::from_le_bytes(body[10..12].try_into().unwrap()) as usize;
        let metas_end = 12 + m * 20;
        if metas_end + 4 > xxh_off {
            return Err(io_err("corrupt fec meta table"));
        }
        let mut frames = Vec::with_capacity(m);
        for i in 0..m {
            let off = 12 + i * 20;
            frames.push(FecFrameMeta {
                offset: u64::from_le_bytes(body[off..off + 8].try_into().unwrap()),
                len: u32::from_le_bytes(body[off + 8..off + 12].try_into().unwrap()),
                crc32c: u32::from_le_bytes(body[off + 12..off + 16].try_into().unwrap()),
                xxh_tag: u32::from_le_bytes(body[off + 16..off + 20].try_into().unwrap()),
            });
        }
        let max_len =
            u32::from_le_bytes(body[metas_end..metas_end + 4].try_into().unwrap()) as usize;
        let p_start = metas_end + 4;
        let q_start = p_start + max_len;
        if q_start + max_len != xxh_off {
            return Err(io_err("corrupt fec parity payload bounds"));
        }
        let p_parity = body[p_start..q_start].to_vec();
        let q_parity = body[q_start..xxh_off].to_vec();
        *pos += 8 + rec_len;
        Ok(Some(Self {
            stripe_id,
            k_cap,
            frames,
            max_len: max_len as u32,
            p_parity,
            q_parity,
        }))
    }

    /// Reconstruct up to **two** simultaneously corrupted frames inside `log_bytes`!
    /// Returns the number of frames healed (`0`, `1`, or `2`), or `Err` if `>= 3` frames are bad.
    pub fn heal_stripe_in_place(&self, log_bytes: &mut [u8]) -> Result<usize, Error> {
        let m = self.frames.len();
        if m == 0 {
            return Ok(0);
        }
        // If `log` was legitimately truncated before the end of a stripe (crash during write
        // before the trailing frame existed), do NOT resurrect uncommitted bytes beyond EOF!
        for meta in &self.frames {
            let end = (meta.offset as usize).saturating_add(meta.len as usize);
            if end > log_bytes.len() {
                return Ok(0);
            }
        }

        let mut bad_slots: Vec<usize> = Vec::new();
        let mut all_valid_frames_with_other_crc = true;
        for (slot, meta) in self.frames.iter().enumerate() {
            let start = meta.offset as usize;
            let end = start + meta.len as usize;
            let slice = &log_bytes[start..end];
            let crc_ok = crate::crc::hardware_crc32c(slice) == meta.crc32c;
            let xxh_ok = xxh32_avalanche(WAL_XXH_SEED, slice) == meta.xxh_tag;
            if !crc_ok || !xxh_ok || check_raw_wal_frame(slice).is_err() {
                if check_raw_wal_frame(slice).is_err() {
                    all_valid_frames_with_other_crc = false;
                }
                bad_slots.push(slot);
            } else {
                all_valid_frames_with_other_crc = false;
            }
        }

        if bad_slots.is_empty() {
            return Ok(0);
        }
        // Guard against stale `log.fec` from an earlier checkpoint epoch when `m <= 2` and
        // `log_bytes` already holds valid post-checkpoint frames at the start of `log`!
        if bad_slots.len() == m
            && (all_valid_frames_with_other_crc || scan_valid_wal_frames(log_bytes).is_ok())
        {
            return Ok(0);
        }
        if bad_slots.len() > 2 {
            return Err(io_err(format!(
                "stripe {} has {} damaged frames (exceeds RS(K,2) dual-erasure capacity)",
                self.stripe_id,
                bad_slots.len()
            )));
        }

        let max_len = self.max_len as usize;
        if bad_slots.len() == 1 {
            // Single erasure: exact recovery via P (XOR) parity!
            let bad = bad_slots[0];
            let mut rec = self.p_parity.clone();
            for (slot, meta) in self.frames.iter().enumerate() {
                if slot == bad {
                    continue;
                }
                let start = meta.offset as usize;
                let end = start + meta.len as usize;
                xor_slice_into(&mut rec, &log_bytes[start..end]);
            }
            let target_meta = &self.frames[bad];
            let recovered = &rec[..target_meta.len as usize];
            if crate::crc::hardware_crc32c(recovered) != target_meta.crc32c
                || xxh32_avalanche(WAL_XXH_SEED, recovered) != target_meta.xxh_tag
            {
                return Err(io_err(
                    "RS(K,2) single-erasure recovery failed checksum verification",
                ));
            }
            check_raw_wal_frame(recovered)?;
            let start = target_meta.offset as usize;
            log_bytes[start..start + recovered.len()].copy_from_slice(recovered);
            return Ok(1);
        }

        // Dual erasure (`bad_a` and `bad_b`): solve 2x2 linear system over GF(2^8)!
        // P' = A ^ B
        // Q' = g_a * A ^ g_b * B
        // => (g_a ^ g_b) * B = Q' ^ (g_a * P')
        let bad_a = bad_slots[0];
        let bad_b = bad_slots[1];
        let mut p_syn = self.p_parity.clone();
        let mut q_syn = self.q_parity.clone();
        for (slot, meta) in self.frames.iter().enumerate() {
            if slot == bad_a || slot == bad_b {
                continue;
            }
            let start = meta.offset as usize;
            let end = start + meta.len as usize;
            let slice = &log_bytes[start..end];
            xor_slice_into(&mut p_syn, slice);
            gf256_mul_xor_slice_into(&mut q_syn, slice, gf256_generator(slot));
        }

        let ga = gf256_generator(bad_a);
        let gb = gf256_generator(bad_b);
        let inv_diff = gf256_inv(ga ^ gb);

        // rhs = Q' ^ (ga * P')
        let mut rhs = q_syn;
        gf256_mul_xor_slice_into(&mut rhs, &p_syn, ga);

        let mut rec_b = vec![0u8; max_len];
        gf256_mul_xor_slice_into(&mut rec_b, &rhs, inv_diff);

        let mut rec_a = p_syn;
        xor_slice_into(&mut rec_a, &rec_b);

        let meta_a = &self.frames[bad_a];
        let meta_b = &self.frames[bad_b];
        let slice_a = &rec_a[..meta_a.len as usize];
        let slice_b = &rec_b[..meta_b.len as usize];

        if crate::crc::hardware_crc32c(slice_a) != meta_a.crc32c
            || xxh32_avalanche(WAL_XXH_SEED, slice_a) != meta_a.xxh_tag
            || crate::crc::hardware_crc32c(slice_b) != meta_b.crc32c
            || xxh32_avalanche(WAL_XXH_SEED, slice_b) != meta_b.xxh_tag
        {
            return Err(io_err(
                "RS(K,2) dual-erasure recovery failed checksum verification",
            ));
        }
        check_raw_wal_frame(slice_a)?;
        check_raw_wal_frame(slice_b)?;

        let start_a = meta_a.offset as usize;
        log_bytes[start_a..start_a + slice_a.len()].copy_from_slice(slice_a);
        let start_b = meta_b.offset as usize;
        log_bytes[start_b..start_b + slice_b.len()].copy_from_slice(slice_b);
        Ok(2)
    }
}

pub fn write_fec_file(dir: &Path, k_cap: usize, stripes: &[FecStripeRecord]) -> Result<(), Error> {
    let mut out = Vec::with_capacity(16 + stripes.len() * 256);
    out.extend_from_slice(&FEC_FILE_MAGIC);
    out.push(FEC_VERSION);
    out.extend_from_slice(&(k_cap as u16).to_le_bytes());
    out.extend_from_slice(&(stripes.len() as u32).to_le_bytes());
    for s in stripes {
        out.extend_from_slice(&s.encode());
    }
    let crc = crate::crc::hardware_crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    atomic_write(&wal_fec_path(dir), &out)
}

pub fn read_fec_file(dir: &Path) -> Result<Option<(usize, Vec<FecStripeRecord>)>, Error> {
    let bytes = match fs::read(wal_fec_path(dir)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(e)),
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() < 15 || bytes[..4] != FEC_FILE_MAGIC || bytes[4] != FEC_VERSION {
        return Err(io_err("invalid log.fec header"));
    }
    let crc_off = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[crc_off..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&bytes[..crc_off]) != stored_crc {
        return Err(io_err("corrupt log.fec file crc32c"));
    }
    let k_cap = u16::from_le_bytes(bytes[5..7].try_into().unwrap()) as usize;
    let count = u32::from_le_bytes(bytes[7..11].try_into().unwrap()) as usize;
    let mut pos = 11usize;
    let body = &bytes[..crc_off];
    let mut stripes = Vec::with_capacity(count.min(body.len() / 24));
    for _ in 0..count {
        let Some(rec) = FecStripeRecord::decode_at(body, &mut pos)? else {
            return Err(io_err("unexpected eof in log.fec"));
        };
        stripes.push(rec);
    }
    if pos != body.len() {
        return Err(io_err("trailing garbage in log.fec"));
    }
    Ok(Some((k_cap, stripes)))
}

/// Parse all complete valid frames from `log_bytes`, stopping at zero-padding or torn EOF.
fn scan_valid_wal_frames(log_bytes: &[u8]) -> Result<Vec<(u64, &[u8])>, usize> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < log_bytes.len() {
        if log_bytes[pos..].iter().all(|&b| b == 0) {
            break;
        }
        if pos + 8 > log_bytes.len() {
            // Torn header at tail
            break;
        }
        let magic: [u8; 4] = log_bytes[pos..pos + 4].try_into().unwrap();
        if magic != LOG_MAGIC_CHAINED
            && magic != LOG_MAGIC_CHECKSUM
            && magic != LOG_MAGIC_ENCRYPTED
            && magic != LOG_MAGIC_V1
            && magic != LOG_MAGIC_V2
        {
            return Err(pos);
        }
        let len = u32::from_le_bytes(log_bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if len == 0 {
            if log_bytes[pos + 8..].iter().all(|&b| b == 0) {
                break;
            }
            return Err(pos);
        }
        if len > MAX_RECORD as usize {
            if len > log_bytes.len().saturating_sub(pos + 8) {
                // Torn tail length
                break;
            }
            return Err(pos);
        }
        if pos + 8 + len > log_bytes.len() {
            // Torn tail frame
            break;
        }
        let slice = &log_bytes[pos..pos + 8 + len];
        if check_raw_wal_frame(slice).is_err() {
            return Err(pos);
        }
        out.push((pos as u64, slice));
        pos += 8 + len;
    }
    Ok(out)
}

/// Rebuild `log.fec` stripes from an intact `log` file.
pub fn rebuild_fec_from_log(dir: &Path, k_cap: usize) -> Result<usize, Error> {
    let k = k_cap.clamp(1, 64);
    let lp = log_path(dir);
    let bytes = match fs::read(&lp) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = fs::remove_file(wal_fec_path(dir));
            return Ok(0);
        }
        Err(e) => return Err(io_err(e)),
    };
    if bytes.is_empty() {
        write_fec_file(dir, k, &[])?;
        return Ok(0);
    }
    let frames = scan_valid_wal_frames(&bytes).map_err(|off| {
        io_err(format!(
            "cannot rebuild log.fec: corrupt frame at offset {off}"
        ))
    })?;
    let mut stripes = Vec::with_capacity(frames.len().div_ceil(k));
    for (stripe_id, chunk) in frames.chunks(k).enumerate() {
        stripes.push(FecStripeRecord::build(stripe_id as u64, k, chunk));
    }
    let count = stripes.len();
    write_fec_file(dir, k, &stripes)?;
    Ok(count)
}

// ============================================================================
// Live `WalRedundancyState` Attached to `Persist` + Mirror Synchronization
// ============================================================================

#[derive(Debug)]
pub struct WalRedundancyState {
    pub cfg: WalRedundancyConfig,
    pub next_lsn: u64,
    pub prev_chain_crc: u32,
    /// Completed FEC stripes in the current WAL generation epoch.
    pub completed_stripes: Vec<FecStripeRecord>,
    /// Current open stripe buffer `Vec<(file_offset, frame_bytes)>`.
    pub active_stripe: Vec<(u64, Vec<u8>)>,
    /// Open WAL handle in `mirror_dir` when Dual-WAL mirroring is active.
    pub mirror_log: Option<File>,
}

impl WalRedundancyState {
    /// Initialize redundancy state from an existing recovered `dir` (and synchronize `mirror_dir`).
    pub fn attach(dir: &Path, cfg: WalRedundancyConfig, sync: SyncMode) -> Result<Self, Error> {
        let mut next_lsn = 1u64;
        let mut prev_chain_crc = WAL_CHAIN_GENESIS;
        let mut completed_stripes = Vec::new();
        let mut active_stripe: Vec<(u64, Vec<u8>)> = Vec::new();
        let k = cfg.fec_stripe_frames.min(64);

        let lp = log_path(dir);
        if let Ok(bytes) = fs::read(&lp)
            && !bytes.is_empty()
            && let Ok(frames) = scan_valid_wal_frames(&bytes)
        {
            for &(off, raw) in &frames {
                if raw[..4] == LOG_MAGIC_CHAINED
                    && let Ok(env) = verify_v7_frame_payload(&raw[8..])
                {
                    next_lsn = env.lsn.saturating_add(1);
                    prev_chain_crc = env.next_chain_crc;
                }
                // Legacy / encrypted frames carry no chain LSN: `verify_wal_chain` starts
                // `expected_lsn` at 1 for the first `LIN\x07` frame, so they must not advance
                // the writer-side counter either (otherwise the first chained frame is born
                // with an LSN the verifier rejects).
                if k > 0 {
                    active_stripe.push((off, raw.to_vec()));
                    if active_stripe.len() == k {
                        let refs: Vec<(u64, &[u8])> = active_stripe
                            .iter()
                            .map(|(o, b)| (*o, b.as_slice()))
                            .collect();
                        completed_stripes.push(FecStripeRecord::build(
                            completed_stripes.len() as u64,
                            k,
                            &refs,
                        ));
                        active_stripe.clear();
                    }
                }
            }
        }

        if cfg.double_head
            && let Ok(Some(h)) = read_head(dir)
            && let Ok(enc) = encode_head_bak(&h)
        {
            let _ = atomic_write(&head_bak_path(dir), &enc);
        }

        let mut state = Self {
            cfg,
            next_lsn,
            prev_chain_crc,
            completed_stripes,
            active_stripe,
            mirror_log: None,
        };
        if k > 0 {
            state.flush_fec_file(dir)?;
        }
        if let Some(mirror) = state.cfg.mirror_dir.clone() {
            sync_directory_to_mirror(dir, &mirror, sync)?;
            let mlog = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(log_path(&mirror))
                .map_err(io_err)?;
            state.mirror_log = Some(mlog);
        }
        Ok(state)
    }

    fn flush_fec_file(&self, dir: &Path) -> Result<(), Error> {
        let k = self.cfg.fec_stripe_frames.min(64);
        if k == 0 {
            return Ok(());
        }
        let mut all = self.completed_stripes.clone();
        if !self.active_stripe.is_empty() {
            let refs: Vec<(u64, &[u8])> = self
                .active_stripe
                .iter()
                .map(|(o, b)| (*o, b.as_slice()))
                .collect();
            all.push(FecStripeRecord::build(all.len() as u64, k, &refs));
        }
        write_fec_file(dir, k, &all)?;
        if let Some(ref mirror) = self.cfg.mirror_dir {
            ensure_dir(mirror)?;
            write_fec_file(mirror, k, &all)?;
        }
        Ok(())
    }

    /// Post-process a newly written WAL range `[prev_log_bytes..*log_bytes)` on `log`:
    /// - Optionally upgrades `LIN\x06` frames in place to `LIN\x07` hash-chained dual-CRC frames;
    /// - Updates rolling `RS(K, 2)` FEC parity stripes (`log.fec`);
    /// - Mirrors exact WAL bytes to `mirror_dir/log` and flushes according to `sync`.
    pub fn on_frames_appended(
        &mut self,
        dir: &Path,
        log: &mut File,
        prev_log_bytes: u64,
        log_bytes: &mut u64,
        wal_index: &mut [(u64, u64)],
        sync: SyncMode,
    ) -> Result<(), Error> {
        if *log_bytes <= prev_log_bytes {
            return Ok(());
        }
        let appended_len = (*log_bytes - prev_log_bytes) as usize;
        let mut raw = vec![0u8; appended_len];
        log.seek(SeekFrom::Start(prev_log_bytes)).map_err(io_err)?;
        log.read_exact(&mut raw).map_err(io_err)?;

        let mut final_bytes: Vec<u8> = Vec::with_capacity(appended_len + 32);
        let mut new_offsets: Vec<(u64, u64)> = Vec::new(); // (old_off, new_off)
        let mut parsed_frames: Vec<(u64, Vec<u8>)> = Vec::new();

        let mut pos = 0usize;
        let mut cur_write_off = prev_log_bytes;
        while pos < raw.len() {
            if pos + 8 > raw.len() {
                return Err(io_err("unexpected short frame in redundant commit hook"));
            }
            let magic: [u8; 4] = raw[pos..pos + 4].try_into().unwrap();
            let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let end = pos + 8 + len;
            if end > raw.len() {
                return Err(io_err(
                    "unexpected truncated frame in redundant commit hook",
                ));
            }
            let old_off = prev_log_bytes + pos as u64;
            let frame_slice = &raw[pos..end];
            let out_frame = if self.cfg.chained_v7 && magic == LOG_MAGIC_CHECKSUM {
                let lsn = self.next_lsn;
                let (v7, next_crc) = upgrade_v6_frame_to_v7(frame_slice, lsn, self.prev_chain_crc)?;
                self.next_lsn = lsn.saturating_add(1);
                self.prev_chain_crc = next_crc;
                v7
            } else {
                if magic == LOG_MAGIC_CHAINED
                    && let Ok(env) = verify_v7_frame_payload(&frame_slice[8..])
                {
                    self.next_lsn = env.lsn.saturating_add(1);
                    self.prev_chain_crc = env.next_chain_crc;
                }
                frame_slice.to_vec()
            };
            new_offsets.push((old_off, cur_write_off));
            let f_len = out_frame.len() as u64;
            parsed_frames.push((cur_write_off, out_frame.clone()));
            final_bytes.extend_from_slice(&out_frame);
            cur_write_off += f_len;
            pos = end;
        }

        if self.cfg.chained_v7 && final_bytes != raw {
            log.seek(SeekFrom::Start(prev_log_bytes)).map_err(io_err)?;
            log.write_all(&final_bytes).map_err(io_err)?;
            *log_bytes = prev_log_bytes + final_bytes.len() as u64;
            log.seek(SeekFrom::Start(*log_bytes)).map_err(io_err)?;
            if sync == SyncMode::Full {
                durable_sync(log).map_err(io_err_from_os)?;
            }
            // Remap any `wal_index` entries appended during this commit to their v7 offsets:
            for (_, idx_off) in wal_index.iter_mut().rev() {
                if *idx_off < prev_log_bytes {
                    break;
                }
                if let Some(&(_, mapped)) = new_offsets.iter().find(|&&(o, _)| o == *idx_off) {
                    *idx_off = mapped;
                }
            }
        } else {
            log.seek(SeekFrom::Start(*log_bytes)).map_err(io_err)?;
        }

        // Mirror WAL bytes synchronously if `mirror_dir` is configured:
        if let Some(ref mirror_dir) = self.cfg.mirror_dir {
            ensure_dir(mirror_dir)?;
            if self.mirror_log.is_none() {
                let f = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(log_path(mirror_dir))
                    .map_err(io_err)?;
                self.mirror_log = Some(f);
            }
            if let Some(ref mut mlog) = self.mirror_log {
                mlog.seek(SeekFrom::Start(prev_log_bytes)).map_err(io_err)?;
                mlog.write_all(&final_bytes).map_err(io_err)?;
                mlog.set_len(*log_bytes).map_err(io_err)?;
                if sync == SyncMode::Full {
                    durable_sync(mlog).map_err(io_err_from_os)?;
                }
            }
        }

        // Update RS(K, 2) FEC parity stripes:
        let k = self.cfg.fec_stripe_frames.min(64);
        if k > 0 {
            for (off, frame_vec) in parsed_frames {
                self.active_stripe.push((off, frame_vec));
                if self.active_stripe.len() == k {
                    let refs: Vec<(u64, &[u8])> = self
                        .active_stripe
                        .iter()
                        .map(|(o, b)| (*o, b.as_slice()))
                        .collect();
                    self.completed_stripes.push(FecStripeRecord::build(
                        self.completed_stripes.len() as u64,
                        k,
                        &refs,
                    ));
                    self.active_stripe.clear();
                }
            }
            self.flush_fec_file(dir)?;
        }

        Ok(())
    }

    /// Reset chain & FEC state on checkpoint compaction and mirror the fresh checkpoint image.
    pub fn on_checkpoint_compacted(
        &mut self,
        dir: &Path,
        head: &Head,
        sync: SyncMode,
    ) -> Result<(), Error> {
        self.next_lsn = 1;
        self.prev_chain_crc = WAL_CHAIN_GENESIS;
        self.completed_stripes.clear();
        self.active_stripe.clear();

        if self.cfg.double_head {
            let bak = encode_head_bak(head)?;
            atomic_write(&head_bak_path(dir), &bak)?;
        }
        if self.cfg.fec_stripe_frames > 0 {
            write_fec_file(dir, self.cfg.fec_stripe_frames.min(64), &[])?;
        }
        if let Some(mirror_dir) = self.cfg.mirror_dir.clone() {
            let _ = self.mirror_log.take();
            // Sync fresh `snapshot` + `head` + `cold` segments to `mirror_dir` BEFORE
            // truncating `mirror_dir/log` so a crash mid-sync never leaves `mirror_dir`
            // with an old snapshot and an empty WAL!
            sync_directory_to_mirror_excluding_log(dir, &mirror_dir, sync)?;
            prune_stale_mirror_cold_segments(dir, &mirror_dir);
            let mlog = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(log_path(&mirror_dir))
                .map_err(io_err)?;
            mlog.set_len(0).map_err(io_err)?;
            if sync == SyncMode::Full {
                let _ = sync_file_durable(&mlog);
                let _ = sync_dir_checked(&mirror_dir);
            }
            self.mirror_log = Some(mlog);
        }
        Ok(())
    }

    /// Resynchronize `next_lsn`, `prev_chain_crc`, `mirror_dir/log`, and `log.fec`
    /// after a WAL rollback truncation to `truncated_log_bytes`.
    pub fn on_wal_rolled_back(
        &mut self,
        dir: &Path,
        truncated_log_bytes: u64,
        sync: SyncMode,
    ) -> Result<(), Error> {
        self.next_lsn = 1;
        self.prev_chain_crc = WAL_CHAIN_GENESIS;
        self.completed_stripes.clear();
        self.active_stripe.clear();
        let k = self.cfg.fec_stripe_frames.min(64);

        if truncated_log_bytes > 0
            && let Ok(bytes) = fs::read(log_path(dir))
        {
            let slice = &bytes[..bytes.len().min(truncated_log_bytes as usize)];
            if !slice.is_empty()
                && let Ok(frames) = scan_valid_wal_frames(slice)
            {
                for &(off, raw) in &frames {
                    if raw[..4] == LOG_MAGIC_CHAINED
                        && let Ok(env) = verify_v7_frame_payload(&raw[8..])
                    {
                        self.next_lsn = env.lsn.saturating_add(1);
                        self.prev_chain_crc = env.next_chain_crc;
                    }
                    if k > 0 {
                        self.active_stripe.push((off, raw.to_vec()));
                        if self.active_stripe.len() == k {
                            let refs: Vec<(u64, &[u8])> = self
                                .active_stripe
                                .iter()
                                .map(|(o, b)| (*o, b.as_slice()))
                                .collect();
                            self.completed_stripes.push(FecStripeRecord::build(
                                self.completed_stripes.len() as u64,
                                k,
                                &refs,
                            ));
                            self.active_stripe.clear();
                        }
                    }
                }
            }
        }

        if let Some(ref mirror_dir) = self.cfg.mirror_dir {
            ensure_dir(mirror_dir)?;
            if self.mirror_log.is_none() {
                let f = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(log_path(mirror_dir))
                    .map_err(io_err)?;
                self.mirror_log = Some(f);
            }
            if let Some(ref mut mlog) = self.mirror_log {
                mlog.set_len(truncated_log_bytes).map_err(io_err)?;
                mlog.seek(SeekFrom::Start(truncated_log_bytes))
                    .map_err(io_err)?;
                if sync == SyncMode::Full {
                    let _ = sync_file_durable(mlog);
                }
            }
        }

        if k > 0 {
            self.flush_fec_file(dir)?;
        }
        Ok(())
    }
}

// ============================================================================
// Directory-Wide Self-Healing & Dual-WAL Mirror Failover (`heal_wal_dir`)
// ============================================================================

fn copy_dir_recursive_excluding_locks(src: &Path, dst: &Path, sync: SyncMode) -> Result<(), Error> {
    ensure_dir(dst)?;
    let dst_canon = fs::canonicalize(dst).ok();
    let rd = match fs::read_dir(src) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_err(e)),
    };
    for ent in rd {
        let ent = ent.map_err(io_err)?;
        let name = ent.file_name();
        let name_s = name.to_string_lossy();
        if name_s == "LOCK"
            || name_s == "FENCE"
            || name_s == ROLLBACK_MARKER_NAME
            || name_s.ends_with(".tmp")
        {
            continue;
        }
        let ent_path = ent.path();
        if ent_path == dst || (dst_canon.is_some() && fs::canonicalize(&ent_path).ok() == dst_canon)
        {
            continue;
        }
        let ft = ent.file_type().map_err(io_err)?;
        let dst_path = dst.join(&name);
        if ft.is_dir() {
            copy_dir_recursive_excluding_locks(&ent_path, &dst_path, sync)?;
        } else if ft.is_file() {
            let data = fs::read(&ent_path).map_err(io_err)?;
            atomic_write(&dst_path, &data)?;
        }
    }
    if sync == SyncMode::Full {
        sync_dir_checked(dst)?;
    }
    Ok(())
}

pub fn sync_directory_to_mirror(
    primary: &Path,
    mirror: &Path,
    sync: SyncMode,
) -> Result<(), Error> {
    copy_dir_recursive_excluding_locks(primary, mirror, sync)?;
    prune_stale_mirror_cold_segments(primary, mirror);
    Ok(())
}

fn sync_directory_to_mirror_excluding_log(
    src: &Path,
    dst: &Path,
    sync: SyncMode,
) -> Result<(), Error> {
    ensure_dir(dst)?;
    let dst_canon = fs::canonicalize(dst).ok();
    let rd = match fs::read_dir(src) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_err(e)),
    };
    for ent in rd {
        let ent = ent.map_err(io_err)?;
        let name = ent.file_name();
        let name_s = name.to_string_lossy();
        if name_s == "LOCK"
            || name_s == "FENCE"
            || name_s == super::types::LOG_NAME
            || name_s == ROLLBACK_MARKER_NAME
            || name_s.ends_with(".tmp")
        {
            continue;
        }
        let ent_path = ent.path();
        if ent_path == dst || (dst_canon.is_some() && fs::canonicalize(&ent_path).ok() == dst_canon)
        {
            continue;
        }
        let ft = ent.file_type().map_err(io_err)?;
        let dst_path = dst.join(&name);
        if ft.is_dir() {
            copy_dir_recursive_excluding_locks(&ent_path, &dst_path, sync)?;
        } else if ft.is_file() {
            let data = fs::read(&ent_path).map_err(io_err)?;
            atomic_write(&dst_path, &data)?;
        }
    }
    if sync == SyncMode::Full {
        sync_dir_checked(dst)?;
    }
    Ok(())
}

fn prune_stale_mirror_cold_segments(primary: &Path, mirror: &Path) {
    let p_segs = primary.join("cold").join("segments");
    let m_segs = mirror.join("cold").join("segments");
    let Ok(rd) = fs::read_dir(&m_segs) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        if !p_segs.join(&name).exists() {
            let _ = fs::remove_dir_all(ent.path());
            let _ = fs::remove_file(ent.path());
        }
    }
}

/// Check whether a data directory's `head`, `snapshot` (if present), and `log` (if present)
/// are structurally sound without unrecoverable mid-file corruption.
pub fn is_data_dir_healthy(dir: &Path) -> bool {
    if !dir.exists() {
        return false;
    }
    let has_any = head_path(dir).exists()
        || head_bak_path(dir).exists()
        || snapshot_path(dir).exists()
        || log_path(dir).exists();
    if !has_any {
        return false;
    }
    if head_path(dir).exists() && read_head(dir).is_err() {
        return false;
    }
    if snapshot_path(dir).exists() && super::snapshot::read_snapshot(dir).is_err() {
        return false;
    }
    if let Ok(bytes) = fs::read(log_path(dir))
        && !bytes.is_empty()
    {
        if scan_valid_wal_frames(&bytes).is_err() {
            return false;
        }
        if let Ok(audit) = verify_wal_chain(dir)
            && !audit.valid
            && audit.v7_chained_frames > 0
        {
            return false;
        }
    }
    true
}

fn heal_single_dir_local(dir: &Path, cfg: &WalRedundancyConfig) -> Result<WalHealReport, Error> {
    let mut rep = WalHealReport::default();
    if !dir.exists() {
        return Ok(rep);
    }

    // 1. Heal `head` <-> `head.bak` if double-head is active or `head.bak` exists:
    if cfg.double_head || head_bak_path(dir).exists() {
        if let Ok((_, healed_head, refreshed_bak)) = read_head_redundant(dir) {
            rep.head_healed_from_bak = healed_head;
            rep.head_bak_refreshed = refreshed_bak;
        }
    }

    // 2. Heal `log` via `log.fec` (or rebuild damaged `log.fec` from healthy `log`):
    let lp = log_path(dir);
    let fp = wal_fec_path(dir);
    if lp.exists() {
        let mut log_bytes = fs::read(&lp).map_err(io_err)?;
        let log_scan_ok = scan_valid_wal_frames(&log_bytes).is_ok();
        match read_fec_file(dir) {
            Ok(Some((_k_cap, stripes))) => {
                rep.stripes_verified = stripes.len();
                let mut total_healed = 0usize;
                let mut any_failed = false;
                for stripe in &stripes {
                    match stripe.heal_stripe_in_place(&mut log_bytes) {
                        Ok(n) => total_healed += n,
                        Err(_) => {
                            any_failed = true;
                        }
                    }
                }
                if total_healed > 0 {
                    let mut f = OpenOptions::new()
                        .write(true)
                        .truncate(false)
                        .open(&lp)
                        .map_err(io_err)?;
                    f.seek(SeekFrom::Start(0)).map_err(io_err)?;
                    f.write_all(&log_bytes).map_err(io_err)?;
                    sync_file_durable(&f).map_err(io_err_from_os)?;
                    rep.frames_healed_via_fec = total_healed;
                } else if !any_failed && log_scan_ok && cfg.fec_stripe_frames > 0 {
                    // Both healthy — nothing to rewrite.
                }
            }
            Ok(None) => {
                if log_scan_ok && cfg.fec_stripe_frames > 0 && !log_bytes.is_empty() {
                    let _ = rebuild_fec_from_log(dir, cfg.fec_stripe_frames);
                    rep.fec_rebuilt_from_log = true;
                }
            }
            Err(_) => {
                // `log.fec` itself suffered corruption: ignore it if `log` is damaged, or
                // regenerate `log.fec` cleanly if `log` is valid!
                if log_scan_ok {
                    if cfg.fec_stripe_frames > 0 {
                        let _ = rebuild_fec_from_log(dir, cfg.fec_stripe_frames);
                        rep.fec_rebuilt_from_log = true;
                    } else {
                        let _ = fs::remove_file(&fp);
                    }
                }
            }
        }
    }

    Ok(rep)
}

/// Perform full local self-healing (`head.bak` + `RS(K, 2)` FEC parity) and, if `cfg.mirror_dir`
/// is set, bidirectional failover/restoration between primary `dir` and `mirror_dir`.
pub fn heal_wal_dir(dir: &Path, cfg: &WalRedundancyConfig) -> Result<WalHealReport, Error> {
    let mut report = heal_single_dir_local(dir, cfg)?;

    if let Some(ref mirror) = cfg.mirror_dir {
        let _ = heal_single_dir_local(mirror, cfg);
        // A marker on the mirror is only a stale copy; the primary's marker is authoritative.
        let _ = clear_rollback_marker(mirror, SyncMode::Full);
        // A rollback marker recorded the length the primary was truncated to. Apply it before
        // the health decision so neither branch can restore the stale, longer mirror tail.
        if let Some(marker) = read_rollback_marker(dir) {
            let m_log_len = fs::metadata(log_path(mirror)).map(|m| m.len()).unwrap_or(0);
            // The marker is the authoritative post-rollback length: frames past it were being
            // rolled back, so neither side may keep them.
            let target = marker;
            if m_log_len > target {
                let f = OpenOptions::new()
                    .write(true)
                    .truncate(false)
                    .open(log_path(mirror))
                    .map_err(io_err)?;
                f.set_len(target).map_err(io_err)?;
                if cfg.fec_stripe_frames > 0 {
                    let _ = rebuild_fec_from_log(mirror, cfg.fec_stripe_frames);
                }
                let _ = sync_file_durable(&f);
                let _ = sync_dir_checked(mirror);
            }
            clear_rollback_marker(dir, SyncMode::Full)?;
        }
        let primary_ok = is_data_dir_healthy(dir);
        let mirror_ok = is_data_dir_healthy(mirror);

        match (primary_ok, mirror_ok) {
            (false, true) => {
                copy_dir_recursive_excluding_locks(mirror, dir, SyncMode::Full)?;
                report.primary_restored_from_mirror = true;
            }
            (true, false) => {
                copy_dir_recursive_excluding_locks(dir, mirror, SyncMode::Full)?;
                report.mirror_restored_from_primary = true;
            }
            (true, true) => {
                // If mirror has a strictly newer valid generation (e.g. crash before primary
                // rename completed during a previous recovery), prefer the higher valid gen;
                // otherwise keep mirror synced to primary.
                let p_gen = read_head(dir).ok().flatten().map(|h| h.r#gen).unwrap_or(0);
                let m_gen = read_head(mirror)
                    .ok()
                    .flatten()
                    .map(|h| h.r#gen)
                    .unwrap_or(0);
                let p_log_len = fs::metadata(log_path(dir)).map(|m| m.len()).unwrap_or(0);
                let m_log_len = fs::metadata(log_path(mirror)).map(|m| m.len()).unwrap_or(0);
                if m_gen > p_gen || (m_gen == p_gen && m_log_len > p_log_len) {
                    copy_dir_recursive_excluding_locks(mirror, dir, SyncMode::Full)?;
                    report.primary_restored_from_mirror = true;
                } else if p_gen > m_gen || p_log_len > m_log_len {
                    copy_dir_recursive_excluding_locks(dir, mirror, SyncMode::Full)?;
                    report.mirror_restored_from_primary = true;
                }
            }
            (false, false) => {}
        }
    }

    Ok(report)
}
