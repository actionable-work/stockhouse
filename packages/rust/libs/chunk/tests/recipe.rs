use std::{
    collections::HashMap,
    io::{self, Read},
};
use stockhouse_chunk::*;

fn string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend((value.len() as u64).to_le_bytes());
    out.extend(value);
    out.resize(out.len().next_multiple_of(8), 0);
}

fn words(out: &mut Vec<u8>, values: &[&[u8]]) {
    for value in values {
        string(out, value);
    }
}

fn file(out: &mut Vec<u8>, executable: bool, bytes: &[u8]) {
    words(out, &[b"(", b"type", b"regular"]);
    if executable {
        words(out, &[b"executable", b""]);
    }
    words(out, &[b"contents", bytes, b")"]);
}

fn link(out: &mut Vec<u8>, target: &[u8]) {
    words(out, &[b"(", b"type", b"symlink", b"target", target, b")"]);
}

fn entry(out: &mut Vec<u8>, name: &[u8], write: impl FnOnce(&mut Vec<u8>)) {
    words(out, &[b"entry", b"(", b"name", name, b"node"]);
    write(out);
    string(out, b")");
}

fn directory(out: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) {
    words(out, &[b"(", b"type", b"directory"]);
    write(out);
    string(out, b")");
}

fn nar(write: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut out = Vec::new();
    string(&mut out, b"nix-archive-1");
    write(&mut out);
    out
}

