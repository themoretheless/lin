//! Named schema constraints (`UNIQUE`, `CHECK`, `NOT NULL`, `FOREIGN KEY`), configurable
//! `NULL` distinctness (`Distinct` vs `NotDistinct`), declarative `CHECK` predicates,
//! validation modes (`Immediate`, `Deferred`, `Novalidate`), online two-phase constraint
//! staging (`StagedConstraintMigration`), and chunked `ValidationProgressReceipt`s
//! (`D11`: `LIN-0421`..`LIN-0423`, `LIN-0429`, `LIN-0430`, `LIN-0432`).

use std::fmt;
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::ast::Pred;
use crate::catalog::Catalog;
use crate::error::{Error, ErrorCode};
use crate::eval::eval_pred;
use crate::exec::Db;
use crate::store::{Cell, Row, now_ms, row_text};

// ============================================================================
// 1. LIN-0422 — Configurable NULL Distinctness Policy
// ============================================================================

/// Policy governing how `NULL` (absent or `Cell::Null`) key values are compared in `UNIQUE`
/// constraints (`LIN-0422`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum NullDistinctness {
    /// SQL-standard `NULLS DISTINCT`: any tuple containing at least one `NULL` component is
    /// considered distinct from every other tuple, allowing multiple `NULL` rows.
    #[default]
    Distinct,
    /// `NULLS NOT DISTINCT`: `NULL` compares equal to `NULL`, permitting at most one `NULL`
    /// tuple per unique key combination.
    NotDistinct,
}

impl fmt::Display for NullDistinctness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NullDistinctness::Distinct => f.write_str("nulls distinct"),
            NullDistinctness::NotDistinct => f.write_str("nulls not distinct"),
        }
    }
}

// ============================================================================
// 2. LIN-0423 — Declarative CHECK Predicates
// ============================================================================

/// Compiled declarative `CHECK (<pred>)` constraint predicate (`LIN-0423`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckConstraint {
    pub expr_src: String,
    pub pred: Pred,
}

impl Serialize for CheckConstraint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct CheckWire<'a> {
            expr_src: &'a str,
        }
        CheckWire {
            expr_src: &self.expr_src,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CheckConstraint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct CheckWire {
            expr_src: String,
        }
        let w = CheckWire::deserialize(deserializer)?;
        CheckConstraint::compile(w.expr_src).map_err(serde::de::Error::custom)
    }
}

impl CheckConstraint {
    /// Parse and compile a declarative predicate expression via [`crate::parse_pred`].
    pub fn compile(expr_src: impl Into<String>) -> Result<Self, Error> {
        let src = expr_src.into();
        let pred = crate::parse_pred(&src)?;
        Ok(Self {
            expr_src: src,
            pred,
        })
    }

    /// Construct from an already-parsed [`Pred`].
    pub fn from_pred(pred: Pred, expr_src: impl Into<String>) -> Self {
        let s = expr_src.into();
        let expr_src = if s.is_empty() { pred.to_string() } else { s };
        Self { expr_src, pred }
    }

    /// Evaluate this `CHECK` predicate on `row` at timestamp `now`.
    #[inline]
    pub fn evaluate_row(&self, row: &Row, now: i64) -> bool {
        eval_pred(&self.pred, row, now)
    }
}

// ============================================================================
// 3. LIN-0429 — Constraint Validation Mode
// ============================================================================

/// Enforcement timing and historical scan policy for a [`NamedConstraint`] (`LIN-0429`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ConstraintValidationMode {
    /// Validate historical rows when added and enforce immediately on every DML statement.
    #[default]
    Immediate,
    /// Validate historical rows when added and defer enforcement to transaction commit boundary.
    Deferred,
    /// Do not scan existing historical rows when added; enforce immediately on new/updated rows.
    Novalidate,
}

impl fmt::Display for ConstraintValidationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstraintValidationMode::Immediate => f.write_str("immediate"),
            ConstraintValidationMode::Deferred => f.write_str("deferred"),
            ConstraintValidationMode::Novalidate => f.write_str("novalidate"),
        }
    }
}

// ============================================================================
// 4. LIN-0421 — Named Schema Constraints
// ============================================================================

/// Specific constraint rule variant inside [`NamedConstraint`] (`LIN-0421`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstraintKind {
    Unique {
        fields: Vec<String>,
        null_distinctness: NullDistinctness,
        partial_pred: Option<Pred>,
    },
    Check(CheckConstraint),
    NotNull {
        field: String,
    },
    ForeignKey {
        field: String,
        ref_collection: String,
        ref_field: String,
    },
}

#[derive(Serialize, Deserialize)]
enum ConstraintKindWire {
    Unique {
        fields: Vec<String>,
        null_distinctness: NullDistinctness,
        #[serde(default)]
        partial_pred_src: Option<String>,
    },
    Check(CheckConstraint),
    NotNull {
        field: String,
    },
    ForeignKey {
        field: String,
        ref_collection: String,
        ref_field: String,
    },
}

