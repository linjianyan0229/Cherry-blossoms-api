//! Provider-scoped static API key scheduling. Client history and response cursors
//! remain owned by the client; only the outbound credential is selected here.

use super::super::rate_limit::retry_after_duration;
use super::*;
use crate::provider::{ApiKeyCandidate, ApiKeyPool, ApiKeySchedulingStrategy};
use crate::services::api_key_pool::QuotaSelection;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_SESSIONS: usize = 8192;
const MAX_POOLS: usize = 512;
const IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) type PoolKey = (String, String);
type SessionKey = (String, String, Option<String>);
type RestKey = (PoolKey, String, Option<String>);

const DEFAULT_RATE_LIMIT_REST: Duration = Duration::from_secs(60);
const MAX_RATE_LIMIT_REST: Duration = Duration::from_secs(30 * 60);
const AUTH_FAILURE_REST: Duration = Duration::from_secs(30 * 60);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// Retain the exact credential, not just its index, for retries of one client
/// request. A later request or a concurrent configuration edit cannot change it.
#[derive(Clone)]
pub(super) struct SelectedKey {
    pub(super) id: String,
    pub(super) api_key: String,
    pub(super) name: Option<String>,
    pub(super) rotation_scope: String,
}

#[derive(Default)]
pub(super) struct ApiKeyPoolSteps {
    selections: HashMap<PoolKey, SelectedKey>,
    unbound_auxiliary: HashSet<PoolKey>,
    attempted: HashMap<PoolKey, HashSet<String>>,
}

#[derive(Clone)]
pub(super) struct FailureContext {
    pool_key: PoolKey,
    revision: [u8; 32],
    key_id: String,
    model: Option<String>,
}

struct PoolState {
    revision: [u8; 32],
    next_session: usize,
    /// Indexed by the candidate order in this revision. Only eligible keys
    /// accrue credit, so a recovering key does not take a burst of requests.
    credits: Vec<i64>,
    touched: Instant,
}

impl PoolState {
    fn weighted(&mut self, eligible: &[usize], candidates: &[ApiKeyCandidate]) -> usize {
        self.credits.resize(candidates.len(), 0);
        let mut total = 0;
        let mut best = eligible[0];
        for &i in eligible {
            let weight = i64::from(candidates[i].weight_tenths);
            total += weight;
            self.credits[i] += weight;
            if self.credits[i] > self.credits[best] {
                best = i;
            }
        }
        self.credits[best] -= total;
        best
    }
}

struct SessionState {
    key_id: String,
    steps: u32,
    touched: Instant,
}

#[derive(Clone, Copy)]
struct KeyRest {
    until: Instant,
    failures: u32,
    last_failure: Instant,
}

#[derive(Default)]
struct KeyStore {
    pools: HashMap<PoolKey, PoolState>,
    sessions: HashMap<SessionKey, SessionState>,
    rests: HashMap<RestKey, KeyRest>,
}

fn store() -> &'static Mutex<KeyStore> {
    static STORE: OnceLock<Mutex<KeyStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(KeyStore::default()))
}

