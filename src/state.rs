// ------------------------------------------------------------------
//  Application state
// ------------------------------------------------------------------

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// API
// ------------------------------------------------------------------

/// Valid range for the debate modal's "Max turns" field (and `--max-turns`
/// generally): a debate needs at least 2 replies to be a back-and-forth, and
/// this is the highest value the field's 13-digit input cap allows for.
pub const DEBATE_MAX_TURNS_RANGE: std::ops::RangeInclusive<u64> = 2..=1_000_000_000_000;

#[derive(Clone, Debug)]
pub struct UiState {
  pub thinking: Arc<AtomicBool>,
  pub playing: Arc<AtomicBool>,
  pub agent_speaking: Arc<AtomicBool>, // voice activity flag
  pub peak: Arc<Mutex<f32>>,           // current audio peak
  pub spinner_index: usize,
  pub quiet: bool,
}

#[derive(Debug)]
pub struct PlaybackState {
  pub paused: Arc<AtomicBool>,
  pub playback_active: Arc<AtomicBool>,
  /// True while the agent's voice is actually coming out of the speaker.
  ///
  /// `playback_active` cannot answer that question: audio arrives in chunks
  /// and the queue runs dry between them, so it drops to false many times
  /// during a single phrase. Interrupting by voice in one of those moments
  /// used to be ignored. This one only drops once nothing has been played for
  /// a short while, and nothing waits on it, so phrase timing is unaffected.
  pub speaking: Arc<AtomicBool>,
  /// Frames of silence emitted since the last real sample, feeding `speaking`.
  pub silent_frames: Arc<AtomicU64>,
  pub gate_until_ms: Arc<AtomicU64>,
  pub volume: Arc<Mutex<f32>>,
}

pub static GLOBAL_STATE: OnceLock<Arc<AppState>> = OnceLock::new();

/// What the conversation thread should do with a captured utterance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum UtteranceKind {
  /// Transcribe and send to the LLM (normal conversation turn).
  #[default]
  Llm,
  /// Transcribe and paste the text at the cursor (daemon dictation).
  Paste,
  /// Transcribe nothing; the utterance is thrown away (daemon reset).
  Discard,
}

/// Snapshotted by the record thread at the moment an utterance is flushed, so
/// the kind and the attached text always travel with the audio they belong to.
#[derive(Clone, Debug, Default)]
pub struct UtteranceMeta {
  pub kind: UtteranceKind,
  /// Selected desktop text to append to the transcript (daemon LLM turns).
  pub attachment: Option<String>,
}

