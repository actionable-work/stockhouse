use crate::{CHUNK_MAX, Chunk, ChunkId, Chunker, NarError, NarEvent, NarParser, RecipeBuilder};
use std::{io, ops::Range};

pub(crate) const MAGIC: &[u8; 8] = b"SHRECIP1";
pub const RECIPE_PIECE: usize = 1024 * 1024;
pub const MAX_RECIPE_SIZE: usize = 256 * RECIPE_PIECE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecipeError {
    TooLarge,
    BadMagic,
    InvalidTag { offset: usize },
    InvalidLength { offset: usize },
    Truncated,
}

#[derive(Debug)]
pub enum RecipeFromNarError {
    Read(io::Error),
    Nar(NarError),
    Recipe(RecipeError),
}

impl From<RecipeError> for RecipeFromNarError {
    fn from(error: RecipeError) -> Self {
        Self::Recipe(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Segment<'a> {
    Literal(&'a [u8]),
    Chunk { id: ChunkId, len: usize },
}

impl Segment<'_> {
    pub fn len(&self) -> usize {
        match self {
            Self::Literal(bytes) => bytes.len(),
            Self::Chunk { len, .. } => *len,
        }
    }

    pub const fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum RebuildError<E> {
    Missing(ChunkId),
    LengthMismatch(ChunkId),
    Output(E),
}

/// A validated serialized recipe. Uploaders can use RecipeBuilder directly
/// and retain only the identities of emitted pieces.
#[derive(Debug, Eq, PartialEq)]
pub struct NarRecipe(Vec<u8>);

impl NarRecipe {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, RecipeError> {
        if bytes.len() > MAX_RECIPE_SIZE {
            return Err(RecipeError::TooLarge);
        }
        if !bytes.starts_with(MAGIC) {
            return Err(RecipeError::BadMagic);
        }
        if bytes.len() == MAGIC.len() {
            return Err(RecipeError::Truncated);
        }
        let mut offset = MAGIC.len();
        while offset < bytes.len() {
            next_segment(&bytes, &mut offset)?;
        }
        Ok(Self(bytes))
    }

    pub fn from_nar(mut reader: impl io::Read) -> Result<Self, RecipeFromNarError> {
        let mut parser = NarParser::new();
        let mut chunker = Chunker::new();
        let mut builder = RecipeBuilder::new();
        let mut recipe = Vec::new();
        let mut emit = |piece: Chunk| -> Result<(), RecipeFromNarError> {
            recipe.extend_from_slice(&piece.bytes);
            Ok(())
        };
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = reader.read(&mut buf).map_err(RecipeFromNarError::Read)?;
            if n == 0 {
                break;
            }
            for event in parser.feed(&buf[..n]).map_err(RecipeFromNarError::Nar)? {
                match event {
                    NarEvent::Framing(range) => builder.push_framing(&buf[range], &mut emit)?,
                    NarEvent::Contents(range) => {
                        append_chunks(&mut builder, chunker.feed(&buf[range]), &mut emit)?
                    }
                    NarEvent::FileEnd => append_chunks(&mut builder, chunker.finish(), &mut emit)?,
                }
            }
        }
        parser.finish().map_err(RecipeFromNarError::Nar)?;
        builder.finish(emit)?;
        Ok(Self(recipe))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub const fn is_empty(&self) -> bool {
        false
    }

    pub fn segments(&self) -> impl Iterator<Item = Segment<'_>> {
        let bytes = self.bytes();
        let mut offset = MAGIC.len();
        std::iter::from_fn(move || {
            (offset < bytes.len())
                .then(|| next_segment(bytes, &mut offset).expect("validated recipe"))
        })
    }

    pub fn pieces(&self) -> impl Iterator<Item = (ChunkId, Range<usize>)> {
        self.0.chunks(RECIPE_PIECE).enumerate().map(|(i, piece)| {
            let at = i * RECIPE_PIECE;
            (ChunkId::of(piece), at..at + piece.len())
        })
    }

    pub fn rebuild_into<T: AsRef<[u8]>, E>(
        &self,
        mut lookup: impl FnMut(ChunkId) -> Option<T>,
        mut output: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), RebuildError<E>> {
        for segment in self.segments() {
            match segment {
                Segment::Literal(bytes) => output(bytes).map_err(RebuildError::Output)?,
                Segment::Chunk { id, len } => {
                    let chunk = lookup(id).ok_or(RebuildError::Missing(id))?;
                    if chunk.as_ref().len() != len {
                        return Err(RebuildError::LengthMismatch(id));
                    }
                    output(chunk.as_ref()).map_err(RebuildError::Output)?;
                }
            }
        }
        Ok(())
    }

    pub fn rebuild<T: AsRef<[u8]>>(
        &self,
        lookup: impl FnMut(ChunkId) -> Option<T>,
    ) -> Result<Vec<u8>, RebuildError<std::convert::Infallible>> {
        let mut result = Vec::new();
        self.rebuild_into(lookup, |bytes| {
            result.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(result)
    }
}

fn append_chunks(
    builder: &mut RecipeBuilder,
    chunks: impl Iterator<Item = Chunk>,
    emit: &mut impl FnMut(Chunk) -> Result<(), RecipeFromNarError>,
) -> Result<(), RecipeFromNarError> {
    for chunk in chunks {
        builder.push_chunk(chunk.id, chunk.bytes.len(), &mut *emit)?;
    }
    Ok(())
}

fn next_segment<'a>(bytes: &'a [u8], at: &mut usize) -> Result<Segment<'a>, RecipeError> {
    let offset = *at;
    let tag = bytes[offset];
    if !matches!(tag, b'L' | b'C') {
        return Err(RecipeError::InvalidTag { offset });
    }
    let header = bytes
        .get(offset + 1..offset + 5)
        .ok_or(RecipeError::Truncated)?;
    let len = u32::from_be_bytes(header.try_into().expect("four bytes")) as usize;
    if !(1..=CHUNK_MAX).contains(&len) {
        return Err(RecipeError::InvalidLength { offset });
    }
    let stored_len = if tag == b'L' { len } else { 32 };
    let data = bytes
        .get(offset + 5..offset + 5 + stored_len)
        .ok_or(RecipeError::Truncated)?;
    *at = offset + 5 + stored_len;
    Ok(if tag == b'L' {
        Segment::Literal(data)
    } else {
        Segment::Chunk {
            id: ChunkId::from_bytes(data.try_into().expect("identity width")),
            len,
        }
    })
}
