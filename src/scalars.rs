//! Extended typed scalars (`Decimal128`, `BinaryPayload`, `DurationVal`, `UuidVal`),
//! bounded sharded generational field-name interning (`FieldInterner`), stable typed
//! `FieldId` slot tables (`TypedFieldTable`), and sidecar per-row version metadata
//! (`RowVersionMeta` / `RowVersionTable`) (`D08`: `LIN-0305`..`LIN-0309`, `LIN-0311`, `LIN-0312`).
//!
//! All extended scalar types round-trip losslessly through [`Cell`] (`ToCell` / `FromCell`)
//! without adding enum variants or growing `size_of::<Cell>()` past **24 bytes**.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rustc_hash::{FxHashMap, FxHasher};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::catalog::{Catalog, Type};
use crate::error::{Error, ErrorCode};
use crate::row::{FromCell, ToCell};
use crate::store::{Cell, InlineStr, Row, RowShape};

// Hard invariant (`D08`): `size_of::<Cell>()` MUST remain 24 bytes!
const _: () = assert!(std::mem::size_of::<Cell>() == 24);

// ============================================================================
// 1. LIN-0305 — Decimal128 (Fixed-Scale 128-bit Decimal)
// ============================================================================

/// Fixed-scale 128-bit exact decimal scalar (`mantissa * 10^-scale`, `scale` in `0..=38`) (`LIN-0305`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Decimal128 {
    mantissa: i128,
    scale: u8,
}

const POW10_U128: [u128; 39] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
    100_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000_000_000,
];

/// Exact unsigned 256-bit integer `[hi, lo]` (`(hi << 128) | lo`) for overflow-free
/// scale-38 normalization and order-preserving sortable key encoding.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct U256 {
    hi: u128,
    lo: u128,
}

impl U256 {
    const ZERO: Self = Self { hi: 0, lo: 0 };

    #[inline]
    fn mul_u128(a: u128, b: u128) -> Self {
        let a_lo = a & 0xFFFF_FFFF_FFFF_FFFF;
        let a_hi = a >> 64;
        let b_lo = b & 0xFFFF_FFFF_FFFF_FFFF;
        let b_hi = b >> 64;

        let p0 = a_lo * b_lo;
        let p1 = a_lo * b_hi;
        let p2 = a_hi * b_lo;
        let p3 = a_hi * b_hi;

        let mid1 = (p0 >> 64) + (p1 & 0xFFFF_FFFF_FFFF_FFFF) + (p2 & 0xFFFF_FFFF_FFFF_FFFF);
        let lo = (p0 & 0xFFFF_FFFF_FFFF_FFFF) | (mid1 << 64);
        let hi = p3 + (p1 >> 64) + (p2 >> 64) + (mid1 >> 64);
        Self { hi, lo }
    }

    #[inline]
    fn neg_twos_complement(self) -> Self {
        let inv_lo = !self.lo;
        let inv_hi = !self.hi;
        let (lo, carry) = inv_lo.overflowing_add(1);
        let hi = inv_hi.wrapping_add(u128::from(carry));
        Self { hi, lo }
    }

    #[inline]
    fn div_rem_u32(self, d: u32) -> (Self, u32) {
        let div = u128::from(d);
        let words = [
            (self.hi >> 96) as u32,
            (self.hi >> 64) as u32,
            (self.hi >> 32) as u32,
            self.hi as u32,
            (self.lo >> 96) as u32,
            (self.lo >> 64) as u32,
            (self.lo >> 32) as u32,
            self.lo as u32,
        ];
        let mut q = [0u32; 8];
        let mut rem = 0u128;
        for i in 0..8 {
            let cur = (rem << 32) | u128::from(words[i]);
            q[i] = (cur / div) as u32;
            rem = cur % div;
        }
        let hi = (u128::from(q[0]) << 96)
            | (u128::from(q[1]) << 64)
            | (u128::from(q[2]) << 32)
            | u128::from(q[3]);
        let lo = (u128::from(q[4]) << 96)
            | (u128::from(q[5]) << 64)
            | (u128::from(q[6]) << 32)
            | u128::from(q[7]);
        (Self { hi, lo }, rem as u32)
    }
}

impl Decimal128 {
    /// Maximum supported fractional scale (`10^-38`).
    pub const MAX_SCALE: u8 = 38;

    /// Zero decimal at scale `0`.
    pub const ZERO: Self = Self {
        mantissa: 0,
        scale: 0,
    };

    /// Construct a `Decimal128`, validating `scale <= 38`.
    #[inline]
    pub fn new(mantissa: i128, scale: u8) -> Result<Self, Error> {
        if scale > Self::MAX_SCALE {
            return Err(Error::runtime(format!(
                "decimal scale {scale} exceeds maximum supported scale {}",
                Self::MAX_SCALE
            ))
            .with_code(ErrorCode::CheckType));
        }
        Ok(Self { mantissa, scale })
    }

    /// Construct an integer decimal (`scale = 0`).
    #[inline]
    pub const fn from_i64(value: i64) -> Self {
        Self {
            mantissa: value as i128,
            scale: 0,
        }
    }

    #[inline]
    pub const fn mantissa(&self) -> i128 {
        self.mantissa
    }

    #[inline]
    pub const fn scale(&self) -> u8 {
        self.scale
    }

    #[inline]
    pub const fn is_zero(&self) -> bool {
        self.mantissa == 0
    }

    #[inline]
    pub const fn is_negative(&self) -> bool {
        self.mantissa < 0
    }

    /// Exact representation equality (`mantissa` and `scale` both match).
    #[inline]
    pub const fn exact_eq(&self, other: &Self) -> bool {
        self.mantissa == other.mantissa && self.scale == other.scale
    }

    /// Strip trailing fractional zeros (`12.3400` -> `12.34`, `0.00` -> `0`).
    #[inline]
    pub const fn normalize(self) -> Self {
        if self.mantissa == 0 {
            return Self::ZERO;
        }
        let mut m = self.mantissa;
        let mut s = self.scale;
        while s > 0 && m % 10 == 0 {
            m /= 10;
            s -= 1;
        }
        Self {
            mantissa: m,
            scale: s,
        }
    }

    /// Parse an exact decimal string (`"1234.56"`, `"-0.005"`, `"+42"`).
    pub fn parse(src: &str) -> Result<Self, Error> {
        let s = src.trim();
        let s = s.strip_prefix("dec:").unwrap_or(s);
        if s.is_empty() {
            return Err(
                Error::runtime("cannot parse empty string as Decimal128")
                    .with_code(ErrorCode::CheckType),
            );
        }
        let (neg, body) = if let Some(rest) = s.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = s.strip_prefix('+') {
            (false, rest)
        } else {
            (false, s)
        };
        if body.is_empty() {
            return Err(
                Error::runtime(format!("invalid decimal literal {src:?}"))
                    .with_code(ErrorCode::CheckType),
            );
        }

        let (int_part, frac_part) = match body.split_once('.') {
            Some((a, b)) => {
                if b.contains('.') {
                    return Err(Error::runtime(format!(
                        "invalid decimal literal {src:?}: multiple decimal points"
                    ))
                    .with_code(ErrorCode::CheckType));
                }
                (a, b)
            }
            None => (body, ""),
        };

        if int_part.is_empty() && frac_part.is_empty() {
            return Err(
                Error::runtime(format!("invalid decimal literal {src:?}"))
                    .with_code(ErrorCode::CheckType),
            );
        }
        if frac_part.len() > Self::MAX_SCALE as usize {
            return Err(Error::runtime(format!(
                "decimal fractional digits ({}) exceed maximum scale {}",
                frac_part.len(),
                Self::MAX_SCALE
            ))
            .with_code(ErrorCode::CheckType));
        }

        let mut acc: u128 = 0;
        for b in int_part.bytes().chain(frac_part.bytes()) {
            if !b.is_ascii_digit() {
                return Err(
                    Error::runtime(format!("invalid character in decimal literal {src:?}"))
                        .with_code(ErrorCode::CheckType),
                );
            }
            let digit = u128::from(b - b'0');
            acc = acc
                .checked_mul(10)
                .and_then(|v| v.checked_add(digit))
                .ok_or_else(|| {
                    Error::runtime(format!("decimal literal {src:?} overflows 128-bit mantissa"))
                        .with_code(ErrorCode::CheckType)
                })?;
        }

        let scale = frac_part.len() as u8;
        let mantissa = if acc == 0 {
            0i128
        } else if neg {
            const ABS_I128_MIN: u128 = 1u128 << 127;
            if acc > ABS_I128_MIN {
                return Err(Error::runtime(format!(
                    "decimal literal {src:?} overflows i128::MIN"
                ))
                .with_code(ErrorCode::CheckType));
            } else if acc == ABS_I128_MIN {
                i128::MIN
            } else {
                -(acc as i128)
            }
        } else {
            if acc > i128::MAX as u128 {
                return Err(Error::runtime(format!(
                    "decimal literal {src:?} overflows i128::MAX"
                ))
                .with_code(ErrorCode::CheckType));
            }
            acc as i128
        };

        Ok(Self { mantissa, scale })
    }

    /// Rescale without loss of precision (`None` if `target_scale > 38`, overflows `i128`,
    /// or down-scaling would discard non-zero fractional digits).
    pub fn checked_rescale(self, target_scale: u8) -> Option<Self> {
        if target_scale > Self::MAX_SCALE {
            return None;
        }
        if target_scale == self.scale {
            return Some(self);
        }
        if target_scale > self.scale {
            let diff = (target_scale - self.scale) as usize;
            let factor = i128::try_from(POW10_U128[diff]).ok()?;
            let m = self.mantissa.checked_mul(factor)?;
            Some(Self {
                mantissa: m,
                scale: target_scale,
            })
        } else {
            let diff = (self.scale - target_scale) as usize;
            let factor = i128::try_from(POW10_U128[diff]).ok()?;
            if self.mantissa % factor != 0 {
                return None;
            }
            Some(Self {
                mantissa: self.mantissa / factor,
                scale: target_scale,
            })
        }
    }

    /// Rescale with structured `Error` on overflow or inexact rounding.
    pub fn rescale(self, target_scale: u8) -> Result<Self, Error> {
        self.checked_rescale(target_scale).ok_or_else(|| {
            Error::runtime(format!(
                "cannot losslessly rescale decimal {self} to scale {target_scale}"
            ))
            .with_code(ErrorCode::CheckType)
        })
    }

