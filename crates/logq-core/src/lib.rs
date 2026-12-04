//! Core data model for logq: values, timestamps, log records and line parsers.
//!
//! ```
//! use logq_core::{Format, LineParser, Timestamp, Value};
//!
//! let parser = LineParser::new(Format::Auto).with_default_time(Timestamp::EPOCH);
//! let record = parser
//!     .parse(r#"time=2024-01-01T00:00:00Z level=ERROR service=api status=503"#)
//!     .unwrap()
//!     .unwrap();
//! assert_eq!(record.fields["level"], Value::Str("error".into()));
//! assert_eq!(record.fields["status"], Value::Int(503));
//! ```

pub mod parse;
pub mod record;
pub mod time;
pub mod value;

pub use parse::{Format, LineParser, ParseError};
pub use record::{Level, LogRecord, TIME_FIELD};
pub use time::Timestamp;
pub use value::{FieldType, Value};
pub mod scan;
pub use scan::{FieldHint, ScanFilter, TimeRange};

// bench: 1796404276637
