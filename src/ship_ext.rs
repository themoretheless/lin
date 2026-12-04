//! Replication security, authorization scopes, mutual peer identity, replay protection,
//! negotiated frame compression, resumable streamed backups, loopback RTT/throughput
//! benchmarks, and deterministic follower chaos harness
//! (`D35`, `D36`: `LIN-1373`, `LIN-1374`, `LIN-1375`, `LIN-1376`, `LIN-1389`, `LIN-1390`, `LIN-1400`, `LIN-1437`).

use std::collections::{BTreeMap, VecDeque};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::{BitOr, BitOrAssign};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::exec::Db;
use crate::ship::{TlsClient, TlsServer};

// ============================================================================
// Pure-Rust RFC 6234 SHA-256 + RFC 2104 HMAC-SHA256 + Constant-Time Helpers
// ============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[derive(Clone)]
struct Sha256State {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha256State {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256State {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress_block(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(input.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                Self::compress_block(&mut self.h, &self.buf);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let block: &[u8; 64] = input[..64].try_into().unwrap();
            Self::compress_block(&mut self.h, block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            Self::compress_block(&mut self.h, &self.buf);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress_block(&mut self.h, &self.buf);
        let mut out = [0u8; 32];
        for (i, &word) in self.h.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Compute SHA-256 digest of `data` (RFC 6234).
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut st = Sha256State::new();
    st.update(data);
    st.finalize()
}

/// Compute HMAC-SHA256 tag over `message` under `key` (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256_digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256State::new();
    inner.update(&ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256State::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    outer.finalize()
}

/// Constant-time byte-slice equality check without early-exit branches or length-leaking loops.
#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = sha256_digest(a);
    let db = sha256_digest(b);
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= da[i] ^ db[i];
    }
    diff == 0 && a.len() == b.len()
}

// ============================================================================
// LIN-1373: TokenRotationRing (Zero-Downtime Overlapping Bearer Rotation)
// ============================================================================

/// Which slot matched during [`TokenRotationRing::verify_at`] (`LIN-1373`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenMatchSlot {
    Active,
    PreviousGrace,
}

/// Audit counter snapshot for [`TokenRotationRing`] (`LIN-1373`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenRotationAudit {
    pub rotation_epoch: u64,
    pub active_matches: u64,
    pub previous_grace_matches: u64,
    pub expired_previous_rejects: u64,
    pub invalid_rejects: u64,
}

/// Zero-downtime bearer token rotation ring holding an `active_token` and an optional
/// `previous_token` accepted until `grace_deadline_ms` using constant-time byte comparison (`LIN-1373`).
#[derive(Debug, Clone)]
pub struct TokenRotationRing {
    active_token: Vec<u8>,
    previous_token: Option<(Vec<u8>, i64)>, // (token_bytes, grace_deadline_ms)
    audit: TokenRotationAudit,
}

impl TokenRotationRing {
    pub fn new(initial_token: impl AsRef<[u8]>) -> Result<Self, Error> {
        let tok = initial_token.as_ref();
        if tok.is_empty() {
            return Err(Error::check("replication bearer token must be non-empty"));
        }
        Ok(Self {
            active_token: tok.to_vec(),
            previous_token: None,
            audit: TokenRotationAudit {
                rotation_epoch: 1,
                ..Default::default()
            },
        })
    }

    pub fn active_token(&self) -> &[u8] {
        &self.active_token
    }

    pub fn previous_grace_deadline_ms(&self) -> Option<i64> {
        self.previous_token.as_ref().map(|(_, d)| *d)
    }

    pub fn audit(&self) -> TokenRotationAudit {
        self.audit
    }

    /// Rotate to `new_token`, preserving the outgoing `active_token` in the grace slot
    /// for `[now_ms ..= now_ms + grace_window_ms]`.
    pub fn rotate(
        &mut self,
        new_token: impl AsRef<[u8]>,
        now_ms: i64,
        grace_window_ms: i64,
    ) -> Result<u64, Error> {
        let next = new_token.as_ref();
        if next.is_empty() {
            return Err(Error::check("rotated bearer token must be non-empty"));
        }
        let deadline = now_ms.saturating_add(grace_window_ms.max(0));
        let prev = std::mem::replace(&mut self.active_token, next.to_vec());
        self.previous_token = Some((prev, deadline));
        self.audit.rotation_epoch += 1;
        Ok(self.audit.rotation_epoch)
    }

    /// Immediately revoke any previous token still in its overlap grace window.
    pub fn revoke_previous(&mut self) {
        self.previous_token = None;
    }

    /// Verify `presented` at `now_ms` using constant-time comparisons across both slots.
    pub fn verify_at(
        &mut self,
        presented: impl AsRef<[u8]>,
        now_ms: i64,
    ) -> Result<TokenMatchSlot, Error> {
        let cand = presented.as_ref();
        let active_ok = constant_time_eq(cand, &self.active_token);
        let (prev_bytes_ok, prev_in_grace) = match &self.previous_token {
            Some((prev_tok, deadline)) => (constant_time_eq(cand, prev_tok), now_ms <= *deadline),
            None => (false, false),
        };

        if active_ok {
            self.audit.active_matches += 1;
            return Ok(TokenMatchSlot::Active);
        }
        if prev_bytes_ok {
            if prev_in_grace {
                self.audit.previous_grace_matches += 1;
                return Ok(TokenMatchSlot::PreviousGrace);
            }
            self.audit.expired_previous_rejects += 1;
            return Err(Error::permission_denied(
                "replication auth: previous token grace deadline expired",
            ));
        }
        self.audit.invalid_rejects += 1;
        Err(Error::permission_denied(
            "replication auth: invalid bearer token",
        ))
    }
}

// ============================================================================
// LIN-1374: ReplicationScope & ScopedTokenAuth
// ============================================================================

/// Fine-grained bitflag authorization scopes for replication endpoints (`LIN-1374`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ReplicationScope(u32);

impl ReplicationScope {
    pub const NONE: Self = Self(0);
    pub const BOOTSTRAP: Self = Self(1 << 0);
    pub const PULL_WAL: Self = Self(1 << 1);
    pub const STREAM_BACKUP: Self = Self(1 << 2);
    pub const STATUS: Self = Self(1 << 3);
    pub const ALL: Self = Self(0b1111);

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn contains(self, required: Self) -> bool {
        (self.0 & required.0) == required.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn without(self, mask: Self) -> Self {
        Self(self.0 & !mask.0)
    }
}

impl BitOr for ReplicationScope {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for ReplicationScope {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Replication protocol verb gated by [`ReplicationScope`] (`LIN-1374`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplicationVerb {
    Bootstrap,
    PullWal,
    StreamBackup,
    Status,
}

impl ReplicationVerb {
    pub const fn required_scope(self) -> ReplicationScope {
        match self {
            ReplicationVerb::Bootstrap => ReplicationScope::BOOTSTRAP,
            ReplicationVerb::PullWal => ReplicationScope::PULL_WAL,
            ReplicationVerb::StreamBackup => ReplicationScope::STREAM_BACKUP,
            ReplicationVerb::Status => ReplicationScope::STATUS,
        }
    }
}

struct ScopedPrincipal {
    ring: TokenRotationRing,
    scopes: ReplicationScope,
}

/// Per-principal scoped token authenticator enforcing least-privilege [`ReplicationScope`]s
/// across replication verbs (`LIN-1374`).
pub struct ScopedTokenAuth {
    principals: BTreeMap<String, ScopedPrincipal>,
}

impl Default for ScopedTokenAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopedTokenAuth {
    pub fn new() -> Self {
        Self {
            principals: BTreeMap::new(),
        }
    }

    pub fn register_principal(
        &mut self,
        principal_id: impl Into<String>,
        ring: TokenRotationRing,
        scopes: ReplicationScope,
    ) {
        self.principals
            .insert(principal_id.into(), ScopedPrincipal { ring, scopes });
    }

    pub fn update_scopes(&mut self, principal_id: &str, scopes: ReplicationScope) -> bool {
        if let Some(p) = self.principals.get_mut(principal_id) {
            p.scopes = scopes;
            true
        } else {
            false
        }
    }

    pub fn principal_ring_mut(&mut self, principal_id: &str) -> Option<&mut TokenRotationRing> {
        self.principals.get_mut(principal_id).map(|p| &mut p.ring)
    }

    /// Authenticate `presented_token` at `now_ms` and verify `verb.required_scope()`.
    /// Returns `(principal_id, matched_slot)` on success or `ErrorCode::PermissionDenied`.
    pub fn authorize(
        &mut self,
        presented_token: impl AsRef<[u8]>,
        verb: ReplicationVerb,
        now_ms: i64,
    ) -> Result<(String, TokenMatchSlot), Error> {
        let cand = presented_token.as_ref();
        let mut matched: Option<(String, TokenMatchSlot, ReplicationScope)> = None;
        for (id, p) in &mut self.principals {
            if let Ok(slot) = p.ring.verify_at(cand, now_ms)
                && matched.is_none()
            {
                matched = Some((id.clone(), slot, p.scopes));
            }
        }
        let Some((id, slot, granted)) = matched else {
            return Err(Error::permission_denied(
                "scoped replication auth: unknown or expired bearer token",
            ));
        };
        let req = verb.required_scope();
        if !granted.contains(req) {
            return Err(Error::permission_denied(format!(
                "scoped replication auth: principal `{id}` lacks required scope {:04b} for {verb:?}",
                req.bits()
            )));
        }
        Ok((id, slot))
    }
}

// ============================================================================
// LIN-1375: PeerIdentity & MutualPeerAuthenticator
// ============================================================================

/// Cryptographically pinned replication peer identity (`LIN-1375`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub node_id: String,
    /// SHA-256 digest over the peer's DER/SPKI TLS certificate bytes.
    pub cert_sha256: [u8; 32],
}

impl PeerIdentity {
    pub fn from_cert_der(node_id: impl Into<String>, cert_der: &[u8]) -> Self {
        Self {
            node_id: node_id.into(),
            cert_sha256: sha256_digest(cert_der),
        }
    }