    /// Checked exact decimal addition (aligning to `max(self.scale, rhs.scale)`).
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let target = self.scale.max(rhs.scale);
        let a = self.checked_rescale(target)?;
        let b = rhs.checked_rescale(target)?;
        let sum = a.mantissa.checked_add(b.mantissa)?;
        Some(Self {
            mantissa: sum,
            scale: target,
        })
    }

    /// Checked exact decimal subtraction (aligning to `max(self.scale, rhs.scale)`).
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let target = self.scale.max(rhs.scale);
        let a = self.checked_rescale(target)?;
        let b = rhs.checked_rescale(target)?;
        let diff = a.mantissa.checked_sub(b.mantissa)?;
        Some(Self {
            mantissa: diff,
            scale: target,
        })
    }

    /// Checked exact decimal multiplication. If `self.scale + rhs.scale > 38`, strips exact
    /// trailing zero factors when possible without precision loss.
    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        if self.mantissa == 0 || rhs.mantissa == 0 {
            let scale = (self.scale.saturating_add(rhs.scale)).min(Self::MAX_SCALE);
            return Some(Self { mantissa: 0, scale });
        }
        let neg = (self.mantissa < 0) ^ (rhs.mantissa < 0);
        let mut prod = U256::mul_u128(self.mantissa.unsigned_abs(), rhs.mantissa.unsigned_abs());
        let mut total_scale = u16::from(self.scale) + u16::from(rhs.scale);

        while total_scale > u16::from(Self::MAX_SCALE) {
            let (q, rem) = prod.div_rem_u32(10);
            if rem != 0 {
                return None;
            }
            prod = q;
            total_scale -= 1;
        }
        while prod.hi != 0 && total_scale > 0 {
            let (q, rem) = prod.div_rem_u32(10);
            if rem != 0 {
                return None;
            }
            prod = q;
            total_scale -= 1;
        }
        if prod.hi != 0 {
            return None;
        }
        let mantissa = if neg {
            const ABS_I128_MIN: u128 = 1u128 << 127;
            if prod.lo > ABS_I128_MIN {
                return None;
            } else if prod.lo == ABS_I128_MIN {
                i128::MIN
            } else {
                -(prod.lo as i128)
            }
        } else {
            if prod.lo > i128::MAX as u128 {
                return None;
            }
            prod.lo as i128
        };
        Some(Self {
            mantissa,
            scale: total_scale as u8,
        })
    }

    pub fn add(self, rhs: Self) -> Result<Self, Error> {
        self.checked_add(rhs).ok_or_else(|| {
            Error::runtime(format!("decimal addition overflow: {self} + {rhs}"))
                .with_code(ErrorCode::Runtime)
        })
    }

    pub fn sub(self, rhs: Self) -> Result<Self, Error> {
        self.checked_sub(rhs).ok_or_else(|| {
            Error::runtime(format!("decimal subtraction overflow: {self} - {rhs}"))
                .with_code(ErrorCode::Runtime)
        })
    }

    pub fn mul(self, rhs: Self) -> Result<Self, Error> {
        self.checked_mul(rhs).ok_or_else(|| {
            Error::runtime(format!("decimal multiplication overflow: {self} * {rhs}"))
                .with_code(ErrorCode::Runtime)
        })
    }

    #[inline]
    fn scaled_38_mag(&self) -> (bool, U256) {
        if self.mantissa == 0 {
            return (false, U256::ZERO);
        }
        let neg = self.mantissa < 0;
        let abs = self.mantissa.unsigned_abs();
        let factor = POW10_U128[(Self::MAX_SCALE - self.scale) as usize];
        (neg, U256::mul_u128(abs, factor))
    }

    /// Canonical 32-byte big-endian order-preserving key encoding (`LIN-0305`).
    ///
    /// Normalizes any `(mantissa, scale)` to exact signed 256-bit `mantissa * 10^(38 - scale)`
    /// with flipped sign bit so `memcmp(a.encode_sortable_key(), b.encode_sortable_key())`
    /// matches `a.cmp(&b)` across all negative, zero, and positive decimals.
    pub fn encode_sortable_key(&self) -> [u8; 32] {
        let (neg, mag) = self.scaled_38_mag();
        let signed = if neg { mag.neg_twos_complement() } else { mag };
        let biased_hi = signed.hi ^ (1u128 << 127);
        let mut out = [0u8; 32];
        out[..16].copy_from_slice(&biased_hi.to_be_bytes());
        out[16..].copy_from_slice(&signed.lo.to_be_bytes());
        out
    }

    /// Decode a 32-byte key produced by [`Self::encode_sortable_key`] into a normalized `Decimal128`.
    pub fn decode_sortable_key(key: &[u8; 32]) -> Result<Self, Error> {
        let mut hi_bytes = [0u8; 16];
        let mut lo_bytes = [0u8; 16];
        hi_bytes.copy_from_slice(&key[..16]);
        lo_bytes.copy_from_slice(&key[16..]);
        let signed_hi = u128::from_be_bytes(hi_bytes) ^ (1u128 << 127);
        let signed_lo = u128::from_be_bytes(lo_bytes);
        let neg = (signed_hi >> 127) != 0;
        let raw = U256 {
            hi: signed_hi,
            lo: signed_lo,
        };
        let mut mag = if neg { raw.neg_twos_complement() } else { raw };
        if mag == U256::ZERO {
            return Ok(Self::ZERO);
        }
        let mut scale = Self::MAX_SCALE;
        while scale > 0 {
            let (q, rem) = mag.div_rem_u32(10);
            if rem != 0 {
                break;
            }
            mag = q;
            scale -= 1;
        }
        if mag.hi != 0 {
            return Err(
                Error::corrupt("corrupt Decimal128 sortable key: magnitude exceeds i128")
                    .with_code(ErrorCode::CorruptData),
            );
        }
        let mantissa = if neg {
            const ABS_I128_MIN: u128 = 1u128 << 127;
            if mag.lo > ABS_I128_MIN {
                return Err(Error::corrupt("corrupt Decimal128 sortable key"));
            } else if mag.lo == ABS_I128_MIN {
                i128::MIN
            } else {
                -(mag.lo as i128)
            }
        } else {
            if mag.lo > i128::MAX as u128 {
                return Err(Error::corrupt("corrupt Decimal128 sortable key"));
            }
            mag.lo as i128
        };
        Ok(Self { mantissa, scale })
    }

    /// Format into a stack buffer `[u8; 48]` without heap allocation.
    fn format_stack(&self, buf: &mut [u8; 48]) -> usize {
        let neg = self.mantissa < 0;
        let mut abs = self.mantissa.unsigned_abs();
        let mut digits = [0u8; 40];
        let mut dlen = 0usize;
        if abs == 0 {
            digits[0] = b'0';
            dlen = 1;
        } else {
            while abs > 0 {
                digits[dlen] = b'0' + (abs % 10) as u8;
                abs /= 10;
                dlen += 1;
            }
            digits[..dlen].reverse();
        }

        let mut pos = 0usize;
        if neg {
            buf[pos] = b'-';
            pos += 1;
        }
        let scale = self.scale as usize;
        if scale == 0 {
            buf[pos..pos + dlen].copy_from_slice(&digits[..dlen]);
            pos += dlen;
        } else if dlen <= scale {
            buf[pos] = b'0';
            buf[pos + 1] = b'.';
            pos += 2;
            let zeros = scale - dlen;
            for _ in 0..zeros {
                buf[pos] = b'0';
                pos += 1;
            }
            buf[pos..pos + dlen].copy_from_slice(&digits[..dlen]);
            pos += dlen;
        } else {
            let int_len = dlen - scale;
            buf[pos..pos + int_len].copy_from_slice(&digits[..int_len]);
            pos += int_len;
            buf[pos] = b'.';
            pos += 1;
            buf[pos..pos + scale].copy_from_slice(&digits[int_len..dlen]);
            pos += scale;
        }
        pos
    }
}

impl PartialEq for Decimal128 {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let a = self.normalize();
        let b = other.normalize();
        a.mantissa == b.mantissa && a.scale == b.scale
    }
}

impl Eq for Decimal128 {}

impl Hash for Decimal128 {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let norm = self.normalize();
        norm.mantissa.hash(state);
        norm.scale.hash(state);
    }
}

impl Ord for Decimal128 {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        if self.scale == other.scale {
            return self.mantissa.cmp(&other.mantissa);
        }
        let (neg_a, mag_a) = self.scaled_38_mag();
        let (neg_b, mag_b) = other.scaled_38_mag();
        match (neg_a, neg_b) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => mag_a.cmp(&mag_b),
            (true, true) => mag_b.cmp(&mag_a),
        }
    }
}

impl PartialOrd for Decimal128 {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Decimal128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 48];
        let len = self.format_stack(&mut buf);
        // SAFETY: `format_stack` writes only ASCII digits, `-`, and `.`.
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        f.write_str(s)
    }
}

impl FromStr for Decimal128 {
    type Err = Error;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl ToCell for Decimal128 {
    #[inline]
    fn to_cell(&self) -> Cell {
        let mut buf = [0u8; 48];
        let len = self.format_stack(&mut buf);
        // SAFETY: `format_stack` writes valid ASCII UTF-8.
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        Cell::from_text(s)
    }
}

impl FromCell for Decimal128 {
    #[inline]
    fn from_cell(cell: &Cell) -> Result<Self, Error> {
        match cell {
            Cell::Text(s) => Self::parse(s.as_ref()),
            Cell::SmallText(s) => Self::parse(s.as_str()),
            Cell::Int(n) => Ok(Self::from_i64(*n)),
            Cell::Null => Err(Error::runtime("expected decimal, got null")),
            other => Err(Error::runtime(format!("expected decimal, got {other:?}"))),
        }
    }
}

// ============================================================================
// 2. LIN-0306 — BinaryPayload (Explicit Bounded Binary Byte Payload)
// ============================================================================

/// Default maximum byte size for a [`BinaryPayload`] (`16 MiB`).
pub const DEFAULT_MAX_BINARY_BYTES: usize = 16 * 1024 * 1024;

/// Explicit reference-counted binary byte payload (`Arc<[u8]>`) with bounded size validation,
/// canonical hex/base64 codecs, byte-slice ordering, and lossless `Cell` roundtrip (`LIN-0306`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BinaryPayload(Arc<[u8]>);

const B64_ENCODE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

impl BinaryPayload {
    /// Empty zero-length binary payload.
    pub fn empty() -> Self {
        Self(Arc::from(&[][..]))
    }

    /// Construct a `BinaryPayload` enforcing [`DEFAULT_MAX_BINARY_BYTES`].
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Result<Self, Error> {
        let arc = bytes.into();
        if arc.len() > DEFAULT_MAX_BINARY_BYTES {
            return Err(Error::resource_limit(format!(
                "binary payload length {} exceeds maximum {} bytes",
                arc.len(),
                DEFAULT_MAX_BINARY_BYTES
            )));
        }
        Ok(Self(arc))
    }

    /// Construct from a byte slice enforcing [`DEFAULT_MAX_BINARY_BYTES`].
    pub fn from_slice(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_bytes_bounded(bytes, DEFAULT_MAX_BINARY_BYTES)
    }

    /// Construct from bytes enforcing a caller-specified `max_bytes` ceiling.
    pub fn from_bytes_bounded(bytes: impl AsRef<[u8]>, max_bytes: usize) -> Result<Self, Error> {
        let slice = bytes.as_ref();
        if slice.len() > max_bytes {
            return Err(Error::resource_limit(format!(
                "binary payload length {} exceeds maximum {max_bytes} bytes",
                slice.len()
            )));
        }
        Ok(Self(Arc::from(slice)))
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn into_arc(self) -> Arc<[u8]> {
        self.0
    }

    /// Canonical lowercase hexadecimal encoding.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = vec![0u8; self.0.len() * 2];
        for (i, &b) in self.0.iter().enumerate() {
            out[i * 2] = HEX[(b >> 4) as usize];
            out[i * 2 + 1] = HEX[(b & 0x0F) as usize];
        }
        // SAFETY: `HEX` contains ASCII bytes only.
        unsafe { String::from_utf8_unchecked(out) }
    }

    /// Decode hexadecimal string (with optional `"hex:"` or `"0x"` prefix).
    pub fn from_hex(hex: &str) -> Result<Self, Error> {
        Self::from_hex_bounded(hex, DEFAULT_MAX_BINARY_BYTES)
    }

    /// Decode hexadecimal string enforcing `max_bytes`.
    pub fn from_hex_bounded(hex: &str, max_bytes: usize) -> Result<Self, Error> {
        let s = hex.trim();
        let s = s
            .strip_prefix("hex:")
            .or_else(|| s.strip_prefix("0x"))
            .or_else(|| s.strip_prefix("0X"))
            .unwrap_or(s);
        if s.len() % 2 != 0 {
            return Err(
                Error::runtime("invalid hex binary payload: odd hex string length")
                    .with_code(ErrorCode::CheckType),
            );
        }
        let byte_len = s.len() / 2;
        if byte_len > max_bytes {
            return Err(Error::resource_limit(format!(
                "decoded hex payload length {byte_len} exceeds maximum {max_bytes} bytes"
            )));
        }
        let mut out = Vec::with_capacity(byte_len);
        let raw = s.as_bytes();
        for i in 0..byte_len {
            let hi = decode_hex_nibble(raw[i * 2]).ok_or_else(|| {
                Error::runtime(format!(
                    "invalid hex digit {:?} at byte {}",
                    raw[i * 2] as char,
                    i * 2
                ))
                .with_code(ErrorCode::CheckType)
            })?;
            let lo = decode_hex_nibble(raw[i * 2 + 1]).ok_or_else(|| {
                Error::runtime(format!(
                    "invalid hex digit {:?} at byte {}",
                    raw[i * 2 + 1] as char,
                    i * 2 + 1
                ))
                .with_code(ErrorCode::CheckType)
            })?;
            out.push((hi << 4) | lo);
        }
        Ok(Self(Arc::from(out)))
    }

