pub use crate::security::{try_alloc_bytes, try_alloc_rows};

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Construct a fresh `Row` (`Row::new()` is `const` and does not allocate on the heap).
#[inline]
pub const fn acquire_row() -> Row {
    Row::new()
}

/// Convert an `Arc<str>` into a `Cell`, storing strings up to `InlineStr::MAX_LEN` inline
/// (`Cell::SmallText`) to avoid per-row atomic refcount increments/decrements.
#[inline]
pub fn cell_from_arc_inline(arc: &Arc<str>) -> Cell {
    if let Some(inline) = InlineStr::try_new(arc.as_ref()) {
        Cell::SmallText(inline)
    } else {
        Cell::Text(Arc::clone(arc))
    }
}

/// Hit/miss and retained-buffer telemetry for the calling thread's row pools
/// (`D08`, `D09`: `LIN-0321`, `LIN-0322`, `LIN-0351`, `LIN-0352`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RowPoolStats {
    pub hits: u64,
    pub misses: u64,
    pub retained_vecs: usize,
    pub retained_rows: usize,
    pub retained_bytes_approx: usize,
}

thread_local! {
    static ORDERS_ROW_POOL: std::cell::RefCell<Vec<Row>> = const { std::cell::RefCell::new(Vec::new()) };
    static POOL_HITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static POOL_MISSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[inline]
fn record_pool_hit() {
    let _ = POOL_HITS.try_with(|c| c.set(c.get() + 1));
}

#[inline]
fn record_pool_miss() {
    let _ = POOL_MISSES.try_with(|c| c.set(c.get() + 1));
}

#[inline]
pub fn acquire_orders_row() -> Row {
    static ORDERS_SHAPE: std::sync::LazyLock<Arc<Shape>> =
        std::sync::LazyLock::new(|| Row::shape_of(&["id", "total", "user_id"]));
    ORDERS_ROW_POOL.with(|pool| {
        if let Some(row) = pool.borrow_mut().pop() {
            record_pool_hit();
            return row;
        }
        record_pool_miss();
        Row::from_parts(
            Arc::clone(&ORDERS_SHAPE),
            [Cell::Null, Cell::Null, Cell::Null],
        )
    })
}

#[inline]
pub fn release_orders_row(mut row: Row) {
    if row.len() == 3 {
        for v in row.values_mut() {
            *v = Cell::Null;
        }
        ORDERS_ROW_POOL.with(|pool| {
            let mut p = pool.borrow_mut();
            if p.len() < 128 {
                p.push(row);
            }
        });
    }
}

static NEXT_DOCS_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[inline]
pub(super) fn next_docs_epoch() -> u64 {
    NEXT_DOCS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[inline]
pub fn release_id_title_rows(rows: Vec<Row>) {
    let _ = ID_TITLE_POOL.try_with(|cell| cell.set(Some(rows)));
}

#[inline]
pub(crate) fn take_recycled_id_title_vec() -> Option<Vec<Row>> {
    let out = ID_TITLE_POOL.try_with(|cell| cell.take()).ok().flatten();
    if out.is_some() {
        record_pool_hit();
    } else {
        record_pool_miss();
    }
    out
}

thread_local! {
    static ID_TITLE_POOL: std::cell::Cell<Option<Vec<Row>>> =
        const { std::cell::Cell::new(None) };
    static SINGLE_ID_TITLE_VEC: std::cell::Cell<Vec<Row>> =
        const { std::cell::Cell::new(Vec::new()) };
    static GENERAL_ROW_VEC_POOL: std::cell::RefCell<Option<Vec<Row>>> =
        const { std::cell::RefCell::new(None) };
}

#[inline]
pub fn release_single_id_title_vec(rows: Vec<Row>) {
    if rows.len() == 1 {
        let _ = SINGLE_ID_TITLE_VEC.try_with(|cell| cell.set(rows));
    }
}

#[inline]
pub(crate) fn take_single_id_title_vec_with_arcs(id: &Arc<str>, title: &Arc<str>) -> Vec<Row> {
    let mut v = SINGLE_ID_TITLE_VEC
        .try_with(|cell| cell.take())
        .unwrap_or_default();
    if v.len() == 1 {
        record_pool_hit();
        let shape = shape_id_title();
        let r0 = &mut v[0];
        let matches = r0.shape_arc().is_some_and(|s| Arc::ptr_eq(s, shape))
            && match r0.cells_slice() {
                [Cell::Text(a0), Cell::Text(a1)] => Arc::ptr_eq(a0, id) && Arc::ptr_eq(a1, title),
                _ => false,
            };
        if !matches {
            r0.set_pair_with_shape(
                shape,
                Cell::Text(Arc::clone(id)),
                Cell::Text(Arc::clone(title)),
            );
        }
        return v;
    }
    record_pool_miss();
    vec![row_id_title(id, title)]
}

#[inline]
pub(crate) fn wrap_single_row_vec(row: Row) -> Vec<Row> {
    let mut v = SINGLE_ID_TITLE_VEC
        .try_with(|cell| cell.take())
        .unwrap_or_default();
    if v.capacity() >= 1 {
        record_pool_hit();
        v.clear();
        v.push(row);
        return v;
    }
    record_pool_miss();
    vec![row]
}

#[inline]
pub fn release_general_rows(rows: Vec<Row>) {
    if rows.len() >= 1024 && rows.len() <= 262_144 {
        let _ = GENERAL_ROW_VEC_POOL.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && slot
                    .as_ref()
                    .is_none_or(|prev| prev.capacity() <= rows.capacity())
            {
                *slot = Some(rows);
            }
        });
    }
}

