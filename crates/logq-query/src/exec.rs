//! Streaming evaluator for [`Plan`]s.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use logq_core::{LogRecord, TIME_FIELD, Timestamp, Value};
use serde::Serialize;

use crate::ast::{AggFunc, BinWidth, CmpOp};
use crate::plan::{AggSpec, KeySpec, OpSpec, Plan, Predicate, StatsSpec};

/// An intermediate row: column name to value.
pub type Row = BTreeMap<String, Value>;

/// Anything a predicate can read fields from.
pub trait FieldSource {
    fn field(&self, name: &str) -> Option<Cow<'_, Value>>;
    fn for_each_value(&self, f: &mut dyn FnMut(&Value) -> bool) -> bool;
}

impl FieldSource for LogRecord {
    fn field(&self, name: &str) -> Option<Cow<'_, Value>> {
        self.get(name)
    }
    fn for_each_value(&self, f: &mut dyn FnMut(&Value) -> bool) -> bool {
        self.fields.values().any(f)
    }
}

impl FieldSource for Row {
    fn field(&self, name: &str) -> Option<Cow<'_, Value>> {
        self.get(name).map(Cow::Borrowed)
    }
    fn for_each_value(&self, f: &mut dyn FnMut(&Value) -> bool) -> bool {
        self.values().any(f)
    }
}

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let n = needle_lower.as_bytes();
        return haystack
            .as_bytes()
            .windows(n.len())
            .any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle_lower)
}

impl Predicate {
    /// Evaluates the predicate. A missing field behaves like `null`.
    pub fn eval(&self, src: &dyn FieldSource) -> bool {
        match self {
            Predicate::And(ps) => ps.iter().all(|p| p.eval(src)),
            Predicate::Or(ps) => ps.iter().any(|p| p.eval(src)),
            Predicate::Not(p) => !p.eval(src),
            Predicate::Cmp { field, op, value } => {
                let actual = src.field(field);
                let actual = actual.as_deref().unwrap_or(&Value::Null);
                let ord = actual.loose_cmp(value);
                match op {
                    CmpOp::Eq => ord == Some(Ordering::Equal),
                    CmpOp::Ne => ord != Some(Ordering::Equal),
                    CmpOp::Lt => ord == Some(Ordering::Less),
                    CmpOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                    CmpOp::Gt => ord == Some(Ordering::Greater),
                    CmpOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
                }
            }
            Predicate::Regex { field, re, negated } => {
                let matched = match src.field(field).as_deref() {
                    None | Some(Value::Null) => false,
                    Some(Value::Str(s)) => re.is_match(s),
                    Some(other) => re.is_match(&other.to_string()),
                };
                matched != *negated
            }
            Predicate::In {
                field,
                values,
                negated,
            } => {
                let actual = src.field(field);
                let actual = actual.as_deref().unwrap_or(&Value::Null);
                values.iter().any(|v| actual.loose_eq(v)) != *negated
            }
            Predicate::Exists(field) => src.field(field).is_some_and(|v| !v.is_null()),
            Predicate::Search(needle) => src.for_each_value(&mut |v| match v {
                Value::Str(s) => contains_ignore_case(s, needle),
                Value::Null => false,
                other => contains_ignore_case(&other.to_string(), needle),
            }),
        }
    }
}

/// Final output of a query.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// Set when `max_rows` cut the output short.
    pub truncated: bool,
    pub stats: ExecStats,
}