    /// Canonical RFC 4648 standard Base64 encoding.
    pub fn to_base64(&self) -> String {
        let mut out = Vec::with_capacity(self.0.len().div_ceil(3) * 4);
        encode_base64_into(&self.0, &mut out);
        // SAFETY: `B64_ENCODE` and `=` are valid ASCII.
        unsafe { String::from_utf8_unchecked(out) }
    }

    /// Decode RFC 4648 standard Base64 string (with optional `"b64:"` prefix).
    pub fn from_base64(b64: &str) -> Result<Self, Error> {
        Self::from_base64_bounded(b64, DEFAULT_MAX_BINARY_BYTES)
    }

    /// Decode RFC 4648 standard Base64 string enforcing `max_bytes`.
    pub fn from_base64_bounded(b64: &str, max_bytes: usize) -> Result<Self, Error> {
        let s = b64.trim();
        let s = s.strip_prefix("b64:").unwrap_or(s);
        if s.is_empty() {
            return Ok(Self::empty());
        }
        let raw = s.as_bytes();
        if raw.len() % 4 != 0 {
            return Err(Error::runtime(
                "invalid base64 binary payload: length must be a multiple of 4",
            )
            .with_code(ErrorCode::CheckType));
        }
        let pad = if raw.ends_with(b"==") {
            2
        } else if raw.ends_with(b"=") {
            1
        } else {
            0
        };
        let out_len = (raw.len() / 4) * 3 - pad;
        if out_len > max_bytes {
            return Err(Error::resource_limit(format!(
                "decoded base64 payload length {out_len} exceeds maximum {max_bytes} bytes"
            )));
        }
        let mut out = Vec::with_capacity(out_len);
        let chunks = raw.len() / 4;
        for c in 0..chunks {
            let chunk = &raw[c * 4..c * 4 + 4];
            let is_last = c + 1 == chunks;
            let v0 = decode_b64_val(chunk[0]).ok_or_else(invalid_b64_err)?;
            let v1 = decode_b64_val(chunk[1]).ok_or_else(invalid_b64_err)?;
            if chunk[2] == b'=' {
                if !is_last || chunk[3] != b'=' || (v1 & 0x0F) != 0 {
                    return Err(invalid_b64_err());
                }
                out.push((v0 << 2) | (v1 >> 4));
            } else if chunk[3] == b'=' {
                if !is_last {
                    return Err(invalid_b64_err());
                }
                let v2 = decode_b64_val(chunk[2]).ok_or_else(invalid_b64_err)?;
                if (v2 & 0x03) != 0 {
                    return Err(invalid_b64_err());
                }
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            } else {
                let v2 = decode_b64_val(chunk[2]).ok_or_else(invalid_b64_err)?;
                let v3 = decode_b64_val(chunk[3]).ok_or_else(invalid_b64_err)?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
        }
        Ok(Self(Arc::from(out)))
    }
}

#[cold]
fn invalid_b64_err() -> Error {
    Error::runtime("invalid base64 binary payload").with_code(ErrorCode::CheckType)
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn decode_b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn encode_base64_into(src: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i + 3 <= src.len() {
        let n = (u32::from(src[i]) << 16) | (u32::from(src[i + 1]) << 8) | u32::from(src[i + 2]);
        out.push(B64_ENCODE[((n >> 18) & 0x3F) as usize]);
        out.push(B64_ENCODE[((n >> 12) & 0x3F) as usize]);
        out.push(B64_ENCODE[((n >> 6) & 0x3F) as usize]);
        out.push(B64_ENCODE[(n & 0x3F) as usize]);
        i += 3;
    }
    let rem = src.len() - i;
    if rem == 1 {
        let n = u32::from(src[i]) << 16;
        out.push(B64_ENCODE[((n >> 18) & 0x3F) as usize]);
        out.push(B64_ENCODE[((n >> 12) & 0x3F) as usize]);
        out.push(b'=');
        out.push(b'=');
    } else if rem == 2 {
        let n = (u32::from(src[i]) << 16) | (u32::from(src[i + 1]) << 8);
        out.push(B64_ENCODE[((n >> 18) & 0x3F) as usize]);
        out.push(B64_ENCODE[((n >> 12) & 0x3F) as usize]);
        out.push(B64_ENCODE[((n >> 6) & 0x3F) as usize]);
        out.push(b'=');
    }
}

impl fmt::Debug for BinaryPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BinaryPayload(0x{})", self.to_hex())
    }
}

impl fmt::Display for BinaryPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("0x")?;
        f.write_str(&self.to_hex())
    }
}

impl Deref for BinaryPayload {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<[u8]> for BinaryPayload {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq<[u8]> for BinaryPayload {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[u8]> for BinaryPayload {
    #[inline]
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_slice() == *other
    }
}

impl Serialize for BinaryPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("b64:{}", self.to_base64()))
    }
}

impl<'de> Deserialize<'de> for BinaryPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        if let Some(hex) = s.strip_prefix("hex:") {
            Self::from_hex(hex).map_err(serde::de::Error::custom)
        } else {
            Self::from_base64(&s).map_err(serde::de::Error::custom)
        }
    }
}

impl ToCell for BinaryPayload {
    fn to_cell(&self) -> Cell {
        let mut out = Vec::with_capacity(4 + self.0.len().div_ceil(3) * 4);
        out.extend_from_slice(b"b64:");
        encode_base64_into(&self.0, &mut out);
        // SAFETY: `"b64:"` + standard Base64 is pure ASCII.
        let s = unsafe { std::str::from_utf8_unchecked(&out) };
        Cell::from_text(s)
    }
}

impl FromCell for BinaryPayload {
    fn from_cell(cell: &Cell) -> Result<Self, Error> {
        let Some(s) = cell.text() else {
            return match cell {
                Cell::Null => Err(Error::runtime("expected binary payload, got null")),
                other => Err(Error::runtime(format!(
                    "expected binary payload, got {other:?}"
                ))),
            };
        };
        if let Some(b64) = s.strip_prefix("b64:") {
            Self::from_base64(b64)
        } else if let Some(hex) = s.strip_prefix("hex:").or_else(|| s.strip_prefix("0x")) {
            Self::from_hex(hex)
        } else {
            Err(Error::runtime(
                "expected canonical tagged binary payload (`b64:...` or `hex:...`)",
            )
            .with_code(ErrorCode::CheckType))
        }
    }
}

// ============================================================================
// 3. LIN-0307 — DurationVal (Signed Months + Nanoseconds Calendar Duration)
// ============================================================================

const NANOS_PER_US: i64 = 1_000;
const NANOS_PER_MS: i64 = 1_000_000;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_MIN: i64 = 60 * NANOS_PER_SEC;
const NANOS_PER_HOUR: i64 = 3_600 * NANOS_PER_SEC;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;
const MS_PER_DAY: i64 = 86_400_000;

/// Signed calendar months + signed nanosecond duration (`LIN-0307`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DurationVal {
    pub months: i32,
    pub nanos: i64,
}

impl DurationVal {
    pub const ZERO: Self = Self {
        months: 0,
        nanos: 0,
    };

    #[inline]
    pub const fn new(months: i32, nanos: i64) -> Self {
        Self { months, nanos }
    }

    #[inline]
    pub const fn from_months(months: i32) -> Self {
        Self { months, nanos: 0 }
    }

    #[inline]
    pub const fn from_nanos(nanos: i64) -> Self {
        Self { months: 0, nanos }
    }

    #[inline]
    pub fn from_micros(micros: i64) -> Option<Self> {
        micros.checked_mul(NANOS_PER_US).map(Self::from_nanos)
    }

    #[inline]
    pub fn from_millis(millis: i64) -> Option<Self> {
        millis.checked_mul(NANOS_PER_MS).map(Self::from_nanos)
    }

    #[inline]
    pub fn from_secs(secs: i64) -> Option<Self> {
        secs.checked_mul(NANOS_PER_SEC).map(Self::from_nanos)
    }

    #[inline]
    pub fn from_minutes(mins: i64) -> Option<Self> {
        mins.checked_mul(NANOS_PER_MIN).map(Self::from_nanos)
    }

    #[inline]
    pub fn from_hours(hours: i64) -> Option<Self> {
        hours.checked_mul(NANOS_PER_HOUR).map(Self::from_nanos)
    }

    #[inline]
    pub fn from_days(days: i64) -> Option<Self> {
        days.checked_mul(NANOS_PER_DAY).map(Self::from_nanos)
    }

    #[inline]
    pub const fn is_zero(&self) -> bool {
        self.months == 0 && self.nanos == 0
    }

    #[inline]
    pub const fn as_nanos_fixed(&self) -> Option<i64> {
        if self.months == 0 {
            Some(self.nanos)
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_micros_fixed(&self) -> Option<i64> {
        if self.months == 0 {
            Some(self.nanos / NANOS_PER_US)
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_millis_fixed(&self) -> Option<i64> {
        if self.months == 0 {
            Some(self.nanos / NANOS_PER_MS)
        } else {
            None
        }
    }

    #[inline]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            months: self.months.checked_add(rhs.months)?,
            nanos: self.nanos.checked_add(rhs.nanos)?,
        })
    }

    #[inline]
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            months: self.months.checked_sub(rhs.months)?,
            nanos: self.nanos.checked_sub(rhs.nanos)?,
        })
    }

    #[inline]
    pub fn checked_neg(self) -> Option<Self> {
        Some(Self {
            months: self.months.checked_neg()?,
            nanos: self.nanos.checked_neg()?,
        })
    }

    /// Add this duration to a UTC Unix timestamp in milliseconds (`Cell::Time(ms)`),
    /// applying proleptic Gregorian calendar month clamping before nanosecond offset.
    pub fn checked_add_timestamp_ms(&self, ts_ms: i64) -> Option<i64> {
        let base_ms = if self.months != 0 {
            add_calendar_months_utc_ms(ts_ms, self.months)?
        } else {
            ts_ms
        };
        let delta_ms = self.nanos / NANOS_PER_MS;
        base_ms.checked_add(delta_ms)
    }

    /// Subtract this duration from a UTC Unix timestamp in milliseconds (`Cell::Time(ms)`).
    pub fn checked_sub_from_timestamp_ms(&self, ts_ms: i64) -> Option<i64> {
        let neg = self.checked_neg()?;
        neg.checked_add_timestamp_ms(ts_ms)
    }

    /// Checked addition onto a [`Cell::Time`] value.
    pub fn add_to_time_cell(&self, cell: &Cell) -> Result<Cell, Error> {
        let ms = cell
            .as_time()
            .ok_or_else(|| Error::runtime(format!("expected Cell::Time, got {cell:?}")))?;
        let next = self.checked_add_timestamp_ms(ms).ok_or_else(|| {
            Error::runtime("timestamp + duration arithmetic overflow")
                .with_code(ErrorCode::Runtime)
        })?;
        Ok(Cell::Time(next))
    }

    /// Checked subtraction from a [`Cell::Time`] value.
    pub fn sub_from_time_cell(&self, cell: &Cell) -> Result<Cell, Error> {
        let ms = cell
            .as_time()
            .ok_or_else(|| Error::runtime(format!("expected Cell::Time, got {cell:?}")))?;
        let next = self.checked_sub_from_timestamp_ms(ms).ok_or_else(|| {
            Error::runtime("timestamp - duration arithmetic overflow")
                .with_code(ErrorCode::Runtime)
        })?;
        Ok(Cell::Time(next))
    }

    /// Parse ISO-8601 (`"P1Y2M3DT4H5M6.5S"`, `"-PT2H30M"`, `"P2W"`) or compound dialect
    /// (`"500ms"`, `"2h30m"`, `"7d"`, `"-150us"`, `"3mo"`) duration strings.
    pub fn parse(src: &str) -> Result<Self, Error> {
        let s = src.trim();
        if s.is_empty() {
            return Err(
                Error::runtime("cannot parse empty string as DurationVal")
                    .with_code(ErrorCode::CheckType),
            );
        }
        if s.starts_with('P')
            || s.starts_with("p")
            || s.starts_with("-P")
            || s.starts_with("+P")
            || s.starts_with("-p")
            || s.starts_with("+p")
        {
            parse_iso8601_duration(s)
        } else {
            parse_dialect_duration(s)
        }
    }
}