#[inline]
pub(crate) fn take_general_rows() -> Option<Vec<Row>> {
    let out = GENERAL_ROW_VEC_POOL
        .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut s| s.take()))
        .ok()
        .flatten();
    if out.is_some() {
        record_pool_hit();
    } else {
        record_pool_miss();
    }
    out
}

/// Public accessor for acquiring a recycled general `Vec<Row>` buffer from the thread pool.
#[inline]
pub fn acquire_general_rows() -> Option<Vec<Row>> {
    take_general_rows()
}

#[inline]
fn approx_vec_row_bytes(v: &Vec<Row>) -> usize {
    let base = v.capacity() * std::mem::size_of::<Row>();
    let extra: usize = v
        .iter()
        .take(64)
        .map(row_byte_size)
        .sum::<usize>()
        .saturating_mul(v.len().div_ceil(64).max(1));
    base.saturating_add(extra)
}

/// Inspect current thread-local row pool telemetry (`LIN-0321`, `LIN-0351`).
pub fn row_pool_stats() -> RowPoolStats {
    let hits = POOL_HITS.try_with(|c| c.get()).unwrap_or(0);
    let misses = POOL_MISSES.try_with(|c| c.get()).unwrap_or(0);
    let mut retained_vecs = 0usize;
    let mut retained_rows = 0usize;
    let mut retained_bytes_approx = 0usize;

    let _ = ORDERS_ROW_POOL.try_with(|pool| {
        if let Ok(p) = pool.try_borrow()
            && (!p.is_empty() || p.capacity() > 0)
        {
            retained_vecs += usize::from(!p.is_empty());
            retained_rows += p.len();
            retained_bytes_approx += approx_vec_row_bytes(&p);
        }
    });
    let _ = ID_TITLE_POOL.try_with(|cell| {
        if let Some(v) = cell.take() {
            retained_vecs += 1;
            retained_rows += v.len();
            retained_bytes_approx += approx_vec_row_bytes(&v);
            cell.set(Some(v));
        }
    });
    let _ = SINGLE_ID_TITLE_VEC.try_with(|cell| {
        let v = cell.take();
        if v.capacity() > 0 {
            retained_vecs += 1;
            retained_rows += v.len();
            retained_bytes_approx += approx_vec_row_bytes(&v);
        }
        cell.set(v);
    });
    let _ = GENERAL_ROW_VEC_POOL.try_with(|cell| {
        if let Ok(slot) = cell.try_borrow()
            && let Some(ref v) = *slot
        {
            retained_vecs += 1;
            retained_rows += v.len();
            retained_bytes_approx += approx_vec_row_bytes(v);
        }
    });

    RowPoolStats {
        hits,
        misses,
        retained_vecs,
        retained_rows,
        retained_bytes_approx,
    }
}

