//! Native `JetStream` KV client and abstract store trait.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::Context;
use async_nats::jetstream::kv::{self, Config as KvConfig, Operation, Store, Watch};
use async_nats::jetstream::stream::StorageType;
use backon::{ConstantBuilder, Retryable};
use bytes::Bytes;
use futures_util::TryStreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::sync::{OnceCell, RwLock};
use tracing::warn;

use crate::format::is_host_meta_key;
use crate::models::Bucket;

const BUCKET_MAX_RETRIES: usize = 14;
const PUT_MAX_RETRIES: usize = 14;
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Maximum per-entry value size for `deploy_meta` (64 KiB, matching JSON metadata payloads).
const DEPLOY_META_MAX_VALUE_SIZE: i32 = 64 * 1024;
/// Maximum total bucket size for `deploy_meta` (16 MiB).
const DEPLOY_META_MAX_BYTES: i64 = 16 * 1024 * 1024;
/// Maximum per-entry value size for `deploy_logs` (256 KiB, accommodating truncated diffs and logs).
const DEPLOY_LOGS_MAX_VALUE_SIZE: i32 = 256 * 1024;
/// Maximum total bucket size for `deploy_logs` (32 MiB).
const DEPLOY_LOGS_MAX_BYTES: i64 = 32 * 1024 * 1024;

/// Errors emitted when initializing, reading, writing, or watching NATS `JetStream` KV buckets.
#[derive(Debug, Error)]
pub enum NatsError {
    #[error("failed to connect to NATS server {url}: {message}")]
    Connect { url: String, message: String },
    #[error("failed to {op} NATS KV bucket {bucket}: {message}")]
    Bucket {
        op: &'static str,
        bucket: Bucket,
        message: String,
    },
    #[error("failed to {op} {bucket}/{key} in NATS KV: {message}")]
    Key {
        op: &'static str,
        bucket: Bucket,
        key: String,
        message: String,
    },
    #[error("failed to serialize JSON for {bucket}/{key}: {source}")]
    Serialize {
        bucket: Bucket,
        key: String,
        #[source]
        source: serde_json::Error,
    },
}

/// Abstract `JetStream` KV store so all business logic and HTTP routes run offline in tests.
pub trait NatsStore: Send + Sync {
    fn ensure_all_buckets(&self) -> impl Future<Output = Result<(), NatsError>> + Send;
    fn get(
        &self,
        bucket: Bucket,
        key: &str,
    ) -> impl Future<Output = Result<Option<String>, NatsError>> + Send;
    fn put(
        &self,
        bucket: Bucket,
        key: &str,
        value: &str,
    ) -> impl Future<Output = Result<(), NatsError>> + Send;
    fn list_host_meta_keys(&self) -> impl Future<Output = Result<Vec<String>, NatsError>> + Send;
}

/// Read and deserialize a JSON object from a KV bucket, logging read or parse failures.
pub async fn get_json<S: NatsStore, T: DeserializeOwned>(
    nats: &S,
    bucket: Bucket,
    key: &str,
) -> Option<T> {
    let raw = match nats.get(bucket, key).await {
        Ok(Some(raw)) if !raw.is_empty() => raw,
        Ok(_) => return None,
        Err(err) => {
            warn!(bucket = %bucket, key, error = %err, "failed to read NATS KV entry");
            return None;
        }
    };
    match serde_json::from_str(&raw) {
        Ok(value) => Some(value),
        Err(err) => {
            warn!(bucket = %bucket, key, error = %err, "failed to parse JSON from NATS KV");
            None
        }
    }
}

/// Serialize a value as compact JSON with trailing newline and write it to a KV bucket.
///
/// # Errors
/// Returns [`NatsError::Serialize`] if encoding fails or [`NatsError::Key`] if writing fails.
pub async fn put_json<S: NatsStore, T: Serialize + Sync>(
    nats: &S,
    bucket: Bucket,
    key: &str,
    data: &T,
) -> Result<(), NatsError> {
    let mut payload = serde_json::to_string(data).map_err(|source| NatsError::Serialize {
        bucket,
        key: key.to_owned(),
        source,
    })?;
    payload.push('\n');
    nats.put(bucket, key, &payload).await
}

struct NatsKvInner {
    server_url: String,
    js: OnceCell<Context>,
    stores: RwLock<HashMap<Bucket, Store>>,
}

/// Native `async-nats` `JetStream` KV client matching `nixos-modules/system/deploy.nix`.
#[derive(Clone)]
pub struct NatsKvClient {
    inner: Arc<NatsKvInner>,
}

impl fmt::Debug for NatsKvClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NatsKvClient")
            .field("server_url", &self.inner.server_url)
            .finish_non_exhaustive()
    }
}

