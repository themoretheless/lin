//! Covering indexes (`LIN-0385`), deterministic expression indexes (`LIN-0387`),
//! and generational index visibility state machines (`LIN-0388`).

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::ast::Pred;
use crate::error::{Error, ErrorCode};
use crate::index::{IndexKey, IndexPart, LiveIndex};
use crate::store::{Cell, Row};

#[inline]
fn cell_to_part(cell: &Cell) -> IndexPart {
    LiveIndex::single_cell_key(cell).0.pop().unwrap_or(IndexPart::Null)
}

#[inline]
fn part_to_cell(part: &IndexPart) -> Cell {
    match part {
        IndexPart::Min | IndexPart::Max | IndexPart::Null => Cell::Null,
        IndexPart::Bool(b) => Cell::Bool(*b),
        IndexPart::Int(n) => Cell::Int(*n),
        IndexPart::Num(bits, delta) => {
            // Decode ordered f64 IEEE-754 bucket used by `LiveIndex`:
            // flip all bits if sign bit was 0 (negative float), else flip top bit.
            let raw = if (*bits >> 63) == 0 {
                !*bits
            } else {
                *bits ^ (1u64 << 63)
            };
            let f = f64::from_bits(raw);
            if *delta != 0 {
                let approx = f as i128;
                let exact = approx + (*delta as i128);
                if let Ok(i) = i64::try_from(exact) {
                    return Cell::Int(i);
                }
            }
            Cell::Float(f)
        }
        IndexPart::Time(t) => Cell::Time(*t),
        IndexPart::Text(s) => Cell::Text(Arc::clone(s)),
        IndexPart::SmallText(s) => Cell::SmallText(*s),
    }
}

#[inline]
fn build_index_key(cells: &[Cell]) -> IndexKey {
    let mut parts = SmallVec::with_capacity(cells.len());
    for c in cells {
        parts.push(cell_to_part(c));
    }
    IndexKey(parts)
}

// ============================================================================
// LIN-0385: CoveringIndex (INCLUDE payload columns & index-only scans)
// ============================================================================

/// One posting entry in a [`CoveringIndex`], storing both the base `row_id`
/// and the non-key `INCLUDE` payload cells (`LIN-0385`).
#[derive(Debug, Clone, PartialEq)]
pub struct CoveringEntry {
    pub row_id: usize,
    /// Key cells stored verbatim so `Num`/exact-type round-trips are 100% lossless.
    pub key_cells: SmallVec<[Cell; 2]>,
    /// Non-key payload cells matching `CoveringIndex::include_fields()`.
    pub payload: SmallVec<[Cell; 2]>,
}

/// Structural invariant report for [`CoveringIndex::check_consistency`] (`LIN-0385`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CoveringConsistencyReport {
    pub valid: bool,
    pub distinct_keys: usize,
    pub forward_entries: usize,
    pub reverse_entries: usize,
    pub unsorted_or_duplicate_postings: usize,
    pub payload_arity_mismatches: usize,
    pub forward_reverse_mismatches: usize,
    pub base_table_mismatches: usize,
}

/// Secondary B-Tree index storing included non-key payload cells (`INCLUDE (c1, c2)`)
/// so point and range queries whose projection is covered by `key_fields ∪ include_fields`
/// execute as pure index-only scans without touching the base row table (`LIN-0385`).
#[derive(Debug, Clone)]
pub struct CoveringIndex {
    name: String,
    collection: String,
    key_fields: Vec<String>,
    include_fields: Vec<String>,
    unique: bool,
    pred: Option<Pred>,
    forward: Arc<BTreeMap<IndexKey, Vec<CoveringEntry>>>,
    reverse: FxHashMap<usize, IndexKey>,
    index_only_scans: u64,
}

impl CoveringIndex {
    pub fn new(
        name: impl Into<String>,
        collection: impl Into<String>,
        key_fields: Vec<String>,
        include_fields: Vec<String>,
        unique: bool,
    ) -> Result<Self, Error> {
        if key_fields.is_empty() {
            return Err(Error::check("covering index requires at least one key field"));
        }
        let mut dedup_inc = Vec::with_capacity(include_fields.len());
        for inc in include_fields {
            if !key_fields.contains(&inc) && !dedup_inc.contains(&inc) {
                dedup_inc.push(inc);
            }
        }
        Ok(Self {
            name: name.into(),
            collection: collection.into(),
            key_fields,
            include_fields: dedup_inc,
            unique,
            pred: None,
            forward: Arc::new(BTreeMap::new()),
            reverse: FxHashMap::default(),
            index_only_scans: 0,
        })
    }