impl Serialize for ConstraintKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ConstraintKind::Unique {
                fields,
                null_distinctness,
                partial_pred,
            } => ConstraintKindWire::Unique {
                fields: fields.clone(),
                null_distinctness: *null_distinctness,
                partial_pred_src: partial_pred.as_ref().map(ToString::to_string),
            }
            .serialize(serializer),
            ConstraintKind::Check(chk) => ConstraintKindWire::Check(chk.clone()).serialize(serializer),
            ConstraintKind::NotNull { field } => ConstraintKindWire::NotNull {
                field: field.clone(),
            }
            .serialize(serializer),
            ConstraintKind::ForeignKey {
                field,
                ref_collection,
                ref_field,
            } => ConstraintKindWire::ForeignKey {
                field: field.clone(),
                ref_collection: ref_collection.clone(),
                ref_field: ref_field.clone(),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ConstraintKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match ConstraintKindWire::deserialize(deserializer)? {
            ConstraintKindWire::Unique {
                fields,
                null_distinctness,
                partial_pred_src,
            } => {
                let partial_pred = partial_pred_src
                    .map(|s| crate::parse_pred(&s).map_err(serde::de::Error::custom))
                    .transpose()?;
                Ok(ConstraintKind::Unique {
                    fields,
                    null_distinctness,
                    partial_pred,
                })
            }
            ConstraintKindWire::Check(chk) => Ok(ConstraintKind::Check(chk)),
            ConstraintKindWire::NotNull { field } => Ok(ConstraintKind::NotNull { field }),
            ConstraintKindWire::ForeignKey {
                field,
                ref_collection,
                ref_field,
            } => Ok(ConstraintKind::ForeignKey {
                field,
                ref_collection,
                ref_field,
            }),
        }
    }
}

/// Named schema constraint attached to a collection in [`Catalog`] (`LIN-0421`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedConstraint {
    pub name: String,
    pub collection: String,
    pub kind: ConstraintKind,
    pub mode: ConstraintValidationMode,
    pub validated: bool,
}

impl NamedConstraint {
    pub fn unique(
        name: impl Into<String>,
        collection: impl Into<String>,
        fields: Vec<String>,
        null_distinctness: NullDistinctness,
    ) -> Self {
        Self {
            name: name.into(),
            collection: collection.into(),
            kind: ConstraintKind::Unique {
                fields,
                null_distinctness,
                partial_pred: None,
            },
            mode: ConstraintValidationMode::Immediate,
            validated: true,
        }
    }

    pub fn check(
        name: impl Into<String>,
        collection: impl Into<String>,
        expr_src: impl Into<String>,
    ) -> Result<Self, Error> {
        let chk = CheckConstraint::compile(expr_src)?;
        Ok(Self {
            name: name.into(),
            collection: collection.into(),
            kind: ConstraintKind::Check(chk),
            mode: ConstraintValidationMode::Immediate,
            validated: true,
        })
    }

    pub fn not_null(
        name: impl Into<String>,
        collection: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            collection: collection.into(),
            kind: ConstraintKind::NotNull {
                field: field.into(),
            },
            mode: ConstraintValidationMode::Immediate,
            validated: true,
        }
    }

    pub fn foreign_key(
        name: impl Into<String>,
        collection: impl Into<String>,
        field: impl Into<String>,
        ref_collection: impl Into<String>,
        ref_field: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            collection: collection.into(),
            kind: ConstraintKind::ForeignKey {
                field: field.into(),
                ref_collection: ref_collection.into(),
                ref_field: ref_field.into(),
            },
            mode: ConstraintValidationMode::Immediate,
            validated: true,
        }
    }

    pub fn with_mode(mut self, mode: ConstraintValidationMode) -> Self {
        self.mode = mode;
        if mode == ConstraintValidationMode::Novalidate {
            self.validated = false;
        }
        self
    }

    pub fn with_partial_pred(mut self, pred: Pred) -> Self {
        if let ConstraintKind::Unique {
            ref mut partial_pred,
            ..
        } = self.kind
        {
            *partial_pred = Some(pred);
        }
        self
    }
}

// ============================================================================
// Canonical Key & Row Evaluation Helpers
// ============================================================================

