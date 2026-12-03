//! Apache / Nginx access logs.
//!
//! Combined: `%h %l %u [%t] "%r" %>s %b "%{Referer}i" "%{User-agent}i"`.
//! Common is the same without the last two fields. Extra trailing fields that Nginx
//! setups often append (upstream time, X-Forwarded-For) are kept as `extra`.

use std::collections::BTreeMap;

use super::{Format, ParseError};
use crate::record::{LEVEL_FIELD, LogRecord};
use crate::time::Timestamp;
use crate::value::Value;

pub(crate) fn looks_like_clf(line: &str) -> bool {
    let Some(open) = line.find(" [") else {
        return false;
    };
    let Some(close) = line[open..].find(']') else {
        return false;
    };
    let head = &line[..open];
    head.split(' ').count() == 3 && Timestamp::parse_clf(&line[open + 2..open + close]).is_ok()
}

struct Scanner<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn err(&self, msg: &str) -> ParseError {
        ParseError::new(Format::Combined, self.pos, msg)
    }

    fn skip_spaces(&mut self) {
        while self.s.as_bytes().get(self.pos) == Some(&b' ') {
            self.pos += 1;
        }
    }

    fn at_end(&self) -> bool {
        self.pos >= self.s.len()
    }

    fn word(&mut self, what: &str) -> Result<&'a str, ParseError> {
        self.skip_spaces();
        let start = self.pos;
        while self.pos < self.s.len() && self.s.as_bytes()[self.pos] != b' ' {
            self.pos += 1;
        }
        if start == self.pos {
            return Err(self.err(&format!("expected {what}")));
        }
        Ok(&self.s[start..self.pos])
    }

    fn bracketed(&mut self) -> Result<&'a str, ParseError> {
        self.skip_spaces();
        if self.s.as_bytes().get(self.pos) != Some(&b'[') {
            return Err(self.err("expected '[' before timestamp"));
        }
        let start = self.pos + 1;
        let Some(len) = self.s[start..].find(']') else {
            return Err(self.err("unterminated '[' timestamp"));
        };
        self.pos = start + len + 1;
        Ok(&self.s[start..start + len])
    }

    fn quoted(&mut self, what: &str) -> Result<String, ParseError> {
        self.skip_spaces();
        let b = self.s.as_bytes();
        if b.get(self.pos) != Some(&b'"') {
            return Err(self.err(&format!("expected quoted {what}")));
        }
        let open = self.pos;
        self.pos += 1;
        let mut out = String::new();
        let mut seg = self.pos;
        loop {
            match b.get(self.pos) {
                None => {
                    return Err(ParseError::new(
                        Format::Combined,
                        open,
                        format!("unterminated quoted {what}"),
                    ));
                }
                Some(b'"') => {
                    out.push_str(&self.s[seg..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') if matches!(b.get(self.pos + 1), Some(b'"' | b'\\')) => {
                    out.push_str(&self.s[seg..self.pos]);
                    out.push(char::from(b[self.pos + 1]));
                    self.pos += 2;
                    seg = self.pos;
                }
                Some(_) => self.pos += 1,
            }
        }
    }
}

fn dash_or<'a>(s: &'a str) -> Option<&'a str> {
    (s != "-" && !s.is_empty()).then_some(s)
}

/// Parses one combined/common access log line.
///
/// The level is derived from the status code (5xx error, 4xx warn, otherwise info) so
/// access logs can be queried alongside application logs.
pub fn parse_combined(line: &str) -> Result<LogRecord, ParseError> {
    let mut sc = Scanner { s: line, pos: 0 };
    let mut fields = BTreeMap::new();
    let host = sc.word("remote host")?;
    fields.insert("remote_addr".to_owned(), Value::Str(host.to_owned()));
    if let Some(ident) = dash_or(sc.word("ident")?) {
        fields.insert("ident".to_owned(), Value::Str(ident.to_owned()));
    }
    if let Some(user) = dash_or(sc.word("remote user")?) {
        fields.insert("remote_user".to_owned(), Value::Str(user.to_owned()));
    }
    sc.skip_spaces();
    let ts_pos = sc.pos;
    let ts_raw = sc.bracketed()?;
    let timestamp = Timestamp::parse_clf(ts_raw)
        .map_err(|e| ParseError::new(Format::Combined, ts_pos + 1, e.reason))?;

    let request = sc.quoted("request line")?;
    let mut parts = request.splitn(3, ' ');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(method), Some(target), proto)
            if !method.is_empty() && method.bytes().all(|c| c.is_ascii_uppercase()) =>
        {
            fields.insert("method".to_owned(), Value::Str(method.to_owned()));
            let (path, query) = match target.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (target, None),
            };
            fields.insert("path".to_owned(), Value::Str(path.to_owned()));
            if let Some(q) = query {
                fields.insert("query".to_owned(), Value::Str(q.to_owned()));
            }
            if let Some(proto) = proto {
                fields.insert("protocol".to_owned(), Value::Str(proto.to_owned()));
            }
        }
        // note: scanners and TLS probes produce request lines like "-" or raw bytes
        _ => {
            fields.insert("request".to_owned(), Value::Str(request.clone()));
        }
    }

    let status_pos = {
        sc.skip_spaces();
        sc.pos
    };
    let status: i64 = sc.word("status code")?.parse().map_err(|_| {
        ParseError::new(Format::Combined, status_pos, "status code is not a number")
    })?;
    if !(100..=999).contains(&status) {
        return Err(ParseError::new(
            Format::Combined,
            status_pos,
            "status code out of range",
        ));
    }
    fields.insert("status".to_owned(), Value::Int(status));

    let bytes_pos = {
        sc.skip_spaces();
        sc.pos
    };
    let bytes_raw = sc.word("response size")?;
    let bytes = if bytes_raw == "-" {
        0
    } else {
        bytes_raw.parse::<i64>().map_err(|_| {
            ParseError::new(Format::Combined, bytes_pos, "response size is not a number")
        })?
    };
    fields.insert("bytes".to_owned(), Value::Int(bytes));

    sc.skip_spaces();
    if !sc.at_end() {
        let referer = sc.quoted("referer")?;
        if let Some(r) = dash_or(&referer) {
            fields.insert("referer".to_owned(), Value::Str(r.to_owned()));
        }
        let ua = sc.quoted("user agent")?;
        if let Some(ua) = dash_or(&ua) {
            fields.insert("user_agent".to_owned(), Value::Str(ua.to_owned()));
        }
        sc.skip_spaces();
        if !sc.at_end() {
            fields.insert(
                "extra".to_owned(),
                Value::Str(line[sc.pos..].trim().to_owned()),
            );
        }
    }

    let level = match status {
        500.. => "error",
        400..=499 => "warn",
        _ => "info",
    };
    fields.insert(LEVEL_FIELD.to_owned(), Value::Str(level.to_owned()));
    Ok(LogRecord { timestamp, fields })
}

