//! Compact binary encoding for records and values (LEB128 varints, zigzag integers).

use std::collections::BTreeMap;

use logq_core::{LogRecord, Timestamp, Value};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("decode error at byte {offset}: {reason}")]
pub struct CodecError {
    pub offset: usize,
    pub reason: &'static str,
}

const TAG_NULL: u8 = 0;
const TAG_FALSE: u8 = 1;
const TAG_TRUE: u8 = 2;
const TAG_INT: u8 = 3;
const TAG_FLOAT: u8 = 4;
const TAG_STR: u8 = 5;
const TAG_TIME: u8 = 6;

// note: caps allocation from a corrupted length prefix that slipped past the checksum
const MAX_LEN: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct Encoder {
    pub buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    pub fn ivarint(&mut self, v: i64) {
        self.varint(((v << 1) ^ (v >> 63)) as u64);
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.varint(b.len() as u64);
        self.buf.extend_from_slice(b);
    }

    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    pub fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.u8(TAG_NULL),
            Value::Bool(false) => self.u8(TAG_FALSE),
            Value::Bool(true) => self.u8(TAG_TRUE),
            Value::Int(i) => {
                self.u8(TAG_INT);
                self.ivarint(*i);
            }
            Value::Float(f) => {
                self.u8(TAG_FLOAT);
                self.buf.extend_from_slice(&f.to_le_bytes());
            }
            Value::Str(s) => {
                self.u8(TAG_STR);
                self.str(s);
            }
            Value::Time(t) => {
                self.u8(TAG_TIME);
                self.ivarint(t.as_nanos());
            }
        }
    }

    pub fn record(&mut self, r: &LogRecord) {
        self.ivarint(r.timestamp.as_nanos());
        self.varint(r.fields.len() as u64);
        for (k, v) in &r.fields {
            self.str(k);
            self.value(v);
        }
    }
}

#[derive(Debug)]
pub struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn err(&self, reason: &'static str) -> CodecError {
        CodecError {
            offset: self.pos,
            reason,
        }
    }

    pub fn u8(&mut self) -> Result<u8, CodecError> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| self.err("unexpected end"))?;
        self.pos += 1;
        Ok(b)
    }

    pub fn varint(&mut self) -> Result<u64, CodecError> {
        let mut out = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            out |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err(self.err("varint too long"))
    }

    pub fn ivarint(&mut self) -> Result<i64, CodecError> {
        let v = self.varint()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    pub fn len(&mut self) -> Result<usize, CodecError> {
        let n = self.varint()?;
        if n > MAX_LEN || n as usize > self.buf.len() - self.pos {
            return Err(self.err("length exceeds buffer"));
        }
        Ok(n as usize)
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], CodecError> {
        let n = self.len()?;
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub fn string(&mut self) -> Result<String, CodecError> {
        let b = self.bytes()?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| self.err("invalid utf-8"))
    }

    pub fn value(&mut self) -> Result<Value, CodecError> {
        Ok(match self.u8()? {
            TAG_NULL => Value::Null,
            TAG_FALSE => Value::Bool(false),
            TAG_TRUE => Value::Bool(true),
            TAG_INT => Value::Int(self.ivarint()?),
            TAG_FLOAT => {
                let b = self
                    .buf
                    .get(self.pos..self.pos + 8)
                    .ok_or_else(|| self.err("truncated float"))?;
                self.pos += 8;
                Value::Float(f64::from_le_bytes(b.try_into().expect("8 bytes")))
            }
            TAG_STR => Value::Str(self.string()?),
            TAG_TIME => Value::Time(Timestamp::from_nanos(self.ivarint()?)),
            _ => return Err(self.err("unknown value tag")),
        })
    }

    pub fn record(&mut self) -> Result<LogRecord, CodecError> {
        let timestamp = Timestamp::from_nanos(self.ivarint()?);
        let n = self.varint()?;
        if n > self.buf.len() as u64 {
            return Err(self.err("field count exceeds buffer"));
        }
        let mut fields = BTreeMap::new();
        for _ in 0..n {
            let k = self.string()?;
            let v = self.value()?;
            fields.insert(k, v);
        }
        Ok(LogRecord { timestamp, fields })
    }
}

pub fn encode_records(records: &[LogRecord]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.varint(records.len() as u64);
    for r in records {
        e.record(r);
    }
    e.buf
}

pub fn decode_records(buf: &[u8]) -> Result<Vec<LogRecord>, CodecError> {
    let mut d = Decoder::new(buf);
    let n = d.varint()?;
    if n > buf.len() as u64 {
        return Err(d.err("record count exceeds buffer"));
    }
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        out.push(d.record()?);
    }
    if !d.is_empty() {
        return Err(d.err("trailing bytes after records"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints() {
        for v in [0u64, 1, 127, 128, 300, u64::MAX] {
            let mut e = Encoder::new();
            e.varint(v);
            assert_eq!(Decoder::new(&e.buf).varint().unwrap(), v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX, -64, 64] {
            let mut e = Encoder::new();
            e.ivarint(v);
            assert_eq!(Decoder::new(&e.buf).ivarint().unwrap(), v);
        }
        let mut e = Encoder::new();
        e.ivarint(-1);
        assert_eq!(e.buf, vec![1]);
    }

    #[test]
    fn records_round_trip() {
        let recs = vec![
            LogRecord::new(Timestamp::from_secs(1))
                .with("a", Value::Null)
                .with("b", true)
                .with("c", -5i64)
                .with("d", 2.5f64)
                .with("e", "héllo")
                .with("f", Timestamp::from_millis(-3)),
            LogRecord::new(Timestamp::MIN),
        ];
        assert_eq!(decode_records(&encode_records(&recs)).unwrap(), recs);
    }

    #[test]
    fn corrupt_input_is_rejected() {
        let buf = encode_records(&[LogRecord::new(Timestamp::EPOCH).with("k", "v")]);
        assert!(decode_records(&buf[..buf.len() - 1]).is_err());
        let mut extra = buf.clone();
        extra.push(0);
        assert!(decode_records(&extra).is_err());
        let mut bad_tag = buf.clone();
        let tag_pos = bad_tag.len() - 3;
        bad_tag[tag_pos] = 99;
        assert!(decode_records(&bad_tag).is_err());
        assert!(decode_records(&[0xff; 11]).is_err());
        assert!(decode_records(&[0xff, 0xff, 0x03]).is_err());
    }
}