impl From<crate::ast::Duration> for DurationVal {
    fn from(d: crate::ast::Duration) -> Self {
        Self::from_millis(d.as_millis()).unwrap_or(Self::ZERO)
    }
}

impl Ord for DurationVal {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        let approx_a = i128::from(self.months) * (30 * i128::from(NANOS_PER_DAY))
            + i128::from(self.nanos);
        let approx_b = i128::from(other.months) * (30 * i128::from(NANOS_PER_DAY))
            + i128::from(other.nanos);
        approx_a
            .cmp(&approx_b)
            .then_with(|| self.months.cmp(&other.months))
            .then_with(|| self.nanos.cmp(&other.nanos))
    }
}

impl PartialOrd for DurationVal {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for DurationVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.months == 0 && self.nanos == 0 {
            return f.write_str("PT0S");
        }
        // When signs match (both <= 0 and at least one < 0), emit overall leading `-P...`.
        let overall_neg = self.months <= 0 && self.nanos <= 0 && (self.months < 0 || self.nanos < 0);
        if overall_neg {
            f.write_str("-")?;
        }
        f.write_str("P")?;

        if self.months != 0 {
            let m_abs = self.months.unsigned_abs();
            if !overall_neg && self.months < 0 {
                f.write_str("-")?;
            }
            let years = m_abs / 12;
            let rem_months = m_abs % 12;
            if years > 0 {
                write!(f, "{years}Y")?;
            }
            if rem_months > 0 {
                write!(f, "{rem_months}M")?;
            }
        }

        if self.nanos != 0 {
            f.write_str("T")?;
            let n_neg = !overall_neg && self.nanos < 0;
            let mut n_abs = self.nanos.unsigned_abs();
            if n_neg {
                let secs = n_abs / (NANOS_PER_SEC as u64);
                let sub = n_abs % (NANOS_PER_SEC as u64);
                f.write_str("-")?;
                fmt_iso_seconds_frac(f, secs, sub)?;
            } else {
                let hours = n_abs / (NANOS_PER_HOUR as u64);
                n_abs %= NANOS_PER_HOUR as u64;
                let mins = n_abs / (NANOS_PER_MIN as u64);
                n_abs %= NANOS_PER_MIN as u64;
                let secs = n_abs / (NANOS_PER_SEC as u64);
                let sub = n_abs % (NANOS_PER_SEC as u64);
                if hours > 0 {
                    write!(f, "{hours}H")?;
                }
                if mins > 0 {
                    write!(f, "{mins}M")?;
                }
                if secs > 0 || sub > 0 || (hours == 0 && mins == 0) {
                    fmt_iso_seconds_frac(f, secs, sub)?;
                }
            }
        }
        Ok(())
    }
}

fn fmt_iso_seconds_frac(f: &mut fmt::Formatter<'_>, secs: u64, sub_nanos: u64) -> fmt::Result {
    if sub_nanos == 0 {
        write!(f, "{secs}S")
    } else {
        let mut frac = format!("{sub_nanos:09}");
        while frac.ends_with('0') {
            frac.pop();
        }
        write!(f, "{secs}.{frac}S")
    }
}

impl FromStr for DurationVal {
    type Err = Error;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl ToCell for DurationVal {
    #[inline]
    fn to_cell(&self) -> Cell {
        Cell::from_text(self.to_string())
    }
}

impl FromCell for DurationVal {
    #[inline]
    fn from_cell(cell: &Cell) -> Result<Self, Error> {
        match cell {
            Cell::Text(s) => Self::parse(s.as_ref()),
            Cell::SmallText(s) => Self::parse(s.as_str()),
            Cell::Int(ms) => Self::from_millis(*ms).ok_or_else(|| {
                Error::runtime(format!("duration milliseconds {ms} overflows DurationVal"))
            }),
            Cell::Null => Err(Error::runtime("expected duration, got null")),
            other => Err(Error::runtime(format!("expected duration, got {other:?}"))),
        }
    }
}

fn parse_iso8601_duration(src: &str) -> Result<DurationVal, Error> {
    let (overall_sign, rest) = if let Some(r) = src.strip_prefix('-') {
        (-1i64, r)
    } else if let Some(r) = src.strip_prefix('+') {
        (1i64, r)
    } else {
        (1i64, src)
    };
    let rest = rest
        .strip_prefix('P')
        .or_else(|| rest.strip_prefix('p'))
        .ok_or_else(|| {
            Error::runtime(format!("invalid ISO-8601 duration {src:?}"))
                .with_code(ErrorCode::CheckType)
        })?;
    if rest.is_empty() {
        return Err(
            Error::runtime(format!("empty ISO-8601 duration {src:?}"))
                .with_code(ErrorCode::CheckType),
        );
    }

    let mut months: i32 = 0;
    let mut nanos: i64 = 0;
    let mut in_time = false;
    let mut saw_any = false;
    let bytes = rest.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'T' || bytes[i] == b't' {
            if in_time {
                return Err(Error::runtime(format!(
                    "duplicate 'T' in ISO-8601 duration {src:?}"
                ))
                .with_code(ErrorCode::CheckType));
            }
            in_time = true;
            i += 1;
            if i == bytes.len() {
                return Err(Error::runtime(format!(
                    "trailing 'T' in ISO-8601 duration {src:?}"
                ))
                .with_code(ErrorCode::CheckType));
            }
            continue;
        }

        let mut comp_sign = overall_sign;
        if bytes[i] == b'-' {
            comp_sign = -comp_sign;
            i += 1;
        } else if bytes[i] == b'+' {
            i += 1;
        }

        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return Err(
                Error::runtime(format!("expected number in ISO-8601 duration {src:?}"))
                    .with_code(ErrorCode::CheckType),
            );
        }
        let whole: u64 = rest[num_start..i].parse().map_err(|_| {
            Error::runtime(format!("number overflow in ISO-8601 duration {src:?}"))
                .with_code(ErrorCode::CheckType)
        })?;

        let mut frac_nanos: u64 = 0;
        let mut has_frac = false;
        if i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b',') {
            has_frac = true;
            i += 1;
            let f_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let f_len = i - f_start;
            if f_len == 0 || f_len > 9 {
                return Err(Error::runtime(format!(
                    "invalid fractional seconds in ISO-8601 duration {src:?}"
                ))
                .with_code(ErrorCode::CheckType));
            }
            let raw_frac: u64 = rest[f_start..i].parse().map_err(|_| {
                Error::runtime(format!("invalid fraction in ISO-8601 duration {src:?}"))
                    .with_code(ErrorCode::CheckType)
            })?;
            frac_nanos = raw_frac * 10u64.pow((9 - f_len) as u32);
        }

        if i >= bytes.len() {
            return Err(Error::runtime(format!(
                "missing unit designator in ISO-8601 duration {src:?}"
            ))
            .with_code(ErrorCode::CheckType));
        }
        let unit = bytes[i].to_ascii_uppercase();
        i += 1;
        saw_any = true;

        if has_frac && unit != b'S' {
            return Err(Error::runtime(format!(
                "fractional values only supported on seconds in ISO-8601 duration {src:?}"
            ))
            .with_code(ErrorCode::CheckType));
        }

        if !in_time {
            match unit {
                b'Y' => {
                    let m = i32::try_from(whole)
                        .ok()
                        .and_then(|y| y.checked_mul(12))
                        .and_then(|v| v.checked_mul(comp_sign as i32))
                        .ok_or_else(|| {
                            Error::runtime(format!("month overflow in {src:?}"))
                                .with_code(ErrorCode::Runtime)
                        })?;
                    months = months.checked_add(m).ok_or_else(|| {
                        Error::runtime(format!("month overflow in {src:?}"))
                            .with_code(ErrorCode::Runtime)
                    })?;
                }
                b'M' => {
                    let m = i32::try_from(whole)
                        .ok()
                        .and_then(|v| v.checked_mul(comp_sign as i32))
                        .ok_or_else(|| {
                            Error::runtime(format!("month overflow in {src:?}"))
                                .with_code(ErrorCode::Runtime)
                        })?;
                    months = months.checked_add(m).ok_or_else(|| {
                        Error::runtime(format!("month overflow in {src:?}"))
                            .with_code(ErrorCode::Runtime)
                    })?;
                }
                b'W' => {
                    let add = u64_unit_to_signed_nanos(whole, 7 * NANOS_PER_DAY as u64, comp_sign)
                        .ok_or_else(|| {
                            Error::runtime(format!("nanosecond overflow in {src:?}"))
                                .with_code(ErrorCode::Runtime)
                        })?;
                    nanos = nanos.checked_add(add).ok_or_else(|| {
                        Error::runtime(format!("nanosecond overflow in {src:?}"))
                            .with_code(ErrorCode::Runtime)
                    })?;
                }
                b'D' => {
                    let add = u64_unit_to_signed_nanos(whole, NANOS_PER_DAY as u64, comp_sign)
                        .ok_or_else(|| {
                            Error::runtime(format!("nanosecond overflow in {src:?}"))
                                .with_code(ErrorCode::Runtime)
                        })?;
                    nanos = nanos.checked_add(add).ok_or_else(|| {
                        Error::runtime(format!("nanosecond overflow in {src:?}"))
                            .with_code(ErrorCode::Runtime)
                    })?;
                }
                _ => {
                    return Err(Error::runtime(format!(
                        "unexpected date unit '{}' in ISO-8601 duration {src:?}",
                        unit as char
                    ))
                    .with_code(ErrorCode::CheckType));
                }
            }
        } else {
            let add = match unit {
                b'H' => u64_unit_to_signed_nanos(whole, NANOS_PER_HOUR as u64, comp_sign),
                b'M' => u64_unit_to_signed_nanos(whole, NANOS_PER_MIN as u64, comp_sign),
                b'S' => whole
                    .checked_mul(NANOS_PER_SEC as u64)
                    .and_then(|v| v.checked_add(frac_nanos))
                    .and_then(|total| u64_to_signed_i64(total, comp_sign)),
                _ => {
                    return Err(Error::runtime(format!(
                        "unexpected time unit '{}' in ISO-8601 duration {src:?}",
                        unit as char
                    ))
                    .with_code(ErrorCode::CheckType));
                }
            }
            .ok_or_else(|| {
                Error::runtime(format!("nanosecond overflow in {src:?}"))
                    .with_code(ErrorCode::Runtime)
            })?;
            nanos = nanos.checked_add(add).ok_or_else(|| {
                Error::runtime(format!("nanosecond overflow in {src:?}"))
                    .with_code(ErrorCode::Runtime)
            })?;
        }
    }

    if !saw_any {
        return Err(
            Error::runtime(format!("empty ISO-8601 duration {src:?}"))
                .with_code(ErrorCode::CheckType),
        );
    }
    Ok(DurationVal { months, nanos })
}

