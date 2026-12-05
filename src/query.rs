//! Fluent deferred query builder (IQueryable-style) over Lin AST.

use std::marker::PhantomData;

use crate::ast::{
    AggFunc, AggSpec, CmpOp, Field, GraphAlgoOp, GroupKey, MatchHop, MatchKind, Pred, Query,
    SearchMode, Source, Step, Stmt, Value,
};
use crate::cursor::QueryCursor;
use crate::error::Error;
use crate::exec::{Db, Handle, ReadDb};
use crate::graph::GraphFmt;
use crate::row::{self, FromCell, FromRow, LinRow};
use crate::store::{Cell, Row};

/// Helpers for building [`Pred`] values.
pub mod pred {
    use super::*;

    pub fn field(name: impl AsRef<str>) -> Field {
        Field::path(name.as_ref())
    }

    pub fn eq(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        Pred::Cmp {
            field: Field::path(field.as_ref()),
            op: CmpOp::Eq,
            value: value.into(),
        }
    }

    pub fn ne(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        Pred::Cmp {
            field: Field::path(field.as_ref()),
            op: CmpOp::Ne,
            value: value.into(),
        }
    }

    pub fn gt(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        Pred::Cmp {
            field: Field::path(field.as_ref()),
            op: CmpOp::Gt,
            value: value.into(),
        }
    }

    pub fn lt(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        Pred::Cmp {
            field: Field::path(field.as_ref()),
            op: CmpOp::Lt,
            value: value.into(),
        }
    }

    pub fn ge(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        Pred::Cmp {
            field: Field::path(field.as_ref()),
            op: CmpOp::Ge,
            value: value.into(),
        }
    }

    pub fn le(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        Pred::Cmp {
            field: Field::path(field.as_ref()),
            op: CmpOp::Le,
            value: value.into(),
        }
    }

    pub fn has(field: impl AsRef<str>, needle: impl Into<String>) -> Pred {
        Pred::Has {
            field: Field::path(field.as_ref()),
            ci: false,
            needle: needle.into(),
        }
    }

    pub fn has_ci(field: impl AsRef<str>, needle: impl Into<String>) -> Pred {
        Pred::Has {
            field: Field::path(field.as_ref()),
            ci: true,
            needle: needle.into(),
        }
    }

    pub fn is_null(field: impl AsRef<str>) -> Pred {
        Pred::IsNull {
            field: Field::path(field.as_ref()),
            negated: false,
        }
    }

    pub fn is_not_null(field: impl AsRef<str>) -> Pred {
        Pred::IsNull {
            field: Field::path(field.as_ref()),
            negated: true,
        }
    }

    pub fn in_list<I, V>(field: impl AsRef<str>, values: I) -> Pred
    where
        I: IntoIterator<Item = V>,
        V: Into<Value>,
    {
        Pred::In {
            field: Field::path(field.as_ref()),
            values: values.into_iter().map(Into::into).collect(),
        }
    }

    pub fn not(pred: Pred) -> Pred {
        Pred::Not(Box::new(pred))
    }

    pub fn contains(field: impl AsRef<str>, needle: impl Into<String>) -> Pred {
        Pred::Contains {
            field: Field::path(field.as_ref()),
            needle: needle.into(),
        }
    }

    pub fn regex(
        field: impl AsRef<str>,
        pattern: impl Into<String>,
        flags: impl Into<String>,
    ) -> Pred {
        Pred::Regex {
            field: Field::path(field.as_ref()),
            pattern: pattern.into(),
            flags: flags.into(),
        }
    }

    pub fn and(a: Pred, b: Pred) -> Pred {
        a.and(b)
    }

    pub fn or(a: Pred, b: Pred) -> Pred {
        Pred::Or(Box::new(a), Box::new(b))
    }

    /// Keyset helper: `field > value` (prefer over deep `skip`).
    pub fn after(field: impl AsRef<str>, value: impl Into<Value>) -> Pred {
        gt(field, value)
    }
}

/// Column proxy for typed `filter_by` closures. The closure runs once at
/// query-build time and must return a [`Pred`] (planner sees the same AST).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Col {
    name: &'static str,
}

impl Col {
    pub const fn new(name: &'static str) -> Self {
        Self { name }
    }

    pub fn name(self) -> &'static str {
        self.name
    }

    pub fn eq(self, value: impl Into<Value>) -> Pred {
        pred::eq(self.name, value)
    }

    pub fn ne(self, value: impl Into<Value>) -> Pred {
        pred::ne(self.name, value)
    }

    pub fn gt(self, value: impl Into<Value>) -> Pred {
        pred::gt(self.name, value)
    }

    pub fn lt(self, value: impl Into<Value>) -> Pred {
        pred::lt(self.name, value)
    }

    pub fn ge(self, value: impl Into<Value>) -> Pred {
        pred::ge(self.name, value)
    }

    pub fn le(self, value: impl Into<Value>) -> Pred {
        pred::le(self.name, value)
    }

    pub fn has(self, needle: impl Into<String>) -> Pred {
        pred::has(self.name, needle)
    }

    pub fn has_ci(self, needle: impl Into<String>) -> Pred {
        pred::has_ci(self.name, needle)
    }

    pub fn is_null(self) -> Pred {
        pred::is_null(self.name)
    }

    pub fn is_not_null(self) -> Pred {
        pred::is_not_null(self.name)
    }

    pub fn in_list<I, V>(self, values: I) -> Pred
    where
        I: IntoIterator<Item = V>,
        V: Into<Value>,
    {
        pred::in_list(self.name, values)
    }

    pub fn contains(self, needle: impl Into<String>) -> Pred {
        pred::contains(self.name, needle)
    }

    pub fn regex(self, pattern: impl Into<String>, flags: impl Into<String>) -> Pred {
        pred::regex(self.name, pattern, flags)
    }

    pub fn after(self, value: impl Into<Value>) -> Pred {
        pred::after(self.name, value)
    }
}