/// Release all retained thread-local pooled `Vec<Row>` and `Row` buffers on the calling
/// thread, returning approximate freed bytes (`LIN-0322`, `LIN-0352`).
pub fn purge_thread_row_pools() -> usize {
    let mut freed = 0usize;
    let _ = ORDERS_ROW_POOL.try_with(|pool| {
        if let Ok(mut p) = pool.try_borrow_mut() {
            freed += approx_vec_row_bytes(&p);
            *p = Vec::new();
        }
    });
    let _ = ID_TITLE_POOL.try_with(|cell| {
        if let Some(v) = cell.take() {
            freed += approx_vec_row_bytes(&v);
            drop(v);
        }
    });
    let _ = SINGLE_ID_TITLE_VEC.try_with(|cell| {
        let v = cell.take();
        freed += approx_vec_row_bytes(&v);
        drop(v);
    });
    let _ = GENERAL_ROW_VEC_POOL.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(v) = slot.take()
        {
            freed += approx_vec_row_bytes(&v);
            drop(v);
        }
    });
    freed
}

/// Compact inline string storage for strings up to 22 bytes.
///
/// Stores strings inline without heap allocation or atomic refcounts.
/// Combined with `Cell`'s 1-byte enum tag, keeps `size_of::<Cell>()` at exactly 24 bytes.
#[derive(Copy, Clone, Eq)]
pub struct InlineStr {
    len: u8,
    buf: [u8; 22],
}

impl InlineStr {
    pub const MAX_LEN: usize = 22;

    #[inline]
    pub fn try_new(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() > Self::MAX_LEN {
            return None;
        }
        let mut buf = [0u8; 22];
        buf[..b.len()].copy_from_slice(b);
        Some(Self {
            len: b.len() as u8,
            buf,
        })
    }

    #[inline]
    pub fn new_truncate(s: &str) -> Self {
        let b = s.as_bytes();
        let len = b.len().min(Self::MAX_LEN);
        let mut buf = [0u8; 22];
        buf[..len].copy_from_slice(&b[..len]);
        Self {
            len: len as u8,
            buf,
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        let slice = &self.buf[..self.len as usize];
        // SAFETY: Only constructed from valid UTF-8 strings
        unsafe { std::str::from_utf8_unchecked(slice) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl std::ops::Deref for InlineStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for InlineStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for InlineStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.as_str(), f)
    }
}

impl PartialEq for InlineStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // Every constructor zeroes `buf[len..22]`, so fixed-width comparison is exact and branchless.
        self.len == other.len && self.buf == other.buf
    }
}

impl PartialEq<str> for InlineStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for InlineStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl Ord for InlineStr {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for InlineStr {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for InlineStr {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl Serialize for InlineStr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for InlineStr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = InlineStr;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string up to 22 bytes")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                InlineStr::try_new(v).ok_or_else(|| E::custom("string too long for InlineStr"))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum Cell {
    Null,
    /// Arc so projecting / cloning rows does not deep-copy large strings.
    Text(Arc<str>),
    /// Small String Optimization: inline storage for strings <= 22 bytes without heap allocation.
    SmallText(InlineStr),
    Int(i64),
    Float(f64),
    Bool(bool),
    Time(i64),
    /// Dense embedding (L2-normalized by the active embedder).
    Vec(Arc<[f32]>),
}

impl PartialEq for Cell {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Cell::Null, Cell::Null) => true,
            (Cell::Text(a), Cell::Text(b)) => a == b,
            (Cell::SmallText(a), Cell::SmallText(b)) => a == b,
            (Cell::Text(a), Cell::SmallText(b)) => a.as_ref() == b.as_str(),
            (Cell::SmallText(a), Cell::Text(b)) => a.as_str() == b.as_ref(),
            (Cell::Int(a), Cell::Int(b)) => a == b,
            (Cell::Float(a), Cell::Float(b)) => a.to_bits() == b.to_bits(),
            (Cell::Bool(a), Cell::Bool(b)) => a == b,
            (Cell::Time(a), Cell::Time(b)) => a == b,
            (Cell::Vec(a), Cell::Vec(b)) => {
                Arc::ptr_eq(a, b)
                    || (a.len() == b.len()
                        && a.iter().zip(b.iter()).all(|(x, y)| x.to_bits() == y.to_bits()))
            }
            _ => false,
        }
    }
}