#[derive(Debug)]
pub struct AppState {
  pub conversation_paused: Arc<AtomicBool>,
  pub voice: Arc<Mutex<String>>,
  pub ui: UiState,
  pub speed: AtomicU32,
  pub conversation_history: crate::conversation::ConversationHistory,
  pub agent_name: Arc<Mutex<String>>,
  /// Every agent of the agents file, in file order. Replaced (not only
  /// read) at run time: the settings popup writes the file and puts the
  /// agents it loaded back here.
  pub agents: Arc<Mutex<Vec<crate::config::AgentSettings>>>,
  pub tts: Arc<Mutex<String>>,
  pub language: Arc<Mutex<String>>,
  pub provider: Arc<Mutex<String>>,
  pub baseurl: Arc<Mutex<String>>,
  pub model: Arc<Mutex<String>>,
  pub api_key: Arc<Mutex<String>>,
  /// The live agent's memory extraction model (empty: its own model).
  pub memory_model: Arc<Mutex<String>>,
  /// The live agent's `memory_save` switch: facts from its turns are stored.
  pub memory_save: Arc<AtomicBool>,
  /// The live agent's `memory_remember` switch: its replies recall memories.
  pub memory_remember: Arc<AtomicBool>,
  /// The live agent's `memory_recall_max`: memories recalled per reply.
  pub memory_recall_max: Arc<AtomicU64>,
  /// The live agent's `tools` list, so `live_agent_settings` keeps it.
  pub tools: Arc<Mutex<Vec<String>>>,
  pub system_prompt: Arc<Mutex<String>>,
  pub playback: PlaybackState,
  pub status_line: Arc<Mutex<String>>,
  pub interrupt_counter: Arc<AtomicU64>,
  pub recording_paused: Arc<AtomicBool>,
  pub processing_response: Arc<AtomicBool>,
  /// True for the whole span of a reply, from the moment a user message is
  /// accepted until its audio has fully finished playing (or the turn was
  /// interrupted). The mic callback (`record.rs`) ORs this into its
  /// barge-in check, so speaking up while the LLM is still thinking, or
  /// between TTS phrases, interrupts just as fast as speaking over audio
  /// that is already playing.
  pub reply_in_flight: Arc<AtomicBool>,
  pub ptt: Arc<AtomicBool>,
  /// Voice detection peak, in thousandths (0.125 is stored as 125). An atomic
  /// because the audio callback reads it on every buffer, and the settings
  /// popup writes it while that callback runs.
  pub sound_threshold_peak: Arc<AtomicU32>,
  /// Silence that ends an utterance in LIVE mode. Read by the same callback.
  pub end_silence_ms: Arc<AtomicU64>,
  pub whisper_model_path: Arc<Mutex<String>>,
  pub debate_enabled: Arc<AtomicBool>,
  /// Set whenever a debate (re)starts - `--debate` on the CLI, or the Ctrl+D
  /// popup - and its initial subject still needs to be submitted as turn 0.
  /// `conversation_thread`'s loop consumes this with a swap the moment it
  /// next runs, so it cannot be missed regardless of exactly when that
  /// happens relative to `debate_enabled` being set - unlike watching for a
  /// false-to-true edge on `debate_enabled` itself, which only works if the
  /// loop is observing at precisely the right instant.
  pub debate_pending_submit: Arc<AtomicBool>,
  pub debate_subject: Arc<Mutex<String>>,
  pub debate_agents: Arc<Mutex<Vec<crate::config::AgentSettings>>>,
  pub debate_turn: Arc<AtomicU64>,
  /// `--max-turns`: debate replies to run before ending the debate; 0 means
  /// no limit.
  pub max_turns: Arc<AtomicU64>,
  /// True while the running debate was started with `--debate` on the
  /// command line (as opposed to the Ctrl+D popup): `--max-turns` reaching
  /// its limit then exits the process, keeping a scripted run
  /// non-interactive, instead of switching back to conversation mode. Set at
  /// CLI startup and cleared whenever the popup starts a debate instead.
  pub debate_started_via_cli: Arc<AtomicBool>,
  pub debate_paused: Arc<AtomicBool>,
  pub debate_modal_visible: Arc<AtomicBool>,
  pub debate_modal_selected_agent1: Arc<Mutex<usize>>,
  pub debate_modal_selected_agent2: Arc<Mutex<usize>>,
  pub debate_modal_focus: Arc<Mutex<u8>>, // 0 = agent1, 1 = agent2, 2 = max turns, 3 = subject text field
  /// Typed initial-message text of the debate modal, the same role as
  /// `--debate`'s trailing `<subject>` argument. Committed to
  /// `debate_subject` when the modal is confirmed.
  pub debate_modal_subject: Arc<Mutex<String>>,
  /// Caret position (in chars) inside `debate_modal_subject`.
  pub debate_modal_caret: Arc<Mutex<usize>>,
  /// Typed `--max-turns` value of the debate modal (digits only; blank means
  /// no limit). Committed to `max_turns` when the modal is confirmed.
  pub debate_modal_max_turns: Arc<Mutex<String>>,
  /// Caret position (in chars) inside `debate_modal_max_turns`.
  pub debate_modal_max_turns_caret: Arc<Mutex<usize>>,
  /// The `t` popup showing the most recently touched TODO list: open/closed.
  pub todo_popup_visible: Arc<AtomicBool>,
  /// The Ctrl+E save popup: open/closed.
  pub save_modal_visible: Arc<AtomicBool>,
  /// "[ ] Save as .txt and single .wav" checkbox.
  pub save_modal_check_txt: Arc<AtomicBool>,
  /// "[ ] Save as html with playable turns" checkbox.
  pub save_modal_check_html: Arc<AtomicBool>,
  pub save_modal_focus: Arc<Mutex<u8>>, // 0 = txt checkbox, 1 = html checkbox
  /// Folder name of the save session currently running, if any - refreshed
  /// by the keyboard handler whenever the popup opens or a save is stopped,
  /// and mirrored to an attached client via `StateView` so it can render the
  /// "stop recording" screen without access to the daemon's own `save_path`.
  pub save_modal_folder: Arc<Mutex<Option<String>>>,
  pub save_path: Arc<Mutex<Option<std::path::PathBuf>>>,
  /// `-s`/`--save`, live for the process: starts true when given on the
  /// command line, and can also be flipped on later by an attach client
  /// sending `ClientMsg::StartSave` to an already-running daemon.
  pub save_enabled: Arc<AtomicBool>,
  /// `--save-html`, same lifecycle as `save_enabled`.
  pub save_html_enabled: Arc<AtomicBool>,
  pub start_date: Arc<Mutex<String>>,
  pub undo_pending: Arc<AtomicBool>,
  /// Settings file in use ([general]/[daemon]); `selected_agent` is written
  /// back here on agent switch.
  pub settings_path: Arc<Mutex<PathBuf>>,
  /// Agents file in use ([agent]/[system_prompt]); the Ctrl+S popup reads
  /// and writes it.
  pub agents_path: Arc<Mutex<PathBuf>>,
  /// Meta attached to the next utterance the record thread flushes.
  pub utterance_meta: Arc<Mutex<UtteranceMeta>>,
  /// Whisper model loaded (the daemon reports it as "ready").
  pub stt_ready: Arc<AtomicBool>,
  /// Daemon "read selection aloud" job running.
  pub tts_read_active: Arc<AtomicBool>,
  /// Running as (or attached to) the background daemon.
  pub daemon_mode: AtomicBool,
  /// The Ctrl+S settings popup: closed, or the agent list / form being edited.
  pub settings_ui: Arc<Mutex<crate::settings_ui::SettingsUi>>,
  /// The `m` memory browser popup: closed, or the list / edit form / delete
  /// confirmation being shown.
  pub memory_ui: Arc<Mutex<crate::memory_ui::MemoryUi>>,
  /// The Enter compose popup: closed, or the message and files being edited.
  pub compose_ui: Arc<Mutex<crate::compose::ComposeUi>>,
  /// `--ptt` as it was given on the command line. It overrides what the file
  /// says, at startup and every time the settings popup reloads it.
  pub ptt_override: Mutex<Option<bool>>,
}