/// Deferred query: compose steps, then execute against a [`Db`] / [`ReadDb`].
#[derive(Debug, Clone, PartialEq)]
pub struct Queryable {
    pub(crate) query: Query,
    filter_err: Option<Error>,
}

/// [`Queryable::filter`] argument: a [`Pred`] or dialect text (`coin > 300`).
pub trait FilterArg {
    fn into_pred(self) -> Result<Pred, Error>;
}

impl FilterArg for Pred {
    fn into_pred(self) -> Result<Pred, Error> {
        Ok(self)
    }
}

impl FilterArg for &str {
    fn into_pred(self) -> Result<Pred, Error> {
        crate::parse::parse_pred_src(self)
    }
}

impl FilterArg for String {
    fn into_pred(self) -> Result<Pred, Error> {
        crate::parse::parse_pred_src(&self)
    }
}

/// Argument to [`BoundQueryable::filter`]: dialect string, [`Pred`], or
/// `|row| row.col.gt(300)` when the query is [`Db::from_typed`].
pub trait BoundFilter<T> {
    fn into_filter(self) -> Result<Pred, Error>;
}

impl<T> BoundFilter<T> for Pred {
    fn into_filter(self) -> Result<Pred, Error> {
        Ok(self)
    }
}

impl<T> BoundFilter<T> for &str {
    fn into_filter(self) -> Result<Pred, Error> {
        crate::parse::parse_pred_src(self)
    }
}

impl<T> BoundFilter<T> for String {
    fn into_filter(self) -> Result<Pred, Error> {
        crate::parse::parse_pred_src(&self)
    }
}

impl<T, F> BoundFilter<T> for F
where
    T: LinRow,
    F: FnOnce(T::Cols) -> Pred,
{
    fn into_filter(self) -> Result<Pred, Error> {
        Ok(self(T::cols()))
    }
}

impl Queryable {
    pub fn from(collection: impl Into<String>) -> Self {
        Self {
            query: Query {
                source: Source::Collection(collection.into()),
                steps: Vec::new(),
                explain: None,
                ignore_filter: false,
            },
            filter_err: None,
        }
    }

    pub fn from_page(page: impl Into<String>) -> Self {
        Self {
            query: Query {
                source: Source::Page(page.into()),
                steps: Vec::new(),
                explain: None,
                ignore_filter: false,
            },
            filter_err: None,
        }
    }

    pub fn catalog() -> Self {
        Self {
            query: Query {
                source: Source::Catalog,
                steps: Vec::new(),
                explain: None,
                ignore_filter: false,
            },
            filter_err: None,
        }
    }

    /// Start from a typed row's default collection (requires `LinRow::COLLECTION`).
    pub fn from_typed<T: LinRow>() -> Result<Self, Error> {
        let name = T::COLLECTION.ok_or_else(|| {
            Error::runtime("LinRow has no COLLECTION; pass collection to Queryable::from")
        })?;
        Ok(Self::from(name).select_row::<T>())
    }

    pub fn query(&self) -> &Query {
        &self.query
    }

    pub fn into_query(self) -> Query {
        self.query
    }

    pub fn stmt(&self) -> Stmt {
        Stmt::Query(self.query.clone())
    }

    /// Skip catalog `filter` (EF `IgnoreQueryFilters`). DSL: `docs all | …`.
    pub fn ignore_filters(mut self) -> Self {
        self.query.ignore_filter = true;
        self
    }

    /// Typecheck + plan once (cached by Query AST + catalog hash).
    pub fn prepare(&self, db: &mut Db) -> Result<crate::exec::Prepared, Error> {
        self.ensure()?;
        db.prepare_query(&self.query)
    }

    pub fn prepare_read(&self, db: &ReadDb) -> Result<crate::exec::Prepared, Error> {
        self.ensure()?;
        db.prepare_query(&self.query)
    }

