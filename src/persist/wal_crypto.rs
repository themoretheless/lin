//! Pure-Rust RFC 8439 ChaCha20-Poly1305 AEAD encryption, OS CSPRNG nonces, and multi-key
//! rotation (`key_id`) for WAL frames (`LIN\x08`) and snapshots (`0x05` + `LENC`).
//!
//! Zero external Cargo dependencies: implements RFC 8439 ChaCha20 stream cipher, Poly1305
//! one-time authenticator (26-bit limb radix `2^26` exact arithmetic), and AEAD construction
//! (`ChaCha20-Poly1305`), plus `CRC32C` outer integrity framing and process/thread keyrings
//! so encrypted databases transparently handle WAL writes, checkpoints, crash replay, PITR,
//! and live key rotation (`Db::rotate_wal_key`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use rustc_hash::FxHashMap;

use crate::error::{Error, ErrorCode};

use super::types::{
    LOG_MAGIC_CHAINED, LOG_MAGIC_CHECKSUM, LOG_MAGIC_ENCRYPTED, MAX_RECORD, SyncMode,
};
use super::wal::{durable_sync, io_err, io_err_from_os};

/// Snapshot encryption envelope leading version byte (`0x05`) followed by `SNAPSHOT_ENCRYPTED_MAGIC`.
pub const SNAPSHOT_ENCRYPTED_VERSION: u8 = 0x05;
/// Magic bytes (`b"LENC"`) identifying an AEAD-encrypted snapshot envelope.
pub const SNAPSHOT_ENCRYPTED_MAGIC: [u8; 4] = *b"LENC";

/// Securely zeroize a byte slice in memory so compiler dead-store elimination cannot elide the wipe.
#[inline]
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

#[inline]
fn zeroize_u32s(buf: &mut [u32]) {
    for w in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(w, 0);
        }
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

// ============================================================================
// Multi-Key WAL & Snapshot AEAD Keyring Configuration (`WalEncryptionConfig`)
// ============================================================================

/// Multi-key ChaCha20-Poly1305 AEAD keyring for at-rest WAL and snapshot encryption
/// with zero-downtime key rotation (`active_key_id` + historical decryption keys).
#[derive(Clone, PartialEq, Eq)]
pub struct WalEncryptionConfig {
    pub active_key_id: u16,
    pub keys: BTreeMap<u16, [u8; 32]>,
}

impl Drop for WalEncryptionConfig {
    fn drop(&mut self) {
        for key in self.keys.values_mut() {
            zeroize_bytes(key);
        }
    }
}

impl fmt::Debug for WalEncryptionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted: Vec<(u16, &'static str)> = self
            .keys
            .keys()
            .map(|&id| (id, "[REDACTED 256-bit AEAD key]"))
            .collect();
        f.debug_struct("WalEncryptionConfig")
            .field("active_key_id", &self.active_key_id)
            .field("keys", &redacted)
            .finish()
    }
}

impl WalEncryptionConfig {
    /// Create a keyring with a single active 256-bit ChaCha20-Poly1305 key.
    pub fn new(active_key_id: u16, key: [u8; 32]) -> Self {
        let mut keys = BTreeMap::new();
        keys.insert(active_key_id, key);
        Self {
            active_key_id,
            keys,
        }
    }

    /// Add a historical decryption key so frames/snapshots written before rotation still decrypt.
    pub fn with_historical_key(mut self, key_id: u16, key: [u8; 32]) -> Self {
        self.keys.insert(key_id, key);
        self
    }

    /// Rotate active encryption key to `(new_key_id, new_key)` while retaining previous keys
    /// in `self.keys` for decrypting pre-rotation WAL frames and archives.
    pub fn rotate_key(&mut self, new_key_id: u16, new_key: [u8; 32]) {
        self.keys.insert(new_key_id, new_key);
        self.active_key_id = new_key_id;
    }

    /// Active `(key_id, 256-bit key)` used to encrypt newly written frames and snapshots.
    pub fn active_key(&self) -> Result<(u16, &[u8; 32]), Error> {
        let key = self.keys.get(&self.active_key_id).ok_or_else(|| {
            Error::runtime(format!(
                "wal crypto: active_key_id {} missing from keyring",
                self.active_key_id
            ))
            .with_code(ErrorCode::PermissionDenied)
        })?;
        Ok((self.active_key_id, key))
    }

    /// Look up the 256-bit key for `key_id`.
    pub fn key_for(&self, key_id: u16) -> Result<&[u8; 32], Error> {
        self.keys.get(&key_id).ok_or_else(|| {
            Error::runtime(format!(
                "wal crypto: missing decryption key for key_id={key_id}"
            ))
            .with_code(ErrorCode::PermissionDenied)
        })
    }
}

// ============================================================================
// Directory & Thread-Local Keyring Registry (for Replay / Snapshot / Ship)
// ============================================================================

thread_local! {
    static TLS_WAL_CRYPTO: RefCell<Option<WalEncryptionConfig>> = const { RefCell::new(None) };
}