    pub fn fingerprint_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for &b in &self.cert_sha256 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }
}

/// Mutual challenge issued during replication peer handshake (`LIN-1375`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerChallenge {
    pub challenger_id: String,
    pub nonce: [u8; 32],
}

/// Signed challenge-response proof binding `node_id` + `cert_sha256` + `challenge` (`LIN-1375`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAuthProof {
    pub responder_id: String,
    pub hmac_tag: [u8; 32],
}

/// Mutual peer authenticator enforcing SHA-256 TLS certificate fingerprint pinning
/// AND bidirectional HMAC-SHA256 challenge-response (`LIN-1375`).
#[derive(Clone)]
pub struct MutualPeerAuthenticator {
    local_identity: PeerIdentity,
    cluster_hmac_secret: Vec<u8>,
    pinned_peers: BTreeMap<String, [u8; 32]>,
}

impl MutualPeerAuthenticator {
    pub fn new(local_identity: PeerIdentity, cluster_hmac_secret: impl AsRef<[u8]>) -> Self {
        Self {
            local_identity,
            cluster_hmac_secret: cluster_hmac_secret.as_ref().to_vec(),
            pinned_peers: BTreeMap::new(),
        }
    }

    pub fn local_identity(&self) -> &PeerIdentity {
        &self.local_identity
    }

    /// Pin an expected SHA-256 certificate fingerprint for `peer_node_id`.
    pub fn pin_peer(&mut self, peer: PeerIdentity) {
        self.pinned_peers.insert(peer.node_id, peer.cert_sha256);
    }

    /// Issue a fresh challenge for a connecting peer.
    pub fn issue_challenge(&self, nonce: [u8; 32]) -> PeerChallenge {
        PeerChallenge {
            challenger_id: self.local_identity.node_id.clone(),
            nonce,
        }
    }

    fn transcript_bytes(
        challenger_id: &str,
        nonce: &[u8; 32],
        responder_id: &str,
        responder_cert_sha256: &[u8; 32],
    ) -> Vec<u8> {
        let mut msg = Vec::with_capacity(32 + challenger_id.len() + responder_id.len() + 32 + 16);
        msg.extend_from_slice(b"LIN-MUTUAL-PEER-V1:");
        msg.extend_from_slice(&(challenger_id.len() as u32).to_le_bytes());
        msg.extend_from_slice(challenger_id.as_bytes());
        msg.extend_from_slice(nonce);
        msg.extend_from_slice(&(responder_id.len() as u32).to_le_bytes());
        msg.extend_from_slice(responder_id.as_bytes());
        msg.extend_from_slice(responder_cert_sha256);
        msg
    }

    /// Produce our signed `PeerAuthProof` for `challenge` bound to our local TLS certificate fingerprint.
    pub fn respond_to_challenge(&self, challenge: &PeerChallenge) -> PeerAuthProof {
        let transcript = Self::transcript_bytes(
            &challenge.challenger_id,
            &challenge.nonce,
            &self.local_identity.node_id,
            &self.local_identity.cert_sha256,
        );
        let hmac_tag = hmac_sha256(&self.cluster_hmac_secret, &transcript);
        PeerAuthProof {
            responder_id: self.local_identity.node_id.clone(),
            hmac_tag,
        }
    }

    /// Verify a remote peer's presented TLS DER certificate and HMAC proof against pinned fingerprints.
    pub fn verify_peer(
        &self,
        presented_cert_der: &[u8],
        challenge: &PeerChallenge,
        proof: &PeerAuthProof,
    ) -> Result<PeerIdentity, Error> {
        if challenge.challenger_id != self.local_identity.node_id {
            return Err(Error::permission_denied(
                "mutual peer auth: challenge challenger_id mismatch",
            ));
        }
        let Some(expected_fp) = self.pinned_peers.get(&proof.responder_id) else {
            return Err(Error::permission_denied(format!(
                "mutual peer auth: unpinned peer node_id `{}`",
                proof.responder_id
            )));
        };
        let actual_fp = sha256_digest(presented_cert_der);
        if !constant_time_eq(&actual_fp, expected_fp) {
            return Err(Error::permission_denied(format!(
                "mutual peer auth: TLS certificate SHA-256 fingerprint mismatch for `{}`",
                proof.responder_id
            )));
        }
        let transcript = Self::transcript_bytes(
            &challenge.challenger_id,
            &challenge.nonce,
            &proof.responder_id,
            &actual_fp,
        );
        let want_mac = hmac_sha256(&self.cluster_hmac_secret, &transcript);
        if !constant_time_eq(&proof.hmac_tag, &want_mac) {
            return Err(Error::permission_denied(
                "mutual peer auth: invalid HMAC challenge-response proof",
            ));
        }
        Ok(PeerIdentity {
            node_id: proof.responder_id.clone(),
            cert_sha256: actual_fp,
        })
    }
}

// ============================================================================
// LIN-1376: ReplayNonceGuard (Sliding-Window + Timestamp/Seq Replay Detector)
// ============================================================================

#[derive(Default)]
struct PeerReplayWindow {
    highest_seq: u64,
    /// Bit `0` corresponds to `highest_seq`, bit `k` to `highest_seq - k` (`k < 64`).
    seq_bitmap: u64,
    initialized: bool,
    recent_nonces: VecDeque<[u8; 16]>,
    nonce_set: FxHashSet<[u8; 16]>,
}

/// Sliding-window + monotonic sequence & bounded clock-skew replay detector (`LIN-1376`).
pub struct ReplayNonceGuard {
    max_clock_skew_ms: i64,
    nonce_window_cap: usize,
    peers: BTreeMap<String, PeerReplayWindow>,
    accepted: u64,
    rejected_replays: u64,
    rejected_skew: u64,
}

impl ReplayNonceGuard {
    pub fn new(max_clock_skew_ms: i64, nonce_window_cap: usize) -> Self {
        Self {
            max_clock_skew_ms: max_clock_skew_ms.max(0),
            nonce_window_cap: nonce_window_cap.max(8),
            peers: BTreeMap::new(),
            accepted: 0,
            rejected_replays: 0,
            rejected_skew: 0,
        }
    }

