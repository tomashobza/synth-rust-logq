//! Turns a parsed [`Query`] into an executable [`Plan`]: resolves literals, compiles
//! regexes, validates column references and extracts predicates storage can prune on.

use std::fmt;

use logq_core::{FieldHint, ScanFilter, TIME_FIELD, TimeRange, Timestamp, Value};
use regex::Regex;

use crate::ast::{self, AggFunc, BinWidth, CmpOp, Expr, GroupKey, Literal, Query, Stage};
use crate::error::{QueryError, Span, suggest};

// note: keeps a pathological user regex from allocating unbounded DFA memory
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// A compiled boolean predicate over a record or row.
#[derive(Debug, Clone)]
pub enum Predicate {
    And(Vec<Predicate>),
    Or(Vec<Predicate>),
    Not(Box<Predicate>),
    Cmp {
        field: String,
        op: CmpOp,
        value: Value,
    },
    Regex {
        field: String,
        re: Regex,
        negated: bool,
    },
    In {
        field: String,
        values: Vec<Value>,
        negated: bool,
    },
    Exists(String),
    /// Lower-cased needle matched against every field value.
    Search(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeySpec {
    pub field: String,
    pub bin: Option<BinWidth>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggSpec {
    pub func: AggFunc,
    pub field: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatsSpec {
    pub keys: Vec<KeySpec>,
    pub aggs: Vec<AggSpec>,
}

#[derive(Debug, Clone)]
pub enum OpSpec {
    Where(Predicate),
    Stats(StatsSpec),
    Sort(Vec<(String, bool)>),
    Head(u64),
    Tail(u64),
    Fields(Vec<String>),
}

/// An executable query.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Pruning information for storage. Records outside it can never match.
    pub scan: ScanFilter,
    /// Predicate applied to every scanned record (pushed-down filter and leading `where`s).
    pub filter: Option<Predicate>,
    pub ops: Vec<OpSpec>,
    /// Query as written, for `explain` output.
    pub query: Query,
    /// Upper bound on result rows; extra rows set `truncated`.
    pub max_rows: Option<usize>,
}

/// Options that influence planning.
#[derive(Debug, Clone, Copy)]
pub struct PlanOptions {
    /// Instant that relative times (`-15m`, `now`) are resolved against.
    pub now: Timestamp,
    /// Extra time bounds (e.g. from an API `start`/`end` parameter).
    pub range: TimeRange,
    pub max_rows: Option<usize>,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            now: Timestamp::now(),
            range: TimeRange::ALL,
            max_rows: None,
        }
    }
}

/// Parses and plans in one go.
///
/// ```
/// use logq_query::{compile, PlanOptions};
/// let plan = compile("service=api status>=500 | stats count()", PlanOptions::default()).unwrap();
/// assert_eq!(plan.scan.fields[0].field, "service");
/// ```
pub fn compile(src: &str, opts: PlanOptions) -> Result<Plan, QueryError> {
    plan(crate::parse(src)?, opts)
}

pub fn plan(query: Query, opts: PlanOptions) -> Result<Plan, QueryError> {
    let mut pushed: Vec<&Expr> = query.filter.iter().collect();
    let mut rest = query.stages.as_slice();
    while let [Stage::Where(e), tail @ ..] = rest {
        pushed.push(e);
        rest = tail;
    }
    let mut preds = pushed
        .iter()
        .map(|e| compile_expr(e, opts.now))
        .collect::<Result<Vec<_>, _>>()?;
    let filter = match preds.len() {
        0 => None,
        1 => preds.pop(),
        _ => Some(Predicate::And(preds)),
    };

    let mut scan = ScanFilter {
        time: opts.range,
        fields: Vec::new(),
    };
    if let Some(f) = &filter {
        extract_scan(f, &mut scan);
    }

    let mut columns: Option<Vec<String>> = None;
    let mut ops = Vec::new();
    for stage in rest {
        ops.push(compile_stage(stage, opts.now, &mut columns)?);
    }
    Ok(Plan {
        scan,
        filter,
        ops,
        query,
        max_rows: opts.max_rows,
    })
}

fn compile_stage(
    stage: &Stage,
    now: Timestamp,
    columns: &mut Option<Vec<String>>,
) -> Result<OpSpec, QueryError> {
    Ok(match stage {
        Stage::Where(e) => {
            check_expr_columns(e, columns.as_deref())?;
            OpSpec::Where(compile_expr(e, now)?)
        }
        Stage::Stats { aggs, by } => {
            let mut out_cols: Vec<String> = Vec::new();
            let mut keys = Vec::new();
            for k in by {
                let f = k.field();
                check_column(f, columns.as_deref())?;
                if out_cols.contains(&f.name) {
                    return Err(QueryError::new(
                        format!("duplicate group key `{}`", f.name),
                        f.span,
                    ));
                }
                out_cols.push(f.name.clone());
                let bin = match k {
                    GroupKey::Field(_) => None,
                    GroupKey::Bin { width, .. } => Some(*width),
                };
                keys.push(KeySpec {
                    field: f.name.clone(),
                    bin,
                });
            }
            let mut specs = Vec::new();
            for a in aggs {
                if let Some(f) = &a.field {
                    check_column(f, columns.as_deref())?;
                }
                let name = a.output_name();
                if out_cols.contains(&name) {
                    return Err(QueryError::new(
                        format!("duplicate output column `{name}`"),
                        a.span,
                    )
                    .with_help("rename one of them with `as`"));
                }
                out_cols.push(name.clone());
                specs.push(AggSpec {
                    func: a.func,
                    field: a.field.as_ref().map(|f| f.name.clone()),
                    name,
                });
            }
            *columns = Some(out_cols);
            OpSpec::Stats(StatsSpec { keys, aggs: specs })
        }
        Stage::Sort(keys) => {
            for k in keys {
                check_column(&k.field, columns.as_deref())?;
            }
            OpSpec::Sort(
                keys.iter()
                    .map(|k| (k.field.name.clone(), k.descending))
                    .collect(),
            )
        }
        Stage::Head(n) => OpSpec::Head(*n),
        Stage::Tail(n) => OpSpec::Tail(*n),
        Stage::Fields(fields) => {
            for f in fields {
                check_column(f, columns.as_deref())?;
            }
            let names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
            *columns = Some(names.clone());
            OpSpec::Fields(names)
        }
    })
}

fn check_column(field: &ast::Field, columns: Option<&[String]>) -> Result<(), QueryError> {
    let Some(cols) = columns else { return Ok(()) };
    if cols.iter().any(|c| c == &field.name) {
        return Ok(());
    }
    let refs: Vec<&str> = cols.iter().map(String::as_str).collect();
    let err = QueryError::new(format!("unknown column `{}`", field.name), field.span);
    Err(match suggest(&field.name, &refs) {
        Some(s) => err.with_help(format!("did you mean `{s}`?")),
        None => err.with_help(format!("available columns: {}", refs.join(", "))),
    })
}

fn check_expr_columns(e: &Expr, columns: Option<&[String]>) -> Result<(), QueryError> {
    match e {
        Expr::And(a, b) | Expr::Or(a, b) => {
            check_expr_columns(a, columns)?;
            check_expr_columns(b, columns)
        }
        Expr::Not(a) => check_expr_columns(a, columns),
        Expr::Compare { field, .. } | Expr::Regex { field, .. } | Expr::In { field, .. } => {
            check_column(field, columns)
        }
        Expr::Exists(_) | Expr::Search(..) => Ok(()),
    }
}

fn resolve_literal(
    field: &ast::Field,
    lit: &Literal,
    span: Span,
    now: Timestamp,
) -> Result<Value, QueryError> {
    let is_time = field.name == TIME_FIELD;
    Ok(match lit {
        Literal::Str(s) if is_time => {
            Value::Time(Timestamp::parse_relative(s, now).map_err(|e| {
                QueryError::new(format!("invalid time {s:?}: {}", e.reason), span).with_help(
                    "use RFC 3339 (2024-01-31T12:00:00Z), `now`, or a relative duration like -1h",
                )
            })?)
        }
        Literal::Str(s) => Value::Str(s.clone()),
        Literal::Int(i) if is_time => Value::Time(
            Timestamp::from_epoch_int(*i)
                .ok_or_else(|| QueryError::new("epoch timestamp out of range", span))?,
        ),
        Literal::Int(i) => Value::Int(*i),
        Literal::Float(f) => Value::Float(*f),
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Null => Value::Null,
        Literal::Duration(d) if is_time => Value::Time(now.saturating_add_nanos(*d)),
        Literal::Duration(_) => {
            return Err(QueryError::new(
                format!("duration literals can only be compared with `{TIME_FIELD}`"),
                span,
            )
            .with_help("compare numeric fields with plain numbers, e.g. duration_ms > 250"));
        }
    })
}

fn compile_expr(e: &Expr, now: Timestamp) -> Result<Predicate, QueryError> {
    Ok(match e {
        Expr::And(a, b) => {
            let mut parts = Vec::new();
            for side in [a, b] {
                match compile_expr(side, now)? {
                    Predicate::And(inner) => parts.extend(inner),
                    p => parts.push(p),
                }
            }
            Predicate::And(parts)
        }
        Expr::Or(a, b) => {
            let mut parts = Vec::new();
            for side in [a, b] {
                match compile_expr(side, now)? {
                    Predicate::Or(inner) => parts.extend(inner),
                    p => parts.push(p),
                }
            }
            Predicate::Or(parts)
        }
        Expr::Not(a) => Predicate::Not(Box::new(compile_expr(a, now)?)),
        Expr::Compare {
            field,
            op,
            value,
            span,
        } => Predicate::Cmp {
            field: field.name.clone(),
            op: *op,
            value: resolve_literal(field, value, *span, now)?,
        },
        Expr::Regex {
            field,
            pattern,
            negated,
            span,
        } => {
            let re = regex::RegexBuilder::new(pattern)
                .size_limit(REGEX_SIZE_LIMIT)
                .build()
                .map_err(|err| {
                    let detail = err.to_string();
                    let last = detail
                        .lines()
                        .last()
                        .unwrap_or("invalid pattern")
                        .trim()
                        .to_owned();
                    QueryError::new(format!("invalid regular expression: {last}"), *span)
                })?;
            Predicate::Regex {
                field: field.name.clone(),
                re,
                negated: *negated,
            }
        }
        Expr::In {
            field,
            values,
            negated,
            span,
        } => Predicate::In {
            field: field.name.clone(),
            values: values
                .iter()
                .map(|v| resolve_literal(field, v, *span, now))
                .collect::<Result<_, _>>()?,
            negated: *negated,
        },
        Expr::Exists(f) => Predicate::Exists(f.name.clone()),
        Expr::Search(s, _) => Predicate::Search(s.to_lowercase()),
    })
}

fn extract_scan(p: &Predicate, scan: &mut ScanFilter) {
    let conjuncts: Vec<&Predicate> = match p {
        Predicate::And(parts) => parts.iter().collect(),
        other => vec![other],
    };
    for c in conjuncts {
        match c {
            Predicate::Cmp {
                field,
                op,
                value: Value::Time(t),
            } if field == TIME_FIELD => {
                let bound = match op {
                    CmpOp::Ge => TimeRange::new(Some(*t), None),
                    CmpOp::Gt => TimeRange::new(Some(t.saturating_add_nanos(1)), None),
                    CmpOp::Lt => TimeRange::new(None, Some(*t)),
                    CmpOp::Le => TimeRange::new(None, Some(t.saturating_add_nanos(1))),
                    CmpOp::Eq => TimeRange::new(Some(*t), Some(t.saturating_add_nanos(1))),
                    CmpOp::Ne => continue,
                };
                scan.time = scan.time.intersect(&bound);
            }
            Predicate::Cmp {
                field,
                op: CmpOp::Eq,
                value,
            } if field != TIME_FIELD && !value.is_null() => {
                scan.fields.push(FieldHint {
                    field: field.clone(),
                    values: vec![value.clone()],
                });
            }
            Predicate::In {
                field,
                values,
                negated: false,
            } if field != TIME_FIELD && !values.iter().any(Value::is_null) => {
                scan.fields.push(FieldHint {
                    field: field.clone(),
                    values: values.clone(),
                });
            }
            _ => {}
        }
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fmt_ts = |t: Option<Timestamp>| t.map_or("-inf".to_owned(), |t| t.to_rfc3339());
        writeln!(f, "scan")?;
        writeln!(
            f,
            "  time: [{}, {})",
            fmt_ts(self.scan.time.start),
            self.scan
                .time
                .end
                .map_or("+inf".to_owned(), |t| t.to_rfc3339())
        )?;
        for h in &self.scan.fields {
            let vals: Vec<String> = h.values.iter().map(|v| format!("{v:?}")).collect();
            writeln!(f, "  prune: {} in [{}]", h.field, vals.join(", "))?;
        }
        let mut pushed: Vec<String> = self.query.filter.iter().map(|e| e.to_string()).collect();
        let mut rest = self.query.stages.as_slice();
        while let [Stage::Where(e), tail @ ..] = rest {
            pushed.push(e.to_string());
            rest = tail;
        }
        if pushed.is_empty() {
            writeln!(f, "filter: (all records)")?;
        } else {
            writeln!(f, "filter: {}", pushed.join(" and "))?;
        }
        for stage in rest {
            writeln!(f, "-> {stage}")?;
        }
        if let Some(n) = self.max_rows {
            writeln!(f, "limit: {n} rows")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> PlanOptions {
        PlanOptions {
            now: Timestamp::parse_rfc3339("2024-06-01T12:00:00Z").unwrap(),
            ..PlanOptions::default()
        }
    }

    #[test]
    fn extracts_time_range() {
        let p = compile(
            "_time >= -1h and _time < \"2024-06-01T11:30:00Z\" level=error",
            opts(),
        )
        .unwrap();
        assert_eq!(
            p.scan.time.start.unwrap().to_rfc3339(),
            "2024-06-01T11:00:00Z"
        );
        assert_eq!(
            p.scan.time.end.unwrap().to_rfc3339(),
            "2024-06-01T11:30:00Z"
        );
        assert_eq!(p.scan.fields.len(), 1);
        assert_eq!(p.scan.fields[0].values, vec![Value::Str("error".into())]);
    }

    #[test]
    fn or_and_negation_do_not_prune() {
        let p = compile("level=error or _time > -1h", opts()).unwrap();
        assert!(p.scan.time.is_unbounded());
        assert!(p.scan.fields.is_empty());
        let p = compile("not level=error | where status in (500, 503)", opts()).unwrap();
        assert_eq!(p.scan.fields.len(), 1);
        assert_eq!(p.scan.fields[0].field, "status");
    }

    #[test]
    fn leading_wheres_are_pushed_down_but_not_later_ones() {
        let p = compile("* | where a=1 | where b=2 | head 5 | where c=3", opts()).unwrap();
        assert!(matches!(&p.filter, Some(Predicate::And(parts)) if parts.len() == 2));
        assert_eq!(p.ops.len(), 2);
        assert_eq!(p.scan.fields.len(), 2);
    }

    #[test]
    fn external_range_is_intersected() {
        let mut o = opts();
        o.range = TimeRange::new(
            Some(Timestamp::from_secs(0)),
            Some(Timestamp::from_secs(100)),
        );
        let p = compile("_time >= 50", o).unwrap();
        assert_eq!(
            p.scan.time,
            TimeRange::new(
                Some(Timestamp::from_secs(50)),
                Some(Timestamp::from_secs(100))
            )
        );
    }

    #[test]
    fn validation_errors() {
        let e = compile("* | stats count() by service | sort -cnt", opts()).unwrap_err();
        assert_eq!(e.message, "unknown column `cnt`");
        assert_eq!(e.help.as_deref(), Some("did you mean `count`?"));

        let e = compile("* | stats count(), count()", opts()).unwrap_err();
        assert!(e.message.contains("duplicate output column"));

        let e = compile("* | fields a, b | where c=1", opts()).unwrap_err();
        assert!(e.message.contains("unknown column `c`"));

        let e = compile("latency > 5ms", opts()).unwrap_err();
        assert!(e.message.contains("duration literals"));

        let e = compile("_time > yesterday", opts()).unwrap_err();
        assert!(e.message.contains("invalid time"));

        let e = compile("message ~ \"(unclosed\"", opts()).unwrap_err();
        assert!(
            e.message.starts_with("invalid regular expression"),
            "{}",
            e.message
        );
        assert_eq!(e.span.start, 0);
    }

    #[test]
    fn explain_output() {
        let p = compile(
            "service=api | where status>=500 | stats count() by path | sort -count",
            opts(),
        )
        .unwrap();
        let text = p.to_string();
        assert!(text.contains("prune: service in [Str(\"api\")]"), "{text}");
        assert!(
            text.contains("filter: service = \"api\" and status >= 500"),
            "{text}"
        );
        assert!(text.contains("-> stats count() by path"), "{text}");
        assert!(text.contains("-> sort -count"), "{text}");
    }
}
