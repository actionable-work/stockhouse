use crate::{
    ChunkBody, ChunkQuery, MAX_QUERY_ENTRIES, MAX_SMALL_ENTRIES, MAX_UPLOAD_ENTRIES, QUERY_CAP,
    SmallBatch,
};
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeOwned, SeqAccess, Visitor},
};
use std::{fmt, marker::PhantomData};
use stockhouse_chunk::ChunkId;
use stockhouse_proto::UploadId;
use stockhouse_wire::{ReplyError, UploadRefusal};
use stockhouse_wire_v2::{
    BatchKind, BatchRefusal, BatchReply as V2Reply, Object, UploadResult, UploadState,
    parse_batch_reply, present,
};

pub const MAX_CHUNK_REPLY: usize = 256 * 1024;
pub const MAX_COMPLETE_REPLY: usize = 512 * 1024;
pub const MAX_SMALL_REPLY: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BatchReply<T> {
    Results(T),
    Refused(BatchRefusal),
    NotSupported,
    Unauthorized,
    Busy { retry_after: Option<u32> },
    Unavailable { retry_after: Option<u32> },
}

impl fmt::Display for BatchRefusalCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            BatchRefusal::BadRequest => "bad_request",
            BatchRefusal::TooLarge => "too_large",
        })
    }
}

pub struct BatchRefusalCode(pub BatchRefusal);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChunkResult {
    Stored,
    HashMismatch,
    StagingFull,
}

fn classify<T>(
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
    cap: usize,
    results: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<BatchReply<T>, ReplyError> {
    if matches!(status, 403 | 404) {
        return Ok(BatchReply::NotSupported);
    }
    if !matches!(status, 401 | 429 | 503) && body.len() > cap {
        return Err(ReplyError::TooLarge);
    }
    if status == 200 {
        return results(body)
            .map(BatchReply::Results)
            .ok_or(ReplyError::Unexpected { status });
    }
    Ok(
        match parse_batch_reply(BatchKind::Status, &[], status, retry_after, body)? {
            V2Reply::Refused(code) => BatchReply::Refused(code),
            V2Reply::Unauthorized => BatchReply::Unauthorized,
            V2Reply::Busy { retry_after } => BatchReply::Busy { retry_after },
            V2Reply::Unavailable { retry_after } => BatchReply::Unavailable { retry_after },
            V2Reply::Results(_) | V2Reply::NotSupported => unreachable!("handled status"),
        },
    )
}

/// A JSON array that fails once it has more than `N` elements, so a reply
/// padded with many tiny entries cannot allocate past the protocol's counts.
pub(crate) struct Bounded<T, const N: usize>(pub(crate) Vec<T>);

impl<'de, T: Deserialize<'de>, const N: usize> Deserialize<'de> for Bounded<T, N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Elements<T, const N: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Elements<T, N> {
            type Value = Bounded<T, N>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "an array of at most {N} elements")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut elements = Vec::new();
                while let Some(element) = seq.next_element()? {
                    if elements.len() == N {
                        return Err(de::Error::invalid_length(N + 1, &self));
                    }
                    elements.push(element);
                }
                Ok(Bounded(elements))
            }
        }

        deserializer.deserialize_seq(Elements(PhantomData))
    }
}

/// A chunk identity parsed straight from its JSON string.
pub(crate) struct IdText(pub(crate) ChunkId);

impl<'de> Deserialize<'de> for IdText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Text;

        impl Visitor<'_> for Text {
            type Value = IdText;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a chunk identity")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<IdText, E> {
                ChunkId::parse(text)
                    .map(IdText)
                    .map_err(|_| E::invalid_value(de::Unexpected::Str(text), &self))
            }
        }

        deserializer.deserialize_str(Text)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Presence {
    missing: Bounded<IdText, MAX_QUERY_ENTRIES>,
}

