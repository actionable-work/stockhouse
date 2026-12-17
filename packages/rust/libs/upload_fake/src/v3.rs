use crate::{
    http::{Body, Reply, bad, busy, disconnect, json_reply},
    legacy::{Active, finish_nar},
    staging::{Stored, possesses, store},
    state::{Tenant, error, status},
};
use serde_json::{Value, json};
use std::{
    io,
    sync::{Arc, Mutex},
};
use stockhouse_chunk::ChunkId;
use stockhouse_proto::UploadId;
use stockhouse_wire_v3::{
    ChunkBody, ChunkQuery, FrameEntry, FrameError, MAX_CHUNK_HEADER, MAX_SMALL_HEADER, MAX_V3_BODY,
    QUERY_CAP, SmallBatch,
};

pub(crate) type Written = Arc<Mutex<Vec<(u8, ChunkId)>>>;

pub(crate) async fn handle(
    tenant: Arc<Tenant>,
    route: &str,
    mut body: Body,
    recorded: &Written,
) -> Reply {
    if body.declared.is_some_and(|len| len > MAX_V3_BODY) {
        return bad(413, "too_large");
    }
    if !route.starts_with("v3/complete/") && tenant.control("rate-limit") {
        return busy();
    }
    let result = match route {
        "v3/chunks/missing" => presence(&tenant, &mut body).await,
        "v3/chunks" => chunks(&tenant, &mut body, recorded).await,
        "v3/nars" => small(&tenant, &mut body).await,
        _ => match route
            .strip_prefix("v3/complete/")
            .and_then(|id| UploadId::parse(id).ok())
        {
            Some(id) => crate::complete::complete(tenant.clone(), id, &mut body).await,
            None => crate::http::empty(404),
        },
    };
    let code = result.as_ref().map_or(0, |reply| reply.status().as_u16());
    tenant.log(
        "requests.log",
        format_args!(
            "POST {route} - {code} bytes={} tenant={}",
            body.read, tenant.id
        ),
    );
    result
}

async fn presence(tenant: &Tenant, body: &mut Body) -> Reply {
    let bytes = body.all(QUERY_CAP).await?;
    let query = match ChunkQuery::parse(&bytes) {
        Ok(query) => query,
        Err(stockhouse_wire_v3::BatchError::TooLarge) => return bad(413, "too_large"),
        Err(_) => return bad(400, "bad_request"),
    };
    let now = tenant.now();
    let data = tenant.data();
    let missing: Vec<_> = query
        .entries()
        .iter()
        .filter(|&&id| !possesses(tenant, &data, id, now))
        .map(ToString::to_string)
        .collect();
    json_reply(200, json!({"missing":missing}))
}

