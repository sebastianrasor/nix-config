use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use ort::environment::Environment;
use ort::session::Session;
use ort::value::{DynValue, Tensor};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokenizers::{EncodeOptions, Tokenizer};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

/// Pinned Hugging Face commit for `onnx-community/laya-ONNX`.
const MODEL_REVISION: &str = "42e2a6e3b3708c8ff5f61f4aa75c314b1449199b";
const MODEL_BASE_URL: &str = "https://huggingface.co/onnx-community/laya-ONNX/resolve";

/// Special tokens expected by Laya checkpoints.
const CLS_TOKEN: &str = "[CLS]";
const SEP_TOKEN: &str = "[SEP]";
const MASK_TOKEN: &str = "[MASK]";
/// Marker written after all artifacts for `MODEL_REVISION` pass SHA-256 verification.
const VERIFIED_MARKER: &str = ".verified";
/// Bounded queue depth for the dedicated single-threaded ONNX inference worker.
const MAX_PENDING_INFERENCE: usize = 32;
/// Bounded retries for transient artifact download failures.
const DOWNLOAD_MAX_ATTEMPTS: u32 = 3;
const DOWNLOAD_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
/// Bounded channel depth between async download streaming and blocking file writer.
const DOWNLOAD_CHANNEL_CAPACITY: usize = 4;
/// Default temperature clamp bounds matching `laya/common.py`.
const DEFAULT_TEMP_CLAMP: [f32; 2] = [0.5, 5.0];
/// Minimum token budget reserved for the question instruction inside `head_max_len`.
const MIN_HEAD_INSTRUCTION_BUDGET: usize = 16;
/// Minimum tokens kept for the question instruction even under tight option budgets.
const MIN_HEAD_INSTRUCTION_TOKENS: usize = 8;
/// Minimum tokens kept per option when options exceed the head budget.
const MIN_OPTION_TOKENS: usize = 4;

/// Question prompt and binary option labels for Laya `noul` profanity classification.
const PROFANITY_QUESTION: &str =
    "Does this message contain profanity, swear words, or vulgar expletives?";
const FALSE_OPTION: &str = "false: clean message without profanity or swear words";
const TRUE_OPTION: &str = "true: contains profanity, swear words, or vulgar expletives";

/// Read/connect timeouts for downloading pinned ONNX model artifacts.
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const HASH_BUFFER_SIZE: usize = 64 * 1024;

struct ArtifactSpec {
    rel_path: &'static str,
    size_bytes: u64,
    sha256: &'static str,
}

const ARTIFACTS: [ArtifactSpec; 4] = [
    ArtifactSpec {
        rel_path: "config.json",
        size_bytes: 3_281,
        sha256: "1a888f1373542026f6e09b4bdfa746eb6ed6cd0713187cf18c5602e92993bb0c",
    },
    ArtifactSpec {
        rel_path: "tokenizer.json",
        size_bytes: 3_583_228,
        sha256: "6c8aaa9a542084f2457eab775d4eeb51f92a70c0fd9de28d5edb0ddec3c08d30",
    },
    ArtifactSpec {
        rel_path: "onnx/model.onnx",
        size_bytes: 4_442_939,
        sha256: "04ac226b2ce6cfd35a28e8cefcc897e9fcc2901b0bfa86d0f518d5b94491f7b0",
    },
    ArtifactSpec {
        rel_path: "onnx/model.onnx_data",
        size_bytes: 1_685_175_296,
        sha256: "afcc11e72b59193fbec6e5dc8b693c9baa81cf66bec53279cefd687b318c3199",
    },
];

#[derive(Debug, Deserialize)]
struct ModelConfigFile {
    cls_token_id: u32,
    sep_token_id: u32,
    laya: LayaSection,
}

#[derive(Debug, Deserialize)]
struct LayaSection {
    max_len: usize,
    head_max_len: usize,
    max_option_tokens: usize,
    qtypes: HashMap<String, i64>,
    #[serde(default)]
    temperature: Vec<f32>,
    #[serde(default)]
    temperature_by_options: HashMap<String, f32>,
    #[serde(default = "default_temp_clamp")]
    temperature_clamp: [f32; 2],
}

const fn default_temp_clamp() -> [f32; 2] {
    DEFAULT_TEMP_CLAMP
}

impl ModelConfigFile {
    fn noul_qtype(&self) -> Result<i64> {
        let qtype = *self
            .laya
            .qtypes
            .get("noul")
            .context("config.json missing laya.qtypes.noul")?;
        ensure!(
            qtype >= 0,
            "laya.qtypes.noul must be non-negative, got {qtype}"
        );
        Ok(qtype)
    }

    fn noul_temperature(&self, noul_qtype: i64) -> f32 {
        let raw = self
            .laya
            .temperature_by_options
            .get("noul:2")
            .copied()
            .or_else(|| {
                usize::try_from(noul_qtype)
                    .ok()
                    .and_then(|idx| self.laya.temperature.get(idx).copied())
            });
        clamp_temperature(raw, self.laya.temperature_clamp)
    }
}