    pub fn accepted_count(&self) -> u64 {
        self.accepted
    }

    pub fn rejected_replays(&self) -> u64 {
        self.rejected_replays
    }

    pub fn rejected_skew(&self) -> u64 {
        self.rejected_skew
    }

    /// Validate `(peer_id, timestamp_ms, seq, nonce)` against clock skew, 64-frame sequence
    /// sliding window, and bounded recent-nonce cache.
    pub fn check_and_record(
        &mut self,
        peer_id: &str,
        timestamp_ms: i64,
        seq: u64,
        nonce: [u8; 16],
        now_ms: i64,
    ) -> Result<(), Error> {
        let skew = timestamp_ms.abs_diff(now_ms);
        let max_skew = u64::try_from(self.max_clock_skew_ms.max(0)).unwrap_or(0);
        if skew > max_skew {
            self.rejected_skew += 1;
            return Err(Error::permission_denied(format!(
                "replay guard: frame timestamp skew {skew} ms exceeds max_clock_skew_ms {}",
                self.max_clock_skew_ms
            )));
        }

        const MAX_REPLAY_PEERS: usize = 4_096;
        if self.peers.len() >= MAX_REPLAY_PEERS && !self.peers.contains_key(peer_id) {
            if let Some(victim) = self.peers.keys().next().cloned() {
                self.peers.remove(&victim);
            }
        }
        let win = self.peers.entry(peer_id.to_string()).or_default();
        if win.nonce_set.contains(&nonce) {
            self.rejected_replays += 1;
            return Err(Error::permission_denied(
                "replay guard: duplicate session nonce detected",
            ));
        }

        if !win.initialized {
            win.initialized = true;
            win.highest_seq = seq;
            win.seq_bitmap = 1;
        } else if seq > win.highest_seq {
            let shift = seq - win.highest_seq;
            win.seq_bitmap = if shift >= 64 {
                1
            } else {
                (win.seq_bitmap << shift) | 1
            };
            win.highest_seq = seq;
        } else {
            let delta = win.highest_seq - seq;
            if delta >= 64 {
                self.rejected_replays += 1;
                return Err(Error::permission_denied(format!(
                    "replay guard: stale sequence {seq} outside 64-frame window (highest={})",
                    win.highest_seq
                )));
            }
            let mask = 1u64 << delta;
            if (win.seq_bitmap & mask) != 0 {
                self.rejected_replays += 1;
                return Err(Error::permission_denied(format!(
                    "replay guard: duplicate sequence {seq} replayed"
                )));
            }
            win.seq_bitmap |= mask;
        }

        if win.recent_nonces.len() >= self.nonce_window_cap
            && let Some(evicted) = win.recent_nonces.pop_front()
        {
            win.nonce_set.remove(&evicted);
        }
        win.recent_nonces.push_back(nonce);
        win.nonce_set.insert(nonce);
        self.accepted += 1;
        Ok(())
    }
}

// ============================================================================
// LIN-1389: TransportCompressionNegotiator & Incompressible-Frame Bypass
// ============================================================================

/// Wire compression codecs supported by replication transport negotiation (`LIN-1389`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum TransportCompressionCodec {
    Raw = 0,
    Flate = 1,
    Lz4 = 2,
    Zstd = 3,
}

impl TransportCompressionCodec {
    fn preference_rank(self) -> u8 {
        match self {
            TransportCompressionCodec::Raw => 0,
            TransportCompressionCodec::Flate => 1,
            TransportCompressionCodec::Lz4 => 2,
            TransportCompressionCodec::Zstd => 3,
        }
    }

    fn from_u8(v: u8) -> Result<Self, Error> {
        match v {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Flate),
            2 => Ok(Self::Lz4),
            3 => Ok(Self::Zstd),
            other => Err(Error::unsupported_format(format!(
                "unknown transport compression codec tag {other}"
            ))),
        }
    }

    /// True if this binary build has the underlying compression crate compiled in.
    pub const fn is_compiled(self) -> bool {
        match self {
            TransportCompressionCodec::Raw => true,
            TransportCompressionCodec::Flate => cfg!(feature = "compress-flate"),
            TransportCompressionCodec::Lz4 => cfg!(feature = "compress-lz4"),
            TransportCompressionCodec::Zstd => cfg!(feature = "compress-zstd"),
        }
    }

    /// List all codecs compiled into the current build in preference order.
    pub fn compiled_capabilities() -> Vec<Self> {
        [Self::Zstd, Self::Lz4, Self::Flate, Self::Raw]
            .into_iter()
            .filter(|c| c.is_compiled())
            .collect()
    }
}

/// Wire frame emitted by [`TransportCompressionNegotiator::encode_frame`] (`LIN-1389`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedWireFrame {
    pub codec_used: TransportCompressionCodec,
    pub bypassed_incompressible: bool,
    pub uncompressed_len: u32,
    pub payload: Vec<u8>,
    pub crc32c: u32,
}

impl NegotiatedWireFrame {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 + self.payload.len());
        out.extend_from_slice(b"LNC\x01");
        out.push(self.codec_used as u8);
        out.push(u8::from(self.bypassed_incompressible));
        out.extend_from_slice(&self.uncompressed_len.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        out.extend_from_slice(&self.crc32c.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < 18 || &bytes[..4] != b"LNC\x01" {
            return Err(Error::corrupt("negotiated wire frame: invalid header"));
        }
        let codec_used = TransportCompressionCodec::from_u8(bytes[4])?;
        let bypassed_incompressible = bytes[5] != 0;
        let uncompressed_len = u32::from_le_bytes(bytes[6..10].try_into().unwrap());
        let payload_len = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
        if bytes.len() != 14 + payload_len + 4 {
            return Err(Error::corrupt("negotiated wire frame: length mismatch"));
        }
        let payload = bytes[14..14 + payload_len].to_vec();
        let crc32c = u32::from_le_bytes(bytes[14 + payload_len..].try_into().unwrap());
        Ok(Self {
            codec_used,
            bypassed_incompressible,
            uncompressed_len,
            payload,
            crc32c,
        })
    }
}

/// Capability-negotiated transport compressor (`Raw`, `Flate`, `Lz4`, `Zstd`) with automatic
/// incompressible-frame bypass so high-entropy frames never expand on the wire (`LIN-1389`).
#[derive(Debug, Clone)]
pub struct TransportCompressionNegotiator {
    min_compress_bytes: usize,
}

impl Default for TransportCompressionNegotiator {
    fn default() -> Self {
        Self {
            min_compress_bytes: 32,
        }
    }
}

impl TransportCompressionNegotiator {
    pub fn new(min_compress_bytes: usize) -> Self {
        Self { min_compress_bytes }
    }

