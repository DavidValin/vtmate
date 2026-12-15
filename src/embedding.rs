// ------------------------------------------------------------------
//  Sentence embeddings (long-term memory)
// ------------------------------------------------------------------
//
// Runs intfloat/multilingual-e5-small (int8 ONNX export, ~100 languages,
// 384 dimensions) through the same `ort` runtime the TTS engines link, with
// the `tokenizers` crate for the XLM-R tokenizer. The model files live in
// `~/.vtmate/memory/embedding-model/` (extracted from the binary by
// `assets::ensure_memory_embedding_assets`, override with the
// VTMATE_MEMORY_EMBEDDING_DIRECTORY environment variable).
//
// Output vectors are mean-pooled over the attention mask and L2-normalised,
// so cosine distance between them is `1 - dot`. e5 models expect a
// "query: " / "passage: " prefix: `embed_query` is for the text being
// looked up, `embed_passage` for the memories being stored.

use anyhow::{Context, anyhow};
use ort::session::{Session, builder::GraphOptimizationLevel};
use ort::value::Tensor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokenizers::{Tokenizer, TruncationParams};

// API
// ------------------------------------------------------------------

pub const MODEL_FILE: &str = "model.onnx";
pub const TOKENIZER_FILE: &str = "tokenizer.json";
pub const QUERY_PREFIX: &str = "query: ";
pub const PASSAGE_PREFIX: &str = "passage: ";

/// Directory holding `model.onnx` and `tokenizer.json`.
pub fn model_dir() -> PathBuf {
  match std::env::var_os("VTMATE_MEMORY_EMBEDDING_DIRECTORY") {
    Some(dir) => PathBuf::from(dir),
    None => crate::memory::memory_dir().join("embedding-model"),
  }
}

/// Embedding of a lookup text (adds the e5 "query: " prefix).
pub fn embed_query(text: &str) -> anyhow::Result<Vec<f32>> {
  embed_text(&format!("{QUERY_PREFIX}{}", text.trim()))
}

/// Embedding of a stored memory (adds the e5 "passage: " prefix).
pub fn embed_passage(text: &str) -> anyhow::Result<Vec<f32>> {
  embed_text(&format!("{PASSAGE_PREFIX}{}", text.trim()))
}

/// Load the model on a background thread so the first recall does not pay for it.
pub fn warm_up() {
  std::thread::spawn(|| {
    let _ = embed_text("");
  });
}

/// Tests only: replace the model with a deterministic function, so code that
/// embeds (the memory tools) runs without the 118 MB model.
#[cfg(test)]
pub fn install_fake_embedder(f: fn(&str) -> Vec<f32>) {
  let mut guard = EMBEDDER
    .get_or_init(|| Mutex::new(State::Unloaded))
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  *guard = State::Fake(f);
}

pub struct Embedder {
  session: Session,
  tokenizer: Tokenizer,
  /// BERT-style exports take `token_type_ids`, XLM-R style ones do not.
  wants_token_type_ids: bool,
}

impl Embedder {
  pub fn load(dir: &Path) -> anyhow::Result<Self> {
    let tokenizer_path = dir.join(TOKENIZER_FILE);
    let model_path = dir.join(MODEL_FILE);
    let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
      .map_err(|e| anyhow!("{e}"))
      .with_context(|| format!("loading {}", tokenizer_path.display()))?;
    tokenizer
      .with_truncation(Some(TruncationParams {
        max_length: MAX_TOKENS,
        ..Default::default()
      }))
      .map_err(|e| anyhow!("{e}"))?;
    // The builder's own errors carry the builder back and are not Send + Sync,
    // so they cannot go through `?` into anyhow directly.
    let session = Session::builder()?
      .with_optimization_level(GraphOptimizationLevel::Level3)
      .map_err(|e| anyhow!("session options: {e}"))?
      .with_intra_threads(2)
      .map_err(|e| anyhow!("session options: {e}"))?
      .commit_from_file(&model_path)
      .map_err(|e| anyhow!("{e}"))
      .with_context(|| format!("loading {}", model_path.display()))?;
    let wants_token_type_ids = session
      .inputs()
      .iter()
      .any(|input| input.name() == "token_type_ids");
    Ok(Embedder {
      session,
      tokenizer,
      wants_token_type_ids,
    })
  }

