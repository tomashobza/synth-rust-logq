//! Segment files.
//!
//! ```text
//! file    := header block* footer?
//! header  := "LOGQSEG\0" version:u32 segment_id:u64 reserved:u32          (24 bytes)
//! block   := "BLK1" payload_len:u32 raw_len:u32 count:u32
//!            min_ts:i64 max_ts:i64 payload_crc:u32 header_crc:u32 payload  (40 + n bytes)
//! footer  := meta trailer
//! trailer := meta_len:u32 meta_crc:u32 "LQSEGEND"                          (16 bytes)
//! ```
//!
//! All integers are little-endian. The payload is an LZ4 block of the
//! [`codec`](crate::codec) record encoding. A segment without a valid trailer is
//! "unsealed": it was being appended to when the process stopped, and
//! [`recover`] rebuilds its metadata from the blocks that pass their checksums.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use logq_core::{LogRecord, Timestamp};

use crate::codec::{decode_records, encode_records};
use crate::error::StoreError;
use crate::meta::{BlockMeta, SegmentMeta};

pub const SEGMENT_MAGIC: &[u8; 8] = b"LOGQSEG\0";
pub const TRAILER_MAGIC: &[u8; 8] = b"LQSEGEND";
pub const BLOCK_MAGIC: &[u8; 4] = b"BLK1";
pub const FORMAT_VERSION: u32 = 1;
pub const HEADER_LEN: u64 = 24;
pub const BLOCK_HEADER_LEN: u64 = 40;
pub const TRAILER_LEN: u64 = 16;
// note: upper bound for a single block so a corrupt length cannot trigger a huge allocation
const MAX_BLOCK_BYTES: u32 = 256 * 1024 * 1024;

pub fn segment_file_name(id: u64) -> String {
    format!("seg-{id:020}.lqs")
}

/// Parses `seg-<id>.lqs` back into the id.
pub fn parse_segment_file_name(name: &str) -> Option<u64> {
    name.strip_prefix("seg-")?
        .strip_suffix(".lqs")?
        .parse()
        .ok()
}

fn segment_header(id: u64) -> [u8; HEADER_LEN as usize] {
    let mut h = [0u8; HEADER_LEN as usize];
    h[..8].copy_from_slice(SEGMENT_MAGIC);
    h[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    h[12..20].copy_from_slice(&id.to_le_bytes());
    h
}

fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().expect("4 bytes"))
}

fn le_i64(b: &[u8]) -> i64 {
    i64::from_le_bytes(b[..8].try_into().expect("8 bytes"))
}

/// Durably flushes directory entries (new, renamed or removed files).
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    // note: Windows cannot open directories as files; NTFS metadata is journaled anyway
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Appends blocks to a segment file and finally seals it with a footer.
#[derive(Debug)]
pub struct SegmentWriter {
    path: PathBuf,
    file: File,
    meta: SegmentMeta,
    len: u64,
    fsync: bool,
}