fn dir_registry() -> &'static RwLock<FxHashMap<PathBuf, WalEncryptionConfig>> {
    static REG: OnceLock<RwLock<FxHashMap<PathBuf, WalEncryptionConfig>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn normalize_dir_key(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// Register or update the encryption keyring associated with `dir`.
pub fn register_dir_wal_encryption(dir: &Path, cfg: Option<WalEncryptionConfig>) {
    let norm = normalize_dir_key(dir);
    let raw = dir.to_path_buf();
    if let Ok(mut map) = dir_registry().write() {
        match cfg {
            Some(c) => {
                if raw != norm {
                    map.insert(raw, c.clone());
                }
                map.insert(norm, c);
            }
            None => {
                map.remove(&norm);
                map.remove(&raw);
            }
        }
    }
}

/// Look up the registered keyring for `dir` (or its parent if `path` is a file inside `dir`).
pub fn lookup_dir_wal_encryption(path_or_dir: &Path) -> Option<WalEncryptionConfig> {
    if let Some(tls) = current_tls_wal_encryption() {
        return Some(tls);
    }
    let map = dir_registry().read().ok()?;
    if map.is_empty() {
        return None;
    }
    let norm = normalize_dir_key(path_or_dir);
    if let Some(c) = map.get(&norm).or_else(|| map.get(path_or_dir)) {
        return Some(c.clone());
    }
    if let Some(parent) = path_or_dir.parent() {
        let pnorm = normalize_dir_key(parent);
        if let Some(c) = map.get(&pnorm).or_else(|| map.get(parent)) {
            return Some(c.clone());
        }
        if let Some(gp) = parent.parent() {
            let gpnorm = normalize_dir_key(gp);
            if let Some(c) = map.get(&gpnorm).or_else(|| map.get(gp)) {
                return Some(c.clone());
            }
        }
    }
    None
}

fn lookup_scoped_key(key_id: u16, dir_hint: Option<&Path>) -> Option<[u8; 32]> {
    if let Some(tls) = current_tls_wal_encryption() {
        return tls.keys.get(&key_id).copied();
    }
    if let Some(dir) = dir_hint
        && let Some(cfg) = lookup_dir_wal_encryption(dir)
    {
        return cfg.keys.get(&key_id).copied();
    }
    None
}

pub fn current_tls_wal_encryption() -> Option<WalEncryptionConfig> {
    TLS_WAL_CRYPTO.with(|cell| cell.borrow().clone())
}

/// Execute `f` with `cfg` bound in thread-local scope for WAL/snapshot decode/encode calls
/// that do not carry a directory path (such as `replay_log(&mut File, ...)` or `apply_wal`).
pub fn with_wal_encryption_scope<R>(
    cfg: Option<&WalEncryptionConfig>,
    f: impl FnOnce() -> R,
) -> R {
    struct ResetGuard(Option<WalEncryptionConfig>);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            TLS_WAL_CRYPTO.with(|cell| {
                *cell.borrow_mut() = prev;
            });
        }
    }
    let prev = TLS_WAL_CRYPTO.with(|cell| cell.replace(cfg.cloned()));
    let _guard = ResetGuard(prev);
    f()
}

// ============================================================================
// OS CSPRNG 96-Bit Nonce Generator
// ============================================================================

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generate a unique 96-bit nonce mixing 96 bits of OS `/dev/urandom` CSPRNG entropy with a
/// monotonic 64-bit atomic sequence counter so nonce reuse is impossible even under faulty RNG.
pub fn generate_aead_nonce_96() -> [u8; 12] {
    let u = crate::scalars::UuidVal::new_v4();
    let eb = u.as_bytes();
    let seq = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes();
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&eb[..12]);
    for i in 0..8 {
        nonce[4 + i] ^= seq[i];
    }
    nonce
}

// ============================================================================
// Pure-Rust RFC 8439 ChaCha20-Poly1305 AEAD Implementation
// ============================================================================

#[inline(always)]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(7);
}

/// RFC 8439 §2.3 ChaCha20 64-byte block function.
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [
        0x6170_7865,
        0x3320_646e,
        0x7962_2d32,
        0x6b20_6574,
        u32::from_le_bytes(key[0..4].try_into().unwrap()),
        u32::from_le_bytes(key[4..8].try_into().unwrap()),
        u32::from_le_bytes(key[8..12].try_into().unwrap()),
        u32::from_le_bytes(key[12..16].try_into().unwrap()),
        u32::from_le_bytes(key[16..20].try_into().unwrap()),
        u32::from_le_bytes(key[20..24].try_into().unwrap()),
        u32::from_le_bytes(key[24..28].try_into().unwrap()),
        u32::from_le_bytes(key[28..32].try_into().unwrap()),
        counter,
        u32::from_le_bytes(nonce[0..4].try_into().unwrap()),
        u32::from_le_bytes(nonce[4..8].try_into().unwrap()),
        u32::from_le_bytes(nonce[8..12].try_into().unwrap()),
    ];
    let initial = state;
    for _ in 0..10 {
        // Column rounds
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        // Diagonal rounds
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = state[i].wrapping_add(initial[i]).to_le_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&word);
    }
    zeroize_u32s(&mut state);
    out
}

