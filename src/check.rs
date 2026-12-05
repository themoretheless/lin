use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::ast::*;
use crate::catalog::{self, Catalog, Type};
use crate::error::Error;

/// Bounded Levenshtein edit distance (`<= max_dist`), returning `None` when distance exceeds `max_dist` (`LIN-0505`).
pub fn bounded_levenshtein(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    if a == b {
        return Some(0);
    }
    let ac: smallvec::SmallVec<[char; 32]> = a.chars().collect();
    let bc: smallvec::SmallVec<[char; 32]> = b.chars().collect();
    if ac.len().abs_diff(bc.len()) > max_dist {
        return None;
    }
    if ac.is_empty() {
        return (bc.len() <= max_dist).then_some(bc.len());
    }
    if bc.is_empty() {
        return (ac.len() <= max_dist).then_some(ac.len());
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr: Vec<usize> = vec![0; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            let v = del.min(ins).min(sub);
            curr[j + 1] = v;
            row_min = row_min.min(v);
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[bc.len()];
    (dist <= max_dist).then_some(dist)
}

fn suggest_closest<'a>(
    target: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    if target.is_empty() || target.len() > 64 {
        return None;
    }
    let target_chars = target.chars().count();
    let max_d = if target_chars <= 1 { 1 } else { 2 };
    let mut best: Option<(usize, usize, &str)> = None;
    for cand in candidates {
        if cand == target || cand.is_empty() {
            continue;
        }
        let cand_chars = cand.chars().count();
        if target_chars <= 1 && cand_chars > 2 {
            continue;
        }
        if let Some(d) = bounded_levenshtein(target, cand, max_d) {
            let len_diff = target_chars.abs_diff(cand_chars);
            let replace = match best {
                None => true,
                Some((bd, bl, bc)) => (d, len_diff, cand) < (bd, bl, bc),
            };
            if replace {
                best = Some((d, len_diff, cand));
            }
        }
    }
    best.map(|(_, _, c)| c.to_string())
}

fn unknown_collection_err(name: &str, cat: &Catalog, env: Option<&Bindings>) -> Error {
    let mut cands: Vec<&str> = cat.collections.keys().map(String::as_str).collect();
    if !cands.contains(&"catalog") {
        cands.push("catalog");
    }
    if let Some(e) = env {
        for k in e.scopes.keys() {
            cands.push(k.as_str());
        }
    }
    if let Some(sug) = suggest_closest(name, cands) {
        Error::new(format!(
            "unknown collection: {name} (did you mean '{sug}'?)"
        ))
    } else {
        Error::new(format!("unknown collection: {name}"))
    }
}

fn unknown_col_field_err(field: &str, col: &catalog::Collection) -> Error {
    let err = if let Some(sug) = suggest_closest(field, col.fields.keys().map(String::as_str)) {
        Error::new(format!("unknown field: {field} (did you mean '{sug}'?)"))
    } else {
        Error::new(format!("unknown field: {field}"))
    };
    err.with_code(crate::error::ErrorCode::CheckSchema)
        .with_collection(col.name.clone())
        .with_field(field.to_string())
}

fn unknown_qualified_field_err(col_name: &str, field: &str, col: &catalog::Collection) -> Error {
    if let Some(sug) = suggest_closest(field, col.fields.keys().map(String::as_str)) {
        Error::new(format!(
            "unknown field: {col_name}.{field} (did you mean '{sug}'?)"
        ))
    } else {
        Error::new(format!("unknown field: {col_name}.{field}"))
    }
}

fn unknown_scope_field_err(field: &str, scope: &Scope, cat: &Catalog) -> Error {
    let cands: Vec<&str> = scope
        .materialized_fields(cat)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    if let Some(sug) = suggest_closest(field, cands) {
        Error::new(format!("unknown field: {field} (did you mean '{sug}'?)"))
    } else {
        Error::new(format!("unknown field: {field}"))
    }
}

pub const MAX_PIPE_GRAPH_DEPTH: i64 = 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticKind {
    SyntaxError,
    UnknownCollection,
    UnknownField,
    UnknownRel,
    TypeMismatch,
    ConstraintError,
    SemanticError,
}

/// Structured compile/typecheck diagnostic with source span and recovery suggestion (`LIN-0505`, `LIN-0506`, `LIN-0508`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDiagnostic {
    pub kind: DiagnosticKind,
    pub message: String,
    pub collection: Option<String>,
    pub field: Option<String>,
    pub suggestion: Option<String>,
    pub span: Option<(usize, usize)>,
}

#[expect(dead_code)]
pub fn check(stmt: &Stmt, cat: &Catalog) -> Result<(), Error> {
    check_in(stmt, cat, &Bindings::new())
}

pub(crate) fn check_single_insert(
    collection: &str,
    rec: &Record,
    cat: &Catalog,
) -> Result<(), Error> {
    let col = cat
        .collection(collection)
        .ok_or_else(|| unknown_collection_err(collection, cat, None))?;
    if col.append_only {
        return Err(Error::new(format!(
            "{collection} is append-only; use `append`"
        )));
    }
    check_record_col(rec, collection, col, cat, false)
}

pub(crate) fn check_single_insert_borrowed(
    collection: &str,
    fields: &[(&str, Value)],
    cat: &Catalog,
) -> Result<(), Error> {
    let col = cat
        .collection(collection)
        .ok_or_else(|| unknown_collection_err(collection, cat, None))?;
    if col.append_only {
        return Err(Error::new(format!(
            "{collection} is append-only; use `append`"
        )));
    }
    for (name, value) in fields {
        let info = col
            .field(name)
            .ok_or_else(|| unknown_col_field_err(name, col))?;
        check_field_value(value, collection, name, info, cat)?;
    }
    check_missing_non_null_fields(fields.iter().map(|(k, _)| *k), collection, col)?;
    Ok(())
}

pub(crate) fn check_pred_on_collection(
    pred: &Pred,
    collection: &str,
    cat: &Catalog,
) -> Result<(), Error> {
    let scope = scope_of(collection, cat)?;
    check_pred(pred, &scope, cat)
}

pub(crate) fn check_query_only(q: &Query, cat: &Catalog) -> Result<(), Error> {
    check_query(q, cat, &Bindings::new()).map(|_| ())
}

/// Typecheck a program against the live catalog.
///
/// Declarations are staged into a private copy, returned here so the caller can
/// plan against it: a later statement must see the field or index an earlier one
/// just created, but the live catalog only changes when the program executes.
/// A program without a declaration — every read and every DML write — never
/// copies it, which is what keeps a cold `prepare` from paying for one.
pub fn check_program(stmts: &[Stmt], cat: &Catalog) -> Result<(Bindings, Option<Catalog>), Error> {
    let mut env = Bindings::new();
    let mut staged: Option<Catalog> = None;
    for stmt in stmts {
        let view = staged.as_ref().unwrap_or(cat);
        if let Stmt::Let { name, query } = stmt {
            if view.collection(name).is_some() || name == "catalog" {
                return Err(Error::new(format!("cannot bind over collection: {name}")));
            }
            let scope = check_query(query, view, &env)?;
            if env.contains(name) {
                return Err(Error::new(format!("binding exists: {name}")));
            }
            env.insert(name.clone(), scope);
            continue;
        }
        check_in(stmt, view, &env)?;
        if let Stmt::Decl(d) = stmt {
            staged.get_or_insert_with(|| cat.clone()).apply_decl(d)?;
        }
    }
    Ok((env, staged))
}

fn check_records_bulk<'a>(
    records: &'a [Record],
    collection: &str,
    col: &'a catalog::Collection,
    cat: &Catalog,
) -> Result<(), Error> {
    let has_non_null = col.fields.values().any(catalog::FieldInfo::is_non_null);
    let mut shape_cache: smallvec::SmallVec<[(&'a str, &'a catalog::FieldInfo); 12]> =
        smallvec::SmallVec::new();
    for record in records {
        if !has_non_null
            && !shape_cache.is_empty()
            && record.fields.len() == shape_cache.len()
            && record
                .fields
                .iter()
                .zip(shape_cache.iter())
                .all(|((k, _), (ck, _))| k.as_str() == *ck)
        {
            for ((fname, value), &(_, info)) in record.fields.iter().zip(shape_cache.iter()) {
                check_field_value(value, collection, fname, info, cat)?;
            }
            continue;
        }
        shape_cache.clear();
        for (name, value) in &record.fields {
            let info = col
                .field(name)
                .ok_or_else(|| unknown_col_field_err(name, col))?;
            check_field_value(value, collection, name, info, cat)?;
            shape_cache.push((name.as_str(), info));
        }
        if has_non_null {
            check_missing_non_null_fields(
                record.fields.iter().map(|(k, _)| k.as_str()),
                collection,
                col,
            )?;
        }
    }
    Ok(())
}