impl SegmentWriter {
    /// Creates a new segment file. Fails if it already exists.
    pub fn create(path: &Path, id: u64, fsync: bool) -> Result<Self, StoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| StoreError::io(path, e))?;
        file.write_all(&segment_header(id))
            .map_err(|e| StoreError::io(path, e))?;
        if fsync {
            file.sync_all().map_err(|e| StoreError::io(path, e))?;
            if let Some(dir) = path.parent() {
                sync_dir(dir).map_err(|e| StoreError::io(dir, e))?;
            }
        }
        Ok(Self {
            path: path.to_owned(),
            file,
            meta: SegmentMeta::new(id),
            len: HEADER_LEN,
            fsync,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn meta(&self) -> &SegmentMeta {
        &self.meta
    }

    pub fn meta_mut(&mut self) -> &mut SegmentMeta {
        &mut self.meta
    }

    /// Bytes written so far.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.meta.is_empty()
    }

    /// Compresses and appends one block; durable on return when fsync is enabled.
    pub fn write_block(&mut self, records: &[LogRecord]) -> Result<BlockMeta, StoreError> {
        assert!(!records.is_empty(), "blocks must not be empty");
        let raw = encode_records(records);
        let payload = lz4_flex::block::compress(&raw);
        let (min_ts, max_ts) = records
            .iter()
            .fold((Timestamp::MAX, Timestamp::MIN), |(lo, hi), r| {
                (lo.min(r.timestamp), hi.max(r.timestamp))
            });
        let mut header = [0u8; BLOCK_HEADER_LEN as usize];
        header[..4].copy_from_slice(BLOCK_MAGIC);
        header[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        header[8..12].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        header[12..16].copy_from_slice(&(records.len() as u32).to_le_bytes());
        header[16..24].copy_from_slice(&min_ts.as_nanos().to_le_bytes());
        header[24..32].copy_from_slice(&max_ts.as_nanos().to_le_bytes());
        header[32..36].copy_from_slice(&crc32fast::hash(&payload).to_le_bytes());
        let hcrc = crc32fast::hash(&header[..36]);
        header[36..40].copy_from_slice(&hcrc.to_le_bytes());

        let mut buf = Vec::with_capacity(header.len() + payload.len());
        buf.extend_from_slice(&header);
        buf.extend_from_slice(&payload);
        self.file
            .write_all(&buf)
            .map_err(|e| StoreError::io(&self.path, e))?;
        if self.fsync {
            self.file
                .sync_data()
                .map_err(|e| StoreError::io(&self.path, e))?;
        }
        let block = BlockMeta {
            offset: self.len,
            len: buf.len() as u64,
            count: records.len() as u32,
            min_ts,
            max_ts,
        };
        self.len += block.len;
        self.meta.add_block(block, records);
        Ok(block)
    }

    /// Writes the footer and syncs. The returned metadata describes the sealed file.
    pub fn seal(mut self) -> Result<SegmentMeta, StoreError> {
        let meta_bytes = self.meta.encode();
        let mut trailer = [0u8; TRAILER_LEN as usize];
        trailer[..4].copy_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
        trailer[4..8].copy_from_slice(&crc32fast::hash(&meta_bytes).to_le_bytes());
        trailer[8..].copy_from_slice(TRAILER_MAGIC);
        let mut buf = meta_bytes;
        buf.extend_from_slice(&trailer);
        self.file
            .write_all(&buf)
            .map_err(|e| StoreError::io(&self.path, e))?;
        // note: sealing always syncs, even with fsync disabled, so a sealed footer is never torn
        self.file
            .sync_all()
            .map_err(|e| StoreError::io(&self.path, e))?;
        Ok(self.meta)
    }
}

fn read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

/// Reads the footer of a sealed segment. Returns `Ok(None)` if the file has no valid
/// trailer (unsealed or torn), and an error only for I/O failures or a bad header.
pub fn read_sealed_meta(path: &Path) -> Result<Option<SegmentMeta>, StoreError> {
    let mut file = File::open(path).map_err(|e| StoreError::io(path, e))?;
    let size = file.metadata().map_err(|e| StoreError::io(path, e))?.len();
    check_header(&mut file, path, size)?;
    if size < HEADER_LEN + TRAILER_LEN {
        return Ok(None);
    }
    let mut trailer = [0u8; TRAILER_LEN as usize];
    read_exact_at(&mut file, size - TRAILER_LEN, &mut trailer)
        .map_err(|e| StoreError::io(path, e))?;
    if &trailer[8..] != TRAILER_MAGIC {
        return Ok(None);
    }
    let meta_len = u64::from(le_u32(&trailer));
    if meta_len > size - HEADER_LEN - TRAILER_LEN {
        return Ok(None);
    }
    let mut meta_buf = vec![0u8; meta_len as usize];
    read_exact_at(&mut file, size - TRAILER_LEN - meta_len, &mut meta_buf)
        .map_err(|e| StoreError::io(path, e))?;
    if crc32fast::hash(&meta_buf) != le_u32(&trailer[4..]) {
        return Ok(None);
    }
    Ok(SegmentMeta::decode(&meta_buf).ok())
}

fn check_header(file: &mut File, path: &Path, size: u64) -> Result<u64, StoreError> {
    if size < HEADER_LEN {
        return Err(StoreError::corrupt(
            path,
            0,
            "file shorter than segment header",
        ));
    }
    let mut h = [0u8; HEADER_LEN as usize];
    read_exact_at(file, 0, &mut h).map_err(|e| StoreError::io(path, e))?;
    if &h[..8] != SEGMENT_MAGIC {
        return Err(StoreError::corrupt(path, 0, "bad segment magic"));
    }
    let version = le_u32(&h[8..]);
    if version != FORMAT_VERSION {
        return Err(StoreError::corrupt(
            path,
            8,
            "unsupported segment format version",
        ));
    }
    Ok(u64::from_le_bytes(h[12..20].try_into().expect("8 bytes")))
}

struct BlockHeader {
    payload_len: u32,
    raw_len: u32,
    count: u32,
    min_ts: Timestamp,
    max_ts: Timestamp,
    payload_crc: u32,
}

fn parse_block_header(h: &[u8; BLOCK_HEADER_LEN as usize]) -> Result<BlockHeader, &'static str> {
    if &h[..4] != BLOCK_MAGIC {
        return Err("bad block magic");
    }
    if crc32fast::hash(&h[..36]) != le_u32(&h[36..]) {
        return Err("block header checksum mismatch");
    }
    let bh = BlockHeader {
        payload_len: le_u32(&h[4..]),
        raw_len: le_u32(&h[8..]),
        count: le_u32(&h[12..]),
        min_ts: Timestamp::from_nanos(le_i64(&h[16..])),
        max_ts: Timestamp::from_nanos(le_i64(&h[24..])),
        payload_crc: le_u32(&h[32..]),
    };
    if bh.payload_len > MAX_BLOCK_BYTES || bh.raw_len > MAX_BLOCK_BYTES {
        return Err("block length out of range");
    }
    Ok(bh)
}