async fn chunks(tenant: &Tenant, body: &mut Body, recorded: &Written) -> Reply {
    if tenant.root.join("control/capacity-full").exists() {
        return bad(503, "unavailable");
    }
    let entries = match headers(body, MAX_CHUNK_HEADER, |h, l| {
        ChunkBody::parse_with_encoding(h, l, tenant.control("zstd"))
    })
    .await
    {
        Ok(entries) => entries,
        Err(error) => return error.reply(),
    };
    let _active = Active::new(tenant);
    let drop_after = drop_control(tenant);
    let mut results = Vec::with_capacity(entries.len());
    for row in entries {
        let wire = body.exact(row.wire_size).await?;
        let result = match crate::decode::payload(wire, row.size) {
            Some(bytes) => store(tenant, row.id, &bytes),
            None => Ok(Stored::InvalidHash),
        };
        let Ok(result) = result else {
            return bad(503, "unavailable");
        };
        let code = result.code();
        let mut value = if matches!(result, Stored::Yes) {
            recorded
                .lock()
                .expect("chunk recording lock")
                .push((tenant.id, row.id));
            status(code)
        } else {
            error(code)
        };
        value["id"] = json!(row.id.to_string());
        results.push(value);
        tenant.log(
            "chunks.log",
            format_args!("{} {} {code} {}", tenant.id, row.id, row.size),
        );
        if drop_after == Some(results.len()) {
            tenant.log("requests.log", format_args!("POST v3/chunks - dropping"));
            while tenant.control("hold-dropped-chunks") {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            return disconnect();
        }
    }
    match excess(body).await? {
        Some(status) => trailing(status),
        None => json_reply(200, json!({"results":results})),
    }
}

fn drop_control(tenant: &Tenant) -> Option<usize> {
    let parent = tenant.control_path("control-probe");
    for file in std::fs::read_dir(parent.parent()?).ok()?.flatten() {
        let name = file.file_name();
        let Some(count) = name
            .to_str()
            .and_then(|name| name.strip_prefix("drop-chunks-after-"))
            .and_then(|count| count.parse().ok())
        else {
            continue;
        };
        if std::fs::remove_file(file.path()).is_ok() {
            return Some(count);
        }
    }
    None
}

async fn small(tenant: &Tenant, body: &mut Body) -> Reply {
    let entries = match headers(body, MAX_SMALL_HEADER, |h, l| {
        SmallBatch::parse_with_encoding(h, l, tenant.control("zstd"))
    })
    .await
    {
        Ok(entries) => entries,
        Err(error) => return error.reply(),
    };
    let _active = Active::new(tenant);
    let mut ready = Vec::with_capacity(entries.len());
    for row in entries {
        let wire = body.exact(row.wire_size).await?;
        let id = row.id.to_string();
        let declared = tenant
            .lookup(&tenant.data().state, &id)
            .is_some_and(|upload| upload.decl.integrity().size == row.size as u64);
        let digest = if declared {
            crate::decode::payload(wire, row.size)
                .map(|bytes| stockhouse_proto::Sha256::digest(&bytes))
        } else {
            None
        };
        ready.push((id, digest, row.size as u64));
    }
    if let Some(status) = excess(body).await? {
        return trailing(status);
    }
    let mut data = tenant.data();
    let mut next = data.state.clone();
    let results: Vec<_> = ready
        .into_iter()
        .map(|(id, digest, size)| {
            let valid = tenant.lookup(&next, &id).is_some_and(|upload| {
                let expected = upload.decl.integrity();
                expected.size == size && Some(expected.hash) == digest
            });
            let mut result = finish_nar(tenant, &mut next, &id, valid, true, false);
            result["id"] = json!(id);
            result
        })
        .collect();
    tenant.save(&next)?;
    data.state = next;
    for result in &results {
        let id = result["id"].as_str().expect("upload identity");
        tenant.log(
            "requests.log",
            format_args!("ENTRY v3/nars {id} {}", crate::state::name(result)),
        );
    }
    json_reply(200, json!({"results":results}))
}

enum HeaderReadError {
    Body(io::Error),
    TooLarge,
    Malformed,
}

impl HeaderReadError {
    fn reply(self) -> Reply {
        match self {
            Self::Body(error) => Err(error),
            Self::TooLarge => bad(413, "too_large"),
            Self::Malformed => bad(400, "bad_request"),
        }
    }
}

async fn headers<I>(
    body: &mut Body,
    cap: usize,
    parse: impl FnOnce(&[u8], Option<usize>) -> Result<Vec<FrameEntry<I>>, FrameError>,
) -> Result<Vec<FrameEntry<I>>, HeaderReadError> {
    let prefix = body.exact(4).await.map_err(HeaderReadError::Body)?;
    let size = u32::from_be_bytes(prefix.try_into().expect("four-byte length")) as usize;
    if size > cap {
        return Err(HeaderReadError::TooLarge);
    }
    let header = body.exact(size).await.map_err(HeaderReadError::Body)?;
    // Validate headers before reading the first payload byte.
    parse(&header, body.declared).map_err(|_| HeaderReadError::Malformed)
}

async fn excess(body: &mut Body) -> io::Result<Option<u16>> {
    let mut extra = false;
    loop {
        let next = body
            .next((MAX_V3_BODY - body.read + 1).min(64 * 1024))
            .await?;
        if next.is_empty() {
            return Ok(extra.then_some(400));
        }
        extra = true;
        if body.read > MAX_V3_BODY {
            return Ok(Some(413));
        }
    }
}

fn trailing(status: u16) -> Reply {
    bad(
        status,
        if status == 413 {
            "too_large"
        } else {
            "bad_request"
        },
    )
}

pub(crate) fn check_nar(
    recipe: &stockhouse_chunk::NarRecipe,
    integrity: stockhouse_proto::ServedIntegrity,
    read: impl FnMut(ChunkId) -> Option<Vec<u8>>,
) -> Result<(), Value> {
    use stockhouse_chunk::{NarParser, RebuildError};
    use stockhouse_proto::ContentVerifier;
    let mut parser = NarParser::new();
    let mut verifier = ContentVerifier::new(integrity);
    let rebuilt = recipe.rebuild_into(read, |bytes| {
        parser.feed(bytes).map_err(|_| ())?;
        verifier.update(bytes).map_err(|_| ())
    });
    match rebuilt {
        Err(RebuildError::Missing(_) | RebuildError::LengthMismatch(_)) => {
            Err(error("unavailable"))
        }
        Err(RebuildError::Output(())) => Err(error("verification_failed")),
        Ok(()) if parser.finish().is_err() || verifier.finish().is_err() => {
            Err(error("verification_failed"))
        }
        Ok(()) => Ok(()),
    }
}