    /// Select the highest-ranked codec supported by both `local_caps` and `remote_caps`
    /// that is compiled into this binary (always falling back cleanly to `Raw`).
    pub fn negotiate(
        local_caps: &[TransportCompressionCodec],
        remote_caps: &[TransportCompressionCodec],
    ) -> TransportCompressionCodec {
        local_caps
            .iter()
            .copied()
            .filter(|c| c.is_compiled() && remote_caps.contains(c))
            .max_by_key(|c| c.preference_rank())
            .unwrap_or(TransportCompressionCodec::Raw)
    }

    /// Compress `raw` with `negotiated`, automatically falling back to `Raw` with
    /// `bypassed_incompressible = true` whenever `raw.len() < min_compress_bytes` or
    /// compressed output is not strictly smaller than `raw`!
    pub fn encode_frame(
        &self,
        negotiated: TransportCompressionCodec,
        raw: &[u8],
    ) -> Result<NegotiatedWireFrame, Error> {
        let uncompressed_len = u32::try_from(raw.len())
            .map_err(|_| Error::resource_limit("frame exceeds u32::MAX bytes"))?;
        let crc32c = crate::crc::hardware_crc32c(raw);

        if negotiated == TransportCompressionCodec::Raw || raw.len() < self.min_compress_bytes {
            return Ok(NegotiatedWireFrame {
                codec_used: TransportCompressionCodec::Raw,
                bypassed_incompressible: negotiated != TransportCompressionCodec::Raw,
                uncompressed_len,
                payload: raw.to_vec(),
                crc32c,
            });
        }

        let compressed = compress_with_codec(negotiated, raw)?;
        if compressed.len() >= raw.len() {
            // Incompressible-frame bypass!
            return Ok(NegotiatedWireFrame {
                codec_used: TransportCompressionCodec::Raw,
                bypassed_incompressible: true,
                uncompressed_len,
                payload: raw.to_vec(),
                crc32c,
            });
        }

        Ok(NegotiatedWireFrame {
            codec_used: negotiated,
            bypassed_incompressible: false,
            uncompressed_len,
            payload: compressed,
            crc32c,
        })
    }

    /// Decode and CRC32C-verify a [`NegotiatedWireFrame`].
    pub fn decode_frame(&self, frame: &NegotiatedWireFrame) -> Result<Vec<u8>, Error> {
        let out = match frame.codec_used {
            TransportCompressionCodec::Raw => frame.payload.clone(),
            codec => decompress_with_codec(codec, &frame.payload, frame.uncompressed_len as usize)?,
        };
        if out.len() != frame.uncompressed_len as usize {
            return Err(Error::corrupt(format!(
                "decompressed frame length {} != expected {}",
                out.len(),
                frame.uncompressed_len
            )));
        }
        let got_crc = crate::crc::hardware_crc32c(&out);
        if got_crc != frame.crc32c {
            return Err(Error::corrupt("decompressed frame CRC32C mismatch"));
        }
        Ok(out)
    }
}

fn compress_with_codec(codec: TransportCompressionCodec, raw: &[u8]) -> Result<Vec<u8>, Error> {
    match codec {
        TransportCompressionCodec::Raw => Ok(raw.to_vec()),
        TransportCompressionCodec::Flate => {
            #[cfg(feature = "compress-flate")]
            {
                use flate2::Compression;
                use flate2::write::DeflateEncoder;
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(raw)
                    .map_err(|e| Error::io(format!("flate compress: {e}")))?;
                enc.finish()
                    .map_err(|e| Error::io(format!("flate finish: {e}")))
            }
            #[cfg(not(feature = "compress-flate"))]
            {
                let _ = raw;
                Err(Error::missing_feature("compress-flate"))
            }
        }
        TransportCompressionCodec::Lz4 => {
            #[cfg(feature = "compress-lz4")]
            {
                lz4::block::compress(raw, None, false)
                    .map_err(|e| Error::io(format!("lz4 compress: {e}")))
            }
            #[cfg(not(feature = "compress-lz4"))]
            {
                let _ = raw;
                Err(Error::missing_feature("compress-lz4"))
            }
        }
        TransportCompressionCodec::Zstd => {
            #[cfg(feature = "compress-zstd")]
            {
                zstd::bulk::compress(raw, 1).map_err(|e| Error::io(format!("zstd compress: {e}")))
            }
            #[cfg(not(feature = "compress-zstd"))]
            {
                let _ = raw;
                Err(Error::missing_feature("compress-zstd"))
            }
        }
    }
}

fn decompress_with_codec(
    codec: TransportCompressionCodec,
    compressed: &[u8],
    uncompressed_len: usize,
) -> Result<Vec<u8>, Error> {
    match codec {
        TransportCompressionCodec::Raw => Ok(compressed.to_vec()),
        TransportCompressionCodec::Flate => {
            #[cfg(feature = "compress-flate")]
            {
                use flate2::read::DeflateDecoder;
                let mut dec = DeflateDecoder::new(compressed);
                let mut out = Vec::with_capacity(uncompressed_len);
                dec.read_to_end(&mut out)
                    .map_err(|e| Error::corrupt(format!("flate decompress: {e}")))?;
                Ok(out)
            }
            #[cfg(not(feature = "compress-flate"))]
            {
                let _ = (compressed, uncompressed_len);
                Err(Error::missing_feature("compress-flate"))
            }
        }
        TransportCompressionCodec::Lz4 => {
            #[cfg(feature = "compress-lz4")]
            {
                let len_i32 = i32::try_from(uncompressed_len)
                    .map_err(|_| Error::corrupt("lz4 uncompressed length overflow"))?;
                lz4::block::decompress(compressed, Some(len_i32))
                    .map_err(|e| Error::corrupt(format!("lz4 decompress: {e}")))
            }
            #[cfg(not(feature = "compress-lz4"))]
            {
                let _ = (compressed, uncompressed_len);
                Err(Error::missing_feature("compress-lz4"))
            }
        }
        TransportCompressionCodec::Zstd => {
            #[cfg(feature = "compress-zstd")]
            {
                zstd::bulk::decompress(compressed, uncompressed_len)
                    .map_err(|e| Error::corrupt(format!("zstd decompress: {e}")))
            }
            #[cfg(not(feature = "compress-zstd"))]
            {
                let _ = (compressed, uncompressed_len);
                Err(Error::missing_feature("compress-zstd"))
            }
        }
    }
}

// ============================================================================
// LIN-1390: StreamedBackupTransfer, BackupChunkFrame & Resume Manifest
// ============================================================================

const BACKUP_STREAM_MAGIC: &[u8; 4] = b"LBKS";

/// Final integrity manifest verifying a completed streamed backup (`LIN-1390`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupTransferManifest {
    pub total_bytes: u64,
    pub total_chunks: u64,
    pub overall_crc32c: u32,
    pub overall_sha256: [u8; 32],
}

/// One bounded-memory chunk frame transmitted by [`StreamedBackupTransfer`] (`LIN-1390`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupChunkFrame {
    pub offset: u64,
    pub data: Vec<u8>,
    pub crc32c: u32,
    pub is_last: bool,
}

