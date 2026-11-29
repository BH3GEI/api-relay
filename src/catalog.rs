use serde_json::Value;
use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use crate::{AppState, db::{self, providers::Provider}};

const REFRESH_EVERY: Duration = Duration::from_secs(600);
// A request for an unknown model refreshes the catalog, but not more often than this
const MISS_REFRESH_AFTER: Duration = Duration::from_secs(30);
// After a refresh where some provider's list couldn't be fetched, the next comes this soon,
// doubling up to a minute: at start the network may not be up yet
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// One model a client can ask for, published as `<provider>/<upstream id>`.
#[derive(Clone)]
pub struct Entry {
    pub id: String,
    pub provider_id: i64,
    pub upstream_model: String,
    /// Whatever the upstream said about the model (context length, modalities, …)
    pub meta: Value,
}

/// Models offered by all enabled providers, synced from the upstreams.
pub struct Catalog {
    entries: RwLock<Vec<Entry>>,
    refreshed_at: RwLock<Option<Instant>>,
    refreshing: tokio::sync::Mutex<()>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            entries: RwLock::new(Vec::new()),
            refreshed_at: RwLock::new(None),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }
}

impl Catalog {
    pub fn entries(&self) -> Vec<Entry> {
        self.entries.read().unwrap().clone()
    }

    pub fn ids(&self) -> Vec<String> {
        self.entries.read().unwrap().iter().map(|e| e.id.clone()).collect()
    }

    pub fn has(&self, id: &str) -> bool {
        self.entries.read().unwrap().iter().any(|e| e.id == id)
    }

    fn find(&self, name: &str) -> Option<Entry> {
        let entries = self.entries.read().unwrap();
        if let Some(e) = entries.iter().find(|e| e.id == name) {
            return Some(e.clone());
        }
        // A bare upstream id works when exactly one provider offers it
        let mut bare = entries.iter().filter(|e| e.upstream_model == name);
        match (bare.next(), bare.next()) {
            (Some(e), None) => Some(e.clone()),
            _ => None,
        }
    }

    /// The catalog entry and its provider for a requested model name.
    pub async fn resolve(&self, state: &AppState, name: &str) -> Option<(Provider, Entry)> {
        let entry = match self.find(name) {
            Some(e) => e,
            None => {
                if !self.stale() {
                    return None;
                }
                let _guard = self.refreshing.lock().await;
                // Requests that waited for someone else's refresh shouldn't each start another
                if self.stale() {
                    self.rebuild(state).await;
                }
                drop(_guard);
                self.find(name)?
            }
        };
        // Read the provider fresh so admin edits apply to the very next request
        let provider = db::providers::get_enabled(&state.db, entry.provider_id).await.ok()??;
        Some((provider, entry))
    }

    fn stale(&self) -> bool {
        self.refreshed_at.read().unwrap().is_none_or(|t| t.elapsed() > MISS_REFRESH_AFTER)
    }

    /// Rebuild the catalog from every enabled provider's model list.
    /// A provider whose list can't be fetched keeps the models it had before — across restarts
    /// too, as the last lists fetched are kept in the database. Says whether every list came.
    pub async fn refresh(&self, state: &AppState) -> bool {
        let _guard = self.refreshing.lock().await;
        self.rebuild(state).await
    }

    /// Fill the catalog from the model lists saved at the last refresh, before the relay starts
    /// serving: an upstream that hangs at start then doesn't leave the catalog empty while the
    /// first refresh waits on it. It still counts as stale, so a miss refreshes as before.
    pub async fn load(&self, db: &db::Db) {
        let Ok(providers) = db::providers::list_enabled(db).await else { return };
        let saved = saved_lists(db).await;
        let entries = providers.iter().flat_map(|p| entries_for(p, saved.get(&p.id).cloned().unwrap_or_default())).collect();
        *self.entries.write().unwrap() = entries;
    }

    async fn rebuild(&self, state: &AppState) -> bool {
        let Ok(providers) = db::providers::list_enabled(&state.db).await else { return false };

        let previous: HashMap<i64, Vec<Entry>> = self.entries().into_iter().fold(HashMap::new(), |mut m, e| {
            m.entry(e.provider_id).or_default().push(e);
            m
        });
        let mut saved = saved_lists(&state.db).await;
        let mut all_fetched = true;

        let mut entries = Vec::new();
        for p in &providers {
            let models: Vec<(String, Value)> = match fetch_models(state, p).await {
                Some(listed) => {
                    saved.insert(p.id, listed.clone());
                    listed
                }
                None => {
                    all_fetched = false;
                    match previous.get(&p.id) {
                        Some(old) => old.iter().map(|e| (e.upstream_model.clone(), e.meta.clone())).collect(),
                        None => saved.get(&p.id).cloned().unwrap_or_default(),
                    }
                }
            };
            entries.extend(entries_for(p, models));
        }

        *self.entries.write().unwrap() = entries;
        *self.refreshed_at.write().unwrap() = Some(Instant::now());
        saved.retain(|id, _| providers.iter().any(|p| p.id == *id));
        if let Ok(json) = serde_json::to_string(&saved) {
            let _ = db::settings::set(&state.db, db::settings::CATALOG, &json).await;
        }
        all_fetched
    }
}

