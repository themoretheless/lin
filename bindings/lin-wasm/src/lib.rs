//! WASM-safe pure-Rust package split and linear-memory guest ABI for Lin (`LIN-1951`).
//!
//! Zero OS threads, zero sockets, zero `mmap`, and zero `std::time::Instant` usage so the
//! crate compiles cleanly on `wasm32-unknown-unknown` as well as native targets.
//! Provides:
//! - Lexer + parser + canonical query formatter (`format_query`)
//! - Static catalog schema & typechecker (`check_program`)
//! - Logical query planner & `explain` formatter (`plan_query`)
//! - Atomic in-memory multi-statement execution engine (`WasmDb`)
//! - Panic-safe WebAssembly linear-memory guest ABI (`lin_wasm_*`)

#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::slice;

use serde::Serialize;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

pub const LIN_WASM_OK: i32 = 0;
pub const LIN_WASM_ERR_NULL_POINTER: i32 = -1;
pub const LIN_WASM_ERR_INVALID_UTF8: i32 = -2;
pub const LIN_WASM_ERR_PARSE: i32 = -3;
pub const LIN_WASM_ERR_CHECK: i32 = -4;
pub const LIN_WASM_ERR_RUNTIME: i32 = -5;
pub const LIN_WASM_ERR_INVALID_HANDLE: i32 = -6;
pub const LIN_WASM_ERR_PANIC: i32 = -99;

const DEFAULT_TAKE_LIMIT: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmError {
    Parse(String),
    Check(String),
    Runtime(String),
}

impl WasmError {
    pub fn code(&self) -> i32 {
        match self {
            WasmError::Parse(_) => LIN_WASM_ERR_PARSE,
            WasmError::Check(_) => LIN_WASM_ERR_CHECK,
            WasmError::Runtime(_) => LIN_WASM_ERR_RUNTIME,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            WasmError::Parse(m) | WasmError::Check(m) | WasmError::Runtime(m) => m,
        }
    }
}

impl std::fmt::Display for WasmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WasmError::Parse(m) => write!(f, "[E_PARSE_SYNTAX] {m}"),
            WasmError::Check(m) => write!(f, "[E_CHECK_SCHEMA] {m}"),
            WasmError::Runtime(m) => write!(f, "[E_RUNTIME] {m}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColType {
    Text,
    I64,
    F64,
    Bool,
    Time,
    Id,
    Uri,
}

