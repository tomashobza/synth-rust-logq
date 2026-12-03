//! Result rendering: aligned tables, JSON, NDJSON, CSV and one-line record summaries.

use std::io::{self, Write};

use clap::ValueEnum;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
    Ndjson,
    Csv,
}

/// Tabular data in display form, shared by local and remote query paths.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Table {
    pub fn from_result(r: &logq_query::QueryResult) -> Self {
        Self {
            columns: r.columns.clone(),
            rows: r
                .rows
                .iter()
                .map(|row| row.iter().map(logq_core::Value::to_json).collect())
                .collect(),
        }
    }

    fn objects(&self) -> impl Iterator<Item = Map<String, Value>> + '_ {
        self.rows.iter().map(|row| {
            self.columns
                .iter()
                .zip(row)
                .filter(|(_, v)| !v.is_null())
                .map(|(c, v)| (c.clone(), v.clone()))
                .collect()
        })
    }
}

const MAX_CELL: usize = 60;

fn cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.replace(['\n', '\t'], " "),
        other => other.to_string(),
    }
}

fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(width - 1).collect();
        out.push('…');
        out
    }
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

pub fn write_table(out: &mut impl Write, t: &Table, format: OutputFormat) -> io::Result<()> {
    match format {
        OutputFormat::Table => {
            let cells: Vec<Vec<String>> = t
                .rows
                .iter()
                .map(|r| r.iter().map(|v| truncate(&cell(v), MAX_CELL)).collect())
                .collect();
            let mut widths: Vec<usize> = t.columns.iter().map(|c| c.chars().count()).collect();
            for row in &cells {
                for (w, c) in widths.iter_mut().zip(row) {
                    *w = (*w).max(c.chars().count());
                }
            }
            let line = |out: &mut dyn Write, vals: &[String]| -> io::Result<()> {
                let parts: Vec<String> = vals
                    .iter()
                    .zip(&widths)
                    .map(|(v, w)| format!("{v:<w$}"))
                    .collect();
                writeln!(out, "{}", parts.join("  ").trim_end())
            };
            line(out, &t.columns)?;
            let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
            line(out, &sep)?;
            for row in &cells {
                line(out, row)?;
            }
            Ok(())
        }
        OutputFormat::Json => {
            let objs: Vec<Value> = t.objects().map(Value::Object).collect();
            serde_json::to_writer_pretty(&mut *out, &objs)?;
            writeln!(out)
        }
        OutputFormat::Ndjson => {
            for o in t.objects() {
                serde_json::to_writer(&mut *out, &o)?;
                writeln!(out)?;
            }
            Ok(())
        }
        OutputFormat::Csv => {
            let header: Vec<String> = t.columns.iter().map(|c| csv_field(c)).collect();
            writeln!(out, "{}", header.join(","))?;
            for row in &t.rows {
                let vals: Vec<String> = row.iter().map(|v| csv_field(&cell(v))).collect();
                writeln!(out, "{}", vals.join(","))?;
            }
            Ok(())
        }
    }
}

/// `2024-05-01T10:00:00Z ERROR [api] message key=value ...` for streaming output.
pub fn pretty_record(obj: &Map<String, Value>) -> String {
    let get = |k: &str| obj.get(k).map(cell).unwrap_or_default();
    let mut line = get("_time");
    let level = get("level");
    if !level.is_empty() {
        line.push_str(&format!(" {:<5}", level.to_uppercase()));
    }
    let service = get("service");
    if !service.is_empty() {
        line.push_str(&format!(" [{service}]"));
    }
    let message = get("message");
    if !message.is_empty() {
        line.push(' ');
        line.push_str(&message);
    }
    let rest: Vec<(String, String)> = obj
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "_time" | "level" | "service" | "message"))
        .map(|(k, v)| (k.clone(), cell(v)))
        .collect();
    if !rest.is_empty() {
        line.push(' ');
        line.push_str(&logq_core::parse::encode_logfmt(&rest));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Table {
        Table {
            columns: vec!["service".into(), "count".into(), "note".into()],
            rows: vec![
                vec![json!("api"), json!(12), json!(null)],
                vec![json!("billing, eu"), json!(3), json!("say \"hi\"")],
            ],
        }
    }

    fn render(format: OutputFormat) -> String {
        let mut buf = Vec::new();
        write_table(&mut buf, &sample(), format).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn table() {
        assert_eq!(
            render(OutputFormat::Table),
            "service      count  note\n-----------  -----  --------\napi          12\nbilling, eu  3      say \"hi\"\n"
        );
    }

    #[test]
    fn csv() {
        assert_eq!(
            render(OutputFormat::Csv),
            "service,count,note\napi,12,\n\"billing, eu\",3,\"say \"\"hi\"\"\"\n"
        );
    }

    #[test]
    fn ndjson_skips_nulls() {
        assert_eq!(
            render(OutputFormat::Ndjson),
            "{\"count\":12,\"service\":\"api\"}\n{\"count\":3,\"note\":\"say \\\"hi\\\"\",\"service\":\"billing, eu\"}\n"
        );
        let parsed: Value = serde_json::from_str(&render(OutputFormat::Json)).unwrap();
        assert_eq!(parsed[0]["count"], 12);
    }

    #[test]
    fn long_cells_are_truncated() {
        let long = "x".repeat(100);
        assert_eq!(truncate(&long, 10).chars().count(), 10);
        assert!(truncate(&long, 10).ends_with('…'));
    }

    #[test]
    fn pretty_lines() {
        let obj = json!({"_time": "2024-01-01T00:00:00Z", "level": "error", "service": "api", "message": "boom", "status": 500});
        assert_eq!(
            pretty_record(obj.as_object().unwrap()),
            "2024-01-01T00:00:00Z ERROR [api] boom status=500"
        );
    }
}