    pub fn with_predicate(mut self, pred: Pred) -> Self {
        self.pred = Some(pred);
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    pub fn key_fields(&self) -> &[String] {
        &self.key_fields
    }

    pub fn include_fields(&self) -> &[String] {
        &self.include_fields
    }

    pub fn is_unique(&self) -> bool {
        self.unique
    }

    pub fn len(&self) -> usize {
        self.reverse.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reverse.is_empty()
    }

    pub fn distinct_keys(&self) -> usize {
        self.forward.len()
    }

    pub fn index_only_scans(&self) -> u64 {
        self.index_only_scans
    }

    /// O(1) CoW snapshot of the forward covering B-Tree.
    pub fn clone_snapshot(&self) -> Self {
        Self {
            name: self.name.clone(),
            collection: self.collection.clone(),
            key_fields: self.key_fields.clone(),
            include_fields: self.include_fields.clone(),
            unique: self.unique,
            pred: self.pred.clone(),
            forward: Arc::clone(&self.forward),
            reverse: self.reverse.clone(),
            index_only_scans: self.index_only_scans,
        }
    }

    /// True when every field in `projected_fields` can be satisfied directly from
    /// `key_fields` or `include_fields` without consulting the base row store.
    pub fn covers_projection(&self, projected_fields: &[&str]) -> bool {
        projected_fields.iter().all(|f| {
            self.key_fields.iter().any(|k| k == f) || self.include_fields.iter().any(|inc| inc == f)
        })
    }

    fn extract_entry(&self, row_id: usize, row: &Row) -> (IndexKey, CoveringEntry) {
        let mut key_cells = SmallVec::with_capacity(self.key_fields.len());
        let mut parts = SmallVec::with_capacity(self.key_fields.len());
        for f in &self.key_fields {
            let c = row.get_str(f).cloned().unwrap_or(Cell::Null);
            parts.push(cell_to_part(&c));
            key_cells.push(c);
        }
        let mut payload = SmallVec::with_capacity(self.include_fields.len());
        for inc in &self.include_fields {
            payload.push(row.get_str(inc).cloned().unwrap_or(Cell::Null));
        }
        (
            IndexKey(parts),
            CoveringEntry {
                row_id,
                key_cells,
                payload,
            },
        )
    }

    fn matches_pred(&self, row: &Row) -> bool {
        match &self.pred {
            Some(p) => crate::eval::eval_pred(p, row, crate::store::now_ms()),
            None => true,
        }
    }

    /// Bulk-build the covering index from a slice of rows (`row_id = 0..rows.len()`).
    pub fn build(&mut self, rows: &[Row]) -> Result<(), Error> {
        self.forward = Arc::new(BTreeMap::new());
        self.reverse.clear();
        for (row_id, row) in rows.iter().enumerate() {
            self.insert(row_id, row)?;
        }
        Ok(())
    }

    /// Insert `row` at `row_id` into the covering index.
    pub fn insert(&mut self, row_id: usize, row: &Row) -> Result<(), Error> {
        if self.reverse.contains_key(&row_id) {
            return self.update(row_id, row);
        }
        if !self.matches_pred(row) {
            return Ok(());
        }
        let (key, entry) = self.extract_entry(row_id, row);
        let fwd = Arc::make_mut(&mut self.forward);
        if self.unique
            && let Some(existing) = fwd.get(&key)
            && existing.iter().any(|e| e.row_id != row_id)
        {
            return Err(Error::runtime(format!(
                "unique covering index `{}`: duplicate key",
                self.name
            ))
            .with_code(ErrorCode::UniqueViolation));
        }
        let bucket = fwd.entry(key.clone()).or_default();
        match bucket.binary_search_by_key(&row_id, |e| e.row_id) {
            Ok(pos) => bucket[pos] = entry,
            Err(pos) => bucket.insert(pos, entry),
        }
        self.reverse.insert(row_id, key);
        Ok(())
    }

    /// Maintain key and included payload cells when `row_id` is updated.
    pub fn update(&mut self, row_id: usize, new_row: &Row) -> Result<(), Error> {
        let matches = self.matches_pred(new_row);
        if !matches {
            self.delete(row_id);
            return Ok(());
        }
        let (new_key, new_entry) = self.extract_entry(row_id, new_row);
        if self.unique
            && let Some(existing) = self.forward.get(&new_key)
            && existing.iter().any(|e| e.row_id != row_id)
        {
            return Err(Error::runtime(format!(
                "unique covering index `{}`: duplicate key on update",
                self.name
            ))
            .with_code(ErrorCode::UniqueViolation));
        }
        let fwd = Arc::make_mut(&mut self.forward);
        if let Some(old_key) = self.reverse.remove(&row_id) {
            if old_key == new_key {
                if let Some(bucket) = fwd.get_mut(&old_key) {
                    match bucket.binary_search_by_key(&row_id, |e| e.row_id) {
                        Ok(pos) => bucket[pos] = new_entry,
                        Err(pos) => bucket.insert(pos, new_entry),
                    }
                    self.reverse.insert(row_id, new_key);
                    return Ok(());
                }
            } else if let Some(bucket) = fwd.get_mut(&old_key) {
                if let Ok(pos) = bucket.binary_search_by_key(&row_id, |e| e.row_id) {
                    bucket.remove(pos);
                }
                if bucket.is_empty() {
                    fwd.remove(&old_key);
                }
            }
        }
        let bucket = fwd.entry(new_key.clone()).or_default();
        match bucket.binary_search_by_key(&row_id, |e| e.row_id) {
            Ok(pos) => bucket[pos] = new_entry,
            Err(pos) => bucket.insert(pos, new_entry),
        }
        self.reverse.insert(row_id, new_key);
        Ok(())
    }

    /// Remove `row_id` from the covering index.
    pub fn delete(&mut self, row_id: usize) -> bool {
        let Some(old_key) = self.reverse.remove(&row_id) else {
            return false;
        };
        let fwd = Arc::make_mut(&mut self.forward);
        if let Some(bucket) = fwd.get_mut(&old_key) {
            if let Ok(pos) = bucket.binary_search_by_key(&row_id, |e| e.row_id) {
                bucket.remove(pos);
            }
            if bucket.is_empty() {
                fwd.remove(&old_key);
            }
        }
        true
    }

    /// Direct borrowed posting lookup for an exact composite key.
    pub fn scan_entries_point(&self, key_cells: &[Cell]) -> &[CoveringEntry] {
        let key = build_index_key(key_cells);
        self.forward.get(&key).map(Vec::as_slice).unwrap_or(&[])
    }

    fn materialize_entry_row(&self, entry: &CoveringEntry, projected_fields: &[&str]) -> Row {
        let mut row = Row::new();
        for &field in projected_fields {
            if let Some(k_pos) = self.key_fields.iter().position(|k| k == field) {
                let c = entry.key_cells.get(k_pos).cloned().unwrap_or(Cell::Null);
                row.insert(field.to_string(), c);
            } else if let Some(inc_pos) = self.include_fields.iter().position(|inc| inc == field) {
                let c = entry.payload.get(inc_pos).cloned().unwrap_or(Cell::Null);
                row.insert(field.to_string(), c);
            }
        }
        row
    }

    /// Execute an index-only point lookup, reconstructing projected rows strictly from
    /// key + `INCLUDE` payload cells without touching the base table (`LIN-0385`).
    pub fn point_scan_only(
        &mut self,
        key_cells: &[Cell],
        projected_fields: &[&str],
    ) -> Result<Vec<Row>, Error> {
        if key_cells.len() != self.key_fields.len() {
            return Err(Error::check(format!(
                "covering index `{}` expects {} key fields, got {}",
                self.name,
                self.key_fields.len(),
                key_cells.len()
            )));
        }
        if !self.covers_projection(projected_fields) {
            return Err(Error::check(format!(
                "covering index `{}` does not cover requested projection {:?}",
                self.name, projected_fields
            )));
        }
        self.index_only_scans += 1;
        let key = build_index_key(key_cells);
        let Some(entries) = self.forward.get(&key) else {
            return Ok(Vec::new());
        };
        Ok(entries
            .iter()
            .map(|e| self.materialize_entry_row(e, projected_fields))
            .collect())
    }

    /// Execute an index-only range scan (`lower..upper`) without touching the base row table.
    pub fn range_scan_only(
        &mut self,
        lower: Bound<&[Cell]>,
        upper: Bound<&[Cell]>,
        desc: bool,
        limit: Option<usize>,
        projected_fields: &[&str],
    ) -> Result<Vec<Row>, Error> {
        if !self.covers_projection(projected_fields) {
            return Err(Error::check(format!(
                "covering index `{}` does not cover requested projection {:?}",
                self.name, projected_fields
            )));
        }
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        self.index_only_scans += 1;
        let lo_key = match lower {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(cs) => Bound::Included(build_index_key(cs)),
            Bound::Excluded(cs) => Bound::Excluded(build_index_key(cs)),
        };
        let hi_key = match upper {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(cs) => Bound::Included(build_index_key(cs)),
            Bound::Excluded(cs) => Bound::Excluded(build_index_key(cs)),
        };
        let cap = limit.unwrap_or(16).min(1024);
        let mut out = Vec::with_capacity(cap);
        let range = self.forward.range((lo_key, hi_key));
        if desc {
            'outer_desc: for (_, entries) in range.rev() {
                for entry in entries.iter().rev() {
                    out.push(self.materialize_entry_row(entry, projected_fields));
                    if limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer_desc;
                    }
                }
            }
        } else {
            'outer_asc: for (_, entries) in range {
                for entry in entries {
                    out.push(self.materialize_entry_row(entry, projected_fields));
                    if limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer_asc;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Verify forward/reverse bijection, posting ordering, payload widths, and optional live base rows.
    pub fn check_consistency(&self, base_rows: Option<&[Option<Row>]>) -> CoveringConsistencyReport {
        let mut rep = CoveringConsistencyReport {
            distinct_keys: self.forward.len(),
            reverse_entries: self.reverse.len(),
            ..Default::default()
        };
        for (key, bucket) in self.forward.iter() {
            if bucket.is_empty() {
                rep.forward_reverse_mismatches += 1;
            }
            let mut prev_id: Option<usize> = None;
            for entry in bucket {
                rep.forward_entries += 1;
                if let Some(prev) = prev_id
                    && entry.row_id <= prev
                {
                    rep.unsorted_or_duplicate_postings += 1;
                }
                prev_id = Some(entry.row_id);
                if entry.payload.len() != self.include_fields.len()
                    || entry.key_cells.len() != self.key_fields.len()
                {
                    rep.payload_arity_mismatches += 1;
                }
                if self.reverse.get(&entry.row_id) != Some(key) {
                    rep.forward_reverse_mismatches += 1;
                }
                if let Some(rows) = base_rows {
                    match rows.get(entry.row_id).and_then(Option::as_ref) {
                        Some(base_row) => {
                            let (want_key, want_entry) = self.extract_entry(entry.row_id, base_row);
                            if &want_key != key
                                || want_entry.key_cells != entry.key_cells
                                || want_entry.payload != entry.payload
                            {
                                rep.base_table_mismatches += 1;
                            }
                        }
                        None => {
                            rep.base_table_mismatches += 1;
                        }
                    }
                }
            }
            if self.unique && bucket.len() > 1 {
                rep.unsorted_or_duplicate_postings += 1;
            }
        }
        for (row_id, rev_key) in &self.reverse {
            let present = self
                .forward
                .get(rev_key)
                .is_some_and(|b| b.binary_search_by_key(row_id, |e| e.row_id).is_ok());
            if !present {
                rep.forward_reverse_mismatches += 1;
            }
        }
        rep.valid = rep.unsorted_or_duplicate_postings == 0
            && rep.payload_arity_mismatches == 0
            && rep.forward_reverse_mismatches == 0
            && rep.base_table_mismatches == 0
            && rep.forward_entries == rep.reverse_entries;
        rep
    }
}

// ============================================================================
// LIN-0387: ExpressionIndex & ExprKeySpec
// ============================================================================

/// Deterministic pure key derivation contract for [`ExpressionIndex`] (`LIN-0387`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExprKeySpec {
    /// Unicode lowercase normalization over `target_field` (`LOWER(col)`).
    LowerField,
    /// Leading/trailing whitespace trim over `target_field` (`TRIM(col)`).
    TrimField,
    /// First `usize` Unicode scalar values of `target_field` (`LEFT(col, n)`).
    PrefixChars(usize),
    /// Deterministic floor integer bucket `(val.div_euclid(bucket_width)) * bucket_width`.
    IntBucket(i64),
    /// Deterministic unit-separated concatenation of the named fields.
    ConcatFields(Vec<String>),
}

impl ExprKeySpec {
    /// Evaluate this deterministic expression on `row` (using `target_field` for single-column specs).
    pub fn evaluate_row(&self, target_field: &str, row: &Row) -> Cell {
        match self {
            ExprKeySpec::LowerField => match row.get_str(target_field).and_then(Cell::text) {
                Some(s) => Cell::from_text(s.to_lowercase()),
                None => Cell::Null,
            },
            ExprKeySpec::TrimField => match row.get_str(target_field).and_then(Cell::text) {
                Some(s) => Cell::from_text(s.trim()),
                None => Cell::Null,
            },
            ExprKeySpec::PrefixChars(n) => match row.get_str(target_field).and_then(Cell::text) {
                Some(s) => {
                    let prefix: String = s.chars().take(*n).collect();
                    Cell::from_text(prefix)
                }
                None => Cell::Null,
            },
            ExprKeySpec::IntBucket(width) => {
                let w = (*width).abs().max(1);
                match row.get_str(target_field) {
                    Some(Cell::Int(v)) => Cell::Int(v.div_euclid(w).saturating_mul(w)),
                    Some(Cell::Time(v)) => Cell::Time(v.div_euclid(w).saturating_mul(w)),
                    _ => Cell::Null,
                }
            }
            ExprKeySpec::ConcatFields(fields) => {
                if fields.is_empty() {
                    return Cell::Null;
                }
                let mut out = String::new();
                for (i, f) in fields.iter().enumerate() {
                    let Some(c) = row.get_str(f) else {
                        return Cell::Null;
                    };
                    if matches!(c, Cell::Null) {
                        return Cell::Null;
                    }
                    if i > 0 {
                        out.push('\x1f');
                    }
                    append_scalar_cell_text(&mut out, c);
                }
                Cell::from_text(out)
            }
        }
    }