fn check_in(stmt: &Stmt, cat: &Catalog, env: &Bindings) -> Result<(), Error> {
    match stmt {
        Stmt::Query(q) => {
            check_query(q, cat, env)?;
        }
        Stmt::AppendFacts { records } => {
            let facts = cat
                .collection("facts")
                .ok_or_else(|| Error::new("unknown collection: facts"))?;
            if !facts.append_only {
                return Err(Error::new("facts is not append-only"));
            }
            if records.is_empty() {
                return Err(Error::new("empty list"));
            }
            check_records_bulk(records, "facts", facts, cat)?;
        }
        Stmt::AppendEdges { edges } => {
            if edges.is_empty() {
                return Err(Error::new("empty list"));
            }
            for e in edges {
                let Some(rel_def) = cat.rel(&e.rel) else {
                    return Err(Error::new(format!("unknown rel: {}", e.rel)));
                };
                check_value_as(&e.from, Type::Id, cat)?;
                check_value_as(&e.to, Type::Id, cat)?;
                if let Some(props) = &e.props {
                    check_edge_props_record(props, rel_def, cat, false)?;
                } else if rel_def.fields.values().any(catalog::FieldInfo::is_non_null) {
                    return Err(Error::new(format!(
                        "rel `{}` requires non-null edge properties",
                        e.rel
                    )));
                }
            }
        }
        Stmt::Insert {
            collection,
            records,
            edges,
        } => {
            let col = cat
                .collection(collection)
                .ok_or_else(|| unknown_collection_err(collection, cat, Some(env)))?;
            if col.append_only {
                return Err(Error::new(format!(
                    "{collection} is append-only; use `append`"
                )));
            }
            if records.is_empty() {
                return Err(Error::new("empty list"));
            }
            if records.len() != 1 && !edges.is_empty() {
                return Err(Error::new("with not allowed on bulk insert"));
            }
            check_records_bulk(records, collection, col, cat)?;
            for e in edges {
                let Some(rel_def) = cat.rel(&e.rel) else {
                    return Err(Error::new(format!("unknown rel: {}", e.rel)));
                };
                if let Some(fc) = &rel_def.from_col
                    && fc != "any"
                    && fc != collection
                {
                    return Err(Error::new(format!(
                        "rel `{}` requires source collection `{fc}`, found `{collection}`",
                        e.rel
                    )));
                }
                if let Some(props) = &e.props {
                    check_edge_props_record(props, rel_def, cat, false)?;
                } else if rel_def.fields.values().any(catalog::FieldInfo::is_non_null) {
                    return Err(Error::new(format!(
                        "rel `{}` requires non-null edge properties",
                        e.rel
                    )));
                }
            }
        }
        // The rows were built by `insert_batch`, which checks their field types against
        // the catalog with one probe record per kind of value before staging them.
        Stmt::InsertRows { collection, rows } => {
            let col = cat
                .collection(collection)
                .ok_or_else(|| unknown_collection_err(collection, cat, Some(env)))?;
            if col.append_only {
                return Err(Error::new(format!(
                    "{collection} is append-only; use `append`"
                )));
            }
            if *rows == 0 {
                return Err(Error::new("empty list"));
            }
        }
        Stmt::Update {
            collection,
            pred,
            cas,
            cas_each,
            record,
        } => {
            if cas.is_none() && !*cas_each {
                return Err(Error::new("update requires cas"));
            }
            let col = cat
                .collection(collection)
                .ok_or_else(|| unknown_collection_err(collection, cat, Some(env)))?;
            if col.append_only {
                return Err(Error::new(format!(
                    "{collection} is append-only; cannot update"
                )));
            }
            if let Some(p) = pred {
                let scope = Scope::from_col(collection, col);
                check_pred(p, &scope, cat)?;
            }
            check_record_col(record, collection, col, cat, true)?;
        }
        Stmt::Reembed { collection, to } => {
            let col = cat
                .collection(collection)
                .ok_or_else(|| unknown_collection_err(collection, cat, Some(env)))?;
            if !col.has_vec() {
                return Err(Error::new(format!(
                    "reembed requires embedding: {collection}"
                )));
            }
            if let Some(t) = to
                && t.dim <= 0
            {
                return Err(Error::new("embed dim must be positive"));
            }
        }
        Stmt::Delete {
            collection,
            pred,
            cas,
            cas_each,
        } => {
            let col = cat
                .collection(collection)
                .ok_or_else(|| unknown_collection_err(collection, cat, Some(env)))?;
            if !col.append_only && cas.is_none() && !*cas_each {
                return Err(Error::new("delete requires cas"));
            }
            let scope = Scope::from_col(collection, col);
            check_pred(pred, &scope, cat)?;
        }
        Stmt::DeleteEdge { rel, from, to } => {
            if cat.rel(rel).is_none() {
                return Err(Error::new(format!("unknown rel: {rel}")));
            }
            check_value_as(from, Type::Id, cat)?;
            check_value_as(to, Type::Id, cat)?;
        }
        Stmt::UpdateEdge {
            rel,
            from,
            to,
            props,
        } => {
            let Some(rel_def) = cat.rel(rel) else {
                return Err(Error::new(format!("unknown rel: {rel}")));
            };
            check_value_as(from, Type::Id, cat)?;
            check_value_as(to, Type::Id, cat)?;
            check_edge_props_record(props, rel_def, cat, true)?;
        }
        Stmt::Let { name, query } => {
            if cat.collection(name).is_some() || name == "catalog" {
                return Err(Error::new(format!("cannot bind over collection: {name}")));
            }
            check_query(query, cat, env)?;
        }
        Stmt::Decl(d) => check_decl(d, cat)?,
        Stmt::IdbSlice { query } => {
            check_query(query, cat, env)?;
        }
        Stmt::IdbPull { .. }
        | Stmt::IdbPush
        | Stmt::Snapshot { .. }
        | Stmt::Restore { .. }
        | Stmt::Pin { .. }
        | Stmt::Unpin { .. } => {}
    }
    Ok(())
}

fn check_type_expr_decl(ty: &TypeExpr, allow_owned: bool, cat: &Catalog) -> Result<(), Error> {
    match ty {
        TypeExpr::Named(n) => {
            if Type::from_name(n).is_none()
                && crate::scalars::ScalarKind::from_name(n).is_none()
                && !(allow_owned && cat.owned.contains_key(n))
            {
                return Err(Error::new(format!("unknown type: {n}"))
                    .with_code(crate::error::ErrorCode::CheckType));
            }
        }
        TypeExpr::Vec { dim, .. } => {
            if *dim <= 0 {
                return Err(Error::new("vec dim must be positive")
                    .with_code(crate::error::ErrorCode::CheckType));
            }
        }
        TypeExpr::Union(parts) => {
            catalog::UnionType::from_names(parts)?;
        }
        TypeExpr::Annotated { inner, .. } => {
            check_type_expr_decl(inner, allow_owned, cat)?;
        }
    }
    Ok(())
}

fn check_decl(d: &Decl, cat: &Catalog) -> Result<(), Error> {
    match d {
        Decl::Col { name, fields, .. } => {
            if cat.collection(name).is_some() {
                return Err(Error::new(format!("collection exists: {name}")));
            }
            for (_, ty) in fields {
                check_type_expr_decl(ty, true, cat)?;
            }
        }
        Decl::Rel {
            name,
            from_col,
            to_col,
            fields,
            ..
        } => {
            if cat.rel(name).is_some() {
                return Err(Error::new(format!("rel exists: {name}")));
            }
            if let Some(fc) = from_col
                && fc != "any"
                && cat.collection(fc).is_none()
            {
                return Err(unknown_collection_err(fc, cat, None));
            }
            if let Some(tc) = to_col
                && tc != "any"
                && cat.collection(tc).is_none()
            {
                return Err(unknown_collection_err(tc, cat, None));
            }
            for (_, ty) in fields {
                check_type_expr_decl(ty, false, cat)?;
            }
        }
        Decl::RelReverse { name, of, .. } => {
            if cat.rel(name).is_some() {
                return Err(Error::new(format!("rel exists: {name}")));
            }
            if cat.rel(of).is_none() {
                return Err(Error::new(format!("unknown rel: {of}")));
            }
        }
        Decl::Fk {
            from_col,
            from_field,
            to_col,
            to_field,
        } => {
            let from = cat
                .collection(from_col)
                .ok_or_else(|| unknown_collection_err(from_col, cat, None))?;
            let to = cat
                .collection(to_col)
                .ok_or_else(|| unknown_collection_err(to_col, cat, None))?;
            if from.field(from_field).is_none() {
                return Err(unknown_qualified_field_err(from_col, from_field, from));
            }
            if to.field(to_field).is_none() {
                return Err(unknown_qualified_field_err(to_col, to_field, to));
            }
        }
        Decl::Guard {
            collection,
            field,
            pred,
        } => {
            let scope = scope_of(collection, cat)?;
            if scope.ty_of(field, cat).is_none() {
                if let Some(col) = cat.collection(collection) {
                    return Err(unknown_qualified_field_err(collection, field, col));
                }
                return Err(Error::new(format!("unknown field: {collection}.{field}")));
            }
            check_pred(pred, &scope, cat)?;
        }
        Decl::Filter {
            collection,
            pred,
            src: _,
        } => {
            let scope = scope_of(collection, cat)?;
            if let Some(pred) = pred {
                check_pred(pred, &scope, cat)?;
            }
        }
        Decl::Owned { name, fields } => {
            if cat.owned.contains_key(name) || cat.collection(name).is_some() {
                return Err(Error::new(format!("owned exists: {name}")));
            }
            if fields.is_empty() {
                return Err(Error::new("empty owned"));
            }
            for (fname, ty) in fields {
                check_type_expr_decl(ty, false, cat)?;
                if fname.is_empty() {
                    return Err(Error::new("empty owned field"));
                }
            }
        }
        Decl::Constraint(c) => {
            crate::constraints::validate_constraint_schema(c, cat)?;
        }
        Decl::Index {
            collection,
            fields,
            unique: _,
            pred,
        } => {
            let col = cat
                .collection(collection)
                .ok_or_else(|| unknown_collection_err(collection, cat, None))?;
            if fields.is_empty() {
                return Err(Error::new("empty index"));
            }
            for f in fields {
                if col.field(f).is_none() {
                    return Err(unknown_col_field_err(f, col));
                }
            }
            if let Some(p) = pred {
                let scope = Scope::from_col(collection, col);
                check_pred(p, &scope, cat)?;
            }
            if !cat.indexes.is_empty() {
                let label = format!("{}[{}]", collection, fields.join(","));
                if cat.indexes.contains_key(&label) {
                    return Err(Error::new(format!("index exists: {label}")));
                }
            }
        }
    }
    Ok(())
}

