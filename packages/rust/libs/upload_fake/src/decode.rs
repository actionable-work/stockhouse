use zstd_sys as z;

/// The caller has drained exactly the declared slice, even on failure.
/// The one-shot decoder uses the bounded destination itself as history.
pub(crate) fn payload(wire: Vec<u8>, size: usize) -> Option<Vec<u8>> {
    if wire.len() == size {
        return Some(wire);
    }
    let src = wire.as_ptr().cast();
    let n = wire.len();
    // SAFETY: The input remains live for every call. Only read the header
    // after successful initialization. The output is a disjoint allocation
    // sized from the validated declaration, never from the frame.
    unsafe {
        let mut header = std::mem::MaybeUninit::uninit();
        if z::ZSTD_getFrameHeader(header.as_mut_ptr(), src, n) != 0 {
            return None;
        }
        let h = header.assume_init();
        // The size flag or single-segment bit indicates a supplied size.
        // Checking only the returned value would alias u64::MAX with UNKNOWN.
        let has_size = wire[4] & 0xe0 != 0;
        if h.frameType != z::ZSTD_FrameType_e::ZSTD_frame
            || h.dictID != 0
            || h.windowSize > stockhouse_chunk::CHUNK_MAX as u64
            || (has_size && h.frameContentSize != size as u64)
            || z::ZSTD_findFrameCompressedSize(src, n) != n
        {
            return None;
        }
        let mut out = vec![0; size];
        let written = z::ZSTD_decompress(out.as_mut_ptr().cast(), size, src, n);
        (written == size).then_some(out)
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-010"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-011"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-012"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-013"))]
#[test]
fn constrained_frames() {
    // No content size, 1 KiB window, one last RLE block of 128 bytes.
    let frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0, 3, 4, 0, 42];
    assert_eq!(payload(frame.clone(), 128), Some(vec![42; 128]));
    for n in [127, 129] {
        assert_eq!(payload(frame.clone(), n), None);
    }
    // A second RLE block would exceed an already full destination.
    let mut blocks = frame.clone();
    blocks[6] = 2;
    blocks.extend([3, 4, 0, 43]);
    assert_eq!(payload(blocks.clone(), 128), None);
    assert_eq!(
        payload(blocks, 256),
        Some([vec![42; 128], vec![43; 128]].concat())
    );
    let mut claimed = frame.clone();
    claimed[4] = 32;
    claimed[5] = 128;
    assert_eq!(payload(claimed.clone(), 128), Some(vec![42; 128]));
    assert_eq!(payload(claimed, 129), None);
    let mut forged = frame.clone();
    forged[4] = 0xc0;
    forged.splice(6..6, [0xff; 8]);
    assert_eq!(payload(forged, 128), None);
    let mut window = frame.clone();
    window[5] = 81;
    let mut dict = frame.clone();
    dict[4] = 1;
    dict.insert(6, 1);
    for bad in [
        window,
        dict,
        frame.repeat(2),
        frame[..9].to_vec(),
        [frame, vec![0]].concat(),
        vec![0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0],
    ] {
        assert_eq!(payload(bad, 128), None);
    }
}