    /// Normalize a raw scalar value through the expression function (for raw-input lookups).
    pub fn evaluate_scalar(&self, raw: &Cell) -> Cell {
        match self {
            ExprKeySpec::LowerField => match raw.text() {
                Some(s) => Cell::from_text(s.to_lowercase()),
                None => Cell::Null,
            },
            ExprKeySpec::TrimField => match raw.text() {
                Some(s) => Cell::from_text(s.trim()),
                None => Cell::Null,
            },
            ExprKeySpec::PrefixChars(n) => match raw.text() {
                Some(s) => Cell::from_text(s.chars().take(*n).collect::<String>()),
                None => Cell::Null,
            },
            ExprKeySpec::IntBucket(width) => {
                let w = (*width).abs().max(1);
                match raw {
                    Cell::Int(v) => Cell::Int(v.div_euclid(w).saturating_mul(w)),
                    Cell::Time(v) => Cell::Time(v.div_euclid(w).saturating_mul(w)),
                    _ => Cell::Null,
                }
            }
            ExprKeySpec::ConcatFields(_) => raw.clone(),
        }
    }

    /// Build the exact derived key cell for a tuple of component values (`ConcatFields`).
    pub fn evaluate_concat_cells(cells: &[Cell]) -> Cell {
        if cells.is_empty() || cells.iter().any(|c| matches!(c, Cell::Null)) {
            return Cell::Null;
        }
        let mut out = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i > 0 {
                out.push('\x1f');
            }
            append_scalar_cell_text(&mut out, c);
        }
        Cell::from_text(out)
    }
}