fn check_query(q: &Query, cat: &Catalog, env: &Bindings) -> Result<Scope, Error> {
    let q = catalog::with_catalog_filter(q, cat);
    let q = &q;
    let mut scope = match &q.source {
        Source::Collection(name) => {
            if cat.collection(name).is_some() {
                scope_of(name, cat)?
            } else if let Some(s) = env.get(name) {
                s.clone()
            } else {
                return Err(unknown_collection_err(name, cat, Some(env)));
            }
        }
        Source::Page(_) => scope_of("docs", cat)?,
        Source::Catalog => scope_of("catalog", cat)?,
    };
    for step in &q.steps {
        match step {
            Step::Filter(pred) => check_pred(pred, &scope, cat)?,
            Step::Project(fields) => {
                let mut next = BTreeMap::new();
                for f in fields {
                    let ty = require_field(&scope, f, cat)?;
                    next.insert(f.as_str(), ty);
                }
                scope.replace_fields(next);
            }
            Step::Without(fields) => {
                if fields.is_empty() {
                    return Err(Error::new("without requires at least one field"));
                }
                let mut next: BTreeMap<String, Type> = scope
                    .materialized_fields(cat)
                    .into_iter()
                    .map(|(k, ty)| (k.to_string(), ty))
                    .collect();
                for f in fields {
                    let Some(name) = f.leaf() else {
                        return Err(Error::new(format!(
                            "without only removes top-level fields: {}",
                            f.as_str()
                        )));
                    };
                    if require_field(&scope, f, cat).is_err() {
                        return Err(unknown_scope_field_err(name, &scope, cat));
                    }
                    next.remove(name);
                }
                if next.is_empty() {
                    return Err(Error::new("without cannot remove all fields"));
                }
                scope.replace_fields(next);
            }
            Step::Join { collection, on, .. } => {
                if cat.collection(collection).is_none() {
                    return Err(unknown_collection_err(collection, cat, Some(env)));
                }
                if scope.ty_of(on, cat).is_none()
                    && (scope.fields.is_empty()
                        || scope
                            .ty_of(&format!("{}.{on}", scope.primary), cat)
                            .is_none())
                {
                    return Err(unknown_scope_field_err(on, &scope, cat));
                }
                if cat.find_fk(&scope.primary, on, collection).is_none() {
                    return Err(Error::new(format!(
                        "join requires fk: {}.{} → {}.id",
                        scope.primary, on, collection
                    )));
                }
                scope.add_join(collection, cat)?;
            }
            Step::Hop { rel, depth } => {
                let Some(rel_def) = cat.rel(rel) else {
                    return Err(Error::new(format!("unknown rel: {rel}")));
                };
                let d = depth.unwrap_or(1);
                if d <= 0 {
                    return Err(Error::new("hop depth must be ≥ 1"));
                }
                if d > MAX_PIPE_GRAPH_DEPTH {
                    return Err(Error::new(format!("hop depth max {MAX_PIPE_GRAPH_DEPTH}")));
                }
                if let Some(tc) = &rel_def.to_col
                    && tc != "any"
                    && let Some(tcol) = cat.collection(tc)
                {
                    scope = Scope::from_col(tc, tcol);
                }
            }
            Step::Graph { rel, depth } => {
                if cat.rel(rel).is_none() {
                    return Err(Error::new(format!("unknown rel: {rel}")));
                }
                let d = depth.unwrap_or(1);
                if d <= 0 {
                    return Err(Error::new("graph depth must be ≥ 1"));
                }
                if d > MAX_PIPE_GRAPH_DEPTH {
                    return Err(Error::new(format!("graph depth max {MAX_PIPE_GRAPH_DEPTH}")));
                }
                scope = Scope::edges();
            }
            Step::Match { kind, start, hops } => {
                if hops.is_empty() {
                    return Err(Error::new("match requires at least one hop"));
                }
                let mut target_scope = scope.clone();
                let mut names: smallvec::SmallVec<[&str; 8]> = smallvec::SmallVec::new();
                if let Some(s) = start {
                    names.push(s.as_str());
                    let primary_col = cat.collection(&target_scope.primary).ok_or_else(|| {
                        Error::new(format!("unknown collection: {}", target_scope.primary))
                    })?;
                    target_scope.add_bind_col(s, primary_col);
                }
                let docs_col = cat.collection("docs");
                for h in hops {
                    for rname in h.effective_rels() {
                        if cat.rel(rname).is_none() {
                            return Err(Error::new(format!("unknown rel: {rname}")));
                        }
                    }
                    let primary_rel = cat.rel(&h.rel);
                    if h.min_depth < 1 {
                        return Err(Error::new("match depth must be ≥ 1"));
                    }
                    if h.max_depth != i64::MAX && h.max_depth > MAX_PIPE_GRAPH_DEPTH {
                        return Err(Error::new(format!(
                            "match depth max {MAX_PIPE_GRAPH_DEPTH}"
                        )));
                    }
                    if h.min_depth > h.max_depth {
                        return Err(Error::new("match depth min > max"));
                    }
                    if (h.edge.is_some() || h.edge_pred.is_some())
                        && (h.min_depth != 1 || h.max_depth != 1)
                    {
                        return Err(Error::new("edge bind requires depth 1"));
                    }
                    if let Some(e) = &h.edge {
                        if names.contains(&e.as_str()) {
                            return Err(Error::new(format!("duplicate match bind: {e}")));
                        }
                        names.push(e.as_str());
                        target_scope.add_edge_bind_with_rel(e, primary_rel);
                    }
                    if let Some(ep) = &h.edge_pred {
                        let mut edge_check_scope = target_scope.clone();
                        if h.edge.is_none() {
                            edge_check_scope.add_edge_bind_with_rel("edge", primary_rel);
                            edge_check_scope.fields.insert("weight".into(), Type::F64);
                            if let Some(rd) = primary_rel {
                                for (fk, fi) in &rd.fields {
                                    edge_check_scope.fields.insert(fk.clone(), fi.ty);
                                }
                            }
                        }
                        check_pred(ep, &edge_check_scope, cat)?;
                    }
                    let is_cycle_to_start =
                        hops.len() >= 3 && start.as_deref() == Some(h.bind.as_str());
                    if names.contains(&h.bind.as_str()) {
                        if !is_cycle_to_start {
                            return Err(Error::new(format!("duplicate match bind: {}", h.bind)));
                        }
                    } else {
                        names.push(h.bind.as_str());
                        let target_col_name = primary_rel
                            .and_then(|rd| {
                                if h.reverse {
                                    rd.from_col.as_deref()
                                } else {
                                    rd.to_col.as_deref()
                                }
                            })
                            .filter(|&c| c != "any");
                        let target_col = if let Some(tc_name) = target_col_name {
                            cat.collection(tc_name).ok_or_else(|| {
                                Error::new(format!("unknown collection: {tc_name}"))
                            })?
                        } else {
                            match docs_col {
                                Some(c) => c,
                                None => cat.collection(&target_scope.primary).ok_or_else(|| {
                                    Error::new(format!(
                                        "unknown collection: {}",
                                        target_scope.primary
                                    ))
                                })?,
                            }
                        };
                        target_scope.add_bind_col(&h.bind, target_col);
                    }
                    if let Some(np) = &h.node_pred {
                        check_pred(np, &target_scope, cat)?;
                    }
                }
                if *kind != MatchKind::Anti {
                    scope = target_scope;
                }
            }
            Step::ShortestPath { rel, goal, .. } => {
                if cat.rel(rel).is_none() {
                    return Err(Error::new(format!("unknown rel: {rel}")));
                }
                check_value_as(goal, Type::Id, cat)?;
                let mut sp_fields = BTreeMap::new();
                sp_fields.insert("from".into(), Type::Text);
                sp_fields.insert("to".into(), Type::Text);
                sp_fields.insert("hops".into(), Type::I64);
                sp_fields.insert("cost".into(), Type::F64);
                sp_fields.insert("path".into(), Type::Text);
                scope.replace_fields(sp_fields);
            }
            Step::GraphAlgo(op) => match op {
                GraphAlgoOp::PageRank { rel, .. } => {
                    if cat.rel(rel).is_none() {
                        return Err(Error::new(format!("unknown rel: {rel}")));
                    }
                    let mut pr_fields = BTreeMap::new();
                    pr_fields.insert("id".into(), Type::Text);
                    pr_fields.insert("vertex".into(), Type::Text);
                    pr_fields.insert("score".into(), Type::F64);
                    scope.replace_fields(pr_fields);
                }
                GraphAlgoOp::ConnectedComponents { rel } => {
                    if let Some(r) = rel
                        && cat.rel(r).is_none()
                    {
                        return Err(Error::new(format!("unknown rel: {r}")));
                    }
                    let mut cc_fields = BTreeMap::new();
                    cc_fields.insert("id".into(), Type::Text);
                    cc_fields.insert("vertex".into(), Type::Text);
                    cc_fields.insert("component".into(), Type::I64);
                    scope.replace_fields(cc_fields);
                }
                GraphAlgoOp::WcojTriangles {
                    rel_ab,
                    rel_bc,
                    rel_ac,
                } => {
                    for r in [rel_ab, rel_bc, rel_ac] {
                        if cat.rel(r).is_none() {
                            return Err(Error::new(format!("unknown rel: {r}")));
                        }
                    }
                    let mut tri_fields = BTreeMap::new();
                    tri_fields.insert("a".into(), Type::Text);
                    tri_fields.insert("b".into(), Type::Text);
                    tri_fields.insert("c".into(), Type::Text);
                    scope.replace_fields(tri_fields);
                }
            },
            Step::GraphRag { rel, .. } => {
                if let Some(r) = rel
                    && cat.rel(r).is_none()
                {
                    return Err(Error::new(format!("unknown rel: {r}")));
                }
                scope.insert_field("_score".into(), Type::F64, cat);
                scope.insert_field("_bm25_score".into(), Type::F64, cat);
                scope.insert_field("_vec_score".into(), Type::F64, cat);
                scope.insert_field("_graph_ppr_score".into(), Type::F64, cat);
                scope.insert_field("highlighted_snippet".into(), Type::Text, cat);
            }
            Step::Search { mode, .. } => {
                let col = cat
                    .collection(&scope.primary)
                    .ok_or_else(|| Error::new(format!("unknown collection: {}", scope.primary)))?;
                match mode {
                    SearchMode::Lex | SearchMode::Bm25 => {
                        if !col.has_fts() {
                            return Err(Error::new(format!(
                                "search lex requires fts: {}",
                                scope.primary
                            )));
                        }
                    }
                    SearchMode::Vec => {
                        if !col.has_vec() {
                            return Err(Error::new(format!(
                                "search vec requires embedding: {}",
                                scope.primary
                            )));
                        }
                    }
                    SearchMode::Hybrid => {
                        if !col.has_fts() && !col.has_vec() {
                            return Err(Error::new(format!(
                                "search requires fts or embedding: {}",
                                scope.primary
                            )));
                        }
                        if !col.has_vec() {
                            return Err(Error::new(format!(
                                "search vec requires embedding: {}",
                                scope.primary
                            )));
                        }
                        if !col.has_fts() {
                            return Err(Error::new(format!(
                                "search lex requires fts: {}",
                                scope.primary
                            )));
                        }
                    }
                }
            }
            Step::Count { by } => {
                let by_ty = match by {
                    Some(by) => Some(require_field(&scope, by, cat)?),
                    None => None,
                };
                let primary = std::mem::take(&mut scope.primary);
                scope = match (by, by_ty) {
                    (Some(by), Some(by_ty)) => {
                        Scope::agg(primary, by.as_str(), by_ty, Type::I64, "hits".into())
                    }
                    _ => Scope::agg_total(primary, Type::I64, "hits".into()),
                };
            }
            Step::Sum { field, by } => {
                let ty = require_field(&scope, field, cat)?;
                if !ty.is_numeric() {
                    return Err(Error::new(format!(
                        "sum requires numeric field, found {}",
                        ty.name()
                    )));
                }
                let by_ty = match by {
                    Some(by) => Some(require_field(&scope, by, cat)?),
                    None => None,
                };
                let primary = std::mem::take(&mut scope.primary);
                scope = match (by, by_ty) {
                    (Some(by), Some(by_ty)) => {
                        Scope::agg(primary, by.as_str(), by_ty, Type::F64, field.as_str())
                    }
                    _ => Scope::agg_total(primary, Type::F64, field.as_str()),
                };
            }
            Step::Min { field, by } | Step::Max { field, by } => {
                let ty = require_field(&scope, field, cat)?;
                let by_ty = match by {
                    Some(by) => Some(require_field(&scope, by, cat)?),
                    None => None,
                };
                let primary = std::mem::take(&mut scope.primary);
                scope = match (by, by_ty) {
                    (Some(by), Some(by_ty)) => {
                        Scope::agg(primary, by.as_str(), by_ty, ty, field.as_str())
                    }
                    _ => Scope::agg_total(primary, ty, field.as_str()),
                };
            }
            Step::Avg { field, by } => {
                let ty = require_field(&scope, field, cat)?;
                if !ty.is_numeric() {
                    return Err(Error::new(format!(
                        "avg requires numeric field, found {}",
                        ty.name()
                    )));
                }
                let by_ty = match by {
                    Some(by) => Some(require_field(&scope, by, cat)?),
                    None => None,
                };
                let primary = std::mem::take(&mut scope.primary);
                scope = match (by, by_ty) {
                    (Some(by), Some(by_ty)) => {
                        Scope::agg(primary, by.as_str(), by_ty, Type::F64, field.as_str())
                    }
                    _ => Scope::agg_total(primary, Type::F64, field.as_str()),
                };
            }
            Step::Summarize { specs, by } => {
                if specs.is_empty() {
                    return Err(Error::new("summarize requires at least one metric"));
                }
                let mut out_fields = BTreeMap::new();
                let mut seen: BTreeSet<&str> = BTreeSet::new();
                for gk in by {
                    let ty = check_group_key(gk, &scope, cat)?;
                    if !seen.insert(gk.alias.as_str()) {
                        return Err(Error::new(format!(
                            "duplicate group key alias in summarize: {}",
                            gk.alias
                        )));
                    }
                    out_fields.insert(gk.alias.clone(), ty);
                }
                for spec in specs {
                    let out_ty = match &spec.func {
                        AggFunc::Count => Type::I64,
                        AggFunc::Sum(f) => {
                            let ty = require_field(&scope, f, cat)?;
                            if !ty.is_numeric() {
                                return Err(Error::new(format!(
                                    "sum requires numeric field, found {}",
                                    ty.name()
                                )));
                            }
                            if ty == Type::I64 {
                                Type::I64
                            } else {
                                Type::F64
                            }
                        }
                        AggFunc::Avg(f) => {
                            let ty = require_field(&scope, f, cat)?;
                            if !ty.is_numeric() {
                                return Err(Error::new(format!(
                                    "avg requires numeric field, found {}",
                                    ty.name()
                                )));
                            }
                            Type::F64
                        }
                        AggFunc::Min(f) | AggFunc::Max(f) => require_field(&scope, f, cat)?,
                        AggFunc::DCount(f) => {
                            require_field(&scope, f, cat)?;
                            Type::I64
                        }
                        AggFunc::Percentile { field, pct } => {
                            if !pct.is_finite() || !(0.0..=100.0).contains(pct) {
                                return Err(Error::new(
                                    "percentile target must be between 0 and 100",
                                ));
                            }
                            let ty = require_field(&scope, field, cat)?;
                            if !ty.is_numeric() {
                                return Err(Error::new(format!(
                                    "percentile requires numeric field, found {}",
                                    ty.name()
                                )));
                            }
                            Type::F64
                        }
                        AggFunc::ArgMax { order, value } | AggFunc::ArgMin { order, value } => {
                            require_field(&scope, order, cat)?;
                            require_field(&scope, value, cat)?
                        }
                    };
                    if !seen.insert(spec.alias.as_str()) {
                        return Err(Error::new(format!(
                            "duplicate summarize output field `{}`",
                            spec.alias
                        )));
                    }
                    out_fields.insert(spec.alias.clone(), out_ty);
                }
                scope.replace_fields(out_fields);
            }
            Step::ArgExtremum { order, by, .. } => {
                require_field(&scope, order, cat)?;
                let mut seen_by: BTreeSet<&str> = BTreeSet::new();
                for gk in by {
                    let gty = check_group_key(gk, &scope, cat)?;
                    if !seen_by.insert(gk.alias.as_str()) {
                        return Err(Error::new(format!(
                            "duplicate group key alias in arg_max/arg_min: {}",
                            gk.alias
                        )));
                    }
                    scope.insert_field(gk.alias.clone(), gty, cat);
                }
            }
            Step::Sort { field, .. } => {
                require_field(&scope, field, cat)?;
            }
            Step::Window {
                func,
                field,
                by,
                order,
                frame: _,
                as_field,
            } => {
                for b in by {
                    require_field(&scope, b, cat)?;
                }
                for s in order {
                    require_field(&scope, &s.field, cat)?;
                }
                let out_ty = match func {
                    crate::window::WindowFunction::RowNumber
                    | crate::window::WindowFunction::Rank
                    | crate::window::WindowFunction::DenseRank
                    | crate::window::WindowFunction::Count => Type::I64,
                    crate::window::WindowFunction::Sum
                    | crate::window::WindowFunction::Min
                    | crate::window::WindowFunction::Max => {
                        let f = field.as_ref().ok_or_else(|| {
                            Error::new(format!("{func} requires a field argument"))
                        })?;
                        let ty = require_field(&scope, f, cat)?;
                        if !ty.is_numeric() {
                            return Err(Error::new(format!(
                                "{func} requires numeric field, found {}",
                                ty.name()
                            )));
                        }
                        ty
                    }
                    crate::window::WindowFunction::Avg => {
                        let f = field.as_ref().ok_or_else(|| {
                            Error::new(format!("{func} requires a field argument"))
                        })?;
                        let ty = require_field(&scope, f, cat)?;
                        if !ty.is_numeric() {
                            return Err(Error::new(format!(
                                "avg requires numeric field, found {}",
                                ty.name()
                            )));
                        }
                        Type::F64
                    }
                    crate::window::WindowFunction::Lead { .. }
                    | crate::window::WindowFunction::Lag { .. }
                    | crate::window::WindowFunction::FirstValue
                    | crate::window::WindowFunction::LastValue => {
                        let f = field.as_ref().ok_or_else(|| {
                            Error::new(format!("{func} requires a field argument"))
                        })?;
                        require_field(&scope, f, cat)?
                    }
                };
                scope.insert_field(as_field.clone(), out_ty, cat);
            }
            Step::Skip { n } => {
                if *n < 0 {
                    return Err(Error::new("skip/offset must be ≥ 0"));
                }
            }
            Step::Take { n } => {
                if let Some(v) = n
                    && *v < 0
                {
                    return Err(Error::new("take must be ≥ 0"));
                }
            }
            Step::Union(rhs) => {
                let right = check_query(rhs, cat, env)?;
                check_union_cols(&scope, &right, cat)?;
            }
        }
    }
    Ok(scope)
}

