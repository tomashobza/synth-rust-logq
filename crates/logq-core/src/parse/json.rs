use std::collections::BTreeMap;

use super::{Format, ParseError};
use crate::record::LogRecord;
use crate::time::Timestamp;
use crate::value::Value;

// note: bounded so a hostile deeply nested document cannot blow up the key space
const MAX_FLATTEN_DEPTH: usize = 8;

/// Parses one JSON object per line. Nested objects are flattened into dotted keys
/// (`{"http":{"status":200}}` becomes `http.status`); arrays are kept as JSON text.
pub fn parse_json(line: &str, default_time: Timestamp) -> Result<LogRecord, ParseError> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| {
        let column = line
            .lines()
            .take(e.line().saturating_sub(1))
            .map(|l| l.len() + 1)
            .sum::<usize>()
            + e.column().saturating_sub(1);
        ParseError::new(Format::Json, column, e.to_string())
    })?;
    let serde_json::Value::Object(obj) = value else {
        return Err(ParseError::new(
            Format::Json,
            0,
            "expected a JSON object per line",
        ));
    };
    let mut fields = BTreeMap::new();
    flatten(&mut fields, String::new(), &obj, 0);
    Ok(LogRecord::normalize(fields, default_time))
}

fn flatten(
    out: &mut BTreeMap<String, Value>,
    prefix: String,
    obj: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
) {
    for (k, v) in obj {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            serde_json::Value::Object(inner) if depth < MAX_FLATTEN_DEPTH && !inner.is_empty() => {
                flatten(out, key, inner, depth + 1);
            }
            other => {
                out.insert(key, Value::from_json(other));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_object() {
        let r = parse_json(
            r#"{"timestamp":"2024-05-01T10:00:00Z","level":"ERROR","msg":"boom","status":503,"latency":0.25,"ok":false,"trace":null}"#,
            Timestamp::EPOCH,
        )
        .unwrap();
        assert_eq!(r.timestamp.to_rfc3339(), "2024-05-01T10:00:00Z");
        assert_eq!(r.fields["level"], Value::Str("error".into()));
        assert_eq!(r.fields["message"], Value::Str("boom".into()));
        assert_eq!(r.fields["status"], Value::Int(503));
        assert_eq!(r.fields["latency"], Value::Float(0.25));
        assert_eq!(r.fields["ok"], Value::Bool(false));
        assert_eq!(r.fields["trace"], Value::Null);
    }

    #[test]
    fn nested_objects_flatten() {
        let r = parse_json(
            r#"{"http":{"req":{"method":"GET"},"status":200},"tags":["a","b"],"empty":{}}"#,
            Timestamp::EPOCH,
        )
        .unwrap();
        assert_eq!(r.fields["http.req.method"], Value::Str("GET".into()));
        assert_eq!(r.fields["http.status"], Value::Int(200));
        assert_eq!(r.fields["tags"], Value::Str(r#"["a","b"]"#.into()));
        assert_eq!(r.fields["empty"], Value::Str("{}".into()));
    }

    #[test]
    fn epoch_timestamps() {
        let r = parse_json(r#"{"ts":1700000000.5}"#, Timestamp::EPOCH).unwrap();
        assert_eq!(r.timestamp.to_rfc3339(), "2023-11-14T22:13:20.500Z");
        let r = parse_json(r#"{"@timestamp":1700000000000}"#, Timestamp::EPOCH).unwrap();
        assert_eq!(r.timestamp.as_secs(), 1_700_000_000);
    }

    #[test]
    fn missing_timestamp_uses_default() {
        let r = parse_json(r#"{"a":1}"#, Timestamp::from_secs(5)).unwrap();
        assert_eq!(r.timestamp, Timestamp::from_secs(5));
    }

    #[test]
    fn rejects_non_objects_and_bad_json() {
        assert!(parse_json("[1,2]", Timestamp::EPOCH).is_err());
        assert!(parse_json("\"str\"", Timestamp::EPOCH).is_err());
        let err = parse_json(r#"{"a": tru}"#, Timestamp::EPOCH).unwrap_err();
        assert!(err.column >= 6, "column {}", err.column);
    }

    #[test]
    fn depth_is_bounded() {
        let mut line = String::new();
        for _ in 0..12 {
            line.push_str("{\"a\":");
        }
        line.push('1');
        for _ in 0..12 {
            line.push('}');
        }
        let r = parse_json(&line, Timestamp::EPOCH).unwrap();
        assert_eq!(r.fields.len(), 1);
        let key = r.fields.keys().next().unwrap();
        assert_eq!(key.matches('a').count(), MAX_FLATTEN_DEPTH + 1);
    }
}
