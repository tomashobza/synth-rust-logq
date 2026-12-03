use std::fs;

use logq_core::{FieldHint, LogRecord, ScanFilter, TimeRange, Timestamp, Value};
use logq_store::segment::{SegmentWriter, segment_file_name};
use logq_store::{Store, StoreError, StoreOptions};

fn small_opts() -> StoreOptions {
    StoreOptions {
        block_max_records: 10,
        block_max_bytes: 1 << 20,
        segment_max_bytes: 4 << 10,
        compact_below_bytes: 2 << 10,
        fsync: false,
    }
}

fn rec(i: i64, service: &str) -> LogRecord {
    LogRecord::new(Timestamp::from_secs(1_000 + i))
        .with("i", Value::Int(i))
        .with("service", service)
        .with("message", format!("request number {i} handled"))
}

fn all(store: &Store, filter: &ScanFilter) -> Vec<LogRecord> {
    store
        .scan(filter)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn seg_dir(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("segments")
}

#[test]
fn data_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let opts = StoreOptions {
            segment_max_bytes: 1024,
            ..small_opts()
        };
        let mut s = Store::open(dir.path(), opts).unwrap();
        s.append((0..95).map(|i| rec(i, "api"))).unwrap();
        s.close().unwrap();
    }
    let s = Store::open(dir.path(), small_opts()).unwrap();
    let got = all(&s, &ScanFilter::default());
    assert_eq!(got.len(), 95);
    assert_eq!(got[42], rec(42, "api"));
    let st = s.stats();
    assert_eq!(st.records, 95);
    assert!(st.segments > 1, "small segment limit should rotate: {st:?}");
    assert_eq!(st.min_ts, Some(Timestamp::from_secs(1_000)));
    assert_eq!(st.max_ts, Some(Timestamp::from_secs(1_094)));
}

#[test]
fn scan_sees_buffered_active_and_sealed_data() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), small_opts()).unwrap();
    s.append((0..25).map(|i| rec(i, "api"))).unwrap();
    assert_eq!(s.stats().buffered_records, 5);
    assert_eq!(all(&s, &ScanFilter::default()).len(), 25);
    s.flush().unwrap();
    assert_eq!(s.stats().buffered_records, 0);
    assert_eq!(all(&s, &ScanFilter::default()).len(), 25);
}

#[test]
fn scan_snapshot_is_isolated_from_later_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), small_opts()).unwrap();
    s.append((0..20).map(|i| rec(i, "api"))).unwrap();
    let scan = s.scan(&ScanFilter::default()).unwrap();
    s.append((20..40).map(|i| rec(i, "api"))).unwrap();
    s.flush().unwrap();
    s.compact().unwrap();
    assert_eq!(scan.count(), 20);
}

#[test]
fn time_and_field_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), small_opts()).unwrap();
    for (batch, service) in ["api", "web", "db"].iter().enumerate() {
        let base = batch as i64 * 100;
        s.append((base..base + 30).map(|i| rec(i, service)))
            .unwrap();
        s.flush().unwrap();
        s.seal_active().unwrap();
    }

    let filter = ScanFilter {
        time: TimeRange::new(
            Some(Timestamp::from_secs(1_105)),
            Some(Timestamp::from_secs(1_110)),
        ),
        fields: vec![],
    };
    let mut scan = s.scan(&filter).unwrap();
    let got: Vec<_> = scan.by_ref().map(Result::unwrap).collect();
    assert_eq!(got.len(), 5);
    assert!(
        got.iter()
            .all(|r| r.fields["service"] == Value::Str("web".into()))
    );
    let st = scan.stats();
    assert_eq!(st.segments_total, 3);
    assert_eq!(st.segments_pruned, 2);
    assert_eq!(st.blocks_read, 1);
    assert_eq!(st.records_read, 5);

    let filter = ScanFilter {
        time: TimeRange::ALL,
        fields: vec![FieldHint {
            field: "service".into(),
            values: vec!["db".into(), "nope".into()],
        }],
    };
    let mut scan = s.scan(&filter).unwrap();
    assert_eq!(scan.by_ref().count(), 30);
    assert_eq!(scan.stats().segments_pruned, 2);
}

#[test]
fn torn_write_is_recovered_on_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = Store::open(
            dir.path(),
            StoreOptions {
                fsync: true,
                ..small_opts()
            },
        )
        .unwrap();
        s.append((0..20).map(|i| rec(i, "api"))).unwrap();
        s.flush().unwrap();
        // leak the store so no seal happens, like a crash
        std::mem::forget(s);
    }
    let path = seg_dir(dir.path()).join(segment_file_name(1));
    let len = fs::metadata(&path).unwrap().len();
    let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(len - 7).unwrap();
    drop(f);
    // the leaked store still holds the directory lock, so reopen a copy of the segment
    let copy = tempfile::tempdir().unwrap();
    fs::create_dir_all(seg_dir(copy.path())).unwrap();
    fs::copy(&path, seg_dir(copy.path()).join(segment_file_name(1))).unwrap();

    let (s, report) = Store::open_with_report(copy.path(), small_opts()).unwrap();
    assert_eq!(report.recovered_segments, vec![1]);
    assert!(report.truncated_bytes > 0);
    let got = all(&s, &ScanFilter::default());
    assert_eq!(got.len(), 10, "second block was torn and must be dropped");
    assert_eq!(got[9], rec(9, "api"));
    drop(s);
    let (_, report) = Store::open_with_report(copy.path(), small_opts()).unwrap();
    assert!(
        report.recovered_segments.is_empty(),
        "recovered segment is sealed"
    );
}