    pub(crate) fn ensure(&self) -> Result<(), Error> {
        match &self.filter_err {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    pub fn filter(mut self, pred: impl FilterArg) -> Self {
        match pred.into_pred() {
            Ok(pred) => self.query.steps.push(Step::Filter(pred)),
            Err(e) => {
                if self.filter_err.is_none() {
                    self.filter_err = Some(e);
                }
            }
        }
        self
    }

    /// Build a [`Pred`] from column proxies. The closure is not a row predicate:
    /// it runs once and the returned AST is planned (`IndexSeek` / `Get`).
    pub fn filter_by<T: LinRow>(self, f: impl FnOnce(T::Cols) -> Pred) -> Self {
        self.filter(f(T::cols()))
    }

    pub fn select(mut self, fields: impl IntoFieldList) -> Self {
        self.query.steps.push(Step::Project(fields.into_fields()));
        self
    }

    pub fn without(mut self, fields: impl IntoFieldList) -> Self {
        self.query.steps.push(Step::Without(fields.into_fields()));
        self
    }

    /// Project using [`LinRow::COLUMNS`].
    pub fn select_row<T: LinRow>(self) -> Self {
        self.select(T::COLUMNS)
    }

    pub fn take(mut self, n: i64) -> Self {
        self.query.steps.push(Step::Take { n: Some(n) });
        self
    }

    pub fn take_all(mut self) -> Self {
        self.query.steps.push(Step::Take { n: None });
        self
    }

    /// Drop the first `n` rows (`skip` / `offset` in the DSL).
    pub fn skip(mut self, n: i64) -> Self {
        self.query.steps.push(Step::Skip { n });
        self
    }

    /// Keyset paging: keep rows with `field > value` (prefer over deep [`Self::skip`]).
    pub fn after(self, field: impl AsRef<str>, value: impl Into<Value>) -> Self {
        self.filter(pred::after(field, value))
    }

    pub fn sort(mut self, field: impl AsRef<str>, desc: bool) -> Self {
        self.query.steps.push(Step::Sort {
            field: Field::path(field.as_ref()),
            desc,
        });
        self
    }

    pub fn join(mut self, collection: impl Into<String>, on: impl Into<String>) -> Self {
        self.query.steps.push(Step::Join {
            left: false,
            collection: collection.into(),
            on: on.into(),
        });
        self
    }

    pub fn left_join(mut self, collection: impl Into<String>, on: impl Into<String>) -> Self {
        self.query.steps.push(Step::Join {
            left: true,
            collection: collection.into(),
            on: on.into(),
        });
        self
    }

    pub fn hop(mut self, rel: impl Into<String>) -> Self {
        self.query.steps.push(Step::Hop {
            rel: rel.into(),
            depth: None,
        });
        self
    }

    pub fn hop_depth(mut self, rel: impl Into<String>, depth: i64) -> Self {
        self.query.steps.push(Step::Hop {
            rel: rel.into(),
            depth: Some(depth),
        });
        self
    }

    pub fn graph(mut self, rel: impl Into<String>, depth: Option<i64>) -> Self {
        self.query.steps.push(Step::Graph {
            rel: rel.into(),
            depth,
        });
        self
    }

    pub fn match_path(mut self, path: MatchPath) -> Self {
        self.query.steps.push(Step::Match {
            kind: path.kind,
            start: path.start,
            hops: path.hops,
        });
        self
    }

    pub fn optional_match(mut self, path: MatchPath) -> Self {
        self.query.steps.push(Step::Match {
            kind: MatchKind::Optional,
            start: path.start,
            hops: path.hops,
        });
        self
    }

    pub fn not_match(mut self, path: MatchPath) -> Self {
        self.query.steps.push(Step::Match {
            kind: MatchKind::Anti,
            start: path.start,
            hops: path.hops,
        });
        self
    }

    pub fn shortest_path(
        mut self,
        rel: impl Into<String>,
        goal: impl Into<Value>,
        weighted: bool,
    ) -> Self {
        self.query.steps.push(Step::ShortestPath {
            rel: rel.into(),
            goal: goal.into(),
            weighted,
            max_depth: None,
        });
        self
    }

    pub fn pagerank(mut self, rel: impl Into<String>) -> Self {
        self.query
            .steps
            .push(Step::GraphAlgo(GraphAlgoOp::PageRank {
                rel: rel.into(),
                damping_bits: None,
                iters: None,
            }));
        self
    }

    pub fn graph_rag(mut self, query: impl Into<String>, rel: Option<String>) -> Self {
        self.query.steps.push(Step::GraphRag {
            query: query.into(),
            rel,
        });
        self
    }

    pub fn search(mut self, q: impl Into<String>) -> Self {
        self.query.steps.push(Step::Search {
            mode: SearchMode::Hybrid,
            query: q.into(),
        });
        self
    }

    pub fn search_lex(mut self, q: impl Into<String>) -> Self {
        self.query.steps.push(Step::Search {
            mode: SearchMode::Lex,
            query: q.into(),
        });
        self
    }

    pub fn search_bm25(mut self, q: impl Into<String>) -> Self {
        self.query.steps.push(Step::Search {
            mode: SearchMode::Bm25,
            query: q.into(),
        });
        self
    }

    pub fn search_vec(mut self, q: impl Into<String>) -> Self {
        self.query.steps.push(Step::Search {
            mode: SearchMode::Vec,
            query: q.into(),
        });
        self
    }

    pub fn count(mut self) -> Self {
        self.query.steps.push(Step::Count { by: None });
        self
    }

    pub fn count_by(mut self, field: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Count {
            by: Some(Field::path(field.as_ref())),
        });
        self
    }

    pub fn sum(mut self, field: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Sum {
            field: Field::path(field.as_ref()),
            by: None,
        });
        self
    }