impl AppState {
  pub fn new() -> Self {
    Self {
      conversation_paused: Arc::new(AtomicBool::new(false)),
      voice: Arc::new(Mutex::new(String::new())),
      tts: Arc::new(Mutex::new(String::new())),
      language: Arc::new(Mutex::new(String::new())),
      provider: Arc::new(Mutex::new(String::new())),
      baseurl: Arc::new(Mutex::new(String::new())),
      model: Arc::new(Mutex::new(String::new())),
      api_key: Arc::new(Mutex::new(String::new())),
      memory_model: Arc::new(Mutex::new(String::new())),
      memory_save: Arc::new(AtomicBool::new(false)),
      memory_remember: Arc::new(AtomicBool::new(false)),
      memory_recall_max: Arc::new(AtomicU64::new(
        crate::config::DEFAULT_MEMORY_RECALL_MAX as u64,
      )),
      tools: Arc::new(Mutex::new(Vec::new())),
      system_prompt: Arc::new(Mutex::new(String::new())),
      ui: UiState {
        thinking: Arc::new(AtomicBool::new(false)),
        playing: Arc::new(AtomicBool::new(false)),
        agent_speaking: Arc::new(AtomicBool::new(false)), // tts synthesizing
        peak: Arc::new(Mutex::new(0.0)),
        spinner_index: 0,
        quiet: false,
      },
      speed: AtomicU32::new(12),
      conversation_history: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
      agent_name: Arc::new(Mutex::new(String::new())),
      agents: Arc::new(Mutex::new(Vec::new())),
      playback: PlaybackState {
        speaking: Arc::new(AtomicBool::new(false)),
        silent_frames: Arc::new(AtomicU64::new(0)),
        paused: Arc::new(AtomicBool::new(false)),
        playback_active: Arc::new(AtomicBool::new(false)),
        gate_until_ms: Arc::new(AtomicU64::new(0)),
        volume: Arc::new(Mutex::new(1.0_f32)),
      },
      status_line: Arc::new(Mutex::new(String::new())),
      interrupt_counter: Arc::new(AtomicU64::new(0)),
      recording_paused: Arc::new(AtomicBool::new(false)),
      processing_response: Arc::new(AtomicBool::new(false)),
      reply_in_flight: Arc::new(AtomicBool::new(false)),
      ptt: Arc::new(AtomicBool::new(false)),
      sound_threshold_peak: Arc::new(AtomicU32::new(0)),
      end_silence_ms: Arc::new(AtomicU64::new(0)),
      whisper_model_path: Arc::new(Mutex::new(String::new())),
      debate_enabled: Arc::new(AtomicBool::new(false)),
      debate_pending_submit: Arc::new(AtomicBool::new(false)),
      debate_subject: Arc::new(Mutex::new(String::new())),
      debate_agents: Arc::new(Mutex::new(Vec::new())),
      debate_turn: Arc::new(AtomicU64::new(0)),
      max_turns: Arc::new(AtomicU64::new(0)),
      debate_started_via_cli: Arc::new(AtomicBool::new(false)),
      debate_paused: Arc::new(AtomicBool::new(false)),
      debate_modal_visible: Arc::new(AtomicBool::new(false)),
      debate_modal_selected_agent1: Arc::new(Mutex::new(0)),
      debate_modal_selected_agent2: Arc::new(Mutex::new(1)),
      debate_modal_focus: Arc::new(Mutex::new(0)),
      debate_modal_subject: Arc::new(Mutex::new(String::new())),
      debate_modal_caret: Arc::new(Mutex::new(0)),
      debate_modal_max_turns: Arc::new(Mutex::new(String::new())),
      debate_modal_max_turns_caret: Arc::new(Mutex::new(0)),
      todo_popup_visible: Arc::new(AtomicBool::new(false)),
      save_modal_visible: Arc::new(AtomicBool::new(false)),
      save_modal_check_txt: Arc::new(AtomicBool::new(true)),
      save_modal_check_html: Arc::new(AtomicBool::new(false)),
      save_modal_focus: Arc::new(Mutex::new(0)),
      save_modal_folder: Arc::new(Mutex::new(None)),
      save_path: Arc::new(Mutex::new(None)),
      save_enabled: Arc::new(AtomicBool::new(false)),
      save_html_enabled: Arc::new(AtomicBool::new(false)),
      start_date: Arc::new(Mutex::new(String::new())),
      undo_pending: Arc::new(AtomicBool::new(false)),
      settings_path: Arc::new(Mutex::new(PathBuf::new())),
      agents_path: Arc::new(Mutex::new(PathBuf::new())),
      utterance_meta: Arc::new(Mutex::new(UtteranceMeta::default())),
      stt_ready: Arc::new(AtomicBool::new(false)),
      tts_read_active: Arc::new(AtomicBool::new(false)),
      daemon_mode: AtomicBool::new(false),
      settings_ui: Arc::new(Mutex::new(crate::settings_ui::SettingsUi::default())),
      memory_ui: Arc::new(Mutex::new(crate::memory_ui::MemoryUi::default())),
      compose_ui: Arc::new(Mutex::new(crate::compose::ComposeUi::default())),
      ptt_override: Mutex::new(None),
    }
  }

