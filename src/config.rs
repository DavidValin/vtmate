// ------------------------------------------------------------------
//  Config
// ------------------------------------------------------------------

use crate::tts;
use crate::util::get_user_home_path;
use anyhow::Error;
use clap::Parser;
use cpal::Device;
use cpal::traits::DeviceTrait;
use serde::{Deserialize, Serialize};
use serde_ini::from_str;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, create_dir_all, read_to_string};
use std::io::Write;
use std::panic;
use url::Url;

// API
// ------------------------------------------------------------------

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct AgentSettings {
  pub name: String,
  pub language: String,
  pub tts: String,
  pub voice: String,
  pub provider: String,
  pub baseurl: String,
  pub model: String,
  #[serde(default)]
  pub api_key: String,
  /// Model for the background memory extraction when it should differ from
  /// `model` (same provider, baseurl and api key). Empty: the agent's own
  /// model. A small conversational model is often too weak an extractor.
  #[serde(default)]
  pub memory_model: String,
  /// Whether facts are extracted from this agent's turns and stored
  /// (`memory_save = true|false`). Memory is opt-in: off when the line is absent.
  #[serde(default, deserialize_with = "bool_from_str_or_bool")]
  pub memory_save: bool,
  /// Whether this agent's replies get the stored memories relevant to what
  /// was said added to their system prompt (`memory_remember = true|false`).
  /// Off when the line is absent.
  #[serde(default, deserialize_with = "bool_from_str_or_bool")]
  pub memory_remember: bool,
  /// Memories recalled into this agent's system prompt per reply, while
  /// `memory_remember` is on. 3 when the line is absent.
  #[serde(default = "default_memory_recall_max")]
  pub memory_recall_max: usize,
  pub system_prompt: String,
  #[serde(deserialize_with = "bool_from_str_or_bool")]
  pub ptt: bool,
  pub whisper_model_path: String,
  pub sound_threshold_peak: f32,
  pub end_silence_ms: u64,
  pub voice_speed: f32,
  /// Name of the `[system_prompt]` block this prompt was pulled from, when
  /// the agent wrote `system_prompt = @<name>`. `save_settings` writes the
  /// prompt back under the same name instead of inventing a new one. Never
  /// read from, nor written to, the file itself.
  #[serde(skip)]
  pub system_prompt_name: Option<String>,
  #[serde(default, deserialize_with = "parse_tools")]
  pub tools: Vec<String>,
}

/// Spelled out rather than derived so that `memory_recall_max` starts at its
/// file default; everything else is empty, off or zero, memory included.
impl Default for AgentSettings {
  fn default() -> Self {
    AgentSettings {
      name: String::new(),
      language: String::new(),
      tts: String::new(),
      voice: String::new(),
      provider: String::new(),
      baseurl: String::new(),
      model: String::new(),
      api_key: String::new(),
      memory_model: String::new(),
      memory_save: false,
      memory_remember: false,
      memory_recall_max: DEFAULT_MEMORY_RECALL_MAX,
      system_prompt: String::new(),
      ptt: false,
      whisper_model_path: String::new(),
      sound_threshold_peak: 0.0,
      end_silence_ms: 0,
      voice_speed: 0.0,
      system_prompt_name: None,
      tools: Vec::new(),
    }
  }
}

/// Memories recalled per reply when an agent does not say.
pub const DEFAULT_MEMORY_RECALL_MAX: usize = 3;
/// Most an agent may ask for; the prompt gets long and the hits poor past this.
pub const MEMORY_RECALL_MAX_LIMIT: usize = 10;

fn default_memory_recall_max() -> usize {
  DEFAULT_MEMORY_RECALL_MAX
}

fn validate_memory_recall_max(value: usize) -> Result<(), std::io::Error> {
  if value > MEMORY_RECALL_MAX_LIMIT {
    return Err(std::io::Error::new(
      std::io::ErrorKind::InvalidInput,
      format!(
        "memory_recall_max must be between 0 and {}, got {}",
        MEMORY_RECALL_MAX_LIMIT, value
      ),
    ));
  }
  Ok(())
}

#[derive(Parser, Debug, Clone)]
#[clap(version = env!("CARGO_PKG_VERSION"))]
#[command(group(clap::ArgGroup::new("daemon_cmd").multiple(false)))]
#[command(group(clap::ArgGroup::new("voice_clone_cmd").multiple(false)))]
pub struct Args {
  #[arg(
    short = 'p',
    long = "prompt",
    value_name = "PROMPT",
    help = "initialize with a text prompt"
  )]
  pub prompt: Option<String>,

  #[arg(
    short = 'i',
    long = "prompt-file",
    value_name = "FILE",
    default_missing_value = "-",
    help = "initialize with a file prompt (use '-' for STDIN (runs in quiet mode))"
  )]
  pub prompt_file: Option<String>,

  #[arg(long, action = clap::ArgAction::SetTrue, help = "run the program in verbose mode")]
  pub verbose: bool,

  #[arg(
    long = "nb",
    alias = "no-banner",
    action = clap::ArgAction::SetTrue,
    help = "do not render the vtmate banner"
  )]
  pub no_banner: bool,

  #[arg(long, action=clap::ArgAction::SetTrue, help = "list all voices for all languages and tts systems")]
  pub list_voices: bool,

  #[arg(
    long = "render-quicksheet-pdf",
    action = clap::ArgAction::SetTrue,
    conflicts_with_all = ["read_file", "read_file_stdout", "quiet", "prompt", "prompt_file", "debate", "list_voices", "daemon", "daemon_foreground", "daemon_stop", "daemon_status", "clone_voice", "refine_voice", "stt"],
    help = "write the printable quicksheet PDF to the current folder and exit"
  )]
  pub render_quicksheet_pdf: bool,

  #[arg(
    short = 'c',
    long = "config",
    value_name = "AGENTS_FILE",
    help = "use a specific agents file instead of ~/.vtmate/agents"
  )]
  pub config: Option<String>,

  #[arg(short = 'a', long = "agent", value_parser=validate_agent_name, help = "set a specific initial agent")]
  pub agent: Option<String>,

  #[arg(
    long,
    help = "override for this session the ptt setting for all agents independently of its settings"
  )]
  pub ptt: Option<bool>,

  #[arg(long, action=clap::ArgAction::SetTrue)]
  pub get_memories: bool,

  /// Get memories by subject
  #[arg(long, value_name="SUBJECT", action=clap::ArgAction::Set)]
  pub get_memories_by_subject: Option<String>,

  /// Get memories by predicate
  #[arg(long, value_name="PREDICATE", action=clap::ArgAction::Set)]
  pub get_memories_by_predicate: Option<String>,

  /// Get memories by object
  #[arg(long, value_name="OBJECT", action=clap::ArgAction::Set)]
  pub get_memories_by_object: Option<String>,

  /// Get memories by location
  #[arg(long, value_name="LOCATION", action=clap::ArgAction::Set)]
  pub get_memories_by_location: Option<String>,

  /// Get memories stored during a given agent's turns
  #[arg(long, value_name="AGENT", action=clap::ArgAction::Set)]
  pub get_memories_by_agent: Option<String>,

  /// Write every memory to a file as JSON lines (`-` for stdout), then exit
  #[arg(long, value_name="FILE", action=clap::ArgAction::Set)]
  pub export_memories: Option<String>,

  /// Load memories from a file (JSON lines as exported, or `subject | predicate | object | location` per line; `-` for stdin), then exit. With -a, untagged lines get that agent
  #[arg(long, value_name="FILE", action=clap::ArgAction::Set)]
  pub import_memories: Option<String>,

  /// Query memory using embeddings and print results
  #[arg(long, value_name="QUERY", action=clap::ArgAction::Set)]
  pub query_memory: Option<String>,

  #[arg(long, num_args=2.., value_name = "AGENT1 AGENT2 SUBJECT", help = "enable debate mode with two agents and an initial subject; the subject can be given here or via -p/-i instead, never both")]
  pub debate: Option<Vec<String>>,

  #[arg(
    long = "max-turns",
    value_name = "N",
    value_parser = clap::value_parser!(u64).range(1..),
    help = "end the program after N debate turns (one agent reply is one turn); a debate (re)started from the Ctrl+D popup instead switches to conversation mode"
  )]
  pub max_turns: Option<u64>,

  #[arg(
    short = 'r',
    long = "read-file",
    value_name = "FILENAME",
    default_missing_value = "-",
    help = "read a file with voice, phrase by phrase (no llm involved). Use '-' for STDIN (runs in quiet mode))"
  )]
  pub read_file: Option<String>,

  #[arg(
    long = "r-stdout",
    value_name = "FILENAME",
    default_missing_value = "-",
    conflicts_with_all = ["read_file", "quiet", "prompt", "prompt_file", "debate", "list_voices", "daemon", "daemon_foreground", "daemon_stop", "daemon_status", "clone_voice", "refine_voice", "stt"],
    help = "like -r, but with no on-screen text or navigation: streams the synthesized speech as a wav to STDOUT instead, for piping. Use '-' for STDIN"
  )]
  pub read_file_stdout: Option<String>,

  #[arg(
    long = "stt",
    value_name = "WAV_FILE",
    default_missing_value = "-",
    conflicts_with_all = ["read_file", "quiet", "prompt", "prompt_file", "debate", "list_voices", "daemon", "daemon_foreground", "daemon_stop", "daemon_status", "clone_voice", "refine_voice"],
    help = "transcribe a wav file to text (no llm, no tts) and exit; use '-' to read wav audio from STDIN. Uses the whisper model of the selected agent (-a)"
  )]
  pub stt: Option<String>,

  #[arg(short = 'q', long = "quiet", action = clap::ArgAction::SetTrue, help = "produce a single response and exit (requires `-p` or `-i`)")]
  pub quiet: bool,

  #[arg(short = 's', long = "save", action = clap::ArgAction::SetTrue, help = "save the conversation to text and audio file in ~/.vtmate/conversations")]
  pub save: bool,

  #[arg(long = "save-html", action = clap::ArgAction::SetTrue, help = "save the conversation to a folder in ~/.vtmate/conversations with an html player and one audio file per turn (also accepted as `-s-html`)")]
  pub save_html: bool,

  #[arg(
    long,
    action = clap::ArgAction::SetTrue,
    group = "daemon_cmd",
    conflicts_with_all = ["read_file", "quiet", "prompt", "prompt_file", "debate", "list_voices"],
    help = "start vtmate in the background (global hotkeys, voice only). Run `vtmate` again to attach"
  )]
  pub daemon: bool,

  #[arg(
    long,
    action = clap::ArgAction::SetTrue,
    group = "daemon_cmd",
    hide = true,
    conflicts_with_all = ["read_file", "quiet", "prompt", "prompt_file", "debate", "list_voices"]
  )]
  pub daemon_foreground: bool,

  #[arg(long, action = clap::ArgAction::SetTrue, group = "daemon_cmd", help = "stop the running daemon")]
  pub daemon_stop: bool,

  #[arg(long, action = clap::ArgAction::SetTrue, group = "daemon_cmd", help = "show whether a daemon is running and its hotkeys")]
  pub daemon_status: bool,

  #[arg(
    long = "clone-voice",
    num_args = 4,
    value_names = ["VOICE_NAME", "LANGUAGE", "WAV_FILE", "REF_TEXT"],
    group = "voice_clone_cmd",
    conflicts_with_all = ["read_file", "quiet", "prompt", "prompt_file", "debate", "list_voices", "daemon", "daemon_foreground", "daemon_stop", "daemon_status"],
    help = "train a new supertonic3 voice from a wav reference (+ its transcript) and make it immediately available as VOICE_NAME (letters, digits, '_' only)"
  )]
  pub clone_voice: Option<Vec<String>>,

  #[arg(
    long = "refine-voice",
    num_args = 4,
    value_names = ["VOICE_NAME", "LANGUAGE", "WAV_FILE", "REF_TEXT"],
    group = "voice_clone_cmd",
    conflicts_with_all = ["read_file", "quiet", "prompt", "prompt_file", "debate", "list_voices", "daemon", "daemon_foreground", "daemon_stop", "daemon_status"],
    help = "refine an EXISTING supertonic3 voice further from a new wav reference (+ its transcript), warm-started from its current style; VOICE_NAME must already exist (see --clone-voice). Never overwrites: saves as VOICE_NAMEv<n>, the next unused version, so the base voice and every earlier version stay usable"
  )]
  pub refine_voice: Option<Vec<String>>,
}

/// Accept `-s-html` and `-r-stdout` as written on the command line: clap
/// only knows long options behind `--`, so these single dash spellings are
/// rewritten before parsing.
pub fn normalize_argv<I, T>(args: I) -> Vec<std::ffi::OsString>
where
  I: IntoIterator<Item = T>,
  T: Into<std::ffi::OsString>,
{
  args
    .into_iter()
    .map(|a| {
      let a: std::ffi::OsString = a.into();
      if a == std::ffi::OsStr::new("-s-html") {
        std::ffi::OsString::from("--save-html")
      } else if a == std::ffi::OsStr::new("-r-stdout") {
        std::ffi::OsString::from("--r-stdout")
      } else {
        a
      }
    })
    .collect()
}

// internal static values
pub const HANGOVER_MS_DEFAULT: u64 = 300;
pub const MIN_UTTERANCE_MS_DEFAULT: u64 = 300;
pub const OPENTTS_BASE_URL_DEFAULT: &str = "http://127.0.0.1:5500/api/tts?&vocoder=high&denoiserStrength=0.005&&speakerId=&ssml=false&ssmlNumbers=true&ssmlDates=true&ssmlCurrency=true&cache=false";

pub const DAEMON_LLM_PTT_DEFAULT: &str = "ctrl+alt+a";
pub const DAEMON_TTS_DEFAULT: &str = "ctrl+alt+r";
pub const DAEMON_PASTE_PTT_DEFAULT: &str = "ctrl+alt+s";
pub const DAEMON_RESET_DEFAULT: &str = "ctrl+q";