impl QueryResult {
    /// Rows as JSON objects keyed by column name.
    pub fn to_json_objects(&self) -> Vec<serde_json::Map<String, serde_json::Value>> {
        self.rows
            .iter()
            .map(|row| {
                self.columns
                    .iter()
                    .zip(row)
                    .filter(|(_, v)| !v.is_null())
                    .map(|(c, v)| (c.clone(), v.to_json()))
                    .collect()
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ExecStats {
    pub records_scanned: u64,
    pub records_matched: u64,
}

enum Op {
    Where(Predicate),
    Fields(Vec<String>),
    Head {
        n: u64,
        seen: u64,
    },
    Tail {
        n: u64,
        buf: VecDeque<Row>,
    },
    Sort {
        keys: Vec<(String, bool)>,
        buf: Vec<Row>,
    },
    Stats(Aggregator),
}

impl Op {
    fn is_blocking(&self) -> bool {
        matches!(self, Op::Tail { .. } | Op::Sort { .. } | Op::Stats(_))
    }

    fn drain(&mut self) -> Vec<Row> {
        match self {
            Op::Tail { buf, .. } => std::mem::take(buf).into(),
            Op::Sort { keys, buf } => {
                let mut rows = std::mem::take(buf);
                rows.sort_by(|a, b| compare_rows(a, b, keys));
                rows
            }
            Op::Stats(agg) => agg.finish(),
            _ => Vec::new(),
        }
    }
}

/// Sort order: loose comparison where possible, structural otherwise; nulls always last.
fn compare_rows(a: &Row, b: &Row, keys: &[(String, bool)]) -> Ordering {
    for (key, desc) in keys {
        let va = a.get(key).filter(|v| !v.is_null());
        let vb = b.get(key).filter(|v| !v.is_null());
        let ord = match (va, vb) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => return Ordering::Greater,
            (Some(_), None) => return Ordering::Less,
            (Some(x), Some(y)) => {
                let o = x.loose_cmp(y).unwrap_or_else(|| x.cmp(y));
                if *desc { o.reverse() } else { o }
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Pushes a row through `ops`. Returns `false` once no more input is wanted.
fn feed(ops: &mut [Op], row: Row, out: &mut Vec<Row>, limit: Option<usize>) -> bool {
    let Some((op, rest)) = ops.split_first_mut() else {
        out.push(row);
        return limit.is_none_or(|l| out.len() <= l);
    };
    match op {
        Op::Where(p) => !p.eval(&row) || feed(rest, row, out, limit),
        Op::Fields(names) => {
            let projected = names
                .iter()
                .map(|n| (n.clone(), row.get(n).cloned().unwrap_or(Value::Null)))
                .collect();
            feed(rest, projected, out, limit)
        }
        Op::Head { n, seen } => {
            if *seen >= *n {
                return false;
            }
            *seen += 1;
            let more = feed(rest, row, out, limit);
            more && *seen < *n
        }
        Op::Tail { n, buf } => {
            if *n > 0 {
                if buf.len() as u64 == *n {
                    buf.pop_front();
                }
                buf.push_back(row);
            }
            true
        }
        Op::Sort { buf, .. } => {
            buf.push(row);
            true
        }
        Op::Stats(agg) => {
            agg.push(&row);
            true
        }
    }
}

/// Executes a plan incrementally: call [`Executor::push`] per scanned record, then
/// [`Executor::finish`].
pub struct Executor {
    filter: Option<Predicate>,
    ops: Vec<Op>,
    columns: Option<Vec<String>>,
    out: Vec<Row>,
    max_rows: Option<usize>,
    done: bool,
    stats: ExecStats,
}

impl std::fmt::Debug for Executor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executor")
            .field("stats", &self.stats)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl Executor {
    pub fn new(plan: Plan) -> Self {
        let mut columns = None;
        let ops = plan
            .ops
            .into_iter()
            .map(|spec| match spec {
                OpSpec::Where(p) => Op::Where(p),
                OpSpec::Fields(f) => {
                    columns = Some(f.clone());
                    Op::Fields(f)
                }
                OpSpec::Head(n) => Op::Head { n, seen: 0 },
                OpSpec::Tail(n) => Op::Tail {
                    n,
                    buf: VecDeque::new(),
                },
                OpSpec::Sort(keys) => Op::Sort {
                    keys,
                    buf: Vec::new(),
                },
                OpSpec::Stats(spec) => {
                    columns = Some(
                        spec.keys
                            .iter()
                            .map(|k| k.field.clone())
                            .chain(spec.aggs.iter().map(|a| a.name.clone()))
                            .collect(),
                    );
                    Op::Stats(Aggregator::new(spec))
                }
            })
            .collect();
        Self {
            filter: plan.filter,
            ops,
            columns,
            out: Vec::new(),
            max_rows: plan.max_rows,
            done: false,
            stats: ExecStats::default(),
        }
    }

    /// Whether further input can no longer change the result.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Feeds one record. Returns `false` when the executor needs no more input.
    pub fn push(&mut self, record: &LogRecord) -> bool {
        if self.done {
            return false;
        }
        self.stats.records_scanned += 1;
        if let Some(f) = &self.filter
            && !f.eval(record)
        {
            return true;
        }
        self.stats.records_matched += 1;
        let mut row: Row = record.fields.clone();
        row.insert(TIME_FIELD.to_owned(), Value::Time(record.timestamp));
        let more = feed(&mut self.ops, row, &mut self.out, self.max_rows);
        self.done = !more;
        more
    }

    pub fn finish(mut self) -> QueryResult {
        for i in 0..self.ops.len() {
            if !self.ops[i].is_blocking() {
                continue;
            }
            let rows = self.ops[i].drain();
            let (_, rest) = self.ops.split_at_mut(i + 1);
            for row in rows {
                if !feed(rest, row, &mut self.out, self.max_rows) {
                    break;
                }
            }
        }
        let truncated = self.max_rows.is_some_and(|l| self.out.len() > l);
        if let Some(l) = self.max_rows {
            self.out.truncate(l);
        }
        let columns = self.columns.unwrap_or_else(|| infer_columns(&self.out));
        let rows = self
            .out
            .into_iter()
            .map(|mut r| {
                columns
                    .iter()
                    .map(|c| r.remove(c).unwrap_or(Value::Null))
                    .collect()
            })
            .collect();
        QueryResult {
            columns,
            rows,
            truncated,
            stats: self.stats,
        }
    }
}

/// Column order for raw records: `_time`, `level`, `message`, then the rest alphabetically.
fn infer_columns(rows: &[Row]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    for r in rows {
        seen.extend(r.keys().map(String::as_str));
    }
    let mut cols = Vec::new();
    for pinned in [
        TIME_FIELD,
        logq_core::record::LEVEL_FIELD,
        logq_core::record::MESSAGE_FIELD,
    ] {
        if seen.remove(pinned) {
            cols.push(pinned.to_owned());
        }
    }
    let mut rest: Vec<&str> = seen.into_iter().collect();
    rest.sort_unstable();
    cols.extend(rest.into_iter().map(str::to_owned));
    cols
}

/// Runs a plan over an iterator of records.
///
/// ```
/// use logq_core::{LogRecord, Timestamp};
/// use logq_query::{compile, execute, PlanOptions};
///
/// let records = (0..10).map(|i| {
///     LogRecord::new(Timestamp::from_secs(i))
///         .with("service", if i % 2 == 0 { "api" } else { "web" })
///         .with("status", if i < 3 { 500i64 } else { 200 })
/// });
/// let plan = compile("status>=500 | stats count() by service | sort -count", PlanOptions::default()).unwrap();
/// let result = execute(plan, records);
/// assert_eq!(result.columns, vec!["service", "count"]);
/// assert_eq!(result.rows[0][1], logq_core::Value::Int(2));
/// ```
pub fn execute(plan: Plan, records: impl IntoIterator<Item = LogRecord>) -> QueryResult {
    let mut ex = Executor::new(plan);
    for r in records {
        if !ex.push(&r) {
            break;
        }
    }
    ex.finish()
}

enum AggState {
    Count(u64),
    Sum {
        int: i128,
        float: f64,
        any_float: bool,
        n: u64,
    },
    Avg {
        sum: f64,
        n: u64,
    },
    Min(Option<Value>),
    Max(Option<Value>),
    Distinct(HashSet<Value>),
    // shortcut: exact percentiles keep every value in memory; switch to a sketch (t-digest)
    // if groups routinely exceed a few million values
    Percentile {
        p: f64,
        values: Vec<f64>,
    },
}

impl AggState {
    fn new(func: AggFunc) -> Self {
        match func {
            AggFunc::Count => AggState::Count(0),
            AggFunc::Sum => AggState::Sum {
                int: 0,
                float: 0.0,
                any_float: false,
                n: 0,
            },
            AggFunc::Avg => AggState::Avg { sum: 0.0, n: 0 },
            AggFunc::Min => AggState::Min(None),
            AggFunc::Max => AggState::Max(None),
            AggFunc::Distinct => AggState::Distinct(HashSet::new()),
            AggFunc::Percentile(p) => AggState::Percentile {
                p,
                values: Vec::new(),
            },
        }
    }

    fn update(&mut self, v: Option<&Value>) {
        let v = v.filter(|v| !v.is_null());
        match self {
            AggState::Count(n) => *n += u64::from(v.is_some()),
            AggState::Sum {
                int,
                float,
                any_float,
                n,
            } => match v {
                Some(Value::Int(i)) => {
                    *int += i128::from(*i);
                    *n += 1;
                }
                Some(other) => {
                    if let Some(f) = other.as_f64() {
                        *float += f;
                        *any_float = true;
                        *n += 1;
                    }
                }
                None => {}
            },
            AggState::Avg { sum, n } => {
                if let Some(f) = v.and_then(Value::as_f64) {
                    *sum += f;
                    *n += 1;
                }
            }
            AggState::Min(cur) => keep_extreme(cur, v, Ordering::Less),
            AggState::Max(cur) => keep_extreme(cur, v, Ordering::Greater),
            AggState::Distinct(set) => {
                if let Some(v) = v
                    && !set.contains(v)
                {
                    set.insert(v.clone());
                }
            }
            AggState::Percentile { values, .. } => {
                if let Some(f) = v.and_then(Value::as_f64).filter(|f| f.is_finite()) {
                    values.push(f);
                }
            }
        }
    }

    fn result(self) -> Value {
        match self {
            AggState::Count(n) => Value::Int(n as i64),
            AggState::Sum {
                int,
                float,
                any_float,
                n,
            } => {
                if n == 0 {
                    Value::Null
                } else if !any_float && let Ok(i) = i64::try_from(int) {
                    Value::Int(i)
                } else {
                    Value::Float(int as f64 + float)
                }
            }
            AggState::Avg { sum, n } => {
                if n == 0 {
                    Value::Null
                } else {
                    Value::Float(sum / n as f64)
                }
            }
            AggState::Min(v) | AggState::Max(v) => v.unwrap_or(Value::Null),
            AggState::Distinct(set) => Value::Int(set.len() as i64),
            AggState::Percentile { p, mut values } => {
                if values.is_empty() {
                    return Value::Null;
                }
                values.sort_by(f64::total_cmp);
                Value::Float(percentile_sorted(&values, p))
            }
        }
    }
}

fn keep_extreme(cur: &mut Option<Value>, v: Option<&Value>, wanted: Ordering) {
    let Some(v) = v else { return };
    let replace = cur
        .as_ref()
        .is_none_or(|c| v.loose_cmp(c).unwrap_or_else(|| v.cmp(c)) == wanted);
    if replace {
        *cur = Some(v.clone());
    }
}

/// Linear interpolation between closest ranks (the same definition as NumPy's default).
pub fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    let rank = (p / 100.0).clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

struct Aggregator {
    spec: StatsSpec,
    groups: HashMap<Vec<Value>, Vec<AggState>>,
}

fn bin_value(v: &Value, width: BinWidth) -> Value {
    match (width, v) {
        (BinWidth::Duration(w), v) => match v.as_time() {
            Some(t) => Value::Time(Timestamp::from_nanos(t.as_nanos().div_euclid(w) * w)),
            None => Value::Null,
        },
        (BinWidth::Number(w), Value::Int(i)) if w.fract() == 0.0 => {
            let w = w as i64;
            Value::Int(i.div_euclid(w) * w)
        }
        (BinWidth::Number(w), v) => match v.as_f64() {
            Some(f) => Value::Float((f / w).floor() * w),
            None => Value::Null,
        },
    }
}

impl Aggregator {
    fn new(spec: StatsSpec) -> Self {
        Self {
            spec,
            groups: HashMap::new(),
        }
    }

    fn key_for(keys: &[KeySpec], row: &Row) -> Vec<Value> {
        keys.iter()
            .map(|k| {
                let v = row.get(&k.field).cloned().unwrap_or(Value::Null);
                match k.bin {
                    Some(w) => bin_value(&v, w),
                    None => v,
                }
            })
            .collect()
    }

    fn new_states(aggs: &[AggSpec]) -> Vec<AggState> {
        aggs.iter().map(|a| AggState::new(a.func)).collect()
    }

    fn push(&mut self, row: &Row) {
        let key = Self::key_for(&self.spec.keys, row);
        let states = self
            .groups
            .entry(key)
            .or_insert_with(|| Self::new_states(&self.spec.aggs));
        for (state, spec) in states.iter_mut().zip(&self.spec.aggs) {
            match &spec.field {
                // count() without a field counts rows
                None => state.update(Some(&Value::Bool(true))),
                Some(f) => state.update(row.get(f)),
            }
        }
    }

    fn finish(&mut self) -> Vec<Row> {
        if self.groups.is_empty() && self.spec.keys.is_empty() {
            self.groups
                .insert(Vec::new(), Self::new_states(&self.spec.aggs));
        }
        let mut groups: Vec<_> = std::mem::take(&mut self.groups).into_iter().collect();
        groups.sort_by(|a, b| a.0.cmp(&b.0));
        groups
            .into_iter()
            .map(|(key, states)| {
                let mut row = Row::new();
                for (k, v) in self.spec.keys.iter().zip(key) {
                    row.insert(k.field.clone(), v);
                }
                for (a, s) in self.spec.aggs.iter().zip(states) {
                    row.insert(a.name.clone(), s.result());
                }
                row
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{PlanOptions, compile};

    fn rec(secs: i64, pairs: &[(&str, Value)]) -> LogRecord {
        let mut r = LogRecord::new(Timestamp::from_secs(secs));
        for (k, v) in pairs {
            r.insert(*k, v.clone());
        }
        r
    }

    fn sample() -> Vec<LogRecord> {
        let services = ["api", "web", "worker"];
        (0..30)
            .map(|i| {
                rec(
                    i,
                    &[
                        ("service", services[(i % 3) as usize].into()),
                        ("status", Value::Int(if i % 5 == 0 { 500 } else { 200 })),
                        ("latency", Value::Float(i as f64)),
                        ("level", (if i % 5 == 0 { "error" } else { "info" }).into()),
                        ("message", format!("request {i} Done").into()),
                    ],
                )
            })
            .collect()
    }

    fn run(q: &str) -> QueryResult {
        let opts = PlanOptions {
            now: Timestamp::from_secs(30),
            ..PlanOptions::default()
        };
        execute(compile(q, opts).unwrap(), sample())
    }

    #[test]
    fn filters() {
        assert_eq!(run("level=error").rows.len(), 6);
        assert_eq!(run("status>=500 and service=api").rows.len(), 2);
        assert_eq!(run("status=\"500\"").rows.len(), 6);
        assert_eq!(run("not level=error").rows.len(), 24);
        assert_eq!(run("service in (api, web)").rows.len(), 20);
        assert_eq!(run("service not in (api, web)").rows.len(), 10);
        assert_eq!(run("message ~ \"request 1\\d\"").rows.len(), 10);
        assert_eq!(run("message !~ \"^request\"").rows.len(), 0);
        assert_eq!(run("\"DONE\"").rows.len(), 30);
        assert_eq!(run("exists(trace)").rows.len(), 0);
        assert_eq!(run("trace = null").rows.len(), 30);
        assert_eq!(run("trace != \"x\"").rows.len(), 30);
        assert_eq!(run("_time >= -10s").rows.len(), 10);
        assert_eq!(run("_time < 5").rows.len(), 5);
        assert_eq!(run("latency > 27.5 or latency < 1").rows.len(), 3);
    }

    #[test]
    fn output_columns_for_raw_records() {
        let r = run("status=500 | head 1");
        assert_eq!(
            r.columns,
            vec!["_time", "level", "message", "latency", "service", "status"]
        );
        assert_eq!(r.rows[0][0], Value::Time(Timestamp::from_secs(0)));
    }

    #[test]
    fn stats_by_group() {
        let r = run(
            "* | stats count(), sum(status), avg(latency), min(latency), max(latency), distinct(status) by service",
        );
        assert_eq!(
            r.columns,
            vec![
                "service",
                "count",
                "sum_status",
                "avg_latency",
                "min_latency",
                "max_latency",
                "distinct_status"
            ]
        );
        assert_eq!(r.rows.len(), 3);
        let api = &r.rows[0];
        assert_eq!(api[0], Value::Str("api".into()));
        assert_eq!(api[1], Value::Int(10));
        assert_eq!(api[2], Value::Int(500 * 2 + 200 * 8));
        assert_eq!(api[3], Value::Float(13.5));
        assert_eq!(api[4], Value::Float(0.0));
        assert_eq!(api[5], Value::Float(27.0));
        assert_eq!(api[6], Value::Int(2));
    }

    #[test]
    fn percentiles() {
        let r = run("* | stats p50(latency), p99(latency), p0(latency) as lo, p100(latency)");
        assert_eq!(r.rows[0][0], Value::Float(14.5));
        assert!(matches!(r.rows[0][1], Value::Float(f) if (f - 28.71).abs() < 1e-9));
        assert_eq!(r.rows[0][2], Value::Float(0.0));
        assert_eq!(r.rows[0][3], Value::Float(29.0));
        assert_eq!(percentile_sorted(&[5.0], 99.0), 5.0);
    }

    #[test]
    fn sort_head_tail_fields() {
        let r = run("* | stats count() by service, level | sort -count, service | head 2");
        assert_eq!(r.rows.len(), 2);
        assert_eq!(
            r.rows[0],
            vec![
                Value::Str("api".into()),
                Value::Str("info".into()),
                Value::Int(8)
            ]
        );
        let r = run("* | sort -latency | fields latency | head 3");
        assert_eq!(r.columns, vec!["latency"]);
        assert_eq!(
            r.rows,
            vec![
                vec![Value::Float(29.0)],
                vec![Value::Float(28.0)],
                vec![Value::Float(27.0)]
            ]
        );
        let r = run("* | tail 2 | fields latency");
        assert_eq!(
            r.rows,
            vec![vec![Value::Float(28.0)], vec![Value::Float(29.0)]]
        );
        let r = run("* | head 0");
        assert!(r.rows.is_empty());
        let r = run("* | head 5 | where status=500");
        assert_eq!(r.rows.len(), 1);
    }

    #[test]
    fn head_stops_scanning_early() {
        let r = run("* | head 3");
        assert_eq!(r.stats.records_scanned, 3);
        let r = run("* | sort latency | head 3");
        assert_eq!(r.stats.records_scanned, 30);
    }

    #[test]
    fn time_bins() {
        let r = run("* | stats count() by bin(_time, 10s)");
        assert_eq!(r.rows.len(), 3);
        assert_eq!(
            r.rows[1],
            vec![Value::Time(Timestamp::from_secs(10)), Value::Int(10)]
        );
        let r = run("* | stats count() by bin(latency, 15)");
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[1][0], Value::Float(15.0));
    }

    #[test]
    fn empty_input_aggregates() {
        let r = run("service=nope | stats count(), sum(status), avg(latency)");
        assert_eq!(r.rows, vec![vec![Value::Int(0), Value::Null, Value::Null]]);
        let r = run("service=nope | stats count() by service");
        assert!(r.rows.is_empty());
    }

    #[test]
    fn nulls_sort_last_and_missing_group_keys() {
        let mut recs = sample();
        recs.push(rec(100, &[("latency", Value::Float(1000.0))]));
        let opts = PlanOptions::default();
        let r = execute(
            compile("* | stats count() by service | sort service", opts).unwrap(),
            recs.clone(),
        );
        assert_eq!(r.rows.last().unwrap()[0], Value::Null);
        let r = execute(
            compile("* | stats count() by service | sort -service", opts).unwrap(),
            recs,
        );
        assert_eq!(r.rows.last().unwrap()[0], Value::Null);
    }

    #[test]
    fn max_rows_truncates() {
        let opts = PlanOptions {
            max_rows: Some(4),
            ..PlanOptions::default()
        };
        let r = execute(compile("*", opts).unwrap(), sample());
        assert_eq!(r.rows.len(), 4);
        assert!(r.truncated);
        let r = execute(compile("* | head 4", opts).unwrap(), sample());
        assert!(!r.truncated);
    }

    #[test]
    fn sum_mixed_and_overflow() {
        let recs = vec![
            rec(0, &[("x", Value::Int(i64::MAX))]),
            rec(1, &[("x", Value::Int(1))]),
            rec(2, &[("y", Value::Int(1)), ("z", Value::Str("2.5".into()))]),
            rec(3, &[("y", Value::Float(0.5))]),
        ];
        let r = execute(
            compile("* | stats sum(x), sum(y), sum(z)", PlanOptions::default()).unwrap(),
            recs,
        );
        assert!(matches!(r.rows[0][0], Value::Float(_)));
        assert_eq!(r.rows[0][1], Value::Float(1.5));
        assert_eq!(r.rows[0][2], Value::Float(2.5));
    }

    #[test]
    fn json_objects_skip_nulls() {
        let r = run("* | stats count() by trace");
        let objs = r.to_json_objects();
        assert_eq!(objs.len(), 1);
        assert!(!objs[0].contains_key("trace"));
        assert_eq!(objs[0]["count"], serde_json::json!(30));
    }

    #[test]
    fn unicode_search() {
        let recs = vec![rec(0, &[("message", "Straße GESPERRT".into())])];
        let r = execute(
            compile("\"gesperrt\"", PlanOptions::default()).unwrap(),
            recs.clone(),
        );
        assert_eq!(r.rows.len(), 1);
        let r = execute(
            compile("\"STRASSE\"", PlanOptions::default()).unwrap(),
            recs,
        );
        assert_eq!(r.rows.len(), 0);
    }
}