    pub fn sum_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Sum {
            field: Field::path(field.as_ref()),
            by: Some(Field::path(by.as_ref())),
        });
        self
    }

    pub fn min(mut self, field: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Min {
            field: Field::path(field.as_ref()),
            by: None,
        });
        self
    }

    pub fn min_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Min {
            field: Field::path(field.as_ref()),
            by: Some(Field::path(by.as_ref())),
        });
        self
    }

    pub fn max(mut self, field: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Max {
            field: Field::path(field.as_ref()),
            by: None,
        });
        self
    }

    pub fn max_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Max {
            field: Field::path(field.as_ref()),
            by: Some(Field::path(by.as_ref())),
        });
        self
    }

    pub fn avg(mut self, field: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Avg {
            field: Field::path(field.as_ref()),
            by: None,
        });
        self
    }

    pub fn avg_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Avg {
            field: Field::path(field.as_ref()),
            by: Some(Field::path(by.as_ref())),
        });
        self
    }

    pub fn dcount(mut self, field: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Summarize {
            specs: vec![AggSpec {
                alias: "dcount".into(),
                func: AggFunc::DCount(Field::path(field.as_ref())),
            }],
            by: Vec::new(),
        });
        self
    }

    pub fn dcount_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::Summarize {
            specs: vec![AggSpec {
                alias: "dcount".into(),
                func: AggFunc::DCount(Field::path(field.as_ref())),
            }],
            by: vec![GroupKey::field(Field::path(by.as_ref()))],
        });
        self
    }

    pub fn percentile(mut self, field: impl AsRef<str>, pct: f64) -> Self {
        self.query.steps.push(Step::Summarize {
            specs: vec![AggSpec {
                alias: AggFunc::default_percentile_alias(pct),
                func: AggFunc::Percentile {
                    field: Field::path(field.as_ref()),
                    pct,
                },
            }],
            by: Vec::new(),
        });
        self
    }

    pub fn percentile_by(
        mut self,
        field: impl AsRef<str>,
        pct: f64,
        by: impl AsRef<str>,
    ) -> Self {
        self.query.steps.push(Step::Summarize {
            specs: vec![AggSpec {
                alias: AggFunc::default_percentile_alias(pct),
                func: AggFunc::Percentile {
                    field: Field::path(field.as_ref()),
                    pct,
                },
            }],
            by: vec![GroupKey::field(Field::path(by.as_ref()))],
        });
        self
    }

    pub fn arg_max(mut self, order: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::ArgExtremum {
            is_max: true,
            order: Field::path(order.as_ref()),
            by: Vec::new(),
        });
        self
    }

    pub fn arg_max_by(mut self, order: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::ArgExtremum {
            is_max: true,
            order: Field::path(order.as_ref()),
            by: vec![GroupKey::field(Field::path(by.as_ref()))],
        });
        self
    }

    pub fn arg_min(mut self, order: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::ArgExtremum {
            is_max: false,
            order: Field::path(order.as_ref()),
            by: Vec::new(),
        });
        self
    }

    pub fn arg_min_by(mut self, order: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.query.steps.push(Step::ArgExtremum {
            is_max: false,
            order: Field::path(order.as_ref()),
            by: vec![GroupKey::field(Field::path(by.as_ref()))],
        });
        self
    }

    pub fn summarize(mut self, specs: Vec<AggSpec>, by: Vec<GroupKey>) -> Self {
        self.query.steps.push(Step::Summarize { specs, by });
        self
    }

    pub fn window(
        self,
        func: crate::window::WindowFunction,
        field: Option<impl AsRef<str>>,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        let order_iter = order.map(|o| (o, desc));
        self.window_with_frame(func, field, by, order_iter, None, as_field)
    }

    pub fn window_with_frame(
        mut self,
        func: crate::window::WindowFunction,
        field: Option<impl AsRef<str>>,
        by: impl IntoIterator<Item = impl AsRef<str>>,
        order: impl IntoIterator<Item = (impl AsRef<str>, bool)>,
        frame: Option<crate::window::WindowFrame>,
        as_field: impl Into<String>,
    ) -> Self {
        let by_fields: Vec<Field> = by.into_iter().map(|b| Field::path(b.as_ref())).collect();
        let order_sorts: Vec<crate::ast::WindowSort> = order
            .into_iter()
            .map(|(o, desc)| crate::ast::WindowSort {
                field: Field::path(o.as_ref()),
                desc,
            })
            .collect();
        self.query.steps.push(Step::Window {
            func,
            field: field.map(|f| Field::path(f.as_ref())),
            by: by_fields,
            order: order_sorts,
            frame,
            as_field: as_field.into(),
        });
        self
    }

    pub fn row_number_by(
        self,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.window(
            crate::window::WindowFunction::RowNumber,
            None::<&str>,
            by,
            order,
            desc,
            as_field,
        )
    }

    pub fn rank_by(
        self,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.window(
            crate::window::WindowFunction::Rank,
            None::<&str>,
            by,
            order,
            desc,
            as_field,
        )
    }

    pub fn dense_rank_by(
        self,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.window(
            crate::window::WindowFunction::DenseRank,
            None::<&str>,
            by,
            order,
            desc,
            as_field,
        )
    }

    pub fn running_sum(
        self,
        field: impl AsRef<str>,
        order: impl AsRef<str>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        let f = field.as_ref();
        self.window(
            crate::window::WindowFunction::Sum,
            Some(f),
            None::<&str>,
            Some(order),
            desc,
            as_field,
        )
    }

    pub fn running_avg(
        self,
        field: impl AsRef<str>,
        order: impl AsRef<str>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        let f = field.as_ref();
        self.window(
            crate::window::WindowFunction::Avg,
            Some(f),
            None::<&str>,
            Some(order),
            desc,
            as_field,
        )
    }

    pub fn union(mut self, other: Queryable) -> Self {
        if self.filter_err.is_none() {
            self.filter_err = other.filter_err.clone();
        }
        self.query.steps.push(Step::Union(other.query));
        self
    }

    pub fn run(&self, db: &mut Db) -> Result<Handle, Error> {
        self.ensure()?;
        let prepared = db.prepare_query(&self.query)?;
        db.run_prepared(&prepared)
    }

    pub fn run_read(&self, db: &ReadDb) -> Result<Handle, Error> {
        self.ensure()?;
        db.run_query(&self.query)
    }

    pub fn to_vec(&self, db: &mut Db) -> Result<Vec<Row>, Error> {
        Ok(self.run(db)?.into_rows())
    }

    pub fn to_vec_read(&self, db: &ReadDb) -> Result<Vec<Row>, Error> {
        Ok(self.run_read(db)?.into_rows())
    }

    pub fn to_vec_typed<T: FromRow>(&self, db: &mut Db) -> Result<Vec<T>, Error> {
        row::map_rows(&self.to_vec(db)?)
    }

    pub fn to_vec_typed_read<T: FromRow>(&self, db: &ReadDb) -> Result<Vec<T>, Error> {
        row::map_rows(&self.to_vec_read(db)?)
    }

    /// Materialize (`buffered: true`). Prefer [`Self::cursor`] on the hot path.
    pub fn buffered(&self, db: &mut Db) -> Result<Vec<Row>, Error> {
        self.to_vec(db)
    }

    pub fn buffered_read(&self, db: &ReadDb) -> Result<Vec<Row>, Error> {
        self.to_vec_read(db)
    }

    /// First row with explicit `take 1` (not implicit take 50).
    pub fn first(&self, db: &mut Db) -> Result<Row, Error> {
        if matches!(self.query.steps.last(), Some(Step::Take { n: Some(0 | 1) })) {
            return first_from_cursor(&mut self.cursor(db)?);
        }
        first_from_cursor(&mut self.clone().take(1).cursor(db)?)
    }

    pub fn first_read(&self, db: &ReadDb) -> Result<Row, Error> {
        if matches!(self.query.steps.last(), Some(Step::Take { n: Some(0 | 1) })) {
            return first_from_cursor(&mut self.cursor_read(db)?);
        }
        first_from_cursor(&mut self.clone().take(1).cursor_read(db)?)
    }

    pub fn first_or(&self, db: &mut Db) -> Result<Option<Row>, Error> {
        if matches!(self.query.steps.last(), Some(Step::Take { n: Some(0 | 1) })) {
            return first_or_from_cursor(&mut self.cursor(db)?);
        }
        first_or_from_cursor(&mut self.clone().take(1).cursor(db)?)
    }

    pub fn first_or_read(&self, db: &ReadDb) -> Result<Option<Row>, Error> {
        if matches!(self.query.steps.last(), Some(Step::Take { n: Some(0 | 1) })) {
            return first_or_from_cursor(&mut self.cursor_read(db)?);
        }
        first_or_from_cursor(&mut self.clone().take(1).cursor_read(db)?)
    }

    pub fn first_typed<T: FromRow>(&self, db: &mut Db) -> Result<T, Error> {
        T::from_row(&self.first(db)?)
    }

    pub fn first_typed_read<T: FromRow>(&self, db: &ReadDb) -> Result<T, Error> {
        T::from_row(&self.first_read(db)?)
    }

    pub fn first_or_typed<T: FromRow>(&self, db: &mut Db) -> Result<Option<T>, Error> {
        match self.first_or(db)? {
            Some(row) => T::from_row(&row).map(Some),
            None => Ok(None),
        }
    }

    pub fn first_or_typed_read<T: FromRow>(&self, db: &ReadDb) -> Result<Option<T>, Error> {
        match self.first_or_read(db)? {
            Some(row) => T::from_row(&row).map(Some),
            None => Ok(None),
        }
    }

    /// Exactly one row (`take 2` to detect extras).
    pub fn single(&self, db: &mut Db) -> Result<Row, Error> {
        if matches!(
            self.query.steps.last(),
            Some(Step::Take { n: Some(0..=2) })
        ) {
            return single_from_cursor(&mut self.cursor(db)?);
        }
        single_from_cursor(&mut self.clone().take(2).cursor(db)?)
    }

    pub fn single_read(&self, db: &ReadDb) -> Result<Row, Error> {
        if matches!(
            self.query.steps.last(),
            Some(Step::Take { n: Some(0..=2) })
        ) {
            return single_from_cursor(&mut self.cursor_read(db)?);
        }
        single_from_cursor(&mut self.clone().take(2).cursor_read(db)?)
    }

    pub fn single_typed<T: FromRow>(&self, db: &mut Db) -> Result<T, Error> {
        T::from_row(&self.single(db)?)
    }

    pub fn single_typed_read<T: FromRow>(&self, db: &ReadDb) -> Result<T, Error> {
        T::from_row(&self.single_read(db)?)
    }

    pub fn scalar(&self, db: &mut Db) -> Result<Cell, Error> {
        scalar_from_row(&self.first(db)?)
    }

    pub fn scalar_read(&self, db: &ReadDb) -> Result<Cell, Error> {
        scalar_from_row(&self.first_read(db)?)
    }

    pub fn scalar_as<T: FromCell>(&self, db: &mut Db) -> Result<T, Error> {
        let row = self.first(db)?;
        T::from_cell(scalar_ref_from_row(&row)?)
    }

    pub fn scalar_as_read<T: FromCell>(&self, db: &ReadDb) -> Result<T, Error> {
        let row = self.first_read(db)?;
        T::from_cell(scalar_ref_from_row(&row)?)
    }

    pub fn explain(&self, db: &mut Db) -> Result<String, Error> {
        self.ensure()?;
        db.explain_stmt(self.stmt(), None)
    }

    pub fn explain_graph(&self, db: &mut Db, fmt: GraphFmt) -> Result<String, Error> {
        self.ensure()?;
        db.explain_stmt(self.stmt(), Some(fmt))
    }

    pub fn explain_read(&self, db: &ReadDb) -> Result<String, Error> {
        self.ensure()?;
        db.explain_stmt(self.stmt(), None)
    }
}