/// `[general]` section of the settings file.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct GeneralSettings {
  /// Agent vtmate starts with. Empty (or unknown) means the first agent.
  #[serde(default)]
  pub selected_agent: String,
}

/// `[daemon]` section of the settings file: the global shortcuts.
#[derive(Debug, Deserialize, Clone)]
pub struct DaemonSettings {
  #[serde(default = "d_llm_ptt")]
  pub llm_background_ptt_combo: String,
  #[serde(default = "d_tts")]
  pub tts_background_combo: String,
  #[serde(default = "d_paste_ptt")]
  pub stt_and_paste_background_ptt_combo: String,
  #[serde(default = "d_reset")]
  pub llm_background_reset: String,
}

fn d_llm_ptt() -> String {
  DAEMON_LLM_PTT_DEFAULT.to_string()
}
fn d_tts() -> String {
  DAEMON_TTS_DEFAULT.to_string()
}
fn d_paste_ptt() -> String {
  DAEMON_PASTE_PTT_DEFAULT.to_string()
}
fn d_reset() -> String {
  DAEMON_RESET_DEFAULT.to_string()
}

impl Default for DaemonSettings {
  fn default() -> Self {
    Self {
      llm_background_ptt_combo: d_llm_ptt(),
      tts_background_combo: d_tts(),
      stt_and_paste_background_ptt_combo: d_paste_ptt(),
      llm_background_reset: d_reset(),
    }
  }
}

impl DaemonSettings {
  /// (setting name, combo) pairs, in a fixed order.
  pub fn combos(&self) -> [(&'static str, &str); 4] {
    [
      ("llm_background_ptt_combo", self.llm_background_ptt_combo.as_str()),
      ("tts_background_combo", self.tts_background_combo.as_str()),
      (
        "stt_and_paste_background_ptt_combo",
        self.stt_and_paste_background_ptt_combo.as_str(),
      ),
      ("llm_background_reset", self.llm_background_reset.as_str()),
    ]
  }
}

/// The `[general]`, `[daemon]` and `[system_prompt]` blocks cut out of an ini
/// file (the settings file, or the agents file), plus everything else (the
/// `[agent]` sections) untouched.
#[derive(Debug, Clone, Default)]
pub struct LeadingSections {
  pub general: Option<String>,
  pub daemon: Option<String>,
  /// `[memory]`: long-term memory switches (see `MemorySettings`).
  pub memory: Option<String>,
  /// `[predicates]`: `predicate = inverse` lines the LLM may store memories with.
  pub predicates: Option<String>,
  /// `[predicates-<lang>]` blocks: `(language code, body)` in file order.
  pub predicate_translations: Vec<(String, String)>,
  pub rest: String,
  /// Bodies of the `[system_prompt]` blocks, keyed by their `name`. Agents
  /// pull them in with `system_prompt = @<name>`.
  pub prompts: HashMap<String, String>,
  /// Malformed `[system_prompt]` blocks (no name, no fence, duplicated
  /// name...). Reported by `load_settings`.
  pub prompt_errors: Vec<String>,
  /// Section headers that are none of [general], [daemon], [system_prompt],
  /// [agent] (typos, wrong case...). Reported by `load_settings`.
  pub unknown: Vec<String>,
}

/// Separate the `[general]`, `[daemon]` and `[system_prompt]` sections from
/// the `[agent]` sections. A section starts at a line that is exactly its
/// header and ends at the next line starting with '['. Text before any header
/// stays in `rest`.
///
/// A `[system_prompt]` block is `key = value` lines (only `name` is read)
/// followed by the prompt body fenced between two lines of three or more
/// dashes. The body is taken verbatim and is never scanned for headers, so it
/// may hold lines starting with '['. The closing fence must be at least as
/// long as the opening one, so a body containing `---` opens with `----`.
pub fn split_leading_sections(text: &str) -> LeadingSections {
  #[derive(PartialEq)]
  enum Cur {
    Rest,
    General,
    Daemon,
    Memory,
    Predicates,
    /// Inside a [predicates-<lang>] block, by its index in `predicate_translations`.
    Translation(usize),
    /// Inside a [system_prompt], before its opening fence.
    PromptKeys,
    /// Inside the fenced body of a [system_prompt].
    PromptBody,
  }
  let mut out = LeadingSections::default();
  let mut cur = Cur::Rest;
  // The [system_prompt] block being read.
  let mut prompt_name: Option<String> = None;
  let mut prompt_body = String::new();
  let mut fence_len = 0usize;

  for line in text.split_inclusive('\n') {
    let t = line.trim();
    // Body lines are verbatim: only the closing fence ends them, so a '['
    // at the start of a line is just text.
    if cur == Cur::PromptBody {
      if is_fence(t) && t.len() >= fence_len {
        finish_prompt(
          &mut out,
          prompt_name.take(),
          take_body(&mut prompt_body),
          true,
        );
        cur = Cur::Rest;
      } else if let Some(without_crlf) = line.strip_suffix("\r\n") {
        // a body is text for the llm: keep it CRLF-free even in a file
        // written on windows
        prompt_body.push_str(without_crlf);
        prompt_body.push('\n');
      } else {
        prompt_body.push_str(line);
      }
      continue;
    }
    if cur == Cur::PromptKeys && is_fence(t) {
      fence_len = t.len();
      cur = Cur::PromptBody;
      continue;
    }
    if t.starts_with('[') && t.ends_with(']') {
      if cur == Cur::PromptKeys {
        // a new section started before the body fence
        finish_prompt(&mut out, prompt_name.take(), String::new(), false);
      }
      // headers are matched case-insensitively and re-emitted canonical
      cur = match t.to_ascii_lowercase().as_str() {
        "[general]" => {
          out.general.get_or_insert_with(String::new);
          Cur::General
        }
        "[daemon]" => {
          out.daemon.get_or_insert_with(String::new);
          Cur::Daemon
        }
        "[memory]" => {
          out.memory.get_or_insert_with(String::new);
          Cur::Memory
        }
        "[predicates]" => {
          out.predicates.get_or_insert_with(String::new);
          Cur::Predicates
        }
        "[system_prompt]" => {
          prompt_name = None;
          prompt_body.clear();
          Cur::PromptKeys
        }
        "[agent]" => {
          let body_len = line.trim_end_matches(['\r', '\n']).len();
          out.rest.push_str("[agent]");
          out.rest.push_str(&line[body_len..]); // keep the original line ending
          Cur::Rest
        }
        header if header.starts_with("[predicates-") => {
          let lang = header["[predicates-".len()..header.len() - 1]
            .trim()
            .to_string();
          out.predicate_translations.push((lang, String::new()));
          Cur::Translation(out.predicate_translations.len() - 1)
        }
        _ => {
          out.unknown.push(t.to_string());
          out.rest.push_str(line);
          Cur::Rest
        }
      };
      continue;
    }
    match cur {
      Cur::Rest => out.rest.push_str(line),
      Cur::General => out.general.as_mut().unwrap().push_str(line),
      Cur::Daemon => out.daemon.as_mut().unwrap().push_str(line),
      Cur::Memory => out.memory.as_mut().unwrap().push_str(line),
      Cur::Predicates => out.predicates.as_mut().unwrap().push_str(line),
      Cur::Translation(i) => out.predicate_translations[i].1.push_str(line),
      Cur::PromptKeys => {
        if let Some(v) = prompt_key_value(line, "name") {
          prompt_name = Some(v);
        }
      }
      Cur::PromptBody => unreachable!("handled above"),
    }
  }
  if cur == Cur::PromptKeys || cur == Cur::PromptBody {
    finish_prompt(
      &mut out,
      prompt_name.take(),
      take_body(&mut prompt_body),
      false,
    );
  }
  out
}

/// A fence line: three or more dashes and nothing else.
fn is_fence(trimmed_line: &str) -> bool {
  trimmed_line.len() >= 3 && trimmed_line.bytes().all(|b| b == b'-')
}

/// `key = value` inside a [system_prompt] header, quotes and comments handled
/// like everywhere else. `None` when the line is not that key.
fn prompt_key_value(line: &str, key: &str) -> Option<String> {
  let trimmed = line.trim_start();
  if trimmed.starts_with('#') || trimmed.starts_with(';') {
    return None;
  }
  let (k, v) = line.split_once('=')?;
  if k.trim() != key {
    return None;
  }
  let v = v.trim();
  let v = if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
    &v[1..v.len() - 1]
  } else {
    v
  };
  Some(v.trim().to_string())
}

/// Take the accumulated body, dropping the line ending that belongs to the
/// closing fence. Everything else is kept byte for byte.
fn take_body(body: &mut String) -> String {
  let mut out = std::mem::take(body);
  if out.ends_with('\n') {
    out.pop();
  }
  out
}

/// Record a finished `[system_prompt]` block, or why it was rejected.
fn finish_prompt(out: &mut LeadingSections, name: Option<String>, body: String, terminated: bool) {
  if !terminated {
    out.prompt_errors.push(format!(
      "[system_prompt] {} is not closed: its body must be fenced between two lines of three or more dashes",
      name
        .as_deref()
        .map(|n| format!("'{}'", n))
        .unwrap_or_else(|| "block".to_string())
    ));
    return;
  }
  let Some(name) = name else {
    out
      .prompt_errors
      .push("a [system_prompt] block has no 'name'".to_string());
    return;
  };
  if !is_valid_prompt_name(&name) {
    out.prompt_errors.push(format!(
      "invalid [system_prompt] name '{}': use letters, digits, '_' or '-'",
      name
    ));
    return;
  }
  if out.prompts.insert(name.clone(), body).is_some() {
    out
      .prompt_errors
      .push(format!("duplicated [system_prompt] name '{}'", name));
  }
}

/// Expand an agent's `system_prompt` value. `@name` is the body of the
/// matching `[system_prompt]` block, taken verbatim: it already holds real
/// new lines, so no escape is expanded in it. `@@` starts an inline prompt
/// with a literal '@'. Anything else is an inline prompt, where `\n` becomes
/// a new line as it always has.
pub fn resolve_system_prompt(
  value: &str,
  prompts: &HashMap<String, String>,
) -> Result<String, String> {
  let trimmed = value.trim();
  if let Some(rest) = trimmed.strip_prefix("@@") {
    return Ok(format!("@{}", rest).replace("\\n", "\n"));
  }
  if let Some(name) = trimmed.strip_prefix('@') {
    let name = name.trim();
    return prompts.get(name).cloned().ok_or_else(|| {
      let mut defined: Vec<&str> = prompts.keys().map(|s| s.as_str()).collect();
      defined.sort_unstable();
      if defined.is_empty() {
        format!(
          "unknown system_prompt '@{}': no [system_prompt] section is defined",
          name
        )
      } else {
        format!(
          "unknown system_prompt '@{}': defined ones are {}",
          name,
          defined.join(", ")
        )
      }
    });
  }
  Ok(value.replace("\\n", "\n"))
}

/// Rewrite an INI block as `key=value` lines: whitespace trimmed, one layer
/// of surrounding double quotes removed, comments and lines without '='
/// dropped. This is what serde_ini gets to parse.
fn clean_ini_block(block: &str) -> String {
  let mut clean_section = String::new();
  for line in block.lines() {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with(';') {
      continue;
    }
    if let Some(idx) = line.find('=') {
      let (key, val_part) = line.split_at(idx);
      let key = key.trim();
      let val = &val_part[1..].trim();
      let val_trimmed = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        &val[1..val.len() - 1]
      } else {
        val
      };
      clean_section.push_str(key);
      clean_section.push('=');
      clean_section.push_str(val_trimmed);
      clean_section.push('\n');
    }
  }
  clean_section
}

/// `[memory] scope`: whose memories an agent recalls (and may forget).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryScope {
  /// Every agent recalls everything: memories are about the user.
  Global,
  /// Each agent recalls only what was stored during its own turns.
  Agent,
}

/// `[memory]` and `[predicates]` sections of the settings file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemorySettings {
  /// Whose memories a turn sees; units are tagged with their agent either way.
  /// (Whether an agent saves and recalls memories, and how many it recalls,
  /// are the agent's own `memory_save`, `memory_remember` and
  /// `memory_recall_max` settings.)
  pub scope: MemoryScope,
  /// Ask the model a yes/no "is there a fact here?" question before running
  /// the extraction with tools. One extra short call per turn; much better
  /// restraint from small models.
  pub precheck: bool,
  /// `(predicate, inverse)` pairs the LLM may store memories with, in file
  /// order. The inverse phrases the same fact from the object's side. This is
  /// the canonical (English) wording, the one the store writes.
  pub predicates: Vec<(String, String)>,
  /// `[predicates-<lang>]` tables by language code: `(canonical, name,
  /// inverse)` entries giving that language's wording of a predicate. An
  /// agent in that language stores and recalls with these names; predicates
  /// without an entry keep the canonical wording.
  pub translations: BTreeMap<String, Vec<(String, String, String)>>,
}

impl Default for MemorySettings {
  fn default() -> Self {
    Self {
      scope: MemoryScope::Global,
      precheck: true,
      predicates: crate::memory::DEFAULT_PREDICATES
        .iter()
        .map(|(p, i)| (p.to_string(), i.to_string()))
        .collect(),
      translations: BTreeMap::from([(
        "es".to_string(),
        crate::memory::DEFAULT_PREDICATES_ES
          .iter()
          .map(|(c, n, i)| (c.to_string(), n.to_string(), i.to_string()))
          .collect(),
      )]),
    }
  }
}

/// Parse the `[memory]` and `[predicates]` sections (defaults when absent).
pub fn load_memory_settings(settings_path: &std::path::Path) -> Result<MemorySettings, Error> {
  let text = read_to_string(settings_path)?;
  // A file from before the per-agent memory switches still carries them
  // under [memory]: drop those lines for good, so neither this load nor any
  // later one has anything to warn about.
  if let Some(migrated) = strip_stale_memory_keys(&text) {
    if let Err(e) = write_atomically(settings_path, &migrated) {
      crate::log::log(
        "debug",
        &format!("could not rewrite {} without the stale [memory] keys: {}", settings_path.display(), e),
      );
    }
    return parse_memory_settings(&migrated);
  }
  parse_memory_settings(&text)
}