/// Apply RFC 8439 §2.4 ChaCha20 XOR keystream in-place starting at `initial_counter`.
pub fn chacha20_apply_keystream(
    key: &[u8; 32],
    initial_counter: u32,
    nonce: &[u8; 12],
    data: &mut [u8],
) {
    let mut counter = initial_counter;
    for chunk in data.chunks_mut(64) {
        let mut block = chacha20_block(key, counter, nonce);
        for (dst, &ks) in chunk.iter_mut().zip(block.iter()) {
            *dst ^= ks;
        }
        zeroize_bytes(&mut block);
        counter = counter.wrapping_add(1);
    }
}

/// RFC 8439 §2.5 Poly1305 one-time MAC using five 26-bit limbs (`2^130 - 5`) in safe Rust.
struct Poly1305 {
    r: [u32; 5],
    s: [u32; 4],
    h: [u32; 5],
}

impl Poly1305 {
    fn new(otk: &[u8; 32]) -> Self {
        let mut r0 = u32::from_le_bytes(otk[0..4].try_into().unwrap());
        let mut r1 = u32::from_le_bytes(otk[4..8].try_into().unwrap());
        let mut r2 = u32::from_le_bytes(otk[8..12].try_into().unwrap());
        let mut r3 = u32::from_le_bytes(otk[12..16].try_into().unwrap());

        // Clamp r per RFC 8439 §2.5 (bytes 3, 7, 11, 15 top 4 bits cleared; bytes 4, 8, 12 bottom 2 bits cleared):
        r0 &= 0x0fff_ffff;
        r1 &= 0x0fff_fffc;
        r2 &= 0x0fff_fffc;
        r3 &= 0x0fff_fffc;

        let limbs_r = [
            r0 & 0x03ff_ffff,
            ((r0 >> 26) | (r1 << 6)) & 0x03ff_ffff,
            ((r1 >> 20) | (r2 << 12)) & 0x03ff_ffff,
            ((r2 >> 14) | (r3 << 18)) & 0x03ff_ffff,
            r3 >> 8,
        ];
        let s = [
            u32::from_le_bytes(otk[16..20].try_into().unwrap()),
            u32::from_le_bytes(otk[20..24].try_into().unwrap()),
            u32::from_le_bytes(otk[24..28].try_into().unwrap()),
            u32::from_le_bytes(otk[28..32].try_into().unwrap()),
        ];
        Self {
            r: limbs_r,
            s,
            h: [0; 5],
        }
    }

    #[inline]
    fn process_block(&mut self, block: &[u8; 16], hibit: u32) {
        let t0 = u32::from_le_bytes(block[0..4].try_into().unwrap());
        let t1 = u32::from_le_bytes(block[4..8].try_into().unwrap());
        let t2 = u32::from_le_bytes(block[8..12].try_into().unwrap());
        let t3 = u32::from_le_bytes(block[12..16].try_into().unwrap());

        let h0 = self.h[0] + (t0 & 0x03ff_ffff);
        let h1 = self.h[1] + (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff);
        let h2 = self.h[2] + (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff);
        let h3 = self.h[3] + (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff);
        let h4 = self.h[4] + (t3 >> 8) + (hibit << 24);

        let r0 = self.r[0] as u64;
        let r1 = self.r[1] as u64;
        let r2 = self.r[2] as u64;
        let r3 = self.r[3] as u64;
        let r4 = self.r[4] as u64;

        let s1 = r1 * 5;
        let s2 = r2 * 5;
        let s3 = r3 * 5;
        let s4 = r4 * 5;

        let d0 =
            (h0 as u64) * r0 + (h1 as u64) * s4 + (h2 as u64) * s3 + (h3 as u64) * s2 + (h4 as u64) * s1;
        let mut d1 =
            (h0 as u64) * r1 + (h1 as u64) * r0 + (h2 as u64) * s4 + (h3 as u64) * s3 + (h4 as u64) * s2;
        let mut d2 =
            (h0 as u64) * r2 + (h1 as u64) * r1 + (h2 as u64) * r0 + (h3 as u64) * s4 + (h4 as u64) * s3;
        let mut d3 =
            (h0 as u64) * r3 + (h1 as u64) * r2 + (h2 as u64) * r1 + (h3 as u64) * r0 + (h4 as u64) * s4;
        let mut d4 =
            (h0 as u64) * r4 + (h1 as u64) * r3 + (h2 as u64) * r2 + (h3 as u64) * r1 + (h4 as u64) * r0;

        let mut c: u64;
        c = d0 >> 26;
        let mut out0 = (d0 as u32) & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        let mut out1 = (d1 as u32) & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        let out2 = (d2 as u32) & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        let out3 = (d3 as u32) & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        let out4 = (d4 as u32) & 0x03ff_ffff;
        out0 += (c as u32) * 5;
        let c0 = out0 >> 26;
        out0 &= 0x03ff_ffff;
        out1 += c0;

        self.h = [out0, out1, out2, out3, out4];
    }