impl Eq for Cell {}

impl std::hash::Hash for Cell {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Cell::Null => 0u8.hash(state),
            Cell::Text(s) => {
                1u8.hash(state);
                s.as_ref().hash(state);
            }
            Cell::SmallText(s) => {
                1u8.hash(state);
                s.as_str().hash(state);
            }
            Cell::Int(n) => {
                2u8.hash(state);
                n.hash(state);
            }
            Cell::Float(f) => {
                3u8.hash(state);
                f.to_bits().hash(state);
            }
            Cell::Bool(b) => {
                4u8.hash(state);
                b.hash(state);
            }
            Cell::Time(t) => {
                5u8.hash(state);
                t.hash(state);
            }
            Cell::Vec(v) => {
                6u8.hash(state);
                for x in v.as_ref() {
                    x.to_bits().hash(state);
                }
            }
        }
    }
}

impl Cell {
    pub fn text_arc(s: impl Into<Arc<str>>) -> Self {
        Cell::Text(s.into())
    }

    /// Construct a text cell with Small String Optimization (SSO).
    ///
    /// Strings up to 22 bytes are stored inline without heap allocations or atomic refcounts.
    /// Longer strings are stored in `Arc<str>`.
    pub fn from_text(s: impl AsRef<str>) -> Self {
        let s = s.as_ref();
        if let Some(inline) = InlineStr::try_new(s) {
            Cell::SmallText(inline)
        } else {
            Cell::Text(Arc::from(s))
        }
    }

    /// Construct an inline text cell when `arc` fits within SSO, otherwise share `Arc::clone`.
    #[inline]
    pub fn from_arc_str(arc: &Arc<str>) -> Self {
        if let Some(inline) = InlineStr::try_new(arc.as_ref()) {
            Cell::SmallText(inline)
        } else {
            Cell::Text(Arc::clone(arc))
        }
    }

    /// Construct an inline text cell if `s` fits within 22 bytes.
    #[inline]
    pub fn inline(s: &str) -> Option<Self> {
        InlineStr::try_new(s).map(Cell::SmallText)
    }