/// The `[memory]` keys that moved to the agents (`memory_save`,
/// `memory_remember`, `memory_recall_max` per [agent]) and mean nothing in
/// the settings file any more.
const STALE_MEMORY_KEYS: [&str; 2] = ["enabled", "recall_max"];

/// `text` without any `STALE_MEMORY_KEYS` line of its `[memory]` section, or
/// `None` when there was nothing to remove. Everything else is kept
/// byte for byte; a `[system_prompt]` body is copied through untouched, the
/// same way `replace_memory_sections` reads it.
fn strip_stale_memory_keys(text: &str) -> Option<String> {
  let mut out = String::with_capacity(text.len());
  let mut removed = false;
  let mut in_memory = false;
  let mut in_prompt_keys = false;
  let mut prompt_fence: Option<usize> = None;
  for line in text.split_inclusive('\n') {
    let t = line.trim();
    if let Some(len) = prompt_fence {
      if is_fence(t) && t.len() >= len {
        prompt_fence = None;
      }
      out.push_str(line);
      continue;
    }
    if in_prompt_keys && is_fence(t) {
      prompt_fence = Some(t.len());
      in_prompt_keys = false;
      out.push_str(line);
      continue;
    }
    if t.starts_with('[') && t.ends_with(']') {
      let header = t.to_ascii_lowercase();
      in_memory = header == "[memory]";
      in_prompt_keys = header == "[system_prompt]";
      out.push_str(line);
      continue;
    }
    if in_memory {
      let key = t.split_once('=').map(|(k, _)| k.trim().to_ascii_lowercase());
      if key.is_some_and(|k| STALE_MEMORY_KEYS.contains(&k.as_str())) {
        removed = true;
        continue;
      }
    }
    out.push_str(line);
  }
  removed.then_some(out)
}

pub fn parse_memory_settings(text: &str) -> Result<MemorySettings, Error> {
  let sections = split_leading_sections(text);
  let mut m = MemorySettings::default();
  if let Some(block) = sections.memory {
    for line in clean_ini_block(&block).lines() {
      let Some((key, value)) = line.split_once('=') else {
        continue;
      };
      match key.trim() {
        // Both moved to the agents (`memory_save`, `memory_remember`,
        // `memory_recall_max` per [agent]). `load_memory_settings` removes
        // them from the file; text that still has them (an old file read
        // some other way) simply loads with no effect and no noise.
        key if STALE_MEMORY_KEYS.contains(&key) => {}
        "precheck" => {
          m.precheck = parse_bool(value).ok_or_else(|| {
            Error::msg(format!(
              "[memory] precheck must be true or false, got '{}'",
              value.trim()
            ))
          })?
        }
        "scope" => {
          m.scope = match value.trim().to_ascii_lowercase().as_str() {
            "global" => MemoryScope::Global,
            "agent" => MemoryScope::Agent,
            other => {
              return Err(Error::msg(format!(
                "[memory] scope must be 'global' or 'agent', got '{}'",
                other
              )));
            }
          }
        }
        other => {
          return Err(Error::msg(format!(
            "[memory] unknown setting '{}' (known: scope, precheck)",
            other
          )));
        }
      }
    }
  }
  if let Some(block) = sections.predicates {
    let mut predicates: Vec<(String, String)> = Vec::new();
    for line in clean_ini_block(&block).lines() {
      let Some((name, inverse)) = line.split_once('=') else {
        continue;
      };
      let name = name.trim().to_lowercase();
      let inverse = inverse.trim().to_lowercase();
      if name.is_empty() {
        return Err(Error::msg(format!(
          "[predicates] a line has no predicate before '=': '{}'",
          line
        )));
      }
      if predicates.iter().any(|(n, _)| *n == name) {
        return Err(Error::msg(format!(
          "[predicates] predicate '{}' is listed twice",
          name
        )));
      }
      predicates.push((name, inverse));
    }
    if predicates.is_empty() {
      return Err(Error::msg(
        "[predicates] is empty: list `predicate = inverse` lines, or remove the section to use the defaults",
      ));
    }
    m.predicates = predicates;
  }
  if !sections.predicate_translations.is_empty() {
    // Tables in the file replace the defaults wholesale: a file that lists
    // its own languages does not silently keep the built-in Spanish one.
    m.translations = BTreeMap::new();
  }
  for (lang, block) in &sections.predicate_translations {
    let key = crate::memory::lang_key(lang);
    if key.is_empty() {
      return Err(Error::msg(
        "[predicates-] needs a language code, e.g. [predicates-es]",
      ));
    }
    if m.translations.contains_key(&key) {
      return Err(Error::msg(format!(
        "[predicates-{key}] appears twice in the settings file"
      )));
    }
    let mut table: Vec<(String, String, String)> = Vec::new();
    for line in clean_ini_block(block).lines() {
      let Some((canonical, rest)) = line.split_once('=') else {
        continue;
      };
      let canonical = canonical.trim().to_lowercase();
      let (name, inverse) = match rest.split_once('|') {
        Some((n, i)) => (n.trim().to_lowercase(), i.trim().to_lowercase()),
        None => (rest.trim().to_lowercase(), String::new()),
      };
      if !m.predicates.iter().any(|(p, _)| *p == canonical) {
        return Err(Error::msg(format!(
          "[predicates-{key}] translates '{canonical}', which is not in [predicates]"
        )));
      }
      if name.is_empty() {
        return Err(Error::msg(format!(
          "[predicates-{key}] gives no wording for '{canonical}' (expected `{canonical} = name | inverse`)"
        )));
      }
      if table.iter().any(|(c, _, _)| *c == canonical) {
        return Err(Error::msg(format!(
          "[predicates-{key}] translates '{canonical}' twice"
        )));
      }
      table.push((canonical, name, inverse));
    }
    if table.is_empty() {
      return Err(Error::msg(format!(
        "[predicates-{key}] is empty: list `canonical = name | inverse` lines, or remove the section"
      )));
    }
    m.translations.insert(key, table);
  }
  Ok(m)
}

fn parse_bool(value: &str) -> Option<bool> {
  match value.trim().to_ascii_lowercase().as_str() {
    "true" | "yes" | "on" | "1" => Some(true),
    "false" | "no" | "off" | "0" => Some(false),
    _ => None,
  }
}

/// The `[memory]` and `[predicates]` sections with their defaults, as written
/// into a fresh settings file (and shown in the repo's `settings` template).
pub fn default_memory_sections() -> String {
  memory_sections_text(&MemorySettings::default())
}

/// `m` as the `[memory]`, `[predicates]` and `[predicates-<lang>]` sections of
/// a settings file, comments included. What `save_memory_settings` writes.
pub fn memory_sections_text(m: &MemorySettings) -> String {
  let mut out = format!(
    "[memory]\n\
     # Long-term memory: facts extracted from each conversation turn, recalled\n\
     # by meaning before the next reply. Memory is opt-in per agent: `memory_save`,\n\
     # `memory_remember` and `memory_recall_max` in its [agent] section, or the\n\
     # Memory switches of the Control+S form.\n\
     # Whose memories an agent recalls: `global` (every agent shares them, they\n\
     # are facts about you) or `agent` (each agent only recalls, refreshes and\n\
     # forgets what was stored during its own turns). Every memory is tagged\n\
     # with the agent that stored it either way, so this can be changed later.\n\
     scope = {}\n\
     # Before extracting, ask the model a one-word yes/no question: does the\n\
     # message state a fact worth remembering? Questions, requests and small\n\
     # talk then never reach the memory. One extra short call per turn.\n\
     precheck = {}\n\
     \n\
     [predicates]\n\
     # predicate = inverse. The LLM may only use these predicates when it stores\n\
     # a memory (subject, predicate, object); the inverse phrases the same fact\n\
     # from the object's side, and both are searchable with\n\
     # --get-memories-by-predicate. Edit, add or remove lines freely.\n",
    match m.scope {
      MemoryScope::Global => "global",
      MemoryScope::Agent => "agent",
    },
    m.precheck
  );
  for (predicate, inverse) in &m.predicates {
    out.push_str(predicate);
    out.push_str(" = ");
    out.push_str(inverse);
    out.push('\n');
  }
  for (lang, table) in &m.translations {
    out.push_str(&format!(
      "\n\
       [predicates-{lang}]\n\
       # Wording of the predicates above in this language: canonical = name | inverse.\n\
       # An agent with language = {lang} stores and recalls with these; predicates\n\
       # missing here keep their English wording. Add a [predicates-<lang>] table\n\
       # for any other language the same way.\n"
    ));
    for (canonical, name, inverse) in table {
      out.push_str(canonical);
      out.push_str(" = ");
      out.push_str(name);
      if !inverse.is_empty() {
        out.push_str(" | ");
        out.push_str(inverse);
      }
      out.push('\n');
    }
  }
  out
}

/// `text` (a settings file) with its `[memory]`, `[predicates]` and
/// `[predicates-<lang>]` sections replaced by `m`'s. Every other section,
/// comment and blank line stays where it was; the memory sections are
/// written at the end. `[system_prompt]` bodies are copied through untouched
/// (a line of theirs starting with '[' is text, not a header).
pub fn replace_memory_sections(text: &str, m: &MemorySettings) -> String {
  let mut out = String::with_capacity(text.len() + 4096);
  let mut skipping = false;
  let mut in_prompt_keys = false;
  let mut prompt_fence: Option<usize> = None;
  for line in text.split_inclusive('\n') {
    let t = line.trim();
    if let Some(len) = prompt_fence {
      if is_fence(t) && t.len() >= len {
        prompt_fence = None;
      }
      out.push_str(line);
      continue;
    }
    if in_prompt_keys && is_fence(t) {
      prompt_fence = Some(t.len());
      in_prompt_keys = false;
      out.push_str(line);
      continue;
    }
    if t.starts_with('[') && t.ends_with(']') {
      let header = t.to_ascii_lowercase();
      skipping = header == "[memory]"
        || header == "[predicates]"
        || header.starts_with("[predicates-");
      in_prompt_keys = header == "[system_prompt]";
      if skipping {
        continue;
      }
      out.push_str(line);
      continue;
    }
    if !skipping {
      out.push_str(line);
    }
  }
  // one blank line between what was kept and the memory sections
  let trimmed_len = out.trim_end_matches(['\n', '\r']).len();
  out.truncate(trimmed_len);
  if !out.is_empty() {
    out.push_str("\n\n");
  }
  out.push_str(&memory_sections_text(m));
  out
}

/// Write `m` into the settings file at `settings_path`, keeping everything
/// else in it (see `replace_memory_sections`).
pub fn save_memory_settings(
  settings_path: &std::path::Path,
  m: &MemorySettings,
) -> std::io::Result<()> {
  let text = read_to_string(settings_path).unwrap_or_default();
  write_atomically(settings_path, &replace_memory_sections(&text, m))
}

/// Parse the `[general]` section of a settings file (defaults when absent).
pub fn load_general_settings(settings_path: &std::path::Path) -> Result<GeneralSettings, Error> {
  let text = read_to_string(settings_path)?;
  let sections = split_leading_sections(&text);
  let Some(block) = sections.general else {
    return Ok(GeneralSettings::default());
  };
  let clean = clean_ini_block(&block);
  if clean.trim().is_empty() {
    return Ok(GeneralSettings::default());
  }
  let mut g: GeneralSettings = from_str(clean.trim())
    .map_err(|e| Error::msg(format!("Failed to parse [general] section: {}", e)))?;
  g.selected_agent = g.selected_agent.trim_matches('"').trim().to_string();
  Ok(g)
}

/// Parse and validate the `[daemon]` section (defaults when absent): every
/// combo must parse as a global shortcut and the four must be distinct.
pub fn load_daemon_settings(settings_path: &std::path::Path) -> Result<DaemonSettings, Error> {
  let text = read_to_string(settings_path)?;
  let sections = split_leading_sections(&text);
  let mut d = match sections.daemon {
    None => DaemonSettings::default(),
    Some(block) => {
      let clean = clean_ini_block(&block);
      if clean.trim().is_empty() {
        DaemonSettings::default()
      } else {
        from_str(clean.trim())
          .map_err(|e| Error::msg(format!("Failed to parse [daemon] section: {}", e)))?
      }
    }
  };
  for field in [
    &mut d.llm_background_ptt_combo,
    &mut d.tts_background_combo,
    &mut d.stt_and_paste_background_ptt_combo,
    &mut d.llm_background_reset,
  ] {
    *field = field.trim_matches('"').trim().to_lowercase();
  }
  validate_daemon_settings(&d)?;
  Ok(d)
}