fn append_hash_field(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

fn revision(pool: &ApiKeyPool, candidates: &[ApiKeyCandidate]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update([pool.strategy as u8, u8::from(pool.quota_priority)]);
    for candidate in candidates {
        append_hash_field(&mut hash, candidate.id.as_bytes());
        append_hash_field(&mut hash, candidate.api_key.as_bytes());
        hash.update(candidate.steps.to_le_bytes());
        hash.update(candidate.weight_tenths.to_le_bytes());
    }
    hash.finalize().into()
}

fn selected(candidate: &ApiKeyCandidate) -> SelectedKey {
    let mut hash = Sha256::new();
    append_hash_field(&mut hash, candidate.id.as_bytes());
    append_hash_field(&mut hash, candidate.api_key.as_bytes());
    SelectedKey {
        id: candidate.id.clone(),
        api_key: candidate.api_key.clone(),
        name: candidate
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        rotation_scope: format!("api-key:{:x}", hash.finalize()),
    }
}

pub(super) fn failure_context(
    app_type: &AppType,
    provider: &Provider,
    primary_key: &str,
    selection: &SelectedKey,
    model: Option<&str>,
) -> Option<FailureContext> {
    let pool = provider.meta.as_ref()?.api_key_pool.as_ref()?;
    let candidates = pool.candidates(primary_key);
    Some(FailureContext {
        pool_key: (app_type.as_str().to_owned(), provider.id.clone()),
        revision: revision(pool, &candidates),
        key_id: selection.id.clone(),
        model: model.map(str::to_owned).filter(|model| !model.is_empty()),
    })
}

fn note_failure(context: &FailureContext, status: u16, retry_after: Option<&str>) {
    let scope = match status {
        401 | 402 => None,
        403 | 429 => context.model.clone(),
        _ => return,
    };
    let pool_key = context.pool_key.clone();
    let now = Instant::now();
    let wall_now = chrono::Utc::now();
    let mut store = store().lock().unwrap_or_else(|error| error.into_inner());
    if store
        .pools
        .get(&pool_key)
        .is_none_or(|pool| pool.revision != context.revision)
    {
        return;
    }
    let key = (pool_key, context.key_id.clone(), scope);
    let previous = store.rests.get(&key).copied();
    let failures = previous
        .filter(|rest| now.duration_since(rest.last_failure) < Duration::from_secs(30 * 60))
        .map_or(1, |rest| rest.failures.saturating_add(1));
    let cooldown = match status {
        429 => DEFAULT_RATE_LIMIT_REST
            .saturating_mul(1_u32 << failures.saturating_sub(1).min(5))
            .min(MAX_RATE_LIMIT_REST),
        _ => AUTH_FAILURE_REST,
    };
    let cooldown = retry_after_duration(retry_after, wall_now).map_or(cooldown, |upstream| {
        upstream.max(cooldown).min(MAX_RETRY_AFTER)
    });
    store.rests.insert(
        key,
        KeyRest {
            until: now + cooldown,
            failures,
            last_failure: now,
        },
    );
}

fn note_success(context: &FailureContext) {
    let mut store = store().lock().unwrap_or_else(|error| error.into_inner());
    if store
        .pools
        .get(&context.pool_key)
        .is_none_or(|pool| pool.revision != context.revision)
    {
        return;
    }
    store.rests.retain(|(pool_key, key_id, model), _| {
        pool_key != &context.pool_key
            || key_id != &context.key_id
            || model
                .as_deref()
                .is_some_and(|model| Some(model) != context.model.as_deref())
    });
}

impl ApiKeyPoolSteps {
    pub(super) fn take_selection(&mut self, pool_key: &PoolKey) -> Option<SelectedKey> {
        self.selections.remove(pool_key)
    }

    pub(super) fn restore_selection(&mut self, pool_key: PoolKey, selection: SelectedKey) {
        self.selections.insert(pool_key, selection);
    }

    pub(super) fn has_selection(&self, pool_key: &PoolKey) -> bool {
        self.selections.contains_key(pool_key)
    }

    pub(super) fn attempted_count(&self, pool_key: &PoolKey) -> usize {
        self.attempted.get(pool_key).map_or(0, HashSet::len)
    }

    fn was_attempted(&self, pool_key: &PoolKey) -> HashSet<String> {
        self.attempted.get(pool_key).cloned().unwrap_or_default()
    }

    fn record_attempt(&mut self, pool_key: PoolKey, key_id: String) {
        self.attempted.entry(pool_key).or_default().insert(key_id);
    }
}

pub(super) fn observe_upstream_failure(
    context: &FailureContext,
    status: u16,
    retry_after: Option<&str>,
) {
    note_failure(context, status, retry_after);
}

pub(super) fn observe_upstream_success(context: &FailureContext) {
    note_success(context);
}

pub(super) fn should_retry_on_next_key(error: &ProxyError) -> bool {
    matches!(
        error,
        ProxyError::UpstreamError {
            status: 401 | 402 | 403 | 429,
            ..
        }
    )
}

impl KeyStore {
    /// Auxiliary requests may reuse a live conversation binding, but must not
    /// reserve a step, create a binding, refresh its lifetime or consult quota.
    fn bound_key(
        &self,
        pool_key: &PoolKey,
        client_identity: Option<&str>,
        pool: &ApiKeyPool,
        candidates: &[ApiKeyCandidate],
    ) -> Option<SelectedKey> {
        self.bound_key_at(pool_key, client_identity, pool, candidates, Instant::now())
    }

    fn bound_key_at(
        &self,
        pool_key: &PoolKey,
        client_identity: Option<&str>,
        pool: &ApiKeyPool,
        candidates: &[ApiKeyCandidate],
        now: Instant,
    ) -> Option<SelectedKey> {
        let identity = client_identity.map(str::trim).filter(|id| !id.is_empty())?;
        let pool_state = self.pools.get(pool_key)?;
        if pool_state.revision != revision(pool, candidates)
            || now.duration_since(pool_state.touched) >= IDLE_TTL
        {
            return None;
        }
        let session_key = (
            pool_key.0.clone(),
            pool_key.1.clone(),
            Some(identity.to_owned()),
        );
        let session = self.sessions.get(&session_key)?;
        if now.duration_since(session.touched) >= IDLE_TTL {
            return None;
        }
        candidates
            .iter()
            .find(|candidate| candidate.id == session.key_id)
            .map(selected)
    }

    fn forget(&mut self, pool_key: &PoolKey) {
        self.pools.remove(pool_key);
        self.sessions
            .retain(|key, _| (&key.0, &key.1) != (&pool_key.0, &pool_key.1));
        self.rests.retain(|(key, _, _), _| key != pool_key);
    }

    fn prepare_pool(&mut self, pool_key: &PoolKey, revision: [u8; 32], now: Instant) {
        if self.pools.get(pool_key).is_some_and(|state| {
            state.revision != revision || now.duration_since(state.touched) >= IDLE_TTL
        }) {
            self.forget(pool_key);
        }
        if self.pools.len() >= MAX_POOLS && !self.pools.contains_key(pool_key) {
            if let Some(oldest) = self
                .pools
                .iter()
                .min_by_key(|(_, state)| state.touched)
                .map(|(key, _)| key.clone())
            {
                self.forget(&oldest);
            }
        }
        self.pools
            .entry(pool_key.clone())
            .or_insert(PoolState {
                revision,
                next_session: 0,
                credits: Vec::new(),
                touched: now,
            })
            .touched = now;
    }

    fn make_session_room(&mut self, session_key: &SessionKey, now: Instant) {
        if self.sessions.len() < MAX_SESSIONS || self.sessions.contains_key(session_key) {
            return;
        }
        self.sessions
            .retain(|_, state| now.duration_since(state.touched) < IDLE_TTL);
        if self.sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, state)| state.touched)
                .map(|(key, _)| key.clone())
            {
                self.sessions.remove(&oldest);
            }
        }
    }

    /// One reservation is one model dispatch, including failed or canceled
    /// requests. Selection and increment happen under the same mutex.
    #[cfg(test)]
    fn reserve(
        &mut self,
        pool_key: PoolKey,
        client_identity: Option<&str>,
        pool: &ApiKeyPool,
        candidates: &[ApiKeyCandidate],
        quota: &QuotaSelection,
    ) -> Result<SelectedKey, ProxyError> {
        self.reserve_for_replicas(pool_key, client_identity, pool, candidates, quota, 1)
    }

    /// Keep a batch on one key, even when it crosses that key's step limit.
    /// The next client request observes the full batch before choosing its key.
    #[cfg(test)]
    fn reserve_for_replicas(
        &mut self,
        pool_key: PoolKey,
        client_identity: Option<&str>,
        pool: &ApiKeyPool,
        candidates: &[ApiKeyCandidate],
        quota: &QuotaSelection,
        replica_count: u32,
    ) -> Result<SelectedKey, ProxyError> {
        self.reserve_for_replicas_excluding(
            pool_key,
            client_identity,
            pool,
            candidates,
            quota,
            replica_count,
            None,
            &HashSet::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn reserve_for_replicas_excluding(
        &mut self,
        pool_key: PoolKey,
        client_identity: Option<&str>,
        pool: &ApiKeyPool,
        candidates: &[ApiKeyCandidate],
        quota: &QuotaSelection,
        replica_count: u32,
        model: Option<&str>,
        attempted: &HashSet<String>,
    ) -> Result<SelectedKey, ProxyError> {
        let replica_count = replica_count.clamp(1, crate::provider::MAX_REQUEST_CONCURRENCY);
        let now = Instant::now();
        self.prepare_pool(&pool_key, revision(pool, candidates), now);
        self.rests.retain(|_, rest| {
            now < rest.until || now.duration_since(rest.last_failure) < Duration::from_secs(30 * 60)
        });
        let unavailable: HashSet<&str> = quota.unavailable.iter().map(String::as_str).collect();
        let available: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                !unavailable.contains(candidate.id.as_str()) && !attempted.contains(&candidate.id)
            })
            .map(|(index, _)| index)
            .collect();
        if available.is_empty() {
            return Err(ProxyError::AuthError(
                "All configured API keys are exhausted or invalid; refresh their quota or update the provider keys".into(),
            ));
        }
        let rest_until_by_id: HashMap<String, Instant> = candidates
            .iter()
            .filter_map(|candidate| {
                let shared = self
                    .rests
                    .get(&(pool_key.clone(), candidate.id.clone(), None))
                    .map(|rest| rest.until);
                let model_rest = model.and_then(|model| {
                    self.rests
                        .get(&(
                            pool_key.clone(),
                            candidate.id.clone(),
                            Some(model.to_owned()),
                        ))
                        .map(|rest| rest.until)
                });
                shared
                    .into_iter()
                    .chain(model_rest)
                    .max()
                    .map(|until| (candidate.id.clone(), until))
            })
            .collect();
        let rest_until = |candidate: &ApiKeyCandidate| rest_until_by_id.get(&candidate.id).copied();
        let ready: Vec<usize> = available
            .iter()
            .copied()
            .filter(|index| rest_until(&candidates[*index]).is_none_or(|until| now >= until))
            .collect();
        let eligible = if !ready.is_empty() {
            let preferred: HashSet<&str> = quota.preferred.iter().map(String::as_str).collect();
            let preferred_ready: Vec<usize> = ready
                .iter()
                .copied()
                .filter(|index| preferred.contains(candidates[*index].id.as_str()))
                .collect();
            if preferred_ready.is_empty() {
                ready
            } else {
                preferred_ready
            }
        } else {
            // When every key is resting, recover as soon as possible regardless of quota rank.
            vec![*available
                .iter()
                .min_by_key(|index| rest_until(&candidates[**index]).unwrap_or(now))
                .expect("at least one API key is eligible")]
        };
        let choose = |start: usize| {
            (0..candidates.len())
                .map(|offset| (start + offset) % candidates.len())
                .find(|index| eligible.contains(index))
                .expect("at least one API key is eligible")
        };

        let identity = client_identity
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
            .map(str::to_owned);
        let session_key = (pool_key.0.clone(), pool_key.1.clone(), identity.clone());

        // One decision per dispatched batch. Keep the most recent binding
        // for auxiliary calls only, never for the next weighted decision.
        if matches!(
            pool.strategy,
            ApiKeySchedulingStrategy::Weighted | ApiKeySchedulingStrategy::Ordered
        ) {
            let index = if pool.strategy == ApiKeySchedulingStrategy::Weighted {
                self.pools
                    .get_mut(&pool_key)
                    .expect("pool is prepared")
                    .weighted(&eligible, candidates)
            } else {
                eligible[0]
            };
            if identity.is_some() {
                self.make_session_room(&session_key, now);
                self.sessions.insert(
                    session_key,
                    SessionState {
                        key_id: candidates[index].id.clone(),
                        steps: replica_count,
                        touched: now,
                    },
                );
            }
            return Ok(selected(&candidates[index]));
        }

        // Without a stable client identity, session binding degrades to one
        // new binding per request. Step scheduling uses a provider-wide cycle.
        if identity.is_none() && pool.strategy == ApiKeySchedulingStrategy::Session {
            let state = self.pools.get_mut(&pool_key).expect("pool is prepared");
            let index = choose(state.next_session);
            state.next_session = (index + 1) % candidates.len();
            return Ok(selected(&candidates[index]));
        }

        let existing = self
            .sessions
            .get(&session_key)
            .filter(|state| now.duration_since(state.touched) < IDLE_TTL);
        let current_index = existing.and_then(|state| {
            candidates
                .iter()
                .position(|candidate| candidate.id == state.key_id)
        });
        if let (Some(state), Some(index)) = (existing, current_index) {
            let candidate = &candidates[index];
            if !unavailable.contains(candidate.id.as_str())
                && !attempted.contains(&candidate.id)
                && rest_until(candidate).is_none_or(|until| now >= until)
                && (pool.strategy == ApiKeySchedulingStrategy::Session
                    || state.steps < candidate.steps)
            {
                let state = self
                    .sessions
                    .get_mut(&session_key)
                    .expect("existing session");
                state.steps = state.steps.saturating_add(replica_count);
                state.touched = now;
                return Ok(selected(candidate));
            }
        }

        let start = match current_index {
            Some(index) => (index + 1) % candidates.len(),
            None if pool.strategy == ApiKeySchedulingStrategy::Session => {
                self.pools
                    .get(&pool_key)
                    .expect("pool is prepared")
                    .next_session
            }
            None => 0,
        };
        let index = choose(start);
        if pool.strategy == ApiKeySchedulingStrategy::Session {
            self.pools
                .get_mut(&pool_key)
                .expect("pool is prepared")
                .next_session = (index + 1) % candidates.len();
        }
        self.make_session_room(&session_key, now);
        self.sessions.insert(
            session_key,
            SessionState {
                key_id: candidates[index].id.clone(),
                steps: replica_count,
                touched: now,
            },
        );
        Ok(selected(&candidates[index]))
    }
}

