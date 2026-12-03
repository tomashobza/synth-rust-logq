//! Syntax tree for queries, plus a canonical pretty-printer (`Display`) whose output
//! parses back to the same tree.

use std::fmt;

use crate::error::Span;
use crate::lexer::{is_ident_continue, is_ident_start};

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub filter: Option<Expr>,
    pub stages: Vec<Stage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub span: Span,
}

impl Field {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            span: Span::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn as_str(self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    /// Signed duration in nanoseconds; relative to "now" when compared with `_time`.
    Duration(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Compare {
        field: Field,
        op: CmpOp,
        value: Literal,
        span: Span,
    },
    Regex {
        field: Field,
        pattern: String,
        negated: bool,
        span: Span,
    },
    In {
        field: Field,
        values: Vec<Literal>,
        negated: bool,
        span: Span,
    },
    Exists(Field),
    /// Free-text term: case-insensitive substring of any string field.
    Search(String, Span),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Distinct,
    /// Percentile in `0..=100`, written `p50`, `p99`, `p99.9`.
    Percentile(f64),
}

impl AggFunc {
    pub fn name(self) -> String {
        match self {
            AggFunc::Count => "count".into(),
            AggFunc::Sum => "sum".into(),
            AggFunc::Avg => "avg".into(),
            AggFunc::Min => "min".into(),
            AggFunc::Max => "max".into(),
            AggFunc::Distinct => "distinct".into(),
            AggFunc::Percentile(p) => format!("p{p}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Aggregation {
    pub func: AggFunc,
    pub field: Option<Field>,
    pub alias: Option<String>,
    pub span: Span,
}

impl Aggregation {
    /// Output column name: the alias, else `count` or `<func>_<field>`.
    pub fn output_name(&self) -> String {
        if let Some(a) = &self.alias {
            return a.clone();
        }
        match &self.field {
            None => self.func.name(),
            Some(f) => format!("{}_{}", self.func.name(), f.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum GroupKey {
    Field(Field),
    /// `bin(field, width)`: buckets time (width is a duration) or numbers.
    Bin {
        field: Field,
        width: BinWidth,
    },
}

impl GroupKey {
    pub fn field(&self) -> &Field {
        match self {
            GroupKey::Field(f) | GroupKey::Bin { field: f, .. } => f,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinWidth {
    Duration(i64),
    Number(f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub field: Field,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Where(Expr),
    Stats {
        aggs: Vec<Aggregation>,
        by: Vec<GroupKey>,
    },
    Sort(Vec<SortKey>),
    Head(u64),
    Tail(u64),
    Fields(Vec<Field>),
}

const KEYWORDS: &[&str] = &[
    "and", "or", "not", "in", "by", "as", "true", "false", "null",
];

pub(crate) fn is_keyword(s: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(s))
}

fn is_plain_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(is_ident_start) && chars.all(is_ident_continue) && !is_keyword(s)
}

fn write_quoted(f: &mut fmt::Formatter<'_>, s: &str, quote: char) -> fmt::Result {
    write!(f, "{quote}")?;
    for c in s.chars() {
        match c {
            '\n' => f.write_str("\\n")?,
            '\t' => f.write_str("\\t")?,
            '\r' => f.write_str("\\r")?,
            '\\' => f.write_str("\\\\")?,
            c if c == quote => write!(f, "\\{c}")?,
            c => write!(f, "{c}")?,
        }
    }
    write!(f, "{quote}")
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if is_plain_ident(&self.name) {
            f.write_str(&self.name)
        } else {
            write_quoted(f, &self.name, '`')
        }
    }
}

fn write_float(f: &mut fmt::Formatter<'_>, x: f64) -> fmt::Result {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        write!(f, "{x:.1}")
    } else {
        write!(f, "{x:?}")
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Literal::Str(s) => write_quoted(f, s, '"'),
            Literal::Int(i) => write!(f, "{i}"),
            Literal::Float(x) => write_float(f, *x),
            Literal::Bool(b) => write!(f, "{b}"),
            Literal::Null => f.write_str("null"),
            Literal::Duration(d) => {
                if *d < 0 {
                    f.write_str("-")?;
                }
                f.write_str(&logq_core::time::format_duration(d.abs()))
            }
        }
    }
}

impl Expr {
    fn precedence(&self) -> u8 {
        match self {
            Expr::Or(..) => 1,
            Expr::And(..) => 2,
            _ => 3,
        }
    }
}

fn fmt_child(f: &mut fmt::Formatter<'_>, child: &Expr, min_prec: u8) -> fmt::Result {
    if child.precedence() < min_prec {
        write!(f, "({child})")
    } else {
        write!(f, "{child}")
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // note: the parser is left-associative, so the right child needs parens at equal precedence
            Expr::Or(a, b) => {
                fmt_child(f, a, 1)?;
                f.write_str(" or ")?;
                fmt_child(f, b, 2)
            }
            Expr::And(a, b) => {
                fmt_child(f, a, 2)?;
                f.write_str(" and ")?;
                fmt_child(f, b, 3)
            }
            Expr::Not(e) => {
                f.write_str("not ")?;
                fmt_child(f, e, 3)
            }
            Expr::Compare {
                field, op, value, ..
            } => write!(f, "{field} {} {value}", op.as_str()),
            Expr::Regex {
                field,
                pattern,
                negated,
                ..
            } => {
                write!(f, "{field} {} ", if *negated { "!~" } else { "~" })?;
                write_quoted(f, pattern, '"')
            }
            Expr::In {
                field,
                values,
                negated,
                ..
            } => {
                write!(f, "{field} {}in (", if *negated { "not " } else { "" })?;
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_str(")")
            }
            Expr::Exists(field) => write!(f, "exists({field})"),
            Expr::Search(s, _) => write_quoted(f, s, '"'),
        }
    }
}

impl fmt::Display for Aggregation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}(", self.func.name())?;
        if let Some(field) = &self.field {
            write!(f, "{field}")?;
        }
        f.write_str(")")?;
        if let Some(alias) = &self.alias {
            write!(f, " as {}", Field::new(alias.clone()))?;
        }
        Ok(())
    }
}

impl fmt::Display for GroupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GroupKey::Field(field) => write!(f, "{field}"),
            GroupKey::Bin { field, width } => {
                write!(f, "bin({field}, ")?;
                match width {
                    BinWidth::Duration(d) => f.write_str(&logq_core::time::format_duration(*d))?,
                    BinWidth::Number(n) => write_float(f, *n)?,
                }
                f.write_str(")")
            }
        }
    }
}

fn write_list<T: fmt::Display>(f: &mut fmt::Formatter<'_>, items: &[T]) -> fmt::Result {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{item}")?;
    }
    Ok(())
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stage::Where(e) => write!(f, "where {e}"),
            Stage::Stats { aggs, by } => {
                f.write_str("stats ")?;
                write_list(f, aggs)?;
                if !by.is_empty() {
                    f.write_str(" by ")?;
                    write_list(f, by)?;
                }
                Ok(())
            }
            Stage::Sort(keys) => {
                f.write_str("sort ")?;
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    if k.descending {
                        f.write_str("-")?;
                    }
                    write!(f, "{}", k.field)?;
                }
                Ok(())
            }
            Stage::Head(n) => write!(f, "head {n}"),
            Stage::Tail(n) => write!(f, "tail {n}"),
            Stage::Fields(fields) => {
                f.write_str("fields ")?;
                write_list(f, fields)
            }
        }
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.filter {
            Some(filter) => write!(f, "{filter}")?,
            None => f.write_str("*")?,
        }
        for stage in &self.stages {
            write!(f, " | {stage}")?;
        }
        Ok(())
    }
}