  pub fn with_agent(
    settings: crate::config::AgentSettings,
    agents: Vec<crate::config::AgentSettings>,
    quiet: bool,
    settings_path: PathBuf,
    agents_path: PathBuf,
  ) -> Self {
    let mut state = Self::new();
    state.ui.quiet = quiet;
    state.apply_agent(&settings);
    state.agents = Arc::new(Mutex::new(agents));
    *state.settings_path.lock().unwrap() = settings_path;
    *state.agents_path.lock().unwrap() = agents_path;
    state
  }

  /// Make `agent` the active one: copy its settings into the live state and
  /// set the PTT gate accordingly. Used at startup and on LEFT/RIGHT switches.
  pub fn apply_agent(&self, agent: &crate::config::AgentSettings) {
    *self.voice.lock().unwrap() = agent.voice.clone();
    *self.agent_name.lock().unwrap() = agent.name.clone();
    *self.tts.lock().unwrap() = agent.tts.clone();
    *self.language.lock().unwrap() = agent.language.clone();
    *self.provider.lock().unwrap() = agent.provider.clone();
    *self.baseurl.lock().unwrap() = agent.baseurl.clone();
    *self.model.lock().unwrap() = agent.model.clone();
    *self.api_key.lock().unwrap() = agent.api_key.clone();
    *self.memory_model.lock().unwrap() = agent.memory_model.clone();
    self.memory_save.store(agent.memory_save, Ordering::Relaxed);
    self
      .memory_remember
      .store(agent.memory_remember, Ordering::Relaxed);
    self
      .memory_recall_max
      .store(agent.memory_recall_max as u64, Ordering::Relaxed);
    *self.tools.lock().unwrap() = agent.tools.clone();
    *self.system_prompt.lock().unwrap() = agent.system_prompt.clone();
    self.ptt.store(agent.ptt, Ordering::Relaxed);
    self.sound_threshold_peak.store(
      (agent.sound_threshold_peak * 1000.0).round().max(0.0) as u32,
      Ordering::Relaxed,
    );
    self
      .end_silence_ms
      .store(agent.end_silence_ms, Ordering::Relaxed);
    *self.whisper_model_path.lock().unwrap() = agent.whisper_model_path.clone();
    self
      .speed
      .store((agent.voice_speed * 10.0) as u32, Ordering::Relaxed);
    // PTT agents start with the mic gated; live agents record straight away.
    self.recording_paused.store(agent.ptt, Ordering::Relaxed);
  }

