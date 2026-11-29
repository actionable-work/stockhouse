use crate::recipe::MAGIC;
use crate::{Chunk, ChunkId, MAX_RECIPE_SIZE, RECIPE_PIECE, RecipeError};
use std::collections::VecDeque;

const SEGMENT_MAX: usize = RECIPE_PIECE;

struct Literal {
    length_offset: usize,
    len: usize,
}

/// Serializes canonical recipes without accumulating the recipe. A large
/// literal can cross a piece boundary. That piece waits only until the
/// literal's length is known and its prefix can be filled in.
pub struct RecipeBuilder {
    pieces: VecDeque<Vec<u8>>,
    total: usize,
    emitted: usize,
    literal: Option<Literal>,
}

impl Default for RecipeBuilder {
    fn default() -> Self {
        Self {
            pieces: VecDeque::from([MAGIC.to_vec()]),
            total: MAGIC.len(),
            emitted: 0,
            literal: None,
        }
    }
}

impl RecipeBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered(&self) -> usize {
        self.total - self.emitted
    }

    pub fn push_framing<E: From<RecipeError>>(
        &mut self,
        mut bytes: &[u8],
        mut emit: impl FnMut(Chunk) -> Result<(), E>,
    ) -> Result<(), E> {
        while !bytes.is_empty() {
            if self.literal.is_none() {
                self.begin_literal()?;
            }
            let literal = self.literal.as_ref().expect("literal started");
            let count = bytes.len().min(SEGMENT_MAX - literal.len);
            self.write(&bytes[..count])?;
            let literal = self.literal.as_mut().expect("literal still open");
            literal.len += count;
            if literal.len == SEGMENT_MAX {
                self.close_literal();
            }
            self.flush(&mut emit)?;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    pub fn end_framing<E>(
        &mut self,
        mut emit: impl FnMut(Chunk) -> Result<(), E>,
    ) -> Result<(), E> {
        self.close_literal();
        self.flush(&mut emit)
    }

    pub fn push_chunk<E: From<RecipeError>>(
        &mut self,
        id: ChunkId,
        len: usize,
        mut emit: impl FnMut(Chunk) -> Result<(), E>,
    ) -> Result<(), E> {
        self.close_literal();
        if !(1..=SEGMENT_MAX).contains(&len) {
            return Err(RecipeError::InvalidLength { offset: self.total }.into());
        }
        self.write(b"C")?;
        self.write(&(len as u32).to_be_bytes())?;
        self.write(id.as_bytes())?;
        self.flush(&mut emit)
    }

    pub fn finish<E: From<RecipeError>>(
        mut self,
        mut emit: impl FnMut(Chunk) -> Result<(), E>,
    ) -> Result<usize, E> {
        if self.total == MAGIC.len() {
            return Err(RecipeError::Truncated.into());
        }
        self.close_literal();
        for mut bytes in self.pieces {
            bytes.shrink_to_fit();
            emit(Chunk::new(bytes))?;
        }
        Ok(self.total)
    }

    fn begin_literal(&mut self) -> Result<(), RecipeError> {
        let length_offset = self.total + 1;
        self.write(b"L\0\0\0\0")?;
        self.literal = Some(Literal {
            length_offset,
            len: 0,
        });
        Ok(())
    }

    fn close_literal(&mut self) {
        let Some(literal) = self.literal.take() else {
            return;
        };
        let first = literal.length_offset - self.emitted;
        for (index, byte) in (first..).zip((literal.len as u32).to_be_bytes()) {
            self.pieces[index / RECIPE_PIECE][index % RECIPE_PIECE] = byte;
        }
    }

    fn write(&mut self, mut bytes: &[u8]) -> Result<(), RecipeError> {
        if bytes.len() > MAX_RECIPE_SIZE - self.total {
            return Err(RecipeError::TooLarge);
        }
        self.total += bytes.len();
        while !bytes.is_empty() {
            if self
                .pieces
                .back()
                .is_none_or(|piece| piece.len() == RECIPE_PIECE)
            {
                self.pieces.push_back(Vec::new());
            }
            let piece = self.pieces.back_mut().expect("writable recipe piece");
            let count = bytes.len().min(RECIPE_PIECE - piece.len());
            crate::profile::extend_capped(piece, &bytes[..count], RECIPE_PIECE);
            bytes = &bytes[count..];
        }
        Ok(())
    }

    fn flush<E>(&mut self, emit: &mut impl FnMut(Chunk) -> Result<(), E>) -> Result<(), E> {
        while self.total - self.emitted >= RECIPE_PIECE
            && self
                .literal
                .as_ref()
                .is_none_or(|literal| literal.length_offset >= self.emitted + RECIPE_PIECE)
        {
            let bytes = self.pieces.pop_front().expect("full recipe piece");
            self.emitted += RECIPE_PIECE;
            emit(Chunk::new(bytes))?;
        }
        Ok(())
    }
}
