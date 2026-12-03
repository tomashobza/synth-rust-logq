//! A directory of segments with one active (appendable) segment.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use logq_core::{LogRecord, ScanFilter, TimeRange, Timestamp, Value};
use tracing::{info, warn};

use crate::error::{Result, StoreError};
use crate::meta::{BlockMeta, FieldStats, SegmentMeta};
use crate::segment::{
    SegmentWriter, parse_segment_file_name, read_block, read_sealed_meta, recover, seal_recovered,
    segment_file_name, sync_dir,
};

const SEGMENTS_DIR: &str = "segments";
const LOCK_FILE: &str = "LOCK";

#[derive(Debug, Clone, Copy)]
pub struct StoreOptions {
    /// A block is cut once it holds this many records...
    pub block_max_records: usize,
    /// ...or roughly this many uncompressed bytes.
    pub block_max_bytes: usize,
    /// The active segment is sealed once it grows past this size.
    pub segment_max_bytes: u64,
    /// Segments smaller than this are merged by [`Store::compact`].
    pub compact_below_bytes: u64,
    /// fsync after every block. Turning it off trades durability of the last blocks for
    /// throughput; sealing and compaction always sync.
    pub fsync: bool,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            block_max_records: 4096,
            block_max_bytes: 1 << 20,
            segment_max_bytes: 64 << 20,
            compact_below_bytes: 16 << 20,
            fsync: true,
        }
    }
}

#[derive(Debug)]
struct Sealed {
    path: PathBuf,
    meta: SegmentMeta,
    size: u64,
}

/// Append-only log store.
///
/// Writes are buffered in memory until a block fills up or [`Store::flush`] is called;
/// only flushed data survives a crash. The store holds an exclusive lock on its
/// directory for its lifetime.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    seg_dir: PathBuf,
    opts: StoreOptions,
    _lock: File,
    sealed: Vec<Arc<Sealed>>,
    active: Option<SegmentWriter>,
    buffer: Vec<LogRecord>,
    buffer_bytes: usize,
    next_id: u64,
}

/// Summary of a store's contents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub segments: usize,
    pub blocks: usize,
    pub records: u64,
    pub buffered_records: u64,
    pub disk_bytes: u64,
    pub min_ts: Option<Timestamp>,
    pub max_ts: Option<Timestamp>,
}

