use std::{io::Read, sync::Arc};
use stockhouse_chunk::{CHUNK_MAX, ChunkId, MAX_RECIPE_SIZE, RECIPE_PIECE};
use stockhouse_proto::UploadId;
use stockhouse_wire::{ReplyError, UploadRefusal};
use stockhouse_wire_v2::{NarReply, UploadResult, UploadState};
use stockhouse_wire_v3::*;

fn chunk(n: usize) -> ChunkId {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&n.to_be_bytes());
    ChunkId::from_bytes(bytes)
}

fn upload(n: usize) -> UploadId {
    UploadId::parse(&format!("018f1234-5678-7abc-8000-{n:012x}")).unwrap()
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-001"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-002"))]
#[test]
fn paths_and_versions() {
    let id = upload(0);
    assert_eq!(chunks_missing_path(), "v3/chunks/missing");
    assert_eq!(chunks_path(), "v3/chunks");
    assert_eq!(complete_path(&id), format!("v3/complete/{id}"));
    assert_eq!(nars_path(), "v3/nars");
    let mut query = ChunkQuery::new();
    query.push(chunk(1)).unwrap();
    let mut chunks = ChunkBody::new();
    chunks.push(chunk(1), 2).unwrap();
    let complete = CompleteRequest::new(14, vec![chunk(1)]).unwrap();
    let mut small = SmallBatch::new();
    small.push(id, 1).unwrap();
    for body in [
        query.render().unwrap(),
        chunks.header().unwrap().json,
        complete.render(),
        small.header().unwrap().json,
    ] {
        assert!(body.starts_with(br#"{"version":3,"#));
    }
    let v2 = stockhouse_wire_v2::IdBatch::new(vec![id]).unwrap().render();
    assert!(v2.starts_with(br#"{"version":2,"#));
    assert_eq!(stockhouse_wire_v2::publish_path(), "v2/publish");
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-003"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-004"))]
#[test]
fn request_level_statuses_are_shared_by_batch_routes() {
    let query = ChunkQuery::new();
    let chunk = ChunkBody::new();
    let small = SmallBatch::new();
    for (status, header, body, expected) in [
        (
            400,
            None,
            br#"{"error":"bad_request"}"#.as_slice(),
            Ok(BatchReply::Refused(BatchRefusal::BadRequest)),
        ),
        (
            413,
            None,
            br#"{"error":"too_large"}"#,
            Ok(BatchReply::Refused(BatchRefusal::TooLarge)),
        ),
        (
            403,
            None,
            br#"{"error":"unknown_upload"}"#,
            Ok(BatchReply::NotSupported),
        ),
        (404, None, b"proxy", Ok(BatchReply::NotSupported)),
        (401, None, b"wrong token", Ok(BatchReply::Unauthorized)),
        (
            429,
            Some("12"),
            b"busy",
            Ok(BatchReply::Busy {
                retry_after: Some(12),
            }),
        ),
        (
            503,
            Some("+1"),
            b"unavailable",
            Ok(BatchReply::Unavailable { retry_after: None }),
        ),
        (500, None, b"", Err(ReplyError::Unexpected { status: 500 })),
    ] {
        assert_eq!(
            parse_presence_reply(&query, status, header, body).map(erase),
            expected
        );
        assert_eq!(
            parse_chunk_reply(&chunk, status, header, body).map(erase),
            expected
        );
        assert_eq!(
            parse_small_reply(&small, status, header, body).map(erase),
            expected
        );
    }
    assert_eq!(
        parse_complete_reply(403, None, br#"{"error":"unknown_upload"}"#),
        Ok(CompleteReply::NotSupported)
    );
    assert_eq!(
        parse_complete_reply(404, None, b"plain text"),
        Ok(CompleteReply::NotSupported)
    );
}

fn erase<T>(reply: BatchReply<T>) -> BatchReply<()> {
    match reply {
        BatchReply::Refused(code) => BatchReply::Refused(code),
        BatchReply::NotSupported => BatchReply::NotSupported,
        BatchReply::Unauthorized => BatchReply::Unauthorized,
        BatchReply::Busy { retry_after } => BatchReply::Busy { retry_after },
        BatchReply::Unavailable { retry_after } => BatchReply::Unavailable { retry_after },
        BatchReply::Results(_) => BatchReply::Results(()),
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-005"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-006"))]
#[test]
fn query_builder_and_parser_are_bounded() {
    let mut request = ChunkQuery::new();
    assert_eq!(request.render(), Err(BatchError::Count));
    for i in 0..MAX_QUERY_ENTRIES {
        request.push(chunk(i)).unwrap();
    }
    assert_eq!(
        request.push(chunk(1)),
        Err(QueryPushError::Duplicate {
            index: MAX_QUERY_ENTRIES
        })
    );
    assert_eq!(
        request.push(chunk(MAX_QUERY_ENTRIES)),
        Err(QueryPushError::BatchFull)
    );
    let body = request.render().unwrap();
    assert!(body.len() < QUERY_CAP);
    assert_eq!(
        ChunkQuery::parse(&body).unwrap().entries(),
        request.entries()
    );
    let bad_id = BatchError::InvalidField {
        index: 2,
        field: "chunks",
    };
    for (body, error) in [
        (vec![0; QUERY_CAP + 1], BatchError::TooLarge),
        (
            br#"{"version":3,"chunks":[],"unknown":0}"#.to_vec(),
            BatchError::Malformed,
        ),
        (
            br#"{"version":2,"chunks":[]}"#.to_vec(),
            BatchError::UnsupportedVersion,
        ),
        (br#"{"version":3,"chunks":[]}"#.to_vec(), BatchError::Count),
        (
            format!(r#"{{"version":3,"chunks":["{0}","{0}",5]}}"#, chunk(0)).into_bytes(),
            bad_id,
        ),
        (
            format!(r#"{{"version":3,"chunks":["{0}","{0}"]}}"#, chunk(0)).into_bytes(),
            BatchError::Duplicate { index: 1 },
        ),
    ] {
        assert_eq!(ChunkQuery::parse(&body).unwrap_err(), error);
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-007"))]
#[test]
fn presence_only_accepts_ordered_subsets() {
    let mut query = ChunkQuery::new();
    for i in 0..3 {
        query.push(chunk(i)).unwrap();
    }
    let parse = |s: &str| parse_presence_reply(&query, 200, None, s.as_bytes());
    assert_eq!(parse(r#"{"missing":[]}"#), Ok(BatchReply::Results(vec![])));
    assert_eq!(
        parse(&format!(r#"{{"missing":["{}","{}"]}}"#, chunk(0), chunk(2))),
        Ok(BatchReply::Results(vec![chunk(0), chunk(2)]))
    );
    for body in [
        format!(r#"{{"missing":["{}","{}"]}}"#, chunk(2), chunk(0)),
        format!(r#"{{"missing":["{0}","{0}"]}}"#, chunk(0)),
        format!(r#"{{"missing":["{}"]}}"#, chunk(9)),
        r#"{"missing":[],"version":3}"#.into(),
        r#"{"missing":[],"unknown":true}"#.into(),
    ] {
        assert_eq!(parse(&body), Err(ReplyError::Unexpected { status: 200 }));
    }
    assert_eq!(
        parse_presence_reply(&query, 200, None, &vec![0; QUERY_CAP + 1]),
        Err(ReplyError::TooLarge)
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-008"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-010"))]
#[test]
fn framed_chunks_have_exact_bytes_and_parse_order() {
    let mut batch = ChunkBody::new();
    batch.push(chunk(0), 3).unwrap();
    batch.push(chunk(1), 2).unwrap();
    let header = batch.header().unwrap();
    let expected = format!(
        r#"{{"version":3,"chunks":[{{"id":"{}","size":3}},{{"id":"{}","size":2}}]}}"#,
        chunk(0),
        chunk(1)
    );
    assert_eq!(header.json, expected.as_bytes());
    assert_eq!(header.content_length, 4 + expected.len() + 5);
    let mut reader = header
        .clone()
        .reader(vec![Arc::new(b"abc".to_vec()), Arc::new(b"de".to_vec())]);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(&bytes[..4], (expected.len() as u32).to_be_bytes());
    assert_eq!(&bytes[4..4 + expected.len()], expected.as_bytes());
    assert_eq!(&bytes[4 + expected.len()..], b"abcde");
    assert_eq!(
        ChunkBody::parse_header(&header.json, Some(bytes.len())).unwrap(),
        batch.entries()
    );
    assert_eq!(
        ChunkBody::parse_header(&header.json, Some(bytes.len() - 1)),
        Err(FrameError::LengthMismatch)
    );
    assert_eq!(
        ChunkBody::parse_header(&vec![b' '; MAX_CHUNK_HEADER + 1], Some(0)),
        Err(FrameError::TooLarge)
    );
    for (json, error) in [
        ("", FrameError::Malformed),
        (
            r#"{"version":4,"chunks":[]}"#,
            FrameError::UnsupportedVersion,
        ),
        (r#"{"version":3,"chunks":[]}"#, FrameError::Count),
        (
            r#"{"version":3,"chunks":[{"id":1,"size":0}]}"#,
            FrameError::InvalidField {
                index: 0,
                field: "id",
            },
        ),
    ] {
        assert_eq!(
            ChunkBody::parse_header(json.as_bytes(), Some(0)),
            Err(error)
        );
    }
    let duplicates = format!(
        r#"{{"version":3,"chunks":[{{"id":"{0}","size":2}},{{"id":"{0}","size":2}}]}}"#,
        chunk(0)
    );
    assert_eq!(
        ChunkBody::parse_header(duplicates.as_bytes(), Some(0)),
        Err(FrameError::Duplicate { index: 1 })
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-009"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SMALL-001"))]
#[test]
fn builders_do_not_mutate_on_limit_errors() {
    let mut chunks = ChunkBody::new();
    for i in 0..MAX_UPLOAD_ENTRIES {
        chunks.push(chunk(i), 1).unwrap();
    }
    let old = chunks.header().unwrap();
    assert_eq!(chunks.push(chunk(0), 10), Err(ChunkPushError::Duplicate));
    for invalid in [0, CHUNK_MAX + 1] {
        assert_eq!(
            chunks.push(chunk(MAX_UPLOAD_ENTRIES), invalid),
            Err(ChunkPushError::InvalidSize)
        );
    }
    assert_eq!(
        chunks.push(chunk(MAX_UPLOAD_ENTRIES), 1),
        Err(ChunkPushError::BatchFull)
    );
    assert_eq!(chunks.header().unwrap(), old);
    assert!(old.json.len() < MAX_CHUNK_HEADER);
    let mut chunks = ChunkBody::new();
    let mut small = SmallBatch::new();
    for i in 0..31 {
        chunks.push(chunk(i), CHUNK_MAX).unwrap();
        small.push(upload(i), SMALL_NAR_MAX).unwrap();
    }
    assert_eq!(
        chunks.push(chunk(31), CHUNK_MAX),
        Err(ChunkPushError::BatchFull)
    );
    assert_eq!(
        small.push(upload(31), SMALL_NAR_MAX),
        Err(SmallPushError::BatchFull)
    );
    assert_eq!(
        small.push(upload(32), SMALL_NAR_MAX + 1),
        Err(SmallPushError::InvalidSize)
    );
    let mut small = SmallBatch::new();
    for i in 0..MAX_SMALL_ENTRIES {
        small.push(upload(i), 1).unwrap();
    }
    assert_eq!(small.push(upload(0), 1), Err(SmallPushError::Duplicate));
    assert_eq!(
        small.push(upload(MAX_SMALL_ENTRIES), 1),
        Err(SmallPushError::BatchFull)
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-011"))]
#[test]
fn chunk_results_echo_ids_and_order() {
    let mut batch = ChunkBody::new();
    batch.push(chunk(0), 1).unwrap();
    batch.push(chunk(1), 1).unwrap();
    let response = format!(
        r#"{{"results":[{{"id":"{}","state":"stored"}},{{"id":"{}","error":"staging_full"}}]}}"#,
        chunk(0),
        chunk(1)
    );
    let parse = |body: &str| parse_chunk_reply(&batch, 200, None, body.as_bytes());
    assert_eq!(
        parse(&response),
        Ok(BatchReply::Results(vec![
            ChunkResult::Stored,
            ChunkResult::StagingFull
        ]))
    );
    assert_eq!(
        parse(&response.replace("staging_full", "hash_mismatch")),
        Ok(BatchReply::Results(vec![
            ChunkResult::Stored,
            ChunkResult::HashMismatch
        ]))
    );
    for bad in [
        response.replace("staging_full", "other"),
        response.replace(&chunk(0).to_string(), &chunk(1).to_string()),
        r#"{"results":[]}"#.into(),
    ] {
        assert_eq!(parse(&bad), Err(ReplyError::Unexpected { status: 200 }));
    }
    assert_eq!(
        parse_chunk_reply(&batch, 200, None, &vec![0; MAX_CHUNK_REPLY + 1]),
        Err(ReplyError::TooLarge)
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SMALL-002"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SMALL-003"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SMALL-004"))]
#[test]
fn small_batch_headers_and_results_are_strict() {
    let id = upload(0);
    let mut small = SmallBatch::new();
    small.push(id, 9).unwrap();
    let h = small.header().unwrap();
    let expected = format!(r#"{{"version":3,"nars":[{{"id":"{id}","nar_size":9}}]}}"#);
    assert_eq!(h.json, expected.as_bytes());
    assert_eq!(h.content_length, 4 + h.json.len() + 9);
    assert_eq!(
        SmallBatch::parse_header(&h.json, Some(h.content_length)).unwrap(),
        small.entries()
    );
    assert_eq!(
        SmallBatch::parse_header(&h.json, Some(0)),
        Err(FrameError::LengthMismatch)
    );
    for (body, error) in [
        (vec![0; MAX_SMALL_HEADER + 1], FrameError::TooLarge),
        (
            expected.replace("nar_size", "size").into_bytes(),
            FrameError::Malformed,
        ),
        (
            br#"{"version":2,"nars":[]}"#.to_vec(),
            FrameError::UnsupportedVersion,
        ),
        (br#"{"version":3,"nars":[]}"#.to_vec(), FrameError::Count),
        (
            expected.replace(":9", ":0").into_bytes(),
            FrameError::InvalidField {
                index: 0,
                field: "nar_size",
            },
        ),
    ] {
        assert_eq!(SmallBatch::parse_header(&body, None), Err(error));
    }
    let parse = |key, code| {
        parse_small_reply(
            &small,
            200,
            None,
            format!(r#"{{"results":[{{"id":"{id}","{key}":"{code}"}}]}}"#).as_bytes(),
        )
    };
    for (code, state) in [
        ("verified", UploadState::Verified),
        ("present", UploadState::Present),
        ("published", UploadState::Published),
    ] {
        assert_eq!(
            parse("state", code),
            Ok(BatchReply::Results(vec![UploadResult::State(state)]))
        );
    }
    for refusal in [
        UploadRefusal::VerificationFailed,
        UploadRefusal::UnknownUpload,
        UploadRefusal::Conflict,
        UploadRefusal::TooLarge,
        UploadRefusal::QuotaExceeded,
    ] {
        assert_eq!(
            parse("error", refusal.code()),
            Ok(BatchReply::Results(vec![UploadResult::Refused(refusal)]))
        );
    }
    assert_eq!(
        parse("state", "open"),
        Err(ReplyError::Unexpected { status: 200 })
    );
    assert_eq!(
        parse_small_reply(&small, 200, None, &vec![0; MAX_SMALL_REPLY + 1]),
        Err(ReplyError::TooLarge)
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-012"))]
#[test]
fn completion_request_geometry_and_error_order() {
    for size in [
        14,
        RECIPE_PIECE - 1,
        RECIPE_PIECE,
        RECIPE_PIECE + 1,
        MAX_RECIPE_SIZE,
    ] {
        let request =
            CompleteRequest::new(size, vec![chunk(0); size.div_ceil(RECIPE_PIECE)]).unwrap();
        let encoded = request.render();
        assert!(
            encoded.starts_with(
                format!(
                    r#"{{"version":3,"recipe_size":{size},"recipe":["{}""#,
                    chunk(0)
                )
                .as_bytes()
            )
        );
        assert_eq!(CompleteRequest::parse(&encoded), Ok(request));
    }
    for (body, error) in [
        (vec![0; MAX_COMPLETE_BODY + 1], CompleteError::TooLarge),
        (b"[]".to_vec(), CompleteError::Malformed),
        (
            br#"{"version":2,"recipe_size":0,"recipe":null}"#.to_vec(),
            CompleteError::UnsupportedVersion,
        ),
        (
            br#"{"version":3,"recipe_size":13,"recipe":[]}"#.to_vec(),
            CompleteError::InvalidField {
                field: "recipe_size",
            },
        ),
        (
            br#"{"version":3,"recipe_size":14,"recipe":[]}"#.to_vec(),
            CompleteError::InvalidField { field: "recipe" },
        ),
    ] {
        assert_eq!(CompleteRequest::parse(&body), Err(error));
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-013"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-015"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-016"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-017"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-018"))]
#[test]
fn completion_reply_statuses_and_errors() {
    for (code, state) in [
        ("verified", UploadState::Verified),
        ("present", UploadState::Present),
        ("published", UploadState::Published),
    ] {
        assert_eq!(
            parse_complete_reply(200, None, format!(r#"{{"state":"{code}"}}"#).as_bytes()),
            Ok(CompleteReply::State(state))
        );
    }
    let verifying = br#"{"state":"verifying"}"#;
    assert_eq!(
        parse_complete_reply(202, Some("1"), verifying),
        Ok(CompleteReply::Verifying {
            retry_after: Some(1)
        })
    );
    assert_eq!(
        parse_complete_reply(200, None, verifying),
        Err(ReplyError::Unexpected { status: 200 })
    );
    assert_eq!(
        stockhouse_wire_v2::parse_nar_reply(200, None, verifying),
        Err(ReplyError::Unexpected { status: 200 })
    );
    assert_eq!(
        stockhouse_wire_v2::parse_nar_reply(200, None, br#"{"state":"verified"}"#),
        Ok(NarReply::State(UploadState::Verified))
    );
    for (status, refusal) in [
        (400, UploadRefusal::BadRequest),
        (400, UploadRefusal::VerificationFailed),
        (404, UploadRefusal::UnknownUpload),
        (409, UploadRefusal::Conflict),
        (413, UploadRefusal::TooLarge),
        (507, UploadRefusal::QuotaExceeded),
    ] {
        assert_eq!(
            parse_complete_reply(
                status,
                None,
                format!(r#"{{"error":"{}"}}"#, refusal.code()).as_bytes()
            ),
            Ok(CompleteReply::Refused(refusal))
        );
    }
    for (status, expected) in [
        (401, CompleteReply::Unauthorized),
        (
            429,
            CompleteReply::Busy {
                retry_after: Some(5),
            },
        ),
        (
            503,
            CompleteReply::Unavailable {
                retry_after: Some(5),
            },
        ),
    ] {
        assert_eq!(
            parse_complete_reply(status, Some("5"), b"non-JSON"),
            Ok(expected)
        );
    }
    let oversized = vec![0; MAX_COMPLETE_REPLY + 1];
    for status in [403, 404] {
        assert_eq!(
            parse_complete_reply(status, None, &oversized),
            Ok(CompleteReply::NotSupported)
        );
    }
    assert_eq!(
        parse_complete_reply(200, None, &oversized),
        Err(ReplyError::TooLarge)
    );
    assert_eq!(
        parse_complete_reply(409, None, b"bad body"),
        Err(ReplyError::Unexpected { status: 409 })
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-V3-014"))]
#[test]
fn completion_missing_lists_are_bounded_and_distinct() {
    let parse = |missing: &str| {
        parse_complete_reply(
            422,
            None,
            format!(r#"{{"error":"missing_chunks","missing":{missing}}}"#).as_bytes(),
        )
    };
    assert_eq!(
        parse(&format!(r#"["{}"]"#, chunk(1))),
        Ok(CompleteReply::MissingChunks(vec![chunk(1)]))
    );
    for value in [
        String::from("[]"),
        format!(r#"["{0}","{0}"]"#, chunk(0)),
        String::from(r#"["x"]"#),
    ] {
        assert_eq!(parse(&value), Err(ReplyError::Unexpected { status: 422 }));
    }
    let too_many = (0..=MAX_QUERY_ENTRIES)
        .map(|i| chunk(i).to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        parse(&serde_json::to_string(&too_many).unwrap()),
        Err(ReplyError::Unexpected { status: 422 })
    );
    assert_eq!(
        parse_complete_reply(422, None, &vec![0; MAX_COMPLETE_REPLY + 1]),
        Err(ReplyError::TooLarge)
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-004"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-005"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-006"))]
#[test]
fn mixed_offsets() {
    let mut body = ChunkBody::new();
    body.push(chunk(0), 1).unwrap();
    let base = body.header().unwrap();
    assert_eq!(
        ChunkBody::parse_header(&base.json, None).unwrap(),
        body.entries()
    );
    body.push_wire(chunk(1), 100, 3).unwrap();
    let header = body.header().unwrap();
    let json = format!(
        r#"{{"version":3,"chunks":[{{"id":"{}","size":1}},{{"id":"{}","size":100,"enc":"zstd","len":3}}]}}"#,
        chunk(0),
        chunk(1)
    );
    assert_eq!(header.json, json.as_bytes());
    assert_eq!(header.content_length, 4 + json.len() + 4);
    assert_eq!(
        ChunkBody::parse_header(&header.json, None),
        Err(FrameError::Malformed)
    );
    assert_eq!(
        ChunkBody::parse_with_encoding(&header.json, Some(header.content_length), true).unwrap(),
        body.entries()
    );
    let mut bytes = vec![];
    header
        .reader(vec![Arc::new(vec![5]), Arc::new(vec![6, 7, 8])])
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(&bytes[4 + json.len()..], &[5, 6, 7, 8]);
    let mut batch = SmallBatch::new();
    batch.push_wire(upload(0), 100, 99).unwrap();
    let h = batch.header().unwrap();
    assert_eq!(
        h.json,
        format!(
            r#"{{"version":3,"nars":[{{"id":"{}","nar_size":100,"enc":"zstd","len":99}}]}}"#,
            upload(0)
        )
        .as_bytes()
    );
    assert_eq!(h.content_length, 4 + h.json.len() + 99);
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-007"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-008"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-009"))]
#[test]
fn extended_fields_and_decoded_budget() {
    let parse = |fields: &str| {
        let json = format!(
            r#"{{"version":3,"chunks":[{{"id":"{}","size":10,{fields}}}]}}"#,
            chunk(1)
        );
        ChunkBody::parse_with_encoding(json.as_bytes(), None, true)
    };
    for (fields, field) in [
        (r#""enc":"zstd""#, "len"),
        (r#""len":4"#, "enc"),
        (r#""enc":"raw","len":4"#, "enc"),
    ] {
        assert_eq!(
            parse(fields),
            Err(FrameError::InvalidField { index: 0, field })
        );
    }
    for n in [-1, 0, 10, 11] {
        assert_eq!(
            parse(&format!(r#""enc":"zstd","len":{n}"#)),
            Err(FrameError::InvalidField {
                index: 0,
                field: "len"
            })
        );
    }
    for value in ["true", "null", r#""3""#, "1.5", "1,\"len\":2"] {
        assert_eq!(
            parse(&format!(r#""enc":"zstd","len":{value}"#)),
            Err(FrameError::Malformed)
        );
    }
    let rows = (0..32)
        .map(|i| {
            format!(
                r#"{{"id":"{}","size":1048576,"enc":"zstd","len":1}}"#,
                chunk(i)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let json = format!(r#"{{"version":3,"chunks":[{rows}]}}"#);
    assert_eq!(
        ChunkBody::parse_with_encoding(json.as_bytes(), Some(4 + json.len() + 32), true),
        Err(FrameError::LengthMismatch)
    );
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-016"))]
#[test]
fn reserve_candidate_before_encoding() {
    let mut batch = SmallBatch::new();
    for i in 0..31 {
        batch.reserve_entry(upload(i), SMALL_NAR_MAX).unwrap();
    }
    assert_eq!(
        batch.reserve_entry(upload(31), 1),
        Err(SmallPushError::BatchFull)
    );
    assert_eq!(batch.entries().len(), 31);
    assert_eq!(batch.push(upload(31), 1), Ok(()));
}