impl BackupChunkFrame {
    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        writer
            .write_all(BACKUP_STREAM_MAGIC)
            .map_err(|e| Error::io(format!("backup chunk write magic: {e}")))?;
        writer
            .write_all(&self.offset.to_le_bytes())
            .map_err(|e| Error::io(format!("backup chunk write offset: {e}")))?;
        writer
            .write_all(&(self.data.len() as u32).to_le_bytes())
            .map_err(|e| Error::io(format!("backup chunk write len: {e}")))?;
        writer
            .write_all(&[u8::from(self.is_last)])
            .map_err(|e| Error::io(format!("backup chunk write flag: {e}")))?;
        writer
            .write_all(&self.crc32c.to_le_bytes())
            .map_err(|e| Error::io(format!("backup chunk write crc: {e}")))?;
        writer
            .write_all(&self.data)
            .map_err(|e| Error::io(format!("backup chunk write data: {e}")))?;
        Ok(())
    }

    pub fn read_from<R: Read>(reader: &mut R, max_chunk_bytes: usize) -> Result<Self, Error> {
        let mut hdr = [0u8; 21];
        reader
            .read_exact(&mut hdr)
            .map_err(|e| Error::io(format!("backup chunk read header: {e}")))?;
        if &hdr[..4] != BACKUP_STREAM_MAGIC {
            return Err(Error::corrupt("backup chunk: bad magic"));
        }
        let offset = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        if len > max_chunk_bytes {
            return Err(Error::resource_limit(format!(
                "backup chunk length {len} exceeds max_chunk_bytes {max_chunk_bytes}"
            )));
        }
        let is_last = hdr[16] != 0;
        let crc32c = u32::from_le_bytes(hdr[17..21].try_into().unwrap());
        let mut data = vec![0u8; len];
        reader
            .read_exact(&mut data)
            .map_err(|e| Error::io(format!("backup chunk read body: {e}")))?;
        let actual_crc = crate::crc::hardware_crc32c(&data);
        if actual_crc != crc32c {
            return Err(Error::corrupt(format!(
                "backup chunk at offset {offset}: CRC32C mismatch (expected {crc32c:#010x}, got {actual_crc:#010x})"
            )));
        }
        Ok(Self {
            offset,
            data,
            crc32c,
            is_last,
        })
    }
}

/// Bounded-memory chunked backup sender & resumable receiver over any `Read`/`Write` transport (`LIN-1390`).
#[derive(Debug, Clone, Copy)]
pub struct StreamedBackupTransfer {
    pub chunk_size: usize,
}

impl Default for StreamedBackupTransfer {
    fn default() -> Self {
        Self {
            chunk_size: 64 * 1024,
        }
    }
}

impl StreamedBackupTransfer {
    pub fn new(chunk_size: usize) -> Self {
        Self {
            chunk_size: chunk_size.max(16),
        }
    }

    /// Compute the full [`BackupTransferManifest`] over a seekable backup source using a single
    /// bounded `chunk_size` scratch buffer (zero full-file heap allocation).
    pub fn compute_manifest<R: Read + Seek>(
        &self,
        src: &mut R,
    ) -> Result<BackupTransferManifest, Error> {
        src.seek(SeekFrom::Start(0))
            .map_err(|e| Error::io(format!("manifest seek: {e}")))?;
        let mut buf = vec![0u8; self.chunk_size];
        let mut sha = Sha256State::new();
        let mut crc_hasher = crc32fast::Hasher::new();
        let mut total_bytes = 0u64;
        let mut total_chunks = 0u64;
        loop {
            let n = src
                .read(&mut buf)
                .map_err(|e| Error::io(format!("manifest read: {e}")))?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
            crc_hasher.update(&buf[..n]);
            total_bytes += n as u64;
            total_chunks += 1;
        }
        src.seek(SeekFrom::Start(0))
            .map_err(|e| Error::io(format!("manifest rewind: {e}")))?;
        Ok(BackupTransferManifest {
            total_bytes,
            total_chunks: total_chunks.max(1),
            overall_crc32c: crc_hasher.finalize(),
            overall_sha256: sha.finalize(),
        })
    }

    /// Stream chunks starting from `resume_offset` over `transport_out`, followed by the signed
    /// [`BackupTransferManifest`] trailer.
    pub fn send_from_offset<R: Read + Seek, W: Write>(
        &self,
        src: &mut R,
        resume_offset: u64,
        transport_out: &mut W,
    ) -> Result<BackupTransferManifest, Error> {
        let manifest = self.compute_manifest(src)?;
        if resume_offset > manifest.total_bytes {
            return Err(Error::check(format!(
                "backup resume_offset {resume_offset} exceeds total_bytes {}",
                manifest.total_bytes
            )));
        }
        src.seek(SeekFrom::Start(resume_offset))
            .map_err(|e| Error::io(format!("backup sender seek: {e}")))?;

        let mut buf = vec![0u8; self.chunk_size];
        let mut cur_offset = resume_offset;

        if cur_offset == manifest.total_bytes {
            let eof_frame = BackupChunkFrame {
                offset: cur_offset,
                data: Vec::new(),
                crc32c: crate::crc::hardware_crc32c(&[]),
                is_last: true,
            };
            eof_frame.write_to(transport_out)?;
        } else {
            while cur_offset < manifest.total_bytes {
                let mut filled = 0usize;
                let want = ((manifest.total_bytes - cur_offset) as usize).min(self.chunk_size);
                while filled < want {
                    let n = src
                        .read(&mut buf[filled..want])
                        .map_err(|e| Error::io(format!("backup sender read: {e}")))?;
                    if n == 0 {
                        return Err(Error::io("backup sender: unexpected EOF"));
                    }
                    filled += n;
                }
                let next_offset = cur_offset + filled as u64;
                let is_last = next_offset == manifest.total_bytes;
                let data = buf[..filled].to_vec();
                let crc32c = crate::crc::hardware_crc32c(&data);
                let frame = BackupChunkFrame {
                    offset: cur_offset,
                    data,
                    crc32c,
                    is_last,
                };
                frame.write_to(transport_out)?;
                cur_offset = next_offset;
            }
        }

        let manifest_bytes = rmp_serde::to_vec(&manifest)
            .map_err(|e| Error::runtime(format!("manifest encode: {e}")))?;
        transport_out
            .write_all(&(manifest_bytes.len() as u32).to_le_bytes())
            .map_err(|e| Error::io(format!("manifest len write: {e}")))?;
        transport_out
            .write_all(&manifest_bytes)
            .map_err(|e| Error::io(format!("manifest write: {e}")))?;
        transport_out
            .flush()
            .map_err(|e| Error::io(format!("backup sender flush: {e}")))?;
        Ok(manifest)
    }

    /// Receive chunks into `dst` (which may already contain `[0..resume_offset]` from an earlier
    /// interrupted transfer!) and verify both per-chunk CRC32C and the final end-to-end manifest.
    /// If the transport drops mid-stream, `dst` retains all verified chunks written so far so
    /// the caller can reconnect at `dst_len` (`resume_offset`)!
    pub fn receive_and_verify<R: Read, S: Read + Write + Seek>(
        &self,
        transport_in: &mut R,
        dst: &mut S,
        resume_offset: u64,
    ) -> Result<BackupTransferManifest, Error> {
        dst.seek(SeekFrom::Start(resume_offset))
            .map_err(|e| Error::io(format!("backup receiver seek: {e}")))?;
        let mut expected_offset = resume_offset;

        loop {
            let frame = BackupChunkFrame::read_from(transport_in, self.chunk_size)?;
            if frame.offset != expected_offset {
                return Err(Error::corrupt(format!(
                    "backup chunk offset mismatch: expected {expected_offset}, got {}",
                    frame.offset
                )));
            }
            if !frame.data.is_empty() {
                dst.write_all(&frame.data)
                    .map_err(|e| Error::io(format!("backup receiver write: {e}")))?;
                expected_offset += frame.data.len() as u64;
            }
            if frame.is_last {
                break;
            }
        }
        dst.flush()
            .map_err(|e| Error::io(format!("backup receiver flush: {e}")))?;

        let mut mlen_buf = [0u8; 4];
        transport_in
            .read_exact(&mut mlen_buf)
            .map_err(|e| Error::io(format!("manifest len read: {e}")))?;
        let mlen = u32::from_le_bytes(mlen_buf) as usize;
        if mlen > 64 * 1024 {
            return Err(Error::corrupt("backup manifest exceeds 64 KiB"));
        }
        let mut mbytes = vec![0u8; mlen];
        transport_in
            .read_exact(&mut mbytes)
            .map_err(|e| Error::io(format!("manifest body read: {e}")))?;
        let manifest: BackupTransferManifest = rmp_serde::from_slice(&mbytes)
            .map_err(|e| Error::corrupt(format!("manifest decode: {e}")))?;

        // Verify complete assembled destination against manifest SHA-256 + CRC32 + total_bytes!
        let actual = self.compute_manifest(dst)?;
        if actual.total_bytes != manifest.total_bytes
            || actual.overall_crc32c != manifest.overall_crc32c
            || !constant_time_eq(&actual.overall_sha256, &manifest.overall_sha256)
        {
            return Err(Error::corrupt(
                "streamed backup final manifest verification failed (digest or byte count mismatch)",
            ));
        }
        Ok(manifest)
    }
}