  /// Mean-pooled, L2-normalised sentence vector of `text` (prefix included by caller).
  pub fn embed(&mut self, text: &str) -> anyhow::Result<Vec<f32>> {
    let encoding = self
      .tokenizer
      .encode(text, true)
      .map_err(|e| anyhow!("tokenizing: {e}"))?;
    let n = encoding.get_ids().len();
    anyhow::ensure!(n > 0, "tokenizer produced no tokens");
    let ids: Vec<i64> = encoding.get_ids().iter().map(|&v| v as i64).collect();
    let mask: Vec<i64> = encoding
      .get_attention_mask()
      .iter()
      .map(|&v| v as i64)
      .collect();
    let shape = [1i64, n as i64];

    let outputs = if self.wants_token_type_ids {
      let types: Vec<i64> = encoding.get_type_ids().iter().map(|&v| v as i64).collect();
      self.session.run(ort::inputs! {
        "input_ids" => Tensor::from_array((shape, ids))?,
        "attention_mask" => Tensor::from_array((shape, mask.clone()))?,
        "token_type_ids" => Tensor::from_array((shape, types))?,
      })?
    } else {
      self.session.run(ort::inputs! {
        "input_ids" => Tensor::from_array((shape, ids))?,
        "attention_mask" => Tensor::from_array((shape, mask.clone()))?,
      })?
    };

    // last_hidden_state: [1, seq, hidden]
    let (out_shape, data) = outputs[0].try_extract_tensor::<f32>()?;
    anyhow::ensure!(
      out_shape.len() == 3,
      "unexpected embedding output rank {}",
      out_shape.len()
    );
    let seq = out_shape[1] as usize;
    let hidden = out_shape[2] as usize;
    anyhow::ensure!(
      seq == n && data.len() == seq * hidden,
      "unexpected embedding output shape {:?} for {} tokens",
      &out_shape[..],
      n
    );

    let mut pooled = vec![0f32; hidden];
    let mut count = 0f32;
    for (t, &m) in mask.iter().enumerate() {
      if m == 0 {
        continue;
      }
      count += 1.0;
      for (p, v) in pooled.iter_mut().zip(&data[t * hidden..(t + 1) * hidden]) {
        *p += v;
      }
    }
    if count > 0.0 {
      for p in pooled.iter_mut() {
        *p /= count;
      }
    }
    let norm = pooled.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
      for p in pooled.iter_mut() {
        *p /= norm;
      }
    }
    Ok(pooled)
  }
}

// PRIVATE
// ------------------------------------------------------------------

/// Memories are a sentence or two; e5-small accepts 512 tokens.
const MAX_TOKENS: usize = 256;

enum State {
  Unloaded,
  Ready(Embedder),
  /// Model files missing or unreadable: remembered for the process so each
  /// turn does not retry a 100 MB load that cannot succeed.
  Failed(String),
  #[cfg(test)]
  Fake(fn(&str) -> Vec<f32>),
}

static EMBEDDER: OnceLock<Mutex<State>> = OnceLock::new();

/// Embed `text` (prefix included) with the process-wide model, loading it on
/// first use. An empty `text` only loads the model.
fn embed_text(text: &str) -> anyhow::Result<Vec<f32>> {
  let mut guard = EMBEDDER
    .get_or_init(|| Mutex::new(State::Unloaded))
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  if matches!(*guard, State::Unloaded) {
    let dir = model_dir();
    let started = Instant::now();
    *guard = match Embedder::load(&dir) {
      Ok(embedder) => {
        crate::log::log(
          "info",
          &format!(
            "memory: embedding model loaded from {} in {:.0?}",
            dir.display(),
            started.elapsed()
          ),
        );
        State::Ready(embedder)
      }
      Err(e) => {
        let msg = format!("{e:#}");
        crate::log::log(
          "error",
          &format!("memory: embedding model unavailable, memory is disabled: {msg}"),
        );
        State::Failed(msg)
      }
    };
  }
  match &mut *guard {
    State::Ready(embedder) => {
      if text.is_empty() {
        Ok(vec![])
      } else {
        embedder.embed(text)
      }
    }
    State::Failed(msg) => Err(anyhow!("embedding model unavailable: {msg}")),
    #[cfg(test)]
    State::Fake(f) => Ok(f(text)),
    State::Unloaded => unreachable!("embedder state resolved above"),
  }
}