fn append_scalar_cell_text(out: &mut String, cell: &Cell) {
    use std::fmt::Write as _;
    match cell {
        Cell::Null => {}
        Cell::Bool(b) => {
            let _ = write!(out, "{b}");
        }
        Cell::Int(i) | Cell::Time(i) => {
            let _ = write!(out, "{i}");
        }
        Cell::Float(f) => {
            let _ = write!(out, "{f}");
        }
        Cell::Text(s) => out.push_str(s),
        Cell::SmallText(s) => out.push_str(s.as_str()),
        Cell::Vec(v) => {
            let _ = write!(out, "vec[{}]", v.len());
        }
    }
}

/// Secondary index maintaining deterministic derived expression keys across row mutations
/// and answering matching predicate lookups (`LIN-0387`).
#[derive(Debug, Clone)]
pub struct ExpressionIndex {
    name: String,
    collection: String,
    target_field: String,
    spec: ExprKeySpec,
    unique: bool,
    forward: Arc<BTreeMap<IndexPart, Vec<usize>>>,
    reverse: FxHashMap<usize, IndexPart>,
}

impl ExpressionIndex {
    pub fn new(
        name: impl Into<String>,
        collection: impl Into<String>,
        target_field: impl Into<String>,
        spec: ExprKeySpec,
        unique: bool,
    ) -> Result<Self, Error> {
        let target_field = target_field.into();
        match &spec {
            ExprKeySpec::IntBucket(w) if *w == 0 => {
                return Err(Error::check("expression index IntBucket width must be non-zero"));
            }
            ExprKeySpec::ConcatFields(fs) if fs.is_empty() => {
                return Err(Error::check(
                    "expression index ConcatFields requires at least one field",
                ));
            }
            ExprKeySpec::LowerField
            | ExprKeySpec::TrimField
            | ExprKeySpec::PrefixChars(_)
            | ExprKeySpec::IntBucket(_)
                if target_field.trim().is_empty() =>
            {
                return Err(Error::check("expression index target_field must be non-empty"));
            }
            _ => {}
        }
        Ok(Self {
            name: name.into(),
            collection: collection.into(),
            target_field,
            spec,
            unique,
            forward: Arc::new(BTreeMap::new()),
            reverse: FxHashMap::default(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    pub fn target_field(&self) -> &str {
        &self.target_field
    }

    pub fn spec(&self) -> &ExprKeySpec {
        &self.spec
    }

    pub fn len(&self) -> usize {
        self.reverse.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reverse.is_empty()
    }

    pub fn distinct_keys(&self) -> usize {
        self.forward.len()
    }

    /// Derive the indexed [`Cell`] for `row`.
    pub fn derive_cell(&self, row: &Row) -> Cell {
        self.spec.evaluate_row(&self.target_field, row)
    }

    /// Bulk-build the expression index over `rows`.
    pub fn build(&mut self, rows: &[Row]) -> Result<(), Error> {
        self.forward = Arc::new(BTreeMap::new());
        self.reverse.clear();
        for (row_id, row) in rows.iter().enumerate() {
            self.insert(row_id, row)?;
        }
        Ok(())
    }

    /// Insert `row` at `row_id`, computing and indexing its derived expression key.
    pub fn insert(&mut self, row_id: usize, row: &Row) -> Result<(), Error> {
        if self.reverse.contains_key(&row_id) {
            return self.update(row_id, row);
        }
        let derived = self.derive_cell(row);
        if matches!(derived, Cell::Null) {
            return Ok(());
        }
        let part = cell_to_part(&derived);
        let fwd = Arc::make_mut(&mut self.forward);
        if self.unique
            && !matches!(part, IndexPart::Null)
            && let Some(existing) = fwd.get(&part)
            && existing.iter().any(|&id| id != row_id)
        {
            return Err(Error::runtime(format!(
                "unique expression index `{}`: duplicate derived key",
                self.name
            ))
            .with_code(ErrorCode::UniqueViolation));
        }
        let list = fwd.entry(part.clone()).or_default();
        if let Err(pos) = list.binary_search(&row_id) {
            list.insert(pos, row_id);
        }
        self.reverse.insert(row_id, part);
        Ok(())
    }

    /// Update derived key on row mutation.
    pub fn update(&mut self, row_id: usize, new_row: &Row) -> Result<(), Error> {
        let derived = self.derive_cell(new_row);
        if matches!(derived, Cell::Null) {
            self.delete(row_id);
            return Ok(());
        }
        let new_part = cell_to_part(&derived);
        if self.unique
            && let Some(existing) = self.forward.get(&new_part)
            && existing.iter().any(|&id| id != row_id)
        {
            return Err(Error::runtime(format!(
                "unique expression index `{}`: duplicate derived key on update",
                self.name
            ))
            .with_code(ErrorCode::UniqueViolation));
        }
        let fwd = Arc::make_mut(&mut self.forward);
        if let Some(old_part) = self.reverse.remove(&row_id) {
            if old_part == new_part {
                self.reverse.insert(row_id, new_part);
                return Ok(());
            }
            if let Some(list) = fwd.get_mut(&old_part) {
                if let Ok(pos) = list.binary_search(&row_id) {
                    list.remove(pos);
                }
                if list.is_empty() {
                    fwd.remove(&old_part);
                }
            }
        }
        let list = fwd.entry(new_part.clone()).or_default();
        if let Err(pos) = list.binary_search(&row_id) {
            list.insert(pos, row_id);
        }
        self.reverse.insert(row_id, new_part);
        Ok(())
    }

    /// Remove `row_id` from the expression index.
    pub fn delete(&mut self, row_id: usize) -> bool {
        let Some(old_part) = self.reverse.remove(&row_id) else {
            return false;
        };
        let fwd = Arc::make_mut(&mut self.forward);
        if let Some(list) = fwd.get_mut(&old_part) {
            if let Ok(pos) = list.binary_search(&row_id) {
                list.remove(pos);
            }
            if list.is_empty() {
                fwd.remove(&old_part);
            }
        }
        true
    }

    /// Answer an equality predicate `expr(row) == derived_value` (e.g. `LOWER(email) == "alice@x.io"`).
    pub fn lookup_derived_eq(&self, derived_value: &Cell) -> Vec<usize> {
        if matches!(derived_value, Cell::Null) {
            return Vec::new();
        }
        let part = cell_to_part(derived_value);
        self.forward.get(&part).cloned().unwrap_or_default()
    }

    /// Apply the expression transform to `raw_probe` first (e.g. bucketizing an `i64` timestamp or
    /// lowercasing/trimming/prefixing a query literal) and return matching `row_id`s.
    pub fn lookup_matching_input(&self, raw_probe: &Cell) -> Vec<usize> {
        let derived = self.spec.evaluate_scalar(raw_probe);
        self.lookup_derived_eq(&derived)
    }

    /// Answer a composite concatenation equality lookup for `ExprKeySpec::ConcatFields`.
    pub fn lookup_concat_eq(&self, component_values: &[Cell]) -> Vec<usize> {
        let derived = ExprKeySpec::evaluate_concat_cells(component_values);
        self.lookup_derived_eq(&derived)
    }

    /// Answer a range lookup over derived keys (`lower..upper`).
    pub fn lookup_derived_range(
        &self,
        lower: Bound<&Cell>,
        upper: Bound<&Cell>,
    ) -> Vec<usize> {
        let lo = match lower {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(c) => Bound::Included(cell_to_part(c)),
            Bound::Excluded(c) => Bound::Excluded(cell_to_part(c)),
        };
        let hi = match upper {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(c) => Bound::Included(cell_to_part(c)),
            Bound::Excluded(c) => Bound::Excluded(cell_to_part(c)),
        };
        let mut out = Vec::new();
        for (_, ids) in self.forward.range((lo, hi)) {
            out.extend_from_slice(ids);
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Reconstruct the derived key `Cell` stored for `row_id`, if indexed.
    pub fn derived_key_of_row(&self, row_id: usize) -> Option<Cell> {
        self.reverse.get(&row_id).map(part_to_cell)
    }
}

// ============================================================================
// LIN-0388: IndexVisibility & IndexVisibilityGen
// ============================================================================

/// Lifecycle visibility state of a secondary index (`LIN-0388`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexVisibility {
    /// Maintained on DML writes, hidden from default query planning unless explicitly opted in.
    Invisible,
    /// Online backfill in progress starting at `start_gen`; maintained on new writes, never planned.
    Building { start_gen: u64 },
    /// Fully built and visible to query snapshots at `query_gen >= since_gen`.
    Visible { since_gen: u64 },
    /// Scheduled for drop; hidden from all planners (even opt-in) and drained once old snapshots close.
    Deprecated,
}

/// Per-query planner options controlling visibility selection (`LIN-0388`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlannerIndexVisibilityOpts {
    /// Snapshot generation of the reader/planner (`db.store.gen`).
    pub query_gen: u64,
    /// Hypothetical/canary testing flag (`use_invisible_indexes = true`).
    pub allow_invisible_opt_in: bool,
}

/// Generational index visibility registry supporting zero-downtime staged builds,
/// snapshot-safe activation (`query_gen >= since_gen`), instant invisible rollback,
/// and safe deprecation (`LIN-0388`).
#[derive(Debug, Clone, Default)]
pub struct IndexVisibilityGen {
    states: BTreeMap<String, IndexVisibility>,
    transition_epoch: u64,
}

impl IndexVisibilityGen {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn transition_epoch(&self) -> u64 {
        self.transition_epoch
    }

    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub fn state(&self, index_name: &str) -> Option<IndexVisibility> {
        self.states.get(index_name).copied()
    }

    /// Register a newly created index in `Invisible` state.
    pub fn register_invisible(&mut self, index_name: impl Into<String>) {
        self.states
            .insert(index_name.into(), IndexVisibility::Invisible);
        self.transition_epoch += 1;
    }

    /// Start background/staged build at `start_gen` (`Invisible | Deprecated | None -> Building`).
    pub fn begin_build(
        &mut self,
        index_name: impl Into<String>,
        start_gen: u64,
    ) -> Result<IndexVisibility, Error> {
        let name = index_name.into();
        if let Some(IndexVisibility::Visible { since_gen }) = self.states.get(&name) {
            return Err(Error::check(format!(
                "index `{name}` is already Visible(since_gen={since_gen}); set_invisible or deprecate before rebuilding"
            )));
        }
        let next = IndexVisibility::Building { start_gen };
        self.states.insert(name, next);
        self.transition_epoch += 1;
        Ok(next)
    }

    /// Publish a completed build so snapshots with `query_gen >= since_gen` can plan over it.
    pub fn activate_visible(
        &mut self,
        index_name: &str,
        since_gen: u64,
    ) -> Result<IndexVisibility, Error> {
        let Some(&cur) = self.states.get(index_name) else {
            return Err(Error::not_found(format!(
                "unknown index `{index_name}` in visibility registry"
            )));
        };
        match cur {
            IndexVisibility::Building { start_gen } if since_gen < start_gen => {
                return Err(Error::check(format!(
                    "cannot activate index `{index_name}` at gen {since_gen} < build start_gen {start_gen}"
                )));
            }
            IndexVisibility::Deprecated => {
                return Err(Error::check(format!(
                    "cannot activate Deprecated index `{index_name}` without rebuilding"
                )));
            }
            _ => {}
        }
        let next = IndexVisibility::Visible { since_gen };
        self.states.insert(index_name.to_string(), next);
        self.transition_epoch += 1;
        Ok(next)
    }

    /// Hide an index from the default planner in O(1) without dropping its data (canary rollback).
    pub fn set_invisible(&mut self, index_name: &str) -> Result<IndexVisibility, Error> {
        let Some(&cur) = self.states.get(index_name) else {
            return Err(Error::not_found(format!(
                "unknown index `{index_name}` in visibility registry"
            )));
        };
        if matches!(cur, IndexVisibility::Building { .. }) {
            return Err(Error::check(format!(
                "cannot mark Building index `{index_name}` as ready Invisible before build finishes"
            )));
        }
        let next = IndexVisibility::Invisible;
        self.states.insert(index_name.to_string(), next);
        self.transition_epoch += 1;
        Ok(next)
    }

    /// Transition an index to `Deprecated` prior to physical drop.
    pub fn deprecate(&mut self, index_name: &str) -> Result<IndexVisibility, Error> {
        if !self.states.contains_key(index_name) {
            return Err(Error::not_found(format!(
                "unknown index `{index_name}` in visibility registry"
            )));
        }
        let next = IndexVisibility::Deprecated;
        self.states.insert(index_name.to_string(), next);
        self.transition_epoch += 1;
        Ok(next)
    }

    /// Remove a `Deprecated` index once `oldest_reader_gen` has advanced past any prior visibility.
    pub fn drop_if_drained(&mut self, index_name: &str) -> Result<(), Error> {
        match self.states.get(index_name) {
            Some(IndexVisibility::Deprecated) => {
                self.states.remove(index_name);
                self.transition_epoch += 1;
                Ok(())
            }
            Some(other) => Err(Error::check(format!(
                "index `{index_name}` must be Deprecated before drop (currently {other:?})"
            ))),
            None => Err(Error::not_found(format!(
                "unknown index `{index_name}` in visibility registry"
            ))),
        }
    }

    /// True if DML writers must maintain this index (`Invisible`, `Building`, `Visible`).
    pub fn should_maintain_on_write(&self, index_name: &str) -> bool {
        matches!(
            self.states.get(index_name),
            Some(
                IndexVisibility::Invisible
                    | IndexVisibility::Building { .. }
                    | IndexVisibility::Visible { .. }
            )
        )
    }

    /// True if the query planner may select `index_name` under `opts`.
    pub fn is_planner_visible(
        &self,
        index_name: &str,
        opts: PlannerIndexVisibilityOpts,
    ) -> bool {
        match self.states.get(index_name).copied() {
            Some(IndexVisibility::Visible { since_gen }) => opts.query_gen >= since_gen,
            Some(IndexVisibility::Invisible) => opts.allow_invisible_opt_in,
            Some(IndexVisibility::Building { .. } | IndexVisibility::Deprecated) | None => false,
        }
    }

    /// Return all index names eligible for planning under `opts` in deterministic order.
    pub fn selectable_indexes(&self, opts: PlannerIndexVisibilityOpts) -> Vec<&str> {
        self.states
            .keys()
            .map(String::as_str)
            .filter(|name| self.is_planner_visible(name, opts))
            .collect()
    }
}
