// ------------------------------------------------------------------
//  Router
// ------------------------------------------------------------------

use crate::util::get_user_home_path;
use std::fs;

// API
// ------------------------------------------------------------------

pub fn ensure_assets_env() {
  // Respect user override
  if std::env::var_os("KOKORO_TTS_DATA_DIRECTORY").is_some() {
    return;
  }
  let home = match get_user_home_path() {
    Some(h) => h,
    None => return,
  };
  let kokoro_assets_dir = home.join(".cache/k");
  let whisper_dir = home.join(".whisper-models");

  // Check if the expected files already exist
  let bin_path = kokoro_assets_dir.join("0.bin");
  let onnx_path = kokoro_assets_dir.join("0.onnx");
  let whisper_small_path = whisper_dir.join("ggml-small-q5_1.bin");
  let whisper_tiny_path = whisper_dir.join("ggml-tiny.bin");

  let all_exist = bin_path.exists()
    && onnx_path.exists()
    && whisper_small_path.exists()
    && whisper_tiny_path.exists();

  // When the assets are not present at location, extract them from the binary itself
  // (they are bundled in the binary file. See: embedded_* functions in this file)
  if !all_exist {
    // extract models to disk
    let _ = fs::remove_dir_all(&kokoro_assets_dir);
    let _ = fs::remove_dir_all(&whisper_dir);
    if fs::create_dir_all(&kokoro_assets_dir).is_ok() && fs::create_dir_all(&whisper_dir).is_ok() {
      let _ = fs::write(bin_path, embedded_kokoro_0_bin());
      let _ = fs::write(onnx_path, embedded_kokoro_0_onnx());
      let _ = fs::write(whisper_small_path, embedded_whisper_small());
      let _ = fs::write(whisper_tiny_path, embedded_whisper_tiny());
      // extract supertonic2 files
      let sup_dir = home.join(".vtmate").join("tts");
      if fs::create_dir_all(&sup_dir).is_ok() {
        for rel in SUPERTONIC2_FILES {
          let path = sup_dir.join(rel);
          let _ = fs::write(path, embedded_supertonic2_file(rel));
        }
      }
    }
  }

  unsafe {
    std::env::set_var("KOKORO_TTS_DATA_DIRECTORY", kokoro_assets_dir.as_os_str());
  }
}

/// The printable quicksheet, embedded straight from the repo (it is small
/// and already committed, unlike the downloaded model assets above, so it
/// needs no build.rs step to land in OUT_DIR first). Used by
/// `--render-quicksheet-pdf`.
pub fn quicksheet_pdf_bytes() -> &'static [u8] {
  include_bytes!("../docs/en/quicksheet.pdf")
}

// PRIVATE
// ------------------------------------------------------------------

// SUPERTONIC2
// ------------------------------------------------------------------

const SUPERTONIC2_FILES: &[&str] = &[
  "onnx/vector_estimator.onnx",
  "onnx/duration_predictor.onnx",
  "onnx/tts.json",
  "onnx/text_encoder.onnx",
  "onnx/vocoder.onnx",
  "onnx/unicode_indexer.json",
  "config.json",
  "voice_styles/F4.json",
  "voice_styles/F5.json",
  "voice_styles/M1.json",
  "voice_styles/F2.json",
  "voice_styles/F3.json",
  "voice_styles/M4.json",
  "voice_styles/M5.json",
  "voice_styles/F1.json",
  "voice_styles/M2.json",
  "voice_styles/M3.json",
];

pub fn ensure_supertonic2_assets() {
  // Respect user override
  if std::env::var_os("SUPERTONIC2_DATA_DIRECTORY").is_some() {
    return;
  }
  let home = match get_user_home_path() {
    Some(h) => h,
    None => return,
  };
  let base = home.join(".vtmate");
  let sup_dir = base.join("tts/supertonic2-model");

  let mut all_exist = true;
  for rel in SUPERTONIC2_FILES {
    let path = sup_dir.join(rel);
    if !path.exists() {
      all_exist = false;
      break;
    }
  }
  if !all_exist {
    // Extract supertonic2 files from embedded binary
    let _ = fs::remove_dir_all(&sup_dir);
    if fs::create_dir_all(&sup_dir).is_ok() {
      for rel in SUPERTONIC2_FILES {
        let path = sup_dir.join(rel);
        if let Some(parent) = path.parent() {
          let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, embedded_supertonic2_file(rel));
      }
    }
  }

  unsafe {
    std::env::set_var("SUPERTONIC2_DATA_DIRECTORY", sup_dir.as_os_str());
  }
}

