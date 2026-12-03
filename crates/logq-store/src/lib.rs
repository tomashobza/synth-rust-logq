//! On-disk storage for logq.
//!
//! Data lives in append-only segment files made of LZ4-compressed, CRC-checked blocks.
//! Each sealed segment ends with a footer holding its time bounds, block index and a
//! small per-field value index, which lets scans skip segments and blocks that cannot
//! match. See [`segment`] for the byte layout.
//!
//! ```
//! use logq_core::{LogRecord, ScanFilter, Timestamp};
//! use logq_store::{Store, StoreOptions};
//!
//! let dir = tempfile::tempdir().unwrap();
//! let mut store = Store::open(dir.path(), StoreOptions::default()).unwrap();
//! store.append([LogRecord::new(Timestamp::from_secs(1)).with("service", "api")]).unwrap();
//! store.flush().unwrap();
//! let records: Vec<_> = store.scan(&ScanFilter::default()).unwrap().collect::<Result<_, _>>().unwrap();
//! assert_eq!(records.len(), 1);
//! ```

pub mod codec;
pub mod error;
pub mod meta;
pub mod segment;
mod store;

pub use error::{Result, StoreError};
pub use meta::{FieldStats, SegmentMeta};
pub use store::{CompactionReport, OpenReport, Scan, ScanStats, Store, StoreOptions, StoreStats};
