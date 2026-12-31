use crate::{
    http::{Body, Reply, bad, busy, json_reply},
    staging::{evict_unpinned, forget_at_completion, possesses},
    state::{Decl, Tenant, TenantData, error, name, status},
    v3::check_nar,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use stockhouse_chunk::{ChunkId, MAX_RECIPE_SIZE, NarRecipe, RECIPE_PIECE, Segment};
use stockhouse_proto::UploadId;
use stockhouse_wire_v3::{CompleteError, CompleteRequest, MAX_COMPLETE_BODY, MAX_QUERY_ENTRIES};

pub(crate) async fn complete(tenant: Arc<Tenant>, id: UploadId, body: &mut Body) -> Reply {
    let bytes = body.all(MAX_COMPLETE_BODY).await?;
    if tenant.control("trace-complete") {
        let digest = stockhouse_proto::Sha256::digest(&bytes);
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_secs_f64();
        tenant.log("complete.log", format_args!("{id} {time} {digest}"));
    }
    let request = match CompleteRequest::parse(&bytes) {
        Ok(request) => request,
        Err(CompleteError::TooLarge) => return bad(413, "too_large"),
        Err(_) => return bad(400, "bad_request"),
    };
    let prepared = match begin(&tenant, id, &request) {
        Ok(prepared) => prepared,
        Err(denied) => return denied.reply(),
    };
    let deferred = tenant.take_control("verifying-once");
    let mut job = tokio::spawn(rebuild(tenant, prepared));
    if deferred {
        return verifying_once();
    }
    match tokio::time::timeout(Duration::from_secs(30), &mut job).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => bad(503, "unavailable"),
        Err(_) => json_reply(202, status("verifying")),
    }
}

fn verifying_once() -> Reply {
    let mut reply = json_reply(202, status("verifying"))?;
    reply
        .headers_mut()
        .insert("Retry-After", hyper::header::HeaderValue::from_static("1"));
    Ok(reply)
}

enum Denied {
    Reply(u16, Value),
    Busy,
}

impl Denied {
    fn named(code: u16, name: &str) -> Self {
        Self::Reply(code, error(name))
    }

    fn reply(self) -> Reply {
        match self {
            Self::Reply(code, value) => json_reply(code, value),
            Self::Busy => busy(),
        }
    }
}

struct Prepared {
    id: String,
    decl: Decl,
    recipe: NarRecipe,
    pins: HashSet<ChunkId>,
}

fn begin(tenant: &Tenant, id: UploadId, request: &CompleteRequest) -> Result<Prepared, Denied> {
    let id = id.to_string();
    let mut data = tenant.data();
    let decl = admission(tenant, &mut data, &id, request.recipe_size())?;
    let mut pins = HashSet::new();
    match validate(tenant, &mut data, request, decl.nar_size, &mut pins) {
        Ok(recipe) => {
            data.rebuilding.insert(id.clone());
            data.charged += decl.nar_size;
            Ok(Prepared {
                id,
                decl,
                recipe,
                pins,
            })
        }
        Err(reply) => {
            unpin(&mut data, &pins);
            Err(reply)
        }
    }
}

fn admission(
    tenant: &Tenant,
    data: &mut TenantData,
    id: &str,
    recipe_size: usize,
) -> Result<Decl, Denied> {
    let upload = tenant
        .lookup(&data.state, id)
        .ok_or_else(|| Denied::named(404, "unknown_upload"))?;
    let current = tenant.current(&data.state, Some(upload), &upload.decl);
    match name(&current) {
        "open" => {}
        "conflict" => return Err(Denied::Reply(409, current)),
        "verification_failed" => return Err(Denied::Reply(400, current)),
        _ => return Err(Denied::Reply(200, current)),
    }
    if data.rebuilding.contains(id) {
        return Err(Denied::Reply(202, status("verifying")));
    }
    let period = tenant.now() / 60;
    if data.period != period {
        data.period = period;
        data.charged = 0;
    }
    let default_budget = data
        .admitted()
        .saturating_mul(4)
        .saturating_add(MAX_RECIPE_SIZE as u64);
    let budget = tenant.number("rebuild-bytes").unwrap_or(default_budget);
    let max_jobs = tenant.number("rebuild-concurrent").unwrap_or(1) as usize;
    let charge = (recipe_size as u64).saturating_add(upload.decl.nar_size);
    if tenant.control("rebuild-limit")
        || tenant.control("rate-limit")
        || data.rebuilding.len() >= max_jobs
        || data.charged.saturating_add(charge) > budget
    {
        return Err(Denied::Busy);
    }
    data.charged += recipe_size as u64;
    Ok(upload.decl.clone())
}

fn validate(
    tenant: &Tenant,
    data: &mut TenantData,
    request: &CompleteRequest,
    expected_size: u64,
    pins: &mut HashSet<ChunkId>,
) -> Result<NarRecipe, Denied> {
    forget_at_completion(tenant, data, request.pieces()[0])
        .map_err(|_| Denied::named(503, "unavailable"))?;
    pin(tenant, data, pins, request.pieces().iter().copied())?;
    let recipe = assemble(tenant, data, request)?;
    if tenant.take_control("evict-between-pieces-and-chunks") {
        evict_unpinned(tenant, data).map_err(|_| Denied::named(503, "unavailable"))?;
    }
    pin(tenant, data, pins, segments(&recipe).map(|(id, _)| id))?;
    check_lengths(data, &recipe, expected_size)?;
    Ok(recipe)
}