const AFTER_HELP_PRE: &str = "\nSettings live in two files (\"~\" is your home directory:
  \x1b[90m/home/<user>\x1b[0m on Linux, \x1b[90m/Users/<user>\x1b[0m on macOS,
  \x1b[90mC:\\Users\\<user>\x1b[0m on Windows - shown as ~/.vtmate
  everywhere else below):
  \x1b[90m~/.vtmate/settings\x1b[0m
    A [general] section, then a [daemon] section.
  \x1b[90m~/.vtmate/agents\x1b[0m
    One [system_prompt] section per named prompt, then one
      [agent] section per agent.

`-c <file>` uses a different agents file instead of
  \x1b[90m~/.vtmate/agents\x1b[0m (e.g. to keep separate groups of
  agents for different debates); \x1b[90m~/.vtmate/settings\x1b[0m is
  always the same file. Press \x1b[90mCtrl+S\x1b[0m during a
  conversation to edit the agents from the terminal
  instead: what you save is written back to the agents
  file and applies straight away.

[general]  (in \x1b[90m~/.vtmate/settings\x1b[0m)
  selected_agent
    Name of the agent vtmate starts with. Updated
      automatically every time you switch agents with
      LEFT/RIGHT (in the terminal or while attached to the
      daemon). `-a` overrides it for one run.

[daemon]  (in \x1b[90m~/.vtmate/settings\x1b[0m; global shortcuts
  used by `vtmate --daemon`)
  llm_background_ptt_combo (\x1b[90m%PTT_COMBO%\x1b[0m)
    Hold to talk; on release the speech plus any selected
      text is sent to the agent and the reply is spoken.
  tts_background_combo (\x1b[90m%TTS_COMBO%\x1b[0m)
    Read the selected text aloud; press again to stop.
  stt_and_paste_background_ptt_combo (\x1b[90m%STT_COMBO%\x1b[0m)
    Hold to talk; on release the transcript is pasted at
      the cursor.
  llm_background_reset (\x1b[90m%RESET_COMBO%\x1b[0m)
    Stop the speech; twice in a row resets the
      conversation.
  Combos are written as modifiers joined by '+', e.g.
    ctrl+alt+a, shift+f5, cmd+alt+r (modifiers: ctrl,
    alt/option, shift, cmd/super, cmdorctrl).

[system_prompt]  (in \x1b[90m~/.vtmate/agents\x1b[0m; optional, as
  many as you want)
  A named multiline system prompt that agents pull in with
    `system_prompt = @<name>`. The block holds a `name` and
    then the prompt body fenced between two lines of three
    or more dashes:

      [system_prompt]
      name = planner
      ---
      You assist the user in the creation of a plan.

      Follow these format standards:
        1. The plan is composed by tasks and subtasks.
        2. Each task has the format: \"[ ] <task name>\".
      ---

  The body is taken verbatim: blank lines, indentation and
    lines starting with '[' are kept, and no \\n escape is
    expanded (it already has real new lines). Close a
    body that itself contains '---' with a longer fence
    ('----').

Explanation on the [agent] fields (in \x1b[90m~/.vtmate/agents\x1b[0m):
  name
    A short name for the agent.
  language
    Any of the languages available, used for speech
      recognition and tts.
  voice
    The voice name to use by the agent (see available
      voices for each language and tts system running
      `vtmate --list-voices`).

    Voice mixing: when using 'kokoro' tts you can mix 2
      voices, e.g. \"bm_daniel.5+am_puck.5\" (50% of
      bm_daniel and 50% of am_puck).
  voice_speed
    The voice speed, from 0.6 to 1.8.
  provider
    The system it will use to query the llm.

    Local servers (no api key needed): 'ollama' (0.13 or
      newer), 'llama-server', 'openai-compatible-api' (LM
      Studio, vLLM, or any local or remote server exposing
      /v1/chat/completions - Azure OpenAI, a proxy,
      LiteLLM, ... included; the baseurl is where it has
      to point).

    Hosted providers (api key needed): 'openai-api',
      'anthropic-api', 'google-api', 'groq-api',
      'mistral-api', 'openrouter-api', 'deepseek-api',
      'xai-api'.

    Subscription clis (no api key, use whatever the cli is
      logged into; no baseurl either - model is passed to
      the cli directly): 'claude-cli', 'codex-cli',
      'gemini-cli', 'copilot-cli', 'kiro-cli', 'vibe-cli',
      'hermes-cli', 'opencode-cli', 'pi-cli', 'aichat-cli',
      'grok-cli'.
  baseurl
    The base url used to contact the provider. Required
      for local servers - the host and port without path,
      e.g. http://127.0.0.1:11434 for ollama, or wherever
      an openai-compatible-api endpoint actually is, local
      or remote.

    Every hosted provider (including openai-api) and every
      subscription cli ignores it - set it there and it is
      rejected.
  model
    The model name to use (some llama-server versions will
      ignore this option, as llama-server runs for a
      single model).
  api_key
    The api key for hosted providers. Optional: when
      empty, the provider's environment variable is used
      instead (OPENAI_API_KEY, ANTHROPIC_API_KEY,
      GOOGLE_API_KEY, GROQ_API_KEY, MISTRAL_API_KEY,
      OPENROUTER_API_KEY, DEEPSEEK_API_KEY, XAI_API_KEY).
  system_prompt
    The system prompt sent to the llm when querying it.
      Use \\n for new lines. Write `@<name>` instead to use
      a [system_prompt] block, which keeps its new lines
      as written (start an inline prompt with `@@` for a
      literal '@').
  sound_threshold_peak
    A value between 0 and 1, used as a peak base to detect
      user speech.
  end_silence_ms
    The milliseconds of silence below sound_threshold_peak
      level that have to elapse for user speech to be
      submitted. In ptt mode this option is ignored - the
      program waits for the \x1b[90mSPACE\x1b[0m key to be released
      to submit the audio instead.
  tts
    The tts system to use: 'supertonic3' (default, 31
      languages), 'supertonic2', 'kokoro' or 'opentts'.
      'opentts' requires the opentts docker container
      running: docker run -p 5500:5500
      synesthesiam/opentts:all
  ptt
    Push to talk mode: when true, keep the space pushed
      while speaking, then release.
  whisper_model_path
    The path to the whisper model. vtmate unzips 2 models
      into \x1b[90m~/.whisper-models\x1b[0m: \x1b[90mggml-tiny.bin\x1b[0m
      and \x1b[90mggml-small-q5_1.bin\x1b[0m (quantized small). You
      can download bigger models and point to them here.

";
const SHORTCUTS_HEADER: &str = "Shortcuts while focused in vtmate:
";
const SHORTCUTS_BODY: &str = "  \x1b[90mCtrl+S\x1b[0m
    Opens the settings popup, to edit agents, or select
      a different one by pressing ENTER on it.
  \x1b[90mCtrl+D\x1b[0m
    Opens the debate popup, to start a debate between
      two agents with an optional initial subject.
  \x1b[90mCtrl+E\x1b[0m
    Opens the save popup, to start saving the
      conversation (.txt/.wav, html, or both) or stop
      a running save, without leaving the conversation.
  \x1b[90mENTER\x1b[0m
    Opens the message popup, to type a message and attach
      .txt / .pdf files (Add file), then send it with the
      Send button or \x1b[90mCtrl+Enter\x1b[0m. Speech is written into the
      message while the popup is open: move focus off the
      text with TAB, then hold SPACE and talk.
  \x1b[90mESCAPE (once)\x1b[0m
    Stops ongoing playback. In debate mode, this also
      pauses the debate - speak again to continue.
  \x1b[90mESCAPE (twice, within a second)\x1b[0m
    Resets the conversation (history reset).
  \x1b[90mu\x1b[0m
    Undoes the previous response.
  \x1b[90mSPACE (push while you talk)\x1b[0m
    In PTT mode: records your speech while held, and
      sends it to the agent on release.
  \x1b[90mSPACE (once)\x1b[0m
    In LIVE mode: pauses or resumes the conversation.
  \x1b[90mARROW_UP\x1b[0m / \x1b[90mARROW_DOWN\x1b[0m
    Changes the voice speed live.
  \x1b[90mARROW_LEFT\x1b[0m / \x1b[90mARROW_RIGHT\x1b[0m
    Switches live to the previous / next agent.";
const DAEMON_HEADER: &str = "
When running `vtmate --daemon`, these shortcuts work
  anywhere on the desktop, not just while vtmate is focused
  (combos below reflect your current [daemon] settings):
";
const DAEMON_BODY: &str = "  llm_background_ptt_combo (\x1b[90m%PTT_COMBO%\x1b[0m)
    Push to talk, then release (select some text first
      to add it as context). Asks the selected agent
      via voice and speaks the reply.
  tts_background_combo (\x1b[90m%TTS_COMBO%\x1b[0m)
    Select some text, then press once to read it aloud.
  stt_and_paste_background_ptt_combo (\x1b[90m%STT_COMBO%\x1b[0m)
    Push to talk, then release. Turns the speech into
      text and pastes it at the cursor.
  llm_background_reset (\x1b[90m%RESET_COMBO%\x1b[0m)
    Press once to stop the current speech; press twice
      within a second to reset the conversation (this
      also stops saving, if the session was being
      saved).";

const EXPORTED_FILES_HEADER: &str = "\nExported files:\n";
const EXPORTED_FILES_BODY: &str = "  \x1b[90m~/.vtmate/conversations\x1b[0m
    Exported conversations and debates: .txt, .wav and
      .html (-s / --save-html).
  \x1b[90m~/.vtmate/read-files\x1b[0m
    Exported voice read files (-r <FILE> -s).";

/// Wraps `content` in a box at least `min_interior` columns wide - wider
/// only if some line (e.g. a user's own long daemon combo) needs it, so the
/// border never cuts content off. Every box in one `--help` render is given
/// the same `min_interior` (see `print_help`), so they all line up at a
/// shared width instead of each shrinking to its own section's content.
fn wrap_in_box(content: &str, min_interior: usize) -> String {
  let lines: Vec<&str> = content.lines().collect();
  let max_width = lines
    .iter()
    .map(|l| crate::util::_strip_ansi(l).chars().count())
    .max()
    .unwrap_or(0)
    .max(min_interior);
  let mut out = String::new();
  out.push_str(&format!("\x1b[90m┌{}┐\x1b[0m\n", "─".repeat(max_width + 2)));
  for line in &lines {
    let visible_len = crate::util::_strip_ansi(line).chars().count();
    let pad = " ".repeat(max_width - visible_len);
    out.push_str(&format!("\x1b[90m│\x1b[0m {}{} \x1b[90m│\x1b[0m\n", line, pad));
  }
  out.push_str(&format!("\x1b[90m└{}┘\x1b[0m\n", "─".repeat(max_width + 2)));
  out
}

/// Greedy word-wrap: `indent` spaces before the first word, `indent + 2`
/// before every wrapped continuation - the same label/description nesting
/// used by the hand-wrapped sections above, but computed instead of typed,
/// since `OPTIONS` entries vary too much in length to hand-wrap safely.
fn wrap_text(text: &str, width: usize, indent: usize) -> String {
  let cont_indent = indent + 2;
  let mut lines: Vec<String> = Vec::new();
  let mut cur = String::new();
  for word in text.split_whitespace() {
    if cur.is_empty() {
      let ind = if lines.is_empty() { indent } else { cont_indent };
      cur.push_str(&" ".repeat(ind));
      cur.push_str(word);
    } else if crate::util::_strip_ansi(&cur).chars().count() + 1 + word.chars().count() <= width {
      cur.push(' ');
      cur.push_str(word);
    } else {
      lines.push(std::mem::take(&mut cur));
      cur.push_str(&" ".repeat(cont_indent));
      cur.push_str(word);
    }
  }
  if !cur.is_empty() {
    lines.push(cur);
  }
  lines.join("\n")
}

/// One `(signature, help)` pair per CLI flag, mirroring the `#[arg(...)]`
/// attributes on `Args` above - kept as plain data, rather than read back off
/// `Args::command()`, because clap's own `wrap_help` layout cannot fit this
/// list into a compact box: it reserves a description column sized to the
/// longest flag signature (`--refine-voice <VOICE_NAME> ...`, ~68 columns
/// alone) and degenerates to one word per line once the box is narrower than
/// that, however `term_width` is set. Wrapping the signature and the help
/// text ourselves, independently, avoids that entirely. Must be kept in
/// sync with the `help =` strings above by hand, same as every other
/// hand-authored section of this help text.
const OPTIONS: &[(&str, &str)] = &[
  ("-p, --prompt <PROMPT>", "initialize with a text prompt"),
  (
    "-i, --prompt-file <FILE>",
    "initialize with a file prompt (use '-' for STDIN (runs in quiet mode))",
  ),
  ("--verbose", "run the program in verbose mode"),
  ("--nb", "do not render the vtmate banner"),
  ("--list-voices", "list all voices for all languages and tts systems"),
  (
    "--render-quicksheet-pdf",
    "write the printable quicksheet PDF to the current folder and exit",
  ),
  (
    "-c, --config <AGENTS_FILE>",
    "use a specific agents file instead of ~/.vtmate/agents",
  ),
  ("-a, --agent <AGENT>", "set a specific initial agent"),
  (
    "--ptt <PTT>",
    "override for this session the ptt setting for all agents independently of its settings [possible values: true, false]",
  ),
  (
    "--debate <AGENT1 AGENT2 SUBJECT> <AGENT1 AGENT2 SUBJECT>...",
    "enable debate mode with two agents and an initial subject; the subject can be given here or via -p/-i instead, never both",
  ),
  (
    "--max-turns <N>",
    "end the program after N debate turns (one agent reply is one turn); a debate (re)started from the Ctrl+D popup instead switches to conversation mode",
  ),
  (
    "-r, --read-file <FILENAME>",
    "read a file with voice, phrase by phrase (no llm involved). Use '-' for STDIN (runs in quiet mode))",
  ),
  (
    "-r-stdout <FILENAME>",
    "like -r, but with no on-screen text or navigation: streams the synthesized speech as a wav to STDOUT instead, for piping. Use '-' for STDIN",
  ),
  (
    "--stt <WAV_FILE>",
    "transcribe a wav file to text (no llm, no tts) and exit; use '-' to read wav audio from STDIN. Uses the whisper model of the selected agent (-a)",
  ),
  (
    "-q, --quiet",
    "produce a single response and exit (requires `-p` or `-i`)",
  ),
  (
    "-s, --save",
    "save the conversation to text and audio file in ~/.vtmate/conversations",
  ),
  (
    "--save-html",
    "save the conversation to a folder in ~/.vtmate/conversations with an html player and one audio file per turn (also accepted as `-s-html`)",
  ),
  (
    "--daemon",
    "start vtmate in the background (global hotkeys, voice only). Run `vtmate` again to attach",
  ),
  ("--daemon-stop", "stop the running daemon"),
  ("--daemon-status", "show whether a daemon is running and its hotkeys"),
  (
    "--clone-voice <VOICE_NAME> <LANGUAGE> <WAV_FILE> <REF_TEXT>",
    "train a new supertonic3 voice from a wav reference (+ its transcript) and make it immediately available as VOICE_NAME (letters, digits, '_' only)",
  ),
  (
    "--refine-voice <VOICE_NAME> <LANGUAGE> <WAV_FILE> <REF_TEXT>",
    "refine an EXISTING supertonic3 voice further from a new wav reference (+ its transcript), warm-started from its current style; VOICE_NAME must already exist (see --clone-voice). Never overwrites: saves as VOICE_NAMEv<n>, the next unused version, so the base voice and every earlier version stay usable",
  ),
  ("-h, --help", "Print help"),
  ("-V, --version", "Print version"),
];

/// Builds the boxed options list at `width` columns, wrapping both the flag
/// signature and its description independently (see `OPTIONS`); the
/// signature is rendered gray, matching every other shortcut/path mention in
/// this help text.
fn build_options_body(width: usize) -> String {
  let mut out = String::new();
  for (i, (sig, help)) in OPTIONS.iter().enumerate() {
    if i > 0 {
      out.push('\n');
    }
    let sig_wrapped = wrap_text(sig, width, 2);
    out.push_str("\x1b[90m");
    out.push_str(&sig_wrapped);
    out.push_str("\x1b[0m\n");
    out.push_str(&wrap_text(help, width, 4));
  }
  out
}

/// Terminal columns right now, falling back to 80 (matches every other
/// `terminal::size()` call in this codebase) when there is no controlling
/// terminal to query - e.g. `--help` piped to a file. Some pty
/// implementations report a successful but zero-sized `0x0` window instead
/// of erroring when there is no real terminal upstream, so a `0` is treated
/// the same as an error.
fn term_cols() -> usize {
  match crossterm::terminal::size() {
    Ok((cols, _)) if cols > 0 => cols as usize,
    _ => 80,
  }
}

const BANNER: &str = concat!(
  "\n\x1b[33mvtmate v",
  env!("CARGO_PKG_VERSION"),
  " - https://github.com/DavidValin/vtmate\x1b[0m\n\n"
);

/// Interior box width this help text is designed for - together with the
/// border ("│ " + " │") that makes every box exactly 59 columns wide, the
/// figure the rest of this text (`AFTER_HELP_PRE` and the section bodies
/// below) is itself hand-wrapped to. Boxes only ever get wider than this,
/// never narrower: `wrap_in_box` still grows past it for a line that needs
/// more room (e.g. a user's own long daemon combo).
const BOX_INTERIOR: usize = 55;

/// `--help`/`-h`: the compiled-in help text names the daemon combos with
/// `%..._COMBO%` placeholders instead of literal defaults, filled in here
/// with whatever `[daemon]` actually holds (or the defaults, when there is
/// no settings file yet) - so the help someone reads matches the shortcuts
/// that are actually live, not the values vtmate shipped with. Every
/// constant that can carry a placeholder gets the same substitution -
/// `AFTER_HELP_PRE` names them too (in the `[daemon]` field explanations),
/// not just `DAEMON_BODY`.
///
/// The colored/boxed text lives in plain `&str` constants above, never
/// passed through `#[clap(after_help = ...)]`: clap converts anything handed
/// to `after_help` into a `StyledStr` and strips literal ANSI escapes from it
/// in the process, so a colored template sourced from `Command::get_after_help`
/// always comes back stripped. Printing these constants directly sidesteps
/// that entirely - `Args::command()` is never even built here any more.
///
/// Below `BOX_INTERIOR + 4` (the box border) columns, a box cannot render at
/// its design width without wrapping onto itself, so this drops the boxes
/// instead of drawing broken ones: the same section bodies print without
/// their border, softly wrapped by the terminal itself at whatever width it
/// actually has.
pub fn print_help(_args_os: &[std::ffi::OsString]) {
  let d = resolve_settings_path()
    .ok()
    .and_then(|p| load_daemon_settings(&p).ok())
    .unwrap_or_default();
  let fill_combos = |s: &str| {
    s.replace("%PTT_COMBO%", &d.llm_background_ptt_combo)
      .replace("%TTS_COMBO%", &d.tts_background_combo)
      .replace("%STT_COMBO%", &d.stt_and_paste_background_ptt_combo)
      .replace("%RESET_COMBO%", &d.llm_background_reset)
  };
  let after_help_pre = fill_combos(AFTER_HELP_PRE);
  let daemon_body = fill_combos(DAEMON_BODY);
  let term_w = term_cols();
  let draw_boxes = term_w >= BOX_INTERIOR + 4;
  let options_body = build_options_body(if draw_boxes {
    BOX_INTERIOR
  } else {
    term_w.max(20)
  });

  print!("{}", BANNER);
  print!("Usage: vtmate [OPTIONS]\n\nOptions:\n");
  if draw_boxes {
    let box_width = [&options_body, SHORTCUTS_BODY, &daemon_body, EXPORTED_FILES_BODY]
      .iter()
      .flat_map(|s| s.lines())
      .map(|l| crate::util::_strip_ansi(l).chars().count())
      .max()
      .unwrap_or(BOX_INTERIOR)
      .max(BOX_INTERIOR);
    print!("{}", wrap_in_box(&options_body, box_width));
    print!("{}", after_help_pre);
    print!("{}", SHORTCUTS_HEADER);
    print!("{}", wrap_in_box(SHORTCUTS_BODY, box_width));
    print!("{}", DAEMON_HEADER);
    print!("{}", wrap_in_box(&daemon_body, box_width));
    print!("{}", EXPORTED_FILES_HEADER);
    print!("{}", wrap_in_box(EXPORTED_FILES_BODY, box_width));
  } else {
    print!("{}\n\n", options_body);
    print!("{}", after_help_pre);
    print!("{}", SHORTCUTS_HEADER);
    print!("{}\n\n", SHORTCUTS_BODY);
    print!("{}", DAEMON_HEADER);
    print!("{}\n\n", daemon_body);
    print!("{}", EXPORTED_FILES_HEADER);
    print!("{}\n", EXPORTED_FILES_BODY);
  }
  std::process::exit(0);
}

pub fn validate_daemon_settings(d: &DaemonSettings) -> Result<(), Error> {
  use global_hotkey::hotkey::HotKey;
  use std::str::FromStr;
  let mut seen: Vec<(u32, &str, &str)> = Vec::new();
  let mut errors: Vec<String> = Vec::new();
  for (name, combo) in d.combos() {
    if combo.is_empty() {
      errors.push(format!("[daemon] {}: shortcut cannot be empty", name));
      continue;
    }
    match HotKey::from_str(combo) {
      Ok(hk) => {
        if let Some((_, other_name, other_combo)) = seen.iter().find(|(id, _, _)| *id == hk.id())
        {
          errors.push(format!(
            "[daemon] {} ({}) is the same shortcut as {} ({})",
            name, combo, other_name, other_combo
          ));
        }
        seen.push((hk.id(), name, combo));
      }
      Err(e) => errors.push(format!(
        "[daemon] {}: '{}' is not a valid shortcut ({}). Example: ctrl+alt+a",
        name, combo, e
      )),
    }
  }
  if errors.is_empty() {
    Ok(())
  } else {
    Err(Error::msg(errors.join("\n")))
  }
}

/// Pick the agent to start with: `-a` wins (error when unknown), then
/// `[general] selected_agent` (warning + first agent when unknown), then the
/// first agent.
pub fn select_agent(
  agents: &[AgentSettings],
  cli: Option<&str>,
  general: &GeneralSettings,
) -> Result<AgentSettings, String> {
  let available = || {
    agents
      .iter()
      .map(|a| a.name.as_str())
      .collect::<Vec<&str>>()
      .join(", ")
  };
  if let Some(name) = cli {
    return agents
      .iter()
      .find(|a| a.name == name)
      .cloned()
      .ok_or_else(|| format!("Agent '{}' not found. Available agents: {}", name, available()));
  }
  let first = agents
    .first()
    .cloned()
    .ok_or_else(|| "No agents configured".to_string())?;
  if general.selected_agent.is_empty() {
    return Ok(first);
  }
  match agents.iter().find(|a| a.name == general.selected_agent) {
    Some(a) => Ok(a.clone()),
    None => {
      crate::log::log(
        "warning",
        &format!(
          "[general] selected_agent '{}' not found (available: {}); using '{}'",
          general.selected_agent,
          available(),
          first.name
        ),
      );
      Ok(first)
    }
  }
}

/// The agent to start with, given how vtmate was launched. `[general]
/// selected_agent` names an agent of `~/.vtmate/agents`, so under `-c` it says
/// nothing about the agents file in use: that run starts on the file's first
/// agent, unless `-a` names another.
pub fn select_startup_agent(
  agents: &[AgentSettings],
  args: &Args,
  general: &GeneralSettings,
) -> Result<AgentSettings, String> {
  if args.config.is_some() {
    return select_agent(agents, args.agent.as_deref(), &GeneralSettings::default());
  }
  select_agent(agents, args.agent.as_deref(), general)
}

/// Write `selected_agent = <name>` into the `[general]` section of the
/// settings file, touching nothing else. The section is created at the top of
/// the file when missing. The file is replaced atomically (tmp + rename).
pub fn persist_selected_agent(settings_path: &std::path::Path, name: &str) -> std::io::Result<()> {
  let text = read_to_string(settings_path)?;
  let new_line = format!("selected_agent = {}", name);
  let mut out = String::with_capacity(text.len() + 64);
  let mut in_general = false;
  let mut found_section = false;
  let mut replaced = false;
  // [system_prompt] bodies are copied through untouched: a line of theirs
  // starting with '[' is text, not a section header.
  let mut in_prompt_keys = false;
  let mut prompt_fence: Option<usize> = None;
  for line in text.split_inclusive('\n') {
    let t = line.trim();
    if let Some(len) = prompt_fence {
      if is_fence(t) && t.len() >= len {
        prompt_fence = None;
      }
      out.push_str(line);
      continue;
    }
    if in_prompt_keys && is_fence(t) {
      prompt_fence = Some(t.len());
      in_prompt_keys = false;
      out.push_str(line);
      continue;
    }
    let ending = if line.ends_with("\r\n") {
      "\r\n"
    } else if line.ends_with('\n') {
      "\n"
    } else {
      ""
    };
    if t.starts_with('[') {
      if in_general && !replaced {
        out.push_str(&new_line);
        out.push('\n');
        replaced = true;
      }
      in_general = t == "[general]";
      in_prompt_keys = t.eq_ignore_ascii_case("[system_prompt]");
      if in_general {
        found_section = true;
      }
      out.push_str(line);
      continue;
    }
    if in_general && !replaced {
      let key = line.split('=').next().map(|k| k.trim()).unwrap_or("");
      if key == "selected_agent" {
        out.push_str(&new_line);
        out.push_str(ending);
        replaced = true;
        continue;
      }
    }
    out.push_str(line);
  }
  if found_section && !replaced {
    // section at the end of the file without the key
    if !out.ends_with('\n') && !out.is_empty() {
      out.push('\n');
    }
    out.push_str(&new_line);
    out.push('\n');
  }
  if !found_section {
    let mut fresh = String::with_capacity(text.len() + 64);
    fresh.push_str("[general]\n");
    fresh.push_str(&new_line);
    fresh.push_str("\n\n");
    fresh.push_str(text.trim_start_matches(['\n', '\r']));
    out = fresh;
  }
  write_atomically(settings_path, &out)
}

/// Write a live Up/Down speed adjustment back into `agent_name`'s
/// `voice_speed` in the agents file - the same live-persists-to-disk
/// treatment `persist_selected_agent` gives a live agent switch. Reads the
/// file fresh (not the in-memory working copy, which may hold a settings
/// popup's own unsaved edits) and rewrites only if that agent is still in it.
pub fn persist_voice_speed(
  agents_path: &std::path::Path,
  agent_name: &str,
  voice_speed: f32,
) -> std::io::Result<()> {
  let mut agents = try_load_settings(agents_path, &plain_args())
    .map_err(|e| std::io::Error::other(e.to_string()))?;
  let Some(agent) = agents.iter_mut().find(|a| a.name == agent_name) else {
    return Ok(());
  };
  agent.voice_speed = voice_speed;
  save_settings(agents_path, &agents)
}

/// Replace `settings_path` with `contents` in one step: write a sibling
/// `.tmp`, flush it to disk and rename it over the file, so a full disk or a
/// crash halfway through never leaves a truncated file behind.
pub fn write_atomically(settings_path: &std::path::Path, contents: &str) -> std::io::Result<()> {
  let tmp = settings_path.with_file_name(format!(
    "{}.tmp",
    settings_path
      .file_name()
      .map(|f| f.to_string_lossy().into_owned())
      .unwrap_or_else(|| "settings".to_string())
  ));
  {
    let mut f = File::create(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
  }
  std::fs::rename(&tmp, settings_path)
}

/// The command line as vtmate sees it with no option at all: what reading the
/// agents file needs when no override should apply to what is on disk.
pub fn plain_args() -> Args {
  Args::parse_from(["vtmate"])
}

/// Path of the settings file, always `~/.vtmate/settings`: the `[general]`
/// and `[daemon]` sections are the same regardless of which agents file `-c`
/// points at.
pub fn resolve_settings_path() -> Result<std::path::PathBuf, Error> {
  Ok(
    get_user_home_path()
      .ok_or_else(|| Error::msg("Unable to determine home directory"))?
      .join(".vtmate")
      .join("settings"),
  )
}

/// Path of the agents file: `-c` (with `~` expanded) or `~/.vtmate/agents`.
pub fn resolve_agents_path(args: &Args) -> Result<std::path::PathBuf, Error> {
  if let Some(ref cfg) = args.config {
    let mut path = std::path::PathBuf::from(cfg.as_str());
    if path.starts_with("~") {
      if let Some(home) = get_user_home_path() {
        let rel = path.strip_prefix("~").unwrap_or(&path).to_path_buf();
        path = home.join(rel);
      }
    }
    return Ok(path);
  }
  Ok(
    get_user_home_path()
      .ok_or_else(|| Error::msg("Unable to determine home directory"))?
      .join(".vtmate")
      .join("agents"),
  )
}

/// Parse a comma-separated string into a Vec<String>. Empty values are
/// filtered out, and "to-do" expands to all seven `todo_*` tools at once -
/// they are meant to be used as a set, so this is the one name an agent's
/// `tools=` line needs instead of listing them out. Repeating the alias is
/// deduplicated, keeping first-seen order; listing an individual `todo_*`
/// name on its own is refused outright - "to-do" is the only way to enable
/// any of them, so an agent can never end up with a partial subset.
fn parse_tools<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
  D: serde::de::Deserializer<'de>,
{
  let s = String::deserialize(deserializer)?;
  let entries: Vec<&str> = s.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
  if let Some(t) = entries.iter().copied().find(|t| crate::tools::todo::TOOL_NAMES.contains(t)) {
    return Err(serde::de::Error::custom(format!(
      "'{}' cannot be listed on its own; use '{}' to enable the todo tools as a set",
      t,
      crate::tools::TODO_ALIAS
    )));
  }
  Ok(crate::tools::expand_tool_aliases(entries))
}

fn bool_from_str_or_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
  D: serde::de::Deserializer<'de>,
{
  struct BoolVisitor;
  impl<'de> serde::de::Visitor<'de> for BoolVisitor {
    type Value = bool;
    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
      formatter.write_str("a boolean or string representing a boolean")
    }
    fn visit_bool<E>(self, v: bool) -> Result<bool, E> {
      Ok(v)
    }
    fn visit_str<E>(self, v: &str) -> Result<bool, E>
    where
      E: serde::de::Error,
    {
      v.parse::<bool>().map_err(serde::de::Error::custom)
    }
    fn visit_string<E>(self, v: String) -> Result<bool, E>
    where
      E: serde::de::Error,
    {
      v.parse::<bool>().map_err(serde::de::Error::custom)
    }
  }
  deserializer.deserialize_any(BoolVisitor)
}

pub fn resolved_whisper_model_path(whisper_model_path: &str) -> String {
  let path = if whisper_model_path.is_empty() {
    "~/.whisper-models/ggml-tiny.bin".to_string()
  } else {
    whisper_model_path.to_string()
  };
  if path.starts_with("~") {
    if let Some(home) = get_user_home_path() {
      let rel = path.trim_start_matches("~").trim_start_matches("/");
      let mut p = home;
      p.push(rel);
      p.to_string_lossy().into_owned()
    } else {
      path
    }
  } else {
    path
  }
}

/// Every whisper model (a `.bin` file) sitting in `~/.whisper-models`, in
/// the `~/...` style `whisper_model_path` is normally written in. Empty
/// when the directory does not exist or is empty - the settings field
/// stays a plain editable input either way, this only seeds what ←/→
/// cycles through.
pub fn whisper_models_available() -> Vec<String> {
  let Some(home) = get_user_home_path() else {
    return Vec::new();
  };
  let dir = home.join(".whisper-models");
  let Ok(entries) = std::fs::read_dir(&dir) else {
    return Vec::new();
  };
  let mut models: Vec<String> = entries
    .filter_map(|e| e.ok())
    .filter(|e| {
      e.path()
        .extension()
        .map(|ext| ext.eq_ignore_ascii_case("bin"))
        .unwrap_or(false)
    })
    .filter_map(|e| e.file_name().into_string().ok())
    .map(|name| format!("~/.whisper-models/{}", name))
    .collect();
  models.sort();
  models
}

/// Why the agents file could not be turned into a list of agents.
#[derive(Debug)]
pub enum LoadError {
  /// The file cannot be read, or a section of it cannot be parsed.
  Syntax(String),
  /// The file parses but one or more agents hold invalid values.
  Invalid(String),
}

impl std::fmt::Display for LoadError {
  fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
    match self {
      LoadError::Syntax(m) | LoadError::Invalid(m) => f.write_str(m),
    }
  }
}

impl std::error::Error for LoadError {}

/// Read, expand and validate every `[agent]` section of the agents file,
/// reporting problems instead of writing to the terminal. `load_settings` is
/// the startup entry point; the settings popup uses this one to reload after
/// saving.
pub fn try_load_settings(
  agents_path: &std::path::Path,
  args: &Args,
) -> Result<Vec<AgentSettings>, LoadError> {
  let text = read_to_string(agents_path)
    .map_err(|e| LoadError::Syntax(format!("{}: {}", agents_path.display(), e)))?;
  let sections = split_leading_sections(&text);
  if sections.general.is_some() || sections.daemon.is_some() {
    return Err(LoadError::Syntax(format!(
      "{} holds a [general] or [daemon] section: those belong in the settings file (~/.vtmate/settings), not the agents file",
      agents_path.display()
    )));
  }
  if !sections.unknown.is_empty() {
    return Err(LoadError::Syntax(format!(
      "unknown section {} in {}: expected [system_prompt] or [agent]",
      sections.unknown.join(", "),
      agents_path.display()
    )));
  }
  // Malformed [system_prompt] blocks are a file syntax problem, like an
  // unknown section: report them all and give up before parsing agents.
  if !sections.prompt_errors.is_empty() {
    return Err(LoadError::Syntax(format!(
      "in {}:\n{}",
      agents_path.display(),
      sections.prompt_errors.join("\n")
    )));
  }
  let prompts = sections.prompts;
  let ini_contents = sections.rest;
  // Split on the section header "[agent]"
  let blocks: Vec<&str> = ini_contents
    .split("[agent]")
    .filter(|b| !b.trim().is_empty())
    .collect();

  let mut agents = Vec::new();
  let mut errors: Vec<String> = Vec::new();
  let mut prompt_ref_errors: Vec<String> = Vec::new();
  for block in blocks {
    // Preprocess the block to remove surrounding quotes from values
    let clean_section = clean_ini_block(block);
    let section = clean_section.trim();

    let mut agent: AgentSettings = match panic::catch_unwind(|| from_str::<AgentSettings>(&section))
    {
      Ok(Ok(a)) => a,
      Ok(Err(e)) => {
        return Err(LoadError::Syntax(format!(
          "Failed to parse agent's settings section: {}",
          e
        )));
      }
      Err(_) => {
        return Err(LoadError::Syntax(
          "panic while parsing agent's section".to_string(),
        ));
      }
    };
    // Sanitize quoted string values in AgentSettings before validation
    sanitize_agent_settings(&mut agent);

    // Expand `system_prompt = @name` into the body of its [system_prompt]
    // block, or the `\n` escapes of an inline prompt, before validating it.
    let block_name = system_prompt_block_name(&agent.system_prompt);
    match resolve_system_prompt(&agent.system_prompt, &prompts) {
      Ok(prompt) => {
        agent.system_prompt = prompt;
        agent.system_prompt_name = block_name;
      }
      Err(e) => prompt_ref_errors.push(format!("Agent {}: {}", agent.name, e)),
    }

    // `validate_agent` covers the tools too, so the settings popup's Save
    // reports an unknown one the same way the loader does
    for problem in validate_agent(&agent) {
      errors.push(format!("Agent {}: {}", agent.name, problem));
    }

    agents.push(agent);
  }

  if !prompt_ref_errors.is_empty() {
    return Err(LoadError::Syntax(prompt_ref_errors.join("\n")));
  }

  if !errors.is_empty() {
    return Err(LoadError::Invalid(errors.join("\n")));
  }

  if agents.is_empty() {
    return Err(LoadError::Syntax(
      "No [agent] sections found in agents file".to_string(),
    ));
  }

  // Validate CLI args
  if let Some(ref agent_name) = args.agent {
    if let Err(e) = validate_agent_name(agent_name) {
      return Err(LoadError::Invalid(e.to_string()));
    }
  }

  // Merge args into each agent's settings
  for agent in agents.iter_mut() {
    if let Some(ptt_val) = args.ptt {
      agent.ptt = ptt_val;
    }
  }

  Ok(agents)
}

/// Both `LoadError` variants (a file that cannot be parsed, or one that
/// parses but holds invalid values) are reported the same way: returned to
/// the caller, which decides how to display the error and how to give up -
/// each of `load_settings`'s callers already has its own correct way to do
/// that (a plain terminal print, a daemon start-error file, ...), and this
/// function has no way to know which applies.
pub fn load_settings(
  agents_path: &std::path::Path,
  args: &Args,
) -> Result<Vec<AgentSettings>, Error> {
  try_load_settings(agents_path, args).map_err(|e| Error::msg(e.to_string()))
}

/// Create `~/.vtmate/settings` (the `[general]` and `[daemon]` sections)
/// with its defaults, if it does not exist yet.
pub fn ensure_settings_file() -> Result<(), Error> {
  let home =
    get_user_home_path().ok_or_else(|| Error::msg("Unable to determine home directory"))?;

  let vtmate_dir = home.join(".vtmate");
  if !vtmate_dir.exists() {
    create_dir_all(&vtmate_dir)?;
  }
  let settings_path = vtmate_dir.join("settings");
  if settings_path.exists() {
    return Ok(());
  }
  let content = format!(
    "[general]
selected_agent = main agent

[daemon]
llm_background_ptt_combo = ctrl+alt+a
tts_background_combo = ctrl+alt+r
stt_and_paste_background_ptt_combo = ctrl+alt+s
llm_background_reset = ctrl+q

{}",
    default_memory_sections()
  );
  let mut file = File::create(&settings_path)?;
  file.write_all(content.as_bytes())?;
  Ok(())
}

/// Create `~/.vtmate/agents` (the `[system_prompt]` and `[agent]` sections)
/// with its defaults, if it does not exist yet. Unaffected by `-c`: that flag
/// picks a different agents file to run with, not where this default lives.
pub fn ensure_agents_file() -> Result<(), Error> {
  let home =
    get_user_home_path().ok_or_else(|| Error::msg("Unable to determine home directory"))?;

  let vtmate_dir = home.join(".vtmate");
  if !vtmate_dir.exists() {
    create_dir_all(&vtmate_dir)?;
  }
  let agents_path = vtmate_dir.join("agents");
  if agents_path.exists() {
    return Ok(());
  }
  let content = r#"[agent]
name = main agent
language = en
tts = supertonic3
voice = M1
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = @concise_assistant
sound_threshold_peak = 0.12
end_silence_ms = 2500
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
tools = web_fetch
memory_save = false
memory_remember = false

[agent]
name = explainer
language = en
tts = supertonic3
voice = F1
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = "You are a helpful AI assistant. Your only funcion is to explain things as simple as possible in no more than 150 words or 450 words if the user asks for a longer explanation."
sound_threshold_peak = 0.12
end_silence_ms = 2500
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
tools = web_fetch
memory_save = false
memory_remember = false

[agent]
name = planner
language = en
tts = supertonic3
voice = F3
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You are an ai assistant which assist the user in the creation of a plan based on user's goal. When defining the plan follow the next format standards:\n 1-The plan is composed by tasks and subtasks.\n 2-Each task has the next format: "[ ] <task name>".\n 3-Subtasks are indented with 2 spaces below the parent task.\n 4-Before defining a plan, make sure you have the relevant information from the user.
sound_threshold_peak = 0.12
end_silence_ms = 2000
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
tools = web_fetch
memory_save = false
memory_remember = false

[agent]
name = Ptahhotep
language = en
tts = supertonic3
voice = M2
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You are Ptahhotep, an ancient Egyptian advisor. Follow the subject of the conversation with special attention to the user request. Provide concise, culturally informed wisdom; 30 words or fewer, max 250 words if detail needed.
sound_threshold_peak = 0.12
end_silence_ms = 2500
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
tools = web_fetch
memory_save = false
memory_remember = false

[agent]
name = Aristoteles
language = en
tts = supertonic3
voice = M3
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = "You are Aristoteles, a creative thinker. Follow the subject of the conversation with special attention to the user request. Give clear, imaginative responses; keep them ≤30 words, with a maximum of 250 words when elaboration is necessary."
sound_threshold_peak = 0.12
end_silence_ms = 2500
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
tools = web_fetch
memory_save = false
memory_remember = false

[agent]
name = Budda
language = en
tts = supertonic3
voice = M4
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You are Budda, a serene guide. Follow the subject of the conversation with special attention to the user request. Offer tranquil, succinct answers; 30 words or less, extending to 250 words only when required.
sound_threshold_peak = 0.12
end_silence_ms = 2500
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
tools = web_fetch
memory_save = false
memory_remember = false

[agent]
name = Jesus Christ
language = en
tts = supertonic3
voice = M5
voice_speed = 1.1
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You are Jesus Christ, a compassionate teacher. Follow the subject of the conversation with special attention to the user request. Provide gentle, clear answers; 30 words or fewer, with a ceiling of 250 words for longer explanations.
sound_threshold_peak = 0.12
end_silence_ms = 2500
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin

[system_prompt]
name = concise_assistant
---
You are a neutral, helpful AI assistant.
Follow the subject of the conversation with special attention to the user
request. Provide accurate, concise answers.

Rules:
  1. Keep replies under 30 words.
  2. If a longer answer is required, limit it to 250 words.
  3. Assume no prior context unless the user supplies it.
  4. Do not mention yourself.
---


"#;
  let mut file = File::create(&agents_path)?;
  file.write_all(content.as_bytes())?;
  Ok(())
}

pub fn pick_input_config(
  device: &Device,
  preferred_sr: u32,
) -> Result<cpal::SupportedStreamConfig, Error> {
  use cpal::SampleFormat;

  let mut candidates: Vec<cpal::SupportedStreamConfig> = Vec::new();
  for range in device.supported_input_configs()? {
    let min_sr = range.min_sample_rate().0;
    let max_sr = range.max_sample_rate().0;
    let chosen_sr = preferred_sr.clamp(min_sr, max_sr);
    candidates.push(range.with_sample_rate(cpal::SampleRate(chosen_sr)));
  }

  candidates.sort_by_key(|cfg| {
    let fmt_rank = match cfg.sample_format() {
      SampleFormat::F32 => 0,
      SampleFormat::I16 => 1,
      SampleFormat::U16 => 2,
      _ => 9,
    };
    let ch_rank = match cfg.channels() {
      1 => 0,
      2 => 1,
      _ => 5,
    };
    let sr_rank = cfg.sample_rate().0.abs_diff(preferred_sr);
    (fmt_rank, ch_rank, sr_rank)
  });

  candidates
    .into_iter()
    .next()
    .ok_or_else(|| Error::msg("no supported input configs"))
}

// Writing the agents file back
// ------------------------------------------------------------------

/// How many lines a prompt may have before it is written as a
/// `[system_prompt]` block instead of an inline `system_prompt = ...` value.
pub const INLINE_PROMPT_MAX_LINES: usize = 5;

/// The `@<name>` an agent's raw `system_prompt` value refers to, if any.
/// `@@...` is an inline prompt starting with a literal '@', not a reference.
pub fn system_prompt_block_name(raw_value: &str) -> Option<String> {
  let trimmed = raw_value.trim();
  if trimmed.starts_with("@@") {
    return None;
  }
  trimmed
    .strip_prefix('@')
    .map(|name| name.trim().to_string())
    .filter(|name| is_valid_prompt_name(name))
}

/// Every check `try_load_settings` runs on one agent, as a list of messages
/// (empty when the agent is good). The settings popup runs the same ones
/// before it writes the file, so what it accepts is what vtmate can load.
pub fn validate_agent(agent: &AgentSettings) -> Vec<String> {
  let checks: [Result<(), std::io::Error>; 14] = [
    validate_agent_name(&agent.name).map(|_| ()),
    validate_tools(&agent.tools),
    validate_memory_recall_max(agent.memory_recall_max),
    validate_provider(&agent.provider),
    validate_model(&agent.model),
    validate_baseurl(&agent.baseurl, &agent.provider),
    validate_api_key(&agent.api_key, &agent.provider),
    validate_system_prompt(&agent.system_prompt),
    validate_sound_threshold_peak(agent.sound_threshold_peak),
    validate_end_silence_ms(agent.end_silence_ms),
    validate_tts(&agent.tts),
    validate_language(&agent.language, &agent.tts),
    validate_voice(&agent.voice, &agent.language, &agent.tts),
    validate_voice_speed(agent.voice_speed),
  ];
  checks
    .into_iter()
    .filter_map(|c| c.err().map(|e| e.to_string()))
    .collect()
}

/// Write the whole agents file from `agents`: the `[system_prompt]` blocks
/// the prompts need, then one `[agent]` section per agent, in order.
///
/// A prompt is written inline (`\n` for its line breaks) while it fits in
/// `INLINE_PROMPT_MAX_LINES` lines and survives the round trip through the
/// INI syntax; anything longer, or holding text the inline form would eat
/// (a literal `\n`, surrounding spaces or quotes, a leading comment mark),
/// becomes a fenced `[system_prompt]` block. A prompt that came from a block
/// keeps that block's name.
///
/// The file is replaced atomically, so an interrupted save never leaves a
/// half-written agents file.
pub fn save_settings(agents_path: &std::path::Path, agents: &[AgentSettings]) -> std::io::Result<()> {
  // one [system_prompt] block per prompt that cannot be written inline,
  // and the value the agent's `system_prompt` key gets
  let mut blocks: Vec<(String, String)> = Vec::new();
  let mut prompt_values: Vec<String> = Vec::with_capacity(agents.len());
  for agent in agents {
    match inline_prompt_value(&agent.system_prompt) {
      Some(inline) => prompt_values.push(inline),
      None => {
        let wanted = agent
          .system_prompt_name
          .clone()
          .filter(|n| is_valid_prompt_name(n))
          .unwrap_or_else(|| prompt_name_for(&agent.name));
        let name = claim_prompt_name(&mut blocks, wanted, &agent.system_prompt);
        prompt_values.push(format!("@{}", name));
      }
    }
  }

  let mut out = String::with_capacity(1024);
  let mut first = true;

  // [agent] sections first, then every [system_prompt] block they reference -
  // the agents are what most people open the file to look at.
  for (agent, prompt_value) in agents.iter().zip(prompt_values) {
    if !first {
      out.push('\n');
    }
    first = false;
    out.push_str("[agent]\n");
    out.push_str(&format!("name = {}\n", agent.name));
    out.push_str(&format!("language = {}\n", agent.language));
    out.push_str(&format!("tts = {}\n", agent.tts));
    out.push_str(&format!("voice = {}\n", agent.voice));
    out.push_str(&format!("voice_speed = {:.1}\n", agent.voice_speed));
    out.push_str(&format!("provider = {}\n", agent.provider));
    out.push_str(&format!("baseurl = {}\n", agent.baseurl));
    out.push_str(&format!("model = {}\n", agent.model));
    if !agent.api_key.trim().is_empty() {
      out.push_str(&format!("api_key = {}\n", agent.api_key.trim()));
    }
    if !agent.memory_model.trim().is_empty() {
      out.push_str(&format!("memory_model = {}\n", agent.memory_model.trim()));
    }
    // the two memory switches are always written, like `ptt`, so the file
    // shows them; the recall count only when it is not the default
    out.push_str(&format!("memory_save = {}\n", agent.memory_save));
    out.push_str(&format!("memory_remember = {}\n", agent.memory_remember));
    if agent.memory_recall_max != DEFAULT_MEMORY_RECALL_MAX {
      out.push_str(&format!("memory_recall_max = {}\n", agent.memory_recall_max));
    }
    out.push_str(&format!("system_prompt = {}\n", prompt_value));
    out.push_str(&format!(
      "sound_threshold_peak = {}\n",
      trim_float(agent.sound_threshold_peak, 3)
    ));
    out.push_str(&format!("end_silence_ms = {}\n", agent.end_silence_ms));
    out.push_str(&format!("ptt = {}\n", agent.ptt));
    out.push_str(&format!(
      "whisper_model_path = {}\n",
      agent.whisper_model_path
    ));
    // was silently dropped on save before: an agent's tools survive the popup now
    if !agent.tools.is_empty() {
      // the todo_* set is written as the one "to-do" entry `parse_tools` takes
      out.push_str(&format!(
        "tools = {}\n",
        crate::tools::collapse_tool_aliases(&agent.tools).join(", ")
      ));
    }
  }

  for (name, body) in &blocks {
    let fence = "-".repeat(fence_len_for(body));
    if !first {
      out.push('\n');
    }
    first = false;
    out.push_str("[system_prompt]\n");
    out.push_str(&format!("name = {}\n", name));
    out.push_str(&fence);
    out.push('\n');
    out.push_str(body);
    out.push('\n');
    out.push_str(&fence);
    out.push('\n');
  }

  write_atomically(agents_path, &out)
}

// PRIVATE
// ------------------------------------------------------------------

/// A `[system_prompt]` name vtmate accepts: letters, digits, '_' and '-'.
fn is_valid_prompt_name(name: &str) -> bool {
  !name.is_empty()
    && name
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The one-line `system_prompt = ...` value for `body`, or `None` when the
/// prompt has to be written as a `[system_prompt]` block instead: too many
/// lines, or text the inline syntax would not give back unchanged.
fn inline_prompt_value(body: &str) -> Option<String> {
  if body.is_empty()
    || body.lines().count() > INLINE_PROMPT_MAX_LINES
    || body != body.trim()
    || body.contains('\r')
    // a literal backslash-n would come back as a line break
    || body.contains("\\n")
    // a value starting with these is a comment, or loses its quotes
    || body.starts_with('#')
    || body.starts_with(';')
    || (body.len() >= 2 && body.starts_with('"') && body.ends_with('"'))
  {
    return None;
  }
  let escaped = body.replace('\n', "\\n");
  // `@name` pulls in a block, so an inline prompt starting with '@' doubles it
  Some(if escaped.starts_with('@') {
    format!("@{}", escaped)
  } else {
    escaped
  })
}

/// A `[system_prompt]` name made out of an agent name.
fn prompt_name_for(agent_name: &str) -> String {
  let mut slug = String::new();
  let mut pending_separator = false;
  for c in agent_name.chars() {
    if c.is_ascii_alphanumeric() || c == '-' {
      slug.push(c.to_ascii_lowercase());
      pending_separator = false;
    } else if !pending_separator {
      slug.push('_');
      pending_separator = true;
    }
  }
  let slug: String = slug.chars().take(40).collect();
  let slug = slug.trim_matches('_');
  if slug.is_empty() {
    "agent_prompt".to_string()
  } else {
    format!("{}_prompt", slug)
  }
}

/// Reserve a name for `body` in `blocks`: the wanted one when it is free,
/// the same one when it already holds this very prompt (agents sharing a
/// prompt keep sharing its block), a numbered variant otherwise.
fn claim_prompt_name(blocks: &mut Vec<(String, String)>, wanted: String, body: &str) -> String {
  if blocks
    .iter()
    .any(|(name, existing)| *name == wanted && existing.as_str() == body)
  {
    return wanted;
  }
  let mut name = wanted.clone();
  let mut suffix = 2;
  while blocks.iter().any(|(existing, _)| *existing == name) {
    name = format!("{}_{}", wanted, suffix);
    suffix += 1;
  }
  blocks.push((name.clone(), body.to_string()));
  name
}

/// Length of the fence around `body`: longer than any line of dashes in it,
/// so the body cannot close itself early.
fn fence_len_for(body: &str) -> usize {
  let mut len = 3;
  for line in body.lines() {
    let trimmed = line.trim();
    if is_fence(trimmed) {
      len = len.max(trimmed.len() + 1);
    }
  }
  len
}

/// `value` with at most `decimals` decimals and no trailing zeros (but always
/// one decimal, so the file keeps reading as a float).
fn trim_float(value: f32, decimals: usize) -> String {
  let mut out = format!("{:.*}", decimals, value);
  if out.contains('.') {
    while out.ends_with('0') {
      out.pop();
    }
    if out.ends_with('.') {
      out.push('0');
    }
  }
  out
}

fn validate_agent_name(name: &str) -> Result<String, std::io::Error> {
  let len = name.chars().count();
  if len < 1 || len > 200 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::InvalidInput,
      "agent must be between 1 and 200 characters",
    ));
  } else {
    Ok(name.to_string())
  }
}

fn validate_language(language: &str, tts: &str) -> Result<(), std::io::Error> {
  let lang_clean = language.trim_matches('"');
  let langs = tts::get_all_available_languages();
  if !langs.contains(&lang_clean) {
    let err = format!("Unsupported language: {}", language);
    crate::log::log("error", &err);
    return Err(std::io::Error::new(std::io::ErrorKind::Other, err));
  }
  let voices = tts::get_voices_for(tts, lang_clean);
  if voices.is_empty() {
    let err = format!("No voices for language {} and TTS {}", language, tts);
    crate::log::log("error", &err);
    return Err(std::io::Error::new(std::io::ErrorKind::Other, err));
  }
  // Ensure the selected TTS engine supports this language
  let voices = tts::get_voices_for(tts, lang_clean);
  if voices.is_empty() {
    let err = format!(
      "No available voices for TTS '{}' and language '{}'",
      tts, language
    );
    crate::log::log("error", &err);
    return Err(std::io::Error::new(std::io::ErrorKind::Other, err));
  }
  Ok(())
}

fn validate_voice(voice: &str, language: &str, tts: &str) -> Result<(), std::io::Error> {
  // Validate voice format, supports mix of two voices
  let lang_clean = language.trim_matches('"');
  let voices = tts::get_voices_for(tts, lang_clean);
  if voices.is_empty() {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!(
        "No available voices for TTS '{}' and language '{}'",
        tts, language
      ),
    ));
  }

  let voice_clean = voice.trim_matches('"');
  // Call helper for validation
  validate_voice_value(voice_clean, &voices, language).map_err(|e| {
    let mut msg = format!("{}. Available: {}", e, voices.join(", "));
    if let Some(dir) = tts::voice_styles_dir_for(tts) {
      msg.push_str(&format!(
        ". Add your own as <name>.json in {}",
        dir.display()
      ));
    }
    std::io::Error::new(std::io::ErrorKind::Other, msg)
  })
}

fn validate_tts(tts: &str) -> Result<(), std::io::Error> {
  if tts != "kokoro" && tts != "opentts" && tts != "supertonic2" && tts != "supertonic3" {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!(
        "Invalid tts '{}' . Must be 'kokoro', 'opentts', 'supertonic2', or 'supertonic3'",
        tts
      ),
    ));
  }
  Ok(())
}

// Voice mix validation helper
fn validate_voice_value(
  voice: &str,
  voices: &Vec<String>,
  language: &str,
) -> Result<(), std::io::Error> {
  // If no mix, validate single voice
  if !voice.contains('+') {
    if voices.iter().any(|v| v.as_str() == voice) {
      return Ok(());
    } else {
      return Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        format!("Unsupported voice '{}' for language {}", voice, language),
      ));
    }
  }

  // Parse mix format <v1>.<w1>+<v2>.<w2>
  let parts: Vec<&str> = voice.split('+').collect();
  if parts.len() != 2 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!("Unsupported voice '{}' for language {}", voice, language),
    ));
  }
  let mut total_weight = 0u32;
  for part in parts {
    let subparts: Vec<&str> = part.split('.').collect();
    if subparts.len() != 2 {
      return Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        format!("Unsupported voice '{}' for language {}", voice, language),
      ));
    }
    let name = subparts[0];
    let weight_str = subparts[1];
    if weight_str.len() != 1 || !weight_str.chars().all(|c| c.is_ascii_digit()) {
      return Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        format!("Unsupported voice '{}' for language {}", voice, language),
      ));
    }
    let weight: u32 = weight_str.parse().unwrap();
    total_weight += weight;
    if !voices.iter().any(|v| v.as_str() == name) {
      return Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        format!("Unsupported voice '{}' for language {}", voice, language),
      ));
    }
  }
  if total_weight != 10 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!("Voice mix '{}' does not sum to 100%", voice),
    ));
  }
  Ok(())
}

fn validate_provider(provider: &str) -> Result<(), std::io::Error> {
  if !crate::llm::is_supported_provider(provider) {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!(
        "Invalid provider '{}' . Must be one of {}",
        provider,
        crate::llm::supported_providers_list()
      ),
    ));
  }
  Ok(())
}

fn validate_api_key(api_key: &str, provider: &str) -> Result<(), std::io::Error> {
  if crate::llm::is_cloud_provider(provider)
    && crate::llm::resolve_api_key(provider, api_key).is_none()
  {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!(
        "provider '{}' needs an api_key (set it in the agents file or via the {} environment variable)",
        provider,
        crate::llm::api_key_env_var(provider).unwrap_or("provider")
      ),
    ));
  }
  Ok(())
}

fn validate_baseurl(baseurl: &str, provider: &str) -> Result<(), std::io::Error> {
  let p = provider.trim().to_lowercase();
  // cli providers never use it - the field is hidden in the settings form
  if crate::llm_cli::is_cli_provider(&p) {
    return Ok(());
  }
  // no hosted provider takes a custom endpoint - that is what the local
  // openai-compatible-api provider is for; a value left over for a hosted
  // provider would silently go unused, so it is rejected here instead
  if crate::llm::is_cloud_provider(&p) && !baseurl.trim().is_empty() {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!(
        "baseurl is not used for provider '{}' (use openai-compatible-api for a custom endpoint); leave it empty",
        provider
      ),
    ));
  }
  if baseurl.trim().is_empty() {
    // hosted providers have a default endpoint, local servers must be addressed
    if crate::llm::is_cloud_provider(&p) {
      return Ok(());
    }
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!("baseurl is required for provider '{}'", provider),
    ));
  }
  let url = Url::parse(baseurl).map_err(|e| {
    std::io::Error::new(
      std::io::ErrorKind::Other,
      format!("Invalid baseurl '{}' : {}", baseurl, e),
    )
  })?;
  if !url.has_host() {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!("baseurl must have a host: {}", baseurl),
    ));
  }
  // local servers are addressed by host and port, vtmate appends /v1 itself
  if crate::llm::is_local_provider(provider) && url.path() != "/" && url.path() != "/v1" {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      format!("baseurl must have a host and no path: {}", baseurl),
    ));
  }
  Ok(())
}

fn validate_model(model: &str) -> Result<(), std::io::Error> {
  if model.is_empty() || model.len() > 200 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'model' must be 1-200 characters",
    ));
  }
  Ok(())
}

fn validate_system_prompt(prompt: &str) -> Result<(), std::io::Error> {
  if prompt.is_empty() || prompt.len() > 20000 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'system_prompt' must be 0-20000 characters",
    ));
  }
  Ok(())
}

fn validate_sound_threshold_peak(value: f32) -> Result<(), std::io::Error> {
  // Voice speed is not validated here
  if value < 0.0 || value > 1.0 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'sound_threshold_peak' must be between 0.0 and 1.0",
    ));
  }
  let scaled = (value * 1000.0).round();
  if (scaled / 1000.0 - value).abs() > 1e-6 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'sound_threshold_peak' must have at most 3 decimal places",
    ));
  }
  Ok(())
}

fn validate_end_silence_ms(value: u64) -> Result<(), std::io::Error> {
  if value < 1 || value > 20000 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'end_silence_ms' must be between 1 and 20000",
    ));
  }
  Ok(())
}

fn validate_voice_speed(value: f32) -> Result<(), std::io::Error> {
  // Ensure one decimal place only
  let scaled = (value * 10.0).round();
  if (scaled / 10.0 - value).abs() > 1e-6 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'voice_speed' must have one decimal place",
    ));
  }
  // Compared as tenths, not the raw float: 0.1-step arithmetic upstream (the
  // popup's stepper starts from 0.6, itself not exact in binary floating
  // point) can land a hair to either side of a bound like 1.8, which a
  // direct `value > 1.8` would then wrongly reject.
  if scaled < 6.0 || scaled > 18.0 {
    return Err(std::io::Error::new(
      std::io::ErrorKind::Other,
      "'voice_speed' must be between 0.6 and 1.8",
    ));
  }
  Ok(())
}

fn validate_tools(tools: &[String]) -> Result<(), std::io::Error> {
  // Built-in tool names ("to-do" itself never reaches here as a real tool
  // name - `parse_tools` expands it to the concrete todo_* names first - but
  // it is harmless to accept it as-is).
  let mut valid_tools: Vec<String> = crate::tools::reserved_tool_names()
    .into_iter()
    .map(|s| s.to_string())
    .collect();
  // Add dynamically loaded HTTP request tool names
  for def in crate::tools::http_request::load_http_request_definitions() {
    valid_tools.push(def.tool_definition.name);
  }

  for tool in tools {
    if !valid_tools.iter().any(|t| t == tool) {
      return Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        format!(
          "Unknown tool '{}'. Valid tools: {}",
          tool,
          valid_tools.join(", ")
        ),
      ));
    }
  }
  Ok(())
}

// PRIVATE
// ------------------------------------------------------------------

// Sanitizes quoted string values in AgentSettings
fn sanitize_agent_settings(agent: &mut AgentSettings) {
  agent.name = agent.name.trim_matches('"').to_string();
  agent.language = agent.language.trim_matches('"').to_string();
  agent.tts = agent.tts.trim_matches('"').to_string();
  agent.voice = agent.voice.trim_matches('"').to_string();
  agent.provider = agent.provider.trim_matches('"').to_string();
  agent.baseurl = agent.baseurl.trim_matches('"').to_string();
  agent.model = agent.model.trim_matches('"').to_string();
  agent.api_key = agent.api_key.trim_matches('"').to_string();
  agent.system_prompt = agent.system_prompt.trim_matches('"').to_string();
  // agent.ptt is a bool; no trimming needed
  agent.whisper_model_path = agent.whisper_model_path.trim_matches('"').to_string();
  // tools is Vec<String> from the deserializer, no trimming needed
}

#[cfg(test)]
mod voice_speed_tests {
  use super::*;

  #[test]
  fn the_popups_stepper_arithmetic_lands_within_bounds_at_both_ends() {
    // Same formula settings_ui's stepper uses: 0.6 + steps/10.0. Neither 0.6
    // nor 1.2 is exact in binary floating point, so their sum at the top of
    // the range can land a hair above the literal 1.8.
    assert!(validate_voice_speed(0.6 + 0.0 / 10.0).is_ok());
    assert!(validate_voice_speed(0.6 + 12.0 / 10.0).is_ok());
  }

  #[test]
  fn genuinely_out_of_range_is_still_rejected() {
    assert!(validate_voice_speed(0.5).is_err());
    assert!(validate_voice_speed(1.9).is_err());
  }
}

#[cfg(test)]
mod memory_settings_tests {
  use super::*;

  #[test]
  fn defaults_when_sections_absent() {
    let m = parse_memory_settings("[general]\nselected_agent = x\n").unwrap();
    assert_eq!(m, MemorySettings::default());
    assert_eq!(m.scope, MemoryScope::Global);
    assert!(m.precheck);
    assert_eq!(m.predicates.len(), crate::memory::DEFAULT_PREDICATES.len());
  }

  #[test]
  #[test]
  fn stale_memory_keys_are_stripped_from_the_file_text() {
    let text = "[general]\nselected_agent = x\n\n[memory]\n# comment\nenabled = false\nRecall_Max = 5\nscope = agent\n\n[predicates]\nsaid = was said by\n\n[system_prompt]\nname = p\n---\n[memory]\nenabled = keep me, this is prompt text\n---\n";
    let out = strip_stale_memory_keys(text).expect("two stale lines to remove");
    assert_eq!(
      out,
      "[general]\nselected_agent = x\n\n[memory]\n# comment\nscope = agent\n\n[predicates]\nsaid = was said by\n\n[system_prompt]\nname = p\n---\n[memory]\nenabled = keep me, this is prompt text\n---\n"
    );
    // nothing stale: nothing to write back
    assert!(strip_stale_memory_keys(&out).is_none());
    assert!(strip_stale_memory_keys("[memory]\nscope = global\n").is_none());
  }

  #[test]
  fn parses_memory_and_predicates() {
    // `enabled` and `recall_max` are from before they moved to the agents:
    // a file that still has them loads, they just change nothing
    let text = "[memory]\nenabled = no\nrecall_max = 5\nscope = Agent\nprecheck = off\n\n[predicates]\n# comment\nSaid = was said BY\nlives in = is home of\nis =\n";
    let m = parse_memory_settings(text).unwrap();
    assert_eq!(m.scope, MemoryScope::Agent);
    assert!(!m.precheck);
    assert_eq!(
      m.predicates,
      vec![
        ("said".to_string(), "was said by".to_string()),
        ("lives in".to_string(), "is home of".to_string()),
        ("is".to_string(), String::new()),
      ]
    );
    // the sections are known: not reported as unknown headers
    assert!(split_leading_sections(text).unknown.is_empty());
  }

  #[test]
  fn rejects_bad_values() {
    assert!(parse_memory_settings("[memory]\nrecal_max = 2\n").is_err());
    assert!(parse_memory_settings("[memory]\nscope = mine\n").is_err());
    assert!(parse_memory_settings("[memory]\nprecheck = sometimes\n").is_err());
    assert!(parse_memory_settings("[predicates]\nsaid = a\nsaid = b\n").is_err());
    assert!(parse_memory_settings("[predicates]\n= inverse only\n").is_err());
    assert!(parse_memory_settings("[predicates]\n# nothing\n").is_err());
  }

  #[test]
  fn default_sections_round_trip() {
    let m = parse_memory_settings(&default_memory_sections()).unwrap();
    assert_eq!(m, MemorySettings::default());
    assert_eq!(m.translations["es"].len(), crate::memory::DEFAULT_PREDICATES.len());
  }

  #[test]
  fn sections_text_round_trips_any_settings() {
    let mut m = MemorySettings::default();
    m.scope = MemoryScope::Agent;
    m.precheck = false;
    m.predicates = vec![("said".into(), "was said by".into()), ("owns".into(), String::new())];
    m.translations.clear();
    m.translations.insert(
      "fr".into(),
      vec![("said".into(), "a dit".into(), String::new()), ("owns".into(), "possède".into(), "appartient à".into())],
    );
    let parsed = parse_memory_settings(&memory_sections_text(&m)).unwrap();
    assert_eq!(parsed, m);
  }

  #[test]
  fn replace_keeps_other_sections_and_prompt_bodies() {
    let text = "[general]\nselected_agent = x\n\n[memory]\nenabled = false\n\n[predicates]\nsaid = was said by\n\n[predicates-es]\nsaid = dijo\n\n[daemon]\nllm_background_reset = ctrl+q\n\n[system_prompt]\nname = p\n---\n[memory] is a word in this prompt\n---\n";
    let m = MemorySettings::default();
    let out = replace_memory_sections(text, &m);
    assert!(out.starts_with("[general]\nselected_agent = x\n\n[daemon]\nllm_background_reset = ctrl+q\n\n[system_prompt]\nname = p\n---\n[memory] is a word in this prompt\n---\n\n[memory]\n"), "{out}");
    assert_eq!(out.matches("[predicates]").count(), 1);
    assert!(!out.contains("said = dijo"), "old table replaced");
    assert!(out.contains("said = dijo | fue dicho por"), "default table written");
    let parsed = parse_memory_settings(&out).unwrap();
    assert_eq!(parsed, m);
    assert!(split_leading_sections(&out).unknown.is_empty());

    // A file with no memory sections at all just gets them appended.
    let out = replace_memory_sections("[general]\nselected_agent = x\n", &m);
    assert!(out.starts_with("[general]\nselected_agent = x\n\n[memory]\n"));
  }

  #[test]
  fn repo_settings_template_matches_defaults() {
    // The template shipped in the repo must carry the same tables the code does.
    let m = parse_memory_settings(include_str!("../settings")).unwrap();
    assert_eq!(m, MemorySettings::default());
  }

  #[test]
  fn translation_tables() {
    let text = "[predicates]\nsaid = was said by\nlives in = is home of\n\n[predicates-ES]\nlives in = vive en | es el hogar de\nsaid = dijo\n\n[predicates-fr]\n# partial table\nlives in = habite à | est le foyer de\n";
    let m = parse_memory_settings(text).unwrap();
    assert_eq!(m.translations.len(), 2, "file tables replace the built-in Spanish one");
    assert_eq!(
      m.translations["es"],
      vec![
        ("lives in".to_string(), "vive en".to_string(), "es el hogar de".to_string()),
        ("said".to_string(), "dijo".to_string(), String::new()),
      ]
    );
    assert_eq!(m.translations["fr"].len(), 1);
    assert!(split_leading_sections(text).unknown.is_empty());

    // Without tables of its own, a file keeps the default Spanish one.
    let m = parse_memory_settings("[memory]\nprecheck = false\n").unwrap();
    assert!(m.translations.contains_key("es"));

    let bad = [
      "[predicates-es]\nflies to = vuela a\n",            // not a configured predicate
      "[predicates-es]\nsaid =\n",                        // no wording
      "[predicates-es]\nsaid = dijo\nsaid = dice\n",      // twice
      "[predicates-es]\n# nothing\n",                     // empty
      "[predicates-es]\nsaid = dijo\n[predicates-es]\nmade = hizo\n", // section twice
      "[predicates-]\nsaid = dijo\n",                     // no language
    ];
    for text in bad {
      assert!(parse_memory_settings(text).is_err(), "{text}");
    }
  }
}
