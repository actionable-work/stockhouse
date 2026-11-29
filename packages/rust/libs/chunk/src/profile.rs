use crate::ChunkId;
use fastcdc::v2020::cut;

pub const CHUNK_MIN: usize = 64 * 1024;
pub const CHUNK_AVG: usize = 256 * 1024;
pub const CHUNK_MAX: usize = 1024 * 1024;
pub const MASK_S: u64 = 0x0000_d917_0753_7000;
pub const MASK_L: u64 = 0x0000_d907_0353_7000;
pub const CHUNK_CONTEXT: &str = "hw-content-blake3-v1 chunk";

pub struct Chunk {
    pub id: ChunkId,
    pub bytes: Vec<u8>,
}

impl Chunk {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            id: ChunkId::of(&bytes),
            bytes,
        }
    }
}

/// Incremental FastCDC. Full lookahead makes boundaries independent of the
/// caller's input blocks. Finish each file before feeding the next one.
#[derive(Default)]
pub struct Chunker {
    buffer: Vec<u8>,
}

impl Chunker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed<'a>(&'a mut self, mut input: &'a [u8]) -> impl Iterator<Item = Chunk> + 'a {
        std::iter::from_fn(move || {
            let count = (CHUNK_MAX - self.buffer.len()).min(input.len());
            extend_capped(&mut self.buffer, &input[..count], CHUNK_MAX);
            input = &input[count..];
            (self.buffer.len() == CHUNK_MAX).then(|| self.cut())
        })
    }

    /// Heap capacity of the lookahead buffer, for memory-bound tests.
    #[doc(hidden)]
    pub fn capacity(&self) -> usize {
        self.buffer.capacity()
    }

    pub fn finish(&mut self) -> impl Iterator<Item = Chunk> + '_ {
        std::iter::from_fn(|| (!self.buffer.is_empty()).then(|| self.cut()))
    }

    fn cut(&mut self) -> Chunk {
        let (_, length) = cut(
            &self.buffer,
            CHUNK_MIN,
            CHUNK_AVG,
            CHUNK_MAX,
            MASK_S,
            MASK_L,
            MASK_S << 1,
            MASK_L << 1,
        );
        if length == self.buffer.len() {
            let mut bytes = std::mem::take(&mut self.buffer);
            bytes.shrink_to_fit();
            return Chunk::new(bytes);
        }
        let bytes = self.buffer[..length].to_vec();
        self.buffer.copy_within(length.., 0);
        self.buffer.truncate(self.buffer.len() - length);
        Chunk::new(bytes)
    }
}

/// Appends with amortized doubling that never grows past `limit`, so a
/// buffer that fills to its limit holds exactly `limit` bytes of capacity.
pub(crate) fn extend_capped(buffer: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    let needed = buffer.len() + bytes.len();
    assert!(needed <= limit, "capped buffer overflow");
    if needed > buffer.capacity() {
        let target = buffer.capacity().saturating_mul(2).clamp(needed, limit);
        buffer.reserve_exact(target - buffer.len());
    }
    buffer.extend_from_slice(bytes);
}