pub(super) fn pool_auth_eligible(
    auth: &AuthInfo,
    provider: &Provider,
    official_auth_passthrough: bool,
) -> bool {
    auth.is_static_api_key()
        && !official_auth_passthrough
        && !provider.has_official_category()
        && !provider.uses_managed_account_auth()
        && !provider
            .meta
            .as_ref()
            .and_then(|meta| meta.auth_binding.as_ref())
            .is_some_and(|binding| {
                matches!(
                    binding.source,
                    crate::provider::AuthBindingSource::ManagedAccount
                )
            })
}

pub(super) fn retry_candidate_count(
    provider: &Provider,
    auth: &AuthInfo,
    official_auth_passthrough: bool,
) -> usize {
    if !pool_auth_eligible(auth, provider, official_auth_passthrough) {
        return 1;
    }
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_key_pool.as_ref())
        .filter(|pool| pool.enabled)
        .map(|pool| pool.candidates(&auth.api_key).len())
        .unwrap_or(1)
        .max(1)
}

impl RequestForwarder {
    pub(super) fn count_selected_key_retry(
        &self,
        app_type: &AppType,
        provider: &Provider,
        client_identity: Option<&str>,
        selection: &SelectedKey,
        replica_count: u32,
    ) {
        let identity = client_identity
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
            .map(str::to_owned);
        let key = (app_type.as_str().to_owned(), provider.id.clone(), identity);
        let mut store = store().lock().unwrap_or_else(|error| error.into_inner());
        // A concurrent client request may already have advanced the binding.
        // A late retry must never overwrite or charge that newer credential.
        if let Some(state) = store
            .sessions
            .get_mut(&key)
            .filter(|state| state.key_id == selection.id)
        {
            state.steps = state.steps.saturating_add(replica_count);
            state.touched = Instant::now();
        }
    }

