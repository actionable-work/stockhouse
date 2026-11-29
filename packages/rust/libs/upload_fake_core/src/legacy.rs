use crate::{
    http::{Body, Reply, bad, busy, disconnect, empty, json_reply},
    state::{Decl, State, Tenant, Upload, error, name, status},
};
use serde_json::{Value, json};
use std::{
    io,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use stockhouse_proto::{ContentVerifier, Sha256, UploadId};
use stockhouse_wire::{LeaseRequest, LeaseSlot, MachineId, UploadDeclaration};
use stockhouse_wire_v2::{DeclareBatch, IdBatch, LeaseBatch, MAX_DECLARE_BODY};

pub async fn handle(
    tenant: &Tenant,
    verb: &str,
    route: &str,
    mut body: Body,
    started: Instant,
) -> Reply {
    let path: Vec<_> = route.split('/').collect();
    match (verb, path.as_slice()) {
        ("POST", ["v2", kind @ ("declare" | "publish" | "status" | "leases")]) => {
            batch(tenant, kind, &mut body, started).await
        }
        ("GET", ["uploads", id]) => v1_status(tenant, id),
        ("POST", ["uploads", id]) => v1_declare(tenant, id, &mut body).await,
        ("PUT", ["uploads", id, "nar"]) => nar(tenant, route, id, body, false).await,
        ("PUT", ["v2", "nar", id]) => nar(tenant, route, id, body, true).await,
        ("PUT", ["leases", machine, slot]) => v1_lease(tenant, machine, slot, &mut body).await,
        _ => empty(404),
    }
}

fn v1_status(tenant: &Tenant, id: &str) -> Reply {
    let state = &tenant.data().state;
    let upload = tenant.lookup(state, id);
    let result = known(tenant, state, id, false);
    let hash = upload.map_or("-", |u| u.decl.hash());
    log(
        tenant,
        format_args!("GET uploads/{id} {hash} {}", name(&result)),
    );
    upload_reply(result)
}

async fn v1_declare(tenant: &Tenant, id: &str, body: &mut Body) -> Reply {
    let bytes = body.all(stockhouse_wire::MAX_BODY).await?;
    let valid = UploadId::parse(id)
        .is_ok()
        .then(|| UploadDeclaration::parse(&bytes).ok())
        .flatten();
    let Some(decl) = valid.map(Decl::from) else {
        log(tenant, format_args!("POST uploads/{id} - bad_request"));
        return bad(400, "bad_request");
    };
    let state = &mut tenant.data().state;
    let hash = decl.hash().to_owned();
    let result = declare(tenant, state, id, decl, false);
    tenant.save(state)?;
    log(
        tenant,
        format_args!("POST uploads/{id} {hash} {}", name(&result)),
    );
    upload_reply(result)
}

async fn v1_lease(tenant: &Tenant, machine: &str, slot: &str, body: &mut Body) -> Reply {
    let bytes = body.all(stockhouse_wire::MAX_BODY).await?;
    let Ok(machine) = MachineId::parse(machine) else {
        return bad(400, "bad_request");
    };
    let Some(slot) = slot.parse().ok().and_then(|n| LeaseSlot::new(n).ok()) else {
        return bad(400, "bad_request");
    };
    let Ok(request) = LeaseRequest::parse(&bytes) else {
        return bad(400, "bad_request");
    };
    let state = &mut tenant.data().state;
    let result = renew(tenant, state, machine, slot, request.store_path.as_str());
    tenant.save(state)?;
    log(
        tenant,
        format_args!("PUT leases/{machine}/{} - {}", slot.get(), name(&result)),
    );
    upload_reply(result)
}

fn upload_reply(result: Value) -> Reply {
    let code = match result["error"].as_str() {
        Some("unknown_upload") => 404,
        Some("conflict") => 409,
        Some("verification_failed") => 400,
        Some("too_large") => 413,
        Some("missing_references" | "unknown_path") => 422,
        Some("quota_exceeded") => 507,
        Some("machines_full") => 503,
        _ => 200,
    };
    json_reply(code, result)
}

fn log(tenant: &Tenant, line: std::fmt::Arguments<'_>) {
    tenant.log("requests.log", line);
}

async fn batch(tenant: &Tenant, kind: &str, body: &mut Body, started: Instant) -> Reply {
    let busy_once = tenant.take_control("busy-once");
    let limit = if kind == "declare" {
        MAX_DECLARE_BODY
    } else {
        64 * 1024
    };
    let too_large = || {
        log(tenant, format_args!("POST v2/{kind} - too_large"));
        bad(413, "too_large")
    };
    if body.declared.is_some_and(|n| n > limit) {
        return too_large();
    }
    let bytes = body.all(limit).await?;
    if bytes.len() > limit {
        return too_large();
    }
    let Some(entries) = Entries::parse(kind, &bytes) else {
        log(tenant, format_args!("POST v2/{kind} - bad_request"));
        return bad(400, "bad_request");
    };
    if tenant.control("trace-busy") {
        let hash: String = Sha256::digest(&bytes)
            .bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        tenant.log(
            "busy.log",
            format_args!("v2/{kind} {} {hash}", started.elapsed().as_secs_f64()),
        );
    }
    if busy_once {
        log(tenant, format_args!("POST v2/{kind} - 429"));
        return busy();
    }
    if kind == "publish" && tenant.control("hold-publish") {
        log(tenant, format_args!("POST v2/{kind} - 503"));
        return empty(503);
    }
    let state = &mut tenant.data().state;
    log(
        tenant,
        format_args!("POST v2/{kind} - entries={}", entries.len()),
    );
    let results = entries.apply(tenant, state, kind);
    if kind != "status" {
        tenant.save(state)?;
    }
    if kind == "publish" && tenant.control("drop-publish") {
        return disconnect();
    }
    json_reply(200, json!({"results":results}))
}

enum Entries {
    Declare(DeclareBatch),
    Ids(IdBatch),
    Lease(LeaseBatch),
}

impl Entries {
    fn parse(kind: &str, bytes: &[u8]) -> Option<Self> {
        match kind {
            "declare" => DeclareBatch::parse(bytes).ok().map(Self::Declare),
            "leases" => LeaseBatch::parse(bytes).ok().map(Self::Lease),
            _ => IdBatch::parse(bytes).ok().map(Self::Ids),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Declare(batch) => batch.entries().len(),
            Self::Ids(batch) => batch.entries().len(),
            Self::Lease(batch) => batch.entries().len(),
        }
    }

    fn apply(self, tenant: &Tenant, state: &mut State, kind: &str) -> Vec<Value> {
        match self {
            Self::Declare(batch) => batch
                .entries()
                .iter()
                .map(|entry| {
                    let decl = Decl::from(entry.declaration.clone());
                    let hash = decl.hash().to_owned();
                    let id = entry.id.to_string();
                    let result = declare(tenant, state, &id, decl, true);
                    entry_result(tenant, kind, &id, &hash, result)
                })
                .collect(),
            Self::Ids(batch) => id_results(tenant, state, kind, &batch),
            Self::Lease(batch) => batch
                .entries()
                .iter()
                .map(|entry| {
                    let mut result = renew(
                        tenant,
                        state,
                        entry.machine,
                        entry.slot,
                        entry.store_path.as_str(),
                    );
                    log(
                        tenant,
                        format_args!(
                            "ENTRY v2/leases {} {} {}",
                            entry.slot.get(),
                            entry.store_path.hash(),
                            name(&result)
                        ),
                    );
                    result["machine"] = json!(entry.machine.to_string());
                    result["slot"] = json!(entry.slot.get());
                    result
                })
                .collect(),
        }
    }
}

fn id_results(tenant: &Tenant, state: &mut State, kind: &str, batch: &IdBatch) -> Vec<Value> {
    let mut budget = stockhouse_wire::MAX_REFERENCES;
    batch
        .entries()
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let id = id.to_string();
            let hash = tenant
                .lookup(state, &id)
                .map_or_else(|| "-".into(), |u| u.decl.hash().to_owned());
            let mut result = if kind == "publish" {
                publish(tenant, state, &id)
            } else {
                known(tenant, state, &id, true)
            };
            if let Some(missing) = result.get_mut("missing").and_then(Value::as_array_mut) {
                missing.truncate(budget - (batch.entries().len() - index - 1));
                budget -= missing.len();
            }
            entry_result(tenant, kind, &id, &hash, result)
        })
        .collect()
}