fn parse_dialect_duration(src: &str) -> Result<DurationVal, Error> {
    let (sign, rest) = if let Some(r) = src.strip_prefix('-') {
        (-1i64, r.trim_start())
    } else if let Some(r) = src.strip_prefix('+') {
        (1i64, r.trim_start())
    } else {
        (1i64, src)
    };
    if rest.is_empty() {
        return Err(
            Error::runtime(format!("invalid duration literal {src:?}"))
                .with_code(ErrorCode::CheckType),
        );
    }

    let mut months: i32 = 0;
    let mut nanos: i64 = 0;
    let mut rem = rest;
    let mut saw_any = false;

    while !rem.is_empty() {
        rem = rem.trim_start();
        if rem.is_empty() {
            break;
        }
        let d_end = rem
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rem.len());
        if d_end == 0 {
            return Err(
                Error::runtime(format!("expected number in duration literal {src:?}"))
                    .with_code(ErrorCode::CheckType),
            );
        }
        let val: u64 = rem[..d_end].parse().map_err(|_| {
            Error::runtime(format!("number overflow in duration literal {src:?}"))
                .with_code(ErrorCode::CheckType)
        })?;
        rem = &rem[d_end..];

        let u_end = rem
            .char_indices()
            .find(|&(_, ch)| ch.is_ascii_digit() || ch.is_whitespace() || ch == '+' || ch == '-')
            .map_or(rem.len(), |(idx, _)| idx);
        if u_end == 0 {
            return Err(
                Error::runtime(format!("missing unit in duration literal {src:?}"))
                    .with_code(ErrorCode::CheckType),
            );
        }
        let unit = &rem[..u_end];
        rem = &rem[u_end..];
        saw_any = true;

        match unit {
            "y" | "yr" | "yrs" => {
                let m = i32::try_from(val)
                    .ok()
                    .and_then(|v| v.checked_mul(12))
                    .and_then(|v| v.checked_mul(sign as i32))
                    .ok_or_else(|| {
                        Error::runtime(format!("duration months overflow in {src:?}"))
                            .with_code(ErrorCode::Runtime)
                    })?;
                months = months.checked_add(m).ok_or_else(|| {
                    Error::runtime(format!("duration months overflow in {src:?}"))
                        .with_code(ErrorCode::Runtime)
                })?;
            }
            "mo" | "mon" | "mons" => {
                let m = i32::try_from(val)
                    .ok()
                    .and_then(|v| v.checked_mul(sign as i32))
                    .ok_or_else(|| {
                        Error::runtime(format!("duration months overflow in {src:?}"))
                            .with_code(ErrorCode::Runtime)
                    })?;
                months = months.checked_add(m).ok_or_else(|| {
                    Error::runtime(format!("duration months overflow in {src:?}"))
                        .with_code(ErrorCode::Runtime)
                })?;
            }
            _ => {
                let scale: u64 = match unit {
                    "w" => 7 * NANOS_PER_DAY as u64,
                    "d" => NANOS_PER_DAY as u64,
                    "h" => NANOS_PER_HOUR as u64,
                    "m" => NANOS_PER_MIN as u64,
                    "s" => NANOS_PER_SEC as u64,
                    "ms" => NANOS_PER_MS as u64,
                    "us" | "µs" | "μs" => NANOS_PER_US as u64,
                    "ns" => 1,
                    _ => {
                        return Err(Error::runtime(format!(
                            "unknown duration unit {unit:?} in {src:?}"
                        ))
                        .with_code(ErrorCode::CheckType));
                    }
                };
                let add = u64_unit_to_signed_nanos(val, scale, sign).ok_or_else(|| {
                    Error::runtime(format!("duration nanosecond overflow in {src:?}"))
                        .with_code(ErrorCode::Runtime)
                })?;
                nanos = nanos.checked_add(add).ok_or_else(|| {
                    Error::runtime(format!("duration nanosecond overflow in {src:?}"))
                        .with_code(ErrorCode::Runtime)
                })?;
            }
        }
    }

    if !saw_any {
        return Err(
            Error::runtime(format!("empty duration literal {src:?}"))
                .with_code(ErrorCode::CheckType),
        );
    }
    Ok(DurationVal { months, nanos })
}

#[inline]
fn u64_to_signed_i64(mag: u64, sign: i64) -> Option<i64> {
    if mag == 0 {
        Some(0)
    } else if sign < 0 {
        const ABS_I64_MIN: u64 = 1u64 << 63;
        if mag > ABS_I64_MIN {
            None
        } else if mag == ABS_I64_MIN {
            Some(i64::MIN)
        } else {
            Some(-(mag as i64))
        }
    } else {
        i64::try_from(mag).ok()
    }
}

#[inline]
fn u64_unit_to_signed_nanos(val: u64, scale: u64, sign: i64) -> Option<i64> {
    let mag = val.checked_mul(scale)?;
    u64_to_signed_i64(mag, sign)
}

/// Howard Hinnant's proleptic Gregorian `civil_from_days` / `days_from_civil` for exact UTC month math.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[inline]
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

#[inline]
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn add_calendar_months_utc_ms(ts_ms: i64, delta_months: i32) -> Option<i64> {
    let days = ts_ms.div_euclid(MS_PER_DAY);
    let tod_ms = ts_ms.rem_euclid(MS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let total_months = year
        .checked_mul(12)?
        .checked_add(i64::from(month - 1))?
        .checked_add(i64::from(delta_months))?;
    let target_year = total_months.div_euclid(12);
    let target_month = (total_months.rem_euclid(12) + 1) as u32;
    let clamped_day = day.min(days_in_month(target_year, target_month));
    let target_days = days_from_civil(target_year, target_month, clamped_day);
    target_days.checked_mul(MS_PER_DAY)?.checked_add(tod_ms)
}

// ============================================================================
// 4. LIN-0308 — UuidVal (128-bit RFC 9562 UUID v4 / v7 + InlineStr Integration)
// ============================================================================

/// Strictly ascending 85-character printable ASCII alphabet (no quotes, backslash, or `;`)
/// so a 20-char base85 encoding prefixed with `"u:"` fits in 22-byte [`InlineStr`] AND
/// preserves exact 128-bit unsigned big-endian ordering under lexicographical `str::cmp`!
const UUID_B85_ALPHABET: &[u8; 85] =
    b"!#$%&()*+,-./0123456789:<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[]^_abcdefghijklmnopqrstuvwxyz";

const UUID_B85_DECODE: [u8; 128] = {
    let mut table = [0xFFu8; 128];
    let mut i = 0usize;
    while i < 85 {
        table[UUID_B85_ALPHABET[i] as usize] = i as u8;
        i += 1;
    }
    table
};

/// Canonical 128-bit UUID scalar supporting v4/v7 generation, v7 timestamp extraction,
/// canonical 16-byte keys, 36-char hyphenated display, and zero-heap 22-byte [`InlineStr`]
/// (`Cell::SmallText`) storage (`LIN-0308`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct UuidVal([u8; 16]);

static UUID_V7_SEQ: AtomicU64 = AtomicU64::new(0);

fn fill_entropy_16(out: &mut [u8; 16]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        static URANDOM: OnceLock<Option<std::sync::Mutex<std::fs::File>>> = OnceLock::new();
        let handle = URANDOM
            .get_or_init(|| std::fs::File::open("/dev/urandom").ok().map(std::sync::Mutex::new));
        if let Some(mtx) = handle
            && let Ok(mut file) = mtx.lock()
            && file.read_exact(out).is_ok()
        {
            return;
        }
    }
    // Deterministic SplitMix64 fallback seeded from OS `RandomState`, clock, and monotonic counter.
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    let seq = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut h1 = RandomState::new().build_hasher();
    seq.hash(&mut h1);
    nanos.hash(&mut h1);
    let mut z = h1.finish();
    let mut next_u64 = || {
        z = z.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    };
    out[..8].copy_from_slice(&next_u64().to_be_bytes());
    out[8..].copy_from_slice(&next_u64().to_be_bytes());
}

impl UuidVal {
    pub const NIL: Self = Self([0u8; 16]);
    pub const MAX: Self = Self([0xFFu8; 16]);

    #[inline]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    #[inline]
    pub const fn from_u128_be(v: u128) -> Self {
        Self(v.to_be_bytes())
    }

    #[inline]
    pub const fn to_u128_be(&self) -> u128 {
        u128::from_be_bytes(self.0)
    }

    /// Canonical 16-byte big-endian index/storage key preserving total `Ord`.
    #[inline]
    pub const fn to_canonical_key(&self) -> [u8; 16] {
        self.0
    }

    #[inline]
    pub const fn from_canonical_key(key: [u8; 16]) -> Self {
        Self(key)
    }

    /// Generate a random RFC 9562 UUIDv4.
    pub fn new_v4() -> Self {
        let mut b = [0u8; 16];
        fill_entropy_16(&mut b);
        b[6] = (b[6] & 0x0F) | 0x40;
        b[8] = (b[8] & 0x3F) | 0x80;
        Self(b)
    }

    /// Generate a time-ordered RFC 9562 UUIDv7 for the given Unix epoch `timestamp_ms` (48-bit).
    pub fn new_v7(timestamp_ms: u64) -> Self {
        let mut b = [0u8; 16];
        fill_entropy_16(&mut b);
        let ts = timestamp_ms & 0x0000_FFFF_FFFF_FFFF;
        let ts_be = ts.to_be_bytes();
        b[0..6].copy_from_slice(&ts_be[2..8]);

        // Monotonic 12-bit sub-millisecond counter so UUIDv7 values generated at the same ms
        // remain strictly ordered.
        let seq = UUID_V7_SEQ.fetch_add(1, AtomicOrdering::Relaxed) as u16 & 0x0FFF;
        b[6] = 0x70 | ((seq >> 8) as u8 & 0x0F);
        b[7] = (seq & 0xFF) as u8;
        b[8] = (b[8] & 0x3F) | 0x80;
        Self(b)
    }

    /// Generate a time-ordered RFC 9562 UUIDv7 using the current system UTC clock.
    pub fn now_v7() -> Self {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self::new_v7(ms)
    }

    /// UUID version nibble (`4` for UUIDv4, `7` for UUIDv7, `0` for `NIL`).
    #[inline]
    pub const fn version(&self) -> u8 {
        (self.0[6] >> 4) & 0x0F
    }

    /// Extract the 48-bit Unix millisecond timestamp if this UUID is version 7 (`UUIDv7`).
    #[inline]
    pub const fn timestamp_ms_v7(&self) -> Option<u64> {
        if self.version() != 7 {
            return None;
        }
        let ms = ((self.0[0] as u64) << 40)
            | ((self.0[1] as u64) << 32)
            | ((self.0[2] as u64) << 24)
            | ((self.0[3] as u64) << 16)
            | ((self.0[4] as u64) << 8)
            | (self.0[5] as u64);
        Some(ms)
    }