    pub(super) fn reuse_api_key_pool_binding(
        &self,
        app_type: &AppType,
        provider: &Provider,
        client_identity: Option<&str>,
        request_steps: &mut ApiKeyPoolSteps,
        auth: &mut AuthInfo,
        official_auth_passthrough: bool,
    ) -> Option<SelectedKey> {
        if !pool_auth_eligible(auth, provider, official_auth_passthrough) {
            return None;
        }
        let pool = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.api_key_pool.as_ref())
            .filter(|pool| pool.enabled)?;
        let pool_key = (app_type.as_str().to_owned(), provider.id.clone());
        if let Some(selection) = request_steps.selections.get(&pool_key) {
            auth.api_key.clone_from(&selection.api_key);
            return Some(selection.clone());
        }
        if request_steps.unbound_auxiliary.contains(&pool_key) {
            return None;
        }
        let candidates = pool.candidates(&auth.api_key);
        let selection = store()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .bound_key(&pool_key, client_identity, pool, &candidates);
        if let Some(selection) = selection {
            auth.api_key.clone_from(&selection.api_key);
            request_steps.selections.insert(pool_key, selection.clone());
            Some(selection)
        } else {
            // A late internal retry must keep the original default credential
            // even if another model request creates a binding in the meantime.
            request_steps.unbound_auxiliary.insert(pool_key);
            None
        }
    }

    #[cfg(test)]
    pub(super) async fn select_api_key_pool(
        &self,
        app_type: &AppType,
        provider: &Provider,
        client_identity: Option<&str>,
        request_steps: &mut ApiKeyPoolSteps,
        auth: &mut AuthInfo,
        official_auth_passthrough: bool,
    ) -> Result<Option<SelectedKey>, ProxyError> {
        self.select_api_key_pool_for_replicas(
            app_type,
            provider,
            client_identity,
            request_steps,
            auth,
            official_auth_passthrough,
            1,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn select_api_key_pool_for_replicas(
        &self,
        app_type: &AppType,
        provider: &Provider,
        client_identity: Option<&str>,
        request_steps: &mut ApiKeyPoolSteps,
        auth: &mut AuthInfo,
        official_auth_passthrough: bool,
        replica_count: u32,
        model: Option<&str>,
    ) -> Result<Option<SelectedKey>, ProxyError> {
        if !pool_auth_eligible(auth, provider, official_auth_passthrough) {
            return Ok(None);
        }
        let pool_key = (app_type.as_str().to_string(), provider.id.clone());
        let Some(pool) = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.api_key_pool.as_ref())
            .filter(|pool| pool.enabled)
        else {
            store()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .forget(&pool_key);
            return Ok(None);
        };
        if let Some(selection) = request_steps.selections.get(&pool_key) {
            auth.api_key.clone_from(&selection.api_key);
            return Ok(Some(selection.clone()));
        }
        let candidates = pool.candidates(&auth.api_key);
        let attempted = request_steps.was_attempted(&pool_key);
        let quota = if pool.quota_priority {
            crate::services::api_key_pool::quota_selection(app_type, provider, &candidates).await
        } else {
            QuotaSelection::default()
        };
        let selection = store()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .reserve_for_replicas_excluding(
                pool_key.clone(),
                client_identity,
                pool,
                &candidates,
                &quota,
                replica_count,
                model,
                &attempted,
            )?;
        auth.api_key.clone_from(&selection.api_key);
        request_steps.record_attempt(pool_key.clone(), selection.id.clone());
        request_steps.selections.insert(pool_key, selection.clone());
        log::debug!(
            "[ApiKeyPool] {} provider={} key={}",
            app_type.as_str(),
            provider.id,
            selection.id
        );
        Ok(Some(selection))
    }
}

fn replacement_credential_value(value: &str, previous: &str, selected: &str) -> Option<String> {
    if value == previous {
        return Some(selected.to_owned());
    }
    let (scheme, credential) = value.split_once(' ')?;
    (matches!(
        scheme.to_ascii_lowercase().as_str(),
        "bearer" | "token" | "apikey"
    ) && credential.trim() == previous)
        .then(|| format!("{scheme} {selected}"))
}