/// Counters collected while a [`Scan`] runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub segments_total: u64,
    pub segments_pruned: u64,
    pub blocks_read: u64,
    pub blocks_pruned: u64,
    pub records_read: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionReport {
    /// Segment ids merged, grouped per output segment.
    pub merged: Vec<Vec<u64>>,
    pub created: Vec<u64>,
    pub records: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenReport {
    pub recovered_segments: Vec<u64>,
    pub truncated_bytes: u64,
    pub removed_replaced: Vec<u64>,
    pub removed_temp_files: usize,
    pub quarantined: Vec<PathBuf>,
}

fn estimate_size(r: &LogRecord) -> usize {
    16 + r
        .fields
        .iter()
        .map(|(k, v)| {
            k.len()
                + 2
                + match v {
                    Value::Str(s) => s.len() + 1,
                    _ => 9,
                }
        })
        .sum::<usize>()
}

impl Store {
    pub fn open(dir: impl AsRef<Path>, opts: StoreOptions) -> Result<Self> {
        Self::open_with_report(dir, opts).map(|(s, _)| s)
    }

    /// Opens (creating if needed) a store and reports any repair work done.
    pub fn open_with_report(
        dir: impl AsRef<Path>,
        opts: StoreOptions,
    ) -> Result<(Self, OpenReport)> {
        let dir = dir.as_ref().to_owned();
        let seg_dir = dir.join(SEGMENTS_DIR);
        fs::create_dir_all(&seg_dir).map_err(|e| StoreError::io(&seg_dir, e))?;
        let lock_path = dir.join(LOCK_FILE);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| StoreError::io(&lock_path, e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StoreError::Locked { path: dir }),
            Err(TryLockError::Error(e)) => return Err(StoreError::io(&lock_path, e)),
        }

        let mut report = OpenReport::default();
        let mut found: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&seg_dir).map_err(|e| StoreError::io(&seg_dir, e))? {
            let entry = entry.map_err(|e| StoreError::io(&seg_dir, e))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tmp") {
                fs::remove_file(&path).map_err(|e| StoreError::io(&path, e))?;
                report.removed_temp_files += 1;
            } else if let Some(id) = parse_segment_file_name(&name) {
                found.push((id, path));
            }
        }
        found.sort();

        let mut sealed = Vec::new();
        let mut max_id = 0;
        for (id, path) in found {
            max_id = max_id.max(id);
            let meta = match read_sealed_meta(&path) {
                Ok(Some(meta)) => meta,
                Ok(None) => {
                    let rec = recover(&path)?;
                    report.truncated_bytes += rec.file_len - rec.valid_len;
                    report.recovered_segments.push(id);
                    warn!(
                        segment = id,
                        records = rec.meta.record_count,
                        torn_bytes = rec.file_len - rec.valid_len,
                        "recovering unsealed segment"
                    );
                    if rec.meta.is_empty() {
                        fs::remove_file(&path).map_err(|e| StoreError::io(&path, e))?;
                        continue;
                    }
                    seal_recovered(&path, &rec)?
                }
                Err(StoreError::Corrupt { reason, .. }) => {
                    let aside = path.with_extension("lqs.corrupt");
                    warn!(segment = id, reason, "quarantining unreadable segment");
                    fs::rename(&path, &aside).map_err(|e| StoreError::io(&path, e))?;
                    report.quarantined.push(aside);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let size = fs::metadata(&path)
                .map_err(|e| StoreError::io(&path, e))?
                .len();
            sealed.push(Sealed { path, meta, size });
        }

        let replaced: BTreeSet<u64> = sealed
            .iter()
            .flat_map(|s| s.meta.replaces.iter().copied())
            .collect();
        sealed.retain(|s| {
            if replaced.contains(&s.meta.id) {
                report.removed_replaced.push(s.meta.id);
                if let Err(e) = fs::remove_file(&s.path) {
                    warn!(segment = s.meta.id, error = %e, "failed to remove replaced segment");
                }
                false
            } else {
                true
            }
        });
        if !report.removed_replaced.is_empty() || !report.recovered_segments.is_empty() {
            sync_dir(&seg_dir).map_err(|e| StoreError::io(&seg_dir, e))?;
            info!(?report, "store repaired on open");
        }

        let store = Self {
            dir,
            seg_dir,
            opts,
            _lock: lock,
            sealed: sealed.into_iter().map(Arc::new).collect(),
            active: None,
            buffer: Vec::new(),
            buffer_bytes: 0,
            next_id: max_id + 1,
        };
        Ok((store, report))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn options(&self) -> &StoreOptions {
        &self.opts
    }

    /// Buffers records, writing full blocks as they fill up.
    pub fn append(&mut self, records: impl IntoIterator<Item = LogRecord>) -> Result<()> {
        for r in records {
            self.buffer_bytes += estimate_size(&r);
            self.buffer.push(r);
            if self.buffer.len() >= self.opts.block_max_records
                || self.buffer_bytes >= self.opts.block_max_bytes
            {
                self.flush()?;
            }
        }
        Ok(())
    }

    /// Writes buffered records as a block (durable when fsync is on) and rotates the
    /// active segment if it is full.
    pub fn flush(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        if self.active.is_none() {
            let id = self.take_id();
            let path = self.seg_dir.join(segment_file_name(id));
            self.active = Some(SegmentWriter::create(&path, id, self.opts.fsync)?);
        }
        let writer = self.active.as_mut().expect("active segment");
        writer.write_block(&self.buffer)?;
        self.buffer.clear();
        self.buffer_bytes = 0;
        if writer.len() >= self.opts.segment_max_bytes {
            self.seal_active()?;
        }
        Ok(())
    }

    /// Seals the active segment so it becomes immutable and eligible for compaction.
    pub fn seal_active(&mut self) -> Result<()> {
        if let Some(writer) = self.active.take() {
            let path = writer.path().to_owned();
            let meta = writer.seal()?;
            let size = fs::metadata(&path)
                .map_err(|e| StoreError::io(&path, e))?
                .len();
            self.sealed.push(Arc::new(Sealed { path, meta, size }));
        }
        Ok(())
    }

    /// Flushes and seals everything. Prefer this over dropping the store.
    pub fn close(mut self) -> Result<()> {
        self.flush()?;
        self.seal_active()
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn stats(&self) -> StoreStats {
        let mut st = StoreStats::default();
        let metas = self
            .sealed
            .iter()
            .map(|s| (&s.meta, s.size))
            .chain(self.active.iter().map(|w| (w.meta(), w.len())));
        for (meta, size) in metas {
            st.segments += 1;
            st.blocks += meta.blocks.len();
            st.records += meta.record_count;
            st.disk_bytes += size;
            if !meta.is_empty() {
                st.min_ts = Some(st.min_ts.map_or(meta.min_ts, |t| t.min(meta.min_ts)));
                st.max_ts = Some(st.max_ts.map_or(meta.max_ts, |t| t.max(meta.max_ts)));
            }
        }
        st.buffered_records = self.buffer.len() as u64;
        st.records += st.buffered_records;
        for r in &self.buffer {
            st.min_ts = Some(st.min_ts.map_or(r.timestamp, |t| t.min(r.timestamp)));
            st.max_ts = Some(st.max_ts.map_or(r.timestamp, |t| t.max(r.timestamp)));
        }
        st
    }

    /// Field index merged across all written segments (buffered records excluded).
    pub fn fields(&self) -> BTreeMap<String, FieldStats> {
        let mut all = SegmentMeta::new(0);
        for s in &self.sealed {
            all.merge_fields(&s.meta);
        }
        if let Some(w) = &self.active {
            all.merge_fields(w.meta());
        }
        all.fields
    }

    /// Starts a scan over a consistent snapshot of the store. Records outside
    /// `filter.time` are skipped; field hints are only used to skip whole segments.
    pub fn scan(&self, filter: &ScanFilter) -> Result<Scan> {
        let mut stats = ScanStats::default();
        let mut sources: Vec<(Timestamp, Source)> = Vec::new();
        let mut add = |path: &Path, meta: &SegmentMeta, stats: &mut ScanStats| -> Result<()> {
            stats.segments_total += 1;
            if !meta.may_match(filter) {
                stats.segments_pruned += 1;
                stats.blocks_pruned += meta.blocks.len() as u64;
                return Ok(());
            }
            let blocks: VecDeque<BlockMeta> = meta
                .blocks
                .iter()
                .filter(|b| {
                    let keep = filter.time.overlaps(b.min_ts, b.max_ts);
                    if !keep {
                        stats.blocks_pruned += 1;
                    }
                    keep
                })
                .copied()
                .collect();
            if blocks.is_empty() {
                return Ok(());
            }
            let file = File::open(path).map_err(|e| StoreError::io(path, e))?;
            sources.push((
                meta.min_ts,
                Source::Blocks {
                    path: path.to_owned(),
                    file,
                    blocks,
                },
            ));
            Ok(())
        };
        for s in &self.sealed {
            add(&s.path, &s.meta, &mut stats)?;
        }
        if let Some(w) = &self.active
            && !w.is_empty()
        {
            add(w.path(), w.meta(), &mut stats)?;
        }
        sources.sort_by_key(|(ts, _)| *ts);
        let mut sources: VecDeque<Source> = sources.into_iter().map(|(_, s)| s).collect();
        if !self.buffer.is_empty() {
            sources.push_back(Source::Memory(self.buffer.clone()));
        }
        Ok(Scan {
            sources,
            current: Vec::new().into_iter(),
            time: filter.time,
            stats,
        })
    }

    /// Merges small sealed segments. Data in each output segment is sorted by time.
    ///
    /// Crash safety: the merged segment is written to a temp file, synced, then renamed
    /// into place before the inputs are deleted. It records the ids it replaces, so if
    /// the process dies before the deletes, [`Store::open`] completes them.
    pub fn compact(&mut self) -> Result<CompactionReport> {
        let mut candidates: Vec<Arc<Sealed>> = self
            .sealed
            .iter()
            .filter(|s| s.size < self.opts.compact_below_bytes)
            .cloned()
            .collect();
        candidates.sort_by_key(|s| (s.meta.min_ts, s.meta.id));
        let mut batches: Vec<Vec<Arc<Sealed>>> = Vec::new();
        let mut cur: Vec<Arc<Sealed>> = Vec::new();
        let mut cur_size = 0;
        for s in candidates {
            if !cur.is_empty() && cur_size + s.size > self.opts.segment_max_bytes {
                batches.push(std::mem::take(&mut cur));
                cur_size = 0;
            }
            cur_size += s.size;
            cur.push(s);
        }
        batches.push(cur);

        let mut report = CompactionReport::default();
        for batch in batches.into_iter().filter(|b| b.len() >= 2) {
            let ids: Vec<u64> = batch.iter().map(|s| s.meta.id).collect();
            let new = self.merge(&batch)?;
            report.records += new.meta.record_count;
            report.created.push(new.meta.id);
            report.merged.push(ids.clone());
            self.sealed.retain(|s| !ids.contains(&s.meta.id));
            self.sealed.push(Arc::new(new));
            for old in &batch {
                fs::remove_file(&old.path).map_err(|e| StoreError::io(&old.path, e))?;
            }
            sync_dir(&self.seg_dir).map_err(|e| StoreError::io(&self.seg_dir, e))?;
            info!(merged = ?ids, "compacted segments");
        }
        Ok(report)
    }

    fn merge(&mut self, batch: &[Arc<Sealed>]) -> Result<Sealed> {
        // shortcut: the whole batch is merged in memory (bounded by segment_max_bytes of
        // compressed input); switch to a k-way merge of block iterators if that grows
        let mut records = Vec::new();
        for s in batch {
            let mut file = File::open(&s.path).map_err(|e| StoreError::io(&s.path, e))?;
            for b in &s.meta.blocks {
                records.extend(read_block(&mut file, &s.path, b)?);
            }
        }
        records.sort_by_key(|r| r.timestamp);
        let id = self.take_id();
        let final_path = self.seg_dir.join(segment_file_name(id));
        let tmp_path = final_path.with_extension("lqs.tmp");
        let mut writer = SegmentWriter::create(&tmp_path, id, false)?;
        writer.meta_mut().replaces = batch.iter().map(|s| s.meta.id).collect();
        for chunk in records.chunks(self.opts.block_max_records.max(1)) {
            writer.write_block(chunk)?;
        }
        let meta = writer.seal()?;
        fs::rename(&tmp_path, &final_path).map_err(|e| StoreError::io(&tmp_path, e))?;
        sync_dir(&self.seg_dir).map_err(|e| StoreError::io(&self.seg_dir, e))?;
        let size = fs::metadata(&final_path)
            .map_err(|e| StoreError::io(&final_path, e))?
            .len();
        Ok(Sealed {
            path: final_path,
            meta,
            size,
        })
    }

    /// Deletes sealed segments whose newest record is older than `cutoff`.
    /// Returns the number of records removed.
    pub fn drop_before(&mut self, cutoff: Timestamp) -> Result<u64> {
        let (old, keep): (Vec<_>, Vec<_>) =
            self.sealed.drain(..).partition(|s| s.meta.max_ts < cutoff);
        self.sealed = keep;
        let mut removed = 0;
        for s in old {
            fs::remove_file(&s.path).map_err(|e| StoreError::io(&s.path, e))?;
            removed += s.meta.record_count;
        }
        if removed > 0 {
            sync_dir(&self.seg_dir).map_err(|e| StoreError::io(&self.seg_dir, e))?;
        }
        Ok(removed)
    }

    /// Ids of sealed segments, oldest data first.
    pub fn segment_ids(&self) -> Vec<u64> {
        let mut v: Vec<(Timestamp, u64)> = self
            .sealed
            .iter()
            .map(|s| (s.meta.min_ts, s.meta.id))
            .collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // best effort: the active segment stays unsealed and is recovered on next open
        if let Err(e) = self.flush() {
            warn!(error = %e, "failed to flush buffered records on drop");
        }
    }
}

#[derive(Debug)]
enum Source {
    Blocks {
        path: PathBuf,
        file: File,
        blocks: VecDeque<BlockMeta>,
    },
    Memory(Vec<LogRecord>),
}

/// Iterator over the records of a store snapshot. Independent of the [`Store`] borrow,
/// so it can run while new data is appended.
#[derive(Debug)]
pub struct Scan {
    sources: VecDeque<Source>,
    current: std::vec::IntoIter<LogRecord>,
    time: TimeRange,
    stats: ScanStats,
}

impl Scan {
    pub fn stats(&self) -> ScanStats {
        self.stats
    }

    fn refill(&mut self) -> Option<Result<()>> {
        loop {
            let source = self.sources.front_mut()?;
            match source {
                Source::Memory(records) => {
                    let records = std::mem::take(records);
                    self.sources.pop_front();
                    self.current = records.into_iter();
                    return Some(Ok(()));
                }
                Source::Blocks { path, file, blocks } => match blocks.pop_front() {
                    None => {
                        self.sources.pop_front();
                    }
                    Some(b) => {
                        self.stats.blocks_read += 1;
                        match read_block(file, path, &b) {
                            Ok(records) => {
                                self.current = records.into_iter();
                                return Some(Ok(()));
                            }
                            Err(e) => {
                                self.sources.pop_front();
                                return Some(Err(e));
                            }
                        }
                    }
                },
            }
        }
    }
}

impl Iterator for Scan {
    type Item = Result<LogRecord>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            for r in self.current.by_ref() {
                if self.time.contains(r.timestamp) {
                    self.stats.records_read += 1;
                    return Some(Ok(r));
                }
            }
            if let Err(e) = self.refill()? {
                return Some(Err(e));
            }
        }
    }
}
