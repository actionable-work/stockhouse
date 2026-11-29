use crate::{MAX_V3_BODY, VERSION};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::{self, Write};
use std::io::{self, Read};
use std::sync::Arc;
use stockhouse_chunk::{CHUNK_MAX, ChunkId};
use stockhouse_proto::UploadId;
use stockhouse_wire_v2::{Object, present};

pub const MAX_CHUNK_HEADER: usize = 128 * 1024;
pub const MAX_SMALL_HEADER: usize = 64 * 1024;
pub const MAX_UPLOAD_ENTRIES: usize = 1024;
pub const MAX_SMALL_ENTRIES: usize = 256;
pub const SMALL_NAR_MAX: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PushError {
    Duplicate,
    InvalidSize,
    BatchFull,
}

pub type ChunkPushError = PushError;
pub type SmallPushError = PushError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameError {
    TooLarge,
    Malformed,
    UnsupportedVersion,
    Count,
    InvalidField { index: usize, field: &'static str },
    Duplicate { index: usize },
    LengthMismatch,
}

#[doc(hidden)]
pub trait FrameId: Copy + Eq + std::hash::Hash + fmt::Display {
    const ARRAY: &'static str;
    const SIZE: &'static str;
    const WIDTH: usize;
    const MAX_SIZE: usize;
    const MAX_HEADER: usize;
    const MAX_ENTRIES: usize;

    fn parse_id(text: &str) -> Option<Self>;
}

impl FrameId for ChunkId {
    const ARRAY: &'static str = "chunks";
    const SIZE: &'static str = "size";
    const WIDTH: usize = 64;
    const MAX_SIZE: usize = CHUNK_MAX;
    const MAX_HEADER: usize = MAX_CHUNK_HEADER;
    const MAX_ENTRIES: usize = MAX_UPLOAD_ENTRIES;

    fn parse_id(text: &str) -> Option<Self> {
        Self::parse(text).ok()
    }
}

impl FrameId for UploadId {
    const ARRAY: &'static str = "nars";
    const SIZE: &'static str = "nar_size";
    const WIDTH: usize = 36;
    const MAX_SIZE: usize = SMALL_NAR_MAX;
    const MAX_HEADER: usize = MAX_SMALL_HEADER;
    const MAX_ENTRIES: usize = MAX_SMALL_ENTRIES;

    fn parse_id(text: &str) -> Option<Self> {
        Self::parse(text).ok()
    }
}

pub type ChunkBody = Frame<ChunkId>;
pub type SmallBatch = Frame<UploadId>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameEntry<I> {
    pub id: I,
    pub size: usize,
}

/// Header model. Payloads stay in the caller's buffers until streamed.
#[derive(Debug)]
pub struct Frame<I> {
    entries: Vec<FrameEntry<I>>,
    seen: HashSet<I>,
    header_len: usize,
    payload_len: usize,
}

impl<I: FrameId> Default for Frame<I> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            seen: HashSet::new(),
            header_len: br#"{"version":3,"":[]}"#.len() + I::ARRAY.len(),
            payload_len: 0,
        }
    }
}

