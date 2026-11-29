//! Protocol v3 paths, capped request codecs and strict reply classifiers.

mod complete;
mod frame;
mod query;
mod reply;

pub use complete::{CompleteError, CompleteReply, CompleteRequest, parse_complete_reply};
pub use frame::{
    ChunkBody, ChunkPushError, Frame, FrameEntry, FrameError, FrameReader, FramedHeader,
    MAX_CHUNK_HEADER, MAX_SMALL_ENTRIES, MAX_SMALL_HEADER, MAX_UPLOAD_ENTRIES, SMALL_NAR_MAX,
    SmallBatch, SmallPushError,
};
pub use query::{ChunkQuery, MAX_QUERY_ENTRIES, QUERY_CAP, QueryPushError};
pub use reply::{
    BatchRefusalCode, BatchReply, ChunkResult, MAX_CHUNK_REPLY, MAX_COMPLETE_REPLY,
    MAX_SMALL_REPLY, parse_chunk_reply, parse_presence_reply, parse_small_reply,
};
pub use stockhouse_wire_v2::{BatchError, BatchRefusal};

use stockhouse_proto::UploadId;

pub const MAX_V3_BODY: usize = 32 * 1024 * 1024;
pub const MAX_COMPLETE_BODY: usize = 32 * 1024;
const VERSION: u64 = 3;

pub const fn chunks_missing_path() -> &'static str {
    "v3/chunks/missing"
}

pub const fn chunks_path() -> &'static str {
    "v3/chunks"
}

pub fn complete_path(id: &UploadId) -> String {
    format!("v3/complete/{id}")
}

pub const fn nars_path() -> &'static str {
    "v3/nars"
}
