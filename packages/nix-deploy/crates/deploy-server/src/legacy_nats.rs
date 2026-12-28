//! Temporary NATS KV `configs/<host>` mirror so sleeping legacy agents auto-upgrade to Iroh.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_nats::jetstream::kv::{Config as KvConfig, Store};
use async_nats::jetstream::stream::StorageType;
use tokio::sync::{Mutex, RwLock};

const NATS_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimal publisher mirroring target store paths into NATS `KV_configs`.
#[derive(Clone)]
pub struct LegacyNatsBridge {
    server_url: String,
    bucket: Arc<RwLock<Option<(u64, Store)>>>,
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
            bucket: Arc::new(RwLock::new(None)),
            next_gen: Arc::new(AtomicU64::new(1)),
            connect_lock: Arc::new(Mutex::new(())),
        }
    }

    async fn store(&self) -> Option<(u64, Store)> {
        if let Some(entry) = self.bucket.read().await.as_ref() {
            return Some(entry.clone());
        }
        let _reconnect_guard = self.connect_lock.lock().await;
        if let Some(entry) = self.bucket.read().await.as_ref() {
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
        let cfg = KvConfig {
            bucket: "configs".to_owned(),
            storage: StorageType::File,
            history: 1,
            ..Default::default()
        };
        let store = match tokio::time::timeout(NATS_TIMEOUT, js.get_key_value("configs")).await {
            Ok(Ok(s)) => s,
            Ok(Err(get_err)) => {
                let get_err = anyhow::Error::from(get_err);
                tracing::debug!(error = %format!("{get_err:#}"), "legacy NATS get_key_value failed; trying create_key_value");
                match tokio::time::timeout(NATS_TIMEOUT, js.create_key_value(cfg)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(create_err)) => {
                        let create_err = anyhow::Error::from(create_err);
                        tracing::warn!(error = %format!("{create_err:#}"), "legacy NATS create_key_value failed");
                        return None;
                    }
                    Err(_) => {
                        tracing::warn!("legacy NATS create_key_value timed out");
                        return None;
                    }
                }
            }
            Err(_) => {
                tracing::warn!("legacy NATS get_key_value timed out");
                return None;
            }
        };
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let entry = (generation, store);
        *self.bucket.write().await = Some(entry.clone());
        Some(entry)
    }

    async fn invalidate(&self, failed_gen: u64) {
        let mut guard = self.bucket.write().await;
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
            if let Some((generation, store)) = self.store().await {
                match tokio::time::timeout(NATS_TIMEOUT, store.put(host, value.clone().into()))
                    .await
                {
                    Ok(Ok(_)) => return,
                    Ok(Err(err)) => {
                        let err = anyhow::Error::from(err);
                        tracing::warn!(host, attempt, error = %format!("{err:#}"), "legacy NATS put failed");
                        self.invalidate(generation).await;
                    }
                    Err(_) => {
                        tracing::warn!(host, attempt, "legacy NATS put timed out");
                        self.invalidate(generation).await;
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
}