fn check_group_key(gk: &GroupKey, scope: &Scope, cat: &Catalog) -> Result<Type, Error> {
    match &gk.expr {
        GroupExpr::Field(f) => require_field(scope, f, cat),
        GroupExpr::Bin { field, step } => {
            let fty = require_field(scope, field, cat)?;
            match (fty, step) {
                (Type::Time, BinStep::Duration(ms)) => {
                    if *ms <= 0 {
                        return Err(Error::new("bin duration step must be positive"));
                    }
                    Ok(Type::Time)
                }
                (Type::I64, BinStep::Int(n)) => {
                    if *n <= 0 {
                        return Err(Error::new("bin step must be positive"));
                    }
                    Ok(Type::I64)
                }
                (Type::F64, BinStep::Int(n)) => {
                    if *n <= 0 {
                        return Err(Error::new("bin step must be positive"));
                    }
                    Ok(Type::F64)
                }
                (Type::I64 | Type::F64, BinStep::Float(x)) => {
                    if !x.is_finite() || *x <= 0.0 {
                        return Err(Error::new("bin step must be positive and finite"));
                    }
                    Ok(Type::F64)
                }
                (Type::Time, _) => Err(Error::new(
                    "bin() on a time field requires a positive duration step (e.g. 5m, 1h, 1d)",
                )),
                (_, BinStep::Duration(_)) => Err(Error::new(format!(
                    "bin() with duration step requires a time field, found {}",
                    fty.name()
                ))),
                (other, _) => Err(Error::new(format!(
                    "bin() requires time or numeric field, found {}",
                    other.name()
                ))),
            }
        }
    }
}

fn check_union_cols(left: &Scope, right: &Scope, cat: &Catalog) -> Result<(), Error> {
    let lf = left.materialized_fields(cat);
    let rf = right.materialized_fields(cat);
    if lf.len() != rf.len() || lf.iter().zip(rf.iter()).any(|((lk, _), (rk, _))| lk != rk) {
        let l: Vec<&str> = lf.iter().map(|(k, _)| *k).collect();
        let r: Vec<&str> = rf.iter().map(|(k, _)| *k).collect();
        return Err(Error::new(format!(
            "union columns mismatch: [{}] vs [{}]",
            l.join(", "),
            r.join(", ")
        )));
    }
    for (&(name, lty), &(_, rty)) in lf.iter().zip(rf.iter()) {
        if !types_ok(rty, lty) && !types_ok(lty, rty) {
            return Err(Error::new(format!(
                "union type mismatch: {name} {} vs {}",
                lty.name(),
                rty.name()
            )));
        }
    }
    Ok(())
}

fn pred_fields_present_in_record(pred: &Pred, record: &Record) -> bool {
    match pred {
        Pred::And(a, b) | Pred::Or(a, b) => {
            pred_fields_present_in_record(a, record) && pred_fields_present_in_record(b, record)
        }
        Pred::Not(inner) => pred_fields_present_in_record(inner, record),
        Pred::Cmp { field, .. }
        | Pred::IsNull { field, .. }
        | Pred::In { field, .. }
        | Pred::Has { field, .. }
        | Pred::Contains { field, .. }
        | Pred::Regex { field, .. } => record_literal_val(record, field).is_some(),
    }
}

fn check_edge_props_record(
    rec: &Record,
    rel: &catalog::Rel,
    cat: &Catalog,
    is_update: bool,
) -> Result<(), Error> {
    for (fname, val) in &rec.fields {
        if let Some(info) = rel.fields.get(fname) {
            check_field_value(val, &rel.name, fname, info, cat)?;
        } else if fname == "weight" {
            check_value_as(val, Type::F64, cat)?;
        } else if !rel.fields.is_empty() {
            return Err(Error::new(format!(
                "unknown edge property `{fname}` on typed rel `{}`",
                rel.name
            )));
        } else {
            // Untyped rel: allow arbitrary valid scalar literal
            let _ = value_type(val, cat)?;
        }
    }
    if !is_update {
        for (fname, info) in &rel.fields {
            if info.is_non_null() && !rec.fields.iter().any(|(k, _)| k == fname) {
                return Err(Error::new(format!(
                    "non-null edge property `{}.{fname}` cannot be missing",
                    rel.name
                )));
            }
        }
    }
    Ok(())
}

fn check_field_value(
    value: &Value,
    collection: &str,
    fname: &str,
    info: &catalog::FieldInfo,
    cat: &Catalog,
) -> Result<(), Error> {
    if matches!(value, Value::Param(_)) {
        return Ok(());
    }
    if let Value::Name(n) = value
        && n == "null"
    {
        if info.is_non_null() {
            return Err(Error::new(format!(
                "non-null field `{collection}.{fname}` cannot be null"
            ))
            .with_code(crate::error::ErrorCode::CheckSchema)
            .with_collection(collection.to_string())
            .with_field(fname.to_string()));
        }
        return Ok(());
    }
    if let Some(ref u) = info.union {
        if !u.matches_ast_value(value, cat) {
            let got = value_type(value, cat)
                .map(Type::name)
                .unwrap_or("invalid literal");
            return Err(Error::new(format!(
                "type mismatch on `{collection}.{fname}`: expected {u}, found {got}"
            ))
            .with_code(crate::error::ErrorCode::CheckType)
            .with_collection(collection.to_string())
            .with_field(fname.to_string()));
        }
        return Ok(());
    }
    check_value_as(value, info.ty, cat)
}