fn clamp_temperature(raw: Option<f32>, bounds: [f32; 2]) -> f32 {
    let Some(temp) = raw.filter(|value| value.is_finite()) else {
        return 1.0;
    };
    let (lo, hi) = if bounds[0].is_finite() && bounds[1].is_finite() && bounds[0] <= bounds[1] {
        bounds.into()
    } else {
        DEFAULT_TEMP_CLAMP.into()
    };
    temp.clamp(lo, hi)
}

#[derive(Debug, Clone, Copy)]
struct SpecialTokens {
    cls_id: u32,
    sep_id: u32,
    mask_id: u32,
    cls_token: &'static str,
    sep_token: &'static str,
    mask_token: &'static str,
}

fn sanitize_special_tokens(text: &str, special: SpecialTokens) -> String {
    text.replace(special.mask_token, " ")
        .replace(special.cls_token, " ")
        .replace(special.sep_token, " ")
}

#[derive(Debug, Clone, Copy)]
struct SequenceBudget {
    max_len: usize,
    head_max_len: usize,
    max_option_tokens: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct EncodedNoul {
    input_ids: Vec<i64>,
    marker_pos: [i64; 2],
}

/// Builds a Laya `noul` input sequence matching `laya/common.py`:
/// `[CLS] noul question: <instructions> [SEP] [MASK] <false> [MASK] <true> [SEP] <state> [SEP]`.
fn build_noul_sequence<F>(
    mut encode_raw: F,
    special: SpecialTokens,
    budget: SequenceBudget,
    instructions: &str,
    options: [&str; 2],
    state: &str,
) -> Result<EncodedNoul>
where
    F: FnMut(&str) -> Result<Vec<u32>>,
{
    let clean_instructions = sanitize_special_tokens(instructions, special);
    let mut head_ids = encode_raw(&format!("noul question: {clean_instructions}"))?;

    let mut opt_ids: Vec<Vec<u32>> = Vec::with_capacity(options.len());
    for option in options {
        let clean_option = sanitize_special_tokens(option, special);
        let mut tokens = encode_raw(&format!(" {clean_option}"))?;
        tokens.truncate(budget.max_option_tokens);
        let mut with_marker = Vec::with_capacity(1 + tokens.len());
        with_marker.push(special.mask_id);
        with_marker.extend(tokens);
        opt_ids.push(with_marker);
    }

    let total_opt_len: usize = opt_ids.iter().map(Vec::len).sum();
    let mut opt_budget = budget.head_max_len.saturating_sub(total_opt_len);
    if opt_budget < MIN_HEAD_INSTRUCTION_BUDGET {
        let per_option = (budget
            .head_max_len
            .saturating_sub(MIN_HEAD_INSTRUCTION_BUDGET)
            / opt_ids.len())
        .max(MIN_OPTION_TOKENS);
        for opt in &mut opt_ids {
            opt.truncate(per_option);
        }
        let new_total: usize = opt_ids.iter().map(Vec::len).sum();
        opt_budget = budget.head_max_len.saturating_sub(new_total);
    }
    head_ids.truncate(opt_budget.max(MIN_HEAD_INSTRUCTION_TOKENS));

    let mut ids = Vec::with_capacity(budget.max_len);
    ids.push(special.cls_id);
    ids.extend(head_ids);
    ids.push(special.sep_id);

    let mut marker_indices = [0_usize; 2];
    for (slot, opt) in marker_indices.iter_mut().zip(opt_ids) {
        *slot = ids.len();
        ids.extend(opt);
    }
    ids.push(special.sep_id);

    let room = budget.max_len.saturating_sub(ids.len().saturating_add(1));
    let clean_state = sanitize_special_tokens(state, special);
    let mut state_ids = encode_raw(&clean_state)?;
    state_ids.truncate(room);
    ids.extend(state_ids);
    ids.push(special.sep_id);
    ids.truncate(budget.max_len);

    for (idx, &pos) in marker_indices.iter().enumerate() {
        ensure!(
            pos < ids.len(),
            "marker position {idx} ({pos}) falls outside truncated sequence length {}",
            ids.len()
        );
    }

    let input_ids = ids.into_iter().map(i64::from).collect();
    let marker_pos = [
        i64::try_from(marker_indices[0]).context("marker 0 index overflow")?,
        i64::try_from(marker_indices[1]).context("marker 1 index overflow")?,
    ];

    Ok(EncodedNoul {
        input_ids,
        marker_pos,
    })
}

/// Computes the temperature-calibrated `P(true)` from `[false_logit, true_logit]`.
fn calibrated_true_probability(false_logit: f32, true_logit: f32, temperature: f32) -> Result<f32> {
    ensure!(
        false_logit.is_finite() && true_logit.is_finite(),
        "ONNX model produced non-finite logits ({false_logit}, {true_logit})"
    );
    let temp = if temperature.is_finite() && temperature > 0.0 {
        temperature
    } else {
        1.0
    };
    let scaled_diff = (false_logit - true_logit) / temp;
    Ok(1.0 / (1.0 + scaled_diff.exp()))
}

fn format_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn file_sha256(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut reader = BufReader::with_capacity(HASH_BUFFER_SIZE, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; HASH_BUFFER_SIZE];
    loop {
        let count = reader
            .read(&mut buf)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
    }
    Ok(format_hex_lower(&hasher.finalize()))
}

fn expected_manifest() -> String {
    let mut out = String::new();
    for spec in &ARTIFACTS {
        let _ = writeln!(out, "{} {} {}", spec.rel_path, spec.size_bytes, spec.sha256);
    }
    out
}

fn is_cache_verified(rev_dir: &Path) -> bool {
    let marker_path = rev_dir.join(VERIFIED_MARKER);
    let Ok(marker_meta) = fs::metadata(&marker_path) else {
        return false;
    };
    let Ok(marker_mtime) = marker_meta.modified() else {
        return false;
    };
    let Ok(contents) = fs::read_to_string(&marker_path) else {
        return false;
    };
    if contents != expected_manifest() {
        return false;
    }
    ARTIFACTS.iter().all(|spec| {
        fs::metadata(rev_dir.join(spec.rel_path)).is_ok_and(|meta| {
            meta.is_file()
                && meta.len() == spec.size_bytes
                && meta.modified().is_ok_and(|mtime| mtime <= marker_mtime)
        })
    })
}

fn write_verified_marker(rev_dir: &Path) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(rev_dir)
        .with_context(|| format!("failed to create marker temp file in {}", rev_dir.display()))?;
    tmp.write_all(expected_manifest().as_bytes())
        .context("failed writing verified manifest marker")?;
    tmp.flush()
        .context("failed flushing verified manifest marker")?;
    let dest = rev_dir.join(VERIFIED_MARKER);
    tmp.persist(&dest)
        .map_err(|err| err.error)
        .with_context(|| format!("failed persisting {}", dest.display()))?;
    Ok(())
}

