//! The frozen Stockhouse chunk profile and streaming NAR recipe codec.

mod builder;
mod id;
mod nar;
mod profile;
mod recipe;

pub use builder::RecipeBuilder;
pub use id::{ChunkId, ChunkIdError};
pub use nar::{NarError, NarEvent, NarParser};
pub use profile::{CHUNK_AVG, CHUNK_CONTEXT, CHUNK_MAX, CHUNK_MIN, Chunk, Chunker, MASK_L, MASK_S};
pub use recipe::{
    MAX_RECIPE_SIZE, NarRecipe, RECIPE_PIECE, RebuildError, RecipeError, RecipeFromNarError,
    Segment,
};
