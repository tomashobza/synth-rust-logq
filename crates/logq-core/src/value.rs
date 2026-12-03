//! Dynamically typed field values.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use serde::{Serialize, Serializer};

use crate::time::Timestamp;

/// The type of a [`Value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    Null,
    Bool,
    Int,
    Float,
    Str,
    Time,
}

impl FieldType {
    pub fn as_str(self) -> &'static str {
        match self {
            FieldType::Null => "null",
            FieldType::Bool => "bool",
            FieldType::Int => "int",
            FieldType::Float => "float",
            FieldType::Str => "string",
            FieldType::Time => "time",
        }
    }
}

impl fmt::Display for FieldType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single field value.
///
/// `Eq`, `Ord` and `Hash` implement a *structural* total order (type first, then value,
/// floats by `total_cmp`) so values can be used as group-by keys and sorted
/// deterministically. Query comparisons with type coercion use [`Value::loose_cmp`].
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Time(Timestamp),
}

impl Value {
    pub fn field_type(&self) -> FieldType {
        match self {
            Value::Null => FieldType::Null,
            Value::Bool(_) => FieldType::Bool,
            Value::Int(_) => FieldType::Int,
            Value::Float(_) => FieldType::Float,
            Value::Str(_) => FieldType::Str,
            Value::Time(_) => FieldType::Time,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Numeric view of the value; numeric-looking strings are coerced.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            Value::Str(s) => s.trim().parse().ok(),
            Value::Time(t) => Some(t.as_nanos() as f64),
            Value::Null => None,
        }
    }

    pub fn as_time(&self) -> Option<Timestamp> {
        match self {
            Value::Time(t) => Some(*t),
            Value::Str(s) => Timestamp::parse_any(s).ok(),
            Value::Int(i) => Timestamp::from_epoch_int(*i),
            Value::Float(f) => Timestamp::from_epoch_guess(*f),
            _ => None,
        }
    }

    /// Infers a typed value from raw text as found in logfmt or CLF fields.
    ///
    /// ```
    /// use logq_core::Value;
    /// assert_eq!(Value::infer("42"), Value::Int(42));
    /// assert_eq!(Value::infer("true"), Value::Bool(true));
    /// assert_eq!(Value::infer("0.5"), Value::Float(0.5));
    /// assert_eq!(Value::infer("hello"), Value::Str("hello".into()));
    /// ```
    pub fn infer(raw: &str) -> Value {
        if raw.is_empty() {
            return Value::Str(String::new());
        }
        match raw {
            "true" => return Value::Bool(true),
            "false" => return Value::Bool(false),
            _ => {}
        }
        let first = raw.as_bytes()[0];
        if first.is_ascii_digit() || (first == b'-' && raw.len() > 1) {
            // note: leading zeros ("007", "0123") are kept as strings, they are usually ids
            let has_leading_zero = {
                let digits = raw.trim_start_matches('-');
                digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.")
            };
            if !has_leading_zero {
                if let Ok(i) = raw.parse::<i64>() {
                    return Value::Int(i);
                }
                if raw
                    .bytes()
                    .all(|c| c.is_ascii_digit() || b"-+.eE".contains(&c))
                    && let Ok(f) = raw.parse::<f64>()
                    && f.is_finite()
                {
                    return Value::Float(f);
                }
            }
        }
        Value::Str(raw.to_owned())
    }