    /// Format into canonical 36-byte lowercase hyphenated string (`8-4-4-4-12`).
    pub fn format_hyphenated(&self) -> [u8; 36] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; 36];
        let mut dst = 0usize;
        for (i, &byte) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                out[dst] = b'-';
                dst += 1;
            }
            out[dst] = HEX[(byte >> 4) as usize];
            out[dst + 1] = HEX[(byte & 0x0F) as usize];
            dst += 2;
        }
        out
    }

    /// Encode into a 22-byte order-preserving [`InlineStr`] (`"u:"` + 20 base-85 chars)
    /// that fits directly in `Cell::SmallText` with zero heap allocation (`LIN-0308`).
    pub fn to_inline_compact(&self) -> InlineStr {
        let mut buf = [0u8; 22];
        buf[0] = b'u';
        buf[1] = b':';
        for w in 0..4 {
            let mut word = u32::from_be_bytes([
                self.0[w * 4],
                self.0[w * 4 + 1],
                self.0[w * 4 + 2],
                self.0[w * 4 + 3],
            ]) as u64;
            let base = 2 + w * 5;
            for k in (0..5).rev() {
                buf[base + k] = UUID_B85_ALPHABET[(word % 85) as usize];
                word /= 85;
            }
        }
        // SAFETY: `buf` contains 22 printable ASCII bytes.
        let s = unsafe { std::str::from_utf8_unchecked(&buf) };
        InlineStr::try_new(s).expect("22-byte compact UUID fits in InlineStr")
    }

    /// Decode a 22-byte `"u:<20-char>"` compact inline UUID string.
    pub fn from_inline_compact(s: &str) -> Result<Self, Error> {
        let Some(body) = s.strip_prefix("u:") else {
            return Err(Error::runtime("missing `u:` prefix on compact UUID")
                .with_code(ErrorCode::CheckType));
        };
        let raw = body.as_bytes();
        if raw.len() != 20 {
            return Err(Error::runtime(format!(
                "invalid compact UUID length {} (expected 20 chars after `u:`)",
                raw.len()
            ))
            .with_code(ErrorCode::CheckType));
        }
        let mut out = [0u8; 16];
        for w in 0..4 {
            let mut acc = 0u64;
            for k in 0..5 {
                let ch = raw[w * 5 + k];
                if ch >= 128 {
                    return Err(
                        Error::runtime("non-ASCII byte in compact UUID")
                            .with_code(ErrorCode::CheckType),
                    );
                }
                let digit = UUID_B85_DECODE[ch as usize];
                if digit == 0xFF {
                    return Err(Error::runtime(format!(
                        "invalid base85 character {:?} in compact UUID",
                        ch as char
                    ))
                    .with_code(ErrorCode::CheckType));
                }
                acc = acc * 85 + u64::from(digit);
            }
            let word = u32::try_from(acc).map_err(|_| {
                Error::runtime("compact UUID word overflows u32").with_code(ErrorCode::CheckType)
            })?;
            out[w * 4..w * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        Ok(Self(out))
    }

    /// Zero-heap `Cell::SmallText` representation (`24` bytes total, no `Arc` allocation).
    #[inline]
    pub fn to_small_cell(&self) -> Cell {
        Cell::SmallText(self.to_inline_compact())
    }

    /// Standard 36-char hyphenated `Cell::Text` representation.
    #[inline]
    pub fn to_hyphenated_cell(&self) -> Cell {
        Cell::from_text(self.to_string())
    }

    /// Parse hyphenated 36-char UUID, bare 32-char hex UUID, braced `{...}`, `urn:uuid:...`,
    /// or compact 22-byte `"u:..."` representation.
    pub fn parse(src: &str) -> Result<Self, Error> {
        let s = src.trim();
        if s.starts_with("u:") {
            return Self::from_inline_compact(s);
        }
        let s = s.strip_prefix("urn:uuid:").unwrap_or(s);
        let s = if let Some(inner) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
            inner
        } else {
            s
        };
        let raw = s.as_bytes();
        let mut out = [0u8; 16];
        match raw.len() {
            36 => {
                if raw[8] != b'-' || raw[13] != b'-' || raw[18] != b'-' || raw[23] != b'-' {
                    return Err(Error::runtime(format!(
                        "invalid hyphen positions in UUID {src:?}"
                    ))
                    .with_code(ErrorCode::CheckType));
                }
                let mut src_i = 0usize;
                for dst_b in &mut out {
                    if matches!(src_i, 8 | 13 | 18 | 23) {
                        src_i += 1;
                    }
                    let hi = decode_hex_nibble(raw[src_i]).ok_or_else(|| {
                        Error::runtime(format!("invalid hex digit in UUID {src:?}"))
                            .with_code(ErrorCode::CheckType)
                    })?;
                    let lo = decode_hex_nibble(raw[src_i + 1]).ok_or_else(|| {
                        Error::runtime(format!("invalid hex digit in UUID {src:?}"))
                            .with_code(ErrorCode::CheckType)
                    })?;
                    *dst_b = (hi << 4) | lo;
                    src_i += 2;
                }
                Ok(Self(out))
            }
            32 => {
                for (i, dst_b) in out.iter_mut().enumerate() {
                    let hi = decode_hex_nibble(raw[i * 2]).ok_or_else(|| {
                        Error::runtime(format!("invalid hex digit in UUID {src:?}"))
                            .with_code(ErrorCode::CheckType)
                    })?;
                    let lo = decode_hex_nibble(raw[i * 2 + 1]).ok_or_else(|| {
                        Error::runtime(format!("invalid hex digit in UUID {src:?}"))
                            .with_code(ErrorCode::CheckType)
                    })?;
                    *dst_b = (hi << 4) | lo;
                }
                Ok(Self(out))
            }
            _ => Err(Error::runtime(format!("invalid UUID literal {src:?}"))
                .with_code(ErrorCode::CheckType)),
        }
    }
}

impl fmt::Debug for UuidVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UuidVal({self})")
    }
}

impl fmt::Display for UuidVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let buf = self.format_hyphenated();
        // SAFETY: `format_hyphenated` produces 36 ASCII hex/hyphen bytes.
        let s = unsafe { std::str::from_utf8_unchecked(&buf) };
        f.write_str(s)
    }
}

impl FromStr for UuidVal {
    type Err = Error;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl ToCell for UuidVal {
    /// Stores the UUID in zero-heap `Cell::SmallText(InlineStr)` (`22` bytes) while
    /// preserving total ordering and lossless `FromCell` decoding (`LIN-0308`).
    #[inline]
    fn to_cell(&self) -> Cell {
        self.to_small_cell()
    }
}

impl FromCell for UuidVal {
    #[inline]
    fn from_cell(cell: &Cell) -> Result<Self, Error> {
        match cell {
            Cell::SmallText(s) => Self::parse(s.as_str()),
            Cell::Text(s) => Self::parse(s.as_ref()),
            Cell::Null => Err(Error::runtime("expected uuid, got null")),
            other => Err(Error::runtime(format!("expected uuid, got {other:?}"))),
        }
    }
}

// ============================================================================
// 5. LIN-0309 — FieldInterner & Untrusted Key Interning Boundary
// ============================================================================

const INTERNER_SHARDS: usize = 16;

/// Policy governing how untrusted/ad-hoc keys (e.g. arbitrary JSON keys) behave at the
/// interning boundary (`LIN-0309`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum InternPolicy {
    /// Only declared schema fields pinned via [`FieldInterner::pin_schema_field`] are interned;
    /// all untrusted ad-hoc keys remain un-interned.
    PinSchemaOnly,
    /// Dynamic ad-hoc keys are interned until `max_dynamic_entries` or `max_dynamic_bytes`
    /// is reached; past that boundary, untrusted keys stay un-interned without leaking memory.
    #[default]
    InternUpToBudget,
    /// Dynamic ad-hoc keys are interned up to budget, and [`FieldInterner::try_intern`] returns
    /// an explicit `ResourceLimit` error once the untrusted budget is exhausted.
    RejectOverBudget,
}

/// Generational handle to an interned field name (`LIN-0309`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InternedSymbol {
    pub shard: u8,
    pub generation: u32,
    pub slot: u32,
    pub pinned: bool,
}

/// Outcome of submitting a field name to [`FieldInterner`] (`LIN-0309`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InternResult {
    /// Permanently pinned declared schema field.
    Pinned(InternedSymbol, Arc<str>),
    /// Dynamically interned within the untrusted capacity budget.
    Interned(InternedSymbol, Arc<str>),
    /// Kept un-interned because the dynamic budget or policy boundary was reached.
    Uninterned(Arc<str>),
}

impl InternResult {
    #[inline]
    pub fn as_arc(&self) -> &Arc<str> {
        match self {
            InternResult::Pinned(_, a)
            | InternResult::Interned(_, a)
            | InternResult::Uninterned(a) => a,
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        self.as_arc().as_ref()
    }

    #[inline]
    pub const fn is_pinned(&self) -> bool {
        matches!(self, InternResult::Pinned(_, _))
    }

    #[inline]
    pub const fn is_interned(&self) -> bool {
        matches!(self, InternResult::Pinned(_, _) | InternResult::Interned(_, _))
    }

    #[inline]
    pub const fn symbol(&self) -> Option<InternedSymbol> {
        match self {
            InternResult::Pinned(s, _) | InternResult::Interned(s, _) => Some(*s),
            InternResult::Uninterned(_) => None,
        }
    }
}

/// Snapshot telemetry for [`FieldInterner`] (`LIN-0309`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldInternerStats {
    pub pinned_entries: usize,
    pub dynamic_entries: usize,
    pub dynamic_bytes: usize,
    pub max_dynamic_entries: usize,
    pub max_dynamic_bytes: usize,
    pub generation: u32,
    pub hits: u64,
    pub misses: u64,
    pub bypassed_untrusted: u64,
}

#[derive(Default)]
struct PinnedTable {
    by_name: FxHashMap<Arc<str>, u32>,
    slots: Vec<Arc<str>>,
}

struct DynamicShard {
    generation: u32,
    by_name: FxHashMap<Arc<str>, u32>,
    slots: Vec<Arc<str>>,
}

impl Default for DynamicShard {
    fn default() -> Self {
        Self {
            generation: 1,
            by_name: FxHashMap::default(),
            slots: Vec::new(),
        }
    }
}

/// Thread-safe sharded generational field interner with pinned schema boundary and bounded
/// untrusted key capacity (`LIN-0309`).
pub struct FieldInterner {
    pinned: RwLock<PinnedTable>,
    shards: [RwLock<DynamicShard>; INTERNER_SHARDS],
    max_dynamic_entries: usize,
    max_dynamic_bytes: usize,
    max_key_bytes: usize,
    policy: InternPolicy,
    dynamic_entries: AtomicUsize,
    dynamic_bytes: AtomicUsize,
    hits: AtomicU64,
    misses: AtomicU64,
    bypassed_untrusted: AtomicU64,
}

impl fmt::Debug for FieldInterner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FieldInterner")
            .field("stats", &self.stats())
            .field("policy", &self.policy)
            .finish()
    }
}

impl Default for FieldInterner {
    fn default() -> Self {
        Self::new(4_096)
    }
}

impl FieldInterner {
    /// Construct a bounded `FieldInterner` allowing at most `max_dynamic_entries` untrusted keys.
    pub fn new(max_dynamic_entries: usize) -> Self {
        Self::with_budget(
            max_dynamic_entries,
            max_dynamic_entries.saturating_mul(64).max(1024),
            InternPolicy::InternUpToBudget,
        )
    }

    /// Construct with explicit entry count, byte budget, and [`InternPolicy`].
    pub fn with_budget(
        max_dynamic_entries: usize,
        max_dynamic_bytes: usize,
        policy: InternPolicy,
    ) -> Self {
        Self {
            pinned: RwLock::new(PinnedTable::default()),
            shards: std::array::from_fn(|_| RwLock::new(DynamicShard::default())),
            max_dynamic_entries,
            max_dynamic_bytes,
            max_key_bytes: 256,
            policy,
            dynamic_entries: AtomicUsize::new(0),
            dynamic_bytes: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bypassed_untrusted: AtomicU64::new(0),
        }
    }

    #[inline]
    fn shard_index(key: &str) -> usize {
        let mut h = FxHasher::default();
        key.hash(&mut h);
        (h.finish() as usize) & (INTERNER_SHARDS - 1)
    }