  /// The inverse of `apply_agent`: an `AgentSettings` built from the current
  /// live state fields, always up to date with the last Ctrl+S save.
  pub fn live_agent_settings(&self) -> crate::config::AgentSettings {
    crate::config::AgentSettings {
      name: self.agent_name.lock().unwrap().clone(),
      language: self.language.lock().unwrap().clone(),
      tts: self.tts.lock().unwrap().clone(),
      voice: self.voice.lock().unwrap().clone(),
      provider: self.provider.lock().unwrap().clone(),
      baseurl: self.baseurl.lock().unwrap().clone(),
      model: self.model.lock().unwrap().clone(),
      api_key: self.api_key.lock().unwrap().clone(),
      system_prompt: self.system_prompt.lock().unwrap().clone(),
      ptt: self.ptt.load(Ordering::Relaxed),
      whisper_model_path: self.whisper_model_path.lock().unwrap().clone(),
      sound_threshold_peak: self.vad_threshold(),
      end_silence_ms: self.end_silence_ms.load(Ordering::Relaxed),
      voice_speed: self.speed.load(Ordering::Relaxed) as f32 / 10.0,
      system_prompt_name: None,
      memory_model: self.memory_model.lock().unwrap().clone(),
      memory_save: self.memory_save.load(Ordering::Relaxed),
      memory_remember: self.memory_remember.load(Ordering::Relaxed),
      memory_recall_max: self.memory_recall_max.load(Ordering::Relaxed) as usize,
      tools: self.tools.lock().unwrap().clone(),
    }
  }

  /// Voice detection peak the recorder compares buffers against.
  pub fn vad_threshold(&self) -> f32 {
    self.sound_threshold_peak.load(Ordering::Relaxed) as f32 / 1000.0
  }

  /// A copy of the agent list, for callers that only read it.
  pub fn agents(&self) -> Vec<crate::config::AgentSettings> {
    self.agents.lock().unwrap().clone()
  }

