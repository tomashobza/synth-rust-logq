//! Timestamps and durations.
//!
//! Timestamps are stored as signed nanoseconds since the Unix epoch, which covers
//! roughly the years 1678 to 2262. Calendar math is done by hand (Howard Hinnant's
//! civil-date algorithms) so the core crate carries no date library.

use std::fmt;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const NANOS_PER_MICRO: i64 = 1_000;
pub const NANOS_PER_MILLI: i64 = 1_000_000;
pub const NANOS_PER_SEC: i64 = 1_000_000_000;
pub const NANOS_PER_MIN: i64 = 60 * NANOS_PER_SEC;
pub const NANOS_PER_HOUR: i64 = 60 * NANOS_PER_MIN;
pub const NANOS_PER_DAY: i64 = 24 * NANOS_PER_HOUR;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A point in time with nanosecond precision, in UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(i64);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid timestamp {input:?}: {reason}")]
pub struct TimeParseError {
    pub input: String,
    pub reason: &'static str,
}

impl TimeParseError {
    fn new(input: &str, reason: &'static str) -> Self {
        Self {
            input: input.to_owned(),
            reason,
        }
    }
}

/// Broken-down UTC calendar time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub nanos: u32,
}

impl Timestamp {
    pub const MIN: Timestamp = Timestamp(i64::MIN);
    pub const MAX: Timestamp = Timestamp(i64::MAX);
    pub const EPOCH: Timestamp = Timestamp(0);

    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    pub const fn from_millis(millis: i64) -> Self {
        Self(millis.saturating_mul(NANOS_PER_MILLI))
    }

    pub const fn from_secs(secs: i64) -> Self {
        Self(secs.saturating_mul(NANOS_PER_SEC))
    }

    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    pub const fn as_millis(self) -> i64 {
        self.0.div_euclid(NANOS_PER_MILLI)
    }

    pub const fn as_secs(self) -> i64 {
        self.0.div_euclid(NANOS_PER_SEC)
    }

