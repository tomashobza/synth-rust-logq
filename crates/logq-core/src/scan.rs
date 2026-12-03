//! Predicates that storage can use to skip data without evaluating a full query.

use serde::Serialize;

use crate::time::Timestamp;
use crate::value::Value;

/// A half-open time interval `[start, end)`; `None` means unbounded on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct TimeRange {
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
}

impl TimeRange {
    pub const ALL: TimeRange = TimeRange {
        start: None,
        end: None,
    };

    pub fn new(start: Option<Timestamp>, end: Option<Timestamp>) -> Self {
        Self { start, end }
    }

    pub fn contains(&self, ts: Timestamp) -> bool {
        self.start.is_none_or(|s| ts >= s) && self.end.is_none_or(|e| ts < e)
    }

    /// Whether any instant in the closed interval `[min, max]` lies in this range.
    ///
    /// ```
    /// use logq_core::{TimeRange, Timestamp};
    /// let r = TimeRange::new(Some(Timestamp::from_secs(10)), Some(Timestamp::from_secs(20)));
    /// assert!(r.overlaps(Timestamp::from_secs(15), Timestamp::from_secs(30)));
    /// assert!(!r.overlaps(Timestamp::from_secs(20), Timestamp::from_secs(30)));
    /// ```
    pub fn overlaps(&self, min: Timestamp, max: Timestamp) -> bool {
        self.start.is_none_or(|s| max >= s) && self.end.is_none_or(|e| min < e)
    }

    pub fn intersect(&self, other: &TimeRange) -> TimeRange {
        TimeRange {
            start: match (self.start, other.start) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
            end: match (self.end, other.end) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!((self.start, self.end), (Some(s), Some(e)) if s >= e)
    }

    pub fn is_unbounded(&self) -> bool {
        self.start.is_none() && self.end.is_none()
    }
}

/// "Field `field` must loosely equal one of `values`" (see [`Value::loose_eq`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldHint {
    pub field: String,
    pub values: Vec<Value>,
}

impl FieldHint {
    pub fn matches(&self, v: &Value) -> bool {
        self.values.iter().any(|h| h.loose_eq(v))
    }
}

/// Everything a storage scan may use for pruning. All conditions are conjunctive.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ScanFilter {
    pub time: TimeRange,
    pub fields: Vec<FieldHint>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_logic() {
        let t = Timestamp::from_secs;
        let r = TimeRange::new(Some(t(10)), Some(t(20)));
        assert!(r.contains(t(10)));
        assert!(!r.contains(t(20)));
        assert!(TimeRange::ALL.contains(t(-5)));
        let i = r.intersect(&TimeRange::new(Some(t(15)), None));
        assert_eq!(i, TimeRange::new(Some(t(15)), Some(t(20))));
        assert!(r.intersect(&TimeRange::new(Some(t(25)), None)).is_empty());
        assert!(!r.overlaps(t(0), t(9)));
        assert!(r.overlaps(t(0), t(10)));
    }

    #[test]
    fn hints_use_loose_equality() {
        let h = FieldHint {
            field: "status".into(),
            values: vec![Value::Str("500".into())],
        };
        assert!(h.matches(&Value::Int(500)));
        assert!(!h.matches(&Value::Int(404)));
    }
}