fn entry_result(tenant: &Tenant, kind: &str, id: &str, hash: &str, mut result: Value) -> Value {
    log(
        tenant,
        format_args!("ENTRY v2/{kind} {id} {hash} {}", name(&result)),
    );
    result["id"] = json!(id);
    result
}

fn declare(tenant: &Tenant, state: &mut State, id: &str, decl: Decl, v2: bool) -> Value {
    if tenant.control(&format!("forget-{id}")) {
        return error("unknown_upload");
    }
    let upload = state.uploads.get(id);
    if upload.is_some_and(|upload| upload.decl != decl) {
        return error("conflict");
    }
    let current = tenant.current(state, upload, &decl);
    if !matches!(name(&current), "open" | "verified") {
        return current;
    }
    if upload.is_some() {
        return if v2 { current } else { status("open") };
    }
    if tenant.quota(state, &decl) {
        return error("quota_exceeded");
    }
    if !v2 {
        let missing = tenant.missing(state, &decl);
        if !missing.is_empty() {
            return missing_refs(missing);
        }
    }
    state.uploads.insert(
        id.into(),
        Upload {
            decl,
            state: "open".into(),
            chunks: Vec::new(),
        },
    );
    status("open")
}

fn known(tenant: &Tenant, state: &State, id: &str, v2: bool) -> Value {
    let Some(upload) = tenant.lookup(state, id) else {
        return error("unknown_upload");
    };
    let result = tenant.current(state, Some(upload), &upload.decl);
    match (name(&result), v2) {
        ("conflict", _) if upload.state == "verification_failed" => error("verification_failed"),
        ("conflict", _) => status(&upload.state),
        ("verified", false) => status("open"),
        _ => result,
    }
}