    pub fn vec_arc(v: impl Into<Arc<[f32]>>) -> Self {
        Cell::Vec(v.into())
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Cell::Text(s) => Some(s.as_ref()),
            Cell::SmallText(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn text_shared(&self) -> Option<Arc<str>> {
        match self {
            Cell::Text(s) => Some(Arc::clone(s)),
            Cell::SmallText(s) => Some(Arc::from(s.as_str())),
            _ => None,
        }
    }

    /// Zero-copy clone for borrow scenarios: just clone the Arc reference, don't copy data.
    /// For `SmallText`, this copies the 23-byte inline struct without any atomic refcounts.
    #[inline]
    pub fn clone_for_borrow(&self) -> Self {
        match self {
            Cell::Text(s) => Cell::Text(Arc::clone(s)),
            Cell::SmallText(s) => Cell::SmallText(*s),
            Cell::Vec(v) => Cell::Vec(Arc::clone(v)),
            // Other types are Copy, use standard clone
            Cell::Int(n) => Cell::Int(*n),
            Cell::Float(f) => Cell::Float(*f),
            Cell::Bool(b) => Cell::Bool(*b),
            Cell::Time(t) => Cell::Time(*t),
            Cell::Null => Cell::Null,
        }
    }

    pub fn as_vec(&self) -> Option<&[f32]> {
        match self {
            Cell::Vec(v) => Some(v.as_ref()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Cell::Int(n) => Some(*n as f64),
            Cell::Float(n) => Some(*n),
            Cell::Time(n) => Some(*n as f64),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Cell::Int(n) => Some(*n),
            _ => None,
        }
    }

    #[inline]
    pub fn as_i64(&self) -> Option<i64> {
        self.as_int()
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Cell::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_time(&self) -> Option<i64> {
        match self {
            Cell::Time(ms) => Some(*ms),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Cell::Null)
    }

    pub fn compact_into(&self, out: &mut String) {
        use std::fmt::Write;
        match self {
            Cell::Null => out.push_str("null"),
            Cell::Text(s) => {
                let _ = write!(out, "{:?}", s.as_ref());
            }
            Cell::SmallText(s) => {
                let _ = write!(out, "{:?}", s.as_str());
            }
            Cell::Int(n) => {
                let _ = write!(out, "{n}");
            }
            Cell::Float(n) => {
                let _ = write!(out, "{n}");
            }
            Cell::Bool(b) => {
                out.push_str(if *b { "true" } else { "false" });
            }
            Cell::Time(ms) => {
                out.push_str(&fmt_iso_millis(*ms));
            }
            Cell::Vec(v) => {
                let _ = write!(out, "vec[{}]", v.len());
            }
        }
    }

    pub fn compact(&self) -> String {
        let mut out = String::with_capacity(16);
        self.compact_into(&mut out);
        out
    }
}

impl From<&str> for Cell {
    #[inline]
    fn from(s: &str) -> Self {
        Cell::from_text(s)
    }
}

impl From<String> for Cell {
    #[inline]
    fn from(s: String) -> Self {
        Cell::from_text(s)
    }
}

impl From<InlineStr> for Cell {
    #[inline]
    fn from(s: InlineStr) -> Self {
        Cell::SmallText(s)
    }
}

impl From<Arc<str>> for Cell {
    #[inline]
    fn from(s: Arc<str>) -> Self {
        Cell::Text(s)
    }
}

pub use super::row::{Row, Shape};

/// Estimated in-memory byte size of a row (keys + values + container overhead).
#[inline]
pub fn row_byte_size(row: &Row) -> usize {
    let mut total = std::mem::size_of::<Row>() + row.len() * 32;
    for (k, v) in row {
        total += k.len();
        total += match v {
            Cell::Null | Cell::Int(_) | Cell::Float(_) | Cell::Bool(_) | Cell::Time(_) => {
                std::mem::size_of::<Cell>()
            }
            Cell::SmallText(_) => std::mem::size_of::<Cell>(),
            Cell::Text(s) => std::mem::size_of::<Cell>() + s.len(),
            Cell::Vec(vec) => std::mem::size_of::<Cell>() + vec.len() * 4,
        };
    }
    total
}

/// Ergonomics for `match row.cell("col") { Cell::Text(s) => …, Cell::Null => … }`.
pub trait RowExt {
    /// Column value, or [`Cell::Null`] if the key is missing.
    fn cell(&self, key: &str) -> &Cell;
}

impl RowExt for Row {
    fn cell(&self, key: &str) -> &Cell {
        static NULL: Cell = Cell::Null;
        self.get(key).unwrap_or(&NULL)
    }
}

/// Zero-allocation borrowed view over a [`Row`] with typed scalar accessors (`D08`: `LIN-0310`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowView<'a>(pub &'a Row);

impl<'a> RowView<'a> {
    #[inline]
    pub const fn new(row: &'a Row) -> Self {
        Self(row)
    }

    #[inline]
    pub const fn row(&self) -> &'a Row {
        self.0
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
    pub fn get_cell(&self, field: &str) -> Option<&'a Cell> {
        self.0.get_str(field)
    }

    #[inline]
    pub fn get_str(&self, field: &str) -> Option<&'a str> {
        self.0.get_str(field).and_then(Cell::text)
    }

    #[inline]
    pub fn get_i64(&self, field: &str) -> Option<i64> {
        self.0.get_str(field).and_then(Cell::as_i64)
    }

    #[inline]
    pub fn get_f64(&self, field: &str) -> Option<f64> {
        self.0.get_str(field).and_then(Cell::as_f64)
    }

    #[inline]
    pub fn get_bool(&self, field: &str) -> Option<bool> {
        self.0.get_str(field).and_then(Cell::as_bool)
    }

    #[inline]
    pub fn get_time(&self, field: &str) -> Option<i64> {
        self.0.get_str(field).and_then(Cell::as_time)
    }

    #[inline]
    pub fn iter_fields(
        &self,
    ) -> impl ExactSizeIterator<Item = (&'a str, &'a Cell)> + DoubleEndedIterator + 'a {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
}

pub fn compact_row(row: &Row) -> String {
    let mut out = String::with_capacity(64);
    out.push('{');
    let mut first = true;
    for (k, v) in row {
        if !matches!(v, Cell::Null) {
            if !first {
                out.push_str(", ");
            }
            first = false;
            out.push_str(k);
            out.push_str(": ");
            v.compact_into(&mut out);
        }
    }
    out.push('}');
    out
}

pub fn row_text<'a>(row: &'a Row, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Cell::text)
}