fn check_missing_non_null_fields<'a>(
    present_keys: impl Iterator<Item = &'a str>,
    collection: &str,
    col: &catalog::Collection,
) -> Result<(), Error> {
    let mut present: smallvec::SmallVec<[&str; 16]> = smallvec::SmallVec::new();
    for k in present_keys {
        present.push(k);
    }
    for (fname, info) in &col.fields {
        if info.is_non_null() && !present.contains(&fname.as_str()) {
            return Err(Error::new(format!(
                "non-null field `{collection}.{fname}` cannot be missing on insert"
            ))
            .with_code(crate::error::ErrorCode::CheckSchema)
            .with_collection(collection.to_string())
            .with_field(fname.clone()));
        }
    }
    Ok(())
}

fn check_record_col(
    record: &Record,
    collection: &str,
    col: &catalog::Collection,
    cat: &Catalog,
    is_update: bool,
) -> Result<(), Error> {
    let mut layer_raw = false;
    for (name, value) in &record.fields {
        let info = col
            .field(name)
            .ok_or_else(|| unknown_col_field_err(name, col))?;
        if is_update
            && name == "layer"
            && let Value::String(s) = value
        {
            layer_raw = s.as_ref() == "raw";
        }
        check_field_value(value, collection, name, info, cat)?;
    }
    if !is_update {
        check_missing_non_null_fields(
            record.fields.iter().map(|(k, _)| k.as_str()),
            collection,
            col,
        )?;
    }
    if is_update {
        for (name, _) in &record.fields {
            for g in &cat.guards {
                if g.collection == collection && &g.field == name {
                    if !pred_fields_present_in_record(&g.pred, record)
                        || eval_record_pred(&g.pred, record)
                    {
                        return Err(Error::new(format!("immutable field: {collection}.{name}")));
                    }
                }
            }
        }
        if layer_raw && record.fields.iter().any(|(n, _)| n == "body") {
            return Err(Error::new(format!("immutable field: {collection}.body")));
        }
    }
    Ok(())
}

fn record_literal_val<'a>(record: &'a Record, field: &Field) -> Option<&'a Value> {
    let key = field.as_cow_str();
    record
        .fields
        .iter()
        .rfind(|(k, _)| k.as_str() == key.as_ref())
        .map(|(_, v)| v)
        .filter(|v| {
            matches!(
                v,
                Value::String(_) | Value::Int(_) | Value::Float(_) | Value::Bool(_)
            )
        })
}

fn record_val_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::String(a), Value::String(b)) => a == b,
        (Value::String(a), Value::Name(b)) => a.as_ref() == b.as_str(),
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => !a.is_nan() && !b.is_nan() && a == b,
        (Value::Int(a), Value::Float(b)) | (Value::Float(b), Value::Int(a)) => {
            b.is_finite() && b.fract() == 0.0 && (*a as f64) == *b
        }
        (Value::Int(a), Value::Duration(d)) => *a == d.as_millis(),
        (Value::Float(a), Value::Duration(d)) => {
            a.is_finite() && a.fract() == 0.0 && (d.as_millis() as f64) == *a
        }
        _ => false,
    }
}

fn record_val_cmp(left: &Value, right: &Value) -> Option<std::cmp::Ordering> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Int(a), Value::Duration(d)) => Some(a.cmp(&d.as_millis())),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
        (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
        (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
        (Value::Float(a), Value::Duration(d)) => a.partial_cmp(&(d.as_millis() as f64)),
        (Value::String(a), Value::String(b)) => Some(a.as_ref().cmp(b.as_ref())),
        (Value::String(a), Value::Name(b)) => Some(a.as_ref().cmp(b.as_str())),
        _ => None,
    }
}

fn eval_record_pred(pred: &Pred, record: &Record) -> bool {
    match pred {
        Pred::And(a, b) => eval_record_pred(a, record) && eval_record_pred(b, record),
        Pred::Or(a, b) => eval_record_pred(a, record) || eval_record_pred(b, record),
        Pred::Not(inner) => !eval_record_pred(inner, record),
        Pred::IsNull { field, negated } => {
            let is_null = record_literal_val(record, field).is_none();
            if *negated { !is_null } else { is_null }
        }
        Pred::In { field, values } => record_literal_val(record, field)
            .is_some_and(|l| values.iter().any(|v| record_val_eq(l, v))),
        Pred::Cmp { field, op, value } => {
            let Some(left) = record_literal_val(record, field) else {
                return matches!(op, CmpOp::Ne);
            };
            match op {
                CmpOp::Eq => record_val_eq(left, value),
                CmpOp::Ne => !record_val_eq(left, value),
                CmpOp::Gt | CmpOp::Lt | CmpOp::Ge | CmpOp::Le => {
                    let Some(ord) = record_val_cmp(left, value) else {
                        return false;
                    };
                    match op {
                        CmpOp::Gt => ord == std::cmp::Ordering::Greater,
                        CmpOp::Lt => ord == std::cmp::Ordering::Less,
                        CmpOp::Ge => ord != std::cmp::Ordering::Less,
                        CmpOp::Le => ord != std::cmp::Ordering::Greater,
                        _ => false,
                    }
                }
            }
        }
        Pred::Contains { field, needle } => matches!(
            record_literal_val(record, field),
            Some(Value::String(s)) if s.contains(needle.as_str())
        ),
        Pred::Has { field, ci, needle } => {
            let Some(Value::String(s)) = record_literal_val(record, field) else {
                return false;
            };
            if needle.is_empty() {
                return false;
            }
            if !*ci {
                return s
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|w| w == needle);
            }
            if s.is_ascii() && needle.is_ascii() {
                return s
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .any(|w| w.eq_ignore_ascii_case(needle));
            }
            let needle_lower = needle.to_lowercase();
            s.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|w| w.eq_ignore_ascii_case(needle) || w.to_lowercase() == needle_lower)
        }
        Pred::Regex {
            field,
            pattern,
            flags,
        } => {
            let Some(Value::String(s)) = record_literal_val(record, field) else {
                return false;
            };
            let limit = crate::eval::active_max_regex_bytes();
            let mut b = regex::RegexBuilder::new(pattern);
            b.size_limit(limit);
            b.dfa_size_limit(limit);
            if flags.contains('i') {
                b.case_insensitive(true);
            }
            b.build().is_ok_and(|re| re.is_match(s))
        }
    }
}

fn check_value_as(value: &Value, expected: Type, cat: &Catalog) -> Result<(), Error> {
    if matches!(value, Value::Param(_)) {
        return Ok(());
    }
    let got = value_type(value, cat)?;
    if types_ok(got, expected) {
        Ok(())
    } else {
        Err(Error::new(format!(
            "type mismatch: expected {}, found {}",
            expected.name(),
            got.name()
        )))
    }
}

fn value_type(value: &Value, cat: &Catalog) -> Result<Type, Error> {
    match value {
        Value::String(_) => Ok(Type::Text),
        Value::Int(_) => Ok(Type::I64),
        Value::Float(_) => Ok(Type::F64),
        Value::Bool(_) => Ok(Type::Bool),
        Value::Timestamp(_) | Value::Now | Value::NowMinus(_) => Ok(Type::Time),
        Value::Duration(_) => Ok(Type::Dur),
        Value::Param(_) => Ok(Type::Var),
        Value::Name(n) => {
            if cat.rel(n).is_some() {
                Ok(Type::Rel)
            } else {
                Err(Error::new(format!("unknown name: {n}")))
            }
        }
    }
}

fn types_ok(got: Type, expected: Type) -> bool {
    got == expected
        || got == Type::Var
        || expected == Type::Var
        || matches!(
            (got, expected),
            (Type::Text, Type::Id | Type::Uri | Type::Rel | Type::Var)
                | (Type::Id, Type::Text | Type::Uri)
                | (Type::I64, Type::F64)
                | (Type::F64, Type::I64)
                | (Type::Rel, Type::Text)
        )
}

fn check_pred(pred: &Pred, scope: &Scope, cat: &Catalog) -> Result<(), Error> {
    let base_col = if scope.base_from_catalog {
        cat.collection(&scope.primary)
    } else {
        None
    };
    let mut last_field: Option<(&str, Type)> = None;
    check_pred_inner(pred, scope, base_col, cat, &mut last_field)
}

#[inline]
fn require_pred_field<'p>(
    scope: &Scope,
    base_col: Option<&catalog::Collection>,
    field: &'p Field,
    cat: &Catalog,
    last_field: &mut Option<(&'p str, Type)>,
) -> Result<Type, Error> {
    if let Some(leaf) = field.leaf() {
        if let Some((prev_name, prev_ty)) = *last_field
            && prev_name == leaf
        {
            return Ok(prev_ty);
        }
        let found = if scope.fields.is_empty() {
            base_col.and_then(|c| c.field(leaf)).map(|i| i.ty)
        } else {
            scope
                .fields
                .get(leaf)
                .copied()
                .or_else(|| base_col.and_then(|c| c.field(leaf)).map(|i| i.ty))
        };
        let ty = found.ok_or_else(|| unknown_scope_field_err(leaf, scope, cat))?;
        *last_field = Some((leaf, ty));
        return Ok(ty);
    }
    require_field(scope, field, cat)
}