#[test]
fn drop_without_close_keeps_flushed_data() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = Store::open(dir.path(), small_opts()).unwrap();
        s.append((0..7).map(|i| rec(i, "api"))).unwrap();
    }
    let (s, report) = Store::open_with_report(dir.path(), small_opts()).unwrap();
    assert_eq!(report.recovered_segments, vec![1]);
    assert_eq!(all(&s, &ScanFilter::default()).len(), 7);
}

#[test]
fn compaction_merges_and_sorts() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), small_opts()).unwrap();
    // interleaved time ranges across segments
    for seg in 0..4 {
        s.append((0..10).map(|i| rec(i * 4 + seg, "api"))).unwrap();
        s.flush().unwrap();
        s.seal_active().unwrap();
    }
    assert_eq!(s.segment_ids().len(), 4);
    let report = s.compact().unwrap();
    assert_eq!(report.merged, vec![vec![1, 2, 3, 4]]);
    assert_eq!(report.records, 40);
    assert_eq!(s.segment_ids(), vec![5]);
    let got = all(&s, &ScanFilter::default());
    let times: Vec<i64> = got.iter().map(|r| r.timestamp.as_secs()).collect();
    let mut sorted = times.clone();
    sorted.sort();
    assert_eq!(times, sorted);
    assert_eq!(times.len(), 40);
    let files: Vec<_> = fs::read_dir(seg_dir(dir.path())).unwrap().collect();
    assert_eq!(files.len(), 1);
    // compacting again is a no-op
    assert_eq!(s.compact().unwrap().merged.len(), 0);
}

#[test]
fn interrupted_compaction_is_completed_on_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = Store::open(dir.path(), small_opts()).unwrap();
        for seg in 0..2 {
            s.append((0..5).map(|i| rec(seg * 5 + i, "api"))).unwrap();
            s.flush().unwrap();
            s.seal_active().unwrap();
        }
        s.close().unwrap();
    }
    // simulate a crash after the merged segment was renamed into place but before the
    // inputs were deleted
    let merged_path = seg_dir(dir.path()).join(segment_file_name(3));
    let mut w = SegmentWriter::create(&merged_path, 3, true).unwrap();
    w.meta_mut().replaces = vec![1, 2];
    w.write_block(&(0..10).map(|i| rec(i, "api")).collect::<Vec<_>>())
        .unwrap();
    w.seal().unwrap();
    fs::write(
        seg_dir(dir.path()).join("seg-00000000000000000004.lqs.tmp"),
        b"junk",
    )
    .unwrap();

    let (s, report) = Store::open_with_report(dir.path(), small_opts()).unwrap();
    assert_eq!(report.removed_replaced, vec![1, 2]);
    assert_eq!(report.removed_temp_files, 1);
    assert_eq!(all(&s, &ScanFilter::default()).len(), 10, "no duplicates");
}

#[test]
fn corrupt_block_surfaces_as_error_and_bad_files_are_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = Store::open(dir.path(), small_opts()).unwrap();
        s.append((0..10).map(|i| rec(i, "api"))).unwrap();
        s.close().unwrap();
    }
    let path = seg_dir(dir.path()).join(segment_file_name(1));
    let mut bytes = fs::read(&path).unwrap();
    bytes[24 + 40 + 5] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    fs::write(seg_dir(dir.path()).join(segment_file_name(9)), b"garbage").unwrap();

    let (s, report) = Store::open_with_report(dir.path(), small_opts()).unwrap();
    assert_eq!(report.quarantined.len(), 1);
    let results: Vec<_> = s.scan(&ScanFilter::default()).unwrap().collect();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0], Err(StoreError::Corrupt { .. })));
}

#[test]
fn directory_lock_is_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), small_opts()).unwrap();
    let err = Store::open(dir.path(), small_opts()).unwrap_err();
    assert!(matches!(err, StoreError::Locked { .. }), "{err}");
    drop(s);
    Store::open(dir.path(), small_opts()).unwrap();
}

#[test]
fn retention_drops_old_segments() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), small_opts()).unwrap();
    for seg in 0..3 {
        s.append((0..10).map(|i| rec(seg * 100 + i, "api")))
            .unwrap();
        s.flush().unwrap();
        s.seal_active().unwrap();
    }
    let removed = s.drop_before(Timestamp::from_secs(1_150)).unwrap();
    assert_eq!(removed, 20);
    assert_eq!(all(&s, &ScanFilter::default()).len(), 10);
}

#[test]
fn field_index_summary() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), small_opts()).unwrap();
    s.append((0..100).map(|i| rec(i, if i % 2 == 0 { "api" } else { "web" })))
        .unwrap();
    s.flush().unwrap();
    let fields = s.fields();
    assert_eq!(fields["service"].present, 100);
    assert_eq!(fields["service"].values.as_ref().unwrap().len(), 2);
    assert_eq!(fields["message"].values, None);
}
