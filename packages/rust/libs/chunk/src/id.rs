use crate::CHUNK_CONTEXT;
use std::fmt;

/// Content identity of a chunk or recipe piece.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ChunkId([u8; 32]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChunkIdError {
    Invalid,
}

impl ChunkId {
    /// Length of the lowercase hex form.
    pub const TEXT_LEN: usize = 2 * 32;

    pub fn of(bytes: &[u8]) -> Self {
        Self(blake3::derive_key(CHUNK_CONTEXT, bytes))
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn parse(text: &str) -> Result<Self, ChunkIdError> {
        let hex: &[u8; 64] = text
            .as_bytes()
            .try_into()
            .map_err(|_| ChunkIdError::Invalid)?;
        let mut id = [0; 32];
        for (byte, pair) in id.iter_mut().zip(hex.as_chunks::<2>().0) {
            *byte = digit(pair[0])? * 16 + digit(pair[1])?;
        }
        Ok(Self(id))
    }
}

fn digit(byte: u8) -> Result<u8, ChunkIdError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(ChunkIdError::Invalid),
    }
}

impl fmt::Display for ChunkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(blake3::Hash::from_bytes(self.0).to_hex().as_str())
    }
}