fn check_pred_inner<'p>(
    pred: &'p Pred,
    scope: &Scope,
    base_col: Option<&catalog::Collection>,
    cat: &Catalog,
    last_field: &mut Option<(&'p str, Type)>,
) -> Result<(), Error> {
    match pred {
        Pred::And(a, b) | Pred::Or(a, b) => {
            check_pred_inner(a, scope, base_col, cat, last_field)?;
            check_pred_inner(b, scope, base_col, cat, last_field)?;
        }
        Pred::Not(inner) => {
            check_pred_inner(inner, scope, base_col, cat, last_field)?;
        }
        Pred::IsNull { field, .. } => {
            require_pred_field(scope, base_col, field, cat, last_field)?;
        }
        Pred::In { field, values } => {
            let lty = require_pred_field(scope, base_col, field, cat, last_field)?;
            if values.is_empty() {
                return Err(Error::new("empty `in` list"));
            }
            let union_opt = field
                .leaf()
                .and_then(|lf| base_col.and_then(|c| c.field(lf)))
                .and_then(|fi| fi.union.as_ref());
            for v in values {
                if let Some(u) = union_opt {
                    if !u.matches_ast_value(v, cat) {
                        let rty = value_type(v, cat)?;
                        return Err(Error::new(format!(
                            "type mismatch in `in`: {u} vs {}",
                            rty.name()
                        ))
                        .with_code(crate::error::ErrorCode::CheckType));
                    }
                    continue;
                }
                let rty = value_type(v, cat)?;
                if !types_ok(rty, lty) && !types_ok(lty, rty) {
                    return Err(Error::new(format!(
                        "type mismatch in `in`: {} vs {}",
                        lty.name(),
                        rty.name()
                    )));
                }
            }
        }
        Pred::Cmp { field, op, value } => {
            let lty = require_pred_field(scope, base_col, field, cat, last_field)?;
            if let Some(u) = field
                .leaf()
                .and_then(|lf| base_col.and_then(|c| c.field(lf)))
                .and_then(|fi| fi.union.as_ref())
            {
                if !u.matches_ast_value(value, cat) {
                    let rty = value_type(value, cat)?;
                    return Err(Error::new(format!(
                        "type mismatch: {u} {} {}",
                        op.as_str(),
                        rty.name()
                    ))
                    .with_code(crate::error::ErrorCode::CheckType));
                }
                if matches!(op, CmpOp::Gt | CmpOp::Lt | CmpOp::Ge | CmpOp::Le)
                    && !matches!(value, Value::Param(_))
                {
                    let rty = value_type(value, cat)?;
                    let ord_ok = matches!(rty, Type::I64 | Type::F64 | Type::Time | Type::Dur);
                    if !ord_ok {
                        return Err(Error::new(format!(
                            "type mismatch: {u} {} {}",
                            op.as_str(),
                            rty.name()
                        ))
                        .with_code(crate::error::ErrorCode::CheckType));
                    }
                }
                return Ok(());
            }
            let rty = value_type(value, cat)?;
            match op {
                CmpOp::Eq | CmpOp::Ne => {
                    if !types_ok(rty, lty) && !types_ok(lty, rty) {
                        return Err(Error::new(format!(
                            "type mismatch: {} {} {}",
                            lty.name(),
                            op.as_str(),
                            rty.name()
                        )));
                    }
                }
                CmpOp::Gt | CmpOp::Lt | CmpOp::Ge | CmpOp::Le => {
                    let ok = rty == Type::Var
                        || lty == Type::Var
                        || matches!(
                            (lty, rty),
                            (Type::Time, Type::Time)
                                | (Type::Dur, Type::Dur)
                                | (Type::I64 | Type::F64, Type::I64 | Type::F64)
                        );
                    if !ok {
                        return Err(Error::new(format!(
                            "type mismatch: {} {} {}",
                            lty.name(),
                            op.as_str(),
                            rty.name()
                        )));
                    }
                }
            }
        }
        Pred::Has { field, .. } => {
            let ty = require_pred_field(scope, base_col, field, cat, last_field)?;
            if !ty.is_textish() {
                return Err(Error::new(format!(
                    "has requires text, found {} ({})",
                    ty.name(),
                    field.as_str()
                )));
            }
        }
        Pred::Contains { field, .. } => {
            let ty = require_pred_field(scope, base_col, field, cat, last_field)?;
            if !ty.is_textish() {
                return Err(Error::new(format!(
                    "`~` requires text, found {} ({})",
                    ty.name(),
                    field.as_str()
                )));
            }
        }
        Pred::Regex {
            field,
            pattern,
            flags,
        } => {
            let ty = require_pred_field(scope, base_col, field, cat, last_field)?;
            if !ty.is_textish() {
                return Err(Error::new(format!(
                    "`~` requires text, found {} ({})",
                    ty.name(),
                    field.as_str()
                )));
            }
            validate_regex(pattern, flags)?;
        }
    }
    Ok(())
}

const MAX_VALID_REGEX_CACHE: usize = 256;

thread_local! {
    static VALID_REGEX_CACHE: std::cell::RefCell<[rustc_hash::FxHashSet<Box<str>>; 2]> =
        std::cell::RefCell::new([
            rustc_hash::FxHashSet::default(),
            rustc_hash::FxHashSet::default(),
        ]);
}

pub fn validate_regex(pattern: &str, flags: &str) -> Result<(), Error> {
    let mut ci = false;
    for f in flags.chars() {
        if f == 'i' {
            ci = true;
        } else {
            return Err(Error::new(format!("unknown regex flag `{f}`")));
        }
    }
    let limit = crate::eval::active_max_regex_bytes();
    let use_default_cache = limit == crate::eval::DEFAULT_MAX_REGEX_BYTES;
    let slot = usize::from(ci);
    if use_default_cache {
        let cached = VALID_REGEX_CACHE
            .try_with(|cell| cell.borrow()[slot].contains(pattern))
            .unwrap_or(false);
        if cached {
            return Ok(());
        }
    }
    let mut b = regex::RegexBuilder::new(pattern);
    b.size_limit(limit);
    b.dfa_size_limit(limit);
    if ci {
        b.case_insensitive(true);
    }
    b.build()
        .map_err(|e| Error::new(format!("invalid regex literal: {e}")))?;
    if use_default_cache {
        let _ = VALID_REGEX_CACHE.try_with(|cell| {
            let mut sets = cell.borrow_mut();
            if sets[slot].len() >= MAX_VALID_REGEX_CACHE {
                sets[slot].clear();
            }
            sets[slot].insert(Box::from(pattern));
        });
    }
    Ok(())
}

fn require_field(scope: &Scope, field: &Field, cat: &Catalog) -> Result<Type, Error> {
    let key = field.as_cow_str();
    scope
        .ty_of(&key, cat)
        .ok_or_else(|| unknown_scope_field_err(&key, scope, cat))
}

#[derive(Debug, Clone, Default)]
pub struct Bindings {
    scopes: BTreeMap<String, Scope>,
}

impl Bindings {
    pub fn new() -> Self {
        Self {
            scopes: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, name: String, scope: Scope) {
        self.scopes.insert(name, scope);
    }

    pub fn get(&self, name: &str) -> Option<&Scope> {
        self.scopes.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.scopes.contains_key(name)
    }
}

#[derive(Debug, Clone)]
pub struct Scope {
    pub primary: String,
    /// When `true`, `primary` names a catalog collection whose unprojected fields are
    /// resolved directly from `cat.collection(&self.primary)` without allocating/cloning
    /// a `BTreeMap` of every field name.
    base_from_catalog: bool,
    fields: BTreeMap<String, Type>,
}

impl Scope {
    #[inline]
    fn from_col(collection: &str, _col: &catalog::Collection) -> Self {
        Self {
            primary: collection.to_string(),
            base_from_catalog: true,
            fields: BTreeMap::new(),
        }
    }

    #[inline]
    fn ty_of(&self, name: &str, cat: &Catalog) -> Option<Type> {
        if let Some(&ty) = self.fields.get(name) {
            return Some(ty);
        }
        if self.base_from_catalog
            && let Some(col) = cat.collection(&self.primary)
        {
            return col.field(name).map(|info| info.ty);
        }
        None
    }

    fn replace_fields(&mut self, next: BTreeMap<String, Type>) {
        self.base_from_catalog = false;
        self.fields = next;
    }

    fn insert_field(&mut self, name: String, ty: Type, _cat: &Catalog) {
        self.fields.insert(name, ty);
    }

    fn materialized_fields<'a>(&'a self, cat: &'a Catalog) -> Vec<(&'a str, Type)> {
        if !self.base_from_catalog {
            return self.fields.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        }
        let mut merged: BTreeMap<&'a str, Type> = BTreeMap::new();
        if let Some(col) = cat.collection(&self.primary) {
            for (k, info) in &col.fields {
                merged.insert(k.as_str(), info.ty);
            }
        }
        for (k, &v) in &self.fields {
            merged.insert(k.as_str(), v);
        }
        merged.into_iter().collect()
    }

    fn add_join(&mut self, collection: &str, cat: &Catalog) -> Result<(), Error> {
        let col = cat
            .collection(collection)
            .ok_or_else(|| Error::new(format!("unknown collection: {collection}")))?;
        for (name, info) in &col.fields {
            self.fields.insert(format!("{collection}.{name}"), info.ty);
        }
        Ok(())
    }

    fn add_bind_col(&mut self, bind: &str, col: &catalog::Collection) {
        let mut key = String::with_capacity(bind.len() + 16);
        for (name, info) in &col.fields {
            key.clear();
            key.push_str(bind);
            key.push('.');
            key.push_str(name);
            self.fields.insert(key.clone(), info.ty);
        }
    }

    fn add_edge_bind_with_rel(&mut self, bind: &str, rel: Option<&catalog::Rel>) {
        self.fields.insert(format!("{bind}.rel"), Type::Rel);
        self.fields.insert(format!("{bind}.from"), Type::Text);
        self.fields.insert(format!("{bind}.to"), Type::Text);
        self.fields.insert(format!("{bind}.weight"), Type::F64);
        if let Some(r) = rel {
            for (fname, info) in &r.fields {
                self.fields.insert(format!("{bind}.{fname}"), info.ty);
            }
        }
    }

    fn agg(primary: String, by: String, by_ty: Type, metric_ty: Type, metric: String) -> Self {
        let mut fields = BTreeMap::new();
        fields.insert(by, by_ty);
        fields.insert(metric, metric_ty);
        Self {
            primary,
            base_from_catalog: false,
            fields,
        }
    }

    fn agg_total(primary: String, metric_ty: Type, metric: String) -> Self {
        let mut fields = BTreeMap::new();
        fields.insert(metric, metric_ty);
        Self {
            primary,
            base_from_catalog: false,
            fields,
        }
    }

    fn edges() -> Self {
        let mut fields = BTreeMap::new();
        fields.insert("rel".into(), Type::Rel);
        fields.insert("from".into(), Type::Text);
        fields.insert("to".into(), Type::Text);
        Self {
            primary: "edges".into(),
            base_from_catalog: false,
            fields,
        }
    }
}

fn scope_of(collection: &str, cat: &Catalog) -> Result<Scope, Error> {
    let col = cat
        .collection(collection)
        .ok_or_else(|| unknown_collection_err(collection, cat, None))?;
    Ok(Scope::from_col(collection, col))
}

pub fn collection_of(source: &Source) -> &str {
    match source {
        Source::Collection(n) => n,
        Source::Page(_) => "docs",
        Source::Catalog => "catalog",
    }
}

/// Typecheck `stmts` and also report the final query's ordered output `(field_name, type_name)` annotations (`LIN-0507`).
pub(crate) fn check_program_output_fields(
    stmts: &[Stmt],
    cat: &Catalog,
) -> Result<(Option<Catalog>, Vec<(String, String)>), Error> {
    let mut env = Bindings::new();
    let mut staged: Option<Catalog> = None;
    let mut last_output: Vec<(String, String)> = Vec::new();

    for stmt in stmts {
        let view = staged.as_ref().unwrap_or(cat);
        if let Stmt::Let { name, query } = stmt {
            if view.collection(name).is_some() || name == "catalog" {
                return Err(Error::new(format!("cannot bind over collection: {name}")));
            }
            let scope = check_query(query, view, &env)?;
            if env.contains(name) {
                return Err(Error::new(format!("binding exists: {name}")));
            }
            env.insert(name.clone(), scope);
            last_output.clear();
            continue;
        }
        match stmt {
            Stmt::Query(q) | Stmt::IdbSlice { query: q } => {
                let scope = check_query(q, view, &env)?;
                last_output = extract_ordered_output_fields(q, &scope, view);
            }
            _ => {
                check_in(stmt, view, &env)?;
                last_output.clear();
            }
        }
        if let Stmt::Decl(d) = stmt {
            staged.get_or_insert_with(|| cat.clone()).apply_decl(d)?;
        }
    }
    Ok((staged, last_output))
}

