use stockhouse_chunk::CHUNK_MAX;
use zstd_sys::{self as z, ZSTD_cParameter::*};

const WORKSPACE: usize = 32 * 1024 * 1024;

pub(crate) fn reserve(level: u8) -> usize {
    if level == 0 { 0 } else { CHUNK_MAX }
}

#[derive(Default)]
pub(crate) struct Arena(Vec<u64>);

impl Arena {
    pub(crate) fn select(
        &mut self,
        bytes: Vec<u8>,
        level: u8,
        observe: Option<&crate::PayloadObserver>,
    ) -> Vec<u8> {
        choose(bytes, level, |src, effort, out| {
            if let Some(observer) = observe {
                (observer.encoding)(effort, src.len());
            }
            compress(self, src, effort, out)
        })
    }
}

fn choose(
    bytes: Vec<u8>,
    level: u8,
    encoder: impl FnOnce(&[u8], u8, &mut [u8]) -> Option<usize>,
) -> Vec<u8> {
    if level == 0 || bytes.len() < 2 {
        return bytes;
    }
    let mut candidate = vec![0; bytes.len() - 1];
    match encoder(&bytes, level, &mut candidate) {
        Some(n) if (1..bytes.len()).contains(&n) => {
            candidate.truncate(n);
            candidate.shrink_to_fit();
            candidate
        }
        _ => bytes,
    }
}

fn arena(words: &mut Vec<u64>, bytes: usize) -> Option<&mut Vec<u64>> {
    if bytes > WORKSPACE {
        return None;
    }
    words.try_reserve_exact(bytes.div_ceil(8)).ok()?;
    Some(words)
}

fn compress(storage: &mut Arena, input: &[u8], level: u8, out: &mut [u8]) -> Option<usize> {
    // SAFETY: The static context owns no allocations. Its aligned storage
    // lives through compress2, which pledges the exact source length. Each
    // slice stays live, disjoint and bounded by its supplied byte length.
    unsafe {
        let params = z::ZSTD_getCParams(level.into(), input.len() as u64, 0);
        let memory = arena(
            &mut storage.0,
            z::ZSTD_estimateCCtxSize_usingCParams(params),
        )?;
        let ctx = z::ZSTD_initStaticCCtx(memory.as_mut_ptr().cast(), memory.capacity() * 8);
        if ctx.is_null() {
            return None;
        }
        for (key, value) in [
            (ZSTD_c_compressionLevel, i32::from(level)),
            (ZSTD_c_windowLog, 20),
        ] {
            if z::ZSTD_isError(z::ZSTD_CCtx_setParameter(ctx, key, value)) != 0 {
                return None;
            }
        }
        let n = z::ZSTD_compress2(
            ctx,
            out.as_mut_ptr().cast(),
            out.len(),
            input.as_ptr().cast(),
            input.len(),
        );
        (z::ZSTD_isError(n) == 0).then_some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-002"))]
    #[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-003"))]
    #[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-009"))]
    #[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-010"))]
    #[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-014"))]
    #[test]
    fn smaller_only() {
        assert_eq!(choose(vec![1], 3, |_, _, _| unreachable!()), [1]);
        assert_eq!(choose(vec![1, 2], 0, |_, _, _| unreachable!()), [1, 2]);
        for result in [None, Some(2), Some(3)] {
            assert_eq!(choose(vec![1, 2], 3, |_, _, _| result), [1, 2]);
        }
        assert!(arena(&mut Vec::new(), WORKSPACE + 1).is_none());
        for level in 1..=19 {
            let mut storage = Arena::default();
            for size in [1024, CHUNK_MAX] {
                let encoded = choose(vec![42; size], level, |src, effort, dst| {
                    assert_eq!(effort, level);
                    assert_eq!(dst.len(), size - 1);
                    compress(&mut storage, src, effort, dst)
                });
                assert!(encoded.len() < size, "level {level} size {size}");
                assert_eq!(encoded.capacity(), encoded.len());
                let ptr = storage.0.as_ptr();
                assert_eq!(storage.select(vec![42; size], level, None), encoded);
                assert_eq!(ptr, storage.0.as_ptr());
            }
        }
    }
}