// ============================================================================
// LIN-1400: LoopbackReplicationBench (Loopback TCP/TLS RTT & Throughput Runner)
// ============================================================================

/// Percentile latency and throughput report from [`LoopbackReplicationBench`] (`LIN-1400`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoopbackBenchReport {
    pub iterations: usize,
    pub payload_bytes_per_iter: usize,
    pub total_bytes_transferred: u64,
    pub tls_enabled: bool,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub total_elapsed_ms: f64,
    pub bytes_per_sec: f64,
}

/// Loopback TCP / TLS replication RTT & throughput measurement runner (`LIN-1400`).
#[derive(Debug, Clone)]
pub struct LoopbackReplicationBench {
    pub iterations: usize,
    pub frame_bytes: usize,
}

impl LoopbackReplicationBench {
    pub fn new(iterations: usize, frame_bytes: usize) -> Self {
        Self {
            iterations: iterations.max(1),
            frame_bytes: frame_bytes.max(16),
        }
    }

    /// Measure loopback TCP replication round-trip latency (`p50`/`p95`/`p99`) and `bytes_per_sec`.
    pub fn run_tcp(&self) -> Result<LoopbackBenchReport, Error> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| Error::io(format!("loopback bench bind: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| Error::io(format!("loopback bench addr: {e}")))?;
        let iters = self.iterations;
        let fbytes = self.frame_bytes;

        let mut payload = vec![0u8; fbytes];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 31 + 7) & 0xff) as u8;
        }
        let payload_arc = Arc::new(payload);
        let server_payload = Arc::clone(&payload_arc);

        let server_handle = std::thread::spawn(move || -> Result<(), Error> {
            let (mut sock, _) = listener
                .accept()
                .map_err(|e| Error::io(format!("loopback bench accept: {e}")))?;
            let _ = sock.set_nodelay(true);
            let mut req = [0u8; 12];
            for _ in 0..iters {
                sock.read_exact(&mut req)
                    .map_err(|e| Error::io(format!("bench server read: {e}")))?;
                let len = server_payload.len() as u32;
                let crc = crate::crc::hardware_crc32c(&server_payload);
                sock.write_all(&len.to_le_bytes())
                    .map_err(|e| Error::io(format!("bench server write len: {e}")))?;
                sock.write_all(&crc.to_le_bytes())
                    .map_err(|e| Error::io(format!("bench server write crc: {e}")))?;
                sock.write_all(&server_payload)
                    .map_err(|e| Error::io(format!("bench server write body: {e}")))?;
                sock.flush()
                    .map_err(|e| Error::io(format!("bench server flush: {e}")))?;
            }
            Ok(())
        });

        let mut client = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| Error::io(format!("loopback bench connect: {e}")))?;
        let _ = client.set_nodelay(true);

        let mut samples_us = Vec::with_capacity(iters);
        let mut resp_hdr = [0u8; 8];
        let mut resp_buf = vec![0u8; fbytes];
        let suite_start = Instant::now();

        for seq in 0..iters {
            let iter_start = Instant::now();
            let mut req = [0u8; 12];
            req[..4].copy_from_slice(b"LIN\x06");
            req[4..12].copy_from_slice(&(seq as u64).to_le_bytes());
            client
                .write_all(&req)
                .map_err(|e| Error::io(format!("bench client write: {e}")))?;
            client
                .flush()
                .map_err(|e| Error::io(format!("bench client flush: {e}")))?;

            client
                .read_exact(&mut resp_hdr)
                .map_err(|e| Error::io(format!("bench client read hdr: {e}")))?;
            let len = u32::from_le_bytes(resp_hdr[..4].try_into().unwrap()) as usize;
            let want_crc = u32::from_le_bytes(resp_hdr[4..8].try_into().unwrap());
            if len != fbytes {
                return Err(Error::corrupt("bench client unexpected frame len"));
            }
            client
                .read_exact(&mut resp_buf)
                .map_err(|e| Error::io(format!("bench client read body: {e}")))?;
            if crate::crc::hardware_crc32c(&resp_buf) != want_crc {
                return Err(Error::corrupt("bench client CRC mismatch"));
            }
            samples_us.push(iter_start.elapsed().as_nanos() as f64 / 1_000.0);
        }

        let total_elapsed = suite_start.elapsed();
        server_handle
            .join()
            .map_err(|_| Error::runtime("loopback bench server panicked"))??;

        Ok(compute_bench_report(
            samples_us,
            fbytes,
            false,
            total_elapsed,
        ))
    }

    /// Measure loopback TLS 1.3 replication RTT & throughput using `ship::TlsServer` & `ship::TlsClient`.
    pub fn run_tls(
        &self,
        tls_server: Arc<TlsServer>,
        tls_client: Arc<TlsClient>,
    ) -> Result<LoopbackBenchReport, Error> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| Error::io(format!("loopback tls bench bind: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| Error::io(format!("loopback tls bench addr: {e}")))?;
        let iters = self.iterations;
        let fbytes = self.frame_bytes;

        let mut payload = vec![0u8; fbytes];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 17 + 3) & 0xff) as u8;
        }
        let payload_arc = Arc::new(payload);
        let server_payload = Arc::clone(&payload_arc);

        let server_cfg = build_tls_server_config(&tls_server)?;
        let client_cfg = build_tls_client_config(&tls_client)?;

        let server_handle = std::thread::spawn(move || -> Result<(), Error> {
            let (sock, _) = listener
                .accept()
                .map_err(|e| Error::io(format!("tls bench accept: {e}")))?;
            let _ = sock.set_nodelay(true);
            let conn = rustls::ServerConnection::new(server_cfg)
                .map_err(|e| Error::io(format!("tls bench server conn: {e}")))?;
            let mut tls_stream = rustls::StreamOwned::new(conn, sock);
            let mut req = [0u8; 12];
            for _ in 0..iters {
                tls_stream
                    .read_exact(&mut req)
                    .map_err(|e| Error::io(format!("tls bench server read: {e}")))?;
                let len = server_payload.len() as u32;
                tls_stream
                    .write_all(&len.to_le_bytes())
                    .map_err(|e| Error::io(format!("tls bench server write len: {e}")))?;
                tls_stream
                    .write_all(&server_payload)
                    .map_err(|e| Error::io(format!("tls bench server write body: {e}")))?;
                tls_stream
                    .flush()
                    .map_err(|e| Error::io(format!("tls bench server flush: {e}")))?;
            }
            Ok(())
        });

        let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| Error::io(format!("tls bench connect: {e}")))?;
        let _ = sock.set_nodelay(true);
        let server_name = rustls::pki_types::ServerName::try_from("localhost")
            .map_err(|e| Error::io(format!("tls server name: {e}")))?;
        let conn = rustls::ClientConnection::new(client_cfg, server_name)
            .map_err(|e| Error::io(format!("tls bench client conn: {e}")))?;
        let mut tls_stream = rustls::StreamOwned::new(conn, sock);

        let mut samples_us = Vec::with_capacity(iters);
        let mut resp_len = [0u8; 4];
        let mut resp_buf = vec![0u8; fbytes];
        let suite_start = Instant::now();

        for seq in 0..iters {
            let iter_start = Instant::now();
            let mut req = [0u8; 12];
            req[..4].copy_from_slice(b"LIN\x06");
            req[4..12].copy_from_slice(&(seq as u64).to_le_bytes());
            tls_stream
                .write_all(&req)
                .map_err(|e| Error::io(format!("tls bench client write: {e}")))?;
            tls_stream
                .flush()
                .map_err(|e| Error::io(format!("tls bench client flush: {e}")))?;
            tls_stream
                .read_exact(&mut resp_len)
                .map_err(|e| Error::io(format!("tls bench client read len: {e}")))?;
            tls_stream
                .read_exact(&mut resp_buf)
                .map_err(|e| Error::io(format!("tls bench client read body: {e}")))?;
            samples_us.push(iter_start.elapsed().as_nanos() as f64 / 1_000.0);
        }

        let total_elapsed = suite_start.elapsed();
        server_handle
            .join()
            .map_err(|_| Error::runtime("tls bench server panicked"))??;

        Ok(compute_bench_report(
            samples_us,
            fbytes,
            true,
            total_elapsed,
        ))
    }
}

