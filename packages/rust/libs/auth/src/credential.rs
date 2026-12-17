//! `ServerCredential`: the signed-in access token, refreshed before expiry
//! under the store lock.

use crate::client::{block_on, post_form};
use crate::outcome::{Failure, OAuthCode, token_outcome};
use crate::{AuthConfig, Clock};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use stockhouse_credentials::{CredentialError, CredentialSource, OwnerOnlyFile, Secret};
use stockhouse_token_store::{Lock, Store, StoreError, TokenSet};

/// Refresh this many seconds before expiry.
pub const SKEW_SECS: u64 = 60;
/// Wait this long after a transient refresh failure.
pub const BACKOFF_SECS: u64 = 10;
/// Limits on automatic invalidation.
pub const INVALIDATE_GUARD_SECS: u64 = 60;

#[derive(Default)]
struct Memory {
    rejected: Option<[u8; 32]>,
    forced_at: Option<u64>,
    backoff_until: Option<u64>,
}

/// The current access token from the signed-in token store.
pub struct ServerCredential {
    config: Arc<AuthConfig>,
    store: Store,
    clock: Arc<dyn Clock>,
    memory: Mutex<Memory>,
    refresh: Mutex<()>,
}

fn digest(secret: &Secret) -> [u8; 32] {
    Sha256::digest(secret.expose()).into()
}

fn store_error(error: StoreError) -> CredentialError {
    error.credential_error()
}

impl ServerCredential {
    /// A credential over `config`'s store with the given clock.
    pub fn new(config: Arc<AuthConfig>, clock: Arc<dyn Clock>) -> Self {
        Self::with_store(config.store(), config, clock)
    }

    /// A credential over an explicit store (tests).
    pub fn with_store(store: Store, config: Arc<AuthConfig>, clock: Arc<dyn Clock>) -> Self {
        if config.test_only_bypass_invalidation_guard {
            eprintln!("WARN stockhouse-auth: test-only automatic invalidation guard bypass active");
        }
        Self {
            config,
            store,
            clock,
            memory: Mutex::new(Memory::default()),
            refresh: Mutex::new(()),
        }
    }

