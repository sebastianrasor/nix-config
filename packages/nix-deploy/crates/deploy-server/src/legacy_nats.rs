//! Temporary NATS KV `configs/<host>` mirror so sleeping legacy agents auto-upgrade to Iroh.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_nats::jetstream::kv::{Config as KvConfig, Store};
use async_nats::jetstream::stream::StorageType;
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};

const NATS_TIMEOUT: Duration = Duration::from_secs(5);

/// Legacy `KV_deploy_logs` JSON payload written by bash `deploy-switch`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LegacyDeployLog {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub store_path: String,
    #[serde(default)]
    pub previous_path: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub finished_at: Option<i64>,
    #[serde(default)]
    pub diff: String,
    #[serde(default)]
    pub log: String,
}

/// Minimal bridge mirroring target store paths into NATS `KV_configs` and reading legacy `KV_deploy_logs`.
#[derive(Clone)]
pub struct LegacyNatsBridge {
    server_url: String,
    configs_bucket: Arc<RwLock<Option<(u64, Store)>>>,
    logs_bucket: Arc<RwLock<Option<(u64, Store)>>>,
    next_gen: Arc<AtomicU64>,
    connect_lock: Arc<Mutex<()>>,
}

impl std::fmt::Debug for LegacyNatsBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegacyNatsBridge")
            .field("server_url", &self.server_url)
            .finish_non_exhaustive()
    }
}

impl LegacyNatsBridge {
    #[must_use]
    pub fn new(server_url: impl Into<String>) -> Self {
        Self {
            server_url: server_url.into(),
            configs_bucket: Arc::new(RwLock::new(None)),
            logs_bucket: Arc::new(RwLock::new(None)),
            next_gen: Arc::new(AtomicU64::new(1)),
            connect_lock: Arc::new(Mutex::new(())),
        }
    }

    async fn bucket(
        &self,
        name: &str,
        create_if_missing: bool,
        slot: &RwLock<Option<(u64, Store)>>,
    ) -> Option<(u64, Store)> {
        if let Some(entry) = slot.read().await.as_ref() {
            return Some(entry.clone());
        }
        let _reconnect_guard = self.connect_lock.lock().await;
        if let Some(entry) = slot.read().await.as_ref() {
            return Some(entry.clone());
        }
        let client = match tokio::time::timeout(NATS_TIMEOUT, async_nats::connect(&self.server_url))
            .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                let err = anyhow::Error::from(err);
                tracing::warn!(server_url = %self.server_url, error = %format!("{err:#}"), "legacy NATS connect failed");
                return None;
            }
            Err(_) => {
                tracing::warn!(server_url = %self.server_url, "legacy NATS connect timed out");
                return None;
            }
        };
        let js = async_nats::jetstream::new(client);
        let store = match tokio::time::timeout(NATS_TIMEOUT, js.get_key_value(name)).await {
            Ok(Ok(s)) => s,
            Ok(Err(get_err)) if create_if_missing => {
                let get_err = anyhow::Error::from(get_err);
                tracing::debug!(bucket = name, error = %format!("{get_err:#}"), "legacy NATS get_key_value failed; trying create_key_value");
                let cfg = KvConfig {
                    bucket: name.to_owned(),
                    storage: StorageType::File,
                    history: 1,
                    ..Default::default()
                };
                match tokio::time::timeout(NATS_TIMEOUT, js.create_key_value(cfg)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(create_err)) => {
                        let create_err = anyhow::Error::from(create_err);
                        tracing::warn!(bucket = name, error = %format!("{create_err:#}"), "legacy NATS create_key_value failed");
                        return None;
                    }
                    Err(_) => {
                        tracing::warn!(bucket = name, "legacy NATS create_key_value timed out");
                        return None;
                    }
                }
            }
            Ok(Err(get_err)) => {
                let get_err = anyhow::Error::from(get_err);
                tracing::debug!(bucket = name, error = %format!("{get_err:#}"), "legacy NATS read-only bucket unavailable");
                return None;
            }
            Err(_) => {
                tracing::warn!(bucket = name, "legacy NATS get_key_value timed out");
                return None;
            }
        };
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let entry = (generation, store);
        *slot.write().await = Some(entry.clone());
        Some(entry)
    }

    async fn invalidate(slot: &RwLock<Option<(u64, Store)>>, failed_gen: u64) {
        let mut guard = slot.write().await;
        if guard
            .as_ref()
            .is_some_and(|(generation, _)| *generation == failed_gen)
        {
            *guard = None;
        }
    }

    /// Best-effort mirror of `<store_path> [deployment_id [build_id]]` to `configs/<host>`.
    pub async fn mirror_config(
        &self,
        host: &str,
        store_path: &str,
        deployment_id: Option<u64>,
        build_id: Option<u64>,
    ) {
        let value = match (deployment_id, build_id) {
            (Some(dep), Some(build)) => format!("{store_path} {dep} {build}\n"),
            (Some(dep), None) => format!("{store_path} {dep}\n"),
            _ => format!("{store_path}\n"),
        };
        for attempt in 0..3 {
            if let Some((generation, store)) =
                self.bucket("configs", true, &self.configs_bucket).await
            {
                match tokio::time::timeout(NATS_TIMEOUT, store.put(host, value.clone().into()))
                    .await
                {
                    Ok(Ok(_)) => return,
                    Ok(Err(err)) => {
                        let err = anyhow::Error::from(err);
                        tracing::warn!(host, attempt, error = %format!("{err:#}"), "legacy NATS put failed");
                        Self::invalidate(&self.configs_bucket, generation).await;
                    }
                    Err(_) => {
                        tracing::warn!(host, attempt, "legacy NATS put timed out");
                        Self::invalidate(&self.configs_bucket, generation).await;
                    }
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        tracing::warn!(
            host,
            "failed to mirror deployment to legacy NATS configs bucket"
        );
    }

    /// Read a pre-cutover deploy log entry `<host>_<deployment_id>` from NATS `KV_deploy_logs`.
    pub async fn get_legacy_deploy_log(
        &self,
        host: &str,
        deployment_id: u64,
    ) -> Option<LegacyDeployLog> {
        let (generation, store) = self.bucket("deploy_logs", false, &self.logs_bucket).await?;
        let key = format!("{host}_{deployment_id}");
        let bytes = match tokio::time::timeout(NATS_TIMEOUT, store.get(&key)).await {
            Ok(Ok(Some(raw))) => raw,
            Ok(Ok(None)) => return None,
            Ok(Err(err)) => {
                let err = anyhow::Error::from(err);
                tracing::warn!(key, error = %format!("{err:#}"), "legacy NATS deploy_logs get failed");
                Self::invalidate(&self.logs_bucket, generation).await;
                return None;
            }
            Err(_) => {
                tracing::warn!(key, "legacy NATS deploy_logs get timed out");
                Self::invalidate(&self.logs_bucket, generation).await;
                return None;
            }
        };
        let entry: LegacyDeployLog = match serde_json::from_slice(&bytes) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(key, error = %err, "malformed legacy NATS deploy log JSON");
                return None;
            }
        };
        if !entry.host.is_empty() && entry.host != host {
            tracing::warn!(key, entry_host = %entry.host, "ignoring mismatched host in legacy NATS deploy log");
            return None;
        }
        Some(entry)
    }
}