#[inline]
fn intern_known_wing(wing: &str) -> Option<Arc<str>> {
    static WING_RAG: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| Arc::from("rag"));
    static WING_SYS: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| Arc::from("sys"));
    static WING_CORE: std::sync::LazyLock<Arc<str>> =
        std::sync::LazyLock::new(|| Arc::from("core"));
    static WING_TEST: std::sync::LazyLock<Arc<str>> =
        std::sync::LazyLock::new(|| Arc::from("test"));
    match wing {
        "rag" => Some(Arc::clone(&WING_RAG)),
        "sys" => Some(Arc::clone(&WING_SYS)),
        "core" => Some(Arc::clone(&WING_CORE)),
        "test" => Some(Arc::clone(&WING_TEST)),
        _ => None,
    }
}

#[inline]
pub(crate) fn empty_arc_str() -> Arc<str> {
    static EMPTY: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| Arc::from(""));
    Arc::clone(&EMPTY)
}

#[inline]
pub(crate) fn cell_arc_or_empty(cell: Option<&Cell>) -> Arc<str> {
    match cell {
        Some(Cell::Text(s)) => Arc::clone(s),
        Some(Cell::SmallText(s)) => {
            if s.is_empty() {
                empty_arc_str()
            } else {
                Arc::from(s.as_str())
            }
        }
        _ => empty_arc_str(),
    }
}

#[inline]
pub(crate) fn intern_wing(wing: Arc<str>) -> Arc<str> {
    if wing.is_empty() {
        return empty_arc_str();
    }
    intern_known_wing(wing.as_ref()).unwrap_or(wing)
}

#[inline]
pub(crate) fn intern_wing_str(wing: &str) -> Arc<str> {
    if wing.is_empty() {
        return empty_arc_str();
    }
    intern_known_wing(wing).unwrap_or_else(|| Arc::from(wing))
}

pub(super) fn docs_hot_field(f: &str) -> bool {
    matches!(f, "id" | "title" | "layer" | "wing")
}

#[inline]
pub(crate) fn shape_id() -> &'static Arc<super::RowShape> {
    static SHAPE: std::sync::LazyLock<Arc<super::RowShape>> =
        std::sync::LazyLock::new(|| Row::shape_of(&["id"]));
    &SHAPE
}

#[inline]
pub(crate) fn shape_id_title() -> &'static Arc<super::RowShape> {
    static SHAPE: std::sync::LazyLock<Arc<super::RowShape>> =
        std::sync::LazyLock::new(|| Row::shape_of(&["id", "title"]));
    &SHAPE
}

#[inline]
pub(super) fn row_id_title(id: &Arc<str>, title: &Arc<str>) -> Row {
    Row::from_pair(
        Arc::clone(shape_id_title()),
        Cell::Text(Arc::clone(id)),
        Cell::Text(Arc::clone(title)),
    )
}

pub(super) fn spo_key(row: &Row) -> Option<(Arc<str>, Arc<str>, Arc<str>)> {
    Some((
        row.get("s").and_then(Cell::text_shared)?,
        row.get("p").and_then(Cell::text_shared)?,
        row.get("o").and_then(Cell::text_shared)?,
    ))
}

pub struct RowProjector<'a> {
    shape: Option<Arc<Shape>>,
    slots: smallvec::SmallVec<[super::row::FieldSlot<'a>; 8]>,
}