impl<I: FrameId> Frame<I> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> &[FrameEntry<I>] {
        &self.entries
    }

    pub fn content_length(&self) -> usize {
        4 + self.header_len + self.payload_len
    }

    pub fn push(&mut self, id: I, size: usize) -> Result<(), PushError> {
        if self.seen.contains(&id) {
            return Err(PushError::Duplicate);
        }
        if !(1..=I::MAX_SIZE).contains(&size) {
            return Err(PushError::InvalidSize);
        }
        let extra = br#"{"id":"","":}"#.len()
            + I::WIDTH
            + I::SIZE.len()
            + size.ilog10() as usize
            + 1
            + usize::from(!self.entries.is_empty());
        if self.entries.len() == I::MAX_ENTRIES
            || self.header_len + extra > I::MAX_HEADER
            || self.content_length() + extra + size > MAX_V3_BODY
        {
            return Err(PushError::BatchFull);
        }
        self.header_len += extra;
        self.payload_len += size;
        self.seen.insert(id);
        self.entries.push(FrameEntry { id, size });
        Ok(())
    }

    pub fn header(&self) -> Result<FramedHeader, FrameError> {
        if self.entries.is_empty() {
            return Err(FrameError::Count);
        }
        let mut json = format!(r#"{{"version":3,"{}":["#, I::ARRAY);
        for (index, entry) in self.entries.iter().enumerate() {
            if index != 0 {
                json.push(',');
            }
            write!(
                json,
                r#"{{"id":"{}","{}":{}}}"#,
                entry.id,
                I::SIZE,
                entry.size
            )
            .expect("write to string");
        }
        json.push_str("]}");
        debug_assert_eq!(json.len(), self.header_len);
        Ok(FramedHeader {
            json: json.into_bytes(),
            content_length: self.content_length(),
        })
    }

    /// A streaming server can parse without a declared length and compare
    /// the computed length against bytes actually received.
    pub fn parse_header(
        json: &[u8],
        content_length: Option<usize>,
    ) -> Result<Vec<FrameEntry<I>>, FrameError> {
        if json.len() > I::MAX_HEADER {
            return Err(FrameError::TooLarge);
        }
        let Object(header): Object<RawHeader> =
            serde_json::from_slice(json).map_err(|_| FrameError::Malformed)?;
        let entries = header.entries::<I>()?;
        let rows = entries
            .into_iter()
            .enumerate()
            .map(parse_entry::<I>)
            .collect::<Result<Vec<_>, _>>()?;
        check_length(json.len(), content_length, &rows)?;
        Ok(rows)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHeader {
    version: u64,
    #[serde(default, deserialize_with = "present")]
    chunks: Option<Vec<Object<RawEntry>>>,
    #[serde(default, deserialize_with = "present")]
    nars: Option<Vec<Object<RawEntry>>>,
}

impl RawHeader {
    fn entries<I: FrameId>(self) -> Result<Vec<Object<RawEntry>>, FrameError> {
        let entries = match (I::ARRAY, self.chunks, self.nars) {
            ("chunks", Some(entries), None) | ("nars", None, Some(entries)) => entries,
            _ => return Err(FrameError::Malformed),
        };
        let wrong_size_key = |Object(row): &Object<RawEntry>| {
            if I::SIZE == "size" {
                row.nar_size.is_some()
            } else {
                row.size.is_some()
            }
        };
        if entries.iter().any(wrong_size_key) {
            return Err(FrameError::Malformed);
        }
        if self.version != VERSION {
            return Err(FrameError::UnsupportedVersion);
        }
        if !(1..=I::MAX_ENTRIES).contains(&entries.len()) {
            return Err(FrameError::Count);
        }
        Ok(entries)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    id: Value,
    #[serde(default, deserialize_with = "present")]
    size: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    nar_size: Option<Value>,
}

fn parse_entry<I: FrameId>(
    (index, Object(row)): (usize, Object<RawEntry>),
) -> Result<FrameEntry<I>, FrameError> {
    let id = row
        .id
        .as_str()
        .and_then(I::parse_id)
        .ok_or(FrameError::InvalidField { index, field: "id" })?;
    let size = row
        .size
        .or(row.nar_size)
        .and_then(|value| value.as_u64())
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (1..=I::MAX_SIZE).contains(n))
        .ok_or(FrameError::InvalidField {
            index,
            field: I::SIZE,
        })?;
    Ok(FrameEntry { id, size })
}

fn check_length<I: FrameId>(
    header_len: usize,
    length: Option<usize>,
    rows: &[FrameEntry<I>],
) -> Result<(), FrameError> {
    let mut seen = HashSet::new();
    let mut computed = 4 + header_len;
    for (index, row) in rows.iter().enumerate() {
        if !seen.insert(row.id) {
            return Err(FrameError::Duplicate { index });
        }
        computed += row.size;
    }
    if computed > MAX_V3_BODY || length.is_some_and(|n| n != computed) {
        return Err(FrameError::LengthMismatch);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FramedHeader {
    pub json: Vec<u8>,
    pub content_length: usize,
}

impl FramedHeader {
    pub fn reader(self, payloads: Vec<Arc<Vec<u8>>>) -> FrameReader {
        assert_eq!(
            self.content_length,
            4 + self.json.len() + payloads.iter().map(|bytes| bytes.len()).sum::<usize>()
        );
        let mut prefix = (self.json.len() as u32).to_be_bytes().to_vec();
        prefix.extend(self.json);
        let parts = std::iter::once(Arc::new(prefix)).chain(payloads).collect();
        FrameReader {
            parts,
            part: 0,
            offset: 0,
        }
    }
}

/// Streams a frame into the HTTP body without copying its payloads.
pub struct FrameReader {
    parts: Vec<Arc<Vec<u8>>>,
    part: usize,
    offset: usize,
}

impl Read for FrameReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let Some(part) = self.parts.get(self.part) else {
            return Ok(0);
        };
        let count = dst.len().min(part.len() - self.offset);
        dst[..count].copy_from_slice(&part[self.offset..self.offset + count]);
        self.offset += count;
        if self.offset == part.len() {
            self.part += 1;
            self.offset = 0;
        }
        Ok(count)
    }
}