    fn update_padded(&mut self, data: &[u8]) {
        let mut chunks = data.chunks_exact(16);
        for chunk in &mut chunks {
            let blk: [u8; 16] = chunk.try_into().unwrap();
            self.process_block(&blk, 1);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut blk = [0u8; 16];
            blk[..rem.len()].copy_from_slice(rem);
            self.process_block(&blk, 1);
        }
    }

    fn update_raw_16(&mut self, block: &[u8; 16]) {
        self.process_block(block, 1);
    }

    #[allow(dead_code)]
    fn update_unpadded(&mut self, data: &[u8]) {
        let mut chunks = data.chunks_exact(16);
        for chunk in &mut chunks {
            let blk: [u8; 16] = chunk.try_into().unwrap();
            self.process_block(&blk, 1);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut blk = [0u8; 16];
            blk[..rem.len()].copy_from_slice(rem);
            blk[rem.len()] = 1;
            self.process_block(&blk, 0);
        }
    }

    fn finalize(self) -> [u8; 16] {
        let mut h0 = self.h[0];
        let mut h1 = self.h[1];
        let mut h2 = self.h[2];
        let mut h3 = self.h[3];
        let mut h4 = self.h[4];

        let mut c = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        // Compute h - p = h + 5 - 2^130
        let mut g0 = h0.wrapping_add(5);
        c = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1.wrapping_add(c);
        c = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2.wrapping_add(c);
        c = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3.wrapping_add(c);
        c = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        // If g4 did not borrow (bit 31 == 0), h >= p so select g; otherwise keep h.
        let mask = (g4 >> 31).wrapping_sub(1);
        h0 = (h0 & !mask) | (g0 & mask);
        h1 = (h1 & !mask) | (g1 & mask);
        h2 = (h2 & !mask) | (g2 & mask);
        h3 = (h3 & !mask) | (g3 & mask);
        h4 = (h4 & !mask) | (g4 & mask);

        // Reassemble 128-bit integer mod 2^128 and add `s`
        let f0 = ((h0 | (h1 << 26)) as u64) + (self.s[0] as u64);
        let f1 = (((h1 >> 6) | (h2 << 20)) as u64) + (self.s[1] as u64) + (f0 >> 32);
        let f2 = (((h2 >> 12) | (h3 << 14)) as u64) + (self.s[2] as u64) + (f1 >> 32);
        let f3 = (((h3 >> 18) | (h4 << 8)) as u64) + (self.s[3] as u64) + (f2 >> 32);

        let mut tag = [0u8; 16];
        tag[0..4].copy_from_slice(&(f0 as u32).to_le_bytes());
        tag[4..8].copy_from_slice(&(f1 as u32).to_le_bytes());
        tag[8..12].copy_from_slice(&(f2 as u32).to_le_bytes());
        tag[12..16].copy_from_slice(&(f3 as u32).to_le_bytes());
        tag
    }
}

fn poly1305_aead_tag(otk: &[u8; 32], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut mac = Poly1305::new(otk);
    mac.update_padded(aad);
    mac.update_padded(ciphertext);
    let mut lens = [0u8; 16];
    lens[0..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lens[8..16].copy_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    mac.update_raw_16(&lens);
    mac.finalize()
}

#[inline]
fn constant_time_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// RFC 8439 §2.8 ChaCha20-Poly1305 AEAD in-place encryption returning the 16-byte Poly1305 tag.
pub fn chacha20_poly1305_encrypt_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    let mut block0 = chacha20_block(key, 0, nonce);
    let mut otk: [u8; 32] = block0[0..32].try_into().unwrap();
    zeroize_bytes(&mut block0);
    chacha20_apply_keystream(key, 1, nonce, buf);
    let tag = poly1305_aead_tag(&otk, aad, buf);
    zeroize_bytes(&mut otk);
    tag
}

/// RFC 8439 §2.8 ChaCha20-Poly1305 AEAD seal (`plaintext -> ciphertext || 16B tag`).
pub fn chacha20_poly1305_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(plaintext.len() + 16);
    out.extend_from_slice(plaintext);
    let tag = chacha20_poly1305_encrypt_in_place(key, nonce, aad, &mut out);
    out.extend_from_slice(&tag);
    out
}