fn is_stale_revision_dir(entry_name: &str, is_dir: bool) -> bool {
    is_dir
        && entry_name != MODEL_REVISION
        && entry_name.len() == 40
        && entry_name
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn prune_stale_revisions(model_dir: &Path) {
    let entries = match fs::read_dir(model_dir) {
        Ok(entries) => entries,
        Err(err) => {
            warn!(dir = %model_dir.display(), error = %err, "Failed to scan model dir for stale revisions.");
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                warn!(dir = %model_dir.display(), error = %err, "Failed reading model directory entry.");
                continue;
            }
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_stale_revision_dir(name_str, file_type.is_dir()) {
            continue;
        }
        let path = entry.path();
        match fs::remove_dir_all(&path) {
            Ok(()) => info!(
                revision = name_str,
                "Pruned superseded Laya model revision."
            ),
            Err(err) => warn!(
                revision = name_str,
                error = %err,
                "Failed to prune superseded Laya model revision."
            ),
        }
    }
}

enum DownloadError {
    Transient(anyhow::Error),
    Fatal(anyhow::Error),
}

impl DownloadError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Transient(err) | Self::Fatal(err) => err,
        }
    }
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
}

fn write_artifact_stream(
    writer_parent: &Path,
    dest: &Path,
    spec: &ArtifactSpec,
    mut chunk_rx: mpsc::Receiver<Vec<u8>>,
) -> Result<u64> {
    let tmp = NamedTempFile::new_in(writer_parent)
        .with_context(|| format!("failed to create temp file in {}", writer_parent.display()))?;
    let mut writer = BufWriter::with_capacity(HASH_BUFFER_SIZE, tmp);
    let mut hasher = Sha256::new();
    let mut received: u64 = 0;

    while let Some(chunk) = chunk_rx.blocking_recv() {
        received =
            received.saturating_add(u64::try_from(chunk.len()).context("chunk size overflow")?);
        ensure!(
            received <= spec.size_bytes,
            "download for {} exceeded expected size of {} bytes",
            spec.rel_path,
            spec.size_bytes
        );
        hasher.update(&chunk);
        writer
            .write_all(&chunk)
            .with_context(|| format!("failed writing temp file for {}", spec.rel_path))?;
    }

    writer
        .flush()
        .with_context(|| format!("failed flushing temp file for {}", spec.rel_path))?;
    let tmp = writer
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)
        .with_context(|| format!("failed finalizing temp file for {}", spec.rel_path))?;

    ensure!(
        received == spec.size_bytes,
        "size mismatch for {}: expected {} bytes, got {received}",
        spec.rel_path,
        spec.size_bytes
    );
    let actual_sha = format_hex_lower(&hasher.finalize());
    ensure!(
        actual_sha == spec.sha256,
        "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
        spec.rel_path,
        spec.sha256
    );

    tmp.persist(dest)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to persist artifact to {}", dest.display()))?;
    Ok(received)
}