/// Reads and verifies the block at `block.offset`.
pub fn read_block(
    file: &mut File,
    path: &Path,
    block: &BlockMeta,
) -> Result<Vec<LogRecord>, StoreError> {
    let mut h = [0u8; BLOCK_HEADER_LEN as usize];
    read_exact_at(file, block.offset, &mut h).map_err(|e| StoreError::io(path, e))?;
    let bh = parse_block_header(&h).map_err(|r| StoreError::corrupt(path, block.offset, r))?;
    let mut payload = vec![0u8; bh.payload_len as usize];
    file.read_exact(&mut payload)
        .map_err(|e| StoreError::io(path, e))?;
    decode_block(path, block.offset, &bh, &payload)
}

fn decode_block(
    path: &Path,
    offset: u64,
    bh: &BlockHeader,
    payload: &[u8],
) -> Result<Vec<LogRecord>, StoreError> {
    if crc32fast::hash(payload) != bh.payload_crc {
        return Err(StoreError::corrupt(
            path,
            offset,
            "block payload checksum mismatch",
        ));
    }
    let raw = lz4_flex::block::decompress(payload, bh.raw_len as usize)
        .map_err(|_| StoreError::corrupt(path, offset, "block decompression failed"))?;
    let records = decode_records(&raw).map_err(|e| StoreError::corrupt(path, offset, e.reason))?;
    if records.len() != bh.count as usize {
        return Err(StoreError::corrupt(
            path,
            offset,
            "block record count mismatch",
        ));
    }
    Ok(records)
}

/// Result of scanning an unsealed segment.
#[derive(Debug)]
pub struct Recovered {
    pub meta: SegmentMeta,
    /// Length of the valid prefix; anything after it is a torn or corrupt tail.
    pub valid_len: u64,
    pub file_len: u64,
}

/// Rebuilds metadata for an unsealed segment by walking its blocks until the first one
/// that is truncated or fails a checksum.
pub fn recover(path: &Path) -> Result<Recovered, StoreError> {
    let mut file = File::open(path).map_err(|e| StoreError::io(path, e))?;
    let file_len = file.metadata().map_err(|e| StoreError::io(path, e))?.len();
    let id = check_header(&mut file, path, file_len)?;
    let mut meta = SegmentMeta::new(id);
    let mut offset = HEADER_LEN;
    while offset + BLOCK_HEADER_LEN <= file_len {
        let mut h = [0u8; BLOCK_HEADER_LEN as usize];
        read_exact_at(&mut file, offset, &mut h).map_err(|e| StoreError::io(path, e))?;
        let Ok(bh) = parse_block_header(&h) else {
            break;
        };
        let end = offset + BLOCK_HEADER_LEN + u64::from(bh.payload_len);
        if end > file_len {
            break;
        }
        let mut payload = vec![0u8; bh.payload_len as usize];
        file.read_exact(&mut payload)
            .map_err(|e| StoreError::io(path, e))?;
        let Ok(records) = decode_block(path, offset, &bh, &payload) else {
            break;
        };
        meta.add_block(
            BlockMeta {
                offset,
                len: end - offset,
                count: bh.count,
                min_ts: bh.min_ts,
                max_ts: bh.max_ts,
            },
            &records,
        );
        offset = end;
    }
    Ok(Recovered {
        meta,
        valid_len: offset,
        file_len,
    })
}

