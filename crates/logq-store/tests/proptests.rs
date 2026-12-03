use logq_core::{LogRecord, ScanFilter, TimeRange, Timestamp, Value};
use logq_store::codec::{decode_records, encode_records};
use logq_store::{Store, StoreOptions};
use proptest::prelude::*;

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        any::<f64>().prop_map(Value::Float),
        ".{0,24}".prop_map(Value::Str),
        any::<i64>().prop_map(|n| Value::Time(Timestamp::from_nanos(n))),
    ]
}

fn record() -> impl Strategy<Value = LogRecord> {
    (
        any::<i64>(),
        prop::collection::btree_map("[a-z._]{1,8}", value(), 0..6),
    )
        .prop_map(|(ts, fields)| LogRecord {
            timestamp: Timestamp::from_nanos(ts),
            fields,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn codec_round_trip(records in prop::collection::vec(record(), 0..20)) {
        prop_assert_eq!(decode_records(&encode_records(&records)).unwrap(), records);
    }

    #[test]
    fn codec_never_panics_on_garbage(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
        let _ = decode_records(&bytes);
    }

    #[test]
    fn store_write_reopen_read(
        batches in prop::collection::vec(prop::collection::vec(record(), 1..30), 1..6),
        block_max_records in 1usize..16,
        compact in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let opts = StoreOptions {
            block_max_records,
            segment_max_bytes: 2048,
            compact_below_bytes: 1024,
            fsync: false,
            ..StoreOptions::default()
        };
        let mut expected: Vec<LogRecord> = Vec::new();
        {
            let mut store = Store::open(dir.path(), opts).unwrap();
            for batch in &batches {
                store.append(batch.iter().cloned()).unwrap();
                store.flush().unwrap();
                expected.extend(batch.iter().cloned());
            }
            if compact {
                store.seal_active().unwrap();
                store.compact().unwrap();
            }
            store.close().unwrap();
        }
        let store = Store::open(dir.path(), opts).unwrap();
        let mut got: Vec<LogRecord> = store.scan(&ScanFilter::default()).unwrap().map(Result::unwrap).collect();
        // note: compaction reorders by time, so compare as multisets
        let key = |r: &LogRecord| (r.timestamp, format!("{:?}", r.fields));
        got.sort_by_key(key);
        expected.sort_by_key(key);
        prop_assert_eq!(got, expected.clone());

        // time-range scans return exactly the records inside the range
        if let Some(mid) = expected.get(expected.len() / 2) {
            let range = TimeRange::new(Some(mid.timestamp), None);
            let n = store.scan(&ScanFilter { time: range, fields: vec![] }).unwrap().count();
            prop_assert_eq!(n, expected.iter().filter(|r| r.timestamp >= mid.timestamp).count());
        }
    }
}