fn encoded_path_segment(value: &str) -> String {
    let mut url = url::Url::parse("https://credential.invalid/").unwrap();
    url.path_segments_mut().unwrap().pop_if_empty().push(value);
    url.path_segments().unwrap().next_back().unwrap().to_owned()
}

fn decoded_path_segment(value: &str) -> String {
    // Form decoding also decodes percent escapes. Protect literal path `+`
    // and `&` first so they are not interpreted as form syntax.
    let form = format!("value={}", value.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(form.as_bytes())
        .next()
        .unwrap()
        .1
        .into_owned()
}

fn credential_query_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "key"
            | "api_key"
            | "apikey"
            | "api-key"
            | "access_token"
            | "token"
            | "authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "subscription-key"
    )
}

/// Some gateways put the saved credential in a URL path/query in addition to
/// the auth header. Match complete path segments, recognized credential query
/// fields or userinfo values; never rewrite model names, tenants or the host.
/// Do not canonicalize URLs that need no change.
pub(super) fn replace_url_credential(url: &str, previous: &str, selected: &str) -> String {
    if previous.is_empty() || previous == selected {
        return url.to_owned();
    }
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    let mut changed = false;
    let path = parsed.path().to_owned();
    let encoded_selected = encoded_path_segment(selected);
    let next_path = path
        .split('/')
        .map(|segment| {
            if segment == previous
                || (segment.contains('%') && decoded_path_segment(segment) == previous)
            {
                encoded_selected.as_str()
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    if next_path != path {
        parsed.set_path(&next_path);
        changed = true;
    }
    let mut query_changed = false;
    let pairs: Vec<_> = parsed
        .query_pairs()
        .map(|(name, value)| {
            let replacement = credential_query_name(&name)
                .then(|| replacement_credential_value(&value, previous, selected))
                .flatten();
            query_changed |= replacement.is_some();
            let next = replacement.unwrap_or_else(|| value.into_owned());
            (name.into_owned(), next)
        })
        .collect();
    changed |= query_changed;
    if query_changed {
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    if let Some(password) = parsed.password().map(str::to_owned) {
        if decoded_path_segment(&password) == previous {
            let _ = parsed.set_password(Some(selected));
            changed = true;
        }
    }
    if decoded_path_segment(parsed.username()) == previous {
        let _ = parsed.set_username(selected);
        changed = true;
    }
    if changed {
        parsed.into()
    } else {
        url.to_owned()
    }
}

/// Custom vendor auth headers may be configured through request overrides.
/// Match a complete credential or a supported auth scheme so short keys cannot
/// alter an unrelated tenant name or other business header.
pub(crate) fn replace_override_credentials(
    headers: &mut http::HeaderMap,
    overrides: Option<&LocalProxyRequestOverrides>,
    previous: &str,
    selected: &str,
) {
    if previous.is_empty() || previous == selected {
        return;
    }
    let Some(overrides) = overrides else {
        return;
    };
    for raw_name in overrides.headers.keys() {
        let Ok(name) = http::HeaderName::from_bytes(raw_name.trim().as_bytes()) else {
            continue;
        };
        if is_protected_local_proxy_override_header(&name) {
            continue;
        }
        if let Some(value) = headers.get(&name).and_then(|value| value.to_str().ok()) {
            if let Some(value) = replacement_credential_value(value, previous, selected) {
                if let Ok(replacement) = http::HeaderValue::from_str(&value) {
                    headers.insert(name, replacement);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selected_key_remark_is_a_trimmed_snapshot_without_id_fallback() {
        let mut candidate = ApiKeyCandidate {
            id: "private-internal-id".into(),
            api_key: "private-secret".into(),
            steps: 1,
            weight_tenths: 10,
            name: Some("  Display remark  ".into()),
        };
        let selection = selected(&candidate);
        candidate.name = Some("Changed later".into());
        assert_eq!(selection.name.as_deref(), Some("Display remark"));
        for name in [None, Some(" \t ".into())] {
            candidate.name = name;
            assert_eq!(selected(&candidate).name, None);
        }
    }

    fn pool(strategy: &str) -> ApiKeyPool {
        serde_json::from_value(json!({
            "enabled": true,
            "strategy": strategy,
            "primarySteps": 1,
            "keys": [{"id": "secondary", "apiKey": "secondary-key", "steps": 2}]
        }))
        .unwrap()
    }

    fn key(provider: &str) -> PoolKey {
        ("codex".into(), provider.into())
    }

    fn reserve(
        store: &mut KeyStore,
        provider: &str,
        identity: Option<&str>,
        pool: &ApiKeyPool,
        quota: &QuotaSelection,
    ) -> String {
        store
            .reserve(
                key(provider),
                identity,
                pool,
                &pool.candidates("primary-key"),
                quota,
            )
            .unwrap()
            .id
    }

    #[test]
    fn weighted_is_smooth_across_sessions_and_skips_excluded_keys() {
        let mut store = KeyStore::default();
        let mut pool = pool("weighted");
        pool.primary_weight_tenths = Some(5);
        pool.keys[0].steps = std::num::NonZeroU32::new(7).unwrap();
        let quota = QuotaSelection::default();
        let order = (0..6)
            .map(|i| {
                reserve(
                    &mut store,
                    "p",
                    Some(if i % 2 == 0 { "a" } else { "b" }),
                    &pool,
                    &quota,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                "secondary",
                "primary",
                "secondary",
                "secondary",
                "primary",
                "secondary"
            ]
        );
        let candidates = pool.candidates("primary-key");
        let attempted = HashSet::from(["secondary".to_owned()]);
        for _ in 0..10 {
            let next = store
                .reserve_for_replicas_excluding(
                    key("p"),
                    Some("a"),
                    &pool,
                    &candidates,
                    &quota,
                    3,
                    Some("img"),
                    &attempted,
                )
                .unwrap();
            assert_eq!(next.id, "primary");
        }
        assert_eq!(reserve(&mut store, "p", None, &pool, &quota), "secondary");
        assert_eq!(reserve(&mut store, "p", None, &pool, &quota), "primary");
        pool.primary_weight_tenths = Some(30);
        let counts = (0..400)
            .filter(|_| reserve(&mut store, "p", None, &pool, &quota) == "primary")
            .count();
        assert_eq!(counts, 300);
        for invalid in [0, 10_001] {
            pool.keys[0].weight_tenths = Some(invalid);
            assert!(pool.validate("primary-key").is_err());
        }
    }

    #[test]
    fn ordered_recovers_the_first_key_and_respects_quota() {
        let mut store = KeyStore::default();
        let pool = pool("ordered");
        let mut quota = QuotaSelection::default();
        quota.unavailable.push("primary".into());
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "secondary"
        );
        quota.unavailable.clear();
        for _ in 0..3 {
            assert_eq!(
                reserve(&mut store, "p", Some("a"), &pool, &quota),
                "primary"
            );
        }
    }

    #[test]
    fn new_sessions_bind_round_robin_and_keep_their_key() {
        let mut store = KeyStore::default();
        let pool = pool("session");
        let quota = QuotaSelection::default();
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "primary"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("b"), &pool, &quota),
            "secondary"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("c"), &pool, &quota),
            "primary"
        );
        for _ in 0..5 {
            assert_eq!(
                reserve(&mut store, "p", Some("b"), &pool, &quota),
                "secondary"
            );
        }
        assert_eq!(
            reserve(&mut store, "other", Some("b"), &pool, &quota),
            "primary"
        );
    }

    #[test]
    fn concurrent_batch_counts_all_copies_on_one_key_and_rotates_the_next_request() {
        let mut store = KeyStore::default();
        let mut pool = pool("roundRobin");
        pool.primary_steps = std::num::NonZeroU32::new(3).unwrap();
        let candidates = pool.candidates("primary-key");
        let quota = QuotaSelection::default();
        let first = store
            .reserve_for_replicas(key("p"), Some("a"), &pool, &candidates, &quota, 10)
            .unwrap();
        assert_eq!(first.id, "primary");
        let session_key = ("codex".to_string(), "p".to_string(), Some("a".to_string()));
        assert_eq!(store.sessions[&session_key].steps, 10);
        assert_eq!(
            store
                .bound_key(&key("p"), Some("a"), &pool, &candidates)
                .unwrap()
                .id,
            "primary"
        );
        assert_eq!(store.sessions[&session_key].steps, 10);
        let next = store
            .reserve_for_replicas(key("p"), Some("a"), &pool, &candidates, &quota, 4)
            .unwrap();
        assert_eq!(next.id, "secondary");
        assert_eq!(store.sessions[&session_key].steps, 4);
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "primary"
        );
    }

    #[test]
    fn concurrent_batch_reservation_is_atomic_between_client_requests() {
        let mut pool = pool("roundRobin");
        pool.primary_steps = std::num::NonZeroU32::new(10).unwrap();
        pool.keys[0].steps = std::num::NonZeroU32::new(10).unwrap();
        let store = Arc::new(Mutex::new(KeyStore::default()));
        let barrier = Arc::new(std::sync::Barrier::new(20));
        let workers: Vec<_> = (0..20)
            .map(|_| {
                let pool = pool.clone();
                let store = store.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .lock()
                        .unwrap()
                        .reserve_for_replicas(
                            key("p"),
                            Some("a"),
                            &pool,
                            &pool.candidates("primary-key"),
                            &QuotaSelection::default(),
                            7,
                        )
                        .unwrap()
                        .id
                })
            })
            .collect();
        let mut counts = HashMap::new();
        for worker in workers {
            *counts.entry(worker.join().unwrap()).or_insert(0) += 1;
        }
        assert_eq!(counts["primary"], 10);
        assert_eq!(counts["secondary"], 10);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .sessions
                .values()
                .next()
                .unwrap()
                .steps,
            14
        );
    }

    #[test]
    fn model_steps_follow_each_keys_configured_interval() {
        let mut store = KeyStore::default();
        let pool = pool("roundRobin");
        let quota = QuotaSelection::default();
        let ids: Vec<_> = (0..7)
            .map(|_| reserve(&mut store, "p", Some("a"), &pool, &quota))
            .collect();
        assert_eq!(
            ids,
            [
                "primary",
                "secondary",
                "secondary",
                "primary",
                "secondary",
                "secondary",
                "primary"
            ]
        );
        assert_eq!(
            reserve(&mut store, "p", Some("b"), &pool, &quota),
            "primary"
        );
    }

    #[test]
    fn auxiliary_binding_reads_do_not_advance_or_create_sessions() {
        let mut store = KeyStore::default();
        let pool = pool("roundRobin");
        let candidates = pool.candidates("primary-key");
        let pool_key = key("p");
        assert!(store
            .bound_key(&pool_key, Some("a"), &pool, &candidates)
            .is_none());
        assert!(store.pools.is_empty() && store.sessions.is_empty());
        let quota = QuotaSelection::default();
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "primary"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "secondary"
        );
        let session_key = (pool_key.0.clone(), pool_key.1.clone(), Some("a".into()));
        let touched = store.sessions[&session_key].touched;
        let pool_touched = store.pools[&pool_key].touched;
        for _ in 0..5 {
            assert_eq!(
                store
                    .bound_key(&pool_key, Some(" a "), &pool, &candidates)
                    .unwrap()
                    .api_key,
                "secondary-key"
            );
        }
        assert!(store
            .bound_key(&pool_key, None, &pool, &candidates)
            .is_none());
        assert!(store
            .bound_key(&pool_key, Some("missing"), &pool, &candidates)
            .is_none());
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[&session_key].steps, 1);
        assert_eq!(store.sessions[&session_key].touched, touched);
        assert_eq!(store.pools[&pool_key].touched, pool_touched);
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "secondary"
        );
        assert_eq!(
            store
                .bound_key(&pool_key, Some("a"), &pool, &candidates)
                .unwrap()
                .id,
            "secondary",
            "a completed interval remains bound until the next model dispatch"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "primary"
        );
    }

    #[test]
    fn auxiliary_binding_reads_ignore_changed_or_expired_pools() {
        let mut store = KeyStore::default();
        let mut pool = pool("session");
        let quota = QuotaSelection::default();
        reserve(&mut store, "p", Some("a"), &pool, &quota);
        reserve(&mut store, "p", Some("b"), &pool, &quota);
        let pool_key = key("p");
        let candidates = pool.candidates("primary-key");
        assert_eq!(
            store
                .bound_key(&pool_key, Some("b"), &pool, &candidates)
                .unwrap()
                .id,
            "secondary"
        );
        pool.keys[0].api_key = "replacement-key".into();
        assert!(store
            .bound_key(&pool_key, Some("b"), &pool, &pool.candidates("primary-key"))
            .is_none());
        pool.keys[0].api_key = "secondary-key".into();
        let expired_at = Instant::now() + IDLE_TTL;
        assert!(store
            .bound_key_at(&pool_key, Some("b"), &pool, &candidates, expired_at)
            .is_none());
        // A recently used pool can still contain an expired conversation.
        store.pools.get_mut(&pool_key).unwrap().touched = expired_at;
        assert!(store
            .bound_key_at(&pool_key, Some("b"), &pool, &candidates, expired_at)
            .is_none());
        assert_eq!(
            store.sessions.len(),
            2,
            "reads must not mutate stale bindings"
        );
    }

    #[test]
    fn anonymous_requests_use_request_binding_or_a_provider_step_cycle() {
        for (strategy, expected) in [
            ("session", vec!["primary", "secondary", "primary"]),
            ("roundRobin", vec!["primary", "secondary", "secondary"]),
        ] {
            let mut store = KeyStore::default();
            let pool = pool(strategy);
            let ids: Vec<_> = (0..3)
                .map(|_| reserve(&mut store, "p", None, &pool, &QuotaSelection::default()))
                .collect();
            assert_eq!(ids, expected);
        }
    }

    #[test]
    fn quota_priority_is_applied_at_boundaries_and_exhaustion_switches_early() {
        let mut store = KeyStore::default();
        let pool = pool("session");
        let secondary = QuotaSelection {
            preferred: vec!["secondary".into()],
            unavailable: vec![],
        };
        let primary = QuotaSelection {
            preferred: vec!["primary".into()],
            unavailable: vec![],
        };
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &secondary),
            "secondary"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &primary),
            "secondary"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("b"), &pool, &primary),
            "primary"
        );
        let exhausted = QuotaSelection {
            preferred: vec!["primary".into()],
            unavailable: vec!["secondary".into()],
        };
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &exhausted),
            "primary"
        );
        let all = QuotaSelection {
            preferred: vec![],
            unavailable: vec!["primary".into(), "secondary".into()],
        };
        assert!(store
            .reserve(
                key("p"),
                Some("a"),
                &pool,
                &pool.candidates("primary-key"),
                &all
            )
            .is_err());
    }

    #[test]
    fn quota_ties_keep_the_secondary_strategy_and_unknowns_fall_back() {
        let mut store = KeyStore::default();
        let pool = pool("roundRobin");
        let quota = QuotaSelection {
            preferred: vec!["secondary".into(), "primary".into()],
            unavailable: vec![],
        };
        let ids: Vec<_> = (0..3)
            .map(|_| reserve(&mut store, "p", Some("a"), &pool, &quota))
            .collect();
        assert_eq!(ids, ["primary", "secondary", "secondary"]);
        assert_eq!(
            reserve(
                &mut store,
                "p",
                Some("a"),
                &pool,
                &QuotaSelection::default()
            ),
            "primary"
        );
    }

    #[test]
    fn key_rest_is_model_scoped_and_prefers_the_soonest_rest_over_quota() {
        let mut store = KeyStore::default();
        let pool = pool("session");
        let candidates = pool.candidates("primary-key");
        let pool_key = key("rested");
        let now = Instant::now();
        store.prepare_pool(&pool_key, revision(&pool, &candidates), now);
        store.rests.insert(
            (pool_key.clone(), "primary".into(), Some("model-a".into())),
            KeyRest {
                until: now + Duration::from_secs(60),
                failures: 1,
                last_failure: now,
            },
        );

        let model_b = store
            .reserve_for_replicas_excluding(
                pool_key.clone(),
                Some("session"),
                &pool,
                &candidates,
                &QuotaSelection::default(),
                1,
                Some("model-b"),
                &HashSet::new(),
            )
            .unwrap();
        assert_eq!(model_b.id, "primary");

        let model_a = store
            .reserve_for_replicas_excluding(
                pool_key.clone(),
                Some("other-session"),
                &pool,
                &candidates,
                &QuotaSelection::default(),
                1,
                Some("model-a"),
                &HashSet::new(),
            )
            .unwrap();
        assert_eq!(model_a.id, "secondary");

        store.rests.insert(
            (pool_key.clone(), "secondary".into(), Some("model-a".into())),
            KeyRest {
                until: now + Duration::from_secs(30),
                failures: 1,
                last_failure: now,
            },
        );
        let quota = QuotaSelection {
            preferred: vec!["primary".into()],
            unavailable: vec![],
        };
        let retried = store
            .reserve_for_replicas_excluding(
                pool_key,
                Some("retry-session"),
                &pool,
                &candidates,
                &quota,
                1,
                Some("model-a"),
                &HashSet::new(),
            )
            .unwrap();
        assert_eq!(retried.id, "secondary");
    }

    #[test]
    fn successful_model_clears_only_its_own_and_shared_key_rests() {
        let mut key_store = store().lock().unwrap_or_else(|error| error.into_inner());
        let pool = pool("session");
        let candidates = pool.candidates("primary-key");
        let pool_key = key("success-clears-scoped-rests");
        let pool_revision = revision(&pool, &candidates);
        key_store.prepare_pool(&pool_key, pool_revision, Instant::now());
        for scope in [None, Some("model-a".to_owned()), Some("model-b".to_owned())] {
            key_store.rests.insert(
                (pool_key.clone(), "primary".into(), scope),
                KeyRest {
                    until: Instant::now() + Duration::from_secs(60),
                    failures: 1,
                    last_failure: Instant::now(),
                },
            );
        }
        drop(key_store);

        note_success(&FailureContext {
            pool_key: pool_key.clone(),
            revision: pool_revision,
            key_id: "primary".into(),
            model: Some("model-a".into()),
        });

        let mut key_store = store().lock().unwrap_or_else(|error| error.into_inner());
        assert!(!key_store
            .rests
            .contains_key(&(pool_key.clone(), "primary".into(), None)));
        assert!(!key_store.rests.contains_key(&(
            pool_key.clone(),
            "primary".into(),
            Some("model-a".into())
        )));
        assert!(key_store.rests.contains_key(&(
            pool_key.clone(),
            "primary".into(),
            Some("model-b".into())
        )));
        key_store.forget(&pool_key);
    }

    #[test]
    fn retry_after_supports_seconds_and_http_dates() {
        let now = chrono::Utc::now();
        assert_eq!(
            retry_after_duration(Some("90"), now),
            Some(Duration::from_secs(90))
        );
        let future = now + chrono::Duration::seconds(45);
        let header = future.to_rfc2822();
        assert!(retry_after_duration(Some(&header), now)
            .is_some_and(|duration| (44..=46).contains(&duration.as_secs())));
        assert_eq!(retry_after_duration(Some("not a date"), now), None);
    }

    #[test]
    fn key_retries_ignore_client_request_errors() {
        assert!(should_retry_on_next_key(&ProxyError::UpstreamError {
            headers: None,
            status: 429,
            body: Some("rate limited".into()),
        }));
        assert!(should_retry_on_next_key(&ProxyError::UpstreamError {
            headers: None,
            status: 401,
            body: None,
        }));
        assert!(!should_retry_on_next_key(&ProxyError::UpstreamError {
            headers: None,
            status: 400,
            body: Some("conversation has reached the 100-turn limit".into()),
        }));
    }

    #[test]
    fn configuration_credentials_and_expiration_reset_assignments() {
        let mut store = KeyStore::default();
        let mut pool = pool("session");
        let quota = QuotaSelection::default();
        assert_eq!(
            reserve(&mut store, "p", Some("a"), &pool, &quota),
            "primary"
        );
        assert_eq!(
            reserve(&mut store, "p", Some("b"), &pool, &quota),
            "secondary"
        );
        pool.keys[0].api_key = "replacement-key".into();
        assert_eq!(
            reserve(&mut store, "p", Some("b"), &pool, &quota),
            "primary"
        );
        store.prepare_pool(
            &key("p"),
            revision(&pool, &pool.candidates("primary-key")),
            Instant::now() + IDLE_TTL,
        );
        assert_eq!(
            reserve(&mut store, "p", Some("c"), &pool, &quota),
            "primary"
        );
        store.forget(&key("p"));
        assert!(store.sessions.is_empty());
    }

    #[test]
    fn concurrent_steps_preserve_weighted_intervals() {
        let store = Arc::new(Mutex::new(KeyStore::default()));
        let barrier = Arc::new(std::sync::Barrier::new(60));
        let threads: Vec<_> = (0..60)
            .map(|_| {
                let store = store.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    reserve(
                        &mut store.lock().unwrap(),
                        "p",
                        Some("a"),
                        &pool("roundRobin"),
                        &QuotaSelection::default(),
                    )
                })
            })
            .collect();
        let mut counts = HashMap::new();
        for thread in threads {
            *counts.entry(thread.join().unwrap()).or_insert(0) += 1;
        }
        assert_eq!(counts["primary"], 20);
        assert_eq!(counts["secondary"], 40);
    }

    #[test]
    fn url_credentials_are_replaced_without_changing_the_host() {
        assert_eq!(
            replace_url_credential(
                "https://primary-key.example/gateway/primary-key/v1?key=primary-key&mode=responses",
                "primary-key",
                "secondary-key"
            ),
            "https://primary-key.example/gateway/secondary-key/v1?key=secondary-key&mode=responses"
        );
        assert_eq!(
            replace_url_credential(
                "https://example.test/v1?key=primary%2Bkey",
                "primary+key",
                "secondary+key"
            ),
            "https://example.test/v1?key=secondary%2Bkey"
        );
        assert_eq!(
            replace_url_credential(
                "https://example.test/v1?x=hello%20world",
                "primary-key",
                "secondary-key"
            ),
            "https://example.test/v1?x=hello%20world"
        );
        assert_eq!(
            replace_url_credential(
                "https://example.test/gateway/primary%2fkey/v1",
                "primary/key",
                "secondary/key"
            ),
            "https://example.test/gateway/secondary%2Fkey/v1"
        );
    }

    #[test]
    fn short_credentials_do_not_rewrite_business_fields() {
        let result = replace_url_credential(
            "https://test.example/gateway/test/v1/test-model?key=test&model=test-model&tenant=testTenant",
            "test",
            "alternate",
        );
        let parsed = url::Url::parse(&result).unwrap();
        assert_eq!(parsed.host_str(), Some("test.example"));
        assert_eq!(parsed.path(), "/gateway/alternate/v1/test-model");
        let query: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(query["key"], "alternate");
        assert_eq!(query["model"], "test-model");
        assert_eq!(query["tenant"], "testTenant");
        let overrides = LocalProxyRequestOverrides {
            headers: HashMap::from([
                ("x-custom-api-token".into(), "Token test".into()),
                ("x-tenant".into(), "testTenant".into()),
            ]),
            body: None,
        };
        let mut headers = http::HeaderMap::new();
        apply_local_proxy_header_overrides(&mut headers, Some(&overrides), false);
        replace_override_credentials(&mut headers, Some(&overrides), "test", "alternate");
        assert_eq!(headers["x-custom-api-token"], "Token alternate");
        assert_eq!(headers["x-tenant"], "testTenant");
    }
}