  /// Name of the agent at `pos` relative to the active one (wrapping).
  pub fn neighbour_agent(&self, offset: isize) -> Option<crate::config::AgentSettings> {
    let agents = self.agents.lock().unwrap();
    if agents.is_empty() {
      return None;
    }
    let current_name = self.agent_name.lock().unwrap().clone();
    let pos = agents
      .iter()
      .position(|a| a.name == current_name)
      .unwrap_or(0) as isize;
    let len = agents.len() as isize;
    let idx = ((pos + offset) % len + len) % len;
    Some(agents[idx as usize].clone())
  }

  pub fn reset_conversation(&self) {
    self.conversation_history.lock().unwrap().clear();
    *self.save_path.lock().unwrap() = None;
    *self.start_date.lock().unwrap() = String::new();
    // Dropping the sender is what makes the wav writer thread finalize the
    // file (see `playback::clear_wav_tx`) - without this it would otherwise
    // sit open, unfinalized, for the rest of the process's life, since
    // nothing else ever drops it once conversation.rs stops resaving (see
    // `save_enabled`/`save_html_enabled` in daemon-mode reset paths).
    crate::playback::clear_wav_tx();
    crate::html_export::reset();
    // Memories stay (they are long-term), but nothing before this point can
    // be undone any more.
    crate::memory::journal::clear();
  }
}

pub fn get_speed() -> f32 {
  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  state.speed.load(Ordering::Relaxed) as f32 / 10.0
}

pub fn increase_voice_speed() {
  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  let mut cur = state.speed.load(Ordering::Relaxed);
  if cur < 18 {
    cur += 1;
    state.speed.store(cur, Ordering::Relaxed);
    persist_current_voice_speed(state);
  }
}

pub fn decrease_voice_speed() {
  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  let mut cur = state.speed.load(Ordering::Relaxed);
  if cur > 6 {
    cur -= 1;
    state.speed.store(cur, Ordering::Relaxed);
    persist_current_voice_speed(state);
  }
}

/// Write the speed a live Up/Down just set back into the active agent's
/// `voice_speed` in the agents file, the same way switching agents with
/// Left/Right persists that live change too (see `keyboard::switch_agent`).
fn persist_current_voice_speed(state: &AppState) {
  let agents_path = state.agents_path.lock().unwrap().clone();
  if agents_path.as_os_str().is_empty() {
    // no agents file in use (e.g. attached client mirror)
    return;
  }
  let agent_name = state.agent_name.lock().unwrap().clone();
  let voice_speed = get_speed();
  if let Err(e) = crate::config::persist_voice_speed(&agents_path, &agent_name, voice_speed) {
    crate::log::log(
      "warning",
      &format!(
        "Could not save voice_speed to {}: {}",
        agents_path.display(),
        e
      ),
    );
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::AgentSettings;

  fn sample_agent() -> AgentSettings {
    AgentSettings {
      name: "agent-a".to_string(),
      language: "en".to_string(),
      tts: "kokoro".to_string(),
      voice: "af_heart".to_string(),
      provider: "openai".to_string(),
      baseurl: "https://api.openai.com".to_string(),
      model: "gpt-4o".to_string(),
      api_key: "sk-test".to_string(),
      system_prompt: "be terse".to_string(),
      ptt: true,
      whisper_model_path: "base.en.bin".to_string(),
      sound_threshold_peak: 0.125,
      end_silence_ms: 900,
      voice_speed: 1.5,
      system_prompt_name: None,
      memory_model: "llama3.1:8b".to_string(),
      memory_save: true,
      memory_remember: false,
      memory_recall_max: 5,
      tools: vec!["remember".to_string(), "web_fetch".to_string()],
    }
  }

  #[test]
  fn live_agent_settings_round_trips_apply_agent() {
    let state = AppState::new();
    let agent = sample_agent();
    state.apply_agent(&agent);
    assert_eq!(state.live_agent_settings(), agent);
  }

  #[test]
  fn live_agent_settings_reflects_a_later_change() {
    let state = AppState::new();
    state.apply_agent(&sample_agent());
    let mut edited = sample_agent();
    edited.system_prompt = "be verbose".to_string();
    edited.model = "gpt-4o-mini".to_string();
    state.apply_agent(&edited);
    assert_eq!(state.live_agent_settings(), edited);
  }
}