    pub fn now() -> Self {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => Self(i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            Err(e) => Self(-i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX)),
        }
    }

    pub const fn saturating_add_nanos(self, nanos: i64) -> Self {
        Self(self.0.saturating_add(nanos))
    }

    /// Builds a timestamp from calendar fields; returns `None` when a field is out of range
    /// or the result does not fit in an `i64` of nanoseconds.
    pub fn from_civil(c: Civil) -> Option<Self> {
        if !(1..=12).contains(&c.month)
            || c.day == 0
            || c.day > days_in_month(c.year, c.month)
            || c.hour > 23
            || c.minute > 59
            // note: 60 is accepted so leap-second stamps from syslog-ish sources still parse
            || c.second > 60
            || c.nanos >= 1_000_000_000
        {
            return None;
        }
        let days = days_from_civil(c.year, c.month, c.day);
        let secs = days.checked_mul(86_400)?.checked_add(
            i64::from(c.hour) * 3600 + i64::from(c.minute) * 60 + i64::from(c.second),
        )?;
        let nanos = secs
            .checked_mul(NANOS_PER_SEC)?
            .checked_add(i64::from(c.nanos))?;
        Some(Self(nanos))
    }

    pub fn to_civil(self) -> Civil {
        let secs = self.0.div_euclid(NANOS_PER_SEC);
        let nanos = self.0.rem_euclid(NANOS_PER_SEC) as u32;
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        Civil {
            year,
            month,
            day,
            hour: sod / 3600,
            minute: (sod / 60) % 60,
            second: sod % 60,
            nanos,
        }
    }

    /// Formats as RFC 3339 in UTC, using the shortest of 0/3/6/9 fractional digits
    /// that represents the value exactly.
    pub fn to_rfc3339(self) -> String {
        let c = self.to_civil();
        let mut out = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            c.year, c.month, c.day, c.hour, c.minute, c.second
        );
        if c.nanos != 0 {
            if c.nanos.is_multiple_of(1_000_000) {
                out.push_str(&format!(".{:03}", c.nanos / 1_000_000));
            } else if c.nanos.is_multiple_of(1_000) {
                out.push_str(&format!(".{:06}", c.nanos / 1_000));
            } else {
                out.push_str(&format!(".{:09}", c.nanos));
            }
        }
        out.push('Z');
        out
    }

    /// Parses RFC 3339 / ISO 8601 timestamps such as `2024-03-01T12:00:00.5Z`,
    /// `2024-03-01 12:00:00+02:00` or a bare date `2024-03-01`. A missing offset means UTC.
    pub fn parse_rfc3339(input: &str) -> Result<Self, TimeParseError> {
        let err = |reason| TimeParseError::new(input, reason);
        let b = input.trim().as_bytes();
        let mut cur = Cursor { b, pos: 0 };
        let year = cur.digits(4).ok_or_else(|| err("expected 4-digit year"))?;
        cur.expect(b'-')
            .ok_or_else(|| err("expected '-' after year"))?;
        let month = cur.digits(2).ok_or_else(|| err("expected 2-digit month"))?;
        cur.expect(b'-')
            .ok_or_else(|| err("expected '-' after month"))?;
        let day = cur.digits(2).ok_or_else(|| err("expected 2-digit day"))?;
        let mut civil = Civil {
            year: year as i64,
            month,
            day,
            hour: 0,
            minute: 0,
            second: 0,
            nanos: 0,
        };
        let mut offset_secs = 0i64;
        if !cur.done() {
            match cur.next() {
                Some(b'T' | b't' | b' ') => {}
                _ => return Err(err("expected 'T' between date and time")),
            }
            civil.hour = cur.digits(2).ok_or_else(|| err("expected 2-digit hour"))?;
            cur.expect(b':')
                .ok_or_else(|| err("expected ':' after hour"))?;
            civil.minute = cur
                .digits(2)
                .ok_or_else(|| err("expected 2-digit minute"))?;
            if cur.peek() == Some(b':') {
                cur.pos += 1;
                civil.second = cur
                    .digits(2)
                    .ok_or_else(|| err("expected 2-digit second"))?;
            }
            if matches!(cur.peek(), Some(b'.' | b',')) {
                cur.pos += 1;
                civil.nanos = cur
                    .fraction()
                    .ok_or_else(|| err("expected fractional digits"))?;
            }
            match cur.peek() {
                None => {}
                Some(b'Z' | b'z') => cur.pos += 1,
                Some(sign @ (b'+' | b'-')) => {
                    cur.pos += 1;
                    let hh = cur.digits(2).ok_or_else(|| err("expected offset hours"))?;
                    if cur.peek() == Some(b':') {
                        cur.pos += 1;
                    }
                    let mm = cur.digits(2).unwrap_or(0);
                    if hh > 23 || mm > 59 {
                        return Err(err("offset out of range"));
                    }
                    offset_secs = i64::from(hh * 3600 + mm * 60);
                    if sign == b'-' {
                        offset_secs = -offset_secs;
                    }
                }
                Some(_) => return Err(err("unexpected character after time")),
            }
        }
        if !cur.done() {
            return Err(err("trailing characters"));
        }
        let ts = Self::from_civil(civil).ok_or_else(|| err("field out of range"))?;
        ts.0.checked_sub(offset_secs * NANOS_PER_SEC)
            .map(Self)
            .ok_or_else(|| err("out of range"))
    }

    /// Parses the Common Log Format timestamp used by Apache and Nginx:
    /// `10/Oct/2000:13:55:36 -0700`.
    pub fn parse_clf(input: &str) -> Result<Self, TimeParseError> {
        let err = |reason| TimeParseError::new(input, reason);
        let b = input.trim().as_bytes();
        let mut cur = Cursor { b, pos: 0 };
        let day = cur.digits(2).ok_or_else(|| err("expected 2-digit day"))?;
        cur.expect(b'/')
            .ok_or_else(|| err("expected '/' after day"))?;
        let mon = b
            .get(cur.pos..cur.pos + 3)
            .ok_or_else(|| err("expected month name"))?;
        let month = MONTHS
            .iter()
            .position(|m| m.as_bytes().eq_ignore_ascii_case(mon))
            .ok_or_else(|| err("unknown month name"))? as u32
            + 1;
        cur.pos += 3;
        cur.expect(b'/')
            .ok_or_else(|| err("expected '/' after month"))?;
        let year = cur.digits(4).ok_or_else(|| err("expected 4-digit year"))?;
        cur.expect(b':')
            .ok_or_else(|| err("expected ':' after year"))?;
        let hour = cur.digits(2).ok_or_else(|| err("expected hour"))?;
        cur.expect(b':')
            .ok_or_else(|| err("expected ':' after hour"))?;
        let minute = cur.digits(2).ok_or_else(|| err("expected minute"))?;
        cur.expect(b':')
            .ok_or_else(|| err("expected ':' after minute"))?;
        let second = cur.digits(2).ok_or_else(|| err("expected second"))?;
        let mut offset_secs = 0i64;
        if cur.peek() == Some(b' ') {
            cur.pos += 1;
            let sign = cur.next().ok_or_else(|| err("expected offset sign"))?;
            let hh = cur.digits(2).ok_or_else(|| err("expected offset hours"))?;
            let mm = cur
                .digits(2)
                .ok_or_else(|| err("expected offset minutes"))?;
            offset_secs = i64::from(hh * 3600 + mm * 60);
            match sign {
                b'+' => {}
                b'-' => offset_secs = -offset_secs,
                _ => return Err(err("expected '+' or '-' in offset")),
            }
        }
        if !cur.done() {
            return Err(err("trailing characters"));
        }
        let ts = Self::from_civil(Civil {
            year: year as i64,
            month,
            day,
            hour,
            minute,
            second,
            nanos: 0,
        })
        .ok_or_else(|| err("field out of range"))?;
        Ok(Self(ts.0 - offset_secs * NANOS_PER_SEC))
    }

    /// Interprets a bare epoch number, guessing the unit from its magnitude
    /// (seconds, milliseconds, microseconds or nanoseconds).
    pub fn from_epoch_guess(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        let abs = value.abs();
        let nanos = if abs < 1e11 {
            value * NANOS_PER_SEC as f64
        } else if abs < 1e14 {
            value * NANOS_PER_MILLI as f64
        } else if abs < 1e17 {
            value * NANOS_PER_MICRO as f64
        } else {
            value
        };
        if nanos >= i64::MIN as f64 && nanos <= i64::MAX as f64 {
            Some(Self(nanos.round() as i64))
        } else {
            None
        }
    }

    /// Integer variant of [`Timestamp::from_epoch_guess`] that keeps full precision.
    pub fn from_epoch_int(value: i64) -> Option<Self> {
        let abs = value.unsigned_abs();
        let scale = if abs < 100_000_000_000 {
            NANOS_PER_SEC
        } else if abs < 100_000_000_000_000 {
            NANOS_PER_MILLI
        } else if abs < 100_000_000_000_000_000 {
            NANOS_PER_MICRO
        } else {
            1
        };
        value.checked_mul(scale).map(Self)
    }

    /// Tries every supported representation: RFC 3339, CLF, then epoch numbers.
    pub fn parse_any(input: &str) -> Result<Self, TimeParseError> {
        let trimmed = input.trim();
        if let Ok(ts) = Self::parse_rfc3339(trimmed) {
            return Ok(ts);
        }
        if let Ok(ts) = Self::parse_clf(trimmed) {
            return Ok(ts);
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return Self::from_epoch_int(n)
                .ok_or_else(|| TimeParseError::new(input, "epoch value out of range"));
        }
        if let Ok(n) = trimmed.parse::<f64>() {
            return Self::from_epoch_guess(n)
                .ok_or_else(|| TimeParseError::new(input, "epoch value out of range"));
        }
        Err(TimeParseError::new(input, "unrecognized timestamp format"))
    }

    /// Resolves a time expression relative to `now`: either an absolute timestamp
    /// (see [`Timestamp::parse_any`]), `now`, or a signed duration like `-15m`.
    ///
    /// ```
    /// use logq_core::Timestamp;
    /// let now = Timestamp::from_secs(10_000);
    /// assert_eq!(Timestamp::parse_relative("-1h", now).unwrap(), Timestamp::from_secs(6_400));
    /// assert_eq!(Timestamp::parse_relative("now", now).unwrap(), now);
    /// ```
    pub fn parse_relative(input: &str, now: Timestamp) -> Result<Self, TimeParseError> {
        let trimmed = input.trim();
        if trimmed.eq_ignore_ascii_case("now") {
            return Ok(now);
        }
        if let Some(rest) = trimmed.strip_prefix('-')
            && let Ok(d) = parse_duration(rest)
        {
            return Ok(now.saturating_add_nanos(-d));
        }
        if let Some(rest) = trimmed.strip_prefix('+')
            && let Ok(d) = parse_duration(rest)
        {
            return Ok(now.saturating_add_nanos(d));
        }
        Self::parse_any(trimmed)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

impl FromStr for Timestamp {
    type Err = TimeParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_any(s)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_rfc3339())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::String(s) => Self::parse_any(&s).map_err(serde::de::Error::custom),
            serde_json::Value::Number(n) => n
                .as_i64()
                .and_then(Self::from_epoch_int)
                .or_else(|| n.as_f64().and_then(Self::from_epoch_guess))
                .ok_or_else(|| serde::de::Error::custom("epoch out of range")),
            _ => Err(serde::de::Error::custom(
                "expected timestamp string or number",
            )),
        }
    }
}

