//! Glue between parsing, storage and the query engine, shared by the server and CLI.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use logq_core::{LineParser, Timestamp};
use logq_query::{Executor, PlanOptions, QueryError, QueryResult};
use logq_store::{
    CompactionReport, FieldStats, ScanStats, Store, StoreError, StoreOptions, StoreStats,
};
use serde::Serialize;

/// Only the first few parse errors are reported back; the rest are just counted.
pub const MAX_REPORTED_ERRORS: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Query(#[from] QueryError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineError {
    /// 1-based line number within the submitted batch.
    pub line: usize,
    pub column: usize,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct IngestReport {
    pub accepted: u64,
    pub rejected: u64,
    pub errors: Vec<LineError>,
}

impl IngestReport {
    pub fn merge(&mut self, other: IngestReport) {
        let offset = (self.accepted + self.rejected) as usize;
        self.accepted += other.accepted;
        self.rejected += other.rejected;
        for mut e in other.errors {
            if self.errors.len() >= MAX_REPORTED_ERRORS {
                break;
            }
            e.line += offset;
            self.errors.push(e);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueryOutput {
    #[serde(flatten)]
    pub result: QueryResult,
    pub scan: ScanSummary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScanSummary {
    pub segments_total: u64,
    pub segments_pruned: u64,
    pub blocks_read: u64,
    pub blocks_pruned: u64,
    pub elapsed_ms: u64,
}

impl ScanSummary {
    fn new(s: ScanStats, elapsed: Duration) -> Self {
        Self {
            segments_total: s.segments_total,
            segments_pruned: s.segments_pruned,
            blocks_read: s.blocks_read,
            blocks_pruned: s.blocks_pruned,
            elapsed_ms: elapsed.as_millis() as u64,
        }
    }
}

/// Thread-safe wrapper around a [`Store`].
#[derive(Debug)]
pub struct Engine {
    store: Mutex<Option<Store>>,
}

fn closed() -> StoreError {
    StoreError::io(
        Path::new("<engine>"),
        std::io::Error::other("store is closed"),
    )
}

impl Engine {
    pub fn open(dir: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, StoreError> {
        let (store, report) = Store::open_with_report(dir, opts)?;
        if report != Default::default() {
            tracing::warn!(?report, "store needed repair on open");
        }
        Ok(Self {
            store: Mutex::new(Some(store)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Option<Store>> {
        // note: a panic while holding the lock leaves the store in a valid on-disk state,
        // so recovering the guard is safe
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn with_store<T>(
        &self,
        f: impl FnOnce(&mut Store) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut guard = self.lock();
        let store = guard.as_mut().ok_or_else(closed)?;
        f(store)
    }

    /// Parses newline-delimited input and stores every valid record.
    /// Returns once the accepted records are flushed to disk.
    pub fn ingest(&self, body: &str, parser: &LineParser) -> Result<IngestReport, StoreError> {
        let mut report = IngestReport::default();
        let mut records = Vec::new();
        for (i, line) in body.lines().enumerate() {
            match parser.parse(line) {
                Ok(Some(r)) => records.push(r),
                Ok(None) => {}
                Err(e) => {
                    report.rejected += 1;
                    if report.errors.len() < MAX_REPORTED_ERRORS {
                        report.errors.push(LineError {
                            line: i + 1,
                            column: e.column,
                            message: e.to_string(),
                        });
                    }
                }
            }
        }
        report.accepted = records.len() as u64;
        if !records.is_empty() {
            self.with_store(|s| {
                s.append(records)?;
                s.flush()
            })?;
        }
        Ok(report)
    }

    /// Compiles and runs a query. Storage is only locked while taking the scan snapshot.
    pub fn query(&self, src: &str, opts: PlanOptions) -> Result<QueryOutput, EngineError> {
        let started = Instant::now();
        let plan = logq_query::compile(src, opts)?;
        let mut scan = self.with_store(|s| s.scan(&plan.scan))?;
        let mut exec = Executor::new(plan);
        for rec in scan.by_ref() {
            if !exec.push(&rec?) {
                break;
            }
        }
        let result = exec.finish();
        Ok(QueryOutput {
            result,
            scan: ScanSummary::new(scan.stats(), started.elapsed()),
        })
    }

    pub fn stats(&self) -> Result<StoreStats, StoreError> {
        self.with_store(|s| Ok(s.stats()))
    }

    pub fn fields(&self) -> Result<BTreeMap<String, FieldStats>, StoreError> {
        self.with_store(|s| Ok(s.fields()))
    }

    /// Seals the active segment and merges small segments.
    pub fn compact(&self) -> Result<CompactionReport, StoreError> {
        self.with_store(|s| {
            s.flush()?;
            s.seal_active()?;
            s.compact()
        })
    }

    /// Deletes data older than `cutoff` (whole segments only).
    pub fn drop_before(&self, cutoff: Timestamp) -> Result<u64, StoreError> {
        self.with_store(|s| s.drop_before(cutoff))
    }

    /// Flushes, seals and releases the store. Later calls fail with "store is closed".
    pub fn close(&self) -> Result<(), StoreError> {
        match self.lock().take() {
            Some(store) => store.close(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logq_core::{Format, Value};

    fn engine() -> (tempfile::TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::open(
            dir.path(),
            StoreOptions {
                fsync: false,
                ..Default::default()
            },
        )
        .unwrap();
        (dir, e)
    }

    #[test]
    fn ingest_then_query() {
        let (_dir, e) = engine();
        let parser = LineParser::new(Format::Logfmt).with_default_time(Timestamp::from_secs(5));
        let report = e
            .ingest(
                "level=error svc=a\n\nlevel=info svc=b\nbad=\"unterminated\nlevel=error svc=a\n",
                &parser,
            )
            .unwrap();
        assert_eq!(report.accepted, 3);
        assert_eq!(report.rejected, 1);
        assert_eq!(report.errors[0].line, 4);

        let out = e
            .query("level=error | stats count() by svc", PlanOptions::default())
            .unwrap();
        assert_eq!(
            out.result.rows,
            vec![vec![Value::Str("a".into()), Value::Int(2)]]
        );
        assert_eq!(out.scan.segments_total, 1);
    }

    #[test]
    fn query_errors_are_reported() {
        let (_dir, e) = engine();
        assert!(matches!(
            e.query("a >=", PlanOptions::default()),
            Err(EngineError::Query(_))
        ));
    }

    #[test]
    fn closed_engine_rejects_work() {
        let (_dir, e) = engine();
        e.close().unwrap();
        e.close().unwrap();
        assert!(e.stats().is_err());
    }

    #[test]
    fn report_merge_offsets_lines() {
        let mut a = IngestReport {
            accepted: 2,
            rejected: 1,
            errors: vec![],
        };
        a.merge(IngestReport {
            accepted: 0,
            rejected: 1,
            errors: vec![LineError {
                line: 1,
                column: 0,
                message: "x".into(),
            }],
        });
        assert_eq!(a.errors[0].line, 4);
        assert_eq!(a.rejected, 2);
    }
}
