#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Query(Query),
    AppendFacts {
        records: Vec<Record>,
    },
    AppendEdges {
        edges: Vec<EdgeLit>,
    },
    Insert {
        collection: String,
        records: Vec<Record>,
        edges: Vec<InsertEdge>,
    },
    /// `rows` already built rows of `collection`, handed over by
    /// [`crate::Db::insert_batch`] (no source text; never parsed). Executes like
    /// `insert` without edges.
    InsertRows {
        collection: String,
        rows: usize,
    },
    Update {
        collection: String,
        pred: Option<Pred>,
        cas: Option<String>,
        cas_each: bool,
        record: Record,
    },
    Delete {
        collection: String,
        pred: Pred,
        cas: Option<String>,
        cas_each: bool,
    },
    DeleteEdge {
        rel: String,
        from: Value,
        to: Value,
    },
    UpdateEdge {
        rel: String,
        from: Value,
        to: Value,
        props: Record,
    },
    Let {
        name: String,
        query: Query,
    },
    Reembed {
        collection: String,
        to: Option<EmbedTarget>,
    },
    Decl(Decl),
    IdbSlice {
        query: Query,
    },
    IdbPull {
        since: i64,
        take: Option<i64>,
    },
    IdbPush,
    Snapshot {
        name: String,
    },
    Restore {
        name: String,
    },
    /// Preferred alias of [`Stmt::Snapshot`] — in-memory pin, not durable.
    Pin {
        name: String,
    },
    /// Preferred alias of [`Stmt::Restore`].
    Unpin {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Query {
    pub source: Source,
    pub steps: Vec<Step>,
    pub explain: Option<ExplainKind>,
    /// Skip catalog `filter` (EF `IgnoreQueryFilters`). DSL: `docs all | …`.
    pub ignore_filter: bool,
}

impl Query {
    pub fn needs_simplify(&self) -> bool {
        self.steps.iter().any(|step| match step {
            Step::Filter(pred) => pred.needs_simplify(),
            Step::Union(rhs) => rhs.needs_simplify(),
            _ => false,
        })
    }

    pub fn simplify_predicates(&mut self) {
        for step in &mut self.steps {
            match step {
                Step::Filter(pred) if pred.needs_simplify() => {
                    let p = std::mem::replace(
                        pred,
                        Pred::IsNull {
                            field: Field { parts: vec![] },
                            negated: false,
                        },
                    );
                    *pred = p.simplify();
                }
                Step::Union(rhs) if rhs.needs_simplify() => {
                    rhs.simplify_predicates();
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    Collection(String),
    Page(String),
    Catalog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatchKind {
    #[default]
    Required,
    Optional,
    Anti,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GraphAlgoOp {
    PageRank {
        rel: String,
        damping_bits: Option<u64>,
        iters: Option<usize>,
    },
    ConnectedComponents {
        rel: Option<String>,
    },
    WcojTriangles {
        rel_ab: String,
        rel_bc: String,
        rel_ac: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MatchHop {
    pub rel: String,
    /// Optional relation alternation `(r1|r2|...)` (`LIN-Graph2`). Empty means single `rel`.
    pub alt_rels: Vec<String>,
    /// Bound end node of this hop.
    pub bind: String,
    /// Optional edge bind: `-[e:rel]->`.
    pub edge: Option<String>,
    /// `<-rel-` / `<-[e:rel]-` instead of forward.
    pub reverse: bool,
    /// `-rel-` / `-[e:rel]-` undirected (both forward and reverse).
    pub undirected: bool,
    /// Inclusive range; default 1..=1. `i64::MAX` denotes unbounded `*` / `*1..`.
    pub min_depth: i64,
    pub max_depth: i64,
    /// Optional inline edge predicate (`-[e:rel where e.weight >= 0.5]->`).
    pub edge_pred: Option<Pred>,
    /// Optional inline target node predicate (`-> (b where b.wing == "rag")`).
    pub node_pred: Option<Pred>,
}

impl MatchHop {
    pub fn label(&self) -> String {
        self.to_string()
    }

    pub fn effective_rels(&self) -> Vec<&str> {
        if self.alt_rels.is_empty() {
            vec![self.rel.as_str()]
        } else {
            self.alt_rels.iter().map(String::as_str).collect()
        }
    }
}

impl std::fmt::Display for MatchHop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reverse {
            f.write_str("<-")?;
        } else {
            f.write_str("-")?;
        }
        let need_brackets = self.edge.is_some() || self.edge_pred.is_some();
        if need_brackets {
            f.write_str("[")?;
            if let Some(e) = &self.edge {
                write!(f, "{e}:")?;
            }
        }
        if !self.alt_rels.is_empty() {
            write!(f, "({})", self.alt_rels.join("|"))?;
        } else {
            f.write_str(&self.rel)?;
        }
        if !(self.min_depth == 1 && self.max_depth == 1) {
            if self.max_depth == i64::MAX {
                if self.min_depth == 1 {
                    f.write_str("*")?;
                } else {
                    write!(f, "*{}..", self.min_depth)?;
                }
            } else if self.min_depth == self.max_depth {
                write!(f, "*{}", self.min_depth)?;
            } else {
                write!(f, "*{}..{}", self.min_depth, self.max_depth)?;
            }
        }
        if let Some(ep) = &self.edge_pred {
            write!(f, " where {ep}")?;
        }
        if need_brackets {
            f.write_str("]")?;
        }
        if self.reverse || self.undirected {
            f.write_str("- ")?;
        } else {
            f.write_str("-> ")?;
        }
        if let Some(np) = &self.node_pred {
            write!(f, "({} where {np})", self.bind)
        } else {
            f.write_str(&self.bind)
        }
    }
}

/// Bucket width for [`GroupExpr::Bin`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinStep {
    /// Positive millisecond bucket width (for `Type::Time`, e.g. `1m`, `5m`, `1h`, `1d`).
    Duration(i64),
    /// Positive integer bucket width (for `Type::I64` or `Type::F64`).
    Int(i64),
    /// Positive finite float bucket width (for `Type::I64` or `Type::F64`).
    Float(f64),
}

impl Eq for BinStep {}

impl std::hash::Hash for BinStep {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            BinStep::Duration(n) | BinStep::Int(n) => n.hash(state),
            BinStep::Float(f) => {
                let bits = if *f == 0.0 { 0u64 } else { f.to_bits() };
                bits.hash(state);
            }
        }
    }
}

/// Grouping expression in `summarize` or `arg_max`/`arg_min`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GroupExpr {
    Field(Field),
    Bin { field: Field, step: BinStep },
}

/// Output group key (column name + grouping expression).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GroupKey {
    /// Output column name in the grouped result (defaults to `field.as_str()` when omitted).
    pub alias: String,
    pub expr: GroupExpr,
}

impl GroupKey {
    pub fn field(field: Field) -> Self {
        Self {
            alias: field.as_str(),
            expr: GroupExpr::Field(field),
        }
    }

    pub fn bin(alias: impl Into<String>, field: Field, step: BinStep) -> Self {
        Self {
            alias: alias.into(),
            expr: GroupExpr::Bin { field, step },
        }
    }

    pub fn source_field(&self) -> &Field {
        match &self.expr {
            GroupExpr::Field(f) | GroupExpr::Bin { field: f, .. } => f,
        }
    }
}

/// Aggregate metric function inside [`Step::Summarize`].
#[derive(Debug, Clone, PartialEq)]
pub enum AggFunc {
    Count,
    Sum(Field),
    Avg(Field),
    Min(Field),
    Max(Field),
    DCount(Field),
    Percentile { field: Field, pct: f64 },
    ArgMax { order: Field, value: Field },
    ArgMin { order: Field, value: Field },
}

impl Eq for AggFunc {}

impl std::hash::Hash for AggFunc {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            AggFunc::Count => {}
            AggFunc::Sum(f)
            | AggFunc::Avg(f)
            | AggFunc::Min(f)
            | AggFunc::Max(f)
            | AggFunc::DCount(f) => f.hash(state),
            AggFunc::Percentile { field, pct } => {
                field.hash(state);
                let bits = if *pct == 0.0 { 0u64 } else { pct.to_bits() };
                bits.hash(state);
            }
            AggFunc::ArgMax { order, value } | AggFunc::ArgMin { order, value } => {
                order.hash(state);
                value.hash(state);
            }
        }
    }
}

