use std::collections::BTreeMap;

use super::{Format, ParseError};
use crate::record::LogRecord;
use crate::time::Timestamp;
use crate::value::Value;

/// Parses a logfmt line into raw key/value pairs, preserving order and duplicates.
/// A bare `key` without `=` yields `None` as its value.
///
/// ```
/// use logq_core::parse::parse_logfmt_pairs;
/// let pairs = parse_logfmt_pairs(r#"a=1 msg="hello world" debug"#).unwrap();
/// assert_eq!(pairs[1], ("msg".to_string(), Some("hello world".to_string())));
/// assert_eq!(pairs[2], ("debug".to_string(), None));
/// ```
pub fn parse_logfmt_pairs(line: &str) -> Result<Vec<(String, Option<String>)>, ParseError> {
    let b = line.as_bytes();
    let mut pos = 0;
    let mut out = Vec::new();
    loop {
        while pos < b.len() && b[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= b.len() {
            break;
        }
        let key_start = pos;
        while pos < b.len() && is_key_byte(b[pos]) {
            pos += 1;
        }
        if pos == key_start {
            let what = if b[pos] == b'=' {
                "empty key before '='"
            } else {
                "unexpected quote in key"
            };
            return Err(ParseError::new(Format::Logfmt, pos, what));
        }
        let key = line[key_start..pos].to_owned();
        if pos >= b.len() || b[pos].is_ascii_whitespace() {
            out.push((key, None));
            continue;
        }
        if b[pos] != b'=' {
            return Err(ParseError::new(
                Format::Logfmt,
                pos,
                "unexpected quote in key",
            ));
        }
        pos += 1;
        if pos < b.len() && b[pos] == b'"' {
            let quote_at = pos;
            pos += 1;
            let mut val = String::new();
            let mut seg_start = pos;
            loop {
                match b.get(pos) {
                    None => {
                        return Err(ParseError::new(
                            Format::Logfmt,
                            quote_at,
                            "unterminated quoted value",
                        ));
                    }
                    Some(b'"') => {
                        val.push_str(&line[seg_start..pos]);
                        pos += 1;
                        break;
                    }
                    Some(b'\\') => {
                        val.push_str(&line[seg_start..pos]);
                        match b.get(pos + 1) {
                            Some(b'"') => val.push('"'),
                            Some(b'\\') => val.push('\\'),
                            Some(b'n') => val.push('\n'),
                            Some(b't') => val.push('\t'),
                            Some(b'r') => val.push('\r'),
                            None => {
                                return Err(ParseError::new(
                                    Format::Logfmt,
                                    quote_at,
                                    "unterminated quoted value",
                                ));
                            }
                            Some(_) => {
                                // unknown escapes are kept verbatim, like most logfmt readers
                                val.push('\\');
                                pos += 1;
                                seg_start = pos;
                                continue;
                            }
                        }
                        pos += 2;
                        seg_start = pos;
                    }
                    Some(_) => pos += 1,
                }
            }
            if pos < b.len() && !b[pos].is_ascii_whitespace() {
                return Err(ParseError::new(
                    Format::Logfmt,
                    pos,
                    "expected whitespace after quoted value",
                ));
            }
            out.push((key, Some(val)));
        } else {
            let start = pos;
            while pos < b.len() && !b[pos].is_ascii_whitespace() {
                if b[pos] == b'"' {
                    return Err(ParseError::new(
                        Format::Logfmt,
                        pos,
                        "unexpected quote in unquoted value",
                    ));
                }
                pos += 1;
            }
            out.push((key, Some(line[start..pos].to_owned())));
        }
    }
    Ok(out)
}

fn is_key_byte(c: u8) -> bool {
    c > b' ' && c != b'=' && c != b'"' && c != 0x7f
}

/// Parses a logfmt line into a record. Values are type-inferred, bare keys become `true`,
/// and duplicate keys keep the last value.
pub fn parse_logfmt(line: &str, default_time: Timestamp) -> Result<LogRecord, ParseError> {
    let pairs = parse_logfmt_pairs(line)?;
    if pairs.is_empty() {
        return Err(ParseError::new(
            Format::Logfmt,
            0,
            "no key=value pairs found",
        ));
    }
    let mut fields = BTreeMap::new();
    for (k, v) in pairs {
        let value = match v {
            None => Value::Bool(true),
            Some(s) => Value::infer(&s),
        };
        fields.insert(k, value);
    }
    Ok(LogRecord::normalize(fields, default_time))
}

/// Encodes pairs as logfmt, quoting values only when required.
///
/// Keys must be non-empty and free of whitespace, `=` and `"`; such keys are
/// produced by every parser in this crate.
pub fn encode_logfmt<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(k.as_ref());
        out.push('=');
        let v = v.as_ref();
        let needs_quotes = v.is_empty()
            || v.chars()
                .any(|c| c.is_whitespace() || c == '=' || c == '"' || c == '\\' || c.is_control());
        if needs_quotes {
            out.push('"');
            for c in v.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\t' => out.push_str("\\t"),
                    '\r' => out.push_str("\\r"),
                    c => out.push(c),
                }
            }
            out.push('"');
        } else {
            out.push_str(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typical_line() {
        let r = parse_logfmt(
            r#"time=2024-01-01T00:00:00Z level=warn service=api msg="slow request" duration_ms=1520 cached"#,
            Timestamp::EPOCH,
        )
        .unwrap();
        assert_eq!(r.timestamp.to_rfc3339(), "2024-01-01T00:00:00Z");
        assert_eq!(r.fields["level"], Value::Str("warn".into()));
        assert_eq!(r.fields["message"], Value::Str("slow request".into()));
        assert_eq!(r.fields["duration_ms"], Value::Int(1520));
        assert_eq!(r.fields["cached"], Value::Bool(true));
    }

    #[test]
    fn escapes() {
        let pairs = parse_logfmt_pairs(r#"a="x \"y\" \\ z\n" b="\q""#).unwrap();
        assert_eq!(pairs[0].1.as_deref(), Some("x \"y\" \\ z\n"));
        assert_eq!(pairs[1].1.as_deref(), Some("\\q"));
    }

    #[test]
    fn empty_values() {
        let pairs = parse_logfmt_pairs(r#"a= b="" c"#).unwrap();
        assert_eq!(pairs[0].1.as_deref(), Some(""));
        assert_eq!(pairs[1].1.as_deref(), Some(""));
        assert_eq!(pairs[2].1, None);
    }

    #[test]
    fn errors_point_at_problem() {
        let e = parse_logfmt_pairs(r#"a=1 b="unterminated"#).unwrap_err();
        assert_eq!(e.column, 6);
        assert!(e.message.contains("unterminated"));
        let e = parse_logfmt_pairs("a=1 =2").unwrap_err();
        assert_eq!(e.column, 4);
        let e = parse_logfmt_pairs(r#"a="x"y"#).unwrap_err();
        assert_eq!(e.column, 5);
        let e = parse_logfmt_pairs(r#"a=x"y"#).unwrap_err();
        assert_eq!(e.column, 3);
        assert!(parse_logfmt("   ", Timestamp::EPOCH).is_err());
    }

    #[test]
    fn duplicate_keys_last_wins() {
        let r = parse_logfmt("a=1 a=2", Timestamp::EPOCH).unwrap();
        assert_eq!(r.fields["a"], Value::Int(2));
    }

    #[test]
    fn encode_quotes_when_needed() {
        let s = encode_logfmt(&[("a", "plain"), ("b", "two words"), ("c", ""), ("d", "q\"")]);
        assert_eq!(s, r#"a=plain b="two words" c="" d="q\"""#);
    }
}
