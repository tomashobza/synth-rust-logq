//! Per-segment metadata: time bounds, block index and the field index used for pruning.

use std::collections::{BTreeMap, BTreeSet};

use logq_core::{LogRecord, ScanFilter, Timestamp, Value};

use crate::codec::{CodecError, Decoder, Encoder};

/// Fields with more distinct values than this are marked high-cardinality and
/// stop contributing to value pruning.
pub const MAX_INDEXED_VALUES: usize = 64;
// note: long strings (stack traces, URLs with ids) are never useful pruning keys
const MAX_INDEXED_VALUE_LEN: usize = 128;
const META_VERSION: u8 = 1;

/// Location and bounds of one compressed block inside a segment file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockMeta {
    pub offset: u64,
    /// Total length including the block header.
    pub len: u64,
    pub count: u32,
    pub min_ts: Timestamp,
    pub max_ts: Timestamp,
}

/// What a segment knows about one field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FieldStats {
    /// Number of records carrying a non-null value for the field.
    pub present: u64,
    /// Every distinct value, or `None` once the field exceeded the index limits.
    pub values: Option<BTreeSet<Value>>,
}

impl FieldStats {
    fn observe(&mut self, v: &Value) {
        if v.is_null() {
            return;
        }
        if self.present == 0 {
            self.values = Some(BTreeSet::new());
        }
        self.present += 1;
        let indexable = match v {
            Value::Str(s) => s.len() <= MAX_INDEXED_VALUE_LEN,
            Value::Float(_) | Value::Time(_) => false,
            _ => true,
        };
        match (&mut self.values, indexable) {
            (Some(set), true) => {
                if !set.contains(v) {
                    if set.len() >= MAX_INDEXED_VALUES {
                        self.values = None;
                    } else {
                        set.insert(v.clone());
                    }
                }
            }
            (vals, false) => *vals = None,
            (None, true) => {}
        }
    }