impl AggFunc {
    pub fn default_percentile_alias(pct: f64) -> String {
        if pct.is_finite() && (0.0..=100.0).contains(&pct) && pct.fract() == 0.0 {
            format!("p{}", pct as u64)
        } else {
            "percentile".to_string()
        }
    }
}

/// One named output metric inside [`Step::Summarize`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AggSpec {
    pub alias: String,
    pub func: AggFunc,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Step {
    Filter(Pred),
    Project(Vec<Field>),
    /// Excluding projection (`without { a, b }` / `without a, b`): keeps all remaining fields.
    Without(Vec<Field>),
    Join {
        left: bool,
        collection: String,
        on: String,
    },
    Hop {
        rel: String,
        depth: Option<i64>,
    },
    /// Walk from current rows; emit edge rows `{ rel, from, to }` (not nodes — use `hop`).
    Graph {
        rel: String,
        depth: Option<i64>,
    },
    /// Path pattern: `match [-rel-> bind]+` with optional start alias and `optional`/`not` mode.
    /// Example: `match -wikilink-> b -wikilink-> c` or `optional match a -wikilink-> b`.
    Match {
        kind: MatchKind,
        start: Option<String>,
        hops: Vec<MatchHop>,
    },
    ShortestPath {
        rel: String,
        goal: Value,
        weighted: bool,
        max_depth: Option<usize>,
    },
    GraphAlgo(GraphAlgoOp),
    GraphRag {
        query: String,
        rel: Option<String>,
    },
    Search {
        mode: SearchMode,
        query: String,
    },
    /// `count` (total hits) or `count by field` (group).
    Count {
        by: Option<Field>,
    },
    Sum {
        field: Field,
        by: Option<Field>,
    },
    Min {
        field: Field,
        by: Option<Field>,
    },
    Max {
        field: Field,
        by: Option<Field>,
    },
    Avg {
        field: Field,
        by: Option<Field>,
    },
    /// Multi-metric / multi-key / binned / sketch aggregation (`summarize ... [by ...]`).
    Summarize {
        specs: Vec<AggSpec>,
        by: Vec<GroupKey>,
    },
    /// Whole-row arg-extremum per group (`arg_max ts [by ...]` / `arg_min ts [by ...]`).
    ArgExtremum {
        is_max: bool,
        order: Field,
        by: Vec<GroupKey>,
    },
    Sort {
        field: Field,
        desc: bool,
    },
    /// Window analytical function (rank, dense_rank, row_number, lead, lag, first_value, last_value, sum, avg, min, max, count).
    Window {
        func: crate::window::WindowFunction,
        field: Option<Field>,
        by: Vec<Field>,
        order: Vec<WindowSort>,
        frame: Option<crate::window::WindowFrame>,
        as_field: String,
    },
    /// Drop the first `n` rows (alias `offset` in the surface language).
    Skip {
        n: i64,
    },
    Take {
        n: Option<i64>,
    },
    Union(Query),
}