/// Builder for [`Step::Match`] path patterns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatchPath {
    pub kind: MatchKind,
    pub start: Option<String>,
    pub hops: Vec<MatchHop>,
}

impl MatchPath {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn optional(mut self) -> Self {
        self.kind = MatchKind::Optional;
        self
    }

    pub fn anti(mut self) -> Self {
        self.kind = MatchKind::Anti;
        self
    }

    pub fn start(mut self, bind: impl Into<String>) -> Self {
        self.start = Some(bind.into());
        self
    }

    pub fn fwd(rel: impl Into<String>, bind: impl Into<String>) -> Self {
        Self::new().then_fwd(rel, bind)
    }

    pub fn rev(rel: impl Into<String>, bind: impl Into<String>) -> Self {
        Self::new().then_rev(rel, bind)
    }

    pub fn then_fwd(mut self, rel: impl Into<String>, bind: impl Into<String>) -> Self {
        self.hops.push(MatchHop {
            rel: rel.into(),
            alt_rels: Vec::new(),
            bind: bind.into(),
            edge: None,
            reverse: false,
            undirected: false,
            min_depth: 1,
            max_depth: 1,
            edge_pred: None,
            node_pred: None,
        });
        self
    }

    pub fn then_rev(mut self, rel: impl Into<String>, bind: impl Into<String>) -> Self {
        self.hops.push(MatchHop {
            rel: rel.into(),
            alt_rels: Vec::new(),
            bind: bind.into(),
            edge: None,
            reverse: true,
            undirected: false,
            min_depth: 1,
            max_depth: 1,
            edge_pred: None,
            node_pred: None,
        });
        self
    }