fn compute_bench_report(
    mut samples_us: Vec<f64>,
    frame_bytes: usize,
    tls_enabled: bool,
    total_elapsed: Duration,
) -> LoopbackBenchReport {
    samples_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = samples_us.len();
    let pct = |p: f64| -> f64 {
        if n == 0 {
            return 0.0;
        }
        let idx = ((n as f64 - 1.0) * p).round() as usize;
        samples_us[idx.min(n - 1)]
    };
    let total_bytes = (n as u64).saturating_mul((frame_bytes + 20) as u64);
    let secs = total_elapsed.as_secs_f64().max(1e-9);
    LoopbackBenchReport {
        iterations: n,
        payload_bytes_per_iter: frame_bytes,
        total_bytes_transferred: total_bytes,
        tls_enabled,
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        total_elapsed_ms: secs * 1_000.0,
        bytes_per_sec: (total_bytes as f64) / secs,
    }
}

fn build_tls_server_config(tls: &TlsServer) -> Result<Arc<rustls::ServerConfig>, Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cert_rd = Cursor::new(&tls.cert_pem);
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls_pemfile::certs(&mut cert_rd)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Error::io(format!("tls server cert parse: {e}")))?;
    if certs.is_empty() {
        return Err(Error::io("tls server cert_pem contains no certificates"));
    }
    let mut key_rd = Cursor::new(&tls.key_pem);
    let key = rustls_pemfile::private_key(&mut key_rd)
        .map_err(|e| Error::io(format!("tls server key parse: {e}")))?
        .ok_or_else(|| Error::io("tls server key_pem contains no private key"))?;
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::io(format!("tls server versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| Error::io(format!("tls server cert/key bind: {e}")))?;
    Ok(Arc::new(cfg))
}

fn build_tls_client_config(tls: &TlsClient) -> Result<Arc<rustls::ClientConfig>, Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    match tls {
        TlsClient::CaPem(ca_pem) => {
            let mut roots = rustls::RootCertStore::empty();
            let mut rd = Cursor::new(ca_pem);
            for cert in rustls_pemfile::certs(&mut rd) {
                let cert = cert.map_err(|e| Error::io(format!("tls client ca parse: {e}")))?;
                roots
                    .add(cert)
                    .map_err(|e| Error::io(format!("tls client root add: {e}")))?;
            }
            let cfg = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| Error::io(format!("tls client versions: {e}")))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(cfg))
        }
        TlsClient::Off | TlsClient::Insecure => Err(Error::check(
            "LoopbackReplicationBench::run_tls requires TlsClient::CaPem",
        )),
    }
}

// ============================================================================
// LIN-1437: FollowerChaosScenario (Deterministic Multi-Fault Convergence Harness)
// ============================================================================

/// Execution report produced by [`FollowerChaosScenario::run`] (`LIN-1437`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FollowerChaosReport {
    pub steps_executed: usize,
    pub primary_final_gen: u64,
    pub follower_final_gen: u64,
    pub token_rotations_survived: u64,
    pub grace_token_accepts: u64,
    pub codec_switches: u64,
    pub incompressible_bypasses: u64,
    pub dropped_frames_recovered: u64,
    pub backup_resumes_completed: u64,
    pub replay_frames_rejected: u64,
    pub primary_checkpoints_recovered: u64,
    pub exact_converged: bool,
}

/// Deterministic seeded multi-fault follower replication chaos harness (`LIN-1437`).
/// Interleaves overlapping bearer token rotations, compressed/raw frame codec switches,
/// dropped frames & truncated backup streams, duplicate replay attacks, and primary WAL
/// checkpoints, then asserts exact row-by-row follower convergence with the primary!
#[derive(Debug, Clone)]
pub struct FollowerChaosScenario {
    pub seed: u64,
    pub total_steps: usize,
}

impl FollowerChaosScenario {
    pub fn new(seed: u64, total_steps: usize) -> Self {
        Self {
            seed,
            total_steps: total_steps.max(4),
        }
    }