    /// Converts a JSON value; nested objects and arrays become their JSON text.
    pub fn from_json(v: &serde_json::Value) -> Value {
        match v {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Value::Int(i)
                } else {
                    Value::Float(n.as_f64().unwrap_or(f64::NAN))
                }
            }
            serde_json::Value::String(s) => Value::Str(s.clone()),
            other => Value::Str(other.to_string()),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Int(i) => serde_json::Value::from(*i),
            Value::Float(f) => serde_json::Number::from_f64(*f)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Value::Str(s) => serde_json::Value::String(s.clone()),
            Value::Time(t) => serde_json::Value::String(t.to_rfc3339()),
        }
    }

    /// Compares two values the way a query does: numbers across int/float, numeric
    /// strings against numbers, timestamps against parseable strings.
    /// Returns `None` when the values are not comparable.
    pub fn loose_cmp(&self, other: &Value) -> Option<Ordering> {
        use Value::*;
        match (self, other) {
            (Null, Null) => Some(Ordering::Equal),
            (Null, _) | (_, Null) => None,
            (Bool(a), Bool(b)) => Some(a.cmp(b)),
            (Int(a), Int(b)) => Some(a.cmp(b)),
            (Str(a), Str(b)) => Some(a.cmp(b)),
            (Time(a), Time(b)) => Some(a.cmp(b)),
            (Time(a), b) => b.as_time().map(|b| a.cmp(&b)),
            (a, Time(b)) => a.as_time().map(|a| a.cmp(b)),
            (Int(_) | Float(_), Int(_) | Float(_) | Str(_)) | (Str(_), Int(_) | Float(_)) => {
                let (a, b) = (self.as_f64()?, other.as_f64()?);
                a.partial_cmp(&b)
            }
            (Bool(_), _) | (_, Bool(_)) => None,
        }
    }

    pub fn loose_eq(&self, other: &Value) -> bool {
        self.loose_cmp(other) == Some(Ordering::Equal)
    }

    fn type_rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) => 2,
            Value::Float(_) => 3,
            Value::Str(_) => 4,
            Value::Time(_) => 5,
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        use Value::*;
        match (self, other) {
            (Null, Null) => Ordering::Equal,
            (Bool(a), Bool(b)) => a.cmp(b),
            (Int(a), Int(b)) => a.cmp(b),
            (Float(a), Float(b)) => a.total_cmp(b),
            (Str(a), Str(b)) => a.cmp(b),
            (Time(a), Time(b)) => a.cmp(b),
            _ => self.type_rank().cmp(&other.type_rank()),
        }
    }
}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.type_rank().hash(state);
        match self {
            Value::Null => {}
            Value::Bool(b) => b.hash(state),
            Value::Int(i) => i.hash(state),
            Value::Float(f) => f.to_bits().hash(state),
            Value::Str(s) => s.hash(state),
            Value::Time(t) => t.hash(state),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Float(x) => {
                if x.fract() == 0.0 && x.abs() < 1e15 {
                    write!(f, "{x:.1}")
                } else {
                    write!(f, "{x}")
                }
            }
            Value::Str(s) => f.write_str(s),
            Value::Time(t) => f.write_str(&t.to_rfc3339()),
        }
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Value::Null => s.serialize_unit(),
            Value::Bool(b) => s.serialize_bool(*b),
            Value::Int(i) => s.serialize_i64(*i),
            Value::Float(f) if f.is_finite() => s.serialize_f64(*f),
            Value::Float(_) => s.serialize_unit(),
            Value::Str(v) => s.serialize_str(v),
            Value::Time(t) => s.serialize_str(&t.to_rfc3339()),
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(s.to_owned())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Str(s)
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Value::Int(i)
    }
}

impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Value::Float(f)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

impl From<Timestamp> for Value {
    fn from(t: Timestamp) -> Self {
        Value::Time(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn inference() {
        assert_eq!(Value::infer("-12"), Value::Int(-12));
        assert_eq!(Value::infer("1e3"), Value::Float(1000.0));
        assert_eq!(Value::infer("007"), Value::Str("007".into()));
        assert_eq!(Value::infer("0"), Value::Int(0));
        assert_eq!(Value::infer("0.25"), Value::Float(0.25));
        assert_eq!(Value::infer("-"), Value::Str("-".into()));
        assert_eq!(Value::infer("12abc"), Value::Str("12abc".into()));
        assert_eq!(Value::infer("inf"), Value::Str("inf".into()));
        assert_eq!(Value::infer("1.2.3.4"), Value::Str("1.2.3.4".into()));
        assert_eq!(Value::infer(""), Value::Str(String::new()));
    }

    #[test]
    fn loose_comparisons() {
        assert_eq!(
            Value::Int(2).loose_cmp(&Value::Float(2.0)),
            Some(Ordering::Equal)
        );
        assert_eq!(
            Value::Str("500".into()).loose_cmp(&Value::Int(400)),
            Some(Ordering::Greater)
        );
        assert_eq!(Value::Str("abc".into()).loose_cmp(&Value::Int(400)), None);
        assert_eq!(Value::Null.loose_cmp(&Value::Int(1)), None);
        let t = Timestamp::from_secs(0);
        assert_eq!(
            Value::Time(t).loose_cmp(&Value::Str("1970-01-01T00:00:01Z".into())),
            Some(Ordering::Less)
        );
        assert_eq!(Value::Bool(true).loose_cmp(&Value::Int(1)), None);
    }

    #[test]
    fn structural_order_is_total() {
        let mut vals = vec![
            Value::Str("b".into()),
            Value::Float(f64::NAN),
            Value::Int(3),
            Value::Null,
            Value::Float(-1.0),
            Value::Bool(false),
        ];
        vals.sort();
        assert_eq!(vals[0], Value::Null);
        assert_eq!(vals[1], Value::Bool(false));
        assert_eq!(vals[2], Value::Int(3));
        assert!(matches!(vals[4], Value::Float(f) if f.is_nan()));
        let set: HashSet<Value> = [Value::Float(f64::NAN), Value::Float(f64::NAN)].into();
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn json_conversion() {
        let v: serde_json::Value = serde_json::json!({"a": [1, 2]});
        assert_eq!(Value::from_json(&v), Value::Str(r#"{"a":[1,2]}"#.into()));
        assert_eq!(Value::from_json(&serde_json::json!(1.5)), Value::Float(1.5));
        assert_eq!(
            Value::Float(f64::INFINITY).to_json(),
            serde_json::Value::Null
        );
        assert_eq!(serde_json::to_string(&Value::Int(5)).unwrap(), "5");
        assert_eq!(Value::Float(3.0).to_string(), "3.0");
    }
}
