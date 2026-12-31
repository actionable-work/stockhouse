use crate::state::{Possession, Tenant, TenantData, durable_write};
use std::{fs, io};
use stockhouse_chunk::ChunkId;

/// Staged chunks have no retention time: the `forget-chunk-<id>` control
/// forgets one at any point. Pinned chunks and verified content stay.
pub(crate) fn possesses(tenant: &Tenant, data: &TenantData, id: ChunkId) -> bool {
    data.possessions.contains_key(&id)
        && (durable(data, id) || !tenant.control(&format!("forget-chunk-{id}")))
}

/// The `forget-at-complete` control counts the completions before which the
/// server forgets the first staged recipe piece.
pub(crate) fn forget_at_completion(
    tenant: &Tenant,
    data: &mut TenantData,
    piece: ChunkId,
) -> io::Result<()> {
    let left = tenant.number("forget-at-complete").unwrap_or(0);
    if left == 0 || durable(data, piece) {
        return Ok(());
    }
    fs::write(
        tenant.control_path("forget-at-complete"),
        (left - 1).to_string(),
    )?;
    remove(tenant, data, piece)
}

fn durable(data: &TenantData, id: ChunkId) -> bool {
    data.referenced.contains(&id) || data.pins.contains_key(&id)
}

#[derive(Clone, Copy)]
pub(crate) enum Stored {
    Yes,
    InvalidHash,
    Full,
}

impl Stored {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Yes => "stored",
            Self::InvalidHash => "hash_mismatch",
            Self::Full => "staging_full",
        }
    }
}

pub(crate) fn store(tenant: &Tenant, id: ChunkId, bytes: &[u8]) -> io::Result<Stored> {
    if ChunkId::of(bytes) != id {
        return Ok(Stored::InvalidHash);
    }
    let mut data = tenant.data();
    let prior = data
        .possessions
        .get(&id)
        .map_or(0, |record| record.size as u64);
    if !data.referenced.contains(&id)
        && !make_room(
            tenant,
            &mut data,
            id,
            (bytes.len() as u64).saturating_sub(prior),
        )?
    {
        return Ok(Stored::Full);
    }
    tenant.take_control(&format!("forget-chunk-{id}"));
    let last_stored = tenant.now();
    data.stored_count += 1;
    let record = Possession {
        size: bytes.len(),
        last_stored,
        order: data.stored_count,
    };
    durable_write(&tenant.chunk(id), bytes)?;
    durable_write(&tenant.record(id), &serde_json::to_vec(&record)?)?;
    data.possessions.insert(id, record);
    Ok(Stored::Yes)
}

fn make_room(
    tenant: &Tenant,
    data: &mut TenantData,
    incoming: ChunkId,
    extra: u64,
) -> io::Result<bool> {
    let limit = tenant.staging_limit(data);
    let mut used = data
        .possessions
        .iter()
        .filter(|(id, _)| !data.referenced.contains(id))
        .map(|(_, record)| record.size as u64)
        .sum::<u64>();
    if used.saturating_add(extra) <= limit {
        return Ok(true);
    }
    let mut evictable = eviction_candidates(data, incoming);
    evictable.sort_unstable_by_key(|(_, item)| (item.last_stored, item.order));
    for (id, record) in evictable {
        remove(tenant, data, id)?;
        used -= record.size as u64;
        if used.saturating_add(extra) <= limit {
            return Ok(true);
        }
    }
    Ok(false)
}

fn eviction_candidates(data: &TenantData, incoming: ChunkId) -> Vec<(ChunkId, Possession)> {
    data.possessions
        .iter()
        .filter(|(id, _)| **id != incoming && !durable(data, **id))
        .map(|(id, record)| (*id, *record))
        .collect()
}

pub(crate) fn evict_unpinned(tenant: &Tenant, data: &mut TenantData) -> io::Result<()> {
    let candidates: Vec<_> = data
        .possessions
        .keys()
        .filter(|&&id| !durable(data, id))
        .copied()
        .collect();
    for id in candidates {
        remove(tenant, data, id)?;
    }
    Ok(())
}

fn remove(tenant: &Tenant, data: &mut TenantData, id: ChunkId) -> io::Result<()> {
    data.possessions.remove(&id);
    match fs::remove_file(tenant.record(id)) {
        Ok(()) => fs::File::open(tenant.bucket("possess"))?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let _ = fs::remove_file(tenant.chunk(id));
    Ok(())
}

/// Called only after the response connection has finished. The shared
/// content index is never read on any request path.
pub(crate) fn compact(tenant: &Tenant, id: ChunkId) {
    let _state = tenant.data();
    let source = tenant.chunk(id);
    let shared = tenant.root.join("chunks").join(id.to_string());
    if !source.is_file() {
        return;
    }
    match fs::hard_link(&source, &shared) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let replacement = source.with_extension("compact");
            let _ = fs::remove_file(&replacement);
            if fs::hard_link(&shared, &replacement).is_ok() {
                let _ = fs::rename(&replacement, &source);
                // rename is a no-op when the two names already identify the
                // same inode, so the temporary name can still exist.
                let _ = fs::remove_file(replacement);
            }
        }
        _ => {}
    }
}
