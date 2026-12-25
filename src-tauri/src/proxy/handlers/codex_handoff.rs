//! Opt-in Codex handoff. Observe the client-visible Responses wire format after
//! all upstream protocol conversions. Do not depend on asynchronous usage writes.
mod document;
mod wire;

use super::{ProxyError, ProxyState, RequestContext};
use crate::app_config::AppType;
use crate::provider::{CodexHandoff, Provider};
use axum::response::Response;
use bytes::Bytes;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Stage {
    #[default]
    Normal,
    Draft,
    Start,
    Stop,
}

#[derive(Default, Debug)]
struct Progress {
    calls: u32,
    input: u32,
    reached: Stage,
    saved: Stage,
    saved_usage: (u32, u32),
    finished: Option<document::Saved>,
}

impl Progress {
    fn stage(&self, config: CodexHandoff) -> Stage {
        let calls = config.calls;
        let tokens = config.input_tokens;
        let stage = if self.calls >= calls.stop || self.input >= tokens.stop {
            Stage::Stop
        } else if self.calls >= calls.start || self.input >= tokens.start {
            Stage::Start
        } else if self.calls >= calls.draft || self.input >= tokens.draft {
            Stage::Draft
        } else {
            Stage::Normal
        };
        // Once a handoff is due, a smaller usage event (e.g. after a real
        // compaction) must not let the next request resume development.
        stage.max(self.reached)
    }

    async fn checkpoint(
        &mut self,
        local: &document::Local,
        config: CodexHandoff,
    ) -> Result<(), ()> {
        let stage = self.stage(config);
        if stage >= Stage::Start {
            self.reached = stage;
        }
        // A count-triggered save runs before the body arrives. Refresh that
        // same checkpoint with this request's usage, including at the hard stop.
        let refresh = stage != Stage::Normal
            && stage == self.saved
            && self.saved_usage.0 == self.calls
            && self.saved_usage.1 != self.input
            && self.finished != Some(document::Saved::Summary);
        if (self.finished.is_none() && stage > self.saved) || refresh {
            let saved = local.write(self, stage, None).await?;
            self.saved = stage;
            self.saved_usage = (self.calls, self.input);
            if stage == Stage::Stop || saved == document::Saved::Summary {
                self.finished = Some(saved);
            }
        }
        Ok(())
    }
}

type Providers = HashMap<String, Progress>;
type Session = Arc<AsyncMutex<Providers>>;

#[derive(Default)]
pub(crate) struct Counters {
    sessions: Mutex<HashMap<uuid::Uuid, (Instant, Session)>>,
    #[cfg(test)]
    pub(crate) test_home: Option<std::path::PathBuf>,
}

impl Counters {
    fn session(&self, id: uuid::Uuid) -> Session {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        // Never evict an in-flight session. Older sessions can reload from the usage DB.
        if sessions.len() >= 512 && !sessions.contains_key(&id) {
            if let Some(oldest) = sessions
                .iter()
                .filter(|(_, (_, session))| Arc::strong_count(session) == 1)
                .min_by_key(|(_, (time, _))| *time)
                .map(|(key, _)| *key)
            {
                sessions.remove(&oldest);
            }
        }
        let (last, session) = sessions
            .entry(id)
            .or_insert_with(|| (Instant::now(), Default::default()));
        *last = Instant::now();
        Arc::clone(session)
    }
}

fn history(
    conn: &rusqlite::Connection,
    session: &str,
    provider: &str,
) -> rusqlite::Result<Progress> {
    conn.query_row(
        "SELECT COUNT(*), COALESCE((SELECT input_tokens FROM proxy_request_logs
         WHERE app_type='codex' AND session_id=?1 AND provider_id=?2 AND status_code=200
         AND COALESCE(data_source,'proxy')='proxy' AND input_tokens>0
         ORDER BY created_at DESC, rowid DESC LIMIT 1), 0)
         FROM proxy_request_logs WHERE app_type='codex' AND session_id=?1 AND provider_id=?2
         AND status_code=200 AND COALESCE(data_source,'proxy')='proxy'",
        [session, provider],
        |row| {
            Ok(Progress {
                calls: row.get(0)?,
                input: row.get(1)?,
                ..Default::default()
            })
        },
    )
}

fn settings(provider: &Provider) -> Option<CodexHandoff> {
    provider.meta.as_ref()?.codex_handoff.filter(|c| c.enabled)
}

pub(super) struct Plan {
    // Serialize just this client thread. The proxy's parallel replicas still form one request.
    progress: OwnedMutexGuard<Providers>,
    local: document::Local,
    stream: bool,
    pub(super) deadline: Option<tokio::time::Instant>,
    pub(super) upstream_ok: bool,
    pub(super) providers: Option<Vec<Provider>>,
}