    /// Set depth range on the last hop (`*min..max`, capped at 3 by check).
    pub fn star(mut self, min_depth: i64, max_depth: i64) -> Self {
        if let Some(h) = self.hops.last_mut() {
            h.min_depth = min_depth;
            h.max_depth = max_depth;
        }
        self
    }

    /// Bind the last hop's edge as `-[edge:rel]->`.
    pub fn edge(mut self, edge: impl Into<String>) -> Self {
        if let Some(h) = self.hops.last_mut() {
            h.edge = Some(edge.into());
        }
        self
    }
}

/// Convert various field list forms into `Vec<Field>`.
pub trait IntoFieldList {
    fn into_fields(self) -> Vec<Field>;
}

impl IntoFieldList for Vec<Field> {
    fn into_fields(self) -> Vec<Field> {
        self
    }
}

impl IntoFieldList for &[Field] {
    fn into_fields(self) -> Vec<Field> {
        self.to_vec()
    }
}

impl<const N: usize> IntoFieldList for [Field; N] {
    fn into_fields(self) -> Vec<Field> {
        self.into()
    }
}

impl<const N: usize> IntoFieldList for [&str; N] {
    fn into_fields(self) -> Vec<Field> {
        self.iter().map(|s| Field::path(*s)).collect()
    }
}

impl<const N: usize> IntoFieldList for &[&str; N] {
    fn into_fields(self) -> Vec<Field> {
        self.iter().map(|s| Field::path(*s)).collect()
    }
}

impl IntoFieldList for &[&str] {
    fn into_fields(self) -> Vec<Field> {
        self.iter().map(|s| Field::path(*s)).collect()
    }
}

impl Db {
    /// Start a fluent query against a collection.
    pub fn from(&mut self, collection: impl Into<String>) -> BoundQueryable<'_> {
        BoundQueryable {
            db: BoundDb::Mut(self),
            q: Queryable::from(collection),
            _t: PhantomData,
        }
    }

    pub fn from_typed<T: LinRow>(&mut self) -> Result<BoundQueryable<'_, T>, Error> {
        Ok(BoundQueryable {
            db: BoundDb::Mut(self),
            q: Queryable::from_typed::<T>()?,
            _t: PhantomData,
        })
    }
}

impl ReadDb {
    pub fn from(&self, collection: impl Into<String>) -> BoundQueryable<'_> {
        BoundQueryable {
            db: BoundDb::Read(self),
            q: Queryable::from(collection),
            _t: PhantomData,
        }
    }

    pub fn from_typed<T: LinRow>(&self) -> Result<BoundQueryable<'_, T>, Error> {
        Ok(BoundQueryable {
            db: BoundDb::Read(self),
            q: Queryable::from_typed::<T>()?,
            _t: PhantomData,
        })
    }
}

enum BoundDb<'a> {
    Mut(&'a mut Db),
    Read(&'a ReadDb),
}

/// Fluent query bound to a live [`Db`] or [`ReadDb`] (sync execute).
///
/// `T` is `()` for [`Db::from`]. [`Db::from_typed`] sets `T` so
/// `.filter(|u| u.coin.gt(300))` builds a [`Pred`].
pub struct BoundQueryable<'a, T = ()> {
    db: BoundDb<'a>,
    q: Queryable,
    _t: PhantomData<T>,
}

impl<'a, T> BoundQueryable<'a, T> {
    pub fn into_queryable(self) -> Queryable {
        self.q
    }

    pub fn filter_by<U: LinRow>(mut self, f: impl FnOnce(U::Cols) -> Pred) -> Self {
        self.q = self.q.filter_by::<U>(f);
        self
    }

    pub fn ignore_filters(mut self) -> Self {
        self.q = self.q.ignore_filters();
        self
    }

    pub fn prepare(self) -> Result<crate::exec::Prepared, Error> {
        match self.db {
            BoundDb::Mut(db) => self.q.prepare(db),
            BoundDb::Read(db) => self.q.prepare_read(db),
        }
    }

    pub fn select(mut self, fields: impl IntoFieldList) -> Self {
        self.q = self.q.select(fields);
        self
    }

    pub fn without(mut self, fields: impl IntoFieldList) -> Self {
        self.q = self.q.without(fields);
        self
    }

    pub fn select_row<U: LinRow>(mut self) -> Self {
        self.q = self.q.select_row::<U>();
        self
    }

    pub fn take(mut self, n: i64) -> Self {
        self.q = self.q.take(n);
        self
    }

    pub fn take_all(mut self) -> Self {
        self.q = self.q.take_all();
        self
    }

    pub fn skip(mut self, n: i64) -> Self {
        self.q = self.q.skip(n);
        self
    }

    pub fn after(mut self, field: impl AsRef<str>, value: impl Into<Value>) -> Self {
        self.q = self.q.after(field, value);
        self
    }

    pub fn sort(mut self, field: impl AsRef<str>, desc: bool) -> Self {
        self.q = self.q.sort(field, desc);
        self
    }

    pub fn join(mut self, collection: impl Into<String>, on: impl Into<String>) -> Self {
        self.q = self.q.join(collection, on);
        self
    }

    pub fn left_join(mut self, collection: impl Into<String>, on: impl Into<String>) -> Self {
        self.q = self.q.left_join(collection, on);
        self
    }

    pub fn hop(mut self, rel: impl Into<String>) -> Self {
        self.q = self.q.hop(rel);
        self
    }