fn missing_refs(missing: Vec<String>) -> Value {
    json!({"error":"missing_references", "missing":missing})
}

fn publish(tenant: &Tenant, state: &mut State, id: &str) -> Value {
    let Some(upload) = tenant.lookup(state, id) else {
        return error("unknown_upload");
    };
    let decl = &upload.decl;
    let current = tenant.current(state, Some(upload), decl);
    if name(&current) != "verified" {
        return current;
    }
    let missing = tenant.missing(state, decl);
    if !missing.is_empty() {
        return missing_refs(missing);
    }
    if tenant.quota(state, decl) {
        return error("quota_exceeded");
    }
    state.held.insert(decl.base().into(), decl.clone());
    state
        .uploads
        .get_mut(id)
        .expect("upload still exists")
        .state = "published".into();
    status("published")
}

fn renew(
    tenant: &Tenant,
    state: &mut State,
    machine: MachineId,
    slot: LeaseSlot,
    path: &str,
) -> Value {
    if tenant.control("leases-full") {
        return error("machines_full");
    }
    if tenant.control("lease-missing") {
        return error("unknown_path");
    }
    let slot = slot.get();
    state.leases.insert(
        format!("{machine}/{slot}"),
        json!({"store_path":path,"expires_at":lease_expiration()}),
    );
    tenant.log("leases.log", format_args!("{machine} {slot} {path}"));
    status("renewed")
}

fn lease_expiration() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_secs_f64()
        + 3600.0
}

struct NarReceipt<'a> {
    tenant: &'a Tenant,
    route: &'a str,
    hash: &'a str,
    finished: bool,
}