// Embedded supertonic2 functions
fn embedded_supertonic2_vector_estimator_onnx() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/onnx/vector_estimator.onnx"
  ))
}
fn embedded_supertonic2_duration_predictor_onnx() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/onnx/duration_predictor.onnx"
  ))
}
fn embedded_supertonic2_tts_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/onnx/tts.json"
  ))
}
fn embedded_supertonic2_text_encoder_onnx() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/onnx/text_encoder.onnx"
  ))
}
fn embedded_supertonic2_vocoder_onnx() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/onnx/vocoder.onnx"
  ))
}
fn embedded_supertonic2_unicode_indexer_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/onnx/unicode_indexer.json"
  ))
}
fn embedded_supertonic2_config_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/config.json"
  ))
}
fn embedded_supertonic2_voice_m1_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/M1.json"
  ))
}
fn embedded_supertonic2_voice_m2_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/M2.json"
  ))
}
fn embedded_supertonic2_voice_m3_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/M3.json"
  ))
}
fn embedded_supertonic2_voice_m4_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/M4.json"
  ))
}
fn embedded_supertonic2_voice_m5_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/M5.json"
  ))
}
fn embedded_supertonic2_voice_f1_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/F1.json"
  ))
}
fn embedded_supertonic2_voice_f2_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/F2.json"
  ))
}
fn embedded_supertonic2_voice_f3_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/F3.json"
  ))
}
fn embedded_supertonic2_voice_f4_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/F4.json"
  ))
}
fn embedded_supertonic2_voice_f5_json() -> &'static [u8] {
  include_bytes!(concat!(
    env!("OUT_DIR"),
    "/embedded/supertonic2-model/voice_styles/F5.json"
  ))
}

fn embedded_supertonic2_file(rel: &str) -> &'static [u8] {
  match rel {
    "onnx/vector_estimator.onnx" => embedded_supertonic2_vector_estimator_onnx(),
    "onnx/duration_predictor.onnx" => embedded_supertonic2_duration_predictor_onnx(),
    "onnx/tts.json" => embedded_supertonic2_tts_json(),
    "onnx/text_encoder.onnx" => embedded_supertonic2_text_encoder_onnx(),
    "onnx/vocoder.onnx" => embedded_supertonic2_vocoder_onnx(),
    "onnx/unicode_indexer.json" => embedded_supertonic2_unicode_indexer_json(),
    "config.json" => embedded_supertonic2_config_json(),
    "voice_styles/M1.json" => embedded_supertonic2_voice_m1_json(),
    "voice_styles/M2.json" => embedded_supertonic2_voice_m2_json(),
    "voice_styles/M3.json" => embedded_supertonic2_voice_m3_json(),
    "voice_styles/M4.json" => embedded_supertonic2_voice_m4_json(),
    "voice_styles/M5.json" => embedded_supertonic2_voice_m5_json(),
    "voice_styles/F1.json" => embedded_supertonic2_voice_f1_json(),
    "voice_styles/F2.json" => embedded_supertonic2_voice_f2_json(),
    "voice_styles/F3.json" => embedded_supertonic2_voice_f3_json(),
    "voice_styles/F4.json" => embedded_supertonic2_voice_f4_json(),
    "voice_styles/F5.json" => embedded_supertonic2_voice_f5_json(),
    _ => panic!("Unknown supertonic2 file {}", rel),
  }
}

// SUPERTONIC3 (Supertonic 3, multilingual)
// ------------------------------------------------------------------

const SUPERTONIC3_FILES: &[&str] = &[
  "onnx/duration_predictor.onnx",
  "onnx/text_encoder.onnx",
  "onnx/tts.json",
  "onnx/unicode_indexer.json",
  "onnx/vector_estimator.onnx",
  "onnx/vocoder.onnx",
  "config.json",
  "voice_styles/F1.json",
  "voice_styles/F2.json",
  "voice_styles/F3.json",
  "voice_styles/F4.json",
  "voice_styles/F5.json",
  "voice_styles/M1.json",
  "voice_styles/M2.json",
  "voice_styles/M3.json",
  "voice_styles/M4.json",
  "voice_styles/M5.json",
  "speaker_encoder.onnx",
];

