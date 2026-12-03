//! `logq tail`: filter a log file and optionally follow it as it grows.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use logq_core::{LineParser, LogRecord, TIME_FIELD, Value};
use logq_query::ast::Stage;
use logq_query::exec::Row;
use logq_query::plan::OpSpec;
use logq_query::{PlanOptions, Predicate, QueryError, Span};
use serde_json::Map;

use crate::output::pretty_record;

const POLL: Duration = Duration::from_millis(200);

/// The streaming subset of a query: a filter plus `where` and `fields` stages.
#[derive(Debug)]
pub struct TailFilter {
    filter: Option<Predicate>,
    ops: Vec<OpSpec>,
}

impl TailFilter {
    pub fn compile(src: Option<&str>) -> Result<Self, QueryError> {
        let Some(src) = src else {
            return Ok(Self {
                filter: None,
                ops: Vec::new(),
            });
        };
        let query = logq_query::parse(src)?;
        if let Some(bad) = query
            .stages
            .iter()
            .find(|s| !matches!(s, Stage::Where(_) | Stage::Fields(_)))
        {
            let name = bad.to_string();
            let name = name
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned();
            let at = src
                .find(&format!("| {name}"))
                .or_else(|| src.find(&name))
                .unwrap_or(0);
            return Err(QueryError::new(
                format!("`{name}` needs the whole input and cannot be used with tail"),
                Span::new(at, src.len()),
            )
            .with_help(
                "tail supports filters, `where` and `fields`; use `logq query` for aggregations",
            ));
        }
        let plan = logq_query::plan(query, PlanOptions::default())?;
        Ok(Self {
            filter: plan.filter,
            ops: plan.ops,
        })
    }

    /// Returns the output row for `rec`, or `None` if it is filtered out.
    pub fn apply(&self, rec: &LogRecord) -> Option<Map<String, serde_json::Value>> {
        if let Some(f) = &self.filter
            && !f.eval(rec)
        {
            return None;
        }
        let mut row: Row = rec.fields.clone();
        row.insert(TIME_FIELD.to_owned(), Value::Time(rec.timestamp));
        for op in &self.ops {
            match op {
                OpSpec::Where(p) => {
                    if !p.eval(&row) {
                        return None;
                    }
                }
                OpSpec::Fields(names) => {
                    row = names
                        .iter()
                        .filter_map(|n| row.get(n).map(|v| (n.clone(), v.clone())))
                        .collect();
                }
                _ => unreachable!("rejected in compile"),
            }
        }
        Some(
            row.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, v.to_json()))
                .collect(),
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TailOptions {
    pub lines: usize,
    pub follow: bool,
    pub pretty: bool,
}

struct Printer<'a, W: Write> {
    out: &'a mut W,
    pretty: bool,
    parse_errors: u64,
}

impl<W: Write> Printer<'_, W> {
    fn print(&mut self, obj: &Map<String, serde_json::Value>) -> std::io::Result<()> {
        if self.pretty {
            writeln!(self.out, "{}", pretty_record(obj))
        } else {
            serde_json::to_writer(&mut *self.out, obj)?;
            writeln!(self.out)
        }
    }
}

fn matches(
    parser: &LineParser,
    filter: &TailFilter,
    line: &str,
    errors: &mut u64,
) -> Option<Map<String, serde_json::Value>> {
    match parser.parse(line) {
        Ok(Some(rec)) => filter.apply(&rec),
        Ok(None) => None,
        Err(_) => {
            *errors += 1;
            None
        }
    }
}

pub fn run(
    path: &Path,
    parser: LineParser,
    filter: &TailFilter,
    opts: TailOptions,
    out: &mut impl Write,
) -> anyhow::Result<u64> {
    let mut file = File::open(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let mut printer = Printer {
        out,
        pretty: opts.pretty,
        parse_errors: 0,
    };

    // shortcut: the initial pass reads the whole file; seek backwards in chunks if
    // tailing multi-gigabyte files becomes common
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    let mut pos = content.len() as u64;
    let text = String::from_utf8_lossy(&content);
    let complete = match text.rfind('\n') {
        Some(i) if opts.follow => &text[..=i],
        _ => &text[..],
    };
    if opts.follow {
        pos = complete.len() as u64;
    }
    let mut last: VecDeque<Map<String, serde_json::Value>> = VecDeque::new();
    for line in complete.lines() {
        if let Some(obj) = matches(&parser, filter, line, &mut printer.parse_errors) {
            if last.len() == opts.lines {
                last.pop_front();
            }
            if opts.lines > 0 {
                last.push_back(obj);
            }
        }
    }
    for obj in &last {
        printer.print(obj)?;
    }
    printer.out.flush()?;
    if !opts.follow {
        return Ok(printer.parse_errors);
    }

    let mut pending = String::new();
    loop {
        std::thread::sleep(POLL);
        let len = std::fs::metadata(path)?.len();
        if len < pos {
            eprintln!(
                "logq: {} was truncated, reading from the start",
                path.display()
            );
            file = File::open(path)?;
            pos = 0;
            pending.clear();
        }
        if len == pos {
            continue;
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut chunk = Vec::new();
        Read::by_ref(&mut file)
            .take(len - pos)
            .read_to_end(&mut chunk)?;
        pos += chunk.len() as u64;
        pending.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(i) = pending.find('\n') {
            let line: String = pending.drain(..=i).collect();
            if let Some(obj) = matches(&parser, filter, &line, &mut printer.parse_errors) {
                printer.print(&obj)?;
            }
        }
        printer.out.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logq_core::{Format, Timestamp};

    fn rec() -> LogRecord {
        LogRecord::new(Timestamp::EPOCH)
            .with("level", "error")
            .with("status", Value::Int(500))
            .with("service", "api")
    }

    #[test]
    fn filter_and_fields() {
        let f = TailFilter::compile(Some(
            "level=error | where status>=500 | fields service, status",
        ))
        .unwrap();
        let out = f.apply(&rec()).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out["service"], "api");
        let f = TailFilter::compile(Some("level=info")).unwrap();
        assert!(f.apply(&rec()).is_none());
        assert!(TailFilter::compile(None).unwrap().apply(&rec()).is_some());
    }

    #[test]
    fn blocking_stages_are_rejected() {
        let src = "level=error | stats count()";
        let err = TailFilter::compile(Some(src)).unwrap_err();
        assert!(err.message.contains("`stats`"), "{}", err.message);
        assert_eq!(err.span.start, 12);
    }

    #[test]
    fn last_n_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let body: String = (0..10)
            .map(|i| {
                format!(
                    "level={} i={i}\n",
                    if i % 2 == 0 { "error" } else { "info" }
                )
            })
            .collect();
        std::fs::write(&path, body + "garbage \"\n").unwrap();
        let filter = TailFilter::compile(Some("level=error")).unwrap();
        let mut out = Vec::new();
        let errors = run(
            &path,
            LineParser::new(Format::Logfmt),
            &filter,
            TailOptions {
                lines: 2,
                follow: false,
                pretty: false,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(errors, 1);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"i\":6"));
        assert!(lines[1].contains("\"i\":8"));
    }
}