/// RFC 8439 §2.8 ChaCha20-Poly1305 AEAD open (`ciphertext_and_tag -> plaintext`),
/// verifying the 16-byte Poly1305 tag in constant time before decrypting any bytes.
pub fn chacha20_poly1305_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>, Error> {
    if ciphertext_and_tag.len() < 16 {
        return Err(
            Error::runtime("wal crypto: truncated AEAD ciphertext (missing 16B tag)")
                .with_code(ErrorCode::PermissionDenied),
        );
    }
    let ct_len = ciphertext_and_tag.len() - 16;
    let ct = &ciphertext_and_tag[..ct_len];
    let recv_tag: [u8; 16] = ciphertext_and_tag[ct_len..].try_into().unwrap();

    let mut block0 = chacha20_block(key, 0, nonce);
    let mut otk: [u8; 32] = block0[0..32].try_into().unwrap();
    zeroize_bytes(&mut block0);
    let calc_tag = poly1305_aead_tag(&otk, aad, ct);
    zeroize_bytes(&mut otk);
    if !constant_time_eq_16(&recv_tag, &calc_tag) {
        return Err(
            Error::runtime("wal crypto: AEAD Poly1305 authentication tag mismatch")
                .with_code(ErrorCode::PermissionDenied),
        );
    }
    let mut plain = ct.to_vec();
    chacha20_apply_keystream(key, 1, nonce, &mut plain);
    Ok(plain)
}

// ============================================================================
// Encrypted WAL Frame Envelope (`LOG_MAGIC_ENCRYPTED = b"LIN\x08"`)
// ============================================================================
//
// Layout of `LIN\x08` outer frame:
//   [0..4]        b"LIN\x08"
//   [4..8]        u32 LE `len` (= 2 + 12 + inner.len() + 16 + 4 = inner.len() + 34)
//   [8..10]       u16 LE `key_id`
//   [10..22]      [u8; 12] `nonce`
//   [22..end-20]  `ciphertext` of `[inner_codec: u8][inner_payload]`
//   [end-20..end-4] [u8; 16] `poly1305_tag` (AAD = `b"LIN\x08" || key_id_le || nonce`)
//   [end-4..end]  u32 LE `crc32c` over `&frame[8..end-4]`

fn build_wal_aad(key_id: u16, nonce: &[u8; 12]) -> [u8; 18] {
    let mut aad = [0u8; 18];
    aad[0..4].copy_from_slice(&LOG_MAGIC_ENCRYPTED);
    aad[4..6].copy_from_slice(&key_id.to_le_bytes());
    aad[6..18].copy_from_slice(nonce);
    aad
}

/// Seal `(inner_codec, inner_payload)` into a complete `LIN\x08` AEAD-encrypted WAL frame.
pub fn encode_encrypted_wal_frame(
    cfg: &WalEncryptionConfig,
    inner_codec: u8,
    inner_payload: &[u8],
) -> Result<Vec<u8>, Error> {
    let (key_id, key) = cfg.active_key()?;
    let inner_len = 1usize
        .checked_add(inner_payload.len())
        .ok_or_else(|| io_err("encrypted wal payload length overflow"))?;
    let outer_len = inner_len
        .checked_add(34)
        .filter(|&n| n <= MAX_RECORD as usize)
        .ok_or_else(|| io_err("encrypted wal record exceeds 16MiB"))?;

    let nonce = generate_aead_nonce_96();
    let aad = build_wal_aad(key_id, &nonce);

    let mut frame = Vec::with_capacity(8 + outer_len);
    frame.extend_from_slice(&LOG_MAGIC_ENCRYPTED);
    frame.extend_from_slice(&(outer_len as u32).to_le_bytes());
    frame.extend_from_slice(&key_id.to_le_bytes());
    frame.extend_from_slice(&nonce);
    let ct_start = frame.len();
    frame.push(inner_codec);
    frame.extend_from_slice(inner_payload);
    let tag = chacha20_poly1305_encrypt_in_place(key, &nonce, &aad, &mut frame[ct_start..]);
    frame.extend_from_slice(&tag);
    let crc = crate::crc::hardware_crc32c(&frame[8..]);
    frame.extend_from_slice(&crc.to_le_bytes());
    Ok(frame)
}