/// Sort column specification for window functions
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowSort {
    pub field: Field,
    pub desc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchMode {
    Hybrid,
    Lex,
    Bm25,
    Vec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExplainKind {
    Tree,
    Cost,
    Run,
    Backend,
    Graph,
    Dot,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Pred {
    And(Box<Pred>, Box<Pred>),
    Or(Box<Pred>, Box<Pred>),
    Not(Box<Pred>),
    Cmp {
        field: Field,
        op: CmpOp,
        value: Value,
    },
    IsNull {
        field: Field,
        negated: bool,
    },
    In {
        field: Field,
        values: Vec<Value>,
    },
    Has {
        field: Field,
        ci: bool,
        needle: String,
    },
    Contains {
        field: Field,
        needle: String,
    },
    Regex {
        field: Field,
        pattern: String,
        flags: String,
    },
}

impl Pred {
    pub fn and(self, other: Pred) -> Pred {
        Pred::And(Box::new(self), Box::new(other))
    }

    pub fn or(self, other: Pred) -> Pred {
        Pred::Or(Box::new(self), Box::new(other))
    }

    pub fn not(self) -> Pred {
        Pred::Not(Box::new(self))
    }

    pub fn walk_fields<'a>(&'a self, out: &mut Vec<&'a Field>) {
        match self {
            Pred::And(a, b) | Pred::Or(a, b) => {
                a.walk_fields(out);
                b.walk_fields(out);
            }
            Pred::Not(inner) => inner.walk_fields(out),
            Pred::Cmp { field, .. }
            | Pred::IsNull { field, .. }
            | Pred::In { field, .. }
            | Pred::Has { field, .. }
            | Pred::Contains { field, .. }
            | Pred::Regex { field, .. } => out.push(field),
        }
    }

    pub fn needs_simplify(&self) -> bool {
        match self {
            Pred::Not(inner) => {
                matches!(
                    **inner,
                    Pred::Not(_) | Pred::IsNull { .. } | Pred::Cmp { .. }
                ) || inner.needs_simplify()
            }
            Pred::And(a, b) | Pred::Or(a, b) => a.needs_simplify() || b.needs_simplify(),
            Pred::In { values, .. } => {
                if values.len() == 1 {
                    true
                } else if values.len() <= 16 {
                    values
                        .iter()
                        .enumerate()
                        .any(|(i, v)| values[..i].contains(v))
                } else {
                    let mut seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
                        values.len(),
                        Default::default(),
                    );
                    values.iter().any(|v| !seen.insert(v))
                }
            }
            _ => false,
        }
    }

    pub fn simplify(self) -> Pred {
        match self {
            Pred::Not(inner) => {
                let inner = inner.simplify();
                match inner {
                    Pred::Not(x) => *x,
                    Pred::IsNull { field, negated } => Pred::IsNull {
                        field,
                        negated: !negated,
                    },
                    Pred::Cmp { field, op, value } => match op {
                        CmpOp::Eq => Pred::Cmp {
                            field,
                            op: CmpOp::Ne,
                            value,
                        },
                        CmpOp::Ne => Pred::Cmp {
                            field,
                            op: CmpOp::Eq,
                            value,
                        },
                        CmpOp::Gt | CmpOp::Lt | CmpOp::Ge | CmpOp::Le => Pred::Not(Box::new(
                            Pred::Cmp { field, op, value },
                        )),
                    },
                    other => Pred::Not(Box::new(other)),
                }
            }
            Pred::And(a, b) => {
                let a = a.simplify();
                let b = b.simplify();
                Pred::And(Box::new(a), Box::new(b))
            }
            Pred::Or(a, b) => {
                let a = a.simplify();
                let b = b.simplify();
                Pred::Or(Box::new(a), Box::new(b))
            }
            Pred::In { field, mut values } => {
                if values.len() == 1 {
                    Pred::Cmp {
                        field,
                        op: CmpOp::Eq,
                        value: values.pop().unwrap(),
                    }
                } else {
                    if values.len() <= 16 {
                        let mut write = 0;
                        for read in 0..values.len() {
                            if !values[..write].contains(&values[read]) {
                                if write != read {
                                    values.swap(write, read);
                                }
                                write += 1;
                            }
                        }
                        values.truncate(write);
                    } else {
                        let mut seen = rustc_hash::FxHashSet::default();
                        values.retain(|v| seen.insert(v.clone()));
                    }
                    if values.len() == 1 {
                        Pred::Cmp {
                            field,
                            op: CmpOp::Eq,
                            value: values.pop().unwrap(),
                        }
                    } else {
                        Pred::In { field, values }
                    }
                }
            }
            other => other,
        }
    }
}

impl std::ops::Not for Pred {
    type Output = Pred;
    fn not(self) -> Pred {
        Pred::Not(Box::new(self))
    }
}

impl std::ops::BitAnd for Pred {
    type Output = Pred;
    fn bitand(self, rhs: Pred) -> Pred {
        self.and(rhs)
    }
}

impl std::ops::BitOr for Pred {
    type Output = Pred;
    fn bitor(self, rhs: Pred) -> Pred {
        self.or(rhs)
    }
}

impl std::fmt::Display for Pred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Pred::And(a, b) => write!(f, "{a} and {b}"),
            Pred::Or(a, b) => write!(f, "{a} or {b}"),
            Pred::Not(inner) => write!(f, "not ({inner})"),
            Pred::Cmp { field, op, value } => write!(f, "{field} {} {value}", op.as_str()),
            Pred::IsNull { field, negated } => {
                if *negated {
                    write!(f, "{field} is not null")
                } else {
                    write!(f, "{field} is null")
                }
            }
            Pred::In { field, values } => {
                write!(f, "{field} in [")?;
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_str("]")
            }
            Pred::Has { field, ci, needle } => {
                if *ci {
                    write!(f, "{field} has ci {needle:?}")
                } else {
                    write!(f, "{field} has {needle:?}")
                }
            }
            Pred::Contains { field, needle } => write!(f, "{field} ~ {needle:?}"),
            Pred::Regex {
                field,
                pattern,
                flags,
            } => write!(f, "{field} ~ /{pattern}/{flags}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
}

impl CmpOp {
    pub fn as_str(self) -> &'static str {
        match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Gt => ">",
            CmpOp::Lt => "<",
            CmpOp::Ge => ">=",
            CmpOp::Le => "<=",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Field {
    pub parts: Vec<String>,
}

impl Field {
    pub fn name(name: impl Into<String>) -> Self {
        Self {
            parts: vec![name.into()],
        }
    }

    /// Dotted path: `"users.email"` → `["users", "email"]`.
    #[inline]
    pub fn path(path: impl AsRef<str>) -> Self {
        let s = path.as_ref();
        if memchr::memchr(b'.', s.as_bytes()).is_none() {
            let parts = if s.is_empty() {
                Vec::new()
            } else {
                vec![s.to_owned()]
            };
            return Self { parts };
        }
        let parts: Vec<String> = s
            .split('.')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        Self { parts }
    }

    #[inline]
    pub fn as_str(&self) -> String {
        match self.parts.as_slice() {
            [] => String::new(),
            [p] => p.clone(),
            _ => self.parts.join("."),
        }
    }

    /// Borrow a single-segment field name or join dotted parts on demand.
    pub fn as_cow_str(&self) -> std::borrow::Cow<'_, str> {
        match self.parts.as_slice() {
            [p] => std::borrow::Cow::Borrowed(p.as_str()),
            _ => std::borrow::Cow::Owned(self.parts.join(".")),
        }
    }

    /// Single-segment field name without allocating (hot path for filters/projects).
    pub fn leaf(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [p] => Some(p.as_str()),
            _ => None,
        }
    }
}