impl Drop for NarReceipt<'_> {
    fn drop(&mut self) {
        if !self.finished {
            log(
                self.tenant,
                format_args!("PUT {} {} aborted", self.route, self.hash),
            );
        }
    }
}

async fn nar(tenant: &Tenant, route: &str, id: &str, mut body: Body, v2: bool) -> Reply {
    let decl = {
        let data = tenant.data();
        tenant
            .lookup(&data.state, id)
            .map(|upload| upload.decl.clone())
    };
    let hash = decl.as_ref().map_or("-", Decl::hash);
    if v2 && tenant.control("trace-nar-start") {
        log(tenant, format_args!("START {route} {hash} reading"));
    }
    let mut receipt = NarReceipt {
        tenant,
        route,
        hash,
        finished: false,
    };
    let reading = {
        let _active = v2.then(|| Active::new(tenant));
        wait_nar(tenant, route, hash, v2).await;
        read_nar(&mut body, decl.as_ref()).await
    };
    let Ok(valid) = reading else {
        return disconnect();
    };
    receipt.finished = true;
    let state = &mut tenant.data().state;
    let result = finish_nar(tenant, state, id, valid, v2, true);
    tenant.save(state)?;
    if tenant.take_control(&format!("drop-{hash}")) {
        log(tenant, format_args!("PUT {route} {hash} dropped"));
        return disconnect();
    }
    log(tenant, format_args!("PUT {route} {hash} {}", name(&result)));
    upload_reply(result)
}

async fn wait_nar(tenant: &Tenant, route: &str, hash: &str, v2: bool) {
    let control = format!("stall-{hash}");
    if tenant.control(&control) {
        log(tenant, format_args!("PUT {route} {hash} stalled"));
        while tenant.control(&control) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    if v2 && tenant.control("delay-nars") {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn read_nar(body: &mut Body, decl: Option<&Decl>) -> io::Result<bool> {
    let mut verifier = decl.map(|decl| ContentVerifier::new(decl.integrity()));
    loop {
        let bytes = body.next(64 * 1024).await?;
        if bytes.is_empty() {
            return Ok(verifier.is_some_and(|v| v.finish().is_ok()));
        }
        if verifier.as_mut().is_some_and(|v| v.update(&bytes).is_err()) {
            verifier = None;
        }
    }
}

pub fn finish_nar(
    tenant: &Tenant,
    state: &mut State,
    id: &str,
    valid: bool,
    v2: bool,
    legacy_quota: bool,
) -> Value {
    let Some(upload) = tenant.lookup(state, id) else {
        return error("unknown_upload");
    };
    let decl = &upload.decl;
    let current = tenant.current(state, Some(upload), decl);
    match name(&current) {
        "verified" if !v2 => return publish(tenant, state, id),
        "open" => {}
        _ => return current,
    }
    if !valid || tenant.control(&format!("reject-{}", decl.hash())) {
        state.uploads.get_mut(id).expect("open upload").state = "verification_failed".into();
        return error("verification_failed");
    }
    if legacy_quota && tenant.quota(state, decl) {
        return error("quota_exceeded");
    }
    state.uploads.get_mut(id).expect("open upload").state = "verified".into();
    if v2 {
        status("verified")
    } else {
        publish(tenant, state, id)
    }
}

pub struct Active<'a>(&'a Tenant);

impl<'a> Active<'a> {
    pub fn new(tenant: &'a Tenant) -> Self {
        let _guard = tenant.data();
        let active = tenant.counters.active.fetch_add(1, Ordering::Relaxed) + 1;
        let previous = tenant.counters.peak.fetch_max(active, Ordering::Relaxed);
        std::fs::write(
            tenant.root.join("peak.log"),
            format!("{}\n", active.max(previous)),
        )
        .expect("write peak");
        Self(tenant)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.counters.active.fetch_sub(1, Ordering::Relaxed);
    }
}