fn contents(nar: &[u8]) -> Vec<Vec<u8>> {
    let mut parser = NarParser::new();
    let mut data = Vec::new();
    let mut files = Vec::new();
    for block in nar.chunks(11_911) {
        for event in parser.feed(block).unwrap() {
            match event {
                NarEvent::Contents(range) => data.extend_from_slice(&block[range]),
                NarEvent::FileEnd => files.push(std::mem::take(&mut data)),
                NarEvent::Framing(_) => {}
            }
        }
    }
    assert_eq!(parser.finish(), Ok(()));
    files
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-CHUNK-001"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-001"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-002"))]
#[test]
fn files_restart_the_chunk_profile_and_framing_is_literal() {
    let files = [vec![], vec![3], vec![4; CHUNK_MIN], vec![5; 2 * CHUNK_MAX]];
    let archive = nar(|out| {
        directory(out, |out| {
            for (i, bytes) in files.iter().enumerate() {
                entry(out, &[b'a' + i as u8], |out| file(out, false, bytes));
            }
            entry(out, b"link", |out| link(out, b"a"));
        })
    });
    assert_eq!(contents(&archive), files);
    let recipe = NarRecipe::from_nar(archive.as_slice()).unwrap();
    let mut chunks = HashMap::new();
    let mut ordered = Vec::new();
    for data in files {
        let mut chunker = Chunker::new();
        let mut parts = chunker.feed(&data).collect::<Vec<_>>();
        parts.extend(chunker.finish());
        for chunk in parts {
            ordered.push((chunk.id, chunk.bytes.len()));
            chunks.insert(chunk.id, chunk.bytes);
        }
    }
    let named = recipe
        .segments()
        .filter_map(|segment| match segment {
            Segment::Chunk { id, len } => Some((id, len)),
            Segment::Literal(_) => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(named, ordered);
    assert_eq!(recipe.rebuild(|id| chunks.get(&id)).unwrap(), archive);
    assert_eq!(NarRecipe::parse(recipe.bytes().to_vec()).unwrap(), recipe);
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-007"))]
#[test]
fn published_recipe_vectors() {
    let regular = nar(|out| file(out, false, b"abc"));
    let tree = nar(|out| {
        directory(out, |out| {
            entry(out, b"a", |out| file(out, false, b"abc"));
            entry(out, b"b", |out| file(out, true, b""));
            entry(out, b"l", |out| link(out, b"a"));
        })
    });
    for (archive, len, expected, offset) in [
        (
            regular,
            172,
            "abc78bb08bda6acfa5e6df6f10a2e402f1f79aeb8da83d75a2e6e92a35aee326",
            96,
        ),
        (
            tree,
            748,
            "d2f3aaeb4c02ab3c06b0574d9b9dbdeffb7b6822b78e7cdd7be6b9c1b437f215",
            232,
        ),
    ] {
        let recipe = NarRecipe::from_nar(archive.as_slice()).unwrap();
        assert_eq!(recipe.len(), len);
        let id = ChunkId::of(b"abc");
        let mut expected_bytes = b"SHRECIP1".to_vec();
        literal(&mut expected_bytes, &archive[..offset]);
        expected_bytes.extend(b"C\0\0\0\x03");
        expected_bytes.extend(id.as_bytes());
        literal(&mut expected_bytes, &archive[offset + 3..]);
        assert_eq!(recipe.bytes(), expected_bytes);
        assert_eq!(
            recipe.pieces().collect::<Vec<_>>(),
            [(ChunkId::parse(expected).unwrap(), 0..len)]
        );
        assert_eq!(
            recipe.rebuild(|key| (key == id).then_some(b"abc")).unwrap(),
            archive
        );
    }
}

fn literal(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'L');
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-003"))]
#[test]
fn recipe_errors_have_order_and_offsets() {
    for (bytes, error) in [
        (b"other".as_slice(), RecipeError::BadMagic),
        (b"SHRECIP1", RecipeError::Truncated),
        (b"SHRECIP1Z", RecipeError::InvalidTag { offset: 8 }),
        (
            b"SHRECIP1L\0\0\0\0",
            RecipeError::InvalidLength { offset: 8 },
        ),
        (b"SHRECIP1L\0\0\0\x04", RecipeError::Truncated),
        (
            b"SHRECIP1L\0\0\0\x01xZ",
            RecipeError::InvalidTag { offset: 14 },
        ),
    ] {
        assert_eq!(NarRecipe::parse(bytes.to_vec()), Err(error));
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-005"))]
#[test]
fn malformed_nar_errors_are_exact() {
    let good = nar(|out| file(out, false, b"a"));
    let mut bad = good.clone();
    bad[8] = b'x';
    let parse = |bytes: &[u8]| {
        let mut parser = NarParser::new();
        parser.feed(bytes)?;
        parser.finish()
    };
    assert_eq!(parse(&bad), Err(NarError::BadMagic));
    assert_eq!(parse(&good[..good.len() - 1]), Err(NarError::Truncated));
    let mut bad = good.clone();
    bad.push(0);
    assert_eq!(parse(&bad), Err(NarError::TrailingData));
    let mut bad = good.clone();
    bad[97] = 1;
    assert_eq!(parse(&bad), Err(NarError::Malformed { offset: 88 }));
    let mut bad = good.clone();
    bad[64] = b'x';
    assert_eq!(parse(&bad), Err(NarError::Malformed { offset: 56 }));
    for name in [b"a", b"b", b"/"] {
        let mut offset = 0;
        let archive = nar(|out| {
            directory(out, |out| {
                entry(out, b"b", |out| file(out, false, b""));
                offset = out.len() as u64 + 48;
                entry(out, name, |out| link(out, b"a"));
            })
        });
        assert_eq!(parse(&archive), Err(NarError::Malformed { offset }));
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-004"))]
#[test]
fn oversized_stream_stops_before_the_rest_of_the_nar() {
    let mut prefix = nar(|out| words(out, &[b"(", b"type", b"symlink", b"target"]));
    prefix.extend((MAX_RECIPE_SIZE as u64 * 2).to_le_bytes());
    let mut seen = 0;
    let massive = io::repeat(1).take(MAX_RECIPE_SIZE as u64 * 2);
    let mut input = prefix.as_slice().chain(massive);
    let tracked = |buf: &mut [u8]| {
        let n = input.read(buf)?;
        seen += n;
        Ok(n)
    };
    struct ReadFn<F>(F);
    impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for ReadFn<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (self.0)(buf)
        }
    }
    assert!(matches!(
        NarRecipe::from_nar(ReadFn(tracked)),
        Err(RecipeFromNarError::Recipe(RecipeError::TooLarge))
    ));
    assert!(seen <= MAX_RECIPE_SIZE + 64 * 1024);
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-006"))]
#[test]
fn pieces_are_fixed_size_and_streamed() {
    for len in [
        RECIPE_PIECE - 1,
        RECIPE_PIECE,
        RECIPE_PIECE + 1,
        MAX_RECIPE_SIZE,
    ] {
        let mut builder = RecipeBuilder::new();
        let data = vec![0; RECIPE_PIECE];
        let mut lengths = Vec::new();
        let mut emit = |chunk: Chunk| -> Result<(), RecipeError> {
            assert_eq!(chunk.id, ChunkId::of(&chunk.bytes));
            assert_eq!(chunk.bytes.capacity(), chunk.bytes.len());
            lengths.push(chunk.bytes.len());
            Ok(())
        };
        let mut left = len - 8;
        while left != 0 {
            let count = (left - 5).min(RECIPE_PIECE);
            builder.push_framing(&data[..count], &mut emit).unwrap();
            left -= count + 5;
        }
        assert!(builder.buffered() < 2 * RECIPE_PIECE);
        assert_eq!(builder.finish(emit), Ok(len));
        assert_eq!(lengths.len(), len.div_ceil(RECIPE_PIECE));
        let last = lengths.pop().unwrap();
        assert_eq!(last, (len - 1) % RECIPE_PIECE + 1);
        assert!(lengths.iter().all(|&n| n == RECIPE_PIECE));
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-RECIPE-007"))]
#[test]
fn published_multi_piece_recipe_vector() {
    let mut big = vec![0; 2_621_440];
    blake3::Hasher::new()
        .update(b"stockhouse-cdc-v1 test vector")
        .finalize_xof()
        .fill(&mut big);
    let tool = b"#!/bin/sh\necho hi\n";
    let target = "x".repeat(113);
    let archive = nar(|out| {
        directory(out, |out| {
            entry(out, b"big", |out| file(out, false, &big));
            entry(out, b"bin", |out| {
                directory(out, |out| {
                    entry(out, b"tool", |out| file(out, true, tool));
                });
            });
            entry(out, b"links", |out| {
                directory(out, |out| {
                    for i in 0..7000 {
                        entry(out, format!("l{i:05}").as_bytes(), |out| {
                            link(out, format!("../big/{target}{i:05}").as_bytes());
                        });
                    }
                });
            });
        });
    });
    let digest = stockhouse_proto::Sha256::digest(&archive);
    let hex: String = digest
        .bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(archive.len(), 4_806_296);
    assert_eq!(
        hex,
        "4669d3e0ff4cc0de642dc99025cd52d7ca23f5f3aff11b9623410b24cbaa8e2c"
    );
    let recipe = NarRecipe::from_nar(archive.as_slice()).unwrap();
    assert_eq!(recipe.len(), 2_185_204);
    assert_eq!(
        blake3::hash(recipe.bytes()).to_hex().as_str(),
        "aa84a966c45be63ccee75df807c847cc4ec4abf9ebc0aeaaacf01387e137a929"
    );
    assert_eq!(
        recipe
            .segments()
            .map(|segment| segment.len())
            .collect::<Vec<_>>(),
        [
            232, 294_339, 747_985, 326_457, 308_132, 378_468, 260_554, 271_379, 34_126, 352, 18,
            1_048_576, 1_048_576, 87_102,
        ]
    );
    assert_eq!(
        recipe
            .pieces()
            .map(|(id, span)| (span.len(), id.to_string()))
            .collect::<Vec<_>>(),
        [
            (
                RECIPE_PIECE,
                "463ddaa7c4162eb9db261c548605e95f6c6c928609182f794013602785d256ad".into()
            ),
            (
                RECIPE_PIECE,
                "0c5d57c4bb68e9b4cd6c109223614a3d3f8d4480b704fd2e905fa23edf1ed699".into()
            ),
            (
                88_052,
                "dd21d7baf4073a2186e0c429f03ee2bf760f6fa511604f1a9d34037ba7339758".into()
            ),
        ]
    );
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-015"))]
#[test]
fn scratch_capacity_stays_within_the_piece_and_chunk_limits() {
    // Small chunk records grow a piece from a few bytes, which plain Vec
    // doubling would carry past 1 MiB of capacity.
    let mut builder = RecipeBuilder::new();
    let mut emit = |chunk: Chunk| -> Result<(), RecipeError> {
        assert_eq!(chunk.bytes.capacity(), chunk.bytes.len());
        Ok(())
    };
    for index in 0..3 * RECIPE_PIECE / 37 {
        builder
            .push_chunk(ChunkId::of(&index.to_le_bytes()), 1, &mut emit)
            .unwrap();
    }
    builder.finish(emit).unwrap();

    // A file whose contents start mid-block feeds 32 KiB, then 64 KiB blocks.
    let data: Vec<u8> = (0..4 * CHUNK_MAX as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut chunker = Chunker::new();
    let mut offset = 0;
    for size in std::iter::once(32 * 1024).chain(std::iter::repeat(64 * 1024)) {
        if offset == data.len() {
            break;
        }
        let end = (offset + size).min(data.len());
        for chunk in chunker.feed(&data[offset..end]) {
            assert_eq!(chunk.bytes.capacity(), chunk.bytes.len());
        }
        assert!(chunker.capacity() <= CHUNK_MAX, "{}", chunker.capacity());
        offset = end;
    }
    for chunk in chunker.finish() {
        assert_eq!(chunk.bytes.capacity(), chunk.bytes.len());
    }
}