impl<'a> RowProjector<'a> {
    #[inline]
    pub fn new(fields: &'a [String]) -> Self {
        if fields.is_empty() {
            return Self {
                shape: None,
                slots: smallvec::SmallVec::new(),
            };
        }
        let shape = if fields.len() == 2
            && ((fields[0] == "id" && fields[1] == "title")
                || (fields[0] == "title" && fields[1] == "id"))
        {
            Arc::clone(shape_id_title())
        } else {
            Row::shape_of(fields)
        };
        let slots = shape
            .names()
            .iter()
            .map(|target| {
                let src = fields
                    .iter()
                    .find(|f| f.as_str() == target.as_str())
                    .map(String::as_str)
                    .unwrap_or("");
                super::row::FieldSlot::new(src)
            })
            .collect();
        Self {
            shape: Some(shape),
            slots,
        }
    }

    #[inline]
    pub fn project(&mut self, row: &Row) -> Row {
        let Some(ref shape) = self.shape else {
            return Row::new();
        };
        Row::from_parts(
            Arc::clone(shape),
            self.slots
                .iter_mut()
                .map(|slot| slot.get(row).map(Cell::clone_for_borrow).unwrap_or(Cell::Null)),
        )
    }
}

/// Owned, lifetime-free counterpart of [`RowProjector`] for `Prepared` and `LazyCursor`.
#[derive(Clone, Debug)]
pub struct OwnedRowProjector {
    shape: Option<Arc<Shape>>,
    /// Slots ordered to match `shape.names()` for `Row::from_parts`.
    sorted_slots: smallvec::SmallVec<[super::row::OwnedFieldSlot; 8]>,
    /// Slots ordered to match the caller's requested field slice (for `ProjectedRow`).
    input_slots: smallvec::SmallVec<[super::row::OwnedFieldSlot; 8]>,
}

impl OwnedRowProjector {
    pub fn new(fields: &[String]) -> Self {
        if fields.is_empty() {
            return Self {
                shape: None,
                sorted_slots: smallvec::SmallVec::new(),
                input_slots: smallvec::SmallVec::new(),
            };
        }
        let shape = if fields.len() == 2
            && ((fields[0] == "id" && fields[1] == "title")
                || (fields[0] == "title" && fields[1] == "id"))
        {
            Arc::clone(shape_id_title())
        } else {
            Row::shape_of(fields)
        };
        let sorted_slots = shape
            .names()
            .iter()
            .map(|target| super::row::OwnedFieldSlot::new(target.as_str()))
            .collect();
        let input_slots = fields
            .iter()
            .map(|f| super::row::OwnedFieldSlot::new(f.as_str()))
            .collect();
        Self {
            shape: Some(shape),
            sorted_slots,
            input_slots,
        }
    }

    #[inline]
    pub fn project(&mut self, row: &Row) -> Row {
        let Some(ref shape) = self.shape else {
            return Row::new();
        };
        Row::from_parts(
            Arc::clone(shape),
            self.sorted_slots
                .iter_mut()
                .map(|slot| slot.get(row).map(Cell::clone_for_borrow).unwrap_or(Cell::Null)),
        )
    }

    #[inline]
    pub fn project_sync(&self, row: &Row) -> Row {
        let Some(ref shape) = self.shape else {
            return Row::new();
        };
        Row::from_parts(
            Arc::clone(shape),
            self.sorted_slots
                .iter()
                .map(|slot| slot.get_sync(row).map(Cell::clone_for_borrow).unwrap_or(Cell::Null)),
        )
    }

    #[inline]
    pub fn project_cells(&mut self, row: &Row) -> smallvec::SmallVec<[Cell; 4]> {
        self.input_slots
            .iter_mut()
            .map(|slot| slot.get(row).map(Cell::clone_for_borrow).unwrap_or(Cell::Null))
            .collect()
    }
}

