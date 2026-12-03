//! The log record model.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::Serialize;
use serde::ser::SerializeMap;

use crate::time::Timestamp;
use crate::value::Value;

/// Reserved field name that addresses a record's timestamp in queries and output.
pub const TIME_FIELD: &str = "_time";
pub const LEVEL_FIELD: &str = "level";
pub const MESSAGE_FIELD: &str = "message";

/// Keys that parsers recognise as the record timestamp, in priority order.
pub const TIMESTAMP_KEYS: &[&str] = &["_time", "@timestamp", "timestamp", "time", "ts", "t"];
const LEVEL_KEYS: &[&str] = &["level", "lvl", "severity", "loglevel", "log.level"];
const MESSAGE_KEYS: &[&str] = &["message", "msg", "@message"];

/// Normalised severity levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Trace => "trace",
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
            Level::Fatal => "fatal",
        }
    }
}

impl FromStr for Level {
    type Err = ();

    /// Accepts common spellings across ecosystems (`WARNING`, `err`, `crit`, syslog numbers).
    fn from_str(s: &str) -> Result<Self, ()> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "trace" | "trc" | "7" => Level::Trace,
            "debug" | "dbg" | "6" => Level::Debug,
            "info" | "inf" | "information" | "notice" | "5" | "4" => Level::Info,
            "warn" | "warning" | "wrn" | "3" => Level::Warn,
            "error" | "err" | "eror" | "2" => Level::Error,
            "fatal" | "crit" | "critical" | "panic" | "alert" | "emerg" | "1" | "0" => Level::Fatal,
            _ => return Err(()),
        })
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A structured log record: a timestamp plus named fields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LogRecord {
    pub timestamp: Timestamp,
    pub fields: BTreeMap<String, Value>,
}

impl LogRecord {
    pub fn new(timestamp: Timestamp) -> Self {
        Self {
            timestamp,
            fields: BTreeMap::new(),
        }
    }

    /// Builder-style field insertion.
    ///
    /// ```
    /// use logq_core::{LogRecord, Timestamp, Value};
    /// let r = LogRecord::new(Timestamp::EPOCH).with("status", 200i64);
    /// assert_eq!(r.get("status").as_deref(), Some(&Value::Int(200)));
    /// assert_eq!(r.get("_time").as_deref(), Some(&Value::Time(Timestamp::EPOCH)));
    /// ```
    pub fn with(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.fields.insert(key.into(), value.into());
    }

    /// Looks up a field; `_time` resolves to the record timestamp.
    pub fn get(&self, name: &str) -> Option<Cow<'_, Value>> {
        if name == TIME_FIELD {
            return Some(Cow::Owned(Value::Time(self.timestamp)));
        }
        self.fields.get(name).map(Cow::Borrowed)
    }

    pub fn level(&self) -> Option<Level> {
        self.fields.get(LEVEL_FIELD)?.as_str()?.parse().ok()
    }

    pub fn message(&self) -> Option<&str> {
        self.fields.get(MESSAGE_FIELD)?.as_str()
    }

    /// Renders the record as a JSON object with `_time` first.
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert(TIME_FIELD.into(), self.timestamp.to_rfc3339().into());
        for (k, v) in &self.fields {
            map.insert(k.clone(), v.to_json());
        }
        serde_json::Value::Object(map)
    }

    /// Canonicalises well-known keys: picks the timestamp out of the field map,
    /// renames level/message aliases and lower-cases recognised level values.
    ///
    /// `fallback` is used when no timestamp field is present or parseable.
    pub fn normalize(mut fields: BTreeMap<String, Value>, fallback: Timestamp) -> Self {
        let mut timestamp = None;
        for key in TIMESTAMP_KEYS {
            if let Some(v) = fields.get(*key)
                && let Some(ts) = v.as_time()
            {
                timestamp = Some(ts);
                fields.remove(*key);
                break;
            }
        }
        rename_first(&mut fields, LEVEL_KEYS, LEVEL_FIELD);
        rename_first(&mut fields, MESSAGE_KEYS, MESSAGE_FIELD);
        if let Some(Value::Str(s)) = fields.get_mut(LEVEL_FIELD)
            && let Ok(level) = s.parse::<Level>()
        {
            *s = level.as_str().to_owned();
        } else if let Some(Value::Int(i)) = fields.get(LEVEL_FIELD)
            && let Ok(level) = i.to_string().parse::<Level>()
        {
            fields.insert(LEVEL_FIELD.into(), Value::Str(level.as_str().into()));
        }
        Self {
            timestamp: timestamp.unwrap_or(fallback),
            fields,
        }
    }
}

fn rename_first(fields: &mut BTreeMap<String, Value>, aliases: &[&str], canonical: &str) {
    if fields.contains_key(canonical) {
        return;
    }
    for alias in aliases {
        if let Some(v) = fields.remove(*alias) {
            fields.insert(canonical.to_owned(), v);
            return;
        }
    }
}

impl Serialize for LogRecord {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.fields.len() + 1))?;
        map.serialize_entry(TIME_FIELD, &self.timestamp)?;
        for (k, v) in &self.fields {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_picks_timestamp_and_aliases() {
        let mut fields = BTreeMap::new();
        fields.insert("ts".into(), Value::Str("2024-01-01T00:00:00Z".into()));
        fields.insert("lvl".into(), Value::Str("WARNING".into()));
        fields.insert("msg".into(), Value::Str("disk almost full".into()));
        let r = LogRecord::normalize(fields, Timestamp::EPOCH);
        assert_eq!(r.timestamp.to_rfc3339(), "2024-01-01T00:00:00Z");
        assert_eq!(r.level(), Some(Level::Warn));
        assert_eq!(r.message(), Some("disk almost full"));
        assert!(!r.fields.contains_key("ts"));
        assert!(!r.fields.contains_key("lvl"));
    }

    #[test]
    fn normalize_keeps_unparseable_timestamp_field() {
        let mut fields = BTreeMap::new();
        fields.insert("time".into(), Value::Str("not a time".into()));
        let fallback = Timestamp::from_secs(99);
        let r = LogRecord::normalize(fields, fallback);
        assert_eq!(r.timestamp, fallback);
        assert_eq!(r.fields["time"], Value::Str("not a time".into()));
    }

    #[test]
    fn normalize_numeric_levels_and_unknown_levels() {
        let mut fields = BTreeMap::new();
        fields.insert("severity".into(), Value::Int(3));
        let r = LogRecord::normalize(fields, Timestamp::EPOCH);
        assert_eq!(r.level(), Some(Level::Warn));

        let mut fields = BTreeMap::new();
        fields.insert("level".into(), Value::Str("Audit".into()));
        let r = LogRecord::normalize(fields, Timestamp::EPOCH);
        assert_eq!(r.fields["level"], Value::Str("Audit".into()));
        assert_eq!(r.level(), None);
    }

    #[test]
    fn serializes_time_first() {
        let r = LogRecord::new(Timestamp::EPOCH).with("a", 1i64);
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"_time":"1970-01-01T00:00:00Z","a":1}"#
        );
        assert_eq!(r.to_json()["a"], serde_json::json!(1));
    }
}
