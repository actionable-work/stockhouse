use crate::{InvalidCredential, RequestFailure, ServerEndpoint};
use reqwest::Method;
use std::{fmt, sync::Mutex};
use stockhouse_credentials::{CredentialError, Secret};
use stockhouse_wire_v2::{ProbeReply, ProtocolMode, VersionError, probe_path, select_version};

/// Lifetime of a successful version selection in the uploader process.
pub const PROBE_TTL_SECS: u64 = 3600;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NegotiationFailure {
    Credential(CredentialError),
    InvalidCredential(InvalidCredential),
    Unauthorized,
    Busy(Option<u32>),
    Unavailable(Option<u32>),
    Request(RequestFailure),
    Version(VersionError),
    V3NotOffered,
}

impl NegotiationFailure {
    pub fn is_credential_error(self) -> bool {
        matches!(self, Self::Credential(_) | Self::InvalidCredential(_))
    }
}

impl fmt::Display for NegotiationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Credential(error) => write!(f, "credential unavailable: {error}"),
            Self::InvalidCredential(error) => write!(f, "credential unavailable: {error}"),
            Self::Unauthorized => f.write_str("unauthorized"),
            Self::Busy(_) => f.write_str("protocol probe: busy"),
            Self::Unavailable(_) => f.write_str("protocol probe: unavailable"),
            Self::Request(error) => write!(f, "protocol probe: {error}"),
            Self::Version(error) => error.fmt(f),
            Self::V3NotOffered => f.write_str("server does not offer protocol v3"),
        }
    }
}

struct Cached {
    endpoint: String,
    since: u64,
    version: u16,
    zstd: bool,
}

/// Remembers the version selected for one server endpoint.
pub struct Negotiator {
    mode: ProtocolMode,
    allow_v3: bool,
    cached: Mutex<Option<Cached>>,
}

impl Negotiator {
    pub fn new(mode: ProtocolMode) -> Self {
        Self {
            mode,
            allow_v3: true,
            cached: Mutex::new(None),
        }
    }

    /// Creates the negotiator for an uploader with only v1 and v2 transfers.
    pub fn for_v2(mode: ProtocolMode) -> Self {
        Self {
            allow_v3: false,
            ..Self::new(mode)
        }
    }

    /// Returns a fresh cached selection or probes using the current credential.
    pub fn version(&self, endpoint: &ServerEndpoint, now: u64) -> Result<u16, NegotiationFailure> {
        self.selection(endpoint, now).map(|s| s.0)
    }
    /// Snapshot the version and its zstd offer together.
    pub fn selection(
        &self,
        endpoint: &ServerEndpoint,
        now: u64,
    ) -> Result<(u16, bool), NegotiationFailure> {
        self.select(endpoint.base().as_str(), now, || {
            let mut secret = endpoint
                .credential()
                .map_err(NegotiationFailure::Credential)?;
            offered(endpoint, &mut secret)
        })
    }

    /// Like `version`, using the credential already read at the start of a lease run.
    pub fn version_with(
        &self,
        endpoint: &ServerEndpoint,
        now: u64,
        secret: &mut Secret,
    ) -> Result<u16, NegotiationFailure> {
        self.select(endpoint.base().as_str(), now, || offered(endpoint, secret))
            .map(|s| s.0)
    }

    /// Drops a selection after a v2 route is withdrawn.
    pub fn forget(&self) {
        *self.cached.lock().expect("version cache lock") = None;
    }

    /// Use v2 for the remainder of the current v3 selection's lifetime.
    pub fn downgrade_v3(&self) {
        if let Some(selection) = self.cached.lock().expect("version cache lock").as_mut()
            && selection.version == 3
        {
            selection.version = 2;
            selection.zstd = false;
        }
    }

    fn select(
        &self,
        endpoint: &str,
        now: u64,
        probe: impl FnOnce() -> Result<(Vec<u16>, bool), NegotiationFailure>,
    ) -> Result<(u16, bool), NegotiationFailure> {
        if self.mode == ProtocolMode::V1 {
            return Ok((1, false));
        }
        let mut cached = self.cached.lock().expect("version cache lock");
        if let Some(previous) = cached.as_ref()
            && previous.endpoint == endpoint
            && now.saturating_sub(previous.since) < PROBE_TTL_SECS
        {
            return Ok((previous.version, previous.zstd));
        }
        *cached = None;
        let (mut offered, zstd) = probe()?;
        if !self.allow_v3 {
            offered.retain(|version| *version <= 2);
        }
        let version =
            select_version(self.mode, &offered).map_err(|error| match (self.mode, error) {
                (ProtocolMode::V3, VersionError::NotOffered) => NegotiationFailure::V3NotOffered,
                _ => NegotiationFailure::Version(error),
            })?;
        let zstd = version == 3 && zstd;
        *cached = Some(Cached {
            endpoint: endpoint.to_owned(),
            since: now,
            version,
            zstd,
        });
        Ok((version, zstd))
    }
}

fn probe(
    endpoint: &ServerEndpoint,
    secret: &Secret,
) -> Result<(ProbeReply, bool), NegotiationFailure> {
    let request = endpoint
        .request(Method::GET, probe_path(), secret, endpoint.timeout())
        .map_err(NegotiationFailure::InvalidCredential)?;
    endpoint
        .probe_reply(request)
        .map_err(NegotiationFailure::Request)
}

fn offered(
    endpoint: &ServerEndpoint,
    secret: &mut Secret,
) -> Result<(Vec<u16>, bool), NegotiationFailure> {
    let mut reply = probe(endpoint, secret)?;
    if reply.0 == ProbeReply::Unauthorized && endpoint.invalidate(secret) {
        *secret = endpoint
            .credential()
            .map_err(NegotiationFailure::Credential)?;
        reply = probe(endpoint, secret)?;
    }
    match reply.0 {
        ProbeReply::Offered(versions) => Ok((versions, reply.1)),
        ProbeReply::Unauthorized => Err(NegotiationFailure::Unauthorized),
        ProbeReply::Busy { retry_after } => Err(NegotiationFailure::Busy(retry_after)),
        ProbeReply::Unavailable { retry_after } => {
            Err(NegotiationFailure::Unavailable(retry_after))
        }
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-005"))]
#[test]
fn encoding_expires_with_version() {
    let n = Negotiator::new(ProtocolMode::Auto);
    let offer = || Ok((vec![2, 3], true));
    assert_eq!(n.select("a", 0, offer), Ok((3, true)));
    assert_eq!(n.select("a", 3599, || unreachable!()), Ok((3, true)));
    assert_eq!(n.select("a", 3600, || Ok((vec![3], false))), Ok((3, false)));
    assert_eq!(n.select("b", 3600, offer), Ok((3, true)));
    n.forget();
    assert_eq!(n.select("a", 3601, offer), Ok((3, true)));
    n.downgrade_v3();
    assert_eq!(n.select("a", 3602, || unreachable!()), Ok((2, false)));
    n.forget();
    assert_eq!(n.select("a", 3603, || Ok((vec![3], false))), Ok((3, false)));
    assert_eq!(
        Negotiator::for_v2(ProtocolMode::Auto).select("a", 0, offer),
        Ok((2, false))
    );
}