/// Truncates a recovered segment to its valid prefix and appends a footer.
pub fn seal_recovered(path: &Path, rec: &Recovered) -> Result<SegmentMeta, StoreError> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| StoreError::io(path, e))?;
    file.set_len(rec.valid_len)
        .map_err(|e| StoreError::io(path, e))?;
    file.seek(SeekFrom::End(0))
        .map_err(|e| StoreError::io(path, e))?;
    let writer = SegmentWriter {
        path: path.to_owned(),
        file,
        meta: rec.meta.clone(),
        len: rec.valid_len,
        fsync: true,
    };
    writer.seal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use logq_core::Value;

    fn recs(start: i64, n: i64) -> Vec<LogRecord> {
        (start..start + n)
            .map(|i| {
                LogRecord::new(Timestamp::from_secs(i))
                    .with("i", Value::Int(i))
                    .with("svc", "api")
            })
            .collect()
    }

    #[test]
    fn file_names() {
        assert_eq!(segment_file_name(42), "seg-00000000000000000042.lqs");
        assert_eq!(parse_segment_file_name(&segment_file_name(42)), Some(42));
        assert_eq!(parse_segment_file_name("seg-1.lqs.tmp"), None);
        assert_eq!(parse_segment_file_name("other"), None);
    }

    #[test]
    fn write_seal_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(segment_file_name(1));
        let mut w = SegmentWriter::create(&path, 1, false).unwrap();
        let b1 = w.write_block(&recs(0, 10)).unwrap();
        let b2 = w.write_block(&recs(10, 5)).unwrap();
        assert_eq!(b2.offset, b1.offset + b1.len);
        let meta = w.seal().unwrap();
        assert_eq!(meta.record_count, 15);
        assert_eq!(meta.min_ts, Timestamp::from_secs(0));
        assert_eq!(meta.max_ts, Timestamp::from_secs(14));

        let read = read_sealed_meta(&path).unwrap().unwrap();
        assert_eq!(read, meta);
        let mut f = File::open(&path).unwrap();
        assert_eq!(
            read_block(&mut f, &path, &read.blocks[1]).unwrap(),
            recs(10, 5)
        );
    }

    #[test]
    fn create_refuses_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(segment_file_name(1));
        SegmentWriter::create(&path, 1, false).unwrap();
        assert!(SegmentWriter::create(&path, 1, false).is_err());
    }

    #[test]
    fn unsealed_segment_is_recovered_up_to_torn_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(segment_file_name(3));
        let mut w = SegmentWriter::create(&path, 3, true).unwrap();
        w.write_block(&recs(0, 4)).unwrap();
        let b2 = w.write_block(&recs(4, 4)).unwrap();
        drop(w);
        // simulate a crash halfway through writing the second block
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(b2.offset + b2.len / 2).unwrap();
        drop(f);

        assert!(read_sealed_meta(&path).unwrap().is_none());
        let rec = recover(&path).unwrap();
        assert_eq!(rec.meta.record_count, 4);
        assert_eq!(rec.valid_len, b2.offset);
        let meta = seal_recovered(&path, &rec).unwrap();
        assert_eq!(read_sealed_meta(&path).unwrap().unwrap(), meta);
    }

    #[test]
    fn corrupt_payload_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(segment_file_name(1));
        let mut w = SegmentWriter::create(&path, 1, false).unwrap();
        let b = w.write_block(&recs(0, 50)).unwrap();
        let meta = w.seal().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let flip = (b.offset + BLOCK_HEADER_LEN + 3) as usize;
        bytes[flip] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let mut f = File::open(&path).unwrap();
        let err = read_block(&mut f, &path, &meta.blocks[0]).unwrap_err();
        assert!(err.to_string().contains("checksum"), "{err}");
        // recovery stops at the corrupt block
        assert_eq!(recover(&path).unwrap().meta.record_count, 0);
    }

    #[test]
    fn corrupt_footer_reads_as_unsealed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(segment_file_name(1));
        let mut w = SegmentWriter::create(&path, 1, false).unwrap();
        w.write_block(&recs(0, 3)).unwrap();
        w.seal().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let n = bytes.len();
        bytes[n - TRAILER_LEN as usize - 2] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_sealed_meta(&path).unwrap().is_none());
        let rec = recover(&path).unwrap();
        assert_eq!(rec.meta.record_count, 3);
        assert!(rec.valid_len < rec.file_len);
    }

    #[test]
    fn bad_header_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(segment_file_name(1));
        std::fs::write(&path, b"definitely not a segment file").unwrap();
        assert!(read_sealed_meta(&path).is_err());
        std::fs::write(&path, b"short").unwrap();
        assert!(recover(&path).is_err());
    }
}