    /// Permanently pin a declared schema field name (always succeeds regardless of untrusted budget).
    pub fn pin_schema_field(&self, field: &str) -> (InternedSymbol, Arc<str>) {
        if let Ok(guard) = self.pinned.read()
            && let Some(&slot) = guard.by_name.get(field)
        {
            return (
                InternedSymbol {
                    shard: 0,
                    generation: 0,
                    slot,
                    pinned: true,
                },
                Arc::clone(&guard.slots[slot as usize]),
            );
        }
        let mut guard = self.pinned.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&slot) = guard.by_name.get(field) {
            return (
                InternedSymbol {
                    shard: 0,
                    generation: 0,
                    slot,
                    pinned: true,
                },
                Arc::clone(&guard.slots[slot as usize]),
            );
        }
        let arc: Arc<str> = Arc::from(field);
        let slot = guard.slots.len() as u32;
        guard.slots.push(Arc::clone(&arc));
        guard.by_name.insert(Arc::clone(&arc), slot);
        (
            InternedSymbol {
                shard: 0,
                generation: 0,
                slot,
                pinned: true,
            },
            arc,
        )
    }

    /// Pin all declared collection and owned-type field names from `cat`, returning the total
    /// number of pinned field names.
    pub fn pin_catalog(&self, cat: &Catalog) -> usize {
        for col in cat.collections.values() {
            for fname in col.fields.keys() {
                self.pin_schema_field(fname);
            }
        }
        for owned_fields in cat.owned.values() {
            for (fname, _) in owned_fields {
                self.pin_schema_field(fname);
            }
        }
        self.pinned
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .len()
    }

    /// Intern or bypass an incoming key according to the configured boundary policy.
    pub fn intern(&self, key: &str) -> InternResult {
        match self.try_intern(key) {
            Ok(res) => res,
            Err(_) => InternResult::Uninterned(Arc::from(key)),
        }
    }

    /// Checked variant of [`Self::intern`] that returns `Err(ErrorCode::ResourceLimit)` when
    /// `InternPolicy::RejectOverBudget` is active and the untrusted budget is exhausted.
    pub fn try_intern(&self, key: &str) -> Result<InternResult, Error> {
        // 1. Pinned schema lookup (lock-light read path).
        {
            let guard = self.pinned.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&slot) = guard.by_name.get(key) {
                self.hits.fetch_add(1, AtomicOrdering::Relaxed);
                return Ok(InternResult::Pinned(
                    InternedSymbol {
                        shard: 0,
                        generation: 0,
                        slot,
                        pinned: true,
                    },
                    Arc::clone(&guard.slots[slot as usize]),
                ));
            }
        }

        if self.policy == InternPolicy::PinSchemaOnly || key.len() > self.max_key_bytes {
            self.bypassed_untrusted.fetch_add(1, AtomicOrdering::Relaxed);
            if self.policy == InternPolicy::RejectOverBudget {
                return Err(Error::resource_limit(format!(
                    "untrusted field key {:?} exceeds interning boundary",
                    key
                )));
            }
            return Ok(InternResult::Uninterned(Arc::from(key)));
        }

        let shard_idx = Self::shard_index(key);
        // 2. Dynamic shard read probe.
        {
            let shard = self.shards[shard_idx]
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&slot) = shard.by_name.get(key) {
                self.hits.fetch_add(1, AtomicOrdering::Relaxed);
                return Ok(InternResult::Interned(
                    InternedSymbol {
                        shard: shard_idx as u8,
                        generation: shard.generation,
                        slot,
                        pinned: false,
                    },
                    Arc::clone(&shard.slots[slot as usize]),
                ));
            }
        }

        self.misses.fetch_add(1, AtomicOrdering::Relaxed);

        // 3. Enforce dynamic budget before inserting into shard.
        let mut shard = self.shards[shard_idx]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&slot) = shard.by_name.get(key) {
            return Ok(InternResult::Interned(
                InternedSymbol {
                    shard: shard_idx as u8,
                    generation: shard.generation,
                    slot,
                    pinned: false,
                },
                Arc::clone(&shard.slots[slot as usize]),
            ));
        }

        let cur_entries = self.dynamic_entries.load(AtomicOrdering::Relaxed);
        let cur_bytes = self.dynamic_bytes.load(AtomicOrdering::Relaxed);
        if cur_entries >= self.max_dynamic_entries
            || cur_bytes.saturating_add(key.len()) > self.max_dynamic_bytes
        {
            self.bypassed_untrusted.fetch_add(1, AtomicOrdering::Relaxed);
            if self.policy == InternPolicy::RejectOverBudget {
                return Err(Error::resource_limit(format!(
                    "field interner dynamic capacity exhausted ({cur_entries}/{} entries, {cur_bytes}/{} bytes)",
                    self.max_dynamic_entries, self.max_dynamic_bytes
                )));
            }
            return Ok(InternResult::Uninterned(Arc::from(key)));
        }

        let arc: Arc<str> = Arc::from(key);
        let slot = shard.slots.len() as u32;
        shard.slots.push(Arc::clone(&arc));
        shard.by_name.insert(Arc::clone(&arc), slot);
        self.dynamic_entries.fetch_add(1, AtomicOrdering::Relaxed);
        self.dynamic_bytes
            .fetch_add(key.len(), AtomicOrdering::Relaxed);

        Ok(InternResult::Interned(
            InternedSymbol {
                shard: shard_idx as u8,
                generation: shard.generation,
                slot,
                pinned: false,
            },
            arc,
        ))
    }

    /// Resolve an [`InternedSymbol`] back to its shared `Arc<str>`, verifying shard generation
    /// so stale dynamic symbols never alias newly interned strings.
    pub fn resolve(&self, sym: InternedSymbol) -> Option<Arc<str>> {
        if sym.pinned {
            let guard = self.pinned.read().unwrap_or_else(|e| e.into_inner());
            return guard.slots.get(sym.slot as usize).cloned();
        }
        let shard = self
            .shards
            .get(sym.shard as usize)?
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if shard.generation != sym.generation {
            return None;
        }
        shard.slots.get(sym.slot as usize).cloned()
    }

    /// Evict all untrusted dynamic entries across all shards, advancing the generation counter
    /// while preserving all pinned schema fields!
    pub fn evict_dynamic(&self) -> u32 {
        let mut next_gen = 1u32;
        for shard_lock in &self.shards {
            let mut shard = shard_lock.write().unwrap_or_else(|e| e.into_inner());
            shard.by_name.clear();
            shard.slots.clear();
            shard.generation = shard.generation.wrapping_add(1).max(1);
            next_gen = shard.generation;
        }
        self.dynamic_entries.store(0, AtomicOrdering::Relaxed);
        self.dynamic_bytes.store(0, AtomicOrdering::Relaxed);
        next_gen
    }

    pub fn stats(&self) -> FieldInternerStats {
        let pinned_entries = self
            .pinned
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .len();
        let generation = self.shards[0]
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        FieldInternerStats {
            pinned_entries,
            dynamic_entries: self.dynamic_entries.load(AtomicOrdering::Relaxed),
            dynamic_bytes: self.dynamic_bytes.load(AtomicOrdering::Relaxed),
            max_dynamic_entries: self.max_dynamic_entries,
            max_dynamic_bytes: self.max_dynamic_bytes,
            generation,
            hits: self.hits.load(AtomicOrdering::Relaxed),
            misses: self.misses.load(AtomicOrdering::Relaxed),
            bypassed_untrusted: self.bypassed_untrusted.load(AtomicOrdering::Relaxed),
        }
    }
}

// ============================================================================
// 6. LIN-0311 (FieldId & TypedFieldTable) + Shared ScalarKind for D13 Unions
// ============================================================================

/// Scalar type tag used by [`TypedFieldTable`] (`LIN-0311`) and `UnionType` (`LIN-0494`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ScalarKind {
    Text,
    I64,
    F64,
    Bool,
    Time,
    Dur,
    Id,
    Uri,
    Rel,
    Decimal,
    Binary,
    Uuid,
}

impl ScalarKind {
    pub fn name(self) -> &'static str {
        match self {
            ScalarKind::Text => "text",
            ScalarKind::I64 => "i64",
            ScalarKind::F64 => "f64",
            ScalarKind::Bool => "bool",
            ScalarKind::Time => "time",
            ScalarKind::Dur => "dur",
            ScalarKind::Id => "id",
            ScalarKind::Uri => "uri",
            ScalarKind::Rel => "rel",
            ScalarKind::Decimal => "decimal",
            ScalarKind::Binary => "bytes",
            ScalarKind::Uuid => "uuid",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "text" => Some(ScalarKind::Text),
            "i64" => Some(ScalarKind::I64),
            "f64" => Some(ScalarKind::F64),
            "bool" => Some(ScalarKind::Bool),
            "time" => Some(ScalarKind::Time),
            "dur" => Some(ScalarKind::Dur),
            "id" => Some(ScalarKind::Id),
            "uri" => Some(ScalarKind::Uri),
            "rel" => Some(ScalarKind::Rel),
            "decimal" | "dec" => Some(ScalarKind::Decimal),
            "bytes" | "binary" | "blob" => Some(ScalarKind::Binary),
            "uuid" => Some(ScalarKind::Uuid),
            _ => None,
        }
    }

    pub fn to_catalog_type(self) -> Type {
        match self {
            ScalarKind::Text | ScalarKind::Decimal | ScalarKind::Binary | ScalarKind::Uuid => {
                Type::Text
            }
            ScalarKind::I64 => Type::I64,
            ScalarKind::F64 => Type::F64,
            ScalarKind::Bool => Type::Bool,
            ScalarKind::Time => Type::Time,
            ScalarKind::Dur => Type::Dur,
            ScalarKind::Id => Type::Id,
            ScalarKind::Uri => Type::Uri,
            ScalarKind::Rel => Type::Rel,
        }
    }

    pub fn matches_cell(self, cell: &Cell) -> bool {
        match self {
            ScalarKind::Text | ScalarKind::Id | ScalarKind::Uri | ScalarKind::Rel => {
                cell.text().is_some()
            }
            ScalarKind::I64 => matches!(cell, Cell::Int(_)),
            ScalarKind::F64 => matches!(cell, Cell::Float(f) if f.is_finite()) || matches!(cell, Cell::Int(_)),
            ScalarKind::Bool => matches!(cell, Cell::Bool(_)),
            ScalarKind::Time => matches!(cell, Cell::Time(_)),
            ScalarKind::Dur => matches!(cell, Cell::Int(_) | Cell::Time(_))
                || cell.text().is_some_and(|s| DurationVal::parse(s).is_ok()),
            ScalarKind::Decimal => Decimal128::from_cell(cell).is_ok(),
            ScalarKind::Binary => BinaryPayload::from_cell(cell).is_ok(),
            ScalarKind::Uuid => UuidVal::from_cell(cell).is_ok(),
        }
    }
}