#[cfg(test)]
mod tests {
    use super::*;

    const APACHE: &str = r#"127.0.0.1 - frank [10/Oct/2000:13:55:36 -0700] "GET /apache_pb.gif?x=1 HTTP/1.0" 200 2326 "http://www.example.com/start.html" "Mozilla/4.08 [en] (Win98; I ;Nav)""#;

    #[test]
    fn apache_combined() {
        let r = parse_combined(APACHE).unwrap();
        assert_eq!(r.timestamp.to_rfc3339(), "2000-10-10T20:55:36Z");
        assert_eq!(r.fields["remote_addr"], Value::Str("127.0.0.1".into()));
        assert_eq!(r.fields["remote_user"], Value::Str("frank".into()));
        assert!(!r.fields.contains_key("ident"));
        assert_eq!(r.fields["method"], Value::Str("GET".into()));
        assert_eq!(r.fields["path"], Value::Str("/apache_pb.gif".into()));
        assert_eq!(r.fields["query"], Value::Str("x=1".into()));
        assert_eq!(r.fields["protocol"], Value::Str("HTTP/1.0".into()));
        assert_eq!(r.fields["status"], Value::Int(200));
        assert_eq!(r.fields["bytes"], Value::Int(2326));
        assert_eq!(
            r.fields["user_agent"],
            Value::Str("Mozilla/4.08 [en] (Win98; I ;Nav)".into())
        );
        assert_eq!(r.fields["level"], Value::Str("info".into()));
    }

    #[test]
    fn common_format_and_dash_bytes() {
        let r = parse_combined(
            r#"10.1.1.1 - - [01/Feb/2024:00:00:00 +0000] "POST /api HTTP/2.0" 502 -"#,
        )
        .unwrap();
        assert_eq!(r.fields["bytes"], Value::Int(0));
        assert_eq!(r.fields["level"], Value::Str("error".into()));
        assert!(!r.fields.contains_key("referer"));
    }

    #[test]
    fn nginx_extras_and_escaped_quotes() {
        let r = parse_combined(
            r#"::1 - - [01/Feb/2024:00:00:00 +0000] "GET /q HTTP/1.1" 404 10 "-" "say \"hi\"" "203.0.113.9" 0.004"#,
        )
        .unwrap();
        assert_eq!(r.fields["user_agent"], Value::Str("say \"hi\"".into()));
        assert_eq!(
            r.fields["extra"],
            Value::Str(r#""203.0.113.9" 0.004"#.into())
        );
        assert_eq!(r.fields["level"], Value::Str("warn".into()));
    }

    #[test]
    fn garbage_request_line() {
        let r = parse_combined(
            r#"1.2.3.4 - - [01/Feb/2024:00:00:00 +0000] "\x16\x03\x01" 400 0 "-" "-""#,
        )
        .unwrap();
        assert_eq!(r.fields["request"], Value::Str(r"\x16\x03\x01".into()));
        assert!(!r.fields.contains_key("method"));
    }

    #[test]
    fn errors() {
        let e = parse_combined("1.2.3.4 - - 01/Feb/2024").unwrap_err();
        assert!(e.message.contains("'['"));
        let e =
            parse_combined(r#"1.2.3.4 - - [99/Feb/2024:00:00:00 +0000] "GET / HTTP/1.1" 200 1"#)
                .unwrap_err();
        assert_eq!(e.column, 13);
        let e =
            parse_combined(r#"1.2.3.4 - - [01/Feb/2024:00:00:00 +0000] "GET / HTTP/1.1" abc 1"#)
                .unwrap_err();
        assert!(e.message.contains("status"));
        let e = parse_combined(r#"1.2.3.4 - - [01/Feb/2024:00:00:00 +0000] "GET / HTTP/1.1"#)
            .unwrap_err();
        assert!(e.message.contains("unterminated"));
        assert!(parse_combined("").is_err());
    }

    #[test]
    fn detection() {
        assert!(looks_like_clf(APACHE));
        assert!(!looks_like_clf("level=info msg=[x]"));
        assert!(!looks_like_clf("a b c [not a time]"));
    }
}
