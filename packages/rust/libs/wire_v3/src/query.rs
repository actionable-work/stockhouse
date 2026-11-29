use crate::{BatchError, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use stockhouse_chunk::ChunkId;
use stockhouse_wire_v2::Object;

pub const MAX_QUERY_ENTRIES: usize = 4096;
pub const QUERY_CAP: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryPushError {
    Duplicate { index: usize },
    BatchFull,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QueryBody<T> {
    version: u64,
    chunks: Vec<T>,
}

/// Ordered, distinct identities for a presence query.
#[derive(Debug, Default)]
pub struct ChunkQuery {
    ids: Vec<ChunkId>,
    seen: HashSet<ChunkId>,
}

impl ChunkQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, id: ChunkId) -> Result<(), QueryPushError> {
        if self.seen.contains(&id) {
            return Err(QueryPushError::Duplicate {
                index: self.ids.len(),
            });
        }
        if self.ids.len() == MAX_QUERY_ENTRIES {
            return Err(QueryPushError::BatchFull);
        }
        self.seen.insert(id);
        self.ids.push(id);
        Ok(())
    }

    pub fn entries(&self) -> &[ChunkId] {
        &self.ids
    }

    pub fn render(&self) -> Result<Vec<u8>, BatchError> {
        if self.ids.is_empty() {
            return Err(BatchError::Count);
        }
        Ok(serde_json::to_vec(&QueryBody {
            version: VERSION,
            chunks: self.ids.iter().map(ToString::to_string).collect(),
        })
        .expect("valid JSON query"))
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, BatchError> {
        if bytes.len() > QUERY_CAP {
            return Err(BatchError::TooLarge);
        }
        let Object(body): Object<QueryBody<Value>> =
            serde_json::from_slice(bytes).map_err(|_| BatchError::Malformed)?;
        if body.version != VERSION {
            return Err(BatchError::UnsupportedVersion);
        }
        if !(1..=MAX_QUERY_ENTRIES).contains(&body.chunks.len()) {
            return Err(BatchError::Count);
        }
        let ids = body
            .chunks
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let invalid = BatchError::InvalidField {
                    index,
                    field: "chunks",
                };
                ChunkId::parse(value.as_str().ok_or(invalid)?).map_err(|_| invalid)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut query = Self::new();
        for (index, id) in ids.into_iter().enumerate() {
            query
                .push(id)
                .map_err(|_| BatchError::Duplicate { index })?;
        }
        Ok(query)
    }
}