    pub fn hop_depth(mut self, rel: impl Into<String>, depth: i64) -> Self {
        self.q = self.q.hop_depth(rel, depth);
        self
    }

    pub fn graph(mut self, rel: impl Into<String>, depth: Option<i64>) -> Self {
        self.q = self.q.graph(rel, depth);
        self
    }

    pub fn match_path(mut self, path: MatchPath) -> Self {
        self.q = self.q.match_path(path);
        self
    }

    pub fn search(mut self, query: impl Into<String>) -> Self {
        self.q = self.q.search(query);
        self
    }

    pub fn search_lex(mut self, query: impl Into<String>) -> Self {
        self.q = self.q.search_lex(query);
        self
    }

    pub fn search_vec(mut self, query: impl Into<String>) -> Self {
        self.q = self.q.search_vec(query);
        self
    }

    pub fn count(mut self) -> Self {
        self.q = self.q.count();
        self
    }

    pub fn count_by(mut self, field: impl AsRef<str>) -> Self {
        self.q = self.q.count_by(field);
        self
    }

    pub fn sum(mut self, field: impl AsRef<str>) -> Self {
        self.q = self.q.sum(field);
        self
    }

    pub fn sum_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.sum_by(field, by);
        self
    }

    pub fn min(mut self, field: impl AsRef<str>) -> Self {
        self.q = self.q.min(field);
        self
    }

    pub fn min_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.min_by(field, by);
        self
    }

    pub fn max(mut self, field: impl AsRef<str>) -> Self {
        self.q = self.q.max(field);
        self
    }

    pub fn max_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.max_by(field, by);
        self
    }

    pub fn avg(mut self, field: impl AsRef<str>) -> Self {
        self.q = self.q.avg(field);
        self
    }

    pub fn avg_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.avg_by(field, by);
        self
    }

    pub fn dcount(mut self, field: impl AsRef<str>) -> Self {
        self.q = self.q.dcount(field);
        self
    }

    pub fn dcount_by(mut self, field: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.dcount_by(field, by);
        self
    }

    pub fn percentile(mut self, field: impl AsRef<str>, pct: f64) -> Self {
        self.q = self.q.percentile(field, pct);
        self
    }

    pub fn percentile_by(
        mut self,
        field: impl AsRef<str>,
        pct: f64,
        by: impl AsRef<str>,
    ) -> Self {
        self.q = self.q.percentile_by(field, pct, by);
        self
    }

    pub fn arg_max(mut self, order: impl AsRef<str>) -> Self {
        self.q = self.q.arg_max(order);
        self
    }

    pub fn arg_max_by(mut self, order: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.arg_max_by(order, by);
        self
    }

    pub fn arg_min(mut self, order: impl AsRef<str>) -> Self {
        self.q = self.q.arg_min(order);
        self
    }

    pub fn arg_min_by(mut self, order: impl AsRef<str>, by: impl AsRef<str>) -> Self {
        self.q = self.q.arg_min_by(order, by);
        self
    }

    pub fn summarize(mut self, specs: Vec<AggSpec>, by: Vec<GroupKey>) -> Self {
        self.q = self.q.summarize(specs, by);
        self
    }

    pub fn window(
        mut self,
        func: crate::window::WindowFunction,
        field: Option<impl AsRef<str>>,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self.q.window(func, field, by, order, desc, as_field);
        self
    }

    pub fn row_number_by(
        mut self,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self.q.row_number_by(by, order, desc, as_field);
        self
    }

    pub fn rank_by(
        mut self,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self.q.rank_by(by, order, desc, as_field);
        self
    }

    pub fn dense_rank_by(
        mut self,
        by: Option<impl AsRef<str>>,
        order: Option<impl AsRef<str>>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self.q.dense_rank_by(by, order, desc, as_field);
        self
    }

    pub fn window_with_frame(
        mut self,
        func: crate::window::WindowFunction,
        field: Option<impl AsRef<str>>,
        by: impl IntoIterator<Item = impl AsRef<str>>,
        order: impl IntoIterator<Item = (impl AsRef<str>, bool)>,
        frame: Option<crate::window::WindowFrame>,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self
            .q
            .window_with_frame(func, field, by, order, frame, as_field);
        self
    }

    pub fn running_sum(
        mut self,
        field: impl AsRef<str>,
        order: impl AsRef<str>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self.q.running_sum(field, order, desc, as_field);
        self
    }

    pub fn running_avg(
        mut self,
        field: impl AsRef<str>,
        order: impl AsRef<str>,
        desc: bool,
        as_field: impl Into<String>,
    ) -> Self {
        self.q = self.q.running_avg(field, order, desc, as_field);
        self
    }

    pub fn union(mut self, other: Queryable) -> Self {
        self.q = self.q.union(other);
        self
    }

    pub fn explain(self) -> Result<String, Error> {
        self.q.ensure()?;
        let stmt = Stmt::Query(self.q.query);
        match self.db {
            BoundDb::Mut(db) => db.explain_stmt(stmt, None),
            BoundDb::Read(db) => db.explain_stmt(stmt, None),
        }
    }

    pub fn run(self) -> Result<Handle, Error> {
        match self.db {
            BoundDb::Mut(db) => self.q.run(db),
            BoundDb::Read(db) => {
                self.q.ensure()?;
                db.run_stmt(Stmt::Query(self.q.query))
            }
        }
    }

    pub fn to_vec(self) -> Result<Vec<Row>, Error> {
        Ok(self.run()?.into_rows())
    }

    pub fn to_vec_typed<U: FromRow>(self) -> Result<Vec<U>, Error> {
        row::map_rows(&self.to_vec()?)
    }

    pub fn buffered(self) -> Result<Vec<Row>, Error> {
        self.to_vec()
    }

    pub fn cursor(self) -> Result<QueryCursor<'a>, Error> {
        match self.db {
            BoundDb::Mut(db) => self.q.cursor(db),
            BoundDb::Read(db) => self.q.cursor_read(db),
        }
    }

    pub fn cursor_typed<U: FromRow>(self) -> Result<TypedCursorIter<'a, U>, Error> {
        Ok(self.cursor()?.into_typed_iter::<U>())
    }

    pub fn first(mut self) -> Result<Row, Error> {
        if !matches!(
            self.q.query.steps.last(),
            Some(Step::Take { n: Some(0 | 1) })
        ) {
            self.q.query.steps.push(Step::Take { n: Some(1) });
        }
        match self.db {
            BoundDb::Mut(db) => first_from_cursor(&mut self.q.cursor(db)?),
            BoundDb::Read(db) => first_from_cursor(&mut self.q.cursor_read(db)?),
        }
    }

    pub fn first_or(mut self) -> Result<Option<Row>, Error> {
        if !matches!(
            self.q.query.steps.last(),
            Some(Step::Take { n: Some(0 | 1) })
        ) {
            self.q.query.steps.push(Step::Take { n: Some(1) });
        }
        match self.db {
            BoundDb::Mut(db) => first_or_from_cursor(&mut self.q.cursor(db)?),
            BoundDb::Read(db) => first_or_from_cursor(&mut self.q.cursor_read(db)?),
        }
    }

    pub fn first_typed<U: FromRow>(self) -> Result<U, Error> {
        U::from_row(&self.first()?)
    }

    pub fn first_or_typed<U: FromRow>(self) -> Result<Option<U>, Error> {
        match self.first_or()? {
            Some(row) => U::from_row(&row).map(Some),
            None => Ok(None),
        }
    }

    pub fn single(mut self) -> Result<Row, Error> {
        if !matches!(
            self.q.query.steps.last(),
            Some(Step::Take { n: Some(0..=2) })
        ) {
            self.q.query.steps.push(Step::Take { n: Some(2) });
        }
        match self.db {
            BoundDb::Mut(db) => single_from_cursor(&mut self.q.cursor(db)?),
            BoundDb::Read(db) => single_from_cursor(&mut self.q.cursor_read(db)?),
        }
    }

    pub fn single_typed<U: FromRow>(self) -> Result<U, Error> {
        U::from_row(&self.single()?)
    }

    pub fn scalar(self) -> Result<Cell, Error> {
        let mut row = self.first()?;
        row.values_mut()
            .next()
            .map(|c| std::mem::replace(c, Cell::Null))
            .ok_or_else(|| Error::runtime("empty row"))
    }

    pub fn scalar_as<U: FromCell>(self) -> Result<U, Error> {
        let row = self.first()?;
        U::from_cell(scalar_ref_from_row(&row)?)
    }
}