pub fn project_fields(row: &Row, fields: &[String]) -> Row {
    match fields {
        [] => Row::new(),
        [f0] => {
            let shape = if f0 == "id" {
                Arc::clone(shape_id())
            } else {
                Row::shape_of(fields)
            };
            let c0 = row
                .get_str(f0)
                .map(Cell::clone_for_borrow)
                .unwrap_or(Cell::Null);
            Row::from_single(shape, c0)
        }
        [f0, f1] if f0 != f1 => {
            let shape = if (f0 == "id" && f1 == "title") || (f0 == "title" && f1 == "id") {
                Arc::clone(shape_id_title())
            } else {
                Row::shape_of(fields)
            };
            let c0 = row
                .get_str(f0)
                .map(Cell::clone_for_borrow)
                .unwrap_or(Cell::Null);
            let c1 = row
                .get_str(f1)
                .map(Cell::clone_for_borrow)
                .unwrap_or(Cell::Null);
            if f0 > f1 {
                Row::from_pair(shape, c1, c0)
            } else {
                Row::from_pair(shape, c0, c1)
            }
        }
        [f0, _] => {
            let shape = if f0 == "id" {
                Arc::clone(shape_id())
            } else {
                Row::shape_of(&fields[..1])
            };
            let c0 = row
                .get_str(f0)
                .map(Cell::clone_for_borrow)
                .unwrap_or(Cell::Null);
            Row::from_single(shape, c0)
        }
        _ => {
            let shape = Row::shape_of(fields);
            let names = shape.names();
            Row::from_parts(
                Arc::clone(&shape),
                names.iter().map(|f| {
                    row.get_str(f)
                        .map(Cell::clone_for_borrow)
                        .unwrap_or(Cell::Null)
                }),
            )
        }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn content_hash_arc(body: &str) -> Arc<str> {
    Arc::from(content_hash_inline(body).as_str())
}

#[inline]
pub fn content_hash_inline(body: &str) -> InlineStr {
    let h = fnv1a64(body.as_bytes());
    let mut buf = [0u8; 22];
    buf[0] = b'h';
    buf[1] = b':';
    const PAIRS: [[u8; 2]; 256] = {
        let hex = b"0123456789abcdef";
        let mut pairs = [[0; 2]; 256];
        let mut i = 0;
        while i < pairs.len() {
            pairs[i] = [hex[i >> 4], hex[i & 15]];
            i += 1;
        }
        pairs
    };
    for (pair, byte) in buf[2..18].chunks_exact_mut(2).zip(h.to_be_bytes()) {
        pair.copy_from_slice(&PAIRS[usize::from(byte)]);
    }
    InlineStr { len: 18, buf }
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub(super) struct DocSeed<'a> {
    pub(super) id: &'a str,
    pub(super) uri: &'a str,
    pub(super) title: &'a str,
    pub(super) wing: &'a str,
    pub(super) room: &'a str,
    pub(super) layer: &'a str,
    pub(super) body: &'a str,
    pub(super) snippet: &'a str,
    pub(super) ts: i64,
}

pub(super) fn doc_row(d: DocSeed<'_>) -> Row {
    let mut r = Row::new();
    r.insert_str("id", Cell::text_arc(d.id));
    r.insert_str("uri", Cell::text_arc(d.uri));
    r.insert_str("title", Cell::text_arc(d.title));
    r.insert_str("wing", Cell::text_arc(d.wing));
    r.insert_str("room", Cell::text_arc(d.room));
    r.insert_str("layer", Cell::text_arc(d.layer));
    r.insert_str("body", Cell::text_arc(d.body));
    r.insert_str("hash", Cell::SmallText(content_hash_inline(d.body)));
    r.insert_str("snippet", Cell::text_arc(d.snippet));
    r.insert_str("ts", Cell::Time(d.ts));
    r
}

pub(super) fn user_row(id: &str, email: &str) -> Row {
    let mut r = Row::new();
    r.insert("id", Cell::text_arc(id));
    r.insert("email", Cell::text_arc(email));
    r
}

pub(super) fn order_row(id: &str, user_id: &str, total: f64, ts: i64) -> Row {
    let mut r = Row::new();
    r.insert("id", Cell::text_arc(id));
    r.insert("user_id", Cell::text_arc(user_id));
    r.insert("total", Cell::Float(total));
    r.insert("ts", Cell::Time(ts));
    r
}

fn fmt_iso_millis(ms: i64) -> String {
    let z = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000) as u32;
    let days = z.div_euclid(86_400);
    let tod = z.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let ss = tod % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m, d)
}