impl ColType {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "text" => Some(Self::Text),
            "i64" => Some(Self::I64),
            "f64" => Some(Self::F64),
            "bool" => Some(Self::Bool),
            "time" => Some(Self::Time),
            "id" => Some(Self::Id),
            "uri" => Some(Self::Uri),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::I64 => "i64",
            Self::F64 => "f64",
            Self::Bool => "bool",
            Self::Time => "time",
            Self::Id => "id",
            Self::Uri => "uri",
        }
    }

    fn is_numeric(self) -> bool {
        matches!(self, Self::I64 | Self::F64 | Self::Time)
    }

    fn is_textish(self) -> bool {
        matches!(self, Self::Text | Self::Id | Self::Uri)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WasmVal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl WasmVal {
    fn to_json(&self) -> JsonValue {
        match self {
            WasmVal::Null => JsonValue::Null,
            WasmVal::Bool(b) => JsonValue::Bool(*b),
            WasmVal::Int(n) => JsonValue::Number(JsonNumber::from(*n)),
            WasmVal::Float(x) => {
                JsonNumber::from_f64(*x).map_or(JsonValue::Null, JsonValue::Number)
            }
            WasmVal::Text(s) => JsonValue::String(s.clone()),
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            WasmVal::Int(n) => Some(*n as f64),
            WasmVal::Float(x) => Some(*x),
            _ => None,
        }
    }

    fn format_lit(&self) -> String {
        match self {
            WasmVal::Null => "null".to_string(),
            WasmVal::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            WasmVal::Int(n) => n.to_string(),
            WasmVal::Float(x) => {
                if x.fract() == 0.0 {
                    format!("{x:.1}")
                } else {
                    x.to_string()
                }
            }
            WasmVal::Text(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")),
        }
    }
}

fn cmp_i64_f64(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    if f.is_infinite() {
        return Some(if f.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    const TWO_POW_63_F64: f64 = 9_223_372_036_854_775_808.0; // 2^63 exact
    if f >= TWO_POW_63_F64 {
        return Some(Ordering::Less);
    }
    if f < -TWO_POW_63_F64 {
        return Some(Ordering::Greater);
    }
    let trunc = f.trunc();
    let fi = trunc as i128;
    let ii = i128::from(i);
    match ii.cmp(&fi) {
        Ordering::Less => Some(Ordering::Less),
        Ordering::Greater => Some(Ordering::Greater),
        Ordering::Equal => {
            let frac = f - trunc;
            if frac > 0.0 {
                Some(Ordering::Less)
            } else if frac < 0.0 {
                Some(Ordering::Greater)
            } else {
                Some(Ordering::Equal)
            }
        }
    }
}

fn cmp_vals(a: &WasmVal, b: &WasmVal) -> Option<Ordering> {
    match (a, b) {
        (WasmVal::Int(x), WasmVal::Int(y)) => Some(x.cmp(y)),
        (WasmVal::Float(x), WasmVal::Float(y)) => x.partial_cmp(y),
        (WasmVal::Int(x), WasmVal::Float(y)) => cmp_i64_f64(*x, *y),
        (WasmVal::Float(x), WasmVal::Int(y)) => cmp_i64_f64(*y, *x).map(Ordering::reverse),
        (WasmVal::Text(x), WasmVal::Text(y)) => Some(x.cmp(y)),
        (WasmVal::Bool(x), WasmVal::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn sort_rank(v: &WasmVal) -> u8 {
    match v {
        WasmVal::Null => 0,
        WasmVal::Bool(_) => 1,
        WasmVal::Int(_) | WasmVal::Float(_) => 2,
        WasmVal::Text(_) => 3,
    }
}

fn sort_cmp_vals(a: &WasmVal, b: &WasmVal) -> Ordering {
    let ra = sort_rank(a);
    let rb = sort_rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (WasmVal::Null, WasmVal::Null) => Ordering::Equal,
        (WasmVal::Bool(x), WasmVal::Bool(y)) => x.cmp(y),
        (WasmVal::Int(x), WasmVal::Int(y)) => x.cmp(y),
        (WasmVal::Float(x), WasmVal::Float(y)) => x.total_cmp(y),
        (WasmVal::Int(x), WasmVal::Float(y)) => {
            if y.is_nan() {
                Ordering::Less
            } else {
                cmp_i64_f64(*x, *y).unwrap_or(Ordering::Equal)
            }
        }
        (WasmVal::Float(x), WasmVal::Int(y)) => {
            if x.is_nan() {
                Ordering::Greater
            } else {
                cmp_i64_f64(*y, *x).map_or(Ordering::Equal, Ordering::reverse)
            }
        }
        (WasmVal::Text(x), WasmVal::Text(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

type WasmRow = BTreeMap<String, WasmVal>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    Has,
    HasCi,
    Contains,
}

impl CmpOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Has => "has",
            Self::HasCi => "has_ci",
            Self::Contains => "~",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pred {
    Cmp {
        field: String,
        op: CmpOp,
        val: WasmVal,
    },
    IsNull {
        field: String,
        negated: bool,
    },
    And(Box<Pred>, Box<Pred>),
    Or(Box<Pred>, Box<Pred>),
    Not(Box<Pred>),
}

impl Pred {
    fn format_canonical(&self) -> String {
        match self {
            Pred::Cmp { field, op, val } => format!("{field} {} {}", op.as_str(), val.format_lit()),
            Pred::IsNull { field, negated } => {
                if *negated {
                    format!("{field} is not null")
                } else {
                    format!("{field} is null")
                }
            }
            Pred::And(l, r) => format!("{} and {}", l.format_canonical(), r.format_canonical()),
            Pred::Or(l, r) => {
                let lhs = l.format_canonical();
                let rhs = r.format_canonical();
                format!("{lhs} or {rhs}")
            }
            Pred::Not(inner) => format!("not ({})", inner.format_canonical()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PipeStep {
    Filter(Pred),
    Project(Vec<String>),
    Without(Vec<String>),
    Sort {
        field: String,
        desc: bool,
    },
    Skip(usize),
    Take(usize),
    Agg {
        kind: AggKind,
        field: Option<String>,
        by: Option<String>,
    },
}

impl PipeStep {
    fn format_canonical(&self) -> String {
        match self {
            PipeStep::Filter(p) => p.format_canonical(),
            PipeStep::Project(cols) => format!("{{ {} }}", cols.join(", ")),
            PipeStep::Without(cols) => format!("without {{ {} }}", cols.join(", ")),
            PipeStep::Sort { field, desc } => {
                format!("sort {field} {}", if *desc { "desc" } else { "asc" })
            }
            PipeStep::Skip(n) => format!("skip {n}"),
            PipeStep::Take(n) => format!("take {n}"),
            PipeStep::Agg { kind, field, by } => {
                let mut s = kind.as_str().to_string();
                if let Some(f) = field {
                    let _ = write!(s, " {f}");
                }
                if let Some(b) = by {
                    let _ = write!(s, " by {b}");
                }
                s
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryAst {
    pub explain: bool,
    pub collection: String,
    pub steps: Vec<PipeStep>,
}

impl QueryAst {
    pub fn format_canonical(&self) -> String {
        let mut out = String::new();
        if self.explain {
            out.push_str("explain ");
        }
        out.push_str(&self.collection);
        for step in &self.steps {
            out.push_str(" | ");
            out.push_str(&step.format_canonical());
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasClause {
    None,
    Each,
    Version(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum StmtAst {
    CreateCol {
        name: String,
        fields: Vec<(String, ColType)>,
    },
    Insert {
        collection: String,
        records: Vec<Vec<(String, WasmVal)>>,
    },
    Update {
        collection: String,
        pred: Pred,
        cas: CasClause,
        patch: Vec<(String, WasmVal)>,
    },
    Delete {
        collection: String,
        pred: Pred,
        cas: CasClause,
    },
    Query(QueryAst),
}

impl StmtAst {
    pub fn format_canonical(&self) -> String {
        match self {
            StmtAst::CreateCol { name, fields } => {
                let inner: Vec<String> = fields
                    .iter()
                    .map(|(k, t)| format!("{k}: {}", t.as_str()))
                    .collect();
                format!("col {name} {{ {} }}", inner.join(", "))
            }
            StmtAst::Insert {
                collection,
                records,
            } => {
                if records.len() == 1 {
                    format!("insert {collection} {}", format_record(&records[0]))
                } else {
                    let recs: Vec<String> = records.iter().map(|r| format_record(r)).collect();
                    format!("insert {collection} [ {} ]", recs.join(", "))
                }
            }
            StmtAst::Update {
                collection,
                pred,
                cas,
                patch,
            } => {
                let cas_str = match cas {
                    CasClause::None => String::new(),
                    CasClause::Each => " cas each".to_string(),
                    CasClause::Version(v) => format!(
                        " cas {}",
                        serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
                    ),
                };
                format!(
                    "update {collection}[{}]{cas_str} {}",
                    pred.format_canonical(),
                    format_record(patch)
                )
            }
            StmtAst::Delete {
                collection,
                pred,
                cas,
            } => {
                let cas_str = match cas {
                    CasClause::None => String::new(),
                    CasClause::Each => " cas each".to_string(),
                    CasClause::Version(v) => format!(
                        " cas {}",
                        serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
                    ),
                };
                format!("delete {collection}[{}]{cas_str}", pred.format_canonical())
            }
            StmtAst::Query(q) => q.format_canonical(),
        }
    }
}

fn format_record(fields: &[(String, WasmVal)]) -> String {
    let parts: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{k}: {}", v.format_lit()))
        .collect();
    format!("{{ {} }}", parts.join(", "))
}

// ---------------------------------------------------------------------------
// Lexer & Recursive-Descent Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Int(i64),
    Float(f64),
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Colon,
    Comma,
    Semi,
    Pipe,
    EqEq,
    BangEq,
    Gt,
    Ge,
    Lt,
    Le,
    Tilde,
}

fn tokenize(src: &str) -> Result<Vec<Tok>, WasmError> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#'
            || (b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/')
            || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-')
        {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        match b {
            b'{' => {
                out.push(Tok::LBrace);
                i += 1;
            }
            b'}' => {
                out.push(Tok::RBrace);
                i += 1;
            }
            b'[' => {
                out.push(Tok::LBracket);
                i += 1;
            }
            b']' => {
                out.push(Tok::RBracket);
                i += 1;
            }
            b'(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            b':' => {
                out.push(Tok::Colon);
                i += 1;
            }
            b',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            b';' => {
                out.push(Tok::Semi);
                i += 1;
            }
            b'|' => {
                out.push(Tok::Pipe);
                i += 1;
            }
            b'~' => {
                out.push(Tok::Tilde);
                i += 1;
            }
            b'=' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    out.push(Tok::EqEq);
                    i += 2;
                } else {
                    return Err(WasmError::Parse(format!(
                        "expected `==` at byte offset {i}"
                    )));
                }
            }
            b'!' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    out.push(Tok::BangEq);
                    i += 2;
                } else {
                    return Err(WasmError::Parse(format!(
                        "unexpected `!` at byte offset {i}"
                    )));
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    out.push(Tok::Ge);
                    i += 2;
                } else {
                    out.push(Tok::Gt);
                    i += 1;
                }
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    out.push(Tok::Le);
                    i += 2;
                } else {
                    out.push(Tok::Lt);
                    i += 1;
                }
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    let ch = src[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                    if ch == '"' {
                        closed = true;
                        break;
                    }
                    if ch == '\\' {
                        if i >= bytes.len() {
                            return Err(WasmError::Parse(format!(
                                "unterminated string escape starting at {start}"
                            )));
                        }
                        let esc = src[i..].chars().next().unwrap();
                        i += esc.len_utf8();
                        match esc {
                            '"' => s.push('"'),
                            '\\' => s.push('\\'),
                            'n' => s.push('\n'),
                            'r' => s.push('\r'),
                            't' => s.push('\t'),
                            // Any other escape keeps its backslash, matching the core
                            // parser (`src/parse.rs`): regex-style strings such as
                            // `"\d+"` must mean what they say, not become `"d+"`.
                            other => {
                                s.push('\\');
                                s.push(other);
                            }
                        }
                    } else {
                        s.push(ch);
                    }
                }
                if !closed {
                    return Err(WasmError::Parse(format!(
                        "unterminated string literal starting at {start}"
                    )));
                }
                out.push(Tok::Str(s));
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                if b == b'-' {
                    i += 1;
                    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
                        return Err(WasmError::Parse(format!(
                            "expected digits after `-` at byte offset {start}"
                        )));
                    }
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let mut is_float = false;
                if i < bytes.len()
                    && bytes[i] == b'.'
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()
                {
                    is_float = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_str = &src[start..i];
                if is_float {
                    let f = num_str
                        .parse::<f64>()
                        .map_err(|e| WasmError::Parse(format!("invalid float `{num_str}`: {e}")))?;
                    out.push(Tok::Float(f));
                } else {
                    let n = num_str.parse::<i64>().map_err(|e| {
                        WasmError::Parse(format!("invalid integer `{num_str}`: {e}"))
                    })?;
                    out.push(Tok::Int(n));
                }
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
                out.push(Tok::Ident(src[start..i].to_string()));
            }
            _ => {
                return Err(WasmError::Parse(format!(
                    "unexpected character `{}` at byte offset {i}",
                    src[i..].chars().next().unwrap_or('?')
                )));
            }
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn new(toks: Vec<Tok>) -> Self {
        Self { toks, pos: 0 }
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn eat_ident(&mut self, expected: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Ident(s)) if s == expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_ident(&mut self, ctx: &str) -> Result<String, WasmError> {
        match self.next() {
            Some(Tok::Ident(s)) => Ok(s),
            other => Err(WasmError::Parse(format!(
                "expected identifier for {ctx}, got {other:?}"
            ))),
        }
    }

    fn expect_tok(&mut self, expected: &Tok, ctx: &str) -> Result<(), WasmError> {
        match self.next() {
            Some(ref t) if t == expected => Ok(()),
            other => Err(WasmError::Parse(format!(
                "expected {expected:?} in {ctx}, got {other:?}"
            ))),
        }
    }

    fn parse_program(&mut self) -> Result<Vec<StmtAst>, WasmError> {
        let mut stmts = Vec::new();
        while self.peek() == Some(&Tok::Semi) {
            self.pos += 1;
        }
        if self.peek().is_none() {
            return Err(WasmError::Parse("empty query input".to_string()));
        }
        while self.peek().is_some() {
            stmts.push(self.parse_stmt()?);
            while self.peek() == Some(&Tok::Semi) {
                self.pos += 1;
            }
        }
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<StmtAst, WasmError> {
        if self.eat_ident("col") {
            let name = self.expect_ident("collection name")?;
            self.expect_tok(&Tok::LBrace, "col declaration")?;
            let mut fields = Vec::new();
            while self.peek() != Some(&Tok::RBrace) {
                let fname = self.expect_ident("field name")?;
                self.expect_tok(&Tok::Colon, "field declaration")?;
                let tname = self.expect_ident("field type")?;
                let col_ty = ColType::from_name(&tname).ok_or_else(|| {
                    WasmError::Check(format!("unknown column type `{tname}` for field `{fname}`"))
                })?;
                fields.push((fname, col_ty));
                if self.peek() == Some(&Tok::Comma) {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.expect_tok(&Tok::RBrace, "col declaration")?;
            if fields.is_empty() {
                return Err(WasmError::Parse(
                    "collection declaration must contain at least one field".to_string(),
                ));
            }
            return Ok(StmtAst::CreateCol { name, fields });
        }

        if self.eat_ident("insert") {
            let collection = self.expect_ident("target collection")?;
            let mut records = Vec::new();
            if self.peek() == Some(&Tok::LBracket) {
                self.pos += 1;
                while self.peek() != Some(&Tok::RBracket) {
                    records.push(self.parse_record()?);
                    if self.peek() == Some(&Tok::Comma) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.expect_tok(&Tok::RBracket, "insert list")?;
                if records.is_empty() {
                    return Err(WasmError::Parse(
                        "empty insert record list `[]` is not allowed".to_string(),
                    ));
                }
            } else {
                records.push(self.parse_record()?);
            }
            return Ok(StmtAst::Insert {
                collection,
                records,
            });
        }

        if self.eat_ident("update") {
            let collection = self.expect_ident("target collection")?;
            self.expect_tok(&Tok::LBracket, "update predicate")?;
            let pred = self.parse_pred()?;
            self.expect_tok(&Tok::RBracket, "update predicate")?;
            let cas = self.parse_optional_cas()?;
            let patch = self.parse_record()?;
            return Ok(StmtAst::Update {
                collection,
                pred,
                cas,
                patch,
            });
        }

        if self.eat_ident("delete") {
            let collection = self.expect_ident("target collection")?;
            self.expect_tok(&Tok::LBracket, "delete predicate")?;
            let pred = self.parse_pred()?;
            self.expect_tok(&Tok::RBracket, "delete predicate")?;
            let cas = self.parse_optional_cas()?;
            return Ok(StmtAst::Delete {
                collection,
                pred,
                cas,
            });
        }

        let explain = self.eat_ident("explain");
        let collection = self.expect_ident("query source collection")?;
        let mut steps = Vec::new();
        while self.peek() == Some(&Tok::Pipe) {
            self.pos += 1;
            steps.push(self.parse_step()?);
        }
        Ok(StmtAst::Query(QueryAst {
            explain,
            collection,
            steps,
        }))
    }

    fn parse_optional_cas(&mut self) -> Result<CasClause, WasmError> {
        if !self.eat_ident("cas") {
            return Ok(CasClause::None);
        }
        if self.eat_ident("each") {
            return Ok(CasClause::Each);
        }
        match self.next() {
            Some(Tok::Str(v)) => Ok(CasClause::Version(v)),
            other => Err(WasmError::Parse(format!(
                "expected `each` or version string after `cas`, got {other:?}"
            ))),
        }
    }

    fn parse_record(&mut self) -> Result<Vec<(String, WasmVal)>, WasmError> {
        self.expect_tok(&Tok::LBrace, "record literal")?;
        let mut out = Vec::new();
        while self.peek() != Some(&Tok::RBrace) {
            let k = self.expect_ident("record field")?;
            self.expect_tok(&Tok::Colon, "record field")?;
            let v = self.parse_val()?;
            out.push((k, v));
            if self.peek() == Some(&Tok::Comma) {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.expect_tok(&Tok::RBrace, "record literal")?;
        Ok(out)
    }

    fn parse_val(&mut self) -> Result<WasmVal, WasmError> {
        match self.next() {
            Some(Tok::Str(s)) => Ok(WasmVal::Text(s)),
            Some(Tok::Int(n)) => Ok(WasmVal::Int(n)),
            Some(Tok::Float(x)) => Ok(WasmVal::Float(x)),
            Some(Tok::Ident(ref s)) if s == "true" => Ok(WasmVal::Bool(true)),
            Some(Tok::Ident(ref s)) if s == "false" => Ok(WasmVal::Bool(false)),
            Some(Tok::Ident(ref s)) if s == "null" => Ok(WasmVal::Null),
            other => Err(WasmError::Parse(format!(
                "expected literal value, got {other:?}"
            ))),
        }
    }

    fn parse_step(&mut self) -> Result<PipeStep, WasmError> {
        if self.peek() == Some(&Tok::LBrace) {
            return Ok(PipeStep::Project(self.parse_brace_field_list()?));
        }
        if self.eat_ident("pick") {
            let mut cols = vec![self.expect_ident("pick column")?];
            while self.peek() == Some(&Tok::Comma) {
                self.pos += 1;
                cols.push(self.expect_ident("pick column")?);
            }
            return Ok(PipeStep::Project(cols));
        }
        if self.eat_ident("without") {
            let cols = if self.peek() == Some(&Tok::LBrace) {
                self.parse_brace_field_list()?
            } else {
                let mut list = vec![self.expect_ident("without column")?];
                while self.peek() == Some(&Tok::Comma) {
                    self.pos += 1;
                    list.push(self.expect_ident("without column")?);
                }
                list
            };
            return Ok(PipeStep::Without(cols));
        }
        if self.eat_ident("sort") {
            let field = self.expect_ident("sort field")?;
            let desc = if self.eat_ident("desc") {
                true
            } else {
                let _ = self.eat_ident("asc");
                false
            };
            return Ok(PipeStep::Sort { field, desc });
        }
        if self.eat_ident("skip") || self.eat_ident("offset") {
            let n = self.parse_nonneg_usize("skip")?;
            return Ok(PipeStep::Skip(n));
        }
        if self.eat_ident("take") {
            let n = self.parse_nonneg_usize("take")?;
            return Ok(PipeStep::Take(n));
        }
        if self.eat_ident("count") {
            let by = if self.eat_ident("by") {
                Some(self.expect_ident("group by field")?)
            } else {
                None
            };
            return Ok(PipeStep::Agg {
                kind: AggKind::Count,
                field: None,
                by,
            });
        }
        for (kw, kind) in [
            ("sum", AggKind::Sum),
            ("avg", AggKind::Avg),
            ("min", AggKind::Min),
            ("max", AggKind::Max),
        ] {
            if self.eat_ident(kw) {
                let field = self.expect_ident("aggregate target field")?;
                let by = if self.eat_ident("by") {
                    Some(self.expect_ident("group by field")?)
                } else {
                    None
                };
                return Ok(PipeStep::Agg {
                    kind,
                    field: Some(field),
                    by,
                });
            }
        }
        let _ = self.eat_ident("where");
        Ok(PipeStep::Filter(self.parse_pred()?))
    }

    fn parse_brace_field_list(&mut self) -> Result<Vec<String>, WasmError> {
        self.expect_tok(&Tok::LBrace, "projection list")?;
        let mut cols = Vec::new();
        while self.peek() != Some(&Tok::RBrace) {
            cols.push(self.expect_ident("projected field")?);
            if self.peek() == Some(&Tok::Comma) {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.expect_tok(&Tok::RBrace, "projection list")?;
        if cols.is_empty() {
            return Err(WasmError::Parse(
                "projection field list `{}` cannot be empty".to_string(),
            ));
        }
        Ok(cols)
    }

    fn parse_nonneg_usize(&mut self, ctx: &str) -> Result<usize, WasmError> {
        match self.next() {
            Some(Tok::Int(n)) if n >= 0 => Ok(n as usize),
            other => Err(WasmError::Parse(format!(
                "expected non-negative integer for `{ctx}`, got {other:?}"
            ))),
        }
    }

    fn parse_pred(&mut self) -> Result<Pred, WasmError> {
        let mut lhs = self.parse_and_pred()?;
        while self.eat_ident("or") {
            let rhs = self.parse_and_pred()?;
            lhs = Pred::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and_pred(&mut self) -> Result<Pred, WasmError> {
        let mut lhs = self.parse_unary_pred()?;
        while self.eat_ident("and") {
            let rhs = self.parse_unary_pred()?;
            lhs = Pred::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary_pred(&mut self) -> Result<Pred, WasmError> {
        if self.eat_ident("not") {
            if self.peek() == Some(&Tok::LParen) {
                self.pos += 1;
                let inner = self.parse_pred()?;
                self.expect_tok(&Tok::RParen, "not (...)")?;
                return Ok(Pred::Not(Box::new(inner)));
            }
            let inner = self.parse_unary_pred()?;
            return Ok(Pred::Not(Box::new(inner)));
        }
        if self.peek() == Some(&Tok::LParen) {
            self.pos += 1;
            let inner = self.parse_pred()?;
            self.expect_tok(&Tok::RParen, "parenthesized predicate")?;
            return Ok(inner);
        }
        let field = self.expect_ident("predicate field")?;
        if self.eat_ident("is") {
            let negated = self.eat_ident("not");
            if !self.eat_ident("null") {
                return Err(WasmError::Parse(
                    "expected `null` after `is [not]`".to_string(),
                ));
            }
            return Ok(Pred::IsNull { field, negated });
        }
        let op = match self.next() {
            Some(Tok::EqEq) => CmpOp::Eq,
            Some(Tok::BangEq) => CmpOp::Ne,
            Some(Tok::Gt) => CmpOp::Gt,
            Some(Tok::Ge) => CmpOp::Ge,
            Some(Tok::Lt) => CmpOp::Lt,
            Some(Tok::Le) => CmpOp::Le,
            Some(Tok::Tilde) => CmpOp::Contains,
            Some(Tok::Ident(ref s)) if s == "has" => CmpOp::Has,
            Some(Tok::Ident(ref s)) if s == "has_ci" => CmpOp::HasCi,
            other => {
                return Err(WasmError::Parse(format!(
                    "expected comparison operator after `{field}`, got {other:?}"
                )));
            }
        };
        let val = self.parse_val()?;
        Ok(Pred::Cmp { field, op, val })
    }
}

pub fn parse_program(src: &str) -> Result<Vec<StmtAst>, WasmError> {
    let toks = tokenize(src)?;
    let mut parser = Parser::new(toks);
    let stmts = parser.parse_program()?;
    if parser.peek().is_some() {
        return Err(WasmError::Parse("unexpected trailing tokens".to_string()));
    }
    Ok(stmts)
}

/// Parse and canonically format a single or multi-statement Lin query/program.
pub fn format_query(src: &str) -> Result<String, WasmError> {
    let stmts = parse_program(src)?;
    let formatted: Vec<String> = stmts.iter().map(StmtAst::format_canonical).collect();
    Ok(formatted.join("; "))
}

// ---------------------------------------------------------------------------
// Static Schema Checker & Logical Planner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ColSchema {
    fields: BTreeMap<String, ColType>,
}

fn default_catalog() -> BTreeMap<String, ColSchema> {
    let mut cat = BTreeMap::new();

    let mut docs = BTreeMap::new();
    docs.insert("id".into(), ColType::Id);
    docs.insert("uri".into(), ColType::Uri);
    docs.insert("title".into(), ColType::Text);
    docs.insert("body".into(), ColType::Text);
    docs.insert("hash".into(), ColType::Text);
    docs.insert("wing".into(), ColType::Text);
    docs.insert("room".into(), ColType::Text);
    docs.insert("layer".into(), ColType::Text);
    docs.insert("ts".into(), ColType::Time);
    cat.insert("docs".into(), ColSchema { fields: docs });

    let mut users = BTreeMap::new();
    users.insert("id".into(), ColType::Id);
    users.insert("email".into(), ColType::Text);
    users.insert("name".into(), ColType::Text);
    users.insert("tier".into(), ColType::Text);
    cat.insert("users".into(), ColSchema { fields: users });

    let mut orders = BTreeMap::new();
    orders.insert("id".into(), ColType::Id);
    orders.insert("user_id".into(), ColType::Id);
    orders.insert("total".into(), ColType::F64);
    orders.insert("status".into(), ColType::Text);
    orders.insert("ts".into(), ColType::Time);
    cat.insert("orders".into(), ColSchema { fields: orders });

    cat
}

fn check_val_compat(field: &str, col_ty: ColType, val: &WasmVal) -> Result<(), WasmError> {
    let ok = match (col_ty, val) {
        (_, WasmVal::Null) => true,
        (ColType::Text | ColType::Id | ColType::Uri, WasmVal::Text(_)) => true,
        (ColType::Bool, WasmVal::Bool(_)) => true,
        (ColType::I64 | ColType::Time, WasmVal::Int(_)) => true,
        (ColType::F64, WasmVal::Int(_) | WasmVal::Float(_)) => true,
        _ => false,
    };
    if !ok {
        return Err(WasmError::Check(format!(
            "type mismatch on field `{field}`: expected {}, got {}",
            col_ty.as_str(),
            val.format_lit()
        )));
    }
    Ok(())
}

fn check_pred(pred: &Pred, fields: &BTreeMap<String, ColType>) -> Result<(), WasmError> {
    match pred {
        Pred::Cmp { field, op, val } => {
            let col_ty = fields
                .get(field)
                .copied()
                .ok_or_else(|| WasmError::Check(format!("unknown field `{field}` in predicate")))?;
            match op {
                CmpOp::Has | CmpOp::HasCi | CmpOp::Contains => {
                    if !col_ty.is_textish() || !matches!(val, WasmVal::Text(_)) {
                        return Err(WasmError::Check(format!(
                            "text operator `{}` requires text field and string literal on `{field}`",
                            op.as_str()
                        )));
                    }
                }
                CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le => {
                    let valid_numeric =
                        col_ty.is_numeric() && matches!(val, WasmVal::Int(_) | WasmVal::Float(_));
                    let valid_text = col_ty.is_textish() && matches!(val, WasmVal::Text(_));
                    if !(valid_numeric || valid_text) {
                        return Err(WasmError::Check(format!(
                            "ordered comparison `{}` on `{field}` requires compatible numeric or text field and literal",
                            op.as_str()
                        )));
                    }
                }
                CmpOp::Eq | CmpOp::Ne => {
                    if !matches!(val, WasmVal::Null) {
                        check_val_compat(field, col_ty, val)?;
                    }
                }
            }
            Ok(())
        }
        Pred::IsNull { field, .. } => {
            if !fields.contains_key(field) {
                return Err(WasmError::Check(format!(
                    "unknown field `{field}` in null check"
                )));
            }
            Ok(())
        }
        Pred::And(a, b) | Pred::Or(a, b) => {
            check_pred(a, fields)?;
            check_pred(b, fields)
        }
        Pred::Not(inner) => check_pred(inner, fields),
    }
}

fn format_logical_plan(q: &QueryAst) -> String {
    let mut parts = vec![format!("Scan col={}", q.collection)];
    let mut has_take = false;
    let mut has_agg = false;
    for step in &q.steps {
        match step {
            PipeStep::Filter(p) => parts.push(format!("Filter pred=({})", p.format_canonical())),
            PipeStep::Project(cols) => parts.push(format!("Project fields=[{}]", cols.join(","))),
            PipeStep::Without(cols) => parts.push(format!("Without fields=[{}]", cols.join(","))),
            PipeStep::Sort { field, desc } => parts.push(format!(
                "Sort field={field} dir={}",
                if *desc { "desc" } else { "asc" }
            )),
            PipeStep::Skip(n) => parts.push(format!("Skip n={n}")),
            PipeStep::Take(n) => {
                has_take = true;
                parts.push(format!("Take n={n}"));
            }
            PipeStep::Agg { kind, field, by } => {
                has_agg = true;
                parts.push(format!(
                    "Aggregate op={} field={} by={}",
                    kind.as_str(),
                    field.as_deref().unwrap_or("*"),
                    by.as_deref().unwrap_or("-")
                ));
            }
        }
    }
    if !has_take && !has_agg {
        parts.push(format!("Take n={DEFAULT_TAKE_LIMIT}"));
    }
    parts.join(" | ")
}

// ---------------------------------------------------------------------------
// In-Memory Execution Engine (`WasmDb`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct EvalEnvelope {
    pub ok: bool,
    pub r#gen: u64,
    pub affected: usize,
    pub rows: Vec<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WasmDb {
    catalog: BTreeMap<String, ColSchema>,
    tables: BTreeMap<String, Vec<WasmRow>>,
    row_versions: BTreeMap<(String, String), (u64, String)>,
    r#gen: u64,
    next_id: u64,
}

impl Default for WasmDb {
    fn default() -> Self {
        Self::new()
    }
}

fn wasm_body_hash(body: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in body.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("h:{h:016x}")
}

impl WasmDb {
    pub fn new() -> Self {
        let catalog = default_catalog();
        let mut tables = BTreeMap::new();
        for name in catalog.keys() {
            tables.insert(name.clone(), Vec::new());
        }
        Self {
            catalog,
            tables,
            row_versions: BTreeMap::new(),
            r#gen: 0,
            next_id: 1,
        }
    }

    pub fn eval(&mut self, src: &str) -> Result<EvalEnvelope, WasmError> {
        let stmts = parse_program(src)?;
        if stmts.iter().all(|s| matches!(s, StmtAst::Query(_))) {
            let mut last_rows: Vec<WasmRow> = Vec::new();
            let mut last_explain: Option<String> = None;
            for stmt in &stmts {
                let StmtAst::Query(q) = stmt else {
                    unreachable!();
                };
                self.validate_and_run_query(q, &mut last_rows, &mut last_explain)?;
            }
            let json_rows = last_rows
                .iter()
                .map(|r| {
                    let mut map = JsonMap::with_capacity(r.len());
                    for (k, v) in r {
                        map.insert(k.clone(), v.to_json());
                    }
                    JsonValue::Object(map)
                })
                .collect();
            return Ok(EvalEnvelope {
                ok: true,
                r#gen: self.r#gen,
                affected: 0,
                rows: json_rows,
                explain: last_explain,
            });
        }
        let mut staged = self.clone();
        let mut total_affected = 0usize;
        let mut last_rows: Vec<WasmRow> = Vec::new();
        let mut last_explain: Option<String> = None;
        let mut mutated = false;
        let mut written_ids: BTreeSet<(String, String)> = BTreeSet::new();

        for stmt in &stmts {
            match stmt {
                StmtAst::CreateCol { name, fields } => {
                    if staged.catalog.contains_key(name) {
                        return Err(WasmError::Check(format!(
                            "collection `{name}` already exists in catalog"
                        )));
                    }
                    let mut fmap = BTreeMap::new();
                    fmap.insert("id".to_string(), ColType::Id);
                    for (fname, fty) in fields {
                        fmap.insert(fname.clone(), *fty);
                    }
                    staged
                        .catalog
                        .insert(name.clone(), ColSchema { fields: fmap });
                    staged.tables.insert(name.clone(), Vec::new());
                    mutated = true;
                    last_rows.clear();
                    last_explain = None;
                }
                StmtAst::Insert {
                    collection,
                    records,
                } => {
                    let schema = staged.catalog.get(collection).cloned().ok_or_else(|| {
                        WasmError::Check(format!("unknown collection `{collection}`"))
                    })?;
                    let mut built = Vec::with_capacity(records.len());
                    for rec in records {
                        let mut row = WasmRow::new();
                        for (k, v) in rec {
                            let col_ty = schema.fields.get(k).copied().ok_or_else(|| {
                                WasmError::Check(format!(
                                    "unknown field `{k}` in collection `{collection}`"
                                ))
                            })?;
                            check_val_compat(k, col_ty, v)?;
                            let coerced = if col_ty == ColType::F64
                                && let WasmVal::Int(n) = v
                            {
                                WasmVal::Float(*n as f64)
                            } else {
                                v.clone()
                            };
                            row.insert(k.clone(), coerced);
                        }
                        let row_id = match row.get("id") {
                            Some(WasmVal::Text(id)) => id.clone(),
                            _ => {
                                let id_val = format!("w{:08x}", staged.next_id);
                                staged.next_id += 1;
                                row.insert("id".to_string(), WasmVal::Text(id_val.clone()));
                                id_val
                            }
                        };
                        if schema.fields.contains_key("hash")
                            && !row.contains_key("hash")
                            && let Some(WasmVal::Text(body)) = row.get("body")
                        {
                            row.insert("hash".to_string(), WasmVal::Text(wasm_body_hash(body)));
                        }
                        let cas_tok = match row.get("hash") {
                            Some(WasmVal::Text(h)) => h.clone(),
                            _ => "v1".to_string(),
                        };
                        staged
                            .row_versions
                            .insert((collection.clone(), row_id), (1, cas_tok));
                        built.push(row);
                    }
                    let n = built.len();
                    staged
                        .tables
                        .entry(collection.clone())
                        .or_default()
                        .extend(built);
                    total_affected += n;
                    mutated = true;
                    last_rows.clear();
                    last_explain = None;
                }
                StmtAst::Update {
                    collection,
                    pred,
                    cas,
                    patch,
                } => {
                    if *cas == CasClause::None {
                        return Err(WasmError::Check(
                            "update requires `cas` or `cas each`".to_string(),
                        ));
                    }
                    let schema = staged.catalog.get(collection).cloned().ok_or_else(|| {
                        WasmError::Check(format!("unknown collection `{collection}`"))
                    })?;
                    check_pred(pred, &schema.fields)?;
                    for (k, v) in patch {
                        let col_ty = schema.fields.get(k).copied().ok_or_else(|| {
                            WasmError::Check(format!(
                                "unknown field `{k}` in collection `{collection}`"
                            ))
                        })?;
                        check_val_compat(k, col_ty, v)?;
                    }
                    let patch_has_hash = patch.iter().any(|(k, _)| k == "hash");
                    let rows = staged.tables.get_mut(collection).unwrap();
                    let mut n = 0usize;
                    for row in rows.iter_mut() {
                        if eval_pred(pred, row) {
                            let row_id = match row.get("id") {
                                Some(WasmVal::Text(id)) => id.clone(),
                                _ => String::new(),
                            };
                            let current_tok = match row.get("hash") {
                                Some(WasmVal::Text(h)) => h.clone(),
                                _ => staged
                                    .row_versions
                                    .get(&(collection.clone(), row_id.clone()))
                                    .map(|(_, tok)| tok.clone())
                                    .unwrap_or_default(),
                            };
                            match cas {
                                CasClause::None => unreachable!(),
                                CasClause::Each => {
                                    if !row_id.is_empty()
                                        && !written_ids.insert((collection.clone(), row_id.clone()))
                                    {
                                        return Err(WasmError::Runtime(format!(
                                            "cas mismatch: row {row_id} changed mid-pack"
                                        )));
                                    }
                                }
                                CasClause::Version(expected) => {
                                    if current_tok != *expected {
                                        return Err(WasmError::Runtime(format!(
                                            "cas mismatch: expected {expected:?}, found {current_tok:?}"
                                        )));
                                    }
                                }
                            }
                            for (k, v) in patch {
                                let col_ty = schema.fields.get(k).copied();
                                let coerced = if col_ty == Some(ColType::F64)
                                    && let WasmVal::Int(iv) = v
                                {
                                    WasmVal::Float(*iv as f64)
                                } else {
                                    v.clone()
                                };
                                row.insert(k.clone(), coerced);
                            }
                            if !row_id.is_empty() {
                                let next_ver = staged
                                    .row_versions
                                    .get(&(collection.clone(), row_id.clone()))
                                    .map_or(2, |(v, _)| v + 1);
                                if schema.fields.contains_key("hash")
                                    && !patch_has_hash
                                    && let Some(WasmVal::Text(body)) = row.get("body")
                                {
                                    row.insert(
                                        "hash".to_string(),
                                        WasmVal::Text(wasm_body_hash(body)),
                                    );
                                }
                                let next_tok = match row.get("hash") {
                                    Some(WasmVal::Text(h)) => h.clone(),
                                    _ => format!("v{next_ver}"),
                                };
                                staged
                                    .row_versions
                                    .insert((collection.clone(), row_id), (next_ver, next_tok));
                            }
                            n += 1;
                        }
                    }
                    if n == 0 {
                        return Err(WasmError::Runtime("update: no matching row".to_string()));
                    }
                    total_affected += n;
                    mutated = true;
                    last_rows.clear();
                    last_explain = None;
                }
                StmtAst::Delete {
                    collection,
                    pred,
                    cas,
                } => {
                    if *cas == CasClause::None {
                        return Err(WasmError::Check(
                            "delete requires `cas` or `cas each`".to_string(),
                        ));
                    }
                    let schema = staged.catalog.get(collection).cloned().ok_or_else(|| {
                        WasmError::Check(format!("unknown collection `{collection}`"))
                    })?;
                    check_pred(pred, &schema.fields)?;
                    let rows = staged.tables.get_mut(collection).unwrap();
                    let mut to_remove_ids: Vec<String> = Vec::new();
                    for row in rows.iter() {
                        if eval_pred(pred, row) {
                            let row_id = match row.get("id") {
                                Some(WasmVal::Text(id)) => id.clone(),
                                _ => String::new(),
                            };
                            let current_tok = match row.get("hash") {
                                Some(WasmVal::Text(h)) => h.clone(),
                                _ => staged
                                    .row_versions
                                    .get(&(collection.clone(), row_id.clone()))
                                    .map(|(_, tok)| tok.clone())
                                    .unwrap_or_default(),
                            };
                            match cas {
                                CasClause::None => unreachable!(),
                                CasClause::Each => {
                                    if !row_id.is_empty()
                                        && !written_ids.insert((collection.clone(), row_id.clone()))
                                    {
                                        return Err(WasmError::Runtime(format!(
                                            "cas mismatch: row {row_id} changed mid-pack"
                                        )));
                                    }
                                }
                                CasClause::Version(expected) => {
                                    if current_tok != *expected {
                                        return Err(WasmError::Runtime(format!(
                                            "cas mismatch: expected {expected:?}, found {current_tok:?}"
                                        )));
                                    }
                                }
                            }
                            if !row_id.is_empty() {
                                to_remove_ids.push(row_id);
                            }
                        }
                    }
                    let before = rows.len();
                    rows.retain(|r| !eval_pred(pred, r));
                    let removed = before - rows.len();
                    if removed == 0 {
                        return Err(WasmError::Runtime("delete: no matching row".to_string()));
                    }
                    for id in to_remove_ids {
                        staged.row_versions.remove(&(collection.clone(), id));
                    }
                    total_affected += removed;
                    mutated = true;
                    last_rows.clear();
                    last_explain = None;
                }
                StmtAst::Query(q) => {
                    staged.validate_and_run_query(q, &mut last_rows, &mut last_explain)?;
                }
            }
        }

        if mutated {
            staged.r#gen += 1;
        }
        let gen_after = staged.r#gen;
        *self = staged;

        let json_rows = last_rows
            .iter()
            .map(|r| {
                let mut map = JsonMap::with_capacity(r.len());
                for (k, v) in r {
                    map.insert(k.clone(), v.to_json());
                }
                JsonValue::Object(map)
            })
            .collect();

        Ok(EvalEnvelope {
            ok: true,
            r#gen: gen_after,
            affected: total_affected,
            rows: json_rows,
            explain: last_explain,
        })
    }

    fn validate_and_run_query(
        &self,
        q: &QueryAst,
        last_rows: &mut Vec<WasmRow>,
        last_explain: &mut Option<String>,
    ) -> Result<(), WasmError> {
        let schema =
            self.catalog.get(&q.collection).cloned().ok_or_else(|| {
                WasmError::Check(format!("unknown collection `{}`", q.collection))
            })?;
        let mut scope_fields = schema.fields.clone();
        for step in &q.steps {
            match step {
                PipeStep::Filter(p) => check_pred(p, &scope_fields)?,
                PipeStep::Project(cols) => {
                    let mut next_scope = BTreeMap::new();
                    for c in cols {
                        let ty = scope_fields.get(c).copied().ok_or_else(|| {
                            WasmError::Check(format!("unknown projected field `{c}`"))
                        })?;
                        next_scope.insert(c.clone(), ty);
                    }
                    scope_fields = next_scope;
                }
                PipeStep::Without(cols) => {
                    for c in cols {
                        scope_fields.remove(c);
                    }
                }
                PipeStep::Sort { field, .. } => {
                    if !scope_fields.contains_key(field) {
                        return Err(WasmError::Check(format!("unknown sort field `{field}`")));
                    }
                }
                PipeStep::Skip(_) | PipeStep::Take(_) => {}
                PipeStep::Agg { kind, field, by } => {
                    if let Some(f) = field {
                        let ty = scope_fields.get(f).copied().ok_or_else(|| {
                            WasmError::Check(format!("unknown aggregate field `{f}`"))
                        })?;
                        if matches!(kind, AggKind::Sum | AggKind::Avg) && !ty.is_numeric() {
                            return Err(WasmError::Check(format!(
                                "`{}` requires numeric field, got `{f}` ({})",
                                kind.as_str(),
                                ty.as_str()
                            )));
                        }
                    }
                    let mut next_scope = BTreeMap::new();
                    if let Some(b) = by {
                        let bty = scope_fields.get(b).copied().ok_or_else(|| {
                            WasmError::Check(format!("unknown group-by field `{b}`"))
                        })?;
                        next_scope.insert(b.clone(), bty);
                    }
                    let out_ty = match kind {
                        AggKind::Count => ColType::I64,
                        AggKind::Avg => ColType::F64,
                        AggKind::Sum | AggKind::Min | AggKind::Max => field
                            .as_ref()
                            .and_then(|f| scope_fields.get(f).copied())
                            .unwrap_or(ColType::F64),
                    };
                    next_scope.insert(kind.as_str().to_string(), out_ty);
                    scope_fields = next_scope;
                }
            }
        }

        if q.explain {
            last_rows.clear();
            *last_explain = Some(format_logical_plan(q));
        } else {
            *last_explain = None;
            *last_rows = eval_query(q, self.tables.get(&q.collection).unwrap())?;
        }
        Ok(())
    }
}

fn eval_pred(pred: &Pred, row: &WasmRow) -> bool {
    match pred {
        Pred::IsNull { field, negated } => {
            let is_null = matches!(row.get(field), None | Some(WasmVal::Null));
            if *negated { !is_null } else { is_null }
        }
        Pred::And(a, b) => eval_pred(a, row) && eval_pred(b, row),
        Pred::Or(a, b) => eval_pred(a, row) || eval_pred(b, row),
        Pred::Not(inner) => !eval_pred(inner, row),
        Pred::Cmp { field, op, val } => {
            let cell = row.get(field).unwrap_or(&WasmVal::Null);
            match op {
                CmpOp::Eq => cmp_vals(cell, val) == Some(Ordering::Equal),
                CmpOp::Ne => cmp_vals(cell, val) != Some(Ordering::Equal),
                CmpOp::Gt => cmp_vals(cell, val) == Some(Ordering::Greater),
                CmpOp::Ge => matches!(
                    cmp_vals(cell, val),
                    Some(Ordering::Greater | Ordering::Equal)
                ),
                CmpOp::Lt => cmp_vals(cell, val) == Some(Ordering::Less),
                CmpOp::Le => {
                    matches!(cmp_vals(cell, val), Some(Ordering::Less | Ordering::Equal))
                }
                CmpOp::Contains => match (cell, val) {
                    (WasmVal::Text(hay), WasmVal::Text(needle)) => hay.contains(needle.as_str()),
                    _ => false,
                },
                CmpOp::Has => match (cell, val) {
                    (WasmVal::Text(hay), WasmVal::Text(word)) => hay
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|tok| tok == word),
                    _ => false,
                },
                CmpOp::HasCi => match (cell, val) {
                    (WasmVal::Text(hay), WasmVal::Text(word)) => hay
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|tok| tok.eq_ignore_ascii_case(word)),
                    _ => false,
                },
            }
        }
    }
}

fn eval_query(q: &QueryAst, source_rows: &[WasmRow]) -> Result<Vec<WasmRow>, WasmError> {
    let mut rows: Vec<WasmRow> = source_rows.to_vec();
    let mut explicit_take_or_agg = false;

    for step in &q.steps {
        match step {
            PipeStep::Filter(pred) => {
                rows.retain(|r| eval_pred(pred, r));
            }
            PipeStep::Project(cols) => {
                rows = rows
                    .into_iter()
                    .map(|mut r| {
                        let mut out = WasmRow::new();
                        for c in cols {
                            out.insert(c.clone(), r.remove(c).unwrap_or(WasmVal::Null));
                        }
                        out
                    })
                    .collect();
            }
            PipeStep::Without(cols) => {
                for r in &mut rows {
                    for c in cols {
                        r.remove(c);
                    }
                }
            }
            PipeStep::Sort { field, desc } => {
                rows.sort_by(|a, b| {
                    let va = a.get(field).unwrap_or(&WasmVal::Null);
                    let vb = b.get(field).unwrap_or(&WasmVal::Null);
                    let ord = sort_cmp_vals(va, vb);
                    if *desc { ord.reverse() } else { ord }
                });
            }
            PipeStep::Skip(n) => {
                if *n >= rows.len() {
                    rows.clear();
                } else {
                    rows.drain(..*n);
                }
            }
            PipeStep::Take(n) => {
                explicit_take_or_agg = true;
                rows.truncate(*n);
            }
            PipeStep::Agg { kind, field, by } => {
                explicit_take_or_agg = true;
                rows = eval_agg(&rows, *kind, field.as_deref(), by.as_deref())?;
            }
        }
    }

    if !explicit_take_or_agg && rows.len() > DEFAULT_TAKE_LIMIT {
        rows.truncate(DEFAULT_TAKE_LIMIT);
    }
    Ok(rows)
}

fn eval_agg(
    rows: &[WasmRow],
    kind: AggKind,
    field: Option<&str>,
    by: Option<&str>,
) -> Result<Vec<WasmRow>, WasmError> {
    if let Some(group_key) = by {
        let mut groups: BTreeMap<String, (WasmVal, Vec<&WasmRow>)> = BTreeMap::new();
        for r in rows {
            let kv = r.get(group_key).cloned().unwrap_or(WasmVal::Null);
            let map_key = kv.format_lit();
            groups
                .entry(map_key)
                .or_insert_with(|| (kv, Vec::new()))
                .1
                .push(r);
        }
        let mut out = Vec::with_capacity(groups.len());
        for (_, (kv, grp_rows)) in groups {
            let mut row = WasmRow::new();
            row.insert(group_key.to_string(), kv);
            row.insert(
                kind.as_str().to_string(),
                compute_group_agg(&grp_rows, kind, field),
            );
            out.push(row);
        }
        Ok(out)
    } else {
        let refs: Vec<&WasmRow> = rows.iter().collect();
        let mut row = WasmRow::new();
        row.insert(
            kind.as_str().to_string(),
            compute_group_agg(&refs, kind, field),
        );
        Ok(vec![row])
    }
}

fn compute_group_agg(rows: &[&WasmRow], kind: AggKind, field: Option<&str>) -> WasmVal {
    match kind {
        AggKind::Count => WasmVal::Int(rows.len() as i64),
        AggKind::Sum => {
            let fname = field.unwrap_or("");
            let mut all_int = true;
            let mut int_sum: i128 = 0;
            let mut float_sum: f64 = 0.0;
            let mut comp: f64 = 0.0;
            for r in rows {
                let x = match r.get(fname) {
                    Some(WasmVal::Int(n)) => {
                        int_sum = int_sum.saturating_add(i128::from(*n));
                        *n as f64
                    }
                    Some(WasmVal::Float(v)) => {
                        all_int = false;
                        *v
                    }
                    _ => continue,
                };
                let t = float_sum + x;
                if float_sum.abs() >= x.abs() {
                    comp += (float_sum - t) + x;
                } else {
                    comp += (x - t) + float_sum;
                }
                float_sum = t;
            }
            if all_int {
                match i64::try_from(int_sum) {
                    Ok(v) => WasmVal::Int(v),
                    Err(_) => WasmVal::Float(int_sum as f64),
                }
            } else {
                WasmVal::Float(float_sum + comp)
            }
        }
        AggKind::Avg => {
            let fname = field.unwrap_or("");
            let mut sum = 0.0f64;
            let mut n = 0usize;
            for r in rows {
                if let Some(v) = r.get(fname).and_then(WasmVal::as_f64) {
                    sum += v;
                    n += 1;
                }
            }
            if n == 0 {
                WasmVal::Null
            } else {
                WasmVal::Float(sum / (n as f64))
            }
        }
        AggKind::Min | AggKind::Max => {
            let fname = field.unwrap_or("");
            let mut best: Option<WasmVal> = None;
            for r in rows {
                if let Some(v) = r.get(fname) {
                    if matches!(v, WasmVal::Null) {
                        continue;
                    }
                    best = match best {
                        None => Some(v.clone()),
                        Some(cur) => {
                            let replace = match kind {
                                AggKind::Min => cmp_vals(v, &cur) == Some(Ordering::Less),
                                AggKind::Max => cmp_vals(v, &cur) == Some(Ordering::Greater),
                                _ => false,
                            };
                            if replace { Some(v.clone()) } else { Some(cur) }
                        }
                    };
                }
            }
            best.unwrap_or(WasmVal::Null)
        }
    }
}

// ---------------------------------------------------------------------------
// Linear-Memory Guest ABI State & Exports
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WasmGuestState {
    next_handle: u32,
    dbs: BTreeMap<u32, WasmDb>,
    last_err_code: i32,
    last_err_msg: String,
}

thread_local! {
    static GUEST_STATE: RefCell<WasmGuestState> = RefCell::new(WasmGuestState::default());
}

fn set_guest_ok() {
    GUEST_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.last_err_code = LIN_WASM_OK;
        st.last_err_msg.clear();
    });
}

fn set_guest_err(code: i32, msg: impl Into<String>) -> i32 {
    let m = msg.into();
    GUEST_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.last_err_code = code;
        st.last_err_msg = m;
    });
    code
}

fn alloc_guest_copy(bytes: &[u8]) -> Result<(*mut u8, usize), ()> {
    if bytes.is_empty() {
        return Ok((ptr::null_mut(), 0));
    }
    let ptr = lin_wasm_alloc(bytes.len());
    if ptr.is_null() {
        return Err(());
    }
    // SAFETY: `ptr` freshly allocated for `bytes.len()` bytes.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    }
    Ok((ptr, bytes.len()))
}

fn read_guest_utf8<'a>(ptr: *const u8, len: usize, arg_name: &'static str) -> Result<&'a str, i32> {
    if len == 0 {
        return Ok("");
    }
    if ptr.is_null() {
        return Err(set_guest_err(
            LIN_WASM_ERR_NULL_POINTER,
            format!("null pointer passed for non-empty `{arg_name}`"),
        ));
    }
    // SAFETY: Caller supplies a valid linear-memory slice `(ptr, len)`.
    let raw = unsafe { slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(raw).map_err(|_| {
        set_guest_err(
            LIN_WASM_ERR_INVALID_UTF8,
            format!("invalid UTF-8 bytes in `{arg_name}`"),
        )
    })
}

/// Allocate `len` bytes of 1-byte-aligned linear memory owned by the guest allocator.
/// Returns `NULL` (`0`) when `len == 0` or on allocation failure.
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_alloc(len: usize) -> *mut u8 {
    catch_unwind(|| {
        if len == 0 {
            return ptr::null_mut();
        }
        let Ok(layout) = Layout::from_size_align(len, 1) else {
            return ptr::null_mut();
        };
        // SAFETY: `len > 0` and alignment is 1.
        unsafe { alloc(layout) }
    })
    .unwrap_or(ptr::null_mut())
}

/// Release a buffer of length `len` previously allocated via [`lin_wasm_alloc`] or
/// returned by `lin_wasm_eval_json`, `lin_wasm_format_query`, or `lin_wasm_last_error`.
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_dealloc(ptr: *mut u8, len: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if ptr.is_null() || len == 0 {
            return;
        }
        if let Ok(layout) = Layout::from_size_align(len, 1) {
            // SAFETY: Matches `alloc(Layout::from_size_align(len, 1))` in `lin_wasm_alloc`.
            unsafe {
                dealloc(ptr, layout);
            }
        }
    }));
}

/// Create a fresh in-memory WASM database instance and return its non-zero handle ID (`1..`).
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_db_create() -> u32 {
    catch_unwind(|| {
        GUEST_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let mut cand = st.next_handle.wrapping_add(1).max(1);
            let mut attempts = 0u32;
            while st.dbs.contains_key(&cand) {
                if attempts == u32::MAX {
                    st.last_err_code = LIN_WASM_ERR_RUNTIME;
                    st.last_err_msg = "WASM database handle table exhausted".to_string();
                    return 0;
                }
                attempts += 1;
                cand = cand.wrapping_add(1).max(1);
            }
            st.next_handle = cand;
            st.dbs.insert(cand, WasmDb::new());
            st.last_err_code = LIN_WASM_OK;
            st.last_err_msg.clear();
            cand
        })
    })
    .unwrap_or(0)
}

/// Drop an existing in-memory WASM database handle.
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_db_drop(db_handle: u32) -> i32 {
    catch_unwind(|| {
        let removed = GUEST_STATE.with(|cell| cell.borrow_mut().dbs.remove(&db_handle).is_some());
        if removed {
            set_guest_ok();
            LIN_WASM_OK
        } else {
            set_guest_err(
                LIN_WASM_ERR_INVALID_HANDLE,
                format!("unknown or already-dropped WASM db handle `{db_handle}`"),
            )
        }
    })
    .unwrap_or_else(|_| set_guest_err(LIN_WASM_ERR_PANIC, "panic in lin_wasm_db_drop"))
}

/// Evaluate a UTF-8 Lin query/program against `db_handle` and write a UTF-8 JSON envelope
/// buffer into `(*out_ptr, *out_len)` (caller frees via [`lin_wasm_dealloc`]).
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_eval_json(
    db_handle: u32,
    query_ptr: *const u8,
    query_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if out_ptr.is_null() || out_len.is_null() || !out_ptr.is_aligned() || !out_len.is_aligned()
        {
            return set_guest_err(
                LIN_WASM_ERR_NULL_POINTER,
                "null or misaligned output pointer passed to `lin_wasm_eval_json`",
            );
        }
        unsafe {
            *out_ptr = ptr::null_mut();
            *out_len = 0;
        }
        let src = match read_guest_utf8(query_ptr, query_len, "query") {
            Ok(s) => s,
            Err(code) => return code,
        };
        let eval_res = GUEST_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            match st.dbs.get_mut(&db_handle) {
                Some(db) => Ok(db.eval(src)),
                None => Err(format!("invalid WASM db handle `{db_handle}`")),
            }
        });
        match eval_res {
            Err(msg) => set_guest_err(LIN_WASM_ERR_INVALID_HANDLE, msg),
            Ok(Err(err)) => set_guest_err(err.code(), err.to_string()),
            Ok(Ok(env)) => match serde_json::to_vec(&env) {
                Ok(bytes) => match alloc_guest_copy(&bytes) {
                    Ok((buf_ptr, buf_len)) => {
                        unsafe {
                            *out_ptr = buf_ptr;
                            *out_len = buf_len;
                        }
                        set_guest_ok();
                        LIN_WASM_OK
                    }
                    Err(()) => set_guest_err(
                        LIN_WASM_ERR_RUNTIME,
                        "guest linear memory allocation failed in `lin_wasm_eval_json`",
                    ),
                },
                Err(e) => set_guest_err(LIN_WASM_ERR_RUNTIME, format!("json encode failed: {e}")),
            },
        }
    }))
    .unwrap_or_else(|_| set_guest_err(LIN_WASM_ERR_PANIC, "panic in lin_wasm_eval_json"))
}

/// Parse and canonically format a UTF-8 Lin query/program into `(*out_ptr, *out_len)`.
/// Caller frees the returned buffer via [`lin_wasm_dealloc`].
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_format_query(
    query_ptr: *const u8,
    query_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if out_ptr.is_null() || out_len.is_null() || !out_ptr.is_aligned() || !out_len.is_aligned()
        {
            return set_guest_err(
                LIN_WASM_ERR_NULL_POINTER,
                "null or misaligned output pointer passed to `lin_wasm_format_query`",
            );
        }
        unsafe {
            *out_ptr = ptr::null_mut();
            *out_len = 0;
        }
        let src = match read_guest_utf8(query_ptr, query_len, "query") {
            Ok(s) => s,
            Err(code) => return code,
        };
        match format_query(src) {
            Ok(formatted) => match alloc_guest_copy(formatted.as_bytes()) {
                Ok((buf_ptr, buf_len)) => {
                    unsafe {
                        *out_ptr = buf_ptr;
                        *out_len = buf_len;
                    }
                    set_guest_ok();
                    LIN_WASM_OK
                }
                Err(()) => set_guest_err(
                    LIN_WASM_ERR_RUNTIME,
                    "guest linear memory allocation failed in `lin_wasm_format_query`",
                ),
            },
            Err(err) => set_guest_err(err.code(), err.to_string()),
        }
    }))
    .unwrap_or_else(|_| set_guest_err(LIN_WASM_ERR_PANIC, "panic in lin_wasm_format_query"))
}

/// Copy the last error message UTF-8 bytes into a newly allocated buffer `(*out_ptr, *out_len)`
/// and return the last error status code (`0` if the most recent operation succeeded).
#[unsafe(no_mangle)]
pub extern "C" fn lin_wasm_last_error(out_ptr: *mut *mut u8, out_len: *mut usize) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if out_ptr.is_null() || out_len.is_null() || !out_ptr.is_aligned() || !out_len.is_aligned()
        {
            return LIN_WASM_ERR_NULL_POINTER;
        }
        let (code, msg) = GUEST_STATE.with(|cell| {
            let st = cell.borrow();
            (st.last_err_code, st.last_err_msg.clone())
        });
        unsafe {
            *out_ptr = ptr::null_mut();
            *out_len = 0;
        }
        match alloc_guest_copy(msg.as_bytes()) {
            Ok((buf_ptr, buf_len)) => {
                unsafe {
                    *out_ptr = buf_ptr;
                    *out_len = buf_len;
                }
                code
            }
            Err(()) => LIN_WASM_ERR_RUNTIME,
        }
    }))
    .unwrap_or(LIN_WASM_ERR_PANIC)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_guest_eval(db: u32, query: &str) -> Result<JsonValue, (i32, String)> {
        let qbytes = query.as_bytes();
        let guest_in = lin_wasm_alloc(qbytes.len());
        if !qbytes.is_empty() {
            unsafe {
                ptr::copy_nonoverlapping(qbytes.as_ptr(), guest_in, qbytes.len());
            }
        }
        let mut out_ptr: *mut u8 = ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = lin_wasm_eval_json(db, guest_in, qbytes.len(), &mut out_ptr, &mut out_len);
        lin_wasm_dealloc(guest_in, qbytes.len());

        if rc == LIN_WASM_OK {
            let raw = unsafe { slice::from_raw_parts(out_ptr, out_len) };
            let parsed: JsonValue = serde_json::from_slice(raw).unwrap();
            lin_wasm_dealloc(out_ptr, out_len);
            Ok(parsed)
        } else {
            let mut err_ptr: *mut u8 = ptr::null_mut();
            let mut err_len: usize = 0;
            let err_code = lin_wasm_last_error(&mut err_ptr, &mut err_len);
            let msg = if err_ptr.is_null() || err_len == 0 {
                String::new()
            } else {
                let s = std::str::from_utf8(unsafe { slice::from_raw_parts(err_ptr, err_len) })
                    .unwrap()
                    .to_string();
                lin_wasm_dealloc(err_ptr, err_len);
                s
            };
            Err((err_code, msg))
        }
    }

    #[test]
    fn guest_abi_ddl_eval_explain_format_and_errors() {
        let db = lin_wasm_db_create();
        assert_ne!(db, 0);

        let ddl = call_guest_eval(db, "col tasks { title: text, prio: i64, done: bool }").unwrap();
        assert_eq!(ddl["ok"], true);
        assert_eq!(ddl["gen"], 1);

        let ins = call_guest_eval(
            db,
            r#"insert tasks [ { title: "ship wasm", prio: 10, done: false }, { title: "write docs", prio: 3, done: true } ]"#,
        )
        .unwrap();
        assert_eq!(ins["affected"], 2);
        assert_eq!(ins["gen"], 2);

        let res =
            call_guest_eval(db, "tasks | done == false and prio >= 5 | { title, prio }").unwrap();
        assert_eq!(res["rows"].as_array().unwrap().len(), 1);
        assert_eq!(res["rows"][0]["title"], "ship wasm");
        assert_eq!(res["rows"][0]["prio"], 10);

        let exp = call_guest_eval(db, "explain tasks | prio > 1 | take 5").unwrap();
        let plan_txt = exp["explain"].as_str().unwrap();
        assert!(plan_txt.contains("Scan col=tasks"));
        assert!(plan_txt.contains("Filter"));
        assert!(plan_txt.contains("Take n=5"));

        // Canonical query formatting
        let messy = b"  tasks   |where prio >=  5|  { title ,  prio } |take 3 ";
        let in_ptr = lin_wasm_alloc(messy.len());
        unsafe {
            ptr::copy_nonoverlapping(messy.as_ptr(), in_ptr, messy.len());
        }
        let mut fmt_ptr: *mut u8 = ptr::null_mut();
        let mut fmt_len: usize = 0;
        assert_eq!(
            lin_wasm_format_query(in_ptr, messy.len(), &mut fmt_ptr, &mut fmt_len),
            LIN_WASM_OK
        );
        lin_wasm_dealloc(in_ptr, messy.len());
        let formatted =
            std::str::from_utf8(unsafe { slice::from_raw_parts(fmt_ptr, fmt_len) }).unwrap();
        assert_eq!(formatted, "tasks | prio >= 5 | { title, prio } | take 3");
        lin_wasm_dealloc(fmt_ptr, fmt_len);

        // Static schema & update-without-CAS errors
        let (code, msg) =
            call_guest_eval(db, r#"update tasks[prio == 10] { done: true }"#).unwrap_err();
        assert_eq!(code, LIN_WASM_ERR_CHECK);
        assert!(msg.contains("cas"));

        assert_eq!(lin_wasm_db_drop(db), LIN_WASM_OK);
        assert_eq!(lin_wasm_db_drop(db), LIN_WASM_ERR_INVALID_HANDLE);
    }

    #[test]
    fn unknown_string_escapes_keep_their_backslash() {
        // Regression: the WASM lexer used to drop the backslash of escapes it does not
        // recognize (`"a\db"` became `"adb"`), while the core parser keeps it on purpose
        // so regex-style strings such as `"\d+"` mean what they say.
        let toks = tokenize(r#""a\db \d+""#).unwrap();
        assert_eq!(toks, vec![Tok::Str("a\\db \\d+".to_string())]);

        // End-to-end through the WASM eval path: the stored value round-trips exactly.
        let mut db = WasmDb::new();
        db.eval(r#"insert docs { title: "id \d+ tail" }"#).unwrap();
        let env = db.eval(r#"docs | title ~ "\d+" | { title }"#).unwrap();
        assert_eq!(env.rows.len(), 1);
        assert_eq!(env.rows[0]["title"], "id \\d+ tail");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn unknown_escape_semantics_match_core_parser() {
        // The same source string must decode to the same value on both paths.
        let src = r#"title ~ "\d+\w*""#;
        let lin::Pred::Contains {
            needle: core_needle,
            ..
        } = lin::parse_pred(src).unwrap()
        else {
            panic!("core did not parse `~` as contains");
        };
        let toks = tokenize(&format!("docs | {src}")).unwrap();
        let mut p = Parser::new(toks);
        assert!(p.eat_ident("docs"));
        p.pos += 1; // `|`
        let step = p.parse_step().unwrap();
        let PipeStep::Filter(Pred::Cmp {
            op: CmpOp::Contains,
            val: WasmVal::Text(wasm_needle),
            ..
        }) = step
        else {
            panic!("wasm did not parse `~` as contains: {step:?}");
        };
        assert_eq!(core_needle, wasm_needle);
        assert_eq!(core_needle, "\\d+\\w*");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn differential_parity_with_core_lin_engine() {
        let mut core_db = lin::Db::empty();
        let mut wasm_db = WasmDb::new();

        for stmt in [
            "col metrics { service: text, latency_ms: i64 }",
            r#"insert metrics [ { service: "api", latency_ms: 42 }, { service: "auth", latency_ms: 15 }, { service: "api", latency_ms: 88 } ]"#,
        ] {
            core_db.execute(stmt).unwrap();
            wasm_db.eval(stmt).unwrap();
        }

        let q = "metrics | service == \"api\" and latency_ms > 20 | sort latency_ms desc | { service, latency_ms }";
        let core_rows = core_db.run(q).unwrap().into_rows();
        let wasm_env = wasm_db.eval(q).unwrap();
        assert_eq!(core_rows.len(), wasm_env.rows.len());
        assert_eq!(wasm_env.rows[0]["service"], "api");
        assert_eq!(wasm_env.rows[0]["latency_ms"], 88);
        assert_eq!(wasm_env.rows[1]["latency_ms"], 42);
    }

    #[test]
    fn wasm_a28_hardening_cas_precision_comments_projection_sort_and_handles() {
        let mut db = WasmDb::new();
        db.eval("col nums { n: i64, f: f64, note: text }").unwrap();
        db.eval(
            r#"-- leading SQL comment
insert nums [
  { id: "r1", n: 9007199254740993, f: 1.5, note: "a" },
  { id: "r2", n: 9007199254740992, f: 2.5 }
]"#,
        )
        .unwrap();

        // Exact i64 vs f64 comparison (9007199254740993 > 9007199254740992.0)
        let gt = db.eval("nums | n > 9007199254740992.0 | { id }").unwrap();
        assert_eq!(gt.rows.len(), 1);
        assert_eq!(gt.rows[0]["id"], "r1");

        // Projection pads missing columns with null
        let proj = db.eval("nums | sort f asc | { id, note }").unwrap();
        assert_eq!(proj.rows.len(), 2);
        assert!(proj.rows[1]["note"].is_null());

        // i128 sum avoids i64 wrapping/saturation precision loss for large ints
        let sum_res = db.eval("nums | sum n").unwrap();
        assert!(sum_res.rows[0]["sum"].is_number());

        // Per-row CAS version enforcement + canonical format
        let bad_cas = db.eval(r#"update nums[id == "r1"] cas "wrong" { note: "b" }"#);
        assert!(bad_cas.is_err());
        let ok_cas = db
            .eval(r#"update nums[id == "r1"] cas "v1" { note: "b" }"#)
            .unwrap();
        assert_eq!(ok_cas.affected, 1);
        assert_eq!(
            format_query(r#"update nums[id == "r1"] cas "v1" { note: "c" }"#).unwrap(),
            r#"update nums[id == "r1"] cas "v1" { note: "c" }"#
        );

        // Distinct non-zero handles
        let h1 = lin_wasm_db_create();
        let h2 = lin_wasm_db_create();
        assert_ne!(h1, 0);
        assert_ne!(h2, 0);
        assert_ne!(h1, h2);
        assert_eq!(lin_wasm_db_drop(h1), LIN_WASM_OK);
        assert_eq!(lin_wasm_db_drop(h2), LIN_WASM_OK);
    }

    #[test]
    fn wasm_wave4_null_text_ordering_cas_prefix_and_empty_dml_parity() {
        let mut db = WasmDb::new();
        db.eval("col items { label: text, note: text }").unwrap();
        db.eval(r#"insert items [ { id: "a", label: "alpha" }, { id: "b", label: "beta", note: "ok" } ]"#)
            .unwrap();

        // Null == Null is false; Null != Null and is null match SQL-like core semantics
        let eq_null = db.eval("items | note == null | { id }").unwrap();
        assert!(eq_null.rows.is_empty());
        let ne_null = db.eval("items | note != null | { id }").unwrap();
        assert_eq!(ne_null.rows.len(), 2);
        let is_null = db.eval("items | note is null | { id }").unwrap();
        assert_eq!(is_null.rows.len(), 1);
        assert_eq!(is_null.rows[0]["id"], "a");

        // Ordered text comparison (`<` / `>=`) allowed in check_pred & eval_pred
        let lt = db.eval(r#"items | label < "beta" | { id }"#).unwrap();
        assert_eq!(lt.rows.len(), 1);
        assert_eq!(lt.rows[0]["id"], "a");

        // `h:` CAS prefix on body-hashed `docs`
        let doc_ins = db
            .eval(r#"insert docs { id: "d1", title: "T", body: "hello body" }"#)
            .unwrap();
        assert_eq!(doc_ins.affected, 1);
        let doc_row = db.eval(r#"docs | id == "d1" | { id, hash }"#).unwrap();
        assert!(doc_row.rows[0]["hash"].as_str().unwrap().starts_with("h:"));

        // Empty update/delete returns an error matching core engine
        assert!(
            db.eval(r#"update items[label == "missing"] cas each { note: "x" }"#)
                .is_err()
        );
        assert!(
            db.eval(r#"delete items[label == "missing"] cas each"#)
                .is_err()
        );
    }
}