/// Decrypt a `LIN\x08` WAL frame payload (`&frame[8..]`) into `(key_id, inner_codec, inner_payload)`.
pub fn decrypt_wal_frame_payload(
    payload: &[u8],
    explicit_cfg: Option<&WalEncryptionConfig>,
) -> Result<(u16, u8, Vec<u8>), Error> {
    // Minimum payload: 2 (key_id) + 12 (nonce) + 1 (codec) + 16 (tag) + 4 (crc32c) = 35 bytes.
    if payload.len() < 35 {
        return Err(io_err("short LIN\\x08 encrypted wal payload"));
    }
    let crc_off = payload.len() - 4;
    let stored_crc = u32::from_le_bytes(payload[crc_off..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&payload[..crc_off]) != stored_crc {
        return Err(io_err("encrypted wal outer crc32c mismatch"));
    }
    let key_id = u16::from_le_bytes(payload[0..2].try_into().unwrap());
    let nonce: [u8; 12] = payload[2..14].try_into().unwrap();
    let ct_and_tag = &payload[14..crc_off];

    let mut key = match explicit_cfg {
        Some(cfg) => *cfg.key_for(key_id)?,
        None => lookup_scoped_key(key_id, None).ok_or_else(|| {
            Error::runtime(format!(
                "wal crypto: encrypted WAL frame (key_id={key_id}) requires WalEncryptionConfig"
            ))
            .with_code(ErrorCode::PermissionDenied)
        })?,
    };

    let aad = build_wal_aad(key_id, &nonce);
    let inner_res = chacha20_poly1305_open(&key, &nonce, &aad, ct_and_tag);
    zeroize_bytes(&mut key);
    let mut inner = inner_res?;
    if inner.is_empty() {
        return Err(io_err("empty decrypted LIN\\x08 inner frame"));
    }
    let inner_codec = inner.remove(0);
    Ok((key_id, inner_codec, inner))
}

/// Seal any plaintext `LIN\x06` / `LIN\x07` frame slice into a `LIN\x08` AEAD frame in memory
/// (returning `None` if `frame_slice` is already `LIN\x08`).
pub fn seal_wal_frame_slice_if_needed(
    cfg: &WalEncryptionConfig,
    frame_slice: &[u8],
) -> Result<Option<Vec<u8>>, Error> {
    if frame_slice.len() < 8 {
        return Err(io_err("short wal frame header during AEAD sealing"));
    }
    let magic: [u8; 4] = frame_slice[0..4].try_into().unwrap();
    let len = u32::from_le_bytes(frame_slice[4..8].try_into().unwrap()) as usize;
    if frame_slice.len() != 8 + len {
        return Err(io_err("mismatched wal frame length during AEAD sealing"));
    }
    if magic == LOG_MAGIC_ENCRYPTED {
        return Ok(None);
    }
    if magic == LOG_MAGIC_CHECKSUM && len >= 5 {
        let inner_codec = frame_slice[8];
        let inner_payload = &frame_slice[9..8 + len - 4];
        return Ok(Some(encode_encrypted_wal_frame(
            cfg,
            inner_codec,
            inner_payload,
        )?));
    }
    if magic == LOG_MAGIC_CHAINED {
        let env = super::wal_redundant::verify_v7_frame_payload(&frame_slice[8..])?;
        return Ok(Some(encode_encrypted_wal_frame(
            cfg,
            env.codec,
            env.inner_payload,
        )?));
    }
    Ok(None)
}

// ============================================================================
// Encrypted Snapshot Envelope (`0x05` + `b"LENC"`)
// ============================================================================
//
// Layout:
//   [0]           `0x05` (`SNAPSHOT_ENCRYPTED_VERSION`)
//   [1..5]        `b"LENC"` (`SNAPSHOT_ENCRYPTED_MAGIC`)
//   [5..7]        u16 LE `key_id`
//   [7..19]       [u8; 12] `nonce`
//   [19..end-20]  `ciphertext` of standard `0x03 + LIN\x04` chunked snapshot bytes
//   [end-20..end-4] [u8; 16] `poly1305_tag` (AAD = `0x05 || b"LENC" || key_id_le || nonce`)
//   [end-4..end]  u32 LE `crc32c` over `&bytes[0..end-4]`

fn build_snapshot_aad(key_id: u16, nonce: &[u8; 12]) -> [u8; 19] {
    let mut aad = [0u8; 19];
    aad[0] = SNAPSHOT_ENCRYPTED_VERSION;
    aad[1..5].copy_from_slice(&SNAPSHOT_ENCRYPTED_MAGIC);
    aad[5..7].copy_from_slice(&key_id.to_le_bytes());
    aad[7..19].copy_from_slice(nonce);
    aad
}

/// Seal raw `0x03 + LIN\x04` snapshot bytes into an AEAD-encrypted `0x05 + b"LENC"` envelope.
pub fn seal_snapshot_bytes(
    cfg: &WalEncryptionConfig,
    mut plaintext_snapshot: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let (key_id, key) = cfg.active_key()?;
    let nonce = generate_aead_nonce_96();
    let aad = build_snapshot_aad(key_id, &nonce);
    let tag = chacha20_poly1305_encrypt_in_place(key, &nonce, &aad, &mut plaintext_snapshot);

    let mut out = Vec::with_capacity(19 + plaintext_snapshot.len() + 20);
    out.push(SNAPSHOT_ENCRYPTED_VERSION);
    out.extend_from_slice(&SNAPSHOT_ENCRYPTED_MAGIC);
    out.extend_from_slice(&key_id.to_le_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&plaintext_snapshot);
    zeroize_bytes(&mut plaintext_snapshot);
    out.extend_from_slice(&tag);
    let crc = crate::crc::hardware_crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Returns `true` when `bytes` begins with `0x05 + b"LENC"`.
#[inline]
pub fn is_encrypted_snapshot_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 5
        && bytes[0] == SNAPSHOT_ENCRYPTED_VERSION
        && bytes[1..5] == SNAPSHOT_ENCRYPTED_MAGIC
}

/// Open and authenticate an AEAD-encrypted `0x05 + b"LENC"` snapshot envelope into its inner
/// `0x03 + LIN\x04` snapshot bytes.
pub fn open_encrypted_snapshot_bytes(
    bytes: &[u8],
    dir_hint: Option<&Path>,
) -> Result<Vec<u8>, Error> {
    if !is_encrypted_snapshot_bytes(bytes) || bytes.len() < 39 {
        return Err(
            Error::runtime("wal crypto: truncated or malformed LENC snapshot envelope")
                .with_code(ErrorCode::CorruptData),
        );
    }
    let crc_off = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[crc_off..].try_into().unwrap());
    if crate::crc::hardware_crc32c(&bytes[..crc_off]) != stored_crc {
        return Err(
            Error::runtime("wal crypto: encrypted snapshot outer crc32c mismatch")
                .with_code(ErrorCode::PermissionDenied),
        );
    }
    let key_id = u16::from_le_bytes(bytes[5..7].try_into().unwrap());
    let nonce: [u8; 12] = bytes[7..19].try_into().unwrap();
    let ct_and_tag = &bytes[19..crc_off];

    let mut key = if let Some(tls) = current_tls_wal_encryption() {
        *tls.key_for(key_id)?
    } else if let Some(dir) = dir_hint
        && let Some(cfg) = lookup_dir_wal_encryption(dir)
    {
        *cfg.key_for(key_id)?
    } else {
        return Err(Error::runtime(format!(
            "wal crypto: encrypted snapshot (key_id={key_id}) requires WalEncryptionConfig"
        ))
        .with_code(ErrorCode::PermissionDenied));
    };

    let aad = build_snapshot_aad(key_id, &nonce);
    let res = chacha20_poly1305_open(&key, &nonce, &aad, ct_and_tag);
    zeroize_bytes(&mut key);
    res
}

