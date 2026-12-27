//! Native `JetStream` KV client and abstract store trait.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::Context;
use async_nats::jetstream::kv::{self, Config as KvConfig, Operation, Store, Watch};
use async_nats::jetstream::stream::StorageType;
use futures_util::TryStreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::sync::RwLock;

use crate::format::is_host_meta_key;

const BUCKET_RETRIES: usize = 15;
const PUT_RETRIES: usize = 15;
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Errors emitted when initializing or watching NATS `JetStream` KV buckets.
#[derive(Debug, Error)]
pub enum NatsError {
    #[error("failed to connect to NATS server {url}: {message}")]
    Connect { url: String, message: String },
    #[error("failed to ensure NATS KV bucket {bucket:?}")]
    EnsureBucket { bucket: String },
    #[error("failed to watch NATS KV bucket {bucket:?}: {message}")]
    Watch { bucket: String, message: String },
}

/// Abstract `JetStream` KV store so all business logic and HTTP routes run offline in tests.
pub trait NatsStore: Clone + Send + Sync + 'static {
    fn ensure_all_buckets(&self) -> impl Future<Output = Result<(), NatsError>> + Send;
    fn get(&self, bucket: &str, key: &str) -> impl Future<Output = Option<String>> + Send;
    fn put(&self, bucket: &str, key: &str, value: &str) -> impl Future<Output = bool> + Send;
    fn list_host_meta_keys(&self) -> impl Future<Output = Vec<String>> + Send;
}

/// Read and deserialize a JSON object from a KV bucket.
pub async fn get_json<S: NatsStore, T: DeserializeOwned>(
    nats: &S,
    bucket: &str,
    key: &str,
) -> Option<T> {
    let raw = nats.get(bucket, key).await?;
    (!raw.is_empty()).then(|| serde_json::from_str(&raw).ok())?
}

/// Serialize a value as compact JSON with trailing newline and write it to a KV bucket.
pub async fn put_json<S: NatsStore, T: Serialize + Sync>(
    nats: &S,
    bucket: &str,
    key: &str,
    data: &T,
) -> bool {
    let Ok(mut payload) = serde_json::to_string(data) else {
        return false;
    };
    payload.push('\n');
    nats.put(bucket, key, &payload).await
}

struct NatsKvInner {
    server_url: String,
    js: RwLock<Option<Context>>,
    stores: RwLock<HashMap<String, Store>>,
}

/// Native `async-nats` `JetStream` KV client matching `nixos-modules/system/deploy.nix`.
#[derive(Clone)]
pub struct NatsKvClient {
    inner: Arc<NatsKvInner>,
}

impl NatsKvClient {
    /// Construct a lazily connected `JetStream` KV client for `server_url`.
    #[must_use]
    pub fn new(server_url: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(NatsKvInner {
                server_url: server_url.into(),
                js: RwLock::new(None),
                stores: RwLock::new(HashMap::new()),
            }),
        }
    }

    async fn context(&self) -> Result<Context, NatsError> {
        if let Some(js) = self.inner.js.read().await.as_ref() {
            return Ok(js.clone());
        }
        let client = async_nats::connect(&self.inner.server_url)
            .await
            .map_err(|err| NatsError::Connect {
                url: self.inner.server_url.clone(),
                message: err.to_string(),
            })?;
        let js = async_nats::jetstream::new(client);
        let mut guard = self.inner.js.write().await;
        Ok(guard.get_or_insert(js).clone())
    }

    async fn store(&self, bucket: &str) -> Option<Store> {
        if let Some(store) = self.inner.stores.read().await.get(bucket) {
            return Some(store.clone());
        }
        let store = self
            .context()
            .await
            .ok()?
            .get_key_value(bucket)
            .await
            .ok()?;
        self.inner
            .stores
            .write()
            .await
            .insert(bucket.to_owned(), store.clone());
        Some(store)
    }

    async fn ensure_bucket(
        &self,
        bucket: &str,
        max_value_size: Option<i32>,
        max_bytes: Option<i64>,
    ) -> Result<(), NatsError> {
        let mut cfg = KvConfig {
            bucket: bucket.to_owned(),
            storage: StorageType::File,
            history: 1,
            ..Default::default()
        };
        if let Some(limit) = max_value_size {
            cfg.max_value_size = limit;
        }
        if let Some(limit) = max_bytes {
            cfg.max_bytes = limit;
        }

        for attempt in 0..BUCKET_RETRIES {
            if let Ok(js) = self.context().await {
                let store = match js.get_key_value(bucket).await {
                    Ok(store) => Some(store),
                    Err(_) => match js.create_key_value(cfg.clone()).await {
                        Ok(store) => Some(store),
                        Err(_) => js.get_key_value(bucket).await.ok(),
                    },
                };
                if let Some(store) = store {
                    self.inner
                        .stores
                        .write()
                        .await
                        .insert(bucket.to_owned(), store);
                    return Ok(());
                }
            }
            if attempt + 1 < BUCKET_RETRIES {
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
        Err(NatsError::EnsureBucket {
            bucket: bucket.to_owned(),
        })
    }

    /// Open a `JetStream` KV watcher for all keys in the `status` bucket.
    ///
    /// # Errors
    /// Returns [`NatsError`] if connecting or starting the watch stream fails.
    pub async fn watch_status(&self) -> Result<Watch, NatsError> {
        let watch_err = |err: &dyn std::fmt::Display| NatsError::Watch {
            bucket: "status".to_owned(),
            message: err.to_string(),
        };
        let store = match self.store("status").await {
            Some(store) => store,
            None => self
                .context()
                .await?
                .get_key_value("status")
                .await
                .map_err(|err| watch_err(&err))?,
        };
        store.watch_all().await.map_err(|err| watch_err(&err))
    }
}

/// Extract a trimmed payload line from a KV watch entry when it is a `Put`.
#[must_use]
pub fn status_line_from_entry(entry: &kv::Entry) -> Option<String> {
    if entry.operation != Operation::Put {
        return None;
    }
    let line = String::from_utf8_lossy(&entry.value).trim().to_owned();
    (!line.is_empty()).then_some(line)
}

impl NatsStore for NatsKvClient {
    async fn ensure_all_buckets(&self) -> Result<(), NatsError> {
        self.ensure_bucket("configs", None, None).await?;
        self.ensure_bucket("status", None, None).await?;
        self.ensure_bucket("deploy_meta", Some(65_536), Some(16_777_216))
            .await?;
        self.ensure_bucket("deploy_logs", Some(262_144), Some(33_554_432))
            .await?;
        Ok(())
    }

    async fn get(&self, bucket: &str, key: &str) -> Option<String> {
        let bytes = self.store(bucket).await?.get(key).await.ok().flatten()?;
        Some(
            String::from_utf8_lossy(&bytes)
                .trim_end_matches('\n')
                .to_owned(),
        )
    }

    async fn put(&self, bucket: &str, key: &str, value: &str) -> bool {
        for attempt in 0..PUT_RETRIES {
            if let Some(store) = self.store(bucket).await
                && store.put(key, value.to_owned().into()).await.is_ok()
            {
                return true;
            }
            if attempt + 1 < PUT_RETRIES {
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
        false
    }

    async fn list_host_meta_keys(&self) -> Vec<String> {
        let Some(store) = self.store("deploy_meta").await else {
            return Vec::new();
        };
        let Ok(mut keys_stream) = store.keys().await else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        while let Ok(Some(key)) = keys_stream.try_next().await {
            if is_host_meta_key(&key) {
                keys.push(key);
            }
        }
        keys
    }
}
