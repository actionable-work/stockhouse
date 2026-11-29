use crate::reply::{Bounded, IdText, object, terminal_state};
use crate::{MAX_COMPLETE_BODY, MAX_COMPLETE_REPLY, MAX_QUERY_ENTRIES, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use stockhouse_chunk::{ChunkId, MAX_RECIPE_SIZE, RECIPE_PIECE};
use stockhouse_wire::{ReplyError, UploadRefusal};
use stockhouse_wire_v2::{UploadState, parse_retry_after, present};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompleteError {
    TooLarge,
    Malformed,
    UnsupportedVersion,
    InvalidField { field: &'static str },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Body<S, P> {
    version: u64,
    recipe_size: S,
    recipe: P,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CompleteRequest {
    recipe_size: usize,
    pieces: Vec<ChunkId>,
}

impl CompleteRequest {
    pub fn new(recipe_size: usize, pieces: Vec<ChunkId>) -> Result<Self, CompleteError> {
        if !(14..=MAX_RECIPE_SIZE).contains(&recipe_size) {
            return Err(CompleteError::InvalidField {
                field: "recipe_size",
            });
        }
        if pieces.len() != recipe_size.div_ceil(RECIPE_PIECE) {
            return Err(CompleteError::InvalidField { field: "recipe" });
        }
        Ok(Self {
            recipe_size,
            pieces,
        })
    }

    pub fn recipe_size(&self) -> usize {
        self.recipe_size
    }

    pub fn pieces(&self) -> &[ChunkId] {
        &self.pieces
    }

    pub fn render(&self) -> Vec<u8> {
        serde_json::to_vec(&Body {
            version: VERSION,
            recipe_size: self.recipe_size,
            recipe: self
                .pieces
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        })
        .expect("validated completion request")
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, CompleteError> {
        if bytes.len() > MAX_COMPLETE_BODY {
            return Err(CompleteError::TooLarge);
        }
        let body: Body<Value, Value> = object(bytes).ok_or(CompleteError::Malformed)?;
        if body.version != VERSION {
            return Err(CompleteError::UnsupportedVersion);
        }
        let recipe_size = body
            .recipe_size
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|size| (14..=MAX_RECIPE_SIZE).contains(size))
            .ok_or(CompleteError::InvalidField {
                field: "recipe_size",
            })?;
        let pieces = body
            .recipe
            .as_array()
            .and_then(|parts| {
                parts
                    .iter()
                    .map(|part| ChunkId::parse(part.as_str()?).ok())
                    .collect()
            })
            .ok_or(CompleteError::InvalidField { field: "recipe" })?;
        Self::new(recipe_size, pieces)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CompleteReply {
    State(UploadState),
    Verifying { retry_after: Option<u32> },
    MissingChunks(Vec<ChunkId>),
    Refused(UploadRefusal),
    NotSupported,
    Unauthorized,
    Busy { retry_after: Option<u32> },
    Unavailable { retry_after: Option<u32> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Single {
    #[serde(default, deserialize_with = "present")]
    state: Option<String>,
    #[serde(default, deserialize_with = "present")]
    error: Option<String>,
    #[serde(default, deserialize_with = "present")]
    missing: Option<Bounded<IdText, MAX_QUERY_ENTRIES>>,
}

pub fn parse_complete_reply(
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
) -> Result<CompleteReply, ReplyError> {
    let retry_after = parse_retry_after(retry_after);
    match status {
        401 => return Ok(CompleteReply::Unauthorized),
        429 => return Ok(CompleteReply::Busy { retry_after }),
        503 => return Ok(CompleteReply::Unavailable { retry_after }),
        403 => return Ok(CompleteReply::NotSupported),
        404 if body.len() > MAX_COMPLETE_REPLY => return Ok(CompleteReply::NotSupported),
        _ if body.len() > MAX_COMPLETE_REPLY => return Err(ReplyError::TooLarge),
        _ => {}
    }
    let reply = object(body).and_then(|row| complete_result(status, retry_after, row));
    match status {
        404 => Ok(reply.unwrap_or(CompleteReply::NotSupported)),
        _ => reply.ok_or(ReplyError::Unexpected { status }),
    }
}

fn complete_result(status: u16, retry_after: Option<u32>, row: Single) -> Option<CompleteReply> {
    match (
        status,
        row.state.as_deref(),
        row.error.as_deref(),
        row.missing,
    ) {
        (200, Some(state), None, None) => terminal_state(state).map(CompleteReply::State),
        (202, Some("verifying"), None, None) => Some(CompleteReply::Verifying { retry_after }),
        (422, None, Some("missing_chunks"), Some(ids)) => {
            missing(ids.0).map(CompleteReply::MissingChunks)
        }
        (_, None, Some(error), None) => refusal(status, error).map(CompleteReply::Refused),
        _ => None,
    }
}

fn missing(ids: Vec<IdText>) -> Option<Vec<ChunkId>> {
    if ids.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    ids.into_iter()
        .map(|IdText(id)| seen.insert(id).then_some(id))
        .collect()
}

fn refusal(status: u16, text: &str) -> Option<UploadRefusal> {
    match (status, text) {
        (400, "bad_request") => Some(UploadRefusal::BadRequest),
        (400, "verification_failed") => Some(UploadRefusal::VerificationFailed),
        (404, "unknown_upload") => Some(UploadRefusal::UnknownUpload),
        (409, "conflict") => Some(UploadRefusal::Conflict),
        (413, "too_large") => Some(UploadRefusal::TooLarge),
        (507, "quota_exceeded") => Some(UploadRefusal::QuotaExceeded),
        _ => None,
    }
}