fn extract_ordered_output_fields(q: &Query, scope: &Scope, cat: &Catalog) -> Vec<(String, String)> {
    // Preserve explicit projection order when the last shaping step is `Project`.
    for step in q.steps.iter().rev() {
        match step {
            Step::Take { .. } | Step::Skip { .. } | Step::Sort { .. } | Step::Filter(_) => continue,
            Step::Project(fields) => {
                return fields
                    .iter()
                    .map(|f| {
                        let key = f.as_str();
                        let ty = scope.ty_of(&key, cat).unwrap_or(Type::Var);
                        (key, ty.name().to_string())
                    })
                    .collect();
            }
            Step::Summarize { specs, by } => {
                let mut out = Vec::with_capacity(by.len() + specs.len());
                for gk in by {
                    let ty = scope.ty_of(&gk.alias, cat).unwrap_or(Type::Var);
                    out.push((gk.alias.clone(), ty.name().to_string()));
                }
                for sp in specs {
                    let ty = scope.ty_of(&sp.alias, cat).unwrap_or(Type::Var);
                    out.push((sp.alias.clone(), ty.name().to_string()));
                }
                return out;
            }
            _ => break,
        }
    }
    scope
        .materialized_fields(cat)
        .into_iter()
        .map(|(k, ty)| (k.to_string(), ty.name().to_string()))
        .collect()
}

/// Collect machine-readable [`CheckDiagnostic`]s against the default fixture catalog (`LIN-0505`, `LIN-0506`, `LIN-0508`).
pub fn check_diagnostics(src: &str) -> Vec<CheckDiagnostic> {
    let cat = catalog::fixture();
    check_diagnostics_with_catalog(src, &cat)
}

/// Collect machine-readable [`CheckDiagnostic`]s against an explicit [`Catalog`] (`LIN-0505`, `LIN-0506`, `LIN-0508`).
pub fn check_diagnostics_with_catalog(src: &str, cat: &Catalog) -> Vec<CheckDiagnostic> {
    let stmts = match crate::parse::parse_program(src) {
        Ok(s) => s,
        Err(err) => {
            let span = err.pos.map(|p| token_span_around(src, p));
            return vec![CheckDiagnostic {
                kind: DiagnosticKind::SyntaxError,
                message: err.message,
                collection: None,
                field: None,
                suggestion: None,
                span,
            }];
        }
    };

    let mut out = Vec::new();
    let mut env = Bindings::new();
    let mut staged: Option<Catalog> = None;

    for stmt in &stmts {
        let view = staged.as_ref().unwrap_or(cat);
        if let Stmt::Let { name, query } = stmt {
            if view.collection(name).is_some() || name == "catalog" {
                out.push(CheckDiagnostic {
                    kind: DiagnosticKind::SemanticError,
                    message: format!("cannot bind over collection: {name}"),
                    collection: Some(name.clone()),
                    field: None,
                    suggestion: None,
                    span: find_ident_span(src, name),
                });
                continue;
            }
            match check_query(query, view, &env) {
                Ok(scope) => {
                    if env.contains(name) {
                        out.push(CheckDiagnostic {
                            kind: DiagnosticKind::SemanticError,
                            message: format!("binding exists: {name}"),
                            collection: None,
                            field: None,
                            suggestion: None,
                            span: find_ident_span(src, name),
                        });
                    } else {
                        env.insert(name.clone(), scope);
                    }
                }
                Err(e) => {
                    out.push(diagnostic_from_error(
                        src,
                        &e,
                        Some(collection_of(&query.source)),
                        Some(query),
                        view,
                    ));
                }
            }
            continue;
        }

        if let Err(e) = check_in(stmt, view, &env) {
            let (stmt_col, stmt_q) = stmt_context(stmt);
            out.push(diagnostic_from_error(src, &e, stmt_col, stmt_q, view));
            continue;
        }
        if let Stmt::Decl(d) = stmt
            && let Err(e) = staged.get_or_insert_with(|| cat.clone()).apply_decl(d)
        {
            let err_view = staged.as_ref().unwrap_or(cat);
            out.push(diagnostic_from_error(src, &e, None, None, err_view));
        }
    }

    out
}

fn stmt_context(stmt: &Stmt) -> (Option<&str>, Option<&Query>) {
    match stmt {
        Stmt::Query(q) | Stmt::IdbSlice { query: q } => (Some(collection_of(&q.source)), Some(q)),
        Stmt::Insert { collection, .. }
        | Stmt::InsertRows { collection, .. }
        | Stmt::Update { collection, .. }
        | Stmt::Delete { collection, .. }
        | Stmt::Reembed { collection, .. } => (Some(collection.as_str()), None),
        Stmt::AppendFacts { .. } => (Some("facts"), None),
        Stmt::Decl(Decl::Guard { collection, .. })
        | Stmt::Decl(Decl::Filter { collection, .. })
        | Stmt::Decl(Decl::Index { collection, .. }) => (Some(collection.as_str()), None),
        Stmt::Decl(Decl::Constraint(c)) => (Some(c.collection.as_str()), None),
        _ => (None, None),
    }
}

/// Static expectation recorded for a `:param` / `$param` placeholder in [`crate::PreparedNamed`] (`LIN-0458`).
#[derive(Debug, Clone)]
pub(crate) struct ParamExpectation {
    pub collection: Option<String>,
    pub field: Option<String>,
    pub expected_type: Type,
    pub field_info: Option<catalog::FieldInfo>,
    pub allow_null_literal: bool,
    pub strict_numeric_or_type: bool,
}

impl ParamExpectation {
    pub(crate) fn validate_value(
        &self,
        param_name: &str,
        value: &Value,
        cat: &Catalog,
    ) -> Result<(), Error> {
        if matches!(value, Value::Param(_)) {
            return Err(Error::check(format!(
                "parameter `{param_name}` cannot bind another unbound parameter placeholder"
            ))
            .with_code(crate::error::ErrorCode::CheckSchema));
        }
        if let Value::Name(n) = value
            && n == "null"
        {
            if !self.allow_null_literal {
                return Err(Error::check(format!(
                    "parameter `{param_name}` cannot bind `null` in this context"
                ))
                .with_code(crate::error::ErrorCode::CheckType));
            }
            if let Some(ref fi) = self.field_info
                && fi.is_non_null()
            {
                return Err(Error::check(format!(
                    "parameter `{param_name}` cannot bind `null` to non-null field `{}`",
                    self.field.as_deref().unwrap_or(param_name)
                ))
                .with_code(crate::error::ErrorCode::CheckSchema));
            }
            return Ok(());
        }
        if let Some(ref fi) = self.field_info
            && let Some(ref u) = fi.union
        {
            if !u.matches_ast_value(value, cat) {
                let got = value_type(value, cat)
                    .map(Type::name)
                    .unwrap_or("invalid value");
                return Err(Error::check(format!(
                    "type mismatch for parameter `{param_name}`: expected {u}, found {got}"
                ))
                .with_code(crate::error::ErrorCode::CheckType));
            }
            return Ok(());
        }
        let got =
            value_type(value, cat).map_err(|e| e.with_code(crate::error::ErrorCode::CheckType))?;
        let ok = if self.strict_numeric_or_type && self.expected_type == Type::I64 {
            matches!(got, Type::I64)
        } else {
            types_ok(got, self.expected_type)
        };
        if !ok {
            let mut err = Error::check(format!(
                "type mismatch for parameter `{param_name}`: expected {}, found {}",
                self.expected_type.name(),
                got.name()
            ))
            .with_code(crate::error::ErrorCode::CheckType);
            if let Some(ref col) = self.collection {
                err = err.with_collection(col.clone());
            }
            if let Some(ref fld) = self.field {
                err = err.with_field(fld.clone());
            }
            return Err(err);
        }
        Ok(())
    }
}