pub fn ensure_supertonic3_assets() {
  // Respect user override
  if std::env::var_os("SUPERTONIC3_DATA_DIRECTORY").is_some() {
    return;
  }
  let home = match get_user_home_path() {
    Some(h) => h,
    None => return,
  };
  let model_dir = home.join(".vtmate").join("tts").join("supertonic3-model");

  let all_exist = SUPERTONIC3_FILES
    .iter()
    .all(|rel| model_dir.join(rel).exists());
  if !all_exist {
    // Extract supertonic3 files from the embedded binary
    let _ = fs::remove_dir_all(&model_dir);
    if fs::create_dir_all(&model_dir).is_ok() {
      for rel in SUPERTONIC3_FILES {
        let path = model_dir.join(rel);
        if let Some(parent) = path.parent() {
          let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, embedded_supertonic3_file(rel));
      }
    }
  }

  unsafe {
    std::env::set_var("SUPERTONIC3_DATA_DIRECTORY", model_dir.as_os_str());
  }
}

fn embedded_supertonic3_file(rel: &str) -> &'static [u8] {
  match rel {
    "onnx/duration_predictor.onnx" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/onnx/duration_predictor.onnx"
    )),
    "onnx/text_encoder.onnx" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/onnx/text_encoder.onnx"
    )),
    "onnx/tts.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/onnx/tts.json"
    )),
    "onnx/unicode_indexer.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/onnx/unicode_indexer.json"
    )),
    "onnx/vector_estimator.onnx" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/onnx/vector_estimator.onnx"
    )),
    "onnx/vocoder.onnx" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/onnx/vocoder.onnx"
    )),
    "config.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/config.json"
    )),
    "voice_styles/F1.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/F1.json"
    )),
    "voice_styles/F2.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/F2.json"
    )),
    "voice_styles/F3.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/F3.json"
    )),
    "voice_styles/F4.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/F4.json"
    )),
    "voice_styles/F5.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/F5.json"
    )),
    "voice_styles/M1.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/M1.json"
    )),
    "voice_styles/M2.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/M2.json"
    )),
    "voice_styles/M3.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/M3.json"
    )),
    "voice_styles/M4.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/M4.json"
    )),
    "voice_styles/M5.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/voice_styles/M5.json"
    )),
    "speaker_encoder.onnx" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/supertonic3-model/speaker_encoder.onnx"
    )),
    _ => panic!("Unknown supertonic3 file {}", rel),
  }
}

fn embedded_kokoro_0_bin() -> &'static [u8] {
  include_bytes!(concat!(env!("OUT_DIR"), "/embedded/0.bin"))
}

fn embedded_kokoro_0_onnx() -> &'static [u8] {
  include_bytes!(concat!(env!("OUT_DIR"), "/embedded/0.onnx"))
}

fn embedded_whisper_small() -> &'static [u8] {
  include_bytes!(concat!(env!("OUT_DIR"), "/embedded/ggml-small-q5_1.bin"))
}

fn embedded_whisper_tiny() -> &'static [u8] {
  include_bytes!(concat!(env!("OUT_DIR"), "/embedded/ggml-tiny.bin"))
}

// MEMORY EMBEDDING MODEL (multilingual-e5-small, see src/embedding.rs)
// ------------------------------------------------------------------

const MEMORY_EMBEDDING_FILES: &[&str] = &["model.onnx", "tokenizer.json"];

pub fn ensure_memory_embedding_assets() {
  // Respect user override
  if std::env::var_os("VTMATE_MEMORY_EMBEDDING_DIRECTORY").is_some() {
    return;
  }
  let home = match get_user_home_path() {
    Some(h) => h,
    None => return,
  };
  let model_dir = home.join(".vtmate").join("memory").join("embedding-model");

  let all_exist = MEMORY_EMBEDDING_FILES
    .iter()
    .all(|rel| model_dir.join(rel).exists());
  if !all_exist {
    let _ = fs::remove_dir_all(&model_dir);
    if fs::create_dir_all(&model_dir).is_ok() {
      for rel in MEMORY_EMBEDDING_FILES {
        let _ = fs::write(model_dir.join(rel), embedded_memory_embedding_file(rel));
      }
    }
  }

  unsafe {
    std::env::set_var("VTMATE_MEMORY_EMBEDDING_DIRECTORY", model_dir.as_os_str());
  }
}

fn embedded_memory_embedding_file(rel: &str) -> &'static [u8] {
  match rel {
    "model.onnx" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/memory-embedding-model/model.onnx"
    )),
    "tokenizer.json" => include_bytes!(concat!(
      env!("OUT_DIR"),
      "/embedded/memory-embedding-model/tokenizer.json"
    )),
    _ => &[],
  }
}