    /// The private tier the tokens are for.
    pub fn private_tier(&self) -> &Url {
        &self.config.private_tier
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn rejected(&self, set: &TokenSet) -> bool {
        let mut memory = self.memory();
        match memory.rejected {
            Some(hash) if hash == digest(&set.access_token) => true,
            Some(_) => {
                memory.rejected = None;
                false
            }
            None => false,
        }
    }

    fn fresh(&self, set: &TokenSet, now: u64) -> bool {
        now + SKEW_SECS < set.expires_at && !self.rejected(set)
    }

    fn usable(&self, set: &TokenSet, now: u64) -> bool {
        now < set.expires_at && !self.rejected(set)
    }

    fn read(&self) -> Result<Option<TokenSet>, CredentialError> {
        let set = self.store.read().map_err(store_error)?;
        if set.is_none() && self.config.client_secret_file.is_none() {
            return Err(CredentialError::SignedOut);
        }
        Ok(set)
    }

    /// Rejects the current token without the automatic limits.
    pub fn force_refresh(&self) -> Result<Secret, CredentialError> {
        let rejected = self.read()?.map(|set| digest(&set.access_token));
        self.memory().rejected = rejected;
        self.credential()
    }

    fn refresh_locked(&self) -> Result<Secret, CredentialError> {
        let _guard = self.refresh.lock().unwrap_or_else(|e| e.into_inner());
        let lock = self
            .store
            .lock(self.config.lock_wait())
            .map_err(store_error)?;
        let set = self.read()?;
        let now = self.clock.now();
        let set = match set {
            Some(current) if self.fresh(&current, now) => return Ok(current.access_token),
            stale => stale,
        };
        if self.memory().backoff_until.is_some_and(|until| now < until) {
            return self.fallback(set, now);
        }
        let forced = set.as_ref().is_some_and(|old| self.rejected(old));
        let outcome = if let Some(path) = &self.config.client_secret_file {
            let secret = OwnerOnlyFile::new(path.clone()).credential()?;
            self.exchange(&secret, now)
        } else if let Some(token) = set.as_ref().and_then(|old| old.refresh_token.as_ref()) {
            self.send_refresh(token, now)
        } else {
            return self
                .fallback(set, now)
                .map_err(|_| CredentialError::SignedOut);
        };
        self.settle(&lock, set, outcome, forced, now)
    }

    fn exchange(&self, secret: &Secret, now: u64) -> Result<TokenSet, Failure> {
        let scope = self.config.scope();
        let fields = [
            ("grant_type", "client_credentials"),
            (
                "client_secret",
                std::str::from_utf8(secret.expose()).expect("visible ASCII"),
            ),
            ("scope", scope.as_str()),
        ];
        let reply = block_on(post_form(
            &self.config,
            &self.config.endpoints.token,
            &fields,
        ))?;
        if reply.status == 429 {
            let delay = reply.retry_after.unwrap_or_default().max(BACKOFF_SECS);
            self.memory().backoff_until = Some(self.clock.now().saturating_add(delay));
        }
        token_outcome(Ok(reply), now)
    }

    fn send_refresh(&self, refresh_token: &Secret, now: u64) -> Result<TokenSet, Failure> {
        let token = String::from_utf8_lossy(refresh_token.expose()).into_owned();
        let token = zeroize::Zeroizing::new(token);
        let fields = [
            ("grant_type", "refresh_token"),
            ("refresh_token", token.as_str()),
            ("client_id", self.config.client_id.as_str()),
        ];
        let url = &self.config.endpoints.token;
        token_outcome(block_on(post_form(&self.config, url, &fields)), now)
    }

    fn fallback(&self, set: Option<TokenSet>, now: u64) -> Result<Secret, CredentialError> {
        if let Some(set) = set.filter(|old| self.usable(old, now)) {
            Ok(set.access_token)
        } else {
            Err(CredentialError::RefreshUnavailable)
        }
    }

    fn save(
        &self,
        lock: &Lock,
        new: TokenSet,
        forced: bool,
        now: u64,
    ) -> Result<Secret, CredentialError> {
        self.store
            .write(lock, &new)
            .map_err(|_| CredentialError::RefreshUnavailable)?;
        let mut memory = self.memory();
        memory.rejected = None;
        if forced {
            memory.forced_at = Some(now);
        }
        Ok(new.access_token)
    }

    fn settle(
        &self,
        lock: &Lock,
        old: Option<TokenSet>,
        outcome: Result<TokenSet, Failure>,
        forced: bool,
        now: u64,
    ) -> Result<Secret, CredentialError> {
        match outcome {
            Ok(mut new) => {
                if self.config.client_secret_file.is_some() {
                    new.refresh_token = None;
                } else if new.refresh_token.is_none() {
                    new.refresh_token = old.and_then(|set| set.refresh_token);
                }
                self.save(lock, new, forced, now)
            }
            Err(Failure::OAuth(OAuthCode::InvalidGrant))
                if self.config.client_secret_file.is_none() =>
            {
                let _ = self.store.delete(lock);
                Err(CredentialError::SignedOut)
            }
            Err(failure) if failure.is_transient() => {
                let failed_at = self.clock.now();
                let mut memory = self.memory();
                memory.backoff_until = Some(
                    memory
                        .backoff_until
                        .unwrap_or_default()
                        .max(failed_at.saturating_add(BACKOFF_SECS)),
                );
                drop(memory);
                self.fallback(old, failed_at)
            }
            Err(failure) => {
                if self.config.client_secret_file.is_some() {
                    eprintln!("ERROR stockhouse-auth: client_credentials: {failure}");
                }
                Err(CredentialError::RefreshRejected)
            }
        }
    }
}

impl ServerCredential {
    fn invalidation_guarded(&self, obtained_at: u64) -> bool {
        if self.config.test_only_bypass_invalidation_guard {
            return false;
        }
        let now = self.clock.now();
        let recently_forced = self
            .memory()
            .forced_at
            .is_some_and(|at| now < at + INVALIDATE_GUARD_SECS);
        let young = now < obtained_at + INVALIDATE_GUARD_SECS;
        young || recently_forced
    }

    /// Waits for any refresh in progress (it holds the lock) and reports
    /// whether it replaced the rejected token: a server may stop accepting
    /// the old token before the refreshing process has stored the new one.
    fn replaced_after_lock(&self, rejected: &Secret) -> bool {
        let Ok(_lock) = self.store.lock(self.config.lock_wait()) else {
            return false;
        };
        self.read()
            .is_ok_and(|set| set.is_some_and(|set| set.access_token.expose() != rejected.expose()))
    }
}

impl CredentialSource for ServerCredential {
    fn credential(&self) -> Result<Secret, CredentialError> {
        if let Some(set) = self.read()?.filter(|set| self.fresh(set, self.clock.now())) {
            return Ok(set.access_token);
        }
        self.refresh_locked()
    }

    fn invalidate(&self, rejected: &Secret) -> bool {
        let Ok(Some(set)) = self.read() else {
            return false;
        };
        if set.access_token.expose() != rejected.expose() {
            // Another process already replaced it; retrying uses the new one.
            return true;
        }
        if (set.refresh_token.is_none() && self.config.client_secret_file.is_none())
            || self.invalidation_guarded(set.obtained_at)
        {
            return self.replaced_after_lock(rejected);
        }
        self.memory().rejected = Some(digest(rejected));
        true
    }
}