    fn merge(&mut self, other: &FieldStats) {
        let was_empty = self.present == 0;
        self.present += other.present;
        self.values = match (was_empty, self.values.take(), &other.values) {
            (true, _, theirs) => theirs.clone(),
            (false, Some(mut mine), Some(theirs)) => {
                mine.extend(theirs.iter().cloned());
                (mine.len() <= MAX_INDEXED_VALUES).then_some(mine)
            }
            _ => None,
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SegmentMeta {
    pub id: u64,
    pub record_count: u64,
    pub min_ts: Timestamp,
    pub max_ts: Timestamp,
    pub blocks: Vec<BlockMeta>,
    pub fields: BTreeMap<String, FieldStats>,
    /// Segment ids this one supersedes (set by compaction). On open, any segment listed
    /// here is deleted, which finishes a compaction interrupted by a crash.
    pub replaces: Vec<u64>,
}

impl SegmentMeta {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            min_ts: Timestamp::MAX,
            max_ts: Timestamp::MIN,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.record_count == 0
    }

    pub fn add_block(&mut self, block: BlockMeta, records: &[LogRecord]) {
        self.record_count += u64::from(block.count);
        self.min_ts = self.min_ts.min(block.min_ts);
        self.max_ts = self.max_ts.max(block.max_ts);
        self.blocks.push(block);
        for r in records {
            for (k, v) in &r.fields {
                self.fields.entry(k.clone()).or_default().observe(v);
            }
        }
    }

    /// Folds another segment's field index into this one (used by compaction stats).
    pub fn merge_fields(&mut self, other: &SegmentMeta) {
        for (k, s) in &other.fields {
            self.fields.entry(k.clone()).or_default().merge(s);
        }
    }

    /// Whether a scan with `filter` could possibly find a record in this segment.
    pub fn may_match(&self, filter: &ScanFilter) -> bool {
        if self.is_empty() || !filter.time.overlaps(self.min_ts, self.max_ts) {
            return false;
        }
        filter
            .fields
            .iter()
            .all(|hint| match self.fields.get(&hint.field) {
                None => false,
                Some(stats) if stats.present == 0 => false,
                Some(FieldStats { values: None, .. }) => true,
                Some(FieldStats {
                    values: Some(set), ..
                }) => set.iter().any(|v| hint.matches(v)),
            })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.u8(META_VERSION);
        e.varint(self.id);
        e.varint(self.record_count);
        e.ivarint(self.min_ts.as_nanos());
        e.ivarint(self.max_ts.as_nanos());
        e.varint(self.blocks.len() as u64);
        for b in &self.blocks {
            e.varint(b.offset);
            e.varint(b.len);
            e.varint(u64::from(b.count));
            e.ivarint(b.min_ts.as_nanos());
            e.ivarint(b.max_ts.as_nanos());
        }
        e.varint(self.fields.len() as u64);
        for (k, s) in &self.fields {
            e.str(k);
            e.varint(s.present);
            match &s.values {
                None => e.u8(0),
                Some(set) => {
                    e.u8(1);
                    e.varint(set.len() as u64);
                    for v in set {
                        e.value(v);
                    }
                }
            }
        }
        e.varint(self.replaces.len() as u64);
        for id in &self.replaces {
            e.varint(*id);
        }
        e.buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, CodecError> {
        let mut d = Decoder::new(buf);
        let version = d.u8()?;
        if version != META_VERSION {
            return Err(CodecError {
                offset: 0,
                reason: "unsupported metadata version",
            });
        }
        let id = d.varint()?;
        let record_count = d.varint()?;
        let min_ts = Timestamp::from_nanos(d.ivarint()?);
        let max_ts = Timestamp::from_nanos(d.ivarint()?);
        let nblocks = d.len()?;
        let mut blocks = Vec::with_capacity(nblocks);
        for _ in 0..nblocks {
            blocks.push(BlockMeta {
                offset: d.varint()?,
                len: d.varint()?,
                count: u32::try_from(d.varint()?).map_err(|_| CodecError {
                    offset: 0,
                    reason: "block count overflow",
                })?,
                min_ts: Timestamp::from_nanos(d.ivarint()?),
                max_ts: Timestamp::from_nanos(d.ivarint()?),
            });
        }
        let nfields = d.len()?;
        let mut fields = BTreeMap::new();
        for _ in 0..nfields {
            let k = d.string()?;
            let present = d.varint()?;
            let values = match d.u8()? {
                0 => None,
                _ => {
                    let n = d.len()?;
                    let mut set = BTreeSet::new();
                    for _ in 0..n {
                        set.insert(d.value()?);
                    }
                    Some(set)
                }
            };
            fields.insert(k, FieldStats { present, values });
        }
        let nrep = d.len()?;
        let mut replaces = Vec::with_capacity(nrep);
        for _ in 0..nrep {
            replaces.push(d.varint()?);
        }
        Ok(Self {
            id,
            record_count,
            min_ts,
            max_ts,
            blocks,
            fields,
            replaces,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logq_core::{FieldHint, TimeRange};

    fn meta_with(values: &[(&str, Value)], n: usize) -> SegmentMeta {
        let mut m = SegmentMeta::new(7);
        let recs: Vec<LogRecord> = (0..n)
            .map(|i| {
                let mut r = LogRecord::new(Timestamp::from_secs(100 + i as i64));
                for (k, v) in values {
                    r.insert(*k, v.clone());
                }
                r
            })
            .collect();
        m.add_block(
            BlockMeta {
                offset: 24,
                len: 100,
                count: n as u32,
                min_ts: Timestamp::from_secs(100),
                max_ts: Timestamp::from_secs(100 + n as i64 - 1),
            },
            &recs,
        );
        m
    }

    fn hint(field: &str, v: Value) -> ScanFilter {
        ScanFilter {
            time: TimeRange::ALL,
            fields: vec![FieldHint {
                field: field.into(),
                values: vec![v],
            }],
        }
    }

    #[test]
    fn pruning_by_time_and_fields() {
        let m = meta_with(
            &[("service", "api".into()), ("status", Value::Int(500))],
            10,
        );
        assert!(m.may_match(&ScanFilter::default()));
        assert!(!m.may_match(&ScanFilter {
            time: TimeRange::new(Some(Timestamp::from_secs(110)), None),
            fields: vec![]
        }));
        assert!(m.may_match(&hint("service", "api".into())));
        assert!(!m.may_match(&hint("service", "web".into())));
        assert!(!m.may_match(&hint("missing", "x".into())));
        assert!(m.may_match(&hint("status", "500".into())));
        assert!(!m.may_match(&hint("status", Value::Int(200))));
    }

    #[test]
    fn high_cardinality_and_unindexable_fields_never_prune() {
        let mut m = SegmentMeta::new(1);
        let recs: Vec<LogRecord> = (0..100)
            .map(|i| {
                LogRecord::new(Timestamp::from_secs(i))
                    .with("user", format!("u{i}"))
                    .with("latency", 0.5f64)
            })
            .collect();
        m.add_block(
            BlockMeta {
                offset: 0,
                len: 1,
                count: 100,
                min_ts: Timestamp::from_secs(0),
                max_ts: Timestamp::from_secs(99),
            },
            &recs,
        );
        assert_eq!(m.fields["user"].values, None);
        assert_eq!(m.fields["user"].present, 100);
        assert!(m.may_match(&hint("user", "nobody".into())));
        assert!(m.may_match(&hint("latency", Value::Float(9.0))));
    }

    #[test]
    fn encode_decode() {
        let mut m = meta_with(&[("service", "api".into()), ("n", Value::Null)], 3);
        m.replaces = vec![1, 2];
        let decoded = SegmentMeta::decode(&m.encode()).unwrap();
        assert_eq!(decoded, m);
        let mut bad = m.encode();
        bad[0] = 9;
        assert!(SegmentMeta::decode(&bad).is_err());
    }

    #[test]
    fn merge_field_stats() {
        let a = meta_with(&[("s", "x".into())], 1);
        let b = meta_with(&[("s", "y".into()), ("t", Value::Int(1))], 1);
        let mut m = SegmentMeta::new(3);
        m.merge_fields(&a);
        m.merge_fields(&b);
        assert_eq!(m.fields["s"].present, 2);
        assert_eq!(m.fields["s"].values.as_ref().unwrap().len(), 2);
        assert_eq!(m.fields["t"].present, 1);
    }
}