async fn download_artifact_once(
    client: &reqwest::Client,
    spec: &'static ArtifactSpec,
    dest: &Path,
) -> std::result::Result<(), DownloadError> {
    let parent = dest
        .parent()
        .with_context(|| format!("artifact path {} has no parent directory", dest.display()))
        .map_err(DownloadError::Fatal)?;
    let parent_owned = parent.to_path_buf();
    let dest_owned = dest.to_path_buf();
    tokio::task::spawn_blocking(move || fs::create_dir_all(&parent_owned))
        .await
        .context("create_dir_all task panicked")
        .map_err(DownloadError::Fatal)?
        .with_context(|| format!("failed to create directory {}", parent.display()))
        .map_err(DownloadError::Fatal)?;

    let url = format!("{MODEL_BASE_URL}/{MODEL_REVISION}/{}", spec.rel_path);
    info!(
        file = spec.rel_path,
        size_bytes = spec.size_bytes,
        "Downloading Laya ONNX artifact."
    );

    let mut response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("failed to GET {url}"))
        .map_err(DownloadError::Transient)?;
    let status = response.status();
    if !status.is_success() {
        let err = anyhow::anyhow!("failed to download {}: HTTP {status}", spec.rel_path);
        return Err(if is_retryable_status(status) {
            DownloadError::Transient(err)
        } else {
            DownloadError::Fatal(err)
        });
    }
    if let Some(len) = response.content_length()
        && len != spec.size_bytes
    {
        return Err(DownloadError::Fatal(anyhow::anyhow!(
            "content-length mismatch for {}: expected {} bytes, got {len}",
            spec.rel_path,
            spec.size_bytes
        )));
    }

    let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<u8>>(DOWNLOAD_CHANNEL_CAPACITY);
    let writer_parent = parent.to_path_buf();
    let writer_task = tokio::task::spawn_blocking(move || {
        write_artifact_stream(&writer_parent, &dest_owned, spec, chunk_rx)
    });

    let mut stream_err: Option<anyhow::Error> = None;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if chunk_tx.send(chunk.to_vec()).await.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                stream_err = Some(
                    anyhow::Error::new(err)
                        .context(format!("error reading stream for {}", spec.rel_path)),
                );
                break;
            }
        }
    }
    drop(chunk_tx);

    let write_result = writer_task
        .await
        .context("artifact writer task panicked")
        .map_err(DownloadError::Fatal)?;
    if let Some(err) = stream_err {
        return Err(DownloadError::Transient(err));
    }
    let received = write_result.map_err(DownloadError::Transient)?;

    info!(
        file = spec.rel_path,
        size_bytes = received,
        "Downloaded and verified Laya ONNX artifact."
    );
    Ok(())
}