impl std::fmt::Display for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, p) in self.parts.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            f.write_str(p)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Shared owned literal; construct String inputs with `.into()`.
    String(std::sync::Arc<str>),
    Int(i64),
    Float(f64),
    Bool(bool),
    /// Absolute Unix timestamp in milliseconds.
    Timestamp(i64),
    NowMinus(Duration),
    Now,
    Duration(Duration),
    Name(String),
    /// Named query/DML parameter (`$name`), bound at execution time via `run_with`.
    Param(std::sync::Arc<str>),
}

impl Eq for Value {}

impl std::hash::Hash for Value {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Value::String(s) | Value::Param(s) => s.hash(state),
            Value::Name(s) => s.hash(state),
            Value::Int(n) | Value::Timestamp(n) => n.hash(state),
            Value::Float(f) => f.to_bits().hash(state),
            Value::Bool(b) => b.hash(state),
            Value::NowMinus(d) | Value::Duration(d) => d.hash(state),
            Value::Now => {}
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::String(s) => write!(f, "{s:?}"),
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(n) => write!(f, "{n}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Timestamp(millis) => write!(f, "timestamp({millis})"),
            Value::Now => f.write_str("now"),
            Value::NowMinus(d) => write!(f, "now - {d}"),
            Value::Duration(d) => write!(f, "{d}"),
            Value::Name(n) => f.write_str(n),
            Value::Param(p) => write!(f, "${p}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Duration {
    pub n: i64,
    pub unit: DurUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DurUnit {
    Week,
    Day,
    Hour,
    Minute,
    Second,
}

impl DurUnit {
    pub fn from_char(c: char) -> Option<Self> {
        match c {
            'w' => Some(DurUnit::Week),
            'd' => Some(DurUnit::Day),
            'h' => Some(DurUnit::Hour),
            'm' => Some(DurUnit::Minute),
            's' => Some(DurUnit::Second),
            _ => None,
        }
    }

    pub fn as_char(self) -> char {
        match self {
            DurUnit::Week => 'w',
            DurUnit::Day => 'd',
            DurUnit::Hour => 'h',
            DurUnit::Minute => 'm',
            DurUnit::Second => 's',
        }
    }
}

impl Duration {
    pub fn display(self) -> String {
        self.to_string()
    }

    pub fn as_millis(self) -> i64 {
        let n = self.n;
        match self.unit {
            DurUnit::Week => n.saturating_mul(7 * 86_400_000),
            DurUnit::Day => n.saturating_mul(86_400_000),
            DurUnit::Hour => n.saturating_mul(3_600_000),
            DurUnit::Minute => n.saturating_mul(60_000),
            DurUnit::Second => n.saturating_mul(1_000),
        }
    }
}

impl std::fmt::Display for Duration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.n, self.unit.as_char())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub fields: Vec<(String, Value)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgeLit {
    pub rel: String,
    pub from: Value,
    pub to: Value,
    pub props: Option<Record>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertEdge {
    pub rel: String,
    pub target: EdgeTarget,
    pub props: Option<Record>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EdgeTarget {
    Page(String),
    Value(Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedTarget {
    pub provider: String,
    pub model: String,
    pub dim: i64,
}

impl EmbedTarget {
    pub fn display(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for EmbedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.provider, self.model, self.dim)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decl {
    Col {
        name: String,
        append: bool,
        strict: bool,
        fields: Vec<(String, TypeExpr)>,
    },
    Rel {
        name: String,
        stub: bool,
        from_col: Option<String>,
        to_col: Option<String>,
        fields: Vec<(String, TypeExpr)>,
    },
    RelReverse {
        name: String,
        of: String,
    },
    Fk {
        from_col: String,
        from_field: String,
        to_col: String,
        to_field: String,
    },
    Guard {
        collection: String,
        field: String,
        pred: Pred,
    },
    /// Catalog query filter (reads only). `pred`/`src` empty → drop filter.
    Filter {
        collection: String,
        pred: Option<Pred>,
        src: String,
    },
    Index {
        collection: String,
        unique: bool,
        fields: Vec<String>,
        /// Partial index predicate - only index rows where this pred is true
        pred: Option<Pred>,
    },
    /// Nested value object (flattened onto a collection, not a table).
    Owned {
        name: String,
        fields: Vec<(String, TypeExpr)>,
    },
    /// Named schema constraint (`UNIQUE`, `CHECK`, `NOT NULL`, `FOREIGN KEY`) (`LIN-0421`).
    Constraint(crate::constraints::NamedConstraint),
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named(String),
    Vec { dim: i64, model: String },
    /// Scalar union type `t1 | t2 | ...` (`LIN-0494`).
    Union(Vec<String>),
    /// Explicit nullability annotation (`type!` -> `nullable: false`, `type?` -> `nullable: true`) (`LIN-0493`).
    Annotated {
        inner: Box<TypeExpr>,
        nullable: bool,
    },
}

impl TypeExpr {
    /// Encode into the compact string form stored inside `Pack::SchemaCol` / `Pack::SchemaOwned`.
    pub fn to_schema_snap_str(&self) -> String {
        match self {
            TypeExpr::Named(t) => t.clone(),
            TypeExpr::Vec { model, .. } => format!("vec@{model}"),
            TypeExpr::Union(parts) => parts.join("|"),
            TypeExpr::Annotated { inner, nullable } => {
                let suffix = if *nullable { '?' } else { '!' };
                format!("{}{suffix}", inner.to_schema_snap_str())
            }
        }
    }

    /// Reconstruct a [`TypeExpr`] from a `Pack::SchemaCol` / `ColSnap` type string iteratively.
    pub fn from_schema_snap_str(raw: &str) -> Self {
        let mut s = raw.trim();
        let mut suffixes: smallvec::SmallVec<[bool; 8]> = smallvec::SmallVec::new();
        loop {
            if let Some(base) = s.strip_suffix('!') {
                suffixes.push(false);
                s = base.trim();
            } else if let Some(base) = s.strip_suffix('?') {
                suffixes.push(true);
                s = base.trim();
            } else {
                break;
            }
        }
        let mut expr = if s.starts_with("vec@") {
            TypeExpr::Named("vec".to_string())
        } else if s.contains('|') {
            let parts: Vec<String> = s.split('|').map(|p| p.trim().to_string()).collect();
            TypeExpr::Union(parts)
        } else {
            TypeExpr::Named(s.to_string())
        };
        for &nullable in suffixes.iter().rev() {
            expr = TypeExpr::Annotated {
                inner: Box::new(expr),
                nullable,
            };
        }
        expr
    }
}

impl Stmt {
    pub fn estimate_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        match self {
            Stmt::Query(q) => bytes += q.estimate_bytes(),
            Stmt::Let { name, query } => {
                bytes += name.len() + query.estimate_bytes();
            }
            // Staged rows are not part of the statement text.
            Stmt::InsertRows { collection, .. } => bytes += collection.len(),
            Stmt::Insert {
                collection,
                records,
                edges,
            } => {
                bytes += collection.len();
                for r in records {
                    bytes += std::mem::size_of::<Record>() + 24;
                    for (k, v) in &r.fields {
                        bytes += k.len() + v.estimate_bytes();
                    }
                }
                for e in edges {
                    bytes += e.rel.len()
                        + match &e.target {
                            EdgeTarget::Page(p) => p.len(),
                            EdgeTarget::Value(v) => v.estimate_bytes(),
                        };
                }
            }
            Stmt::Update {
                collection,
                pred,
                cas,
                record,
                ..
            } => {
                bytes += collection.len();
                if let Some(p) = pred {
                    bytes += p.estimate_bytes();
                }
                if let Some(c) = cas {
                    bytes += c.len();
                }
                for (k, v) in &record.fields {
                    bytes += k.len() + v.estimate_bytes();
                }
            }
            Stmt::Delete {
                collection,
                pred,
                cas,
                ..
            } => {
                bytes += collection.len() + pred.estimate_bytes();
                if let Some(c) = cas {
                    bytes += c.len();
                }
            }
            Stmt::DeleteEdge { rel, from, to } => {
                bytes += rel.len() + from.estimate_bytes() + to.estimate_bytes();
            }
            Stmt::UpdateEdge {
                rel,
                from,
                to,
                props,
            } => {
                bytes += rel.len() + from.estimate_bytes() + to.estimate_bytes();
                for (k, v) in &props.fields {
                    bytes += k.len() + v.estimate_bytes();
                }
            }
            Stmt::AppendFacts { records } => {
                for r in records {
                    bytes += std::mem::size_of::<Record>() + 24;
                    for (k, v) in &r.fields {
                        bytes += k.len() + v.estimate_bytes();
                    }
                }
            }
            Stmt::AppendEdges { edges } => {
                for e in edges {
                    bytes += e.rel.len() + e.from.estimate_bytes() + e.to.estimate_bytes();
                }
            }
            Stmt::Decl(d) => bytes += std::mem::size_of_val(d),
            Stmt::Snapshot { name }
            | Stmt::Restore { name }
            | Stmt::Pin { name }
            | Stmt::Unpin { name } => {
                bytes += name.len();
            }
            Stmt::IdbSlice { query } => bytes += query.estimate_bytes(),
            Stmt::Reembed { collection, .. } => bytes += collection.len(),
            Stmt::IdbPull { .. } | Stmt::IdbPush => {}
        }
        bytes
    }
}

impl Query {
    pub fn estimate_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        for step in &self.steps {
            bytes += step.estimate_bytes();
        }
        bytes
    }
}

impl Step {
    pub fn estimate_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        match self {
            Step::Filter(p) => bytes += p.estimate_bytes(),
            Step::Project(fields) | Step::Without(fields) => {
                for f in fields {
                    bytes += f.estimate_bytes();
                }
            }
            Step::Join { collection, on, .. } => {
                bytes += collection.len() + on.len();
            }
            Step::Hop { rel, .. } | Step::Graph { rel, .. } => bytes += rel.len(),
            Step::Match { hops, .. } => {
                for h in hops {
                    bytes += h.rel.len();
                    for ar in &h.alt_rels {
                        bytes += ar.len();
                    }
                    if let Some(ep) = &h.edge_pred {
                        bytes += ep.estimate_bytes();
                    }
                    if let Some(np) = &h.node_pred {
                        bytes += np.estimate_bytes();
                    }
                }
            }
            Step::ShortestPath { rel, goal, .. } => {
                bytes += rel.len() + goal.estimate_bytes();
            }
            Step::GraphAlgo(_) => bytes += 32,
            Step::GraphRag { query, rel } => {
                bytes += query.len() + rel.as_ref().map_or(0, String::len);
            }
            Step::Sort { field, .. } => {
                bytes += field.estimate_bytes();
            }
            Step::Count { by: Some(by) } => {
                bytes += by.estimate_bytes();
            }
            Step::Sum { field, by }
            | Step::Avg { field, by }
            | Step::Min { field, by }
            | Step::Max { field, by } => {
                bytes += field.estimate_bytes();
                if let Some(b) = by {
                    bytes += b.estimate_bytes();
                }
            }
            Step::Summarize { specs, by } => {
                for s in specs {
                    bytes += s.alias.len() + std::mem::size_of::<AggSpec>();
                }
                for g in by {
                    bytes += g.alias.len() + g.source_field().estimate_bytes();
                }
            }
            Step::ArgExtremum { order, by, .. } => {
                bytes += order.estimate_bytes();
                for g in by {
                    bytes += g.alias.len() + g.source_field().estimate_bytes();
                }
            }
            Step::Window {
                field,
                by,
                order,
                as_field,
                ..
            } => {
                if let Some(f) = field {
                    bytes += f.estimate_bytes();
                }
                for b in by {
                    bytes += b.estimate_bytes();
                }
                for w in order {
                    bytes += w.field.estimate_bytes();
                }
                bytes += as_field.len();
            }
            Step::Union(q) => bytes += q.estimate_bytes(),
            Step::Search { query, .. } => bytes += query.len(),
            _ => {}
        }
        bytes
    }
}

impl Pred {
    pub fn estimate_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        match self {
            Pred::And(a, b) | Pred::Or(a, b) => bytes += a.estimate_bytes() + b.estimate_bytes(),
            Pred::Not(inner) => bytes += inner.estimate_bytes(),
            Pred::IsNull { field, .. } => bytes += field.estimate_bytes(),
            Pred::Cmp { field, value, .. } => {
                bytes += field.estimate_bytes() + value.estimate_bytes()
            }
            Pred::In { field, values } => {
                bytes += field.estimate_bytes();
                for v in values {
                    bytes += v.estimate_bytes();
                }
            }
            Pred::Has { field, needle, .. } | Pred::Contains { field, needle } => {
                bytes += field.estimate_bytes() + needle.len();
            }
            Pred::Regex {
                field,
                pattern,
                flags,
            } => {
                bytes += field.estimate_bytes() + pattern.len() + flags.len();
            }
        }
        bytes
    }
}

impl Value {
    pub fn estimate_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        match self {
            Value::String(s) | Value::Param(s) => bytes += s.len(),
            Value::Name(s) => bytes += s.len(),
            _ => {}
        }
        bytes
    }
}

impl Field {
    pub fn estimate_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        for p in &self.parts {
            bytes += p.len();
        }
        bytes
    }
}

/// Estimate memory bytes required by an AST of statements.
pub fn estimate_ast_bytes(stmts: &[Stmt]) -> usize {
    let mut total = std::mem::size_of_val(stmts);
    for s in stmts {
        total += s.estimate_bytes();
    }
    total
}
