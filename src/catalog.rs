use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::ast::{Decl, Pred, Query, Source, Step, TypeExpr, Value};
use crate::constraints::{NamedConstraint, validate_constraint_schema};
use crate::error::{Error, ErrorCode};
use crate::row::FromCell;
use crate::scalars::{BinaryPayload, Decimal128, DurationVal, ScalarKind, UuidVal};
use crate::store::{Cell, Row};

/// Explicit nullability policy for a schema field (`D13`: `LIN-0493`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FieldNullability {
    #[default]
    Nullable,
    NonNull,
}

impl FieldNullability {
    #[inline]
    pub const fn is_non_null(self) -> bool {
        matches!(self, FieldNullability::NonNull)
    }

    #[inline]
    pub const fn is_nullable(self) -> bool {
        matches!(self, FieldNullability::Nullable)
    }
}

/// Union scalar type (`SmallVec<[ScalarKind; 4]>`) allowing a field to hold values of any
/// listed scalar member (`D13`: `LIN-0494`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnionType(pub SmallVec<[ScalarKind; 4]>);

impl Serialize for UnionType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for UnionType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = Vec::<ScalarKind>::deserialize(deserializer)?;
        Ok(UnionType(SmallVec::from_vec(v)))
    }
}

impl UnionType {
    /// Construct a normalized `UnionType` from an iterator of [`ScalarKind`]s.
    pub fn new(kinds: impl IntoIterator<Item = ScalarKind>) -> Result<Self, Error> {
        let mut out: SmallVec<[ScalarKind; 4]> = SmallVec::new();
        for k in kinds {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        if out.is_empty() {
            return Err(
                Error::check("union type requires at least one scalar member")
                    .with_code(ErrorCode::CheckType),
            );
        }
        Ok(Self(out))
    }

    /// Parse a slice of type member names (`["i64", "text", "bool"]`) into a `UnionType`.
    pub fn from_names<S: AsRef<str>>(names: &[S]) -> Result<Self, Error> {
        let mut out: SmallVec<[ScalarKind; 4]> = SmallVec::new();
        for raw in names {
            let n = raw.as_ref().trim();
            let k = ScalarKind::from_name(n).ok_or_else(|| {
                Error::check(format!("unknown union member scalar type: {n}"))
                    .with_code(ErrorCode::CheckType)
            })?;
            if !out.contains(&k) {
                out.push(k);
            }
        }
        if out.is_empty() {
            return Err(
                Error::check("union type requires at least one scalar member")
                    .with_code(ErrorCode::CheckType),
            );
        }
        Ok(Self(out))
    }

    #[inline]
    pub fn as_slice(&self) -> &[ScalarKind] {
        &self.0
    }

    #[inline]
    pub fn contains(&self, kind: ScalarKind) -> bool {
        self.0.contains(&kind)
    }

    #[inline]
    pub fn has_textish(&self) -> bool {
        self.0.iter().any(|k| {
            matches!(
                k,
                ScalarKind::Text
                    | ScalarKind::Id
                    | ScalarKind::Uri
                    | ScalarKind::Rel
                    | ScalarKind::Decimal
                    | ScalarKind::Binary
                    | ScalarKind::Uuid
            )
        })
    }

    #[inline]
    pub fn has_numeric(&self) -> bool {
        self.0
            .iter()
            .any(|k| matches!(k, ScalarKind::I64 | ScalarKind::F64))
    }

    /// Check whether a runtime [`Cell`] satisfies any member of this union (`LIN-0494`).
    pub fn matches_cell(&self, cell: &Cell) -> bool {
        if matches!(cell, Cell::Null) {
            return false;
        }
        self.0.iter().any(|kind| match kind {
            ScalarKind::Text | ScalarKind::Id | ScalarKind::Uri | ScalarKind::Rel => {
                cell.text().is_some()
            }
            ScalarKind::I64 => matches!(cell, Cell::Int(_)),
            ScalarKind::F64 => matches!(cell, Cell::Float(f) if f.is_finite()),
            ScalarKind::Bool => matches!(cell, Cell::Bool(_)),
            ScalarKind::Time => matches!(cell, Cell::Time(_)),
            ScalarKind::Dur => {
                matches!(cell, Cell::Int(_) | Cell::Time(_))
                    || cell.text().is_some_and(|s| DurationVal::parse(s).is_ok())
            }
            ScalarKind::Decimal => cell
                .text()
                .is_some_and(|s| Decimal128::parse(s).is_ok()),
            ScalarKind::Binary => BinaryPayload::from_cell(cell).is_ok(),
            ScalarKind::Uuid => UuidVal::from_cell(cell).is_ok(),
        })
    }

    /// Check whether an AST [`Value`] satisfies any member of this union (`LIN-0494`).
    pub fn matches_ast_value(&self, value: &Value, cat: &Catalog) -> bool {
        match value {
            Value::Param(_) => true,
            Value::Int(_) => self.contains(ScalarKind::I64),
            Value::Float(f) => f.is_finite() && self.contains(ScalarKind::F64),
            Value::Bool(_) => self.contains(ScalarKind::Bool),
            Value::Timestamp(_) | Value::Now | Value::NowMinus(_) => {
                self.contains(ScalarKind::Time)
            }
            Value::Duration(_) => self.contains(ScalarKind::Dur) || self.contains(ScalarKind::I64),
            Value::String(s) => {
                if self.0.iter().any(|k| {
                    matches!(
                        k,
                        ScalarKind::Text | ScalarKind::Id | ScalarKind::Uri | ScalarKind::Rel
                    )
                }) {
                    return true;
                }
                self.0.iter().any(|k| match k {
                    ScalarKind::Decimal => Decimal128::parse(s).is_ok(),
                    ScalarKind::Binary => {
                        s.strip_prefix("b64:")
                            .is_some_and(|b| BinaryPayload::from_base64(b).is_ok())
                            || s.strip_prefix("hex:")
                                .or_else(|| s.strip_prefix("0x"))
                                .is_some_and(|h| BinaryPayload::from_hex(h).is_ok())
                    }
                    ScalarKind::Uuid => UuidVal::parse(s).is_ok(),
                    ScalarKind::Dur => DurationVal::parse(s).is_ok(),
                    _ => false,
                })
            }
            Value::Name(n) => {
                if cat.rel(n).is_some() {
                    self.contains(ScalarKind::Rel) || self.contains(ScalarKind::Text)
                } else {
                    false
                }
            }
        }
    }
}

impl fmt::Display for UnionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, k) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(" | ")?;
            }
            f.write_str(k.name())?;
        }
        Ok(())
    }
}