fn pin(
    tenant: &Tenant,
    data: &mut TenantData,
    pins: &mut HashSet<ChunkId>,
    ids: impl Iterator<Item = ChunkId>,
) -> Result<(), Denied> {
    let mut missing = HashSet::new();
    let mut list = Vec::new();
    for id in ids {
        if possesses(tenant, data, id) {
            if pins.insert(id) {
                *data.pins.entry(id).or_default() += 1;
            }
        } else if missing.insert(id) {
            list.push(id.to_string());
            if list.len() == MAX_QUERY_ENTRIES {
                break;
            }
        }
    }
    if list.is_empty() {
        Ok(())
    } else {
        Err(Denied::Reply(
            422,
            json!({"error":"missing_chunks","missing":list}),
        ))
    }
}

fn unpin(data: &mut TenantData, pins: &HashSet<ChunkId>) {
    for id in pins {
        let count = data.pins.get_mut(id).expect("pinned chunk");
        *count -= 1;
        if *count == 0 {
            data.pins.remove(id);
        }
    }
}

fn assemble(
    tenant: &Tenant,
    data: &TenantData,
    request: &CompleteRequest,
) -> Result<NarRecipe, Denied> {
    let mut bytes = Vec::with_capacity(request.recipe_size());
    for (index, &id) in request.pieces().iter().enumerate() {
        let size = (request.recipe_size() - index * RECIPE_PIECE).min(RECIPE_PIECE);
        if data.possessions[&id].size != size {
            return Err(Denied::named(400, "bad_request"));
        }
    }
    for &id in request.pieces() {
        let piece = fs::read(tenant.chunk(id)).map_err(|_| Denied::named(503, "unavailable"))?;
        if piece.len() != data.possessions[&id].size {
            return Err(Denied::named(503, "unavailable"));
        }
        bytes.extend_from_slice(&piece);
    }
    NarRecipe::parse(bytes).map_err(|_| Denied::named(400, "bad_request"))
}

fn segments(recipe: &NarRecipe) -> impl Iterator<Item = (ChunkId, usize)> {
    recipe.segments().filter_map(|segment| match segment {
        Segment::Chunk { id, len } => Some((id, len)),
        Segment::Literal(_) => None,
    })
}

fn check_lengths(data: &TenantData, recipe: &NarRecipe, size: u64) -> Result<(), Denied> {
    if segments(recipe).any(|(id, len)| data.possessions[&id].size != len) {
        return Err(Denied::named(400, "bad_request"));
    }
    let total = recipe
        .segments()
        .map(|segment| segment.len() as u64)
        .sum::<u64>();
    if total != size {
        return Err(Denied::named(400, "verification_failed"));
    }
    Ok(())
}

async fn rebuild(tenant: Arc<Tenant>, prepared: Prepared) -> Reply {
    while tenant.control("hold-rebuild") {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::task::spawn_blocking(move || finish(&tenant, prepared))
        .await
        .map_err(std::io::Error::other)?
}

fn finish(tenant: &Tenant, job: Prepared) -> Reply {
    let outcome = verify(tenant, &job);
    let mut data = tenant.data();
    data.rebuilding.remove(&job.id);
    let reply = match outcome {
        Ok(()) => record_outcome(tenant, &mut data, &job, true),
        Err(value) if name(&value) == "unavailable" => json_reply(503, value),
        Err(_) => record_outcome(tenant, &mut data, &job, false),
    };
    unpin(&mut data, &job.pins);
    reply
}

fn verify(tenant: &Tenant, job: &Prepared) -> Result<(), Value> {
    if tenant.take_control("evict-before-rebuild") {
        evict_unpinned(tenant, &mut tenant.data()).map_err(|_| error("unavailable"))?;
    }
    check_nar(&job.recipe, job.decl.integrity(), |id| {
        tenant.counters.reads.fetch_add(1, Ordering::Relaxed);
        fs::read(tenant.chunk(id)).ok()
    })
}

fn record_outcome(tenant: &Tenant, data: &mut TenantData, job: &Prepared, verified: bool) -> Reply {
    let Some(upload) = tenant.lookup(&data.state, &job.id) else {
        return bad(404, "unknown_upload");
    };
    let current = tenant.current(&data.state, Some(upload), &job.decl);
    if name(&current) != "open" {
        return match name(&current) {
            "conflict" => json_reply(409, current),
            "verification_failed" => json_reply(400, current),
            _ => json_reply(200, current),
        };
    }
    let upload = data.state.uploads.get_mut(&job.id).expect("known upload");
    upload.state = if verified {
        "verified"
    } else {
        "verification_failed"
    }
    .into();
    if verified {
        upload.chunks = job.pins.iter().map(ToString::to_string).collect();
    }
    if tenant.save(&data.state).is_err() {
        let upload = data.state.uploads.get_mut(&job.id).expect("known upload");
        upload.state = "open".into();
        upload.chunks.clear();
        return bad(503, "unavailable");
    }
    if verified {
        data.referenced.extend(&job.pins);
        json_reply(200, status("verified"))
    } else {
        bad(400, "verification_failed")
    }
}