/// Extract ordered parameter names and static type/nullability expectations across `stmts` (`LIN-0458`).
pub(crate) fn collect_param_expectations(
    stmts: &[Stmt],
    cat: &Catalog,
) -> (Vec<String>, BTreeMap<String, Vec<ParamExpectation>>) {
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, Vec<ParamExpectation>> = BTreeMap::new();
    let mut env = Bindings::new();
    let mut staged: Option<Catalog> = None;

    let mut push_exp = |pname: &str, exp: ParamExpectation| {
        if !order.iter().any(|x| x == pname) {
            order.push(pname.to_string());
        }
        map.entry(pname.to_string()).or_default().push(exp);
    };

    fn walk_pred_params(
        pred: &Pred,
        scope: &Scope,
        cat: &Catalog,
        push: &mut dyn FnMut(&str, ParamExpectation),
    ) {
        match pred {
            Pred::And(a, b) | Pred::Or(a, b) => {
                walk_pred_params(a, scope, cat, push);
                walk_pred_params(b, scope, cat, push);
            }
            Pred::Not(inner) => walk_pred_params(inner, scope, cat, push),
            Pred::Cmp { field, value, .. } => {
                if let Value::Param(pname) = value {
                    let fname = field.as_str();
                    let expected_type = scope.ty_of(&fname, cat).unwrap_or(Type::Var);
                    let finfo = field
                        .leaf()
                        .and_then(|lf| cat.collection(&scope.primary).and_then(|c| c.field(lf)))
                        .cloned();
                    push(
                        pname,
                        ParamExpectation {
                            collection: Some(scope.primary.clone()),
                            field: Some(fname),
                            expected_type,
                            field_info: finfo,
                            allow_null_literal: false,
                            strict_numeric_or_type: false,
                        },
                    );
                }
            }
            Pred::In { field, values } => {
                let fname = field.as_str();
                let expected_type = scope.ty_of(&fname, cat).unwrap_or(Type::Var);
                let finfo = field
                    .leaf()
                    .and_then(|lf| cat.collection(&scope.primary).and_then(|c| c.field(lf)))
                    .cloned();
                for v in values {
                    if let Value::Param(pname) = v {
                        push(
                            pname,
                            ParamExpectation {
                                collection: Some(scope.primary.clone()),
                                field: Some(fname.clone()),
                                expected_type,
                                field_info: finfo.clone(),
                                allow_null_literal: false,
                                strict_numeric_or_type: false,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_query_params(
        q: &Query,
        cat: &Catalog,
        env: &Bindings,
        push: &mut dyn FnMut(&str, ParamExpectation),
    ) {
        let mut cur_scope = match &q.source {
            Source::Collection(name) => scope_of(name, cat)
                .ok()
                .or_else(|| env.get(name).cloned())
                .unwrap_or_else(|| Scope {
                    primary: name.clone(),
                    base_from_catalog: false,
                    fields: BTreeMap::new(),
                }),
            Source::Page(_) => scope_of("docs", cat).unwrap_or_else(|_| Scope::edges()),
            Source::Catalog => scope_of("catalog", cat).unwrap_or_else(|_| Scope::edges()),
        };
        for step in &q.steps {
            match step {
                Step::Filter(p) => walk_pred_params(p, &cur_scope, cat, push),
                Step::Union(rhs) => walk_query_params(rhs, cat, env, push),
                Step::Join { collection, .. } => {
                    let _ = cur_scope.add_join(collection, cat);
                }
                _ => {}
            }
        }
    }

    for stmt in stmts {
        let view = staged.as_ref().unwrap_or(cat);
        match stmt {
            Stmt::Query(q) | Stmt::IdbSlice { query: q } => {
                walk_query_params(q, view, &env, &mut push_exp);
            }
            Stmt::Let { name, query } => {
                walk_query_params(query, view, &env, &mut push_exp);
                if let Ok(s) = check_query(query, view, &env) {
                    env.insert(name.clone(), s);
                }
            }
            Stmt::Insert {
                collection,
                records,
                edges,
            } => {
                let col_opt = view.collection(collection);
                for rec in records {
                    for (fname, val) in &rec.fields {
                        if let Value::Param(pname) = val {
                            let finfo = col_opt.and_then(|c| c.field(fname)).cloned();
                            let expected_type = finfo.as_ref().map_or(Type::Var, |f| f.ty);
                            push_exp(
                                pname,
                                ParamExpectation {
                                    collection: Some(collection.clone()),
                                    field: Some(fname.clone()),
                                    expected_type,
                                    field_info: finfo,
                                    allow_null_literal: true,
                                    strict_numeric_or_type: true,
                                },
                            );
                        }
                    }
                }
                for edge in edges {
                    if let EdgeTarget::Value(Value::Param(pname)) = &edge.target {
                        push_exp(
                            pname,
                            ParamExpectation {
                                collection: Some(collection.clone()),
                                field: None,
                                expected_type: Type::Id,
                                field_info: None,
                                allow_null_literal: false,
                                strict_numeric_or_type: false,
                            },
                        );
                    }
                }
            }
            Stmt::Update {
                collection,
                pred,
                record,
                ..
            } => {
                if let Some(p) = pred
                    && let Ok(sc) = scope_of(collection, view)
                {
                    walk_pred_params(p, &sc, view, &mut push_exp);
                }
                let col_opt = view.collection(collection);
                for (fname, val) in &record.fields {
                    if let Value::Param(pname) = val {
                        let finfo = col_opt.and_then(|c| c.field(fname)).cloned();
                        let expected_type = finfo.as_ref().map_or(Type::Var, |f| f.ty);
                        push_exp(
                            pname,
                            ParamExpectation {
                                collection: Some(collection.clone()),
                                field: Some(fname.clone()),
                                expected_type,
                                field_info: finfo,
                                allow_null_literal: true,
                                strict_numeric_or_type: true,
                            },
                        );
                    }
                }
            }
            Stmt::Delete {
                collection, pred, ..
            } => {
                if let Ok(sc) = scope_of(collection, view) {
                    walk_pred_params(pred, &sc, view, &mut push_exp);
                }
            }
            Stmt::AppendFacts { records } => {
                let col_opt = view.collection("facts");
                for rec in records {
                    for (fname, val) in &rec.fields {
                        if let Value::Param(pname) = val {
                            let finfo = col_opt.and_then(|c| c.field(fname)).cloned();
                            let expected_type = finfo.as_ref().map_or(Type::Text, |f| f.ty);
                            push_exp(
                                pname,
                                ParamExpectation {
                                    collection: Some("facts".into()),
                                    field: Some(fname.clone()),
                                    expected_type,
                                    field_info: finfo,
                                    allow_null_literal: false,
                                    strict_numeric_or_type: false,
                                },
                            );
                        }
                    }
                }
            }
            Stmt::AppendEdges { edges } => {
                for e in edges {
                    for val in [&e.from, &e.to] {
                        if let Value::Param(pname) = val {
                            push_exp(
                                pname,
                                ParamExpectation {
                                    collection: None,
                                    field: None,
                                    expected_type: Type::Id,
                                    field_info: None,
                                    allow_null_literal: false,
                                    strict_numeric_or_type: false,
                                },
                            );
                        }
                    }
                }
            }
            Stmt::DeleteEdge { from, to, .. } | Stmt::UpdateEdge { from, to, .. } => {
                for val in [from, to] {
                    if let Value::Param(pname) = val {
                        push_exp(
                            pname,
                            ParamExpectation {
                                collection: None,
                                field: None,
                                expected_type: Type::Id,
                                field_info: None,
                                allow_null_literal: false,
                                strict_numeric_or_type: false,
                            },
                        );
                    }
                }
            }
            Stmt::Decl(d) => {
                let _ = staged.get_or_insert_with(|| cat.clone()).apply_decl(d);
            }
            _ => {}
        }
    }

    (order, map)
}

fn diagnostic_from_error(
    src: &str,
    err: &Error,
    context_col: Option<&str>,
    query: Option<&Query>,
    cat: &Catalog,
) -> CheckDiagnostic {
    let msg = &err.message;
    let suggestion = extract_did_you_mean(msg);

    if let Some(rest) = msg.strip_prefix("unknown collection: ") {
        let bad_col = rest.split(" (did you mean").next().unwrap_or(rest).trim();
        return CheckDiagnostic {
            kind: DiagnosticKind::UnknownCollection,
            message: msg.clone(),
            collection: Some(bad_col.to_string()),
            field: None,
            suggestion,
            span: find_ident_span(src, bad_col),
        };
    }

    if let Some(rest) = msg.strip_prefix("unknown field: ") {
        let raw_field = rest.split(" (did you mean").next().unwrap_or(rest).trim();
        let (col_opt, field_name) = if let Some((c, f)) = raw_field.split_once('.') {
            if cat.collection(c).is_some() {
                (Some(c.to_string()), f.to_string())
            } else {
                (context_col.map(str::to_string), raw_field.to_string())
            }
        } else {
            (context_col.map(str::to_string), raw_field.to_string())
        };
        let span = find_ident_span(src, &field_name).or_else(|| find_ident_span(src, raw_field));
        return CheckDiagnostic {
            kind: DiagnosticKind::UnknownField,
            message: msg.clone(),
            collection: col_opt,
            field: Some(field_name),
            suggestion,
            span,
        };
    }

    if let Some(rest) = msg.strip_prefix("unknown rel: ") {
        let rel = rest.trim();
        let rel_sug = suggest_closest(rel, cat.rels.keys().map(String::as_str));
        return CheckDiagnostic {
            kind: DiagnosticKind::UnknownRel,
            message: msg.clone(),
            collection: context_col.map(str::to_string),
            field: None,
            suggestion: rel_sug,
            span: find_ident_span(src, rel),
        };
    }

    if msg.contains("type mismatch")
        || msg.contains("requires numeric")
        || msg.contains("requires text")
    {
        let (mismatch_field, type_sug) =
            infer_type_mismatch_hint(query, context_col, cat).unwrap_or((None, None));
        let span = mismatch_field
            .as_deref()
            .and_then(|f| find_ident_span(src, f))
            .or_else(|| err.pos.map(|p| token_span_around(src, p)));
        return CheckDiagnostic {
            kind: DiagnosticKind::TypeMismatch,
            message: msg.clone(),
            collection: context_col.map(str::to_string),
            field: mismatch_field,
            suggestion: type_sug,
            span,
        };
    }

    if msg.contains("immutable field")
        || msg.contains("requires cas")
        || msg.contains("requires fk")
        || msg.contains("append-only")
    {
        return CheckDiagnostic {
            kind: DiagnosticKind::ConstraintError,
            message: msg.clone(),
            collection: context_col.map(str::to_string),
            field: None,
            suggestion,
            span: context_col.and_then(|c| find_ident_span(src, c)),
        };
    }

    CheckDiagnostic {
        kind: DiagnosticKind::SemanticError,
        message: msg.clone(),
        collection: context_col.map(str::to_string),
        field: None,
        suggestion,
        span: err.pos.map(|p| token_span_around(src, p)),
    }
}

fn extract_did_you_mean(msg: &str) -> Option<String> {
    let marker = "(did you mean '";
    let idx = msg.find(marker)?;
    let tail = &msg[idx + marker.len()..];
    let end = tail.find("'?)").or_else(|| tail.find("')"))?;
    Some(tail[..end].to_string())
}

fn infer_type_mismatch_hint(
    query: Option<&Query>,
    context_col: Option<&str>,
    cat: &Catalog,
) -> Option<(Option<String>, Option<String>)> {
    let q = query?;
    let col = cat.collection(context_col?)?;
    for step in &q.steps {
        if let Step::Filter(pred) = step
            && let Some(hit) = find_pred_type_hint(pred, col)
        {
            return Some(hit);
        }
    }
    None
}

fn find_pred_type_hint(
    pred: &Pred,
    col: &catalog::Collection,
) -> Option<(Option<String>, Option<String>)> {
    match pred {
        Pred::And(a, b) | Pred::Or(a, b) => {
            find_pred_type_hint(a, col).or_else(|| find_pred_type_hint(b, col))
        }
        Pred::Not(inner) => find_pred_type_hint(inner, col),
        Pred::Cmp { field, value, .. } => {
            let fname = field.leaf()?;
            let info = col.field(fname)?;
            match (info.ty, value) {
                (Type::I64 | Type::F64, Value::String(s)) => {
                    if s.trim().parse::<f64>().is_ok() {
                        return Some((
                            Some(fname.to_string()),
                            Some(format!("use unquoted numeric literal {}", s.trim())),
                        ));
                    }
                    Some((Some(fname.to_string()), None))
                }
                (Type::Text | Type::Id | Type::Uri, Value::Int(n)) => Some((
                    Some(fname.to_string()),
                    Some(format!("quote string literal \"{n}\"")),
                )),
                (Type::Text | Type::Id | Type::Uri, Value::Float(f)) => Some((
                    Some(fname.to_string()),
                    Some(format!("quote string literal \"{f}\"")),
                )),
                (Type::Bool, Value::String(s))
                    if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") =>
                {
                    Some((
                        Some(fname.to_string()),
                        Some(format!("use boolean literal {}", s.to_ascii_lowercase())),
                    ))
                }
                _ => None,
            }
        }
        Pred::Has { field, .. } | Pred::Contains { field, .. } | Pred::Regex { field, .. } => {
            let fname = field.leaf()?;
            let info = col.field(fname)?;
            if !info.ty.is_textish() {
                return Some((
                    Some(fname.to_string()),
                    Some(format!(
                        "field `{fname}` has type `{}`; use `==` / `<` / `>` instead of text match",
                        info.ty.name()
                    )),
                ));
            }
            None
        }
        _ => None,
    }
}

fn token_span_around(src: &str, pos: usize) -> (usize, usize) {
    let start = pos.min(src.len());
    if start >= src.len() {
        return (src.len(), src.len());
    }
    let bytes = src.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return (start, src.len());
    }
    let tok_start = i;
    if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        (tok_start, i)
    } else {
        let ch_len = src[tok_start..].chars().next().map_or(1, char::len_utf8);
        (tok_start, tok_start + ch_len)
    }
}

/// Locate an identifier token outside string literals and `--` comments (`LIN-0506`).
fn find_ident_span(src: &str, ident: &str) -> Option<(usize, usize)> {
    if ident.is_empty() {
        return None;
    }
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip `--` line comments
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip string literals
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Skip regex literals `/.../` if preceded by `~` or `regex` (conservative: only ident scan below)
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if &src[start..i] == ident {
                return Some((start, i));
            }
            continue;
        }
        let ch = src[i..].chars().next()?;
        i += ch.len_utf8();
    }
    None
}
