//! Line parsers for the supported log formats.

mod combined;
mod json;
mod logfmt;

use std::fmt;
use std::str::FromStr;

use crate::record::LogRecord;
use crate::time::Timestamp;

pub use combined::parse_combined;
pub use json::parse_json;
pub use logfmt::{encode_logfmt, parse_logfmt, parse_logfmt_pairs};

/// Input formats understood by [`LineParser`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Format {
    /// Detect per line (JSON object, combined access log, otherwise logfmt).
    #[default]
    Auto,
    Json,
    Logfmt,
    /// Apache/Nginx "combined" access logs; the shorter "common" format is also accepted.
    Combined,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Auto => "auto",
            Format::Json => "json",
            Format::Logfmt => "logfmt",
            Format::Combined => "combined",
        }
    }

    /// Guesses the format of a single line.
    ///
    /// ```
    /// use logq_core::Format;
    /// assert_eq!(Format::detect(r#"{"level":"info"}"#), Format::Json);
    /// assert_eq!(Format::detect("level=info msg=hi"), Format::Logfmt);
    /// assert_eq!(
    ///     Format::detect(r#"1.2.3.4 - - [10/Oct/2000:13:55:36 -0700] "GET / HTTP/1.0" 200 1"#),
    ///     Format::Combined
    /// );
    /// ```
    pub fn detect(line: &str) -> Format {
        let t = line.trim_start();
        if t.starts_with('{') {
            return Format::Json;
        }
        if combined::looks_like_clf(t) {
            return Format::Combined;
        }
        Format::Logfmt
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Format {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Format::Auto),
            "json" | "ndjson" | "jsonl" => Ok(Format::Json),
            "logfmt" => Ok(Format::Logfmt),
            "combined" | "clf" | "common" | "apache" | "nginx" => Ok(Format::Combined),
            other => Err(format!(
                "unknown format {other:?} (expected auto, json, logfmt or combined)"
            )),
        }
    }
}

/// A failure to parse one line. `column` is a 0-based byte offset into the line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{format} parse error at column {column}: {message}")]
pub struct ParseError {
    pub format: Format,
    pub column: usize,
    pub message: String,
}

impl ParseError {
    pub(crate) fn new(format: Format, column: usize, message: impl Into<String>) -> Self {
        Self {
            format,
            column,
            message: message.into(),
        }
    }
}

/// Parses lines in a fixed or auto-detected format.
///
/// Records without a usable timestamp get `default_time` (typically the ingest time).
#[derive(Debug, Clone, Copy)]
pub struct LineParser {
    pub format: Format,
    pub default_time: Timestamp,
}

impl LineParser {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            default_time: Timestamp::now(),
        }
    }

    pub fn with_default_time(mut self, ts: Timestamp) -> Self {
        self.default_time = ts;
        self
    }

    /// Parses a single line. Blank lines yield `Ok(None)`.
    pub fn parse(&self, line: &str) -> Result<Option<LogRecord>, ParseError> {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            return Ok(None);
        }
        let format = match self.format {
            Format::Auto => Format::detect(line),
            f => f,
        };
        let rec = match format {
            Format::Json => parse_json(line, self.default_time)?,
            Format::Logfmt => parse_logfmt(line, self.default_time)?,
            Format::Combined | Format::Auto => parse_combined(line)?,
        };
        Ok(Some(rec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;

    #[test]
    fn format_from_str() {
        assert_eq!("NDJSON".parse::<Format>().unwrap(), Format::Json);
        assert_eq!("nginx".parse::<Format>().unwrap(), Format::Combined);
        assert!("xml".parse::<Format>().is_err());
    }

    #[test]
    fn auto_detects_each_line() {
        let p = LineParser::new(Format::Auto).with_default_time(Timestamp::EPOCH);
        let a = p
            .parse(r#"{"level":"error","status":500}"#)
            .unwrap()
            .unwrap();
        assert_eq!(a.fields["status"], Value::Int(500));
        let b = p.parse("level=error status=500\n").unwrap().unwrap();
        assert_eq!(b.fields["status"], Value::Int(500));
        let c = p
            .parse(
                r#"10.0.0.1 - - [10/Oct/2000:13:55:36 +0000] "GET /x HTTP/1.1" 503 12 "-" "curl""#,
            )
            .unwrap()
            .unwrap();
        assert_eq!(c.fields["status"], Value::Int(503));
        assert!(p.parse("   \r\n").unwrap().is_none());
    }

    #[test]
    fn errors_carry_format_and_column() {
        let p = LineParser::new(Format::Json);
        let err = p.parse("{\"a\": }").unwrap_err();
        assert_eq!(err.format, Format::Json);
        assert!(err.to_string().contains("json parse error"));
    }
}