impl NatsKvClient {
    /// Construct a lazily connected `JetStream` KV client for `server_url`.
    #[must_use]
    pub fn new(server_url: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(NatsKvInner {
                server_url: server_url.into(),
                js: OnceCell::new(),
                stores: RwLock::new(HashMap::new()),
            }),
        }
    }

    async fn context(&self) -> Result<Context, NatsError> {
        let server_url = &self.inner.server_url;
        let js =
            self.inner
                .js
                .get_or_try_init(|| async {
                    let client = async_nats::connect(server_url).await.map_err(|err| {
                        NatsError::Connect {
                            url: server_url.clone(),
                            message: err.to_string(),
                        }
                    })?;
                    Ok::<_, NatsError>(async_nats::jetstream::new(client))
                })
                .await?;
        Ok(js.clone())
    }

    async fn store(&self, bucket: Bucket) -> Result<Store, NatsError> {
        if let Some(store) = self.inner.stores.read().await.get(&bucket) {
            return Ok(store.clone());
        }
        let store = self
            .context()
            .await?
            .get_key_value(bucket.as_str())
            .await
            .map_err(|err| NatsError::Bucket {
                op: "open",
                bucket,
                message: err.to_string(),
            })?;
        self.inner
            .stores
            .write()
            .await
            .insert(bucket, store.clone());
        Ok(store)
    }

    async fn ensure_bucket(
        &self,
        bucket: Bucket,
        max_value_size: Option<i32>,
        max_bytes: Option<i64>,
    ) -> Result<(), NatsError> {
        let mut cfg = KvConfig {
            bucket: bucket.as_str().to_owned(),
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

        let attempt = || async {
            let js = self.context().await?;
            let store = match js.get_key_value(bucket.as_str()).await {
                Ok(store) => store,
                Err(_) => match js.create_key_value(cfg.clone()).await {
                    Ok(store) => store,
                    Err(create_err) => {
                        js.get_key_value(bucket.as_str())
                            .await
                            .map_err(|_| NatsError::Bucket {
                                op: "ensure",
                                bucket,
                                message: create_err.to_string(),
                            })?
                    }
                },
            };
            self.inner.stores.write().await.insert(bucket, store);
            Ok(())
        };

        let backoff = ConstantBuilder::default()
            .with_delay(RETRY_DELAY)
            .with_max_times(BUCKET_MAX_RETRIES);
        attempt.retry(backoff).await
    }

    /// Open a `JetStream` KV watcher for all keys in the `status` bucket.
    ///
    /// # Errors
    /// Returns [`NatsError`] if connecting or starting the watch stream fails.
    pub async fn watch_status(&self) -> Result<Watch, NatsError> {
        self.store(Bucket::Status)
            .await?
            .watch_all()
            .await
            .map_err(|err| NatsError::Bucket {
                op: "watch",
                bucket: Bucket::Status,
                message: err.to_string(),
            })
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
        self.ensure_bucket(Bucket::Configs, None, None).await?;
        self.ensure_bucket(Bucket::Status, None, None).await?;
        self.ensure_bucket(
            Bucket::DeployMeta,
            Some(DEPLOY_META_MAX_VALUE_SIZE),
            Some(DEPLOY_META_MAX_BYTES),
        )
        .await?;
        self.ensure_bucket(
            Bucket::DeployLogs,
            Some(DEPLOY_LOGS_MAX_VALUE_SIZE),
            Some(DEPLOY_LOGS_MAX_BYTES),
        )
        .await?;
        Ok(())
    }

    async fn get(&self, bucket: Bucket, key: &str) -> Result<Option<String>, NatsError> {
        let store = self.store(bucket).await?;
        let Some(bytes) = store.get(key).await.map_err(|err| NatsError::Key {
            op: "read",
            bucket,
            key: key.to_owned(),
            message: err.to_string(),
        })?
        else {
            return Ok(None);
        };
        Ok(Some(
            String::from_utf8_lossy(&bytes)
                .trim_end_matches('\n')
                .to_owned(),
        ))
    }

    async fn put(&self, bucket: Bucket, key: &str, value: &str) -> Result<(), NatsError> {
        let bytes = Bytes::copy_from_slice(value.as_bytes());
        let attempt = || async {
            let store = self.store(bucket).await?;
            store
                .put(key, bytes.clone())
                .await
                .map(|_| ())
                .map_err(|err| NatsError::Key {
                    op: "write",
                    bucket,
                    key: key.to_owned(),
                    message: err.to_string(),
                })
        };
        let backoff = ConstantBuilder::default()
            .with_delay(RETRY_DELAY)
            .with_max_times(PUT_MAX_RETRIES);
        attempt.retry(backoff).await
    }

    async fn list_host_meta_keys(&self) -> Result<Vec<String>, NatsError> {
        let store = self.store(Bucket::DeployMeta).await?;
        let mut keys_stream = store.keys().await.map_err(|err| NatsError::Bucket {
            op: "list keys in",
            bucket: Bucket::DeployMeta,
            message: err.to_string(),
        })?;
        let mut keys = Vec::new();
        while let Some(key) = keys_stream
            .try_next()
            .await
            .map_err(|err| NatsError::Bucket {
                op: "list keys in",
                bucket: Bucket::DeployMeta,
                message: err.to_string(),
            })?
        {
            if is_host_meta_key(&key) {
                keys.push(key);
            }
        }
        Ok(keys)
    }
}
