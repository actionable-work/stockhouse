use md5::{Digest, Md5};
use stockhouse_chunk::*;

fn gear() -> [u64; 256] {
    std::array::from_fn(|i| u64::from_be_bytes(Md5::digest([i as u8; 64])[..8].try_into().unwrap()))
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-002"))]
#[test]
fn profile_bounds_and_first_cut() {
    assert_eq!(
        (CHUNK_MIN, CHUNK_AVG, CHUNK_MAX),
        (65_536, 262_144, 1_048_576)
    );
    assert_eq!(
        (MASK_S, MASK_L),
        (0x0000_d917_0753_7000, 0x0000_d907_0353_7000)
    );
    let lengths = |data: &[u8]| {
        chunks(data)
            .into_iter()
            .map(|c| c.bytes.len())
            .collect::<Vec<_>>()
    };
    for len in [1, 65_536, 65_537] {
        assert_eq!(lengths(&vec![0; len]), [len]);
    }
    let mut early = vec![0; CHUNK_MIN];
    early.extend([0xeb, 0x59, 0]);
    assert_eq!(lengths(&early), [65_537, 2]);
    assert!(gear().iter().all(|g| g & MASK_S != 0));
    assert_eq!(lengths(&vec![0; CHUNK_MAX + 1]), [CHUNK_MAX, 1]);
    assert_eq!(
        lengths(&vec![0; 2 * CHUNK_MAX + 1]),
        [CHUNK_MAX, CHUNK_MAX, 1]
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-003"))]
#[test]
fn gear_table_matches_the_profile() {
    let gear = gear();
    assert_eq!(gear[0], 0x3b5d_3c7d_207e_37dc);
    assert_eq!(gear[255], 0xaabd_2b2a_4515_04e1);
    let mut input = [0, 0, 0, 0];
    for (i, expected) in gear.into_iter().enumerate() {
        input[1] = i as u8;
        // Force the second position, with the first position contributing
        // exactly the shifted gear value at index 0.
        let (hash, cut) = fastcdc::v2020::cut(&input, 0, 4, 4, 0, 0, 8, 0);
        assert_eq!(cut, 1);
        assert_eq!(hash, (gear[0] << 1).wrapping_add(expected));
    }
}

fn reference_cut(src: &[u8], table: &[u64; 256]) -> usize {
    if src.len() <= CHUNK_MIN {
        return src.len();
    }
    let n = src.len().min(CHUNK_MAX);
    let center = n.min(CHUNK_AVG);
    let mut pos = CHUNK_MIN;
    let mut hash = 0u64;
    for (limit, mask) in [(center / 2, MASK_S), (n / 2, MASK_L)] {
        while pos / 2 < limit {
            hash = (hash << 2).wrapping_add(table[src[pos] as usize] << 1);
            if hash & (mask << 1) == 0 {
                return pos;
            }
            hash = hash.wrapping_add(table[src[pos + 1] as usize]);
            if hash & mask == 0 {
                return pos + 1;
            }
            pos += 2;
        }
    }
    n
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-007"))]
#[test]
fn incremental_results_match_independent_reference_cuts() {
    let gear = gear();
    for seed in 0..4u8 {
        let mut data = vec![0; 8 * CHUNK_MAX - usize::from(seed)];
        match seed {
            0 => {}
            1 => data.fill(255),
            _ => blake3::Hasher::new()
                .update(&[seed])
                .finalize_xof()
                .fill(&mut data),
        }
        let actual = chunks(&data);
        let mut remaining = data.as_slice();
        for chunk in &actual {
            let len = reference_cut(remaining, &gear);
            assert!((1..=CHUNK_MAX).contains(&len));
            assert!(len >= CHUNK_MIN || len == remaining.len());
            assert_eq!(chunk.bytes, remaining[..len]);
            remaining = &remaining[len..];
        }
        assert!(remaining.is_empty());
    }
}

fn chunks(input: &[u8]) -> Vec<Chunk> {
    let mut chunker = Chunker::new();
    let mut chunks = Vec::new();
    for block in input.chunks(129_139) {
        chunks.extend(chunker.feed(block));
    }
    chunks.extend(chunker.finish());
    chunks
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-004"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-005"))]
#[test]
fn identity_context_and_strict_lowercase_hex() {
    assert_eq!(CHUNK_CONTEXT, "hw-content-blake3-v1 chunk");
    let id = ChunkId::of(b"abc");
    assert_eq!(id.as_bytes(), &blake3::derive_key(CHUNK_CONTEXT, b"abc"));
    let valid = "57f77d41a4cc4407a393ab61e4e0000a5c06fa67422394473d48803cc9a2c79c";
    assert_eq!(id.to_string(), valid);
    assert_eq!(ChunkId::parse(valid), Ok(id));
    for invalid in [
        valid.to_uppercase(),
        valid[..63].into(),
        format!("{valid}a"),
        format!("g{}", &valid[1..]),
    ] {
        assert_eq!(ChunkId::parse(&invalid), Err(ChunkIdError::Invalid));
    }
}

fn check(input: &[u8], expected: &[(usize, &str)]) {
    let actual = chunks(input);
    assert_eq!(actual.len(), expected.len());
    for (chunk, &(size, id)) in actual.iter().zip(expected) {
        assert_eq!(chunk.bytes.len(), size);
        assert_eq!(chunk.id.to_string(), id);
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-006"))]
#[test]
fn published_chunk_vectors() {
    let zero = "57f430a755457cc9dc4933e1bf27aeed14c359658359d96956909fd16fbb68a3";
    let byte = "5c96f7964c9208640b2424ca6b43d8e5e88ad208d7407f3b9ba3097e62a7086b";
    check(b"", &[]);
    check(
        b"abc",
        &[(
            3,
            "57f77d41a4cc4407a393ab61e4e0000a5c06fa67422394473d48803cc9a2c79c",
        )],
    );
    check(&[0], &[(1, byte)]);
    check(&vec![0; 3 * CHUNK_MAX], &[(CHUNK_MAX, zero); 3]);
    check(&vec![0; CHUNK_MAX + 1], &[(CHUNK_MAX, zero), (1, byte)]);
    check(
        &vec![0; 2 * CHUNK_MAX + 1],
        &[(CHUNK_MAX, zero), (CHUNK_MAX, zero), (1, byte)],
    );
    let mut early = vec![0; CHUNK_MIN];
    early.extend([0xeb, 0x59, 0]);
    check(
        &early,
        &[
            (
                65_537,
                "506e807c2bc6f9e7d5c7888c04a31ecb48e5745fc03860c4708ed8a14e045560",
            ),
            (
                2,
                "9a0c02486f7a116b57ba2221ac9a3c0ce915d4b967f4c6dc659ceff033fb5389",
            ),
        ],
    );
    let mut vector = vec![0; 4 * CHUNK_MAX];
    blake3::Hasher::new()
        .update(b"stockhouse-cdc-v1 test vector")
        .finalize_xof()
        .fill(&mut vector);
    check(
        &vector[..65_536],
        &[(
            65_536,
            "4541ae9168cdf44ebba27b031f3a71acb482286d18b32a6ab2b2ad03e34ed1d5",
        )],
    );
    check(
        &vector[..65_537],
        &[(
            65_537,
            "ca76f92974962cf69ee73892da52bb7056bd9148d435c2b1222eb0728682051e",
        )],
    );
    check(
        &vector,
        &[
            (
                294339,
                "3f1caf4e68b6262ade23fee785713fb74beb3701c85a049ea75e078af2cf12c6",
            ),
            (
                747985,
                "62e0813bd0733692269b6612be57194ba37e916a623af8e1acf0c064c9b86d9a",
            ),
            (
                326457,
                "4c86f2cea72100c223c038102a4cd94614ac2b3e65a8d0a9ea70181845bae455",
            ),
            (
                308132,
                "97050940a9860a0db856d5e4e683475f338b14a440a6b47015bb9bfff2cd9678",
            ),
            (
                378468,
                "8c0223180a3d307eb4b60e103998947feae68a8d9b6ed90b0f5f5e6f0408b53b",
            ),
            (
                260554,
                "d86af35d34fde71b37ad94bdec2b147bd857281d807af52e5195f9ae932df1b8",
            ),
            (
                271379,
                "057e35bd9f12aa1efcd95eb06fafdd7e08fec223e7abebdf75f3e8d9796206d9",
            ),
            (
                76658,
                "78b7e6f22e93b4571479f99d787a3f935afce4b95458920a320d0d16b0f69f70",
            ),
            (
                284177,
                "4e5ccba0a3c4d42852bc82dff322b50fb02392ecab09b73d4a31a3400884aa94",
            ),
            (
                287331,
                "4d6b098a0f54ab197b35116f2e98290efea29ba332dfbbf4974f24f1c45770ab",
            ),
            (
                281637,
                "51df7a6fda60059f3dd483cd0afd02050afb6a5737a733762363d4222e85538e",
            ),
            (
                290354,
                "5eb8b644c483c5f7e9cbc2847132e1297c43ad2c700e46ae172a203ba494b2b7",
            ),
            (
                228235,
                "25f51aeed5a1468bd22ada083afadd51783d97ffa95a11bd7d42c346fe56d99a",
            ),
            (
                158598,
                "9f405189ebdf0baae0b951457ceb9a26bb801173b8fb9a4abb365b21d255c516",
            ),
        ],
    );
}