impl fmt::Display for ScalarKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Column type descriptor in [`TypedFieldTable`] (`LIN-0311`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColType {
    Text,
    I64,
    F64,
    Bool,
    Time,
    Dur,
    Id,
    Uri,
    Rel,
    Var,
    Vec,
}

impl From<Type> for ColType {
    #[inline]
    fn from(ty: Type) -> Self {
        match ty {
            Type::Text => ColType::Text,
            Type::I64 => ColType::I64,
            Type::F64 => ColType::F64,
            Type::Bool => ColType::Bool,
            Type::Time => ColType::Time,
            Type::Dur => ColType::Dur,
            Type::Id => ColType::Id,
            Type::Uri => ColType::Uri,
            Type::Rel => ColType::Rel,
            Type::Var => ColType::Var,
            Type::Vec => ColType::Vec,
        }
    }
}

impl From<ColType> for Type {
    #[inline]
    fn from(c: ColType) -> Self {
        match c {
            ColType::Text => Type::Text,
            ColType::I64 => Type::I64,
            ColType::F64 => Type::F64,
            ColType::Bool => Type::Bool,
            ColType::Time => Type::Time,
            ColType::Dur => Type::Dur,
            ColType::Id => Type::Id,
            ColType::Uri => Type::Uri,
            ColType::Rel => Type::Rel,
            ColType::Var => Type::Var,
            ColType::Vec => Type::Vec,
        }
    }
}

/// Stable packed `FieldId(u32)` encoding `(collection_id: u16, slot_id: u16)` for `O(1)`
/// array-indexed slot lookup (`LIN-0311`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FieldId(pub u32);

impl FieldId {
    #[inline]
    pub const fn new(collection_id: u16, slot_id: u16) -> Self {
        Self(((collection_id as u32) << 16) | (slot_id as u32))
    }

    #[inline]
    pub const fn collection_id(self) -> u16 {
        (self.0 >> 16) as u16
    }

    #[inline]
    pub const fn slot_id(self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Metadata descriptor for a single resolved [`FieldId`] (`LIN-0311`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDescriptor {
    pub field_id: FieldId,
    pub collection_id: u16,
    pub collection_name: Arc<str>,
    pub slot_id: u16,
    pub field_name: Arc<str>,
    pub col_type: ColType,
    pub schema_generation: u64,
}

#[derive(Debug, Clone)]
struct CollectionFieldSlots {
    collection_id: u16,
    name: Arc<str>,
    canonical_shape: Arc<RowShape>,
    slots: Vec<FieldDescriptor>,
    by_name: FxHashMap<Arc<str>, u16>,
}

/// Generation-verified `O(1)` array-indexed `(collection_id, slot_id, ColType)` table (`LIN-0311`).
#[derive(Debug, Clone)]
pub struct TypedFieldTable {
    schema_generation: u64,
    collections: Vec<CollectionFieldSlots>,
    collection_by_name: FxHashMap<Arc<str>, u16>,
}

impl TypedFieldTable {
    /// Build a deterministic `TypedFieldTable` snapshot from `cat`.
    pub fn from_catalog(cat: &Catalog) -> Self {
        let schema_generation = cat.hash_u64();
        let mut collections = Vec::with_capacity(cat.collections.len());
        let mut collection_by_name = FxHashMap::default();

        for (cid_usize, (cname, col)) in cat.collections.iter().enumerate() {
            let collection_id = cid_usize as u16;
            let cname_arc: Arc<str> = Arc::from(cname.as_str());
            collection_by_name.insert(Arc::clone(&cname_arc), collection_id);

            // `col.fields` is a `BTreeMap`, so field names are already in canonical sorted `Shape` order!
            let sorted_names: Vec<&str> = col.fields.keys().map(String::as_str).collect();
            let canonical_shape = Row::shape_of(&sorted_names);
            let mut slots = Vec::with_capacity(col.fields.len());
            let mut by_name = FxHashMap::default();

            for (sid_usize, (fname, finfo)) in col.fields.iter().enumerate() {
                let slot_id = sid_usize as u16;
                let fname_arc: Arc<str> = Arc::from(fname.as_str());
                let field_id = FieldId::new(collection_id, slot_id);
                by_name.insert(Arc::clone(&fname_arc), slot_id);
                slots.push(FieldDescriptor {
                    field_id,
                    collection_id,
                    collection_name: Arc::clone(&cname_arc),
                    slot_id,
                    field_name: fname_arc,
                    col_type: ColType::from(finfo.ty),
                    schema_generation,
                });
            }

            collections.push(CollectionFieldSlots {
                collection_id,
                name: cname_arc,
                canonical_shape,
                slots,
                by_name,
            });
        }

        Self {
            schema_generation,
            collections,
            collection_by_name,
        }
    }

    #[inline]
    pub const fn schema_generation(&self) -> u64 {
        self.schema_generation
    }

    #[inline]
    pub fn collection_count(&self) -> usize {
        self.collections.len()
    }

    /// Verify that `cat` still matches the schema generation this table was compiled against.
    #[inline]
    pub fn verify_catalog(&self, cat: &Catalog) -> Result<(), Error> {
        self.verify_generation(cat.hash_u64())
    }

    /// Verify an explicit `current_generation` (`Catalog::hash_u64()`).
    #[inline]
    pub fn verify_generation(&self, current_generation: u64) -> Result<(), Error> {
        if self.schema_generation != current_generation {
            return Err(Error::stale_prepared(format!(
                "TypedFieldTable schema generation mismatch: compiled={:#018x}, live={:#018x}",
                self.schema_generation, current_generation
            )));
        }
        Ok(())
    }

    /// Resolve `(collection, field)` to its stable [`FieldId`].
    pub fn field_id(&self, collection: &str, field: &str) -> Option<FieldId> {
        let &cid = self.collection_by_name.get(collection)?;
        let cslots = self.collections.get(cid as usize)?;
        let &sid = cslots.by_name.get(field)?;
        debug_assert_eq!(cslots.collection_id, cid);
        Some(FieldId::new(cid, sid))
    }

    /// `O(1)` array-indexed descriptor lookup without generation check.
    #[inline]
    pub fn descriptor(&self, id: FieldId) -> Option<&FieldDescriptor> {
        self.collections
            .get(id.collection_id() as usize)?
            .slots
            .get(id.slot_id() as usize)
    }

    /// `O(1)` array-indexed descriptor lookup with schema generation verification.
    #[inline]
    pub fn descriptor_checked(
        &self,
        id: FieldId,
        current_generation: u64,
    ) -> Result<&FieldDescriptor, Error> {
        self.verify_generation(current_generation)?;
        self.descriptor(id).ok_or_else(|| {
            Error::not_found(format!(
                "unknown FieldId({}, {})",
                id.collection_id(),
                id.slot_id()
            ))
        })
    }

    /// Canonical [`RowShape`] for `collection_id` (enabling zero-search `Row::from_parts` construction).
    #[inline]
    pub fn canonical_shape(&self, collection_id: u16) -> Option<&Arc<RowShape>> {
        self.collections
            .get(collection_id as usize)
            .map(|c| &c.canonical_shape)
    }

    #[inline]
    pub fn collection_name(&self, collection_id: u16) -> Option<&str> {
        self.collections
            .get(collection_id as usize)
            .map(|c| c.name.as_ref())
    }

    /// `O(1)` slot-indexed cell read on canonical rows (with sparse-shape fallback) and
    /// schema generation verification (`LIN-0311`).
    #[inline]
    pub fn get_cell<'r>(
        &self,
        row: &'r Row,
        id: FieldId,
        current_generation: u64,
    ) -> Result<Option<&'r Cell>, Error> {
        self.verify_generation(current_generation)?;
        let cslots = self
            .collections
            .get(id.collection_id() as usize)
            .ok_or_else(|| {
                Error::not_found(format!("unknown collection_id {}", id.collection_id()))
            })?;
        let slot = id.slot_id() as usize;
        let desc = cslots.slots.get(slot).ok_or_else(|| {
            Error::not_found(format!(
                "unknown slot_id {} on collection `{}`",
                slot, cslots.name
            ))
        })?;
        let Some(row_shape) = row.shape_arc() else {
            return Ok(None);
        };
        if Arc::ptr_eq(row_shape, &cslots.canonical_shape) {
            return Ok(row.cells_slice().get(slot));
        }
        Ok(row_shape
            .position(desc.field_name.as_ref())
            .and_then(|pos| row.cells_slice().get(pos)))
    }

    /// Batch `O(1)` projection of multiple [`FieldId`]s from `row`.
    pub fn project_by_ids<'r>(
        &self,
        row: &'r Row,
        ids: &[FieldId],
        current_generation: u64,
    ) -> Result<SmallVec<[Option<&'r Cell>; 8]>, Error> {
        self.verify_generation(current_generation)?;
        let mut out = SmallVec::with_capacity(ids.len());
        for &id in ids {
            out.push(self.get_cell(row, id, current_generation)?);
        }
        Ok(out)
    }
}

// ============================================================================
// 7. LIN-0312 — RowVersionMeta, Optimistic `cas_version`, & Sidecar Table
// ============================================================================

/// Sidecar per-row optimistic concurrency & integrity metadata (`LIN-0312`).
///
/// Stored out-of-line in [`RowVersionTable`] so [`Row`] and [`Cell`] pay zero extra inline bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RowVersionMeta {
    pub tx_id: u64,
    pub row_version: u64,
    pub updated_at_ms: i64,
    pub payload_crc32: u32,
}

impl RowVersionMeta {
    /// Compute deterministic CRC32 over all `(field_name, cell_tag, cell_payload)` entries in `row`.
    pub fn compute_row_crc32(row: &Row) -> u32 {
        let mut h = crc32fast::Hasher::new();
        h.update(&(row.len() as u32).to_le_bytes());
        for (name, cell) in row {
            h.update(&(name.len() as u32).to_le_bytes());
            h.update(name.as_bytes());
            match cell {
                Cell::Null => h.update(&[0u8]),
                Cell::Text(s) => {
                    h.update(&[1u8]);
                    h.update(&(s.len() as u32).to_le_bytes());
                    h.update(s.as_bytes());
                }
                Cell::SmallText(s) => {
                    h.update(&[1u8]);
                    h.update(&(s.len() as u32).to_le_bytes());
                    h.update(s.as_str().as_bytes());
                }
                Cell::Int(n) => {
                    h.update(&[2u8]);
                    h.update(&n.to_le_bytes());
                }
                Cell::Float(f) => {
                    h.update(&[3u8]);
                    let bits = if *f == 0.0 { 0u64 } else { f.to_bits() };
                    h.update(&bits.to_le_bytes());
                }
                Cell::Bool(b) => {
                    h.update(&[4u8, u8::from(*b)]);
                }
                Cell::Time(ms) => {
                    h.update(&[5u8]);
                    h.update(&ms.to_le_bytes());
                }
                Cell::Vec(v) => {
                    h.update(&[6u8]);
                    h.update(&(v.len() as u32).to_le_bytes());
                    for x in v.iter() {
                        h.update(&x.to_bits().to_le_bytes());
                    }
                }
            }
        }
        h.finalize()
    }

    /// Create version `1` metadata for a newly inserted row.
    #[inline]
    pub fn initial(tx_id: u64, updated_at_ms: i64, row: &Row) -> Self {
        Self {
            tx_id,
            row_version: 1,
            updated_at_ms,
            payload_crc32: Self::compute_row_crc32(row),
        }
    }

    /// Advance metadata (`row_version + 1`) for an updated row.
    #[inline]
    pub fn advance(self, tx_id: u64, updated_at_ms: i64, row: &Row) -> Self {
        Self {
            tx_id,
            row_version: self.row_version.saturating_add(1),
            updated_at_ms,
            payload_crc32: Self::compute_row_crc32(row),
        }
    }

    /// Verify that `row`'s CRC32 matches `self.payload_crc32`.
    #[inline]
    pub fn verify_payload(&self, row: &Row) -> bool {
        self.payload_crc32 == Self::compute_row_crc32(row)
    }
}

/// Optimistic concurrency version check (`LIN-0312`).
///
/// - `expected_version == 0` succeeds iff `current.is_none()` (insert-if-absent semantics).
/// - `expected_version > 0` succeeds iff `current.map(|m| m.row_version) == Some(expected_version)`.
/// - Otherwise returns an `Error` with [`ErrorCode::CasMismatch`].
pub fn cas_version(current: Option<&RowVersionMeta>, expected_version: u64) -> Result<(), Error> {
    match (current, expected_version) {
        (None, 0) => Ok(()),
        (Some(meta), exp) if meta.row_version == exp => Ok(()),
        (None, exp) => Err(Error::runtime(format!(
            "cas version mismatch: expected row_version={exp}, found absent row"
        ))
        .with_code(ErrorCode::CasMismatch)),
        (Some(meta), exp) => Err(Error::runtime(format!(
            "cas version mismatch: expected row_version={exp}, found row_version={}",
            meta.row_version
        ))
        .with_code(ErrorCode::CasMismatch)),
    }
}

/// Sidecar table mapping `(collection, row_id)` to [`RowVersionMeta`] (`LIN-0312`).
#[derive(Debug, Clone, Default)]
pub struct RowVersionTable {
    by_collection: FxHashMap<String, FxHashMap<String, RowVersionMeta>>,
}

impl RowVersionTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, collection: &str, row_id: &str) -> Option<RowVersionMeta> {
        self.by_collection
            .get(collection)
            .and_then(|m| m.get(row_id))
            .copied()
    }

    pub fn record_insert(
        &mut self,
        collection: &str,
        row_id: &str,
        tx_id: u64,
        updated_at_ms: i64,
        row: &Row,
    ) -> RowVersionMeta {
        let meta = RowVersionMeta::initial(tx_id, updated_at_ms, row);
        self.by_collection
            .entry(collection.to_string())
            .or_default()
            .insert(row_id.to_string(), meta);
        meta
    }

    pub fn record_update(
        &mut self,
        collection: &str,
        row_id: &str,
        tx_id: u64,
        updated_at_ms: i64,
        row: &Row,
    ) -> RowVersionMeta {
        let col_map = self.by_collection.entry(collection.to_string()).or_default();
        let next = match col_map.get(row_id).copied() {
            Some(prev) => prev.advance(tx_id, updated_at_ms, row),
            None => RowVersionMeta::initial(tx_id, updated_at_ms, row),
        };
        col_map.insert(row_id.to_string(), next);
        next
    }

    /// Optimistically verify `expected_version` and advance the row's [`RowVersionMeta`] atomically.
    pub fn cas_update(
        &mut self,
        collection: &str,
        row_id: &str,
        expected_version: u64,
        tx_id: u64,
        updated_at_ms: i64,
        new_row: &Row,
    ) -> Result<RowVersionMeta, Error> {
        let current = self.get(collection, row_id);
        cas_version(current.as_ref(), expected_version)?;
        let next = match current {
            Some(prev) => prev.advance(tx_id, updated_at_ms, new_row),
            None => RowVersionMeta::initial(tx_id, updated_at_ms, new_row),
        };
        self.by_collection
            .entry(collection.to_string())
            .or_default()
            .insert(row_id.to_string(), next);
        Ok(next)
    }

    pub fn remove(&mut self, collection: &str, row_id: &str) -> Option<RowVersionMeta> {
        self.by_collection
            .get_mut(collection)
            .and_then(|m| m.remove(row_id))
    }

    /// Verify that `row`'s live payload CRC32 matches the stored sidecar `payload_crc32`.
    pub fn verify_row(&self, collection: &str, row_id: &str, row: &Row) -> Result<bool, Error> {
        let Some(meta) = self.get(collection, row_id) else {
            return Ok(false);
        };
        if !meta.verify_payload(row) {
            return Err(Error::corrupt(format!(
                "row payload CRC32 mismatch on `{collection}` id={row_id:?}: expected {:#010x}, computed {:#010x}",
                meta.payload_crc32,
                RowVersionMeta::compute_row_crc32(row)
            )));
        }
        Ok(true)
    }

    pub fn collection_len(&self, collection: &str) -> usize {
        self.by_collection.get(collection).map_or(0, FxHashMap::len)
    }

    pub fn len(&self) -> usize {
        self.by_collection.values().map(FxHashMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