/// Parses a duration such as `90s`, `1h30m`, `250ms` or `2d` into nanoseconds.
///
/// ```
/// assert_eq!(logq_core::time::parse_duration("1m30s").unwrap(), 90_000_000_000);
/// ```
pub fn parse_duration(input: &str) -> Result<i64, TimeParseError> {
    let err = |reason| TimeParseError::new(input, reason);
    let s = input.trim();
    if s.is_empty() {
        return Err(err("empty duration"));
    }
    let b = s.as_bytes();
    let mut pos = 0;
    let mut total: i64 = 0;
    while pos < b.len() {
        let start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
        if start == pos {
            return Err(err("expected a number"));
        }
        let n: i64 = s[start..pos].parse().map_err(|_| err("number too large"))?;
        let ustart = pos;
        while pos < b.len() && b[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        let unit = match &s[ustart..pos] {
            "ns" => 1,
            "us" | "µs" => NANOS_PER_MICRO,
            "ms" => NANOS_PER_MILLI,
            "s" => NANOS_PER_SEC,
            "m" => NANOS_PER_MIN,
            "h" => NANOS_PER_HOUR,
            "d" => NANOS_PER_DAY,
            "w" => 7 * NANOS_PER_DAY,
            "" => return Err(err("missing unit")),
            _ => return Err(err("unknown unit")),
        };
        total = n
            .checked_mul(unit)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(|| err("duration overflows"))?;
    }
    Ok(total)
}

/// Formats nanoseconds as a compact duration (`1h30m`, `250ms`, `0s`).
pub fn format_duration(nanos: i64) -> String {
    if nanos == 0 {
        return "0s".to_owned();
    }
    let mut out = String::new();
    let mut rest = nanos.unsigned_abs();
    if nanos < 0 {
        out.push('-');
    }
    for (unit, name) in [
        (NANOS_PER_DAY as u64, "d"),
        (NANOS_PER_HOUR as u64, "h"),
        (NANOS_PER_MIN as u64, "m"),
        (NANOS_PER_SEC as u64, "s"),
        (NANOS_PER_MILLI as u64, "ms"),
        (NANOS_PER_MICRO as u64, "us"),
        (1, "ns"),
    ] {
        if rest >= unit {
            out.push_str(&format!("{}{}", rest / unit, name));
            rest %= unit;
        }
    }
    out
}

pub fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

struct Cursor<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }
    fn next(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }
    fn done(&self) -> bool {
        self.pos >= self.b.len()
    }
    fn expect(&mut self, c: u8) -> Option<()> {
        (self.next()? == c).then_some(())
    }
    fn digits(&mut self, n: usize) -> Option<u32> {
        let slice = self.b.get(self.pos..self.pos + n)?;
        let mut v = 0u32;
        for &d in slice {
            if !d.is_ascii_digit() {
                return None;
            }
            v = v * 10 + u32::from(d - b'0');
        }
        self.pos += n;
        Some(v)
    }
    fn fraction(&mut self) -> Option<u32> {
        let start = self.pos;
        let mut nanos = 0u32;
        let mut count = 0;
        while let Some(d) = self.peek().filter(u8::is_ascii_digit) {
            // digits beyond nanosecond precision are accepted and truncated
            if count < 9 {
                nanos = nanos * 10 + u32::from(d - b'0');
                count += 1;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        for _ in count..9 {
            nanos *= 10;
        }
        Some(nanos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_round_trip() {
        assert_eq!(Timestamp::EPOCH.to_rfc3339(), "1970-01-01T00:00:00Z");
        assert_eq!(
            Timestamp::parse_rfc3339("1970-01-01T00:00:00Z").unwrap(),
            Timestamp::EPOCH
        );
    }

    #[test]
    fn rfc3339_variants() {
        let base = Timestamp::parse_rfc3339("2024-02-29T12:34:56Z").unwrap();
        assert_eq!(base.as_secs(), 1_709_210_096);
        assert_eq!(
            Timestamp::parse_rfc3339("2024-02-29 14:34:56+02:00").unwrap(),
            base
        );
        assert_eq!(
            Timestamp::parse_rfc3339("2024-02-29T07:34:56-0500").unwrap(),
            base
        );
        let frac = Timestamp::parse_rfc3339("2024-02-29T12:34:56.123456789123Z").unwrap();
        assert_eq!(frac.as_nanos() - base.as_nanos(), 123_456_789);
        assert_eq!(frac.to_rfc3339(), "2024-02-29T12:34:56.123456789Z");
        let ms = Timestamp::parse_rfc3339("2024-02-29T12:34:56.5Z").unwrap();
        assert_eq!(ms.to_rfc3339(), "2024-02-29T12:34:56.500Z");
        assert_eq!(
            Timestamp::parse_rfc3339("2024-02-29").unwrap().to_rfc3339(),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            Timestamp::parse_rfc3339("2024-02-29T12:34").unwrap(),
            Timestamp::parse_rfc3339("2024-02-29T12:34:00Z").unwrap()
        );
    }

    #[test]
    fn rfc3339_rejects_garbage() {
        for bad in [
            "",
            "2024",
            "2024-13-01",
            "2023-02-29",
            "2024-01-01T25:00:00Z",
            "2024-01-01T10:00:00Q",
            "2024-01-01T10:00:00Z extra",
            "2024-01-01T10:00:00.Z",
        ] {
            assert!(Timestamp::parse_rfc3339(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn clf_timestamps() {
        let ts = Timestamp::parse_clf("10/Oct/2000:13:55:36 -0700").unwrap();
        assert_eq!(ts.to_rfc3339(), "2000-10-10T20:55:36Z");
        let ts = Timestamp::parse_clf("01/jan/2024:00:00:00 +0100").unwrap();
        assert_eq!(ts.to_rfc3339(), "2023-12-31T23:00:00Z");
        assert!(Timestamp::parse_clf("10/Foo/2000:13:55:36 -0700").is_err());
        assert!(Timestamp::parse_clf("10/Oct/2000:13:55:36 *0700").is_err());
    }

    #[test]
    fn pre_epoch_dates() {
        let ts = Timestamp::parse_rfc3339("1969-12-31T23:59:59.999Z").unwrap();
        assert_eq!(ts.as_millis(), -1);
        assert_eq!(ts.to_rfc3339(), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn epoch_guessing() {
        let expected = Timestamp::from_secs(1_700_000_000);
        assert_eq!(Timestamp::from_epoch_guess(1.7e9).unwrap(), expected);
        assert_eq!(Timestamp::from_epoch_guess(1.7e12).unwrap(), expected);
        assert_eq!(Timestamp::from_epoch_guess(1.7e15).unwrap(), expected);
        assert_eq!(Timestamp::from_epoch_guess(1.7e18).unwrap(), expected);
        assert!(Timestamp::from_epoch_guess(f64::NAN).is_none());
        assert!(Timestamp::from_epoch_guess(1e30).is_none());
        assert_eq!(Timestamp::parse_any("1700000000").unwrap(), expected);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("1h30m").unwrap(), 90 * NANOS_PER_MIN);
        assert_eq!(parse_duration("250ms").unwrap(), 250 * NANOS_PER_MILLI);
        assert_eq!(parse_duration("2w").unwrap(), 14 * NANOS_PER_DAY);
        assert!(parse_duration("").is_err());
        assert!(parse_duration("10").is_err());
        assert!(parse_duration("10y").is_err());
        assert!(parse_duration("h").is_err());
        assert!(parse_duration("99999999999999999999s").is_err());
        assert_eq!(format_duration(90 * NANOS_PER_MIN), "1h30m");
        assert_eq!(format_duration(-1500 * NANOS_PER_MILLI), "-1s500ms");
        assert_eq!(format_duration(0), "0s");
    }

    #[test]
    fn relative_times() {
        let now = Timestamp::parse_rfc3339("2024-01-01T12:00:00Z").unwrap();
        assert_eq!(
            Timestamp::parse_relative("-30m", now).unwrap().to_rfc3339(),
            "2024-01-01T11:30:00Z"
        );
        assert_eq!(
            Timestamp::parse_relative("+1d", now).unwrap().to_rfc3339(),
            "2024-01-02T12:00:00Z"
        );
        assert_eq!(
            Timestamp::parse_relative("2023-05-05", now)
                .unwrap()
                .to_rfc3339(),
            "2023-05-05T00:00:00Z"
        );
        assert!(Timestamp::parse_relative("yesterday", now).is_err());
    }

    #[test]
    fn serde_uses_rfc3339() {
        let ts = Timestamp::from_millis(1_700_000_000_123);
        let json = serde_json::to_string(&ts).unwrap();
        assert_eq!(json, "\"2023-11-14T22:13:20.123Z\"");
        assert_eq!(serde_json::from_str::<Timestamp>(&json).unwrap(), ts);
        assert_eq!(
            serde_json::from_str::<Timestamp>("1700000000123").unwrap(),
            ts
        );
    }
}