/// Encode the unique key tuple of `row` under `(fields, null_distinctness, partial_pred)`.
///
/// Returns `None` when the row is excluded from uniqueness checking (either filtered out by
/// `partial_pred`, or containing at least one `Null` key column under `NullDistinctness::Distinct`).
pub fn encode_unique_tuple_key(
    row: &Row,
    fields: &[String],
    null_distinctness: NullDistinctness,
    partial_pred: Option<&Pred>,
    now: i64,
) -> Option<Vec<u8>> {
    if let Some(pred) = partial_pred
        && !eval_pred(pred, row, now)
    {
        return None;
    }
    let mut out = Vec::with_capacity(fields.len() * 12);
    for (idx, fname) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(0x1F);
        }
        let cell = row.get(fname.as_str()).unwrap_or(&Cell::Null);
        match cell {
            Cell::Null => match null_distinctness {
                NullDistinctness::Distinct => return None,
                NullDistinctness::NotDistinct => out.push(0u8),
            },
            Cell::Bool(b) => {
                out.push(1u8);
                out.push(u8::from(*b));
            }
            Cell::Int(n) => {
                out.push(2u8);
                out.extend_from_slice(&(*n as f64).to_bits().to_be_bytes());
                // Disambiguate large integers above 2^53 that share an f64 representation:
                if n.unsigned_abs() >= (1u64 << 53) {
                    out.push(0xFE);
                    out.extend_from_slice(&n.to_be_bytes());
                } else if *n == 0 {
                    // Canonicalize +0 / -0
                    let len = out.len();
                    out[len - 8..len].copy_from_slice(&0.0f64.to_bits().to_be_bytes());
                }
            }
            Cell::Float(x) => {
                if x.is_nan() {
                    match null_distinctness {
                        NullDistinctness::Distinct => return None,
                        NullDistinctness::NotDistinct => out.push(0u8),
                    }
                } else {
                    out.push(2u8);
                    let norm = if *x == 0.0 { 0.0 } else { *x };
                    out.extend_from_slice(&norm.to_bits().to_be_bytes());
                }
            }
            Cell::Time(ms) => {
                out.push(3u8);
                out.extend_from_slice(&ms.to_be_bytes());
            }
            Cell::Text(s) => {
                out.push(4u8);
                out.extend_from_slice(&(s.len() as u32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Cell::SmallText(s) => {
                out.push(4u8);
                let bytes = s.as_str().as_bytes();
                out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                out.extend_from_slice(bytes);
            }
            Cell::Vec(v) => {
                out.push(5u8);
                out.extend_from_slice(&(v.len() as u32).to_be_bytes());
                for f in v.iter() {
                    out.extend_from_slice(&f.to_bits().to_be_bytes());
                }
            }
        }
    }
    Some(out)
}

fn fk_cell_exists_in_db(db: &Db, ref_col: &str, ref_field: &str, cell: &Cell) -> bool {
    if let Some(txt) = cell.text() {
        if db.store.is_disk_backed(ref_col) {
            return db.store.disk_has_key(ref_col, ref_field, txt);
        }
        if ref_field == "id" {
            return db.store.get_by_id(ref_col, txt).is_some();
        }
    }
    let rows = db.store.collection(ref_col);
    rows.iter()
        .any(|r| r.get(ref_field).is_some_and(|c| c == cell))
}

fn format_violation_error(c: &NamedConstraint, row: &Row, detail: String) -> Error {
    let row_id = row_text(row, "id").unwrap_or("<new>");
    let (code, field_opt) = match &c.kind {
        ConstraintKind::Unique { fields, .. } => (
            ErrorCode::UniqueViolation,
            (fields.len() == 1).then(|| fields[0].clone()),
        ),
        ConstraintKind::Check(_) => (ErrorCode::CheckSchema, None),
        ConstraintKind::NotNull { field } => (ErrorCode::CheckSchema, Some(field.clone())),
        ConstraintKind::ForeignKey { field, .. } => (ErrorCode::FkViolation, Some(field.clone())),
    };
    let mut err = Error::runtime(format!(
        "constraint `{}` violated on `{}` (row id={row_id}): {detail}",
        c.name, c.collection
    ))
    .with_code(code)
    .with_collection(c.collection.clone())
    .with_constraint(c.name.clone());
    if let Some(f) = field_opt {
        err = err.with_field(f);
    }
    err
}

/// Validate that a `NamedConstraint`'s collection, fields, and predicate match `cat`.
pub fn validate_constraint_schema(c: &NamedConstraint, cat: &Catalog) -> Result<(), Error> {
    if c.name.trim().is_empty() {
        return Err(Error::check("constraint name cannot be empty")
            .with_code(ErrorCode::CheckSchema));
    }
    if cat.constraints.contains_key(&c.name) {
        return Err(Error::check(format!(
            "constraint `{}` already exists",
            c.name
        ))
        .with_code(ErrorCode::CheckSchema)
        .with_constraint(c.name.clone()));
    }
    let col = cat.collection(&c.collection).ok_or_else(|| {
        Error::missing_schema(format!("unknown collection: {}", c.collection))
            .with_collection(c.collection.clone())
            .with_constraint(c.name.clone())
    })?;

    match &c.kind {
        ConstraintKind::Unique {
            fields,
            partial_pred,
            ..
        } => {
            if fields.is_empty() {
                return Err(Error::check(format!(
                    "unique constraint `{}` requires at least one field",
                    c.name
                ))
                .with_code(ErrorCode::CheckSchema)
                .with_constraint(c.name.clone()));
            }
            for f in fields {
                if col.field(f).is_none() {
                    return Err(Error::check(format!(
                        "unknown field `{}.{f}` in constraint `{}`",
                        c.collection, c.name
                    ))
                    .with_code(ErrorCode::CheckSchema)
                    .with_collection(c.collection.clone())
                    .with_field(f.clone())
                    .with_constraint(c.name.clone()));
                }
            }
            if let Some(pred) = partial_pred {
                crate::check::check_pred_on_collection(pred, &c.collection, cat)?;
            }
        }
        ConstraintKind::Check(chk) => {
            crate::check::check_pred_on_collection(&chk.pred, &c.collection, cat)?;
        }
        ConstraintKind::NotNull { field } => {
            if col.field(field).is_none() {
                return Err(Error::check(format!(
                    "unknown field `{}.{field}` in constraint `{}`",
                    c.collection, c.name
                ))
                .with_code(ErrorCode::CheckSchema)
                .with_collection(c.collection.clone())
                .with_field(field.clone())
                .with_constraint(c.name.clone()));
            }
        }
        ConstraintKind::ForeignKey {
            field,
            ref_collection,
            ref_field,
        } => {
            if col.field(field).is_none() {
                return Err(Error::check(format!(
                    "unknown field `{}.{field}` in constraint `{}`",
                    c.collection, c.name
                ))
                .with_code(ErrorCode::CheckSchema)
                .with_collection(c.collection.clone())
                .with_field(field.clone())
                .with_constraint(c.name.clone()));
            }
            let ref_col = cat.collection(ref_collection).ok_or_else(|| {
                Error::missing_schema(format!(
                    "unknown referenced collection `{ref_collection}` in constraint `{}`",
                    c.name
                ))
                .with_collection(ref_collection.clone())
                .with_constraint(c.name.clone())
            })?;
            if ref_col.field(ref_field).is_none() {
                return Err(Error::check(format!(
                    "unknown referenced field `{ref_collection}.{ref_field}` in constraint `{}`",
                    c.name
                ))
                .with_code(ErrorCode::CheckSchema)
                .with_collection(ref_collection.clone())
                .with_field(ref_field.clone())
                .with_constraint(c.name.clone()));
            }
        }
    }
    Ok(())
}

/// Enforce immediate (`Immediate` and `Novalidate`, plus `Deferred` when `!in_explicit_tx`)
/// named constraints on a slice of newly built/updated rows for `collection`.
///
/// `replacing_idxs` lists the store row indices being updated in-place (empty for `insert`).
pub(crate) fn check_write_constraints(
    db: &Db,
    collection: &str,
    candidate_rows: &[Row],
    replacing_idxs: &[usize],
    in_explicit_tx: bool,
    now: i64,
) -> Result<(), Error> {
    if db.catalog.constraints.is_empty() || candidate_rows.is_empty() {
        return Ok(());
    }
    let now = if now == 0 { now_ms() } else { now };
    let replaced_set: FxHashSet<usize> = replacing_idxs.iter().copied().collect();

    for c in db.catalog.constraints.values() {
        if c.collection != collection {
            continue;
        }
        if c.mode == ConstraintValidationMode::Deferred && in_explicit_tx {
            continue;
        }
        match &c.kind {
            ConstraintKind::NotNull { field } => {
                for row in candidate_rows {
                    match row.get(field.as_str()) {
                        None | Some(Cell::Null) => {
                            return Err(format_violation_error(
                                c,
                                row,
                                format!("field `{field}` must not be null"),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            ConstraintKind::Check(chk) => {
                for row in candidate_rows {
                    if !chk.evaluate_row(row, now) {
                        return Err(format_violation_error(
                            c,
                            row,
                            format!("CHECK ({}) evaluated to false", chk.expr_src),
                        ));
                    }
                }
            }
            ConstraintKind::ForeignKey {
                field,
                ref_collection,
                ref_field,
            } => {
                for row in candidate_rows {
                    let Some(cell) = row.get(field.as_str()) else {
                        continue;
                    };
                    if matches!(cell, Cell::Null) {
                        continue;
                    }
                    if cell.text().is_some_and(str::is_empty) {
                        continue;
                    }
                    // Also allow self-reference within the same candidate batch!
                    let in_batch = ref_collection == collection
                        && candidate_rows
                            .iter()
                            .any(|r| r.get(ref_field.as_str()) == Some(cell));
                    if !in_batch && !fk_cell_exists_in_db(db, ref_collection, ref_field, cell) {
                        return Err(format_violation_error(
                            c,
                            row,
                            format!(
                                "foreign key `{collection}.{field}` -> `{ref_collection}.{ref_field}` missing target {}",
                                cell.compact()
                            ),
                        ));
                    }
                }
            }
            ConstraintKind::Unique {
                fields,
                null_distinctness,
                partial_pred,
            } => {
                let mut batch_keys: FxHashSet<Vec<u8>> =
                    FxHashSet::with_capacity_and_hasher(candidate_rows.len(), Default::default());
                let existing = db.store.collection(collection);
                let mut existing_keys: Option<FxHashSet<Vec<u8>>> = None;

                for row in candidate_rows {
                    let Some(k) = encode_unique_tuple_key(
                        row,
                        fields,
                        *null_distinctness,
                        partial_pred.as_ref(),
                        now,
                    ) else {
                        continue;
                    };
                    if !batch_keys.insert(k.clone()) {
                        return Err(format_violation_error(
                            c,
                            row,
                            format!("duplicate key on [{}] ({null_distinctness})", fields.join(", ")),
                        ));
                    }
                    let ex_set = existing_keys.get_or_insert_with(|| {
                        let mut set = FxHashSet::with_capacity_and_hasher(
                            existing.len(),
                            Default::default(),
                        );
                        for (idx, ex_row) in existing.iter().enumerate() {
                            if replaced_set.contains(&idx) {
                                continue;
                            }
                            if let Some(ek) = encode_unique_tuple_key(
                                ex_row,
                                fields,
                                *null_distinctness,
                                partial_pred.as_ref(),
                                now,
                            ) {
                                set.insert(ek);
                            }
                        }
                        set
                    });
                    if ex_set.contains(&k) {
                        return Err(format_violation_error(
                            c,
                            row,
                            format!("duplicate key on [{}] ({null_distinctness})", fields.join(", ")),
                        ));
                    }
                }
            }
        }
    }

    // Also check if updating parent key fields breaks any incoming named ForeignKey constraint!
    if !replacing_idxs.is_empty() {
        let existing_rows = db.store.collection(collection);
        check_incoming_named_fks_on_parent_change(
            db,
            collection,
            replacing_idxs,
            existing_rows,
            Some(candidate_rows),
            in_explicit_tx,
        )?;
    }
    Ok(())
}

/// Check incoming named `ForeignKey` constraints when deleting or mutating parent rows.
pub(crate) fn check_delete_constraints(
    db: &Db,
    collection: &str,
    deleting_idxs: &[usize],
    in_explicit_tx: bool,
) -> Result<(), Error> {
    if db.catalog.constraints.is_empty() || deleting_idxs.is_empty() {
        return Ok(());
    }
    let existing_rows = db.store.collection(collection);
    check_incoming_named_fks_on_parent_change(
        db,
        collection,
        deleting_idxs,
        existing_rows,
        None,
        in_explicit_tx,
    )
}

fn check_incoming_named_fks_on_parent_change(
    db: &Db,
    parent_collection: &str,
    target_idxs: &[usize],
    parent_rows: &[Row],
    replacement_rows: Option<&[Row]>,
    in_explicit_tx: bool,
) -> Result<(), Error> {
    let target_set: FxHashSet<usize> = target_idxs.iter().copied().collect();
    for c in db.catalog.constraints.values() {
        if c.mode == ConstraintValidationMode::Deferred && in_explicit_tx {
            continue;
        }
        let ConstraintKind::ForeignKey {
            field,
            ref_collection,
            ref_field,
        } = &c.kind
        else {
            continue;
        };
        if ref_collection != parent_collection {
            continue;
        }
        // Collect parent keys that are leaving and not retained by another parent row or replacement.
        let mut removed_vals: Vec<&Cell> = Vec::new();
        for (pos, &idx) in target_idxs.iter().enumerate() {
            let Some(old_row) = parent_rows.get(idx) else {
                continue;
            };
            let Some(old_val) = old_row.get(ref_field.as_str()) else {
                continue;
            };
            if matches!(old_val, Cell::Null) {
                continue;
            }
            let kept_in_replacement = replacement_rows
                .and_then(|reps| reps.get(pos))
                .and_then(|r| r.get(ref_field.as_str()))
                .is_some_and(|nv| nv == old_val);
            if kept_in_replacement {
                continue;
            }
            let kept_elsewhere = parent_rows
                .iter()
                .enumerate()
                .any(|(i, r)| !target_set.contains(&i) && r.get(ref_field.as_str()) == Some(old_val));
            if !kept_elsewhere {
                removed_vals.push(old_val);
            }
        }
        if removed_vals.is_empty() {
            continue;
        }
        let child_rows = db.store.collection(&c.collection);
        let same_col = c.collection == parent_collection;
        for (ci, child_row) in child_rows.iter().enumerate() {
            if same_col && target_set.contains(&ci) && replacement_rows.is_none() {
                continue;
            }
            let effective_child = if same_col
                && let Some(reps) = replacement_rows
                && let Some(pos) = target_idxs.iter().position(|&ti| ti == ci)
            {
                &reps[pos]
            } else {
                child_row
            };
            if let Some(cval) = effective_child.get(field.as_str())
                && removed_vals.iter().any(|rv| *rv == cval)
            {
                return Err(format_violation_error(
                    c,
                    effective_child,
                    format!(
                        "foreign key `{}.{field}` -> `{parent_collection}.{ref_field}` still references {}",
                        c.collection,
                        cval.compact()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Validate all `Deferred` constraints across the database at a transaction commit boundary (`LIN-0429`).
pub(crate) fn verify_deferred_constraints(db: &Db) -> Result<(), Error> {
    if !db
        .catalog
        .constraints
        .values()
        .any(|c| c.mode == ConstraintValidationMode::Deferred)
    {
        return Ok(());
    }
    let now = now_ms();
    for c in db.catalog.constraints.values() {
        if c.mode != ConstraintValidationMode::Deferred {
            continue;
        }
        verify_full_constraint(db, c, now)?;
    }
    Ok(())
}

/// Full-collection validation of a single [`NamedConstraint`], returning the first offending row error.
pub fn verify_full_constraint(db: &Db, c: &NamedConstraint, now: i64) -> Result<(), Error> {
    let rows = db.store.collection(&c.collection);
    match &c.kind {
        ConstraintKind::NotNull { field } => {
            for row in rows {
                if matches!(row.get(field.as_str()), None | Some(Cell::Null)) {
                    return Err(format_violation_error(
                        c,
                        row,
                        format!("field `{field}` must not be null"),
                    ));
                }
            }
        }
        ConstraintKind::Check(chk) => {
            for row in rows {
                if !chk.evaluate_row(row, now) {
                    return Err(format_violation_error(
                        c,
                        row,
                        format!("CHECK ({}) evaluated to false", chk.expr_src),
                    ));
                }
            }
        }
        ConstraintKind::ForeignKey {
            field,
            ref_collection,
            ref_field,
        } => {
            for row in rows {
                let Some(cell) = row.get(field.as_str()) else {
                    continue;
                };
                if matches!(cell, Cell::Null) || cell.text().is_some_and(str::is_empty) {
                    continue;
                }
                if !fk_cell_exists_in_db(db, ref_collection, ref_field, cell) {
                    return Err(format_violation_error(
                        c,
                        row,
                        format!(
                            "foreign key `{}.{field}` -> `{ref_collection}.{ref_field}` missing target {}",
                            c.collection,
                            cell.compact()
                        ),
                    ));
                }
            }
        }
        ConstraintKind::Unique {
            fields,
            null_distinctness,
            partial_pred,
        } => {
            let mut seen: FxHashSet<Vec<u8>> =
                FxHashSet::with_capacity_and_hasher(rows.len(), Default::default());
            for row in rows {
                if let Some(k) = encode_unique_tuple_key(
                    row,
                    fields,
                    *null_distinctness,
                    partial_pred.as_ref(),
                    now,
                ) && !seen.insert(k)
                {
                    return Err(format_violation_error(
                        c,
                        row,
                        format!("duplicate key on [{}] ({null_distinctness})", fields.join(", ")),
                    ));
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// 5. LIN-0430 & LIN-0432 — StagedConstraintMigration & ValidationProgressReceipt
// ============================================================================

/// Single offending row diagnostic captured in [`ValidationProgressReceipt::first_violations`] (`LIN-0432`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConstraintViolationRecord {
    pub row_index: usize,
    pub row_id: Option<String>,
    pub constraint_name: String,
    pub message: String,
}

/// Structured progress and completion receipt emitted during chunked constraint validation (`LIN-0432`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationProgressReceipt {
    pub constraint_name: String,
    pub collection: String,
    pub scanned_rows: usize,
    pub valid_rows: usize,
    pub violation_count: usize,
    pub first_violations: Vec<ConstraintViolationRecord>,
    pub elapsed_us: u64,
    pub completed: bool,
}

/// Lifecycle state of an online two-phase [`StagedConstraintMigration`] (`LIN-0430`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StagedConstraintPhase {
    AddedNotValid,
    Validating { cursor: usize },
    ReadyToValidate,
    Validated,
    FailedValidation { violations: usize },
}

const DEFAULT_MAX_FIRST_VIOLATIONS: usize = 16;

/// Online two-phase constraint staging coordinator (`AddNotValid` → chunked backfill validation
/// → `MarkValidated`) integrated with [`Db`] and [`Catalog`] (`LIN-0430`, `LIN-0432`).
#[derive(Debug, Clone)]
pub struct StagedConstraintMigration {
    constraint_name: String,
    collection: String,
    phase: StagedConstraintPhase,
    cursor: usize,
    scanned_rows: usize,
    valid_rows: usize,
    violation_count: usize,
    first_violations: Vec<ConstraintViolationRecord>,
    max_first_violations: usize,
    cumulative_elapsed_us: u64,
    unique_seen: FxHashMap<Vec<u8>, usize>,
    observed_gen: Option<u64>,
}

impl StagedConstraintMigration {
    /// Phase 1 (`AddNotValid`): register `constraint` on `db` in `Novalidate` (`validated = false`)
    /// mode so new/updated writes are immediately guarded without blocking on historical rows.
    pub fn add_not_valid(db: &mut Db, mut constraint: NamedConstraint) -> Result<Self, Error> {
        constraint.mode = ConstraintValidationMode::Novalidate;
        constraint.validated = false;
        let name = constraint.name.clone();
        let col = constraint.collection.clone();
        db.add_constraint(constraint)?;
        Ok(Self {
            constraint_name: name,
            collection: col,
            phase: StagedConstraintPhase::AddedNotValid,
            cursor: 0,
            scanned_rows: 0,
            valid_rows: 0,
            violation_count: 0,
            first_violations: Vec::new(),
            max_first_violations: DEFAULT_MAX_FIRST_VIOLATIONS,
            cumulative_elapsed_us: 0,
            unique_seen: FxHashMap::default(),
            observed_gen: None,
        })
    }

    pub(crate) fn new_inspector(constraint_name: String, collection: String) -> Self {
        Self {
            constraint_name,
            collection,
            phase: StagedConstraintPhase::AddedNotValid,
            cursor: 0,
            scanned_rows: 0,
            valid_rows: 0,
            violation_count: 0,
            first_violations: Vec::new(),
            max_first_violations: DEFAULT_MAX_FIRST_VIOLATIONS,
            cumulative_elapsed_us: 0,
            unique_seen: FxHashMap::default(),
            observed_gen: None,
        }
    }

    pub fn with_max_first_violations(mut self, max_violations: usize) -> Self {
        self.max_first_violations = max_violations.max(1);
        self
    }

    pub fn constraint_name(&self) -> &str {
        &self.constraint_name
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    pub fn phase(&self) -> StagedConstraintPhase {
        self.phase
    }

    /// Reset accumulated scan state (e.g. after backfilling/fixing historical violating rows)
    /// so chunked validation can be re-executed cleanly before [`Self::mark_validated`].
    pub fn reset_validation(&mut self) {
        self.cursor = 0;
        self.scanned_rows = 0;
        self.valid_rows = 0;
        self.violation_count = 0;
        self.first_violations.clear();
        self.cumulative_elapsed_us = 0;
        self.unique_seen.clear();
        self.observed_gen = None;
        self.phase = StagedConstraintPhase::AddedNotValid;
    }

    /// Phase 2: validate up to `chunk_size` historical rows starting at the current cursor and
    /// emit a structured [`ValidationProgressReceipt`] (`LIN-0430`, `LIN-0432`).
    pub fn validate_chunk(
        &mut self,
        db: &Db,
        chunk_size: usize,
    ) -> Result<ValidationProgressReceipt, Error> {
        if chunk_size == 0 {
            return Err(Error::check("validation chunk_size must be >= 1"));
        }
        let t0 = Instant::now();
        let c = db
            .catalog
            .constraints
            .get(&self.constraint_name)
            .ok_or_else(|| {
                Error::not_found(format!(
                    "staged constraint `{}` not found in catalog",
                    self.constraint_name
                ))
            })?;

        let rows = db.store.collection(&self.collection);
        let total_rows = rows.len();
        let cur_gen = db.r#gen();
        if let Some(prev_gen) = self.observed_gen {
            if prev_gen != cur_gen {
                self.cursor = 0;
                self.scanned_rows = 0;
                self.valid_rows = 0;
                self.violation_count = 0;
                self.first_violations.clear();
                self.unique_seen.clear();
                self.observed_gen = Some(cur_gen);
            }
        } else {
            self.observed_gen = Some(cur_gen);
        }
        let end = (self.cursor + chunk_size).min(total_rows);
        let now = now_ms();

        for row_idx in self.cursor..end {
            let row = &rows[row_idx];
            self.scanned_rows += 1;
            let violation_msg: Option<String> = match &c.kind {
                ConstraintKind::NotNull { field } => {
                    if matches!(row.get(field.as_str()), None | Some(Cell::Null)) {
                        Some(format!("field `{field}` is null"))
                    } else {
                        None
                    }
                }
                ConstraintKind::Check(chk) => {
                    if !chk.evaluate_row(row, now) {
                        Some(format!("CHECK ({}) evaluated to false", chk.expr_src))
                    } else {
                        None
                    }
                }
                ConstraintKind::ForeignKey {
                    field,
                    ref_collection,
                    ref_field,
                } => match row.get(field.as_str()) {
                    None | Some(Cell::Null) => None,
                    Some(cell) if cell.text().is_some_and(str::is_empty) => None,
                    Some(cell) => {
                        if fk_cell_exists_in_db(db, ref_collection, ref_field, cell) {
                            None
                        } else {
                            Some(format!(
                                "missing foreign key target `{ref_collection}.{ref_field}` = {}",
                                cell.compact()
                            ))
                        }
                    }
                },
                ConstraintKind::Unique {
                    fields,
                    null_distinctness,
                    partial_pred,
                } => match encode_unique_tuple_key(
                    row,
                    fields,
                    *null_distinctness,
                    partial_pred.as_ref(),
                    now,
                ) {
                    None => None,
                    Some(key) => {
                        if let Some(&first_idx) = self.unique_seen.get(&key) {
                            Some(format!(
                                "duplicate unique key on [{}] (conflicts with row index {first_idx})",
                                fields.join(", ")
                            ))
                        } else {
                            self.unique_seen.insert(key, row_idx);
                            None
                        }
                    }
                },
            };

            if let Some(msg) = violation_msg {
                self.violation_count += 1;
                if self.first_violations.len() < self.max_first_violations {
                    self.first_violations.push(ConstraintViolationRecord {
                        row_index: row_idx,
                        row_id: row_text(row, "id").map(str::to_owned),
                        constraint_name: self.constraint_name.clone(),
                        message: msg,
                    });
                }
            } else {
                self.valid_rows += 1;
            }
        }

        self.cursor = end;
        let chunk_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.cumulative_elapsed_us = self.cumulative_elapsed_us.saturating_add(chunk_us);
        let completed = self.cursor >= total_rows;

        self.phase = if !completed {
            StagedConstraintPhase::Validating {
                cursor: self.cursor,
            }
        } else if self.violation_count == 0 {
            StagedConstraintPhase::ReadyToValidate
        } else {
            StagedConstraintPhase::FailedValidation {
                violations: self.violation_count,
            }
        };

        Ok(ValidationProgressReceipt {
            constraint_name: self.constraint_name.clone(),
            collection: self.collection.clone(),
            scanned_rows: self.scanned_rows,
            valid_rows: self.valid_rows,
            violation_count: self.violation_count,
            first_violations: self.first_violations.clone(),
            elapsed_us: self.cumulative_elapsed_us,
            completed,
        })
    }

    /// Run chunked validation to completion, returning the receipt for every chunk.
    pub fn validate_all_batched(
        &mut self,
        db: &Db,
        chunk_size: usize,
    ) -> Result<Vec<ValidationProgressReceipt>, Error> {
        let mut receipts = Vec::new();
        loop {
            let receipt = self.validate_chunk(db, chunk_size)?;
            let done = receipt.completed;
            receipts.push(receipt);
            if done {
                break;
            }
        }
        Ok(receipts)
    }

    /// Phase 3 (`MarkValidated`): promote the staged constraint to `validated = true` and
    /// `target_mode` (`Immediate` or `Deferred`) once all historical rows have passed validation.
    pub fn mark_validated(
        &mut self,
        db: &mut Db,
        target_mode: ConstraintValidationMode,
    ) -> Result<ValidationProgressReceipt, Error> {
        if let Some(policy) = db.capability_policy() {
            policy.check_stmt_allowed("ddl", Some(&self.collection))?;
        }
        if db.is_read_only() || db.is_follower() {
            return Err(Error::permission_denied(
                "cannot mark constraint validated on a read-only or follower database",
            ));
        }
        if target_mode == ConstraintValidationMode::Novalidate {
            return Err(Error::check(
                "mark_validated requires Immediate or Deferred target mode",
            ));
        }
        // Catch up if any rows were appended or if concurrent writes invalidated an earlier scan.
        if self.observed_gen.is_some() && self.observed_gen != Some(db.r#gen()) {
            self.reset_validation();
        }
        let total_rows = db.store.collection(&self.collection).len();
        while self.cursor < total_rows || self.observed_gen.is_none() {
            let step = (total_rows.saturating_sub(self.cursor)).max(1);
            let receipt = self.validate_chunk(db, step)?;
            if receipt.completed {
                break;
            }
        }

        if self.violation_count > 0 {
            let first_hint = self
                .first_violations
                .first()
                .map(|v| format!(" (first at row {}: {})", v.row_index, v.message))
                .unwrap_or_default();
            return Err(Error::runtime(format!(
                "cannot mark constraint `{}` validated: {} violation(s) found{first_hint}",
                self.constraint_name, self.violation_count
            ))
            .with_code(ErrorCode::CheckSchema)
            .with_collection(self.collection.clone())
            .with_constraint(self.constraint_name.clone()));
        }

        let updated = {
            let c = db
                .catalog
                .constraints
                .get_mut(&self.constraint_name)
                .ok_or_else(|| {
                    Error::not_found(format!(
                        "staged constraint `{}` not found in catalog",
                        self.constraint_name
                    ))
                })?;
            c.validated = true;
            c.mode = target_mode;
            c.clone()
        };
        db.persist_schema_constraint(updated)?;
        self.phase = StagedConstraintPhase::Validated;

        Ok(ValidationProgressReceipt {
            constraint_name: self.constraint_name.clone(),
            collection: self.collection.clone(),
            scanned_rows: self.scanned_rows,
            valid_rows: self.valid_rows,
            violation_count: 0,
            first_violations: Vec::new(),
            elapsed_us: self.cumulative_elapsed_us,
            completed: true,
        })
    }
}