impl<'a> BoundQueryable<'a, ()> {
    pub fn filter(mut self, pred: impl FilterArg) -> Self {
        self.q = self.q.filter(pred);
        self
    }
}

impl<'a, T: LinRow> BoundQueryable<'a, T> {
    /// Closure runs once; columns are proxies, result is a planned [`Pred`].
    /// `u.coin > 300` is not valid Rust — use `u.coin.gt(300)`.
    pub fn filter(mut self, f: impl FnOnce(T::Cols) -> Pred) -> Self {
        self.q = self.q.filter(f(T::cols()));
        self
    }
}

fn first_from_cursor(cur: &mut QueryCursor<'_>) -> Result<Row, Error> {
    cur.next()
        .transpose()?
        .ok_or_else(|| Error::runtime("no rows"))
}

fn first_or_from_cursor(cur: &mut QueryCursor<'_>) -> Result<Option<Row>, Error> {
    cur.next().transpose()
}

fn single_from_cursor(cur: &mut QueryCursor<'_>) -> Result<Row, Error> {
    let first = first_from_cursor(cur)?;
    if first_or_from_cursor(cur)?.is_some() {
        return Err(Error::runtime("expected one row, got more"));
    }
    Ok(first)
}

#[inline]
fn scalar_ref_from_row(row: &Row) -> Result<&Cell, Error> {
    row.cells_slice()
        .first()
        .ok_or_else(|| Error::runtime("empty row"))
}

fn scalar_from_row(row: &Row) -> Result<Cell, Error> {
    scalar_ref_from_row(row).cloned()
}

/// Streamed typed iterator wrapping [`QueryCursor`] without materializing an intermediate `Vec<Row>` (`LIN-1452`).
pub struct TypedCursorIter<'a, T> {
    cursor: QueryCursor<'a>,
    _marker: PhantomData<fn() -> T>,
}

impl<'a, T: FromRow> Iterator for TypedCursorIter<'a, T> {
    type Item = Result<T, Error>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self.cursor.next()? {
            Ok(row) => Some(T::from_row(&row)),
            Err(err) => Some(Err(err)),
        }
    }
}

impl<'a> QueryCursor<'a> {
    /// Convert this pull cursor into a lazy iterator of typed rows `Result<T, Error>` (`LIN-1452`).
    #[inline]
    pub fn into_typed_iter<T: FromRow>(self) -> TypedCursorIter<'a, T> {
        TypedCursorIter {
            cursor: self,
            _marker: PhantomData,
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::String(std::sync::Arc::from(s))
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::String(s.into())
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Value::Int(n)
    }
}

impl From<i32> for Value {
    fn from(n: i32) -> Self {
        Value::Int(i64::from(n))
    }
}

impl From<usize> for Value {
    fn from(n: usize) -> Self {
        Value::Int(n as i64)
    }
}

impl From<f64> for Value {
    fn from(n: f64) -> Self {
        Value::Float(n)
    }
}

impl From<f32> for Value {
    fn from(n: f32) -> Self {
        Value::Float(f64::from(n))
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}