/// Catalog and collection validation mode (`D13`: `LIN-0495`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SchemaMode {
    /// Default backwards-compatible mode: plain fields are nullable and dynamic `Row` helpers
    /// preserve `v0.7.1` permissive behavior.
    #[default]
    Permissive,
    /// Rejects undeclared extra fields and missing/`Null` `NonNull` fields with structured
    /// [`ErrorCode`] diagnostics.
    Strict,
}

impl fmt::Display for SchemaMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchemaMode::Permissive => f.write_str("permissive"),
            SchemaMode::Strict => f.write_str("strict"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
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

impl Type {
    pub fn name(self) -> &'static str {
        match self {
            Type::Text => "text",
            Type::I64 => "i64",
            Type::F64 => "f64",
            Type::Bool => "bool",
            Type::Time => "time",
            Type::Dur => "dur",
            Type::Id => "id",
            Type::Uri => "uri",
            Type::Rel => "rel",
            Type::Var => "var",
            Type::Vec => "vec",
        }
    }

    pub fn is_textish(self) -> bool {
        matches!(self, Type::Text | Type::Var)
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Type::I64 | Type::F64)
    }

    pub fn from_name(n: &str) -> Option<Self> {
        match n {
            "text" => Some(Type::Text),
            "i64" => Some(Type::I64),
            "f64" => Some(Type::F64),
            "bool" => Some(Type::Bool),
            "time" => Some(Type::Time),
            "dur" => Some(Type::Dur),
            "id" => Some(Type::Id),
            "uri" => Some(Type::Uri),
            "rel" => Some(Type::Rel),
            "var" => Some(Type::Var),
            "vec" => Some(Type::Vec),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldInfo {
    pub ty: Type,
    pub fts: bool,
    pub unique: bool,
    pub nullability: FieldNullability,
    pub union: Option<UnionType>,
}

impl FieldInfo {
    #[inline]
    pub const fn simple(ty: Type, fts: bool, unique: bool) -> Self {
        Self {
            ty,
            fts,
            unique,
            nullability: FieldNullability::Nullable,
            union: None,
        }
    }

    #[inline]
    pub const fn is_non_null(&self) -> bool {
        self.nullability.is_non_null()
    }

    #[inline]
    pub const fn is_nullable(&self) -> bool {
        self.nullability.is_nullable()
    }

    pub fn type_display(&self) -> String {
        let base = match &self.union {
            Some(u) => u.to_string(),
            None => self.ty.name().to_string(),
        };
        if self.is_non_null() {
            format!("{base}!")
        } else {
            base
        }
    }

    /// Validate a single [`Cell`] against this field's nullability, union, or scalar type.
    pub fn validate_cell(&self, collection: &str, field: &str, cell: &Cell) -> Result<(), Error> {
        if matches!(cell, Cell::Null) {
            if self.is_non_null() {
                return Err(Error::check(format!(
                    "non-null field `{collection}.{field}` cannot be null"
                ))
                .with_code(ErrorCode::CheckSchema)
                .with_collection(collection)
                .with_field(field));
            }
            return Ok(());
        }
        if let Some(ref u) = self.union {
            if !u.matches_cell(cell) {
                return Err(Error::check(format!(
                    "type mismatch on `{collection}.{field}`: expected {u}, got {}",
                    cell.compact()
                ))
                .with_code(ErrorCode::CheckType)
                .with_collection(collection)
                .with_field(field));
            }
            return Ok(());
        }
        let ok = match (cell, self.ty) {
            (Cell::Vec(_), Type::Vec) => true,
            (
                Cell::Text(_) | Cell::SmallText(_),
                Type::Text | Type::Var | Type::Id | Type::Uri | Type::Rel,
            ) => true,
            (Cell::Int(_), Type::I64 | Type::F64 | Type::Time | Type::Dur | Type::Var) => true,
            (Cell::Float(f), Type::F64 | Type::Var) => f.is_finite(),
            (Cell::Bool(_), Type::Bool | Type::Var) => true,
            (Cell::Time(_), Type::Time | Type::Dur | Type::Var) => true,
            _ => false,
        };
        if !ok {
            return Err(Error::check(format!(
                "type mismatch on `{collection}.{field}`: expected {}, got {}",
                self.ty.name(),
                cell.compact()
            ))
            .with_code(ErrorCode::CheckType)
            .with_collection(collection)
            .with_field(field));
        }
        Ok(())
    }
}

/// Encode a [`FieldInfo`] back into the canonical compact `ColSnap` type string,
/// preserving union types (`a|b`), embedding model tags, and `NonNull` (`!`) annotations (`A-06`).
pub(crate) fn field_info_to_snap_str(info: &FieldInfo, embed_id: &str) -> String {
    let mut s = if let Some(ref u) = info.union {
        let parts: Vec<&str> = u.0.iter().map(|k| k.name()).collect();
        parts.join("|")
    } else if info.ty == Type::Vec {
        format!("vec@{embed_id}")
    } else {
        info.ty.name().to_string()
    };
    if info.is_non_null() {
        s.push('!');
    }
    s
}

pub fn field_info_from_type_expr(fname: &str, ty_expr: &TypeExpr) -> Result<FieldInfo, Error> {
    match ty_expr {
        TypeExpr::Annotated { inner, nullable } => {
            let mut info = field_info_from_type_expr(fname, inner)?;
            info.nullability = if *nullable {
                FieldNullability::Nullable
            } else {
                FieldNullability::NonNull
            };
            Ok(info)
        }
        TypeExpr::Union(parts) => {
            let u = UnionType::from_names(parts)?;
            let fts = u.contains(ScalarKind::Text);
            Ok(FieldInfo {
                ty: Type::Var,
                fts,
                unique: fname == "id" || fname == "uri",
                nullability: FieldNullability::Nullable,
                union: Some(u),
            })
        }
        TypeExpr::Named(n) => {
            if let Some(ty) = Type::from_name(n) {
                Ok(FieldInfo {
                    ty,
                    fts: ty == Type::Text,
                    unique: fname == "id" || fname == "uri",
                    nullability: FieldNullability::Nullable,
                    union: None,
                })
            } else if let Some(sk) = ScalarKind::from_name(n) {
                let ty = sk.to_catalog_type();
                let union = matches!(sk, ScalarKind::Decimal | ScalarKind::Binary | ScalarKind::Uuid)
                    .then(|| UnionType(smallvec::smallvec![sk]));
                Ok(FieldInfo {
                    ty,
                    fts: false,
                    unique: fname == "id" || fname == "uri",
                    nullability: FieldNullability::Nullable,
                    union,
                })
            } else {
                Err(Error::new(format!("unknown type: {n}")).with_code(ErrorCode::CheckType))
            }
        }
        TypeExpr::Vec { dim, .. } => {
            if *dim <= 0 {
                return Err(Error::new("vec dim must be positive").with_code(ErrorCode::CheckType));
            }
            Ok(FieldInfo {
                ty: Type::Vec,
                fts: false,
                unique: false,
                nullability: FieldNullability::Nullable,
                union: None,
            })
        }
    }
}

#[derive(Debug, Clone)]
pub struct Collection {
    pub name: String,
    pub append_only: bool,
    pub schema_mode: Option<SchemaMode>,
    pub fields: BTreeMap<String, FieldInfo>,
    /// Applied as the first `Filter` on reads from this collection.
    pub filter: Option<Pred>,
    pub filter_src: Option<String>,
}

impl Collection {
    pub fn has_fts(&self) -> bool {
        self.fields.values().any(|f| f.fts)
    }

    pub fn has_vec(&self) -> bool {
        self.fields.values().any(|f| f.ty == Type::Vec)
    }

    pub fn field(&self, name: &str) -> Option<&FieldInfo> {
        self.fields.get(name)
    }

    #[inline]
    pub fn effective_schema_mode(&self, cat: &Catalog) -> SchemaMode {
        if self.schema_mode == Some(SchemaMode::Strict) || cat.schema_mode == SchemaMode::Strict {
            SchemaMode::Strict
        } else {
            SchemaMode::Permissive
        }
    }

    #[inline]
    pub fn has_extended_validation(&self, cat: &Catalog) -> bool {
        self.effective_schema_mode(cat) == SchemaMode::Strict
            || self
                .fields
                .values()
                .any(|f| f.is_non_null() || f.union.is_some())
    }

    /// Validate a full `Row` (`is_update_patch = false`) or update patch (`is_update_patch = true`)
    /// against this collection's [`SchemaMode`], [`FieldNullability`], and [`UnionType`] rules
    /// (`LIN-0493`, `LIN-0494`, `LIN-0495`).
    pub fn validate_row(
        &self,
        row: &Row,
        mode: SchemaMode,
        is_update_patch: bool,
    ) -> Result<(), Error> {
        for (k, cell) in row {
            match self.fields.get(k) {
                Some(info) => {
                    info.validate_cell(&self.name, k, cell)?;
                }
                None => {
                    // System content `hash` on `body`-bearing collections is auto-computed.
                    if k == "hash" && self.fields.contains_key("body") {
                        continue;
                    }
                    if mode == SchemaMode::Strict {
                        return Err(Error::check(format!(
                            "strict schema violation: undeclared field `{}.{k}`",
                            self.name
                        ))
                        .with_code(ErrorCode::CheckSchema)
                        .with_collection(self.name.clone())
                        .with_field(k.clone()));
                    }
                }
            }
        }
        if !is_update_patch {
            for (fname, info) in &self.fields {
                if info.is_non_null() && matches!(row.get(fname.as_str()), None | Some(Cell::Null))
                {
                    return Err(Error::check(format!(
                        "non-null field `{}.{fname}` cannot be missing or null",
                        self.name
                    ))
                    .with_code(ErrorCode::CheckSchema)
                    .with_collection(self.name.clone())
                    .with_field(fname.clone()));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Rel {
    pub name: String,
    pub stub: bool,
    pub reverse_of: Option<String>,
    pub from_col: Option<String>,
    pub to_col: Option<String>,
    pub fields: BTreeMap<String, FieldInfo>,
}

#[derive(Debug, Clone)]
pub struct Fk {
    pub from_col: String,
    pub from_field: String,
    pub to_col: String,
    pub to_field: String,
    /// Declared with `fk ...` in this session. Such declarations are not persisted, so
    /// they stay out of [`catalog_hash`]: the stored hash must match on reopen.
    pub session: bool,
}

#[derive(Debug, Clone)]
pub struct Guard {
    pub collection: String,
    pub field: String,
    pub pred: Pred,
    /// Declared with `guard ...` in this session (not persisted, not hashed).
    pub session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDef {
    pub collection: String,
    pub unique: bool,
    pub fields: Vec<String>,
    /// Partial index predicate - only index rows where this pred is true
    pub pred: Option<Pred>,

    /// Bitmap index mode - use bitset instead of BTreeMap for low-cardinality columns
    /// Automatically detected when field has <= 16 distinct values
    pub bitmap_card_field: Option<String>,
}

impl IndexDef {
    pub fn label(&self) -> String {
        format!("{}[{}]", self.collection, self.fields.join(","))
    }
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub collections: BTreeMap<String, Collection>,
    pub rels: BTreeMap<String, Rel>,
    pub fks: Vec<Fk>,
    pub guards: Vec<Guard>,
    pub indexes: BTreeMap<String, IndexDef>,
    pub owned: BTreeMap<String, Vec<(String, FieldInfo)>>,
    pub constraints: BTreeMap<String, NamedConstraint>,
    pub schema_mode: SchemaMode,
    pub embed_id: String,
    cached_hash_u64: u64,
    cached_runtime_hash_u64: u64,
    cached_hash_hex: Arc<str>,
}

impl Catalog {
    #[inline]
    pub fn hash_u64(&self) -> u64 {
        self.cached_hash_u64
    }

    /// Runtime catalog hash including session-scoped `fks` and `guards` (`A-10`).
    #[inline]
    pub fn runtime_hash_u64(&self) -> u64 {
        self.cached_runtime_hash_u64
    }

    #[inline]
    pub fn hash_str(&self) -> &str {
        &self.cached_hash_hex
    }

    #[inline]
    pub fn schema_mode(&self) -> SchemaMode {
        self.schema_mode
    }

    pub fn set_schema_mode(&mut self, mode: SchemaMode) {
        self.schema_mode = mode;
        self.refresh_hash();
    }

    pub fn set_embed_id(&mut self, embed_id: impl Into<String>) {
        self.embed_id = embed_id.into();
        self.refresh_hash();
    }

    pub fn refresh_hash(&mut self) {
        let u = compute_catalog_hash_u64(self);
        self.cached_hash_u64 = u;
        self.cached_runtime_hash_u64 = compute_runtime_catalog_hash_u64(u, self);
        self.cached_hash_hex = Arc::from(format!("h:{u:016x}"));
    }
    pub fn collection(&self, name: &str) -> Option<&Collection> {
        self.collections.get(name)
    }

    pub fn rel(&self, name: &str) -> Option<&Rel> {
        self.rels.get(name)
    }

    /// Underlying edge relation and how many times the traversal direction flips to reach it.
    /// A `reverse` alias may itself point at another alias, so resolving a single level would
    /// walk an alias that owns no edges. For a relation that is not an alias the name comes back
    /// unchanged, which covers an unknown name so callers keep their own error.
    pub fn resolve_reverse_chain<'a>(&'a self, rel: &'a str) -> (&'a str, bool) {
        let mut current = rel;
        let mut flips = false;
        while let Some(of) = self.rels.get(current).and_then(|r| r.reverse_of.as_deref()) {
            current = of;
            flips = !flips;
        }
        (current, flips)
    }

    #[inline]
    pub fn has_indexes_on(&self, collection: &str) -> bool {
        if self.indexes.is_empty() {
            return false;
        }
        if self.indexes.len() <= 8 {
            return self.indexes.values().any(|i| i.collection == collection);
        }
        let mut buf: smallvec::SmallVec<[u8; 64]> =
            smallvec::SmallVec::with_capacity(collection.len() + 1);
        buf.extend_from_slice(collection.as_bytes());
        buf.push(b'[');
        // SAFETY: `collection` is valid UTF-8 and `b'['` is ASCII.
        let prefix = unsafe { std::str::from_utf8_unchecked(&buf) };
        self.indexes
            .range::<str, _>((std::ops::Bound::Included(prefix), std::ops::Bound::Unbounded))
            .next()
            .is_some_and(|(k, i)| k.starts_with(prefix) && i.collection == collection)
    }

    pub fn indexes_on(&self, collection: &str) -> Vec<&IndexDef> {
        if self.indexes.is_empty() {
            return Vec::new();
        }
        if self.indexes.len() <= 8 {
            return self
                .indexes
                .values()
                .filter(|i| i.collection == collection)
                .collect();
        }
        let mut buf: smallvec::SmallVec<[u8; 64]> =
            smallvec::SmallVec::with_capacity(collection.len() + 1);
        buf.extend_from_slice(collection.as_bytes());
        buf.push(b'[');
        // SAFETY: `collection` is valid UTF-8 and `b'['` is ASCII.
        let prefix = unsafe { std::str::from_utf8_unchecked(&buf) };
        self.indexes
            .range::<str, _>((std::ops::Bound::Included(prefix), std::ops::Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter(|(_, i)| i.collection == collection)
            .map(|(_, i)| i)
            .collect()
    }

    pub fn find_fk(&self, from_col: &str, on_field: &str, to_col: &str) -> Option<&Fk> {
        self.fks
            .iter()
            .find(|fk| fk.from_col == from_col && fk.from_field == on_field && fk.to_col == to_col)
    }

    pub fn is_immutable_field(&self, collection: &str, field: &str) -> bool {
        self.guards
            .iter()
            .any(|g| g.collection == collection && g.field == field)
    }

    pub fn apply_decl(&mut self, d: &Decl) -> Result<(), Error> {
        match d {
            Decl::Col {
                name,
                append,
                strict,
                fields,
            } => {
                if self.collections.contains_key(name) {
                    return Err(Error::new(format!("collection exists: {name}")));
                }
                let mut map = BTreeMap::new();
                for (fname, ty) in fields {
                    match ty {
                        TypeExpr::Named(n) if self.owned.contains_key(n) => {
                            if let Some(owned) = self.owned.get(n) {
                                for (of, info) in owned {
                                    if map.contains_key(of) {
                                        return Err(Error::new(format!(
                                            "owned field collision: {name}.{of}"
                                        )));
                                    }
                                    map.insert(of.clone(), info.clone());
                                }
                            }
                        }
                        TypeExpr::Annotated { inner, nullable }
                            if matches!(&**inner, TypeExpr::Named(n) if self.owned.contains_key(n)) =>
                        {
                            let TypeExpr::Named(n) = &**inner else {
                                unreachable!()
                            };
                            if let Some(owned) = self.owned.get(n) {
                                for (of, info) in owned {
                                    if map.contains_key(of) {
                                        return Err(Error::new(format!(
                                            "owned field collision: {name}.{of}"
                                        )));
                                    }
                                    let mut cloned = info.clone();
                                    cloned.nullability = if *nullable {
                                        FieldNullability::Nullable
                                    } else {
                                        FieldNullability::NonNull
                                    };
                                    map.insert(of.clone(), cloned);
                                }
                            }
                        }
                        other => {
                            let info = field_info_from_type_expr(fname, other)?;
                            map.insert(fname.clone(), info);
                        }
                    }
                }
                if !map.contains_key("id") && !*append {
                    map.insert("id".into(), field(Type::Id, false, true));
                }
                self.collections.insert(
                    name.clone(),
                    Collection {
                        name: name.clone(),
                        append_only: *append,
                        schema_mode: strict.then_some(SchemaMode::Strict),
                        fields: map,
                        filter: None,
                        filter_src: None,
                    },
                );
            }
            Decl::Rel {
                name,
                stub,
                from_col,
                to_col,
                fields,
            } => {
                if self.rels.contains_key(name) {
                    return Err(Error::new(format!("rel exists: {name}")));
                }
                if let Some(fc) = from_col
                    && fc != "any"
                    && !self.collections.contains_key(fc)
                {
                    return Err(Error::new(format!("unknown collection: {fc}")));
                }
                if let Some(tc) = to_col
                    && tc != "any"
                    && !self.collections.contains_key(tc)
                {
                    return Err(Error::new(format!("unknown collection: {tc}")));
                }
                let mut rfields = BTreeMap::new();
                for (fname, ty) in fields {
                    let info = field_info_from_type_expr(fname, ty)?;
                    rfields.insert(fname.clone(), info);
                }
                self.rels.insert(
                    name.clone(),
                    Rel {
                        name: name.clone(),
                        stub: *stub,
                        reverse_of: None,
                        from_col: from_col.clone(),
                        to_col: to_col.clone(),
                        fields: rfields,
                    },
                );
            }
            Decl::RelReverse { name, of } => {
                if self.rels.contains_key(name) {
                    return Err(Error::new(format!("rel exists: {name}")));
                }
                let Some(base) = self.rel(of).cloned() else {
                    return Err(Error::new(format!("unknown rel: {of}")));
                };
                self.rels.insert(
                    name.clone(),
                    Rel {
                        name: name.clone(),
                        stub: false,
                        reverse_of: Some(of.clone()),
                        from_col: base.to_col,
                        to_col: base.from_col,
                        fields: base.fields,
                    },
                );
            }
            Decl::Fk {
                from_col,
                from_field,
                to_col,
                to_field,
            } => {
                self.fks.push(Fk {
                    from_col: from_col.clone(),
                    from_field: from_field.clone(),
                    to_col: to_col.clone(),
                    to_field: to_field.clone(),
                    session: true,
                });
            }
            Decl::Guard {
                collection,
                field,
                pred,
            } => {
                self.guards.push(Guard {
                    collection: collection.clone(),
                    field: field.clone(),
                    pred: pred.clone(),
                    session: true,
                });
            }
            Decl::Filter {
                collection,
                pred,
                src,
            } => {
                let col = self
                    .collections
                    .get_mut(collection)
                    .ok_or_else(|| Error::new(format!("unknown collection: {collection}")))?;
                if pred.is_none() {
                    col.filter = None;
                    col.filter_src = None;
                } else {
                    col.filter = pred.clone();
                    col.filter_src = Some(src.clone());
                }
            }
            Decl::Owned { name, fields } => {
                if self.owned.contains_key(name) || self.collections.contains_key(name) {
                    return Err(Error::new(format!("owned exists: {name}")));
                }
                let mut owned_fields = Vec::new();
                for (fname, ty) in fields {
                    let mut info = field_info_from_type_expr(fname, ty)?;
                    info.unique = false;
                    owned_fields.push((fname.clone(), info));
                }
                if owned_fields.is_empty() {
                    return Err(Error::new("empty owned"));
                }
                self.owned.insert(name.clone(), owned_fields);
            }
            Decl::Index {
                collection,
                unique,
                fields,
                pred,
            } => {
                let label = format!("{collection}[{}]", fields.join(","));
                if self.indexes.contains_key(&label) {
                    return Err(Error::new(format!("index exists: {label}")));
                }
                let def = IndexDef {
                    collection: collection.clone(),
                    unique: *unique,
                    fields: fields.clone(),
                    pred: pred.clone(),
                    bitmap_card_field: None, // DEFAULT: No bitmap optimization
                };
                self.indexes.insert(label, def);
            }
            Decl::Constraint(c) => {
                validate_constraint_schema(c, self)?;
                self.constraints.insert(c.name.clone(), c.clone());
            }
        }
        self.refresh_hash();
        Ok(())
    }
}

fn field(ty: Type, fts: bool, unique: bool) -> FieldInfo {
    FieldInfo::simple(ty, fts, unique)
}

fn col(name: &str, append_only: bool, fields: &[(&str, Type, bool, bool)]) -> Collection {
    let mut map = BTreeMap::new();
    for (n, ty, fts, unique) in fields {
        map.insert((*n).to_string(), field(*ty, *fts, *unique));
    }
    Collection {
        name: name.to_string(),
        append_only,
        schema_mode: None,
        fields: map,
        filter: None,
        filter_src: None,
    }
}

/// Prepend catalog `filter` so check / plan / exec / cursor share one rewrite.
///
/// Borrows when nothing applies: the rewrite deep-clones the query tree, and the
/// exec path calls it on every run — allocating there taxes even a point get.
pub fn with_catalog_filter<'a>(q: &'a Query, cat: &Catalog) -> Cow<'a, Query> {
    if !has_catalog_filter(q, cat) {
        return Cow::Borrowed(q);
    }
    let mut q = q.clone();
    apply_catalog_filter(&mut q, cat);
    Cow::Owned(q)
}

/// Whether [`with_catalog_filter`] would insert a step anywhere in `q`.
fn has_catalog_filter(q: &Query, cat: &Catalog) -> bool {
    if !q.ignore_filter {
        let col_name = match &q.source {
            Source::Collection(name) => Some(name.as_str()),
            Source::Page(_) => Some("docs"),
            _ => None,
        };
        if let Some(name) = col_name
            && cat.collection(name).is_some_and(|c| c.filter.is_some())
        {
            return true;
        }
    }
    q.steps
        .iter()
        .any(|s| matches!(s, Step::Union(inner) if has_catalog_filter(inner, cat)))
}

fn apply_catalog_filter(q: &mut Query, cat: &Catalog) {
    for step in &mut q.steps {
        if let Step::Union(inner) = step {
            apply_catalog_filter(inner, cat);
        }
    }
    if q.ignore_filter {
        return;
    }
    let col_name = match &q.source {
        Source::Collection(name) => name.as_str(),
        Source::Page(_) => "docs",
        _ => return,
    };
    let Some(pred) = cat.collection(col_name).and_then(|c| c.filter.clone()) else {
        return;
    };
    q.steps.insert(0, Step::Filter(pred));
}

fn build_fixture() -> Catalog {
    let mut collections = BTreeMap::new();
    collections.insert(
        "docs".into(),
        col(
            "docs",
            false,
            &[
                ("id", Type::Id, false, true),
                ("uri", Type::Uri, false, true),
                ("title", Type::Text, true, false),
                ("wing", Type::Text, false, false),
                ("room", Type::Text, false, false),
                ("layer", Type::Text, false, false),
                ("body", Type::Text, true, false),
                ("hash", Type::Text, false, false),
                ("snippet", Type::Text, false, false),
                ("ts", Type::Time, false, false),
                ("embedding", Type::Vec, false, false),
            ],
        ),
    );
    collections.insert(
        "users".into(),
        col(
            "users",
            false,
            &[
                ("id", Type::Id, false, true),
                ("email", Type::Text, false, true),
            ],
        ),
    );
    collections.insert(
        "orders".into(),
        col(
            "orders",
            false,
            &[
                ("id", Type::Id, false, true),
                ("user_id", Type::Id, false, false),
                ("total", Type::F64, false, false),
                ("ts", Type::Time, false, false),
            ],
        ),
    );
    collections.insert(
        "facts".into(),
        col(
            "facts",
            true,
            &[
                ("s", Type::Text, false, false),
                ("p", Type::Rel, false, false),
                ("o", Type::Text, false, false),
            ],
        ),
    );
    collections.insert(
        "catalog".into(),
        col(
            "catalog",
            false,
            &[
                ("kind", Type::Text, false, false),
                ("name", Type::Text, false, false),
            ],
        ),
    );

    let mut rels = BTreeMap::new();
    rels.insert(
        "wikilink".into(),
        Rel {
            name: "wikilink".into(),
            stub: true,
            reverse_of: None,
            from_col: None,
            to_col: None,
            fields: BTreeMap::new(),
        },
    );
    rels.insert(
        "tagged".into(),
        Rel {
            name: "tagged".into(),
            stub: false,
            reverse_of: None,
            from_col: None,
            to_col: None,
            fields: BTreeMap::new(),
        },
    );
    rels.insert(
        "tunnel".into(),
        Rel {
            name: "tunnel".into(),
            stub: false,
            reverse_of: None,
            from_col: None,
            to_col: None,
            fields: BTreeMap::new(),
        },
    );
    rels.insert(
        "backlink".into(),
        Rel {
            name: "backlink".into(),
            stub: false,
            reverse_of: Some("wikilink".into()),
            from_col: None,
            to_col: None,
            fields: BTreeMap::new(),
        },
    );

    let mut cat = Catalog {
        collections,
        rels,
        fks: vec![Fk {
            from_col: "orders".into(),
            from_field: "user_id".into(),
            to_col: "users".into(),
            to_field: "id".into(),
            session: false,
        }],
        guards: vec![Guard {
            collection: "docs".into(),
            field: "body".into(),
            pred: Pred::Cmp {
                field: crate::ast::Field::name("layer"),
                op: crate::ast::CmpOp::Eq,
                value: crate::ast::Value::String("raw".into()),
            },
            session: false,
        }],
        indexes: BTreeMap::new(),
        owned: BTreeMap::new(),
        constraints: BTreeMap::new(),
        schema_mode: SchemaMode::Permissive,
        embed_id: "nomic-embed-text/768".into(),
        cached_hash_u64: 0,
        cached_runtime_hash_u64: 0,
        cached_hash_hex: Arc::from(""),
    };
    cat.refresh_hash();
    cat
}

fn compute_runtime_catalog_hash_u64(base: u64, cat: &Catalog) -> u64 {
    use std::fmt::Write;
    if cat.fks.iter().all(|fk| !fk.session) && cat.guards.iter().all(|g| !g.session) {
        return base;
    }
    let mut h = Fnv1aWriter(base);
    h.write_bytes(b"|session_fk:");
    for fk in cat.fks.iter().filter(|fk| fk.session) {
        h.write_bytes(fk.from_col.as_bytes());
        h.write_byte(b'.');
        h.write_bytes(fk.from_field.as_bytes());
        h.write_bytes(b"->");
        h.write_bytes(fk.to_col.as_bytes());
        h.write_byte(b'.');
        h.write_bytes(fk.to_field.as_bytes());
        h.write_byte(b';');
    }
    h.write_bytes(b"|session_guard:");
    for g in cat.guards.iter().filter(|g| g.session) {
        h.write_bytes(g.collection.as_bytes());
        h.write_byte(b'.');
        h.write_bytes(g.field.as_bytes());
        h.write_byte(b'?');
        let _ = write!(&mut h, "{}", g.pred);
        h.write_byte(b';');
    }
    h.0
}

pub fn fixture() -> Catalog {
    static DEFAULT_FIXTURE: std::sync::OnceLock<Catalog> = std::sync::OnceLock::new();
    DEFAULT_FIXTURE.get_or_init(build_fixture).clone()
}

struct Fnv1aWriter(u64);

impl Fnv1aWriter {
    #[inline]
    const fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    #[inline]
    fn write_byte(&mut self, b: u8) {
        self.0 ^= u64::from(b);
        self.0 = self.0.wrapping_mul(0x100000001b3);
    }
}

impl std::fmt::Write for Fnv1aWriter {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.write_bytes(s.as_bytes());
        Ok(())
    }
}

fn compute_catalog_hash_u64(cat: &Catalog) -> u64 {
    use std::fmt::Write;
    let mut h = Fnv1aWriter::new();
    h.write_bytes(cat.embed_id.as_bytes());
    h.write_byte(b'|');
    for (n, c) in &cat.collections {
        h.write_bytes(n.as_bytes());
        h.write_byte(b':');
        h.write_byte(if c.append_only { b'A' } else { b'M' });
        if c.schema_mode == Some(SchemaMode::Strict) {
            h.write_bytes(b"+strict");
        }
        h.write_byte(b'{');
        for (f, info) in &c.fields {
            h.write_bytes(f.as_bytes());
            h.write_byte(b':');
            h.write_bytes(info.ty.name().as_bytes());
            if let Some(ref u) = info.union {
                let _ = write!(&mut h, "+u({u})");
            }
            if info.is_non_null() {
                h.write_bytes(b"+nn");
            }
            if info.fts {
                h.write_bytes(b"+fts");
            }
            if info.unique {
                h.write_bytes(b"+uniq");
            }
            h.write_byte(b',');
        }
        h.write_byte(b'}');
        if let Some(src) = &c.filter_src {
            h.write_byte(b'?');
            h.write_bytes(src.as_bytes());
        }
        h.write_byte(b';');
    }
    h.write_byte(b'|');
    for (n, r) in &cat.rels {
        h.write_bytes(n.as_bytes());
        if r.stub {
            h.write_bytes(b":stub");
        }
        if let Some(of) = &r.reverse_of {
            h.write_byte(b'=');
            h.write_bytes(of.as_bytes());
        } else if r.from_col.is_some() || r.to_col.is_some() || !r.fields.is_empty() {
            let _ = write!(
                &mut h,
                "({}->{}){{",
                r.from_col.as_deref().unwrap_or("any"),
                r.to_col.as_deref().unwrap_or("any")
            );
            for (fk, fi) in &r.fields {
                let _ = write!(&mut h, "{fk}:{},", fi.type_display());
            }
            h.write_byte(b'}');
        }
        h.write_byte(b';');
    }
    h.write_byte(b'|');
    for (n, idx) in &cat.indexes {
        h.write_bytes(n.as_bytes());
        h.write_byte(b':');
        if idx.unique {
            h.write_byte(b'U');
        }
        h.write_byte(b'[');
        for (i, f) in idx.fields.iter().enumerate() {
            if i > 0 {
                h.write_byte(b',');
            }
            h.write_bytes(f.as_bytes());
        }
        h.write_byte(b']');
        if let Some(pred) = &idx.pred {
            h.write_byte(b'?');
            let _ = write!(&mut h, "{pred}");
        }
        h.write_byte(b';');
    }
    h.write_byte(b'|');
    for (n, fields) in &cat.owned {
        h.write_bytes(n.as_bytes());
        h.write_byte(b'{');
        for (f, info) in fields {
            h.write_bytes(f.as_bytes());
            h.write_byte(b':');
            h.write_bytes(info.ty.name().as_bytes());
            h.write_byte(b',');
        }
        h.write_bytes(b"};");
    }
    h.write_byte(b'|');
    for fk in cat.fks.iter().filter(|fk| !fk.session) {
        h.write_bytes(fk.from_col.as_bytes());
        h.write_byte(b'.');
        h.write_bytes(fk.from_field.as_bytes());
        h.write_bytes(b"->");
        h.write_bytes(fk.to_col.as_bytes());
        h.write_byte(b'.');
        h.write_bytes(fk.to_field.as_bytes());
        h.write_byte(b';');
    }
    h.write_byte(b'|');
    for g in cat.guards.iter().filter(|g| !g.session) {
        h.write_bytes(g.collection.as_bytes());
        h.write_byte(b'.');
        h.write_bytes(g.field.as_bytes());
        h.write_byte(b'?');
        let _ = write!(&mut h, "{}", g.pred);
        h.write_byte(b';');
    }
    if cat.schema_mode == SchemaMode::Strict {
        h.write_bytes(b"|mode=strict");
    }
    if !cat.constraints.is_empty() {
        h.write_byte(b'|');
        for (cname, c) in &cat.constraints {
            let _ = write!(&mut h, "{cname}@{}:{}:{}:", c.collection, c.mode, c.validated);
            match &c.kind {
                crate::constraints::ConstraintKind::Unique {
                    fields,
                    null_distinctness,
                    partial_pred,
                } => {
                    let _ = write!(&mut h, "U[{}]({null_distinctness})", fields.join(","));
                    if let Some(p) = partial_pred {
                        let _ = write!(&mut h, "?{p}");
                    }
                }
                crate::constraints::ConstraintKind::Check(chk) => {
                    let _ = write!(&mut h, "C({})", chk.expr_src);
                }
                crate::constraints::ConstraintKind::NotNull { field } => {
                    let _ = write!(&mut h, "N({field})");
                }
                crate::constraints::ConstraintKind::ForeignKey {
                    field,
                    ref_collection,
                    ref_field,
                } => {
                    let _ = write!(&mut h, "FK({field}->{ref_collection}.{ref_field})");
                }
            }
            h.write_byte(b';');
        }
    }
    h.0
}

pub fn catalog_hash(cat: &Catalog) -> String {
    if !cat.cached_hash_hex.is_empty() {
        cat.cached_hash_hex.to_string()
    } else {
        format!("h:{:016x}", compute_catalog_hash_u64(cat))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Stmt;
    use crate::parse::{parse, parse_pred_src};

    fn query(src: &str) -> Query {
        match parse(src).unwrap() {
            Stmt::Query(q) => q,
            other => panic!("expected a query, got {other:?}"),
        }
    }

    fn guarded() -> Catalog {
        let mut cat = fixture();
        let col = cat.collections.get_mut("docs").unwrap();
        col.filter = Some(parse_pred_src(r#"layer == "wiki""#).unwrap());
        cat
    }

    #[test]
    fn rewrite_only_allocates_when_a_filter_applies() {
        let q = query(r#"docs | wing == "rag""#);
        let plain = fixture();
        assert!(
            matches!(with_catalog_filter(&q, &plain), Cow::Borrowed(_)),
            "no catalog filter: the query tree must not be cloned"
        );
        assert!(matches!(with_catalog_filter(&q, &guarded()), Cow::Owned(_)));
        let skipped = query(r#"docs all | wing == "rag""#);
        assert!(matches!(
            with_catalog_filter(&skipped, &guarded()),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn nested_union_queries_still_reach_the_borrow_check() {
        let mut outer = query(r#"docs | take 5"#);
        let inner = query(r#"docs | take 5"#);
        outer.steps.push(Step::Union(inner));
        let filtered = with_catalog_filter(&outer, &guarded());
        assert!(matches!(filtered, Cow::Owned(_)));
        let Step::Union(inner) = filtered.steps.last().unwrap() else {
            panic!("union step lost");
        };
        assert!(
            matches!(inner.steps.first(), Some(Step::Filter(_))),
            "union branch missed its catalog filter"
        );
    }

    #[test]
    fn fixture_singleton_preserves_hash_and_isolated_clones() {
        let a = fixture();
        let mut b = fixture();
        assert_eq!(a.hash_u64(), b.hash_u64());
        assert_eq!(a.hash_str(), b.hash_str());
        assert!(Arc::ptr_eq(&a.cached_hash_hex, &b.cached_hash_hex));
        b.apply_decl(&Decl::Rel {
            name: "custom_rel".into(),
            stub: false,
            from_col: None,
            to_col: None,
            fields: Vec::new(),
        })
        .unwrap();
        assert!(a.rel("custom_rel").is_none());
        assert!(b.rel("custom_rel").is_some());
        assert_ne!(a.hash_u64(), b.hash_u64());
    }
}
