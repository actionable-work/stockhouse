use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use stockhouse_chunk::{ChunkId, MAX_RECIPE_SIZE};
use stockhouse_proto::{ServedIntegrity, Sha256};
use stockhouse_wire::UploadDeclaration;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Decl {
    pub store_path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

impl From<UploadDeclaration> for Decl {
    fn from(decl: UploadDeclaration) -> Self {
        serde_json::from_slice(&decl.render()).expect("wire declaration")
    }
}

impl Decl {
    pub fn base(&self) -> &str {
        self.store_path.rsplit('/').next().expect("store basename")
    }

    pub fn hash(&self) -> &str {
        &self.base()[..32]
    }

    pub fn integrity(&self) -> ServedIntegrity {
        ServedIntegrity {
            hash: Sha256::parse(&self.nar_hash).expect("declaration hash"),
            size: self.nar_size,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Upload {
    pub decl: Decl,
    pub state: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct State {
    pub uploads: BTreeMap<String, Upload>,
    pub held: BTreeMap<String, Decl>,
    pub leases: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Possession {
    pub size: usize,
    pub last_stored: u64,
    pub order: u64,
}

#[derive(Default)]
pub struct TenantData {
    pub state: State,
    pub possessions: HashMap<ChunkId, Possession>,
    pub pins: HashMap<ChunkId, usize>,
    pub referenced: HashSet<ChunkId>,
    pub rebuilding: HashSet<String>,
    pub charged: u64,
    pub period: u64,
    pub stored_count: u64,
}

impl TenantData {
    pub fn admitted(&self) -> u64 {
        self.state
            .uploads
            .values()
            .map(|u| u.decl.nar_size)
            .max()
            .unwrap_or(0)
    }
}

pub struct Tenant {
    pub id: u8,
    pub root: PathBuf,
    pub data: Mutex<TenantData>,
    pub counters: Counters,
}

#[derive(Default)]
pub struct Counters {
    pub active: std::sync::atomic::AtomicUsize,
    pub peak: std::sync::atomic::AtomicUsize,
    pub reads: std::sync::atomic::AtomicUsize,
}

impl Tenant {
    pub fn open(root: &Path, id: u8) -> io::Result<Self> {
        let state_path = if id == 1 {
            root.to_owned()
        } else {
            root.join("tenant-2")
        };
        let state = read_json(&state_path.join("state.json"))?.unwrap_or_default();
        let mut data = TenantData {
            state,
            ..TenantData::default()
        };
        data.referenced
            .extend(data.state.uploads.values().flat_map(|upload| {
                upload
                    .chunks
                    .iter()
                    .filter_map(|name| ChunkId::parse(name).ok())
            }));
        let tenant = Self {
            id,
            root: root.to_owned(),
            data: Mutex::new(data),
            counters: Counters::default(),
        };
        fs::create_dir_all(tenant.home().join("control"))?;
        fs::create_dir_all(tenant.bucket("possess"))?;
        fs::create_dir_all(tenant.bucket("tenant-chunks"))?;
        for entry in fs::read_dir(tenant.bucket("possess"))? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|s| ChunkId::parse(s).ok())
                && let Some(record) = read_json(&entry.path())?
            {
                let record: Possession = record;
                let mut data = tenant.data();
                data.stored_count = data.stored_count.max(record.order);
                data.possessions.insert(id, record);
            }
        }
        Ok(tenant)
    }

    fn home(&self) -> PathBuf {
        if self.id == 1 {
            self.root.clone()
        } else {
            self.root.join("tenant-2")
        }
    }

    pub fn bucket(&self, name: &str) -> PathBuf {
        self.root.join(name).join(self.id.to_string())
    }

    pub fn chunk(&self, id: ChunkId) -> PathBuf {
        self.bucket("tenant-chunks").join(id.to_string())
    }

    pub fn record(&self, id: ChunkId) -> PathBuf {
        self.bucket("possess").join(id.to_string())
    }

    pub fn control_path(&self, name: &str) -> PathBuf {
        self.home().join("control").join(name)
    }

    pub fn control(&self, name: &str) -> bool {
        self.control_path(name).exists()
    }

    pub fn take_control(&self, name: &str) -> bool {
        fs::remove_file(self.control_path(name)).is_ok()
    }

    pub fn number(&self, name: &str) -> Option<u64> {
        fs::read_to_string(self.control_path(name))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub fn now(&self) -> u64 {
        self.number("clock").unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock")
                .as_secs()
        })
    }

    pub fn data(&self) -> MutexGuard<'_, TenantData> {
        self.data.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn save(&self, state: &State) -> io::Result<()> {
        durable_write(&self.home().join("state.json"), &serde_json::to_vec(state)?)
    }

    pub fn log(&self, name: &str, line: std::fmt::Arguments<'_>) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join(name))
            .expect("open fake log");
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }

    pub fn lookup<'a>(&self, state: &'a State, id: &str) -> Option<&'a Upload> {
        (!self.control(&format!("forget-{id}")))
            .then(|| state.uploads.get(id))
            .flatten()
    }

    pub fn staging_limit(&self, data: &TenantData) -> u64 {
        self.number("staging-bytes")
            .unwrap_or_else(|| data.admitted().saturating_add(MAX_RECIPE_SIZE as u64))
    }

    pub fn quota(&self, state: &State, decl: &Decl) -> bool {
        self.control("quota")
            || self.number("quota-bytes").is_some_and(|limit| {
                let used = state
                    .held
                    .values()
                    .fold(0u64, |sum, item| sum.saturating_add(item.nar_size));
                let extra = if state.held.contains_key(decl.base()) {
                    0
                } else {
                    decl.nar_size
                };
                used.saturating_add(extra) > limit
            })
    }

    pub fn current(&self, state: &State, upload: Option<&Upload>, decl: &Decl) -> Value {
        if upload.is_some_and(|upload| upload.state == "published") {
            return status("published");
        }
        if let Some(held) = state.held.get(decl.base()) {
            return if held.nar_hash == decl.nar_hash {
                status("present")
            } else {
                error("conflict")
            };
        }
        if self.held(state, decl.base()) {
            return status("present");
        }
        match upload.map(|upload| upload.state.as_str()) {
            Some("verification_failed") => error("verification_failed"),
            Some(state) => status(state),
            None => status("open"),
        }
    }

    fn held(&self, state: &State, base: &str) -> bool {
        state.held.contains_key(base) || self.control(&format!("present-{}", &base[..32]))
    }

    pub fn missing(&self, state: &State, decl: &Decl) -> Vec<String> {
        decl.references
            .iter()
            .filter(|name| *name != decl.base() && !self.held(state, name))
            .cloned()
            .collect()
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn durable_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut file = File::create(&temp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(temp, path)?;
    File::open(path.parent().expect("state parent"))?.sync_all()
}

pub fn error(name: &str) -> Value {
    json!({"error":name})
}

pub fn status(name: &str) -> Value {
    json!({"state":name})
}

pub fn name(result: &Value) -> &str {
    result["state"]
        .as_str()
        .or_else(|| result["error"].as_str())
        .unwrap_or("-")
}