/// The model lists last fetched, by provider id, kept for a start when an upstream can't be reached.
async fn saved_lists(db: &db::Db) -> HashMap<i64, Vec<(String, Value)>> {
    db::settings::get(db, db::settings::CATALOG).await.ok().flatten()
        .and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

/// A provider's catalog entries from the models it lists. The admin's list adds models the
/// upstream doesn't list, and `id=context` declares a context length the upstream doesn't report
/// (or reports wrongly).
fn entries_for(p: &Provider, mut models: Vec<(String, Value)>) -> Vec<Entry> {
    for (id, context) in extra_models(&p.models) {
        let i = match models.iter().position(|(m, _)| m == id) {
            Some(i) => i,
            None => {
                models.push((id.to_string(), Value::Object(Default::default())));
                models.len() - 1
            }
        };
        if let (Some(context), Value::Object(meta)) = (context, &mut models[i].1) {
            meta.insert("context_length".into(), context.into());
        }
    }
    models.into_iter().map(|(upstream_model, meta)| Entry {
        id: format!("{}/{}", p.name, upstream_model),
        provider_id: p.id,
        upstream_model,
        meta,
    }).collect()
}

/// `GET {base_url}/models` from the upstream, as (id, metadata) pairs.
async fn fetch_models(state: &AppState, p: &Provider) -> Option<Vec<(String, Value)>> {
    // Without an OpenAI base (an Anthropic-only provider) there is no list; its extra models are it
    if p.base_url.trim().is_empty() {
        return Some(Vec::new());
    }
    let keys = db::providers::usable_keys(&state.db, p.id).await.ok()?;
    let url = format!("{}/models", p.base_url.trim_end_matches('/'));

    let (resp, _slot) = state.keys.send(keys, crate::pool::Use::ANY, &mut Vec::new(), |key| {
        state.http_client
            .get(&url)
            .timeout(Duration::from_secs(20))
            .header("User-Agent", &p.user_agent)
            .header("x-app", "cli")
            .header("Authorization", format!("Bearer {key}"))
    }).await.ok()?;
    if !resp.status().is_success() {
        return None;
    }

    let body: Value = resp.json().await.ok()?;
    let listed = body["data"].as_array()?.iter()
        .filter_map(|m| Some((m["id"].as_str()?.to_string(), m.clone())))
        // Ids end up in URLs and pages; an upstream shouldn't be able to slip markup into them
        .filter(|(id, _)| valid_model_id(id))
        .collect();
    Some(listed)
}

/// A provider's extra models: `m1, m2=262144` → [("m1", None), ("m2", Some(262144))].
fn extra_models(list: &str) -> Vec<(&str, Option<u64>)> {
    list.split(|c: char| c == ',' || c.is_whitespace())
        .filter_map(|item| match item.split_once('=') {
            Some((id, context)) => Some((id, Some(context.parse().ok()?))),
            None => Some((item, None)),
        })
        .filter(|(id, _)| valid_model_id(id))
        .collect()
}

pub fn valid_model_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "._:/@+-[]".contains(c))
}

/// Keep the catalog fresh in the background.
pub fn spawn_refresher(state: std::sync::Arc<AppState>) {
    tokio::spawn(async move {
        let mut retry = RETRY_FIRST;
        loop {
            if state.catalog.refresh(&state).await {
                retry = RETRY_FIRST;
                tokio::time::sleep(REFRESH_EVERY).await;
            } else {
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(RETRY_MAX);
            }
        }
    });
}

/// Refresh soon after an admin change, without making the admin request wait.
pub fn refresh_in_background(state: &std::sync::Arc<AppState>) {
    let state = state.clone();
    tokio::spawn(async move { state.catalog.refresh(&state).await });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_extra_models_with_context_lengths() {
        assert_eq!(extra_models(" m1, m2=262144\nm3=x ="), [("m1", None), ("m2", Some(262144))]);
    }
}