pub fn parse_presence_reply(
    request: &ChunkQuery,
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
) -> Result<BatchReply<Vec<ChunkId>>, ReplyError> {
    classify(status, retry_after, body, QUERY_CAP, |bytes| {
        let Presence { missing } = object(bytes)?;
        let mut remaining = request.entries().iter();
        missing
            .0
            .into_iter()
            .map(|IdText(id)| remaining.find(|&&entry| id == entry).copied())
            .collect()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows<const N: usize> {
    results: Bounded<Object<Row>, N>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    #[serde(default, deserialize_with = "present")]
    state: Option<String>,
    #[serde(default, deserialize_with = "present")]
    error: Option<String>,
}

fn result_rows<T, const N: usize>(
    bytes: &[u8],
    count: usize,
    mut entry: impl FnMut(usize, Row) -> Option<T>,
) -> Option<Vec<T>> {
    let Rows::<N> { results } = object(bytes)?;
    if count != results.0.len() {
        return None;
    }
    results
        .0
        .into_iter()
        .enumerate()
        .map(|(index, Object(row))| entry(index, row))
        .collect()
}

pub fn parse_chunk_reply(
    request: &ChunkBody,
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
) -> Result<BatchReply<Vec<ChunkResult>>, ReplyError> {
    let entries = request.entries();
    classify(status, retry_after, body, MAX_CHUNK_REPLY, |bytes| {
        result_rows::<_, MAX_UPLOAD_ENTRIES>(bytes, entries.len(), |index, row| {
            if ChunkId::parse(&row.id).ok()? != entries[index].id {
                return None;
            }
            match (row.state.as_deref(), row.error.as_deref()) {
                (Some("stored"), None) => Some(ChunkResult::Stored),
                (None, Some("hash_mismatch")) => Some(ChunkResult::HashMismatch),
                (None, Some("staging_full")) => Some(ChunkResult::StagingFull),
                _ => None,
            }
        })
    })
}

pub fn parse_small_reply(
    request: &SmallBatch,
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
) -> Result<BatchReply<Vec<UploadResult>>, ReplyError> {
    let entries = request.entries();
    classify(status, retry_after, body, MAX_SMALL_REPLY, |bytes| {
        result_rows::<_, MAX_SMALL_ENTRIES>(bytes, entries.len(), |index, row| {
            if UploadId::parse(&row.id).ok()? != entries[index].id {
                return None;
            }
            match (row.state.as_deref(), row.error.as_deref()) {
                (Some(state), None) => terminal_state(state).map(UploadResult::State),
                (None, Some(error)) => small_refusal(error).map(UploadResult::Refused),
                _ => None,
            }
        })
    })
}

pub(crate) fn object<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let Object(value) = serde_json::from_slice(bytes).ok()?;
    Some(value)
}

pub(crate) fn terminal_state(text: &str) -> Option<UploadState> {
    match text {
        "verified" => Some(UploadState::Verified),
        "present" => Some(UploadState::Present),
        "published" => Some(UploadState::Published),
        _ => None,
    }
}

fn small_refusal(text: &str) -> Option<UploadRefusal> {
    match text {
        "verification_failed" => Some(UploadRefusal::VerificationFailed),
        "unknown_upload" => Some(UploadRefusal::UnknownUpload),
        "conflict" => Some(UploadRefusal::Conflict),
        "too_large" => Some(UploadRefusal::TooLarge),
        "quota_exceeded" => Some(UploadRefusal::QuotaExceeded),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_arrays_stop_at_their_bound() {
        let parse = |text: &str| serde_json::from_str::<Bounded<u8, 2>>(text).map(|b| b.0);
        assert_eq!(parse("[]").unwrap(), Vec::<u8>::new());
        assert_eq!(parse("[1,2]").unwrap(), [1, 2]);
        let error = parse("[1,2,3]").unwrap_err();
        assert_eq!(error.classify(), serde_json::error::Category::Data);
        assert!(
            error
                .to_string()
                .starts_with("invalid length 3, expected an array of at most 2 elements"),
            "{error}"
        );
        let id = ChunkId::of(b"id");
        let IdText(parsed) = serde_json::from_str(&format!("\"{id}\"")).unwrap();
        assert_eq!(parsed, id);
        assert_eq!(id.to_string().len(), ChunkId::TEXT_LEN);
        let error = serde_json::from_str::<IdText>("\"\"").err().unwrap();
        assert_eq!(error.classify(), serde_json::error::Category::Data);
        assert!(
            error
                .to_string()
                .starts_with("invalid value: string \"\", expected a chunk identity"),
            "{error}"
        );
    }
}