impl Plan {
    pub(super) async fn begin(
        state: &ProxyState,
        ctx: &RequestContext,
        body: &mut Value,
        bytes: &mut Bytes,
        compact: bool,
    ) -> Result<Option<Self>, Response> {
        if !matches!(ctx.app_type, AppType::Codex)
            || !ctx.session_client_provided
            || !ctx.get_providers().iter().any(|p| settings(p).is_some())
        {
            return Ok(None);
        }
        let Some(id) = ctx
            .session_id
            .strip_prefix("codex_")
            .and_then(|s| s.parse::<uuid::Uuid>().ok())
        else {
            return Ok(None);
        };
        let session = state.codex_handoffs.session(id);
        let mut progress = session.lock_owned().await;
        for provider in ctx.get_providers() {
            if settings(provider).is_none() || progress.contains_key(&provider.id) {
                continue;
            }
            let key = provider.id.clone();
            let sid = ctx.session_id.clone();
            let saved = state
                .db
                .run_blocking(move |db| {
                    let conn = crate::database::lock_conn!(db.conn);
                    history(&conn, &sid, &key)
                        .map_err(|e| crate::error::AppError::Database(e.to_string()))
                })
                .await
                .unwrap_or_else(|e| {
                    log::warn!("[Codex] Cannot restore handoff counters: {e}");
                    Progress::default()
                });
            progress.insert(provider.id.clone(), saved);
        }
        let mut plan = Self {
            progress,
            local: document::Local {
                id,
                #[cfg(test)]
                test_home: state.codex_handoffs.test_home.clone(),
            },
            stream: body["stream"].as_bool().unwrap_or(false),
            deadline: None,
            upstream_ok: false,
            providers: None,
        };
        // A real compact request must keep its protocol and route. Its HTTP 200
        // still counts for the actual provider, even when redirected.
        if compact {
            return Ok(Some(plan));
        }
        let primary = &ctx.provider;
        if let Some(config) = settings(primary) {
            let p = plan
                .progress
                .get_mut(&primary.id)
                .expect("enabled route initialized");
            if p.checkpoint(&plan.local, config).await.is_err() && p.reached >= Stage::Start {
                return Err(wire::failure(plan.stream));
            }
            if let Some(saved) = p.finished {
                return Err(wire::notice(plan.stream, saved, p));
            }
            if p.reached >= Stage::Start {
                // Never send the summarization prompt to another provider or expose
                // a model-generated tool call to the client.
                let mut only = primary.clone();
                if let Some(meta) = &mut only.meta {
                    meta.request_concurrency = None;
                    meta.rate_limit_retries = Some(0);
                }
                plan.providers = Some(vec![only]);
                // Stack mode otherwise has no first-byte or idle timeout.
                plan.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(90));
                wire::prepare(body, bytes);
                return Ok(Some(plan));
            }
        }
        // A stopped secondary route must not receive a failed primary's ordinary request.
        let available = |provider: &&Provider| {
            settings(provider).is_none_or(|config| {
                let p = &plan.progress[&provider.id];
                p.finished.is_none() && p.stage(config) < Stage::Start
            })
        };
        if ctx.get_providers().iter().any(|p| !available(&p)) {
            plan.providers = Some(
                ctx.get_providers()
                    .iter()
                    .filter(available)
                    .cloned()
                    .collect(),
            );
        }
        Ok(Some(plan))
    }

    pub(super) async fn finish(
        mut self,
        provider: &Provider,
        response: Result<Response, ProxyError>,
    ) -> Result<Response, ProxyError> {
        let Some(config) = settings(provider) else {
            return response;
        };
        let key = provider.id.clone();
        let p = self
            .progress
            .get_mut(&key)
            .expect("enabled route initialized");
        if self.upstream_ok {
            p.calls = p.calls.saturating_add(1);
        }
        if let Some(deadline) = self.deadline {
            let summary = match response {
                Ok(r) if self.upstream_ok && r.status().is_success() => {
                    tokio::time::timeout_at(deadline, wire::read_summary(r, p))
                        .await
                        .ok()
                        .flatten()
                }
                _ => None,
            };
            let saved = self.local.write(p, Stage::Stop, summary).await;
            return Ok(match saved {
                Ok(saved) => {
                    p.finished = Some(saved);
                    wire::notice(self.stream, saved, p)
                }
                Err(()) => wire::failure(self.stream),
            });
        }
        if !self.upstream_ok {
            return response;
        }
        // Save a count-triggered checkpoint even if the client disconnects
        // before consuming the stream. The terminal usage can advance it again.
        let _ = p.checkpoint(&self.local, config).await;
        Ok(wire::observe(response?, self, key, config))
    }

    async fn record_input(&mut self, key: &str, config: CodexHandoff, input: u32) {
        let p = self
            .progress
            .get_mut(key)
            .expect("enabled route initialized");
        if input != 0 {
            p.input = input;
            let _ = p.checkpoint(&self.local, config).await;
        }
    }
}

#[cfg(test)]
mod tests;