async fn download_artifact(
    client: &reqwest::Client,
    spec: &'static ArtifactSpec,
    dest: &Path,
) -> Result<()> {
    for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
        match download_artifact_once(client, spec, dest).await {
            Ok(()) => return Ok(()),
            Err(DownloadError::Fatal(err)) => return Err(err),
            Err(DownloadError::Transient(err)) if attempt == DOWNLOAD_MAX_ATTEMPTS => {
                return Err(err);
            }
            Err(DownloadError::Transient(err)) => {
                let delay = DOWNLOAD_RETRY_BASE_DELAY * (1_u32 << (attempt - 1));
                warn!(
                    file = spec.rel_path,
                    attempt,
                    max_attempts = DOWNLOAD_MAX_ATTEMPTS,
                    delay_secs = delay.as_secs(),
                    error = %format!("{err:#}"),
                    "Transient Laya artifact download failure; retrying."
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
    Err(DownloadError::Fatal(anyhow::anyhow!(
        "exhausted retries downloading {}",
        spec.rel_path
    ))
    .into_anyhow())
}

/// Ensures all pinned `onnx-community/laya-ONNX` artifacts exist and match their SHA-256 digests.
pub async fn ensure_model_artifacts(model_dir: impl AsRef<Path>) -> Result<PathBuf> {
    let model_dir = model_dir.as_ref().to_path_buf();
    let rev_dir = model_dir.join(MODEL_REVISION);

    let check_dir = rev_dir.clone();
    if tokio::task::spawn_blocking(move || is_cache_verified(&check_dir))
        .await
        .context("artifact manifest check task panicked")?
    {
        debug!(
            revision = MODEL_REVISION,
            "Verified cached Laya artifact manifest; skipping full re-hash."
        );
        tokio::task::spawn_blocking(move || prune_stale_revisions(&model_dir))
            .await
            .context("stale revision prune task panicked")?;
        return Ok(rev_dir);
    }

    let client = reqwest::Client::builder()
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(DOWNLOAD_READ_TIMEOUT)
        .build()
        .context("failed to build HTTP client for model downloads")?;

    for spec in &ARTIFACTS {
        let dest = rev_dir.join(spec.rel_path);
        let meta_path = dest.clone();
        let cached_len = tokio::task::spawn_blocking(move || {
            fs::metadata(&meta_path)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|m| m.len())
        })
        .await
        .context("artifact metadata task panicked")?;

        if let Some(len) = cached_len {
            if len == spec.size_bytes {
                let check_path = dest.clone();
                let digest = tokio::task::spawn_blocking(move || file_sha256(&check_path))
                    .await
                    .context("artifact hash task panicked")??;
                if digest == spec.sha256 {
                    debug!(file = spec.rel_path, "Verified cached Laya artifact.");
                    continue;
                }
                info!(
                    file = spec.rel_path,
                    expected = spec.sha256,
                    actual = %digest,
                    "Cached Laya artifact digest mismatch; re-downloading."
                );
            } else {
                info!(
                    file = spec.rel_path,
                    expected_bytes = spec.size_bytes,
                    actual_bytes = len,
                    "Cached Laya artifact size mismatch; re-downloading."
                );
            }
        }
        download_artifact(&client, spec, &dest).await?;
    }

    let marker_dir = rev_dir.clone();
    tokio::task::spawn_blocking(move || write_verified_marker(&marker_dir))
        .await
        .context("manifest marker write task panicked")??;
    tokio::task::spawn_blocking(move || prune_stale_revisions(&model_dir))
        .await
        .context("stale revision prune task panicked")?;

    Ok(rev_dir)
}

struct InferenceRequest {
    message: String,
    reply: oneshot::Sender<Result<f32>>,
}

struct LayaEngine {
    tokenizer: Tokenizer,
    special: SpecialTokens,
    budget: SequenceBudget,
    noul_qtype: i64,
    temperature: f32,
    session: Session,
}

impl LayaEngine {
    fn load(dir: &Path, intra_threads: usize) -> Result<Self> {
        let config_path = dir.join("config.json");
        let tokenizer_path = dir.join("tokenizer.json");
        let model_path = dir.join("onnx/model.onnx");

        let config_bytes = fs::read(&config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?;
        let config: ModelConfigFile = serde_json::from_slice(&config_bytes)
            .with_context(|| format!("failed to parse {}", config_path.display()))?;

        let noul_qtype = config.noul_qtype()?;
        let temperature = config.noul_temperature(noul_qtype);

        let tokenizer = tokenizers::from_file(&tokenizer_path)
            .map_err(|err| anyhow::anyhow!("failed to load {}: {err}", tokenizer_path.display()))?;

        let mask_id = tokenizer
            .token_to_id(MASK_TOKEN)
            .with_context(|| format!("tokenizer missing required {MASK_TOKEN} token"))?;
        let cls_id = tokenizer
            .token_to_id(CLS_TOKEN)
            .with_context(|| format!("tokenizer missing required {CLS_TOKEN} token"))?;
        let sep_id = tokenizer
            .token_to_id(SEP_TOKEN)
            .with_context(|| format!("tokenizer missing required {SEP_TOKEN} token"))?;
        ensure!(
            cls_id == config.cls_token_id,
            "tokenizer {CLS_TOKEN} ID ({cls_id}) does not match config.json ({})",
            config.cls_token_id
        );
        ensure!(
            sep_id == config.sep_token_id,
            "tokenizer {SEP_TOKEN} ID ({sep_id}) does not match config.json ({})",
            config.sep_token_id
        );

        let environment: Environment = ort::init()
            .build()
            .context("failed to initialize ONNX Runtime environment")?;
        let session = Session::builder(&environment)
            .context("failed to create ONNX session builder")?
            .with_independent_thread_pool()
            .map_err(|err| anyhow::anyhow!("failed to enable independent ORT thread pool: {err}"))?
            .with_intra_threads(intra_threads)
            .map_err(|err| anyhow::anyhow!("failed to configure ORT intra-op threads: {err}"))?
            .with_inter_threads(1)
            .map_err(|err| anyhow::anyhow!("failed to configure ORT inter-op threads: {err}"))?
            .commit_from_file(&model_path)
            .with_context(|| format!("failed to load ONNX model from {}", model_path.display()))?;

        info!(
            model_dir = %dir.display(),
            intra_threads,
            temperature,
            max_len = config.laya.max_len,
            head_max_len = config.laya.head_max_len,
            "Loaded Laya ONNX classifier."
        );

        Ok(Self {
            tokenizer,
            special: SpecialTokens {
                cls_id,
                sep_id,
                mask_id,
                cls_token: CLS_TOKEN,
                sep_token: SEP_TOKEN,
                mask_token: MASK_TOKEN,
            },
            budget: SequenceBudget {
                max_len: config.laya.max_len,
                head_max_len: config.laya.head_max_len,
                max_option_tokens: config.laya.max_option_tokens,
            },
            noul_qtype,
            temperature,
            session,
        })
    }

    fn encode_raw(&self, text: &str) -> Result<Vec<u32>> {
        let options = EncodeOptions::no_specials();
        let encodings = self
            .tokenizer
            .encode(text, &options)
            .wait()
            .map_err(|err| anyhow::anyhow!("tokenization failed: {err}"))?;
        let encoding = encodings
            .first()
            .context("tokenizer returned empty encoding list")?;
        Ok(encoding.ids().to_vec())
    }

    fn score(&mut self, message: &str) -> Result<f32> {
        let encoded = build_noul_sequence(
            |text| self.encode_raw(text),
            self.special,
            self.budget,
            PROFANITY_QUESTION,
            [FALSE_OPTION, TRUE_OPTION],
            message,
        )?;
        let seq_len = encoded.input_ids.len();
        let seq_len_i64 = i64::try_from(seq_len).context("sequence length overflow")?;

        let input_ids = Tensor::from_array((vec![1_i64, seq_len_i64], encoded.input_ids))
            .context("failed to build input_ids tensor")?
            .into_dyn();
        let attention_mask = Tensor::from_array((vec![1_i64, seq_len_i64], vec![1_i64; seq_len]))
            .context("failed to build attention_mask tensor")?
            .into_dyn();
        let marker_pos = Tensor::from_array((vec![1_i64, 2_i64], encoded.marker_pos.to_vec()))
            .context("failed to build marker_pos tensor")?
            .into_dyn();
        let marker_mask = Tensor::from_array((vec![1_i64, 2_i64], vec![true, true]))
            .context("failed to build marker_mask tensor")?
            .into_dyn();
        let qtype = Tensor::from_array((vec![1_i64], vec![self.noul_qtype]))
            .context("failed to build qtype tensor")?
            .into_dyn();

        let inputs: Vec<(&'static str, DynValue)> = vec![
            ("input_ids", input_ids),
            ("attention_mask", attention_mask),
            ("marker_pos", marker_pos),
            ("marker_mask", marker_mask),
            ("qtype", qtype),
        ];

        let outputs = self
            .session
            .run(inputs)
            .context("ONNX Runtime inference failed")?;
        let logits = outputs
            .get("logits")
            .context("Laya ONNX model did not return a 'logits' output")?;
        let (_, data) = logits
            .try_extract_tensor::<f32>()
            .context("failed to extract f32 logits tensor")?;
        ensure!(
            data.len() >= 2,
            "expected at least 2 logits from Laya noul head, got {}",
            data.len()
        );
        let (false_logit, true_logit) = (data[0], data[1]);
        drop(outputs);

        calibrated_true_probability(false_logit, true_logit, self.temperature)
    }
}

/// Handle to a dedicated single-threaded Laya ONNX classifier with a bounded request queue.
#[derive(Debug, Clone)]
pub struct LayaClassifier {
    tx: mpsc::Sender<InferenceRequest>,
}

fn spawn_inference_worker<F>(queue_capacity: usize, mut score_fn: F) -> Result<LayaClassifier>
where
    F: FnMut(&str) -> Result<f32> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<InferenceRequest>(queue_capacity);
    std::thread::Builder::new()
        .name("laya-worker".to_owned())
        .spawn(move || {
            while let Some(req) = rx.blocking_recv() {
                let result = score_fn(&req.message);
                let _ = req.reply.send(result);
            }
        })
        .context("failed to spawn Laya inference worker thread")?;
    Ok(LayaClassifier { tx })
}

impl LayaClassifier {
    /// Loads the pinned Laya model artifacts from `model_rev_dir` and starts the worker thread.
    pub fn load(model_rev_dir: impl AsRef<Path>, intra_threads: usize) -> Result<Self> {
        let mut engine = LayaEngine::load(model_rev_dir.as_ref(), intra_threads)?;
        spawn_inference_worker(MAX_PENDING_INFERENCE, move |message| engine.score(message))
    }

    /// Scores the probability that `message` contains profanity in `[0.0, 1.0]`.
    pub async fn score_profanity(&self, message: String) -> Result<f32> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .try_send(InferenceRequest {
                message,
                reply: reply_tx,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    anyhow::anyhow!("Laya inference queue is full")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    anyhow::anyhow!("Laya inference worker stopped")
                }
            })?;
        reply_rx
            .await
            .context("Laya inference worker dropped request")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CONFIG_JSON: &str = r#"{
        "cls_token_id": 50281,
        "sep_token_id": 50282,
        "laya": {
            "max_len": 512,
            "head_max_len": 192,
            "max_option_tokens": 48,
            "qtypes": { "choice": 0, "score": 1, "noul": 2 },
            "temperature": [1.6369030475616455, 1.2514300346374512, 1.983399510383606],
            "temperature_by_options": {
                "choice:2": 1.9063563346862793,
                "noul:2": 1.983399510383606
            },
            "temperature_clamp": [0.5, 5.0]
        }
    }"#;

    const TEST_SPECIAL: SpecialTokens = SpecialTokens {
        cls_id: 101,
        sep_id: 102,
        mask_id: 103,
        cls_token: "[CLS]",
        sep_token: "[SEP]",
        mask_token: "[MASK]",
    };

    #[test]
    fn parses_laya_config_and_temperature_clamping() {
        let cfg: ModelConfigFile =
            serde_json::from_str(SAMPLE_CONFIG_JSON).expect("sample config should parse");
        let noul_qtype = cfg.noul_qtype().expect("noul qtype should exist");
        assert_eq!(noul_qtype, 2);
        let temp = cfg.noul_temperature(noul_qtype);
        assert!((temp - 1.983_399_5).abs() < 1e-6);

        assert!((clamp_temperature(Some(0.1), [0.5, 5.0]) - 0.5).abs() < f32::EPSILON);
        assert!((clamp_temperature(Some(9.0), [0.5, 5.0]) - 5.0).abs() < f32::EPSILON);
        assert!((clamp_temperature(Some(f32::NAN), [0.5, 5.0]) - 1.0).abs() < f32::EPSILON);
        assert!((clamp_temperature(None, [0.5, 5.0]) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn builds_noul_sequence_and_sanitizes_special_tokens() {
        let mut seen = Vec::new();
        let encoded = build_noul_sequence(
            |text| {
                seen.push(text.to_owned());
                let count = text.split_whitespace().count();
                let count_u32 = u32::try_from(count).expect("small test token count");
                Ok((1..=count_u32).collect())
            },
            TEST_SPECIAL,
            SequenceBudget {
                max_len: 40,
                head_max_len: 20,
                max_option_tokens: 48,
            },
            "Is [MASK] [CLS] bad?",
            ["false: [MASK] clean", "true: [SEP] profane"],
            "hello [CLS] [MASK] [SEP] world",
        )
        .expect("sequence should build");

        assert!(
            seen.iter()
                .all(|s| !s.contains("[MASK]") && !s.contains("[CLS]") && !s.contains("[SEP]"))
        );
        assert_eq!(seen[0], "noul question: Is     bad?");
        assert_eq!(seen[1], " false:   clean");
        assert_eq!(seen[2], " true:   profane");
        assert_eq!(seen[3], "hello       world");

        // [CLS] + 4 head tokens + [SEP] + [MASK] 1 2 + [MASK] 1 2 + [SEP] + 1 2 + [SEP]
        assert_eq!(
            encoded.input_ids,
            vec![101, 1, 2, 3, 4, 102, 103, 1, 2, 103, 1, 2, 102, 1, 2, 102]
        );
        assert_eq!(encoded.marker_pos, [6, 9]);
    }

    #[test]
    fn enforces_option_head_and_state_token_budgets() {
        let encoded = build_noul_sequence(
            |text| {
                let count = text.split_whitespace().count();
                let count_u32 = u32::try_from(count).expect("small test token count");
                Ok((10..10 + count_u32).collect())
            },
            TEST_SPECIAL,
            SequenceBudget {
                max_len: 40,
                head_max_len: 32,
                max_option_tokens: 6,
            },
            "w1 w2 w3 w4 w5 w6 w7 w8 w9 w10",
            ["a b c d e f g h i j", "k l m n o p q r s t"],
            "s1 s2 s3 s4 s5 s6 s7 s8 s9 s10 s11 s12",
        )
        .expect("budgeted sequence should build");

        assert_eq!(encoded.input_ids.len(), 40);
        assert_eq!(encoded.input_ids[0], 101);
        assert_eq!(*encoded.input_ids.last().expect("non-empty"), 102);

        let m0 = usize::try_from(encoded.marker_pos[0]).expect("valid marker 0");
        let m1 = usize::try_from(encoded.marker_pos[1]).expect("valid marker 1");
        assert_eq!(encoded.input_ids[m0], 103);
        assert_eq!(encoded.input_ids[m1], 103);
        // Each option was capped to max_option_tokens (6) plus 1 [MASK] token = 7 tokens.
        assert_eq!(m1 - m0, 7);

        let tight = build_noul_sequence(
            |text| {
                let count = text.split_whitespace().count();
                let count_u32 = u32::try_from(count).expect("small test token count");
                Ok((10..10 + count_u32).collect())
            },
            TEST_SPECIAL,
            SequenceBudget {
                max_len: 28,
                head_max_len: 20,
                max_option_tokens: 6,
            },
            "w1 w2 w3 w4 w5 w6 w7 w8 w9 w10",
            ["a b c d e f g h i j", "k l m n o p q r s t"],
            "s1 s2 s3 s4 s5 s6 s7 s8 s9 s10 s11 s12",
        )
        .expect("tightly budgeted sequence should build");

        assert_eq!(tight.input_ids.len(), 28);
        // opt_budget = 20 - 14 = 6 < 16, so each option is clamped to max(4, (20 - 16) / 2) = 4.
        assert_eq!(tight.marker_pos[1] - tight.marker_pos[0], 4);
    }

    #[test]
    fn calibrated_probability_behaves_correctly() {
        let even = calibrated_true_probability(1.5, 1.5, 2.0).expect("finite logits");
        assert!((even - 0.5).abs() < 1e-6);

        let high = calibrated_true_probability(-2.0, 2.0, 1.0).expect("finite logits");
        let cooler = calibrated_true_probability(-2.0, 2.0, 2.0).expect("finite logits");
        assert!(high > cooler && cooler > 0.5 && high < 1.0);

        let low = calibrated_true_probability(2.0, -2.0, 1.0).expect("finite logits");
        assert!(low > 0.0 && low < 0.5);
        assert!((high + low - 1.0).abs() < 1e-6);

        assert!(calibrated_true_probability(f32::NAN, 0.0, 1.0).is_err());
        assert!(calibrated_true_probability(0.0, f32::INFINITY, 1.0).is_err());
        assert!(calibrated_true_probability(f32::NEG_INFINITY, 0.0, 1.0).is_err());
    }

    #[test]
    fn stale_revision_pruning_removes_only_other_hex_shas() {
        let old_rev = "0123456789abcdef0123456789abcdef01234567";
        assert!(is_stale_revision_dir(old_rev, true));
        assert!(!is_stale_revision_dir(MODEL_REVISION, true));
        assert!(!is_stale_revision_dir(old_rev, false));
        assert!(!is_stale_revision_dir("notes", true));
        assert!(!is_stale_revision_dir(
            "0123456789ABCDEF0123456789abcdef01234567",
            true
        ));

        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir(temp.path().join(old_rev)).expect("old rev dir");
        fs::create_dir(temp.path().join(MODEL_REVISION)).expect("current rev dir");
        fs::create_dir(temp.path().join("keep-me")).expect("unrelated dir");
        fs::write(temp.path().join(old_rev).join("marker"), b"x").expect("marker");

        prune_stale_revisions(temp.path());

        assert!(!temp.path().join(old_rev).exists());
        assert!(temp.path().join(MODEL_REVISION).exists());
        assert!(temp.path().join("keep-me").exists());
    }

    #[test]
    fn verified_manifest_marker_checks_contents_and_sizes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rev_dir = temp.path().join(MODEL_REVISION);
        fs::create_dir_all(rev_dir.join("onnx")).expect("create dirs");
        assert!(!is_cache_verified(&rev_dir));

        for spec in &ARTIFACTS {
            let file = File::create(rev_dir.join(spec.rel_path)).expect("create artifact");
            file.set_len(spec.size_bytes).expect("set size");
        }
        write_verified_marker(&rev_dir).expect("write marker");
        assert!(is_cache_verified(&rev_dir));

        // Corrupting the size invalidates the manifest immediately without hashing.
        File::create(rev_dir.join("config.json"))
            .expect("truncate")
            .set_len(1)
            .expect("set short len");
        assert!(!is_cache_verified(&rev_dir));
    }

    #[tokio::test]
    async fn inference_worker_serializes_and_bounds_queue() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut started_tx = Some(started_tx);
        let mut release_rx = Some(release_rx);

        let in_flight_w = Arc::clone(&in_flight);
        let max_in_flight_w = Arc::clone(&max_in_flight);
        let classifier = spawn_inference_worker(1, move |msg| {
            let cur = in_flight_w.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight_w.fetch_max(cur, Ordering::SeqCst);
            if msg == "first" {
                if let Some(tx) = started_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.take() {
                    let _ = rx.blocking_recv();
                }
            }
            in_flight_w.fetch_sub(1, Ordering::SeqCst);
            Ok(0.5)
        })
        .expect("spawn worker");

        let c1 = classifier.clone();
        let t1 = tokio::spawn(async move { c1.score_profanity("first".to_owned()).await });
        started_rx.await.expect("first task entered worker");

        // Capacity is 1: "second" occupies the bounded slot, "third" is rejected immediately.
        let c2 = classifier.clone();
        let t2 = tokio::spawn(async move { c2.score_profanity("second".to_owned()).await });
        tokio::task::yield_now().await;

        let err = classifier
            .score_profanity("third".to_owned())
            .await
            .expect_err("full queue should reject excess load");
        assert!(err.to_string().contains("queue is full"), "got: {err}");

        release_tx.send(()).expect("release worker");
        assert!((t1.await.expect("t1 join").expect("t1 ok") - 0.5).abs() < f32::EPSILON);
        assert!((t2.await.expect("t2 join").expect("t2 ok") - 0.5).abs() < f32::EPSILON);
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    }
}
