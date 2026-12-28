use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ort::environment::Environment;
use ort::session::Session;
use ort::value::{DynValue, Tensor};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokenizers::{EncodeOptions, Tokenizer};
use tracing::{debug, info};

/// Pinned Hugging Face commit for `onnx-community/laya-ONNX`.
const MODEL_REVISION: &str = "42e2a6e3b3708c8ff5f61f4aa75c314b1449199b";
const MODEL_BASE_URL: &str = "https://huggingface.co/onnx-community/laya-ONNX/resolve";

/// Special mask token expected by Laya checkpoints.
const MASK_TOKEN: &str = "[MASK]";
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
    mask_token: &'static str,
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
    let clean_instructions = instructions.replace(special.mask_token, " ");
    let mut head_ids = encode_raw(&format!("noul question: {clean_instructions}"))?;

    let mut opt_ids: Vec<Vec<u32>> = Vec::with_capacity(options.len());
    for option in options {
        let clean_option = option.replace(special.mask_token, " ");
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
    let clean_state = state.replace(special.mask_token, " ");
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

async fn download_artifact(
    client: &reqwest::Client,
    spec: &ArtifactSpec,
    dest: &Path,
) -> Result<()> {
    let parent = dest
        .parent()
        .with_context(|| format!("artifact path {} has no parent directory", dest.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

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
        .with_context(|| format!("failed to GET {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("failed to download {}: HTTP {status}", spec.rel_path);
    }

    let tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
    let mut writer = BufWriter::with_capacity(HASH_BUFFER_SIZE, tmp);
    let mut hasher = Sha256::new();
    let mut received: u64 = 0;

    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("error reading stream for {}", spec.rel_path))?
    {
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

    let actual_sha = format_hex_lower(&hasher.finalize());
    ensure!(
        actual_sha == spec.sha256,
        "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
        spec.rel_path,
        spec.sha256
    );
    ensure!(
        received == spec.size_bytes,
        "size mismatch for {}: expected {} bytes, got {received}",
        spec.rel_path,
        spec.size_bytes
    );

    tmp.persist(dest)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to persist artifact to {}", dest.display()))?;

    info!(
        file = spec.rel_path,
        size_bytes = received,
        "Downloaded and verified Laya ONNX artifact."
    );
    Ok(())
}

/// Ensures all pinned `onnx-community/laya-ONNX` artifacts exist and match their SHA-256 digests.
pub async fn ensure_model_artifacts(model_dir: impl AsRef<Path>) -> Result<PathBuf> {
    let rev_dir = model_dir.as_ref().join(MODEL_REVISION);
    let client = reqwest::Client::builder()
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(DOWNLOAD_READ_TIMEOUT)
        .build()
        .context("failed to build HTTP client for model downloads")?;

    for spec in &ARTIFACTS {
        let dest = rev_dir.join(spec.rel_path);
        if dest.is_file() {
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
        }
        download_artifact(&client, spec, &dest).await?;
    }

    Ok(rev_dir)
}

/// In-process local Laya System-1 ONNX classifier running on CPU.
pub struct LayaClassifier {
    tokenizer: Tokenizer,
    special: SpecialTokens,
    budget: SequenceBudget,
    noul_qtype: i64,
    temperature: f32,
    session: Mutex<Session>,
}

impl LayaClassifier {
    /// Loads the pinned Laya model artifacts from `model_rev_dir`.
    pub fn load(model_rev_dir: impl AsRef<Path>, intra_threads: usize) -> Result<Self> {
        let dir = model_rev_dir.as_ref();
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
            .token_to_id("[CLS]")
            .context("tokenizer missing required [CLS] token")?;
        let sep_id = tokenizer
            .token_to_id("[SEP]")
            .context("tokenizer missing required [SEP] token")?;
        ensure!(
            cls_id == config.cls_token_id,
            "tokenizer [CLS] ID ({cls_id}) does not match config.json ({})",
            config.cls_token_id
        );
        ensure!(
            sep_id == config.sep_token_id,
            "tokenizer [SEP] ID ({sep_id}) does not match config.json ({})",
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
                mask_token: MASK_TOKEN,
            },
            budget: SequenceBudget {
                max_len: config.laya.max_len,
                head_max_len: config.laya.head_max_len,
                max_option_tokens: config.laya.max_option_tokens,
            },
            noul_qtype,
            temperature,
            session: Mutex::new(session),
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

    fn score_blocking(&self, message: &str) -> Result<f32> {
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

        let (false_logit, true_logit) = {
            let mut session = self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("Laya ONNX session mutex poisoned"))?;
            let outputs = session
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
            let pair = (data[0], data[1]);
            drop(outputs);
            drop(session);
            pair
        };

        calibrated_true_probability(false_logit, true_logit, self.temperature)
    }

    /// Scores the probability that `message` contains profanity in `[0.0, 1.0]`.
    pub async fn score_profanity(self: &Arc<Self>, message: String) -> Result<f32> {
        let classifier = Arc::clone(self);
        tokio::task::spawn_blocking(move || classifier.score_blocking(&message))
            .await
            .context("Laya inference task panicked")?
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
    fn builds_noul_sequence_and_sanitizes_mask_tokens() {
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
            "Is [MASK] bad?",
            ["false: [MASK] clean", "true: profane"],
            "hello [MASK] world",
        )
        .expect("sequence should build");

        assert!(seen.iter().all(|s| !s.contains("[MASK]")));
        assert_eq!(seen[0], "noul question: Is   bad?");
        assert_eq!(seen[1], " false:   clean");
        assert_eq!(seen[2], " true: profane");
        assert_eq!(seen[3], "hello   world");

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
}