    pub fn run(&self, work_dir: impl AsRef<Path>) -> Result<FollowerChaosReport, Error> {
        let root = work_dir.as_ref();
        let primary_dir = root.join("chaos_primary");
        let follower_dir = root.join("chaos_follower");
        let bkp_src_path = root.join("chaos_primary.bkp");
        let bkp_dst_path = root.join("chaos_follower_streamed.bkp");
        let _ = std::fs::remove_dir_all(&primary_dir);
        let _ = std::fs::remove_dir_all(&follower_dir);
        let _ = std::fs::remove_file(&bkp_src_path);
        let _ = std::fs::remove_file(&bkp_dst_path);

        let mut primary = Db::open(&primary_dir)?;
        primary.execute(r#"col items { id: text, seq: i64, blob: text }"#)?;
        primary.export_backup(&bkp_src_path)?;
        let mut follower = Db::bootstrap_follower(&bkp_src_path, &follower_dir)?;

        let mut report = FollowerChaosReport::default();
        let mut now_ms: i64 = 1_700_000_000_000;

        let ring = TokenRotationRing::new(b"tok-gen-0")?;
        let mut auth = ScopedTokenAuth::new();
        auth.register_principal(
            "follower-1",
            ring,
            ReplicationScope::PULL_WAL
                | ReplicationScope::STREAM_BACKUP
                | ReplicationScope::BOOTSTRAP
                | ReplicationScope::STATUS,
        );
        let mut follower_cached_token = b"tok-gen-0".to_vec();
        let mut active_primary_token = b"tok-gen-0".to_vec();

        let mut replay_guard = ReplayNonceGuard::new(30_000, 256);
        let negotiator = TransportCompressionNegotiator::new(24);
        let compiled_codecs = TransportCompressionCodec::compiled_capabilities();
        let mut cur_codec_idx = 0usize;
        let mut wire_seq: u64 = 1;

        let mut prng = self.seed ^ 0x9e37_79b9_7f4a_7c15;
        let mut next_rand = || -> u64 {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            prng
        };

        for step in 0..self.total_steps {
            now_ms += 100;
            report.steps_executed += 1;

            // 1. Mutate primary: mix highly compressible repetitive payloads and high-entropy payloads!
            let r = next_rand();
            let blob = if step % 3 == 0 {
                // High-entropy hex string (triggers incompressible bypass on small frames)
                format!("{:016x}{:016x}", r, next_rand())
            } else {
                // Highly compressible repetitive payload
                "aaaaaaaaaaaa_replica_sync_payload_".repeat(6)
            };
            primary.execute(&format!(
                r#"insert items {{ id: "k-{step}", seq: {step}, blob: "{blob}" }}"#
            ))?;
            if step % 5 == 4 && step > 0 {
                let target = step / 2;
                primary.execute(&format!(
                    r#"update items[id == "k-{target}"] cas each {{ seq: {} }}"#,
                    step * 10
                ))?;
            }

            // 2. Fault A: Rotate bearer token on primary while follower still holds previous token (grace overlap),
            //    and occasionally advance past grace deadline to verify follower refreshes token on rejection!
            if step % 4 == 1 {
                let new_tok = format!("tok-gen-{step}").into_bytes();
                auth.principal_ring_mut("follower-1")
                    .unwrap()
                    .rotate(&new_tok, now_ms, 500)?;
                active_primary_token = new_tok;
                report.token_rotations_survived += 1;
            }
            if step % 8 == 6 {
                // Jump clock past 500ms grace window so stale cached token is rejected once, then refreshed!
                now_ms += 700;
            }

            // Authenticate follower's PULL_WAL verb (refreshing token if grace expired).
            match auth.authorize(&follower_cached_token, ReplicationVerb::PullWal, now_ms) {
                Ok((_, TokenMatchSlot::PreviousGrace)) => {
                    report.grace_token_accepts += 1;
                    follower_cached_token = active_primary_token.clone();
                }
                Ok((_, TokenMatchSlot::Active)) => {}
                Err(_) => {
                    // Follower refreshes to new rotated secret and retries cleanly.
                    follower_cached_token = active_primary_token.clone();
                    auth.authorize(&follower_cached_token, ReplicationVerb::PullWal, now_ms)?;
                }
            }

            // 3. Fault B: Primary checkpoint compaction mid-stream (wiping WAL tail so follower must
            //    re-bootstrap via chunked `StreamedBackupTransfer` with mid-stream chunk drop + resume!).
            if step > 0 && step % 9 == 0 {
                // Do one more write before checkpoint so follower is behind compacted snapshot!
                primary.execute(&format!(
                    r#"insert items {{ id: "ckpt-{step}", seq: {step}, blob: "post-ckpt" }}"#
                ))?;
                primary.checkpoint()?;

                auth.authorize(
                    &follower_cached_token,
                    ReplicationVerb::StreamBackup,
                    now_ms,
                )?;
                primary.export_backup(&bkp_src_path)?;
                let raw_bkp = std::fs::read(&bkp_src_path)
                    .map_err(|e| Error::io(format!("read bkp: {e}")))?;

                let streamer = StreamedBackupTransfer::new(512);
                let mut full_wire = Vec::new();
                streamer.send_from_offset(&mut Cursor::new(&raw_bkp), 0, &mut full_wire)?;

                // Inject mid-transfer network truncation after ~half the wire bytes!
                let cut = (full_wire.len() / 2).max(22);
                let mut partial_dst = Cursor::new(Vec::<u8>::new());
                let first_attempt = streamer.receive_and_verify(
                    &mut Cursor::new(&full_wire[..cut]),
                    &mut partial_dst,
                    0,
                );
                assert!(first_attempt.is_err(), "truncated backup stream must error");
                report.dropped_frames_recovered += 1;

                // Resume from exact verified byte offset already written into `partial_dst`!
                let resume_off = partial_dst.get_ref().len() as u64;
                let mut tail_wire = Vec::new();
                streamer.send_from_offset(
                    &mut Cursor::new(&raw_bkp),
                    resume_off,
                    &mut tail_wire,
                )?;
                streamer.receive_and_verify(
                    &mut Cursor::new(&tail_wire),
                    &mut partial_dst,
                    resume_off,
                )?;
                report.backup_resumes_completed += 1;

                std::fs::write(&bkp_dst_path, partial_dst.into_inner())
                    .map_err(|e| Error::io(format!("write resumed bkp: {e}")))?;
                drop(follower);
                follower = Db::bootstrap_follower(&bkp_dst_path, &follower_dir)?;
                report.primary_checkpoints_recovered += 1;
                continue;
            }

            // 4. Normal incremental WAL shipping with Fault C (codec switching), Fault D (dropped WAL frame),
            //    and Fault E (duplicate replay frame injection)!
            let next_codec = compiled_codecs[(cur_codec_idx + 1) % compiled_codecs.len()];
            if next_codec != compiled_codecs[cur_codec_idx] {
                report.codec_switches += 1;
            }
            cur_codec_idx = (cur_codec_idx + 1) % compiled_codecs.len();
            let chosen_codec = compiled_codecs[cur_codec_idx];

            let wal_bytes = primary.export_wal_since(follower.store.r#gen)?;
            let encoded = negotiator.encode_frame(chosen_codec, &wal_bytes)?;
            if encoded.bypassed_incompressible {
                report.incompressible_bypasses += 1;
            }
            let wire_packet = encoded.to_bytes();

            // Fault D: Simulated dropped/corrupted packet in transit -> follower detects & retries!
            if step % 5 == 2 {
                let mut corrupted = wire_packet.clone();
                let last = corrupted.len() - 1;
                corrupted[last] ^= 0xff;
                let bad_frame = NegotiatedWireFrame::from_bytes(&corrupted)?;
                assert!(negotiator.decode_frame(&bad_frame).is_err());
                report.dropped_frames_recovered += 1;
            }

            // Valid delivery + ReplayNonceGuard check.
            let mut nonce = [0u8; 16];
            nonce[..8].copy_from_slice(&wire_seq.to_le_bytes());
            nonce[8..16].copy_from_slice(&(step as u64).to_le_bytes());
            replay_guard.check_and_record("primary-1", now_ms, wire_seq, nonce, now_ms)?;

            // Fault E: Network duplicates the exact same frame -> ReplayNonceGuard MUST block it!
            if step % 3 == 1 {
                let dup_res =
                    replay_guard.check_and_record("primary-1", now_ms, wire_seq, nonce, now_ms);
                assert!(
                    dup_res.is_err(),
                    "ReplayNonceGuard must reject duplicate frame"
                );
                report.replay_frames_rejected += 1;
            }
            wire_seq += 1;

            let decoded_frame = NegotiatedWireFrame::from_bytes(&wire_packet)?;
            let decoded_wal = negotiator.decode_frame(&decoded_frame)?;
            follower.apply_wal(&decoded_wal)?;
        }

        // Final catch-up sync if any WAL tail remains.
        if follower.store.r#gen < primary.store.r#gen {
            let tail = primary.export_wal_since(follower.store.r#gen)?;
            follower.apply_wal(&tail)?;
        }

        report.primary_final_gen = primary.store.r#gen;
        report.follower_final_gen = follower.store.r#gen;
        let mut primary_rows = primary.run("items")?.into_rows();
        let mut follower_rows = follower.run("items")?.into_rows();
        primary_rows.sort_by(|a, b| {
            a.get("id")
                .and_then(crate::store::Cell::text)
                .cmp(&b.get("id").and_then(crate::store::Cell::text))
        });
        follower_rows.sort_by(|a, b| {
            a.get("id")
                .and_then(crate::store::Cell::text)
                .cmp(&b.get("id").and_then(crate::store::Cell::text))
        });
        report.exact_converged =
            report.primary_final_gen == report.follower_final_gen && primary_rows == follower_rows;

        Ok(report)
    }
}