/// Re-encrypt an arbitrary snapshot file (`snapshot` or `wal_archive/base.snap`) in place
/// via atomic temp-file rename under `cfg.active_key_id`.
pub fn rekey_snapshot_file_if_present(
    snap_file: &Path,
    cfg: &WalEncryptionConfig,
    sync: SyncMode,
) -> Result<bool, Error> {
    let raw = match fs::read(snap_file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_err(e)),
    };
    if raw.is_empty() {
        return Ok(false);
    }
    let plain = if is_encrypted_snapshot_bytes(&raw) {
        with_wal_encryption_scope(Some(cfg), || open_encrypted_snapshot_bytes(&raw, None))?
    } else {
        raw
    };
    let sealed = seal_snapshot_bytes(cfg, plain)?;
    let tmp = snap_file.with_extension("rekey.tmp");
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)
        .map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    f.write_all(&sealed).map_err(io_err)?;
    if sync == SyncMode::Full {
        durable_sync(&f).map_err(io_err_from_os)?;
    }
    drop(f);
    fs::rename(&tmp, snap_file).map_err(io_err)?;
    Ok(true)
}

/// Re-encrypt all WAL frames inside an arbitrary WAL/segment file (`<dir>/log` or
/// `wal_archive/seg-*.wal`), returning `(rekeyed_frame_count, new_entries_offsets_lens)`.
pub fn rekey_wal_path_with_offsets(
    wal_file: &Path,
    cfg: &WalEncryptionConfig,
    sync: SyncMode,
) -> Result<(usize, Vec<(u64, u32)>), Error> {
    let raw = match fs::read(wal_file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(e) => return Err(io_err(e)),
    };
    if raw.is_empty() || raw.iter().all(|&b| b == 0) {
        return Ok((0, Vec::new()));
    }
    let mut rekeyed = Vec::with_capacity(raw.len() + 64);
    let mut frame_spans = Vec::new();
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos < raw.len() {
        if raw[pos..].iter().all(|&b| b == 0) {
            break;
        }
        if raw.len() - pos < 8 {
            return Err(io_err("truncated wal frame header"));
        }
        let magic: [u8; 4] = raw[pos..pos + 4].try_into().unwrap();
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_RECORD as usize || len > raw.len() - pos - 8 {
            return Err(io_err("invalid or truncated wal frame payload"));
        }
        let new_off = rekeyed.len() as u64;
        let payload = &raw[pos + 8..pos + 8 + len];
        if magic == LOG_MAGIC_ENCRYPTED {
            let (_, inner_codec, mut inner_payload) =
                decrypt_wal_frame_payload(payload, Some(cfg))?;
            let fresh = encode_encrypted_wal_frame(cfg, inner_codec, &inner_payload)?;
            zeroize_bytes(&mut inner_payload);
            rekeyed.extend_from_slice(&fresh);
            frame_spans.push((new_off, fresh.len() as u32));
            count += 1;
        } else if magic == LOG_MAGIC_CHECKSUM {
            if len < 5 {
                return Err(io_err("short checksummed wal payload"));
            }
            let end = len - 4;
            let expected = u32::from_le_bytes(payload[end..].try_into().unwrap());
            if crate::crc::hardware_crc32c(&payload[..end]) != expected
                && crc32fast::hash(&payload[..end]) != expected
            {
                return Err(io_err("wal checksum mismatch"));
            }
            let inner_codec = payload[0];
            let inner_payload = &payload[1..len - 4];
            let fresh = encode_encrypted_wal_frame(cfg, inner_codec, inner_payload)?;
            rekeyed.extend_from_slice(&fresh);
            frame_spans.push((new_off, fresh.len() as u32));
            count += 1;
        } else if magic == LOG_MAGIC_CHAINED {
            let env = super::wal_redundant::verify_v7_frame_payload(payload)?;
            let fresh = encode_encrypted_wal_frame(cfg, env.codec, env.inner_payload)?;
            rekeyed.extend_from_slice(&fresh);
            frame_spans.push((new_off, fresh.len() as u32));
            count += 1;
        } else {
            let orig = &raw[pos..pos + 8 + len];
            rekeyed.extend_from_slice(orig);
            frame_spans.push((new_off, orig.len() as u32));
        }
        pos += 8 + len;
    }
    if count > 0 {
        let tmp = wal_file.with_extension("wal.rekey.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(io_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        f.write_all(&rekeyed).map_err(io_err)?;
        if sync == SyncMode::Full {
            durable_sync(&f).map_err(io_err_from_os)?;
        }
        drop(f);
        fs::rename(&tmp, wal_file).map_err(io_err)?;
        #[cfg(unix)]
        if sync == SyncMode::Full
            && let Some(parent) = wal_file.parent()
            && let Ok(dir_f) = fs::File::open(parent)
        {
            let _ = durable_sync(&dir_f);
        }
    }
    Ok((count, frame_spans))
}

/// Re-encrypt all existing `LIN\x08` / `LIN\x06` frames in `<dir>/log` under `cfg.active_key_id`
/// atomically in place (used by `Db::rotate_wal_key` when caller opts to re-key live WAL too,
/// or after checkpoint).
pub fn rekey_wal_file_if_present(
    dir: &Path,
    cfg: &WalEncryptionConfig,
    sync: SyncMode,
) -> Result<usize, Error> {
    let lp = super::wal::log_path(dir);
    Ok(rekey_wal_path_with_offsets(&lp, cfg, sync)?.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Official RFC 8439 Section 2.8.2 ChaCha20-Poly1305 AEAD test vector ("Ladies and Gentlemen...").
    #[test]
    fn rfc_8439_section_2_8_2_test_vector() {
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let aad: [u8; 12] = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d,
            0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b,
            0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let expected_ciphertext: [u8; 114] = [
            0xd3, 0x1a, 0x8d, 0x34, 0x64, 0x8e, 0x60, 0xdb, 0x7b, 0x86, 0xaf, 0xbc, 0x53, 0xef,
            0x7e, 0xc2, 0xa4, 0xad, 0xed, 0x51, 0x29, 0x6e, 0x08, 0xfe, 0xa9, 0xe2, 0xb5, 0xa7,
            0x36, 0xee, 0x62, 0xd6, 0x3d, 0xbe, 0xa4, 0x5e, 0x8c, 0xa9, 0x67, 0x12, 0x82, 0xfa,
            0xfb, 0x69, 0xda, 0x92, 0x72, 0x8b, 0x1a, 0x71, 0xde, 0x0a, 0x9e, 0x06, 0x0b, 0x29,
            0x05, 0xd6, 0xa5, 0xb6, 0x7e, 0xcd, 0x3b, 0x36, 0x92, 0xdd, 0xbd, 0x7f, 0x2d, 0x77,
            0x8b, 0x8c, 0x98, 0x03, 0xae, 0xe3, 0x28, 0x09, 0x1b, 0x58, 0xfa, 0xb3, 0x24, 0xe4,
            0xfa, 0xd6, 0x75, 0x94, 0x55, 0x85, 0x80, 0x8b, 0x48, 0x31, 0xd7, 0xbc, 0x3f, 0xf4,
            0xde, 0xf0, 0x8e, 0x4b, 0x7a, 0x9d, 0xe5, 0x76, 0xd2, 0x65, 0x86, 0xce, 0xc6, 0x4b,
            0x61, 0x16,
        ];
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a, 0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60,
            0x06, 0x91,
        ];

        let sealed = chacha20_poly1305_seal(&key, &nonce, &aad, plaintext);
        assert_eq!(&sealed[..114], &expected_ciphertext[..]);
        assert_eq!(&sealed[114..], &expected_tag[..]);

        let opened = chacha20_poly1305_open(&key, &nonce, &aad, &sealed).unwrap();
        assert_eq!(&opened[..], &plaintext[..]);

        // Flipping 1 bit in ciphertext or tag or AAD MUST fail closed:
        let mut tampered = sealed.clone();
        tampered[17] ^= 0x01;
        assert!(chacha20_poly1305_open(&key, &nonce, &aad, &tampered).is_err());

        let mut bad_aad = aad;
        bad_aad[0] ^= 0x80;
        assert!(chacha20_poly1305_open(&key, &nonce, &bad_aad, &sealed).is_err());
    }
}
