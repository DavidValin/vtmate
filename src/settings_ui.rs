// ------------------------------------------------------------------
//  Settings popup (Ctrl+S)
//
//  The agents of the agents file, edited from the terminal: a list, a form
//  per agent, and the two confirmations (delete an agent, throw away
//  changes). Everything is edited on a working copy; "Save" writes the file
//  and puts the agents it loaded back into the running state, so the next
//  utterance already uses them.
//
//  This module holds the model and the key handling; `render` draws it the
//  way `ui::render_debate_modal` does, over a dimmed conversation.
// ------------------------------------------------------------------

use crate::config::AgentSettings;
use crate::state::AppState;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::{
  cursor::MoveTo,
  execute,
  style::Print,
  terminal::{self, Clear, ClearType},
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::atomic::Ordering;

// API
// ------------------------------------------------------------------

/// Which part of the popup is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Screen {
  /// The agent list, with the Save / Cancel buttons.
  #[default]
  List,
  /// The new / edit agent form.
  Form,
  /// "Delete <agent>?"
  ConfirmDelete,
  /// "Throw away the changes?" for the whole popup.
  ConfirmDiscard,
  /// ENTER on an agent row while the list is dirty: that also saves every
  /// pending edit, not only the row picked, so it asks first.
  ConfirmSaveSelect,
  /// The memory settings screen (`m` on the list): switches and the predicate table.
  Memory,
  /// New / edit predicate form, over the memory screen.
  PredicateForm,
  /// "Delete <predicate>?"
  ConfirmDeletePredicate,
  /// "Throw away the memory settings changes?"
  ConfirmDiscardMemory,
}

/// One editable value of an agent, in the order the form shows them. The TTS
/// engine comes before the language and the voice because it decides which
/// of those are on offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Field {
  Name,
  Tts,
  Language,
  Voice,
  VoiceSpeed,
  Ptt,
  Provider,
  BaseUrl,
  Model,
  MemorySave,
  MemoryRemember,
  MemoryRecall,
  Tools,
  ApiKey,
  WhisperModel,
  Threshold,
  EndSilence,
  SystemPrompt,
}

pub const FIELDS: [Field; 18] = [
  Field::Name,
  Field::Tts,
  Field::Language,
  Field::Voice,
  Field::VoiceSpeed,
  Field::Ptt,
  // only meaningful in LIVE mode (ptt off, voice-activity detection listens
  // for you); hidden while ptt is on - see `visible_fields`
  Field::Threshold,
  Field::EndSilence,
  Field::Provider,
  Field::BaseUrl,
  Field::Model,
  Field::MemorySave,
  Field::MemoryRemember,
  // hidden while Memory (remember) is OFF - see `visible_fields`. The
  // agent's `memory_model` is a file-only setting, not shown here.
  Field::MemoryRecall,
  Field::Tools,
  Field::ApiKey,
  Field::WhisperModel,
  Field::SystemPrompt,
];

/// Suggestion rows shown under the Tools field at once.
const TOOL_ROWS: usize = 6;

/// The TTS engines an agent can speak with.
pub const TTS_ENGINES: [&str; 4] = ["supertonic3", "supertonic2", "kokoro", "opentts"];

/// Longest agent name the form accepts (what `validate_agent_name` allows).
pub const NAME_MAX: usize = 200;

/// The form being filled in, on top of the agent list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Form {
  /// Position in the working list, or `None` for a new agent.
  pub editing: Option<usize>,
  /// The agent as it is being typed.
  pub draft: AgentSettings,
  /// The agent as the form opened on it, to know whether anything was typed.
  pub original: AgentSettings,
  /// Cursor: a `visible_fields()` index. There are no buttons here - ESCAPE
  /// is the only way out (see `close_form`).
  pub cursor: usize,
  /// Character position inside the focused text field.
  pub caret: usize,
  /// Models last fetched from `draft.provider`'s cli, and what went wrong
  /// fetching them, if anything - see `refresh_cli_models`.
  pub cli_models: Vec<String>,
  pub cli_models_provider: String,
  pub cli_models_error: Option<String>,
  /// Whether `draft.provider` is actually there: a cli's binary on PATH,
  /// or ollama/llama-server answering at `draft.baseurl`. `None` until the
  /// check resolves - see `refresh_cli_models` and, for ollama specifically,
  /// `poll_ollama_models`.
  pub provider_reachable: Option<bool>,
  pub provider_reachable_for: String,
  /// Models last fetched from the running ollama server, refreshed every 5s
  /// while the form shows an ollama agent - see `poll_ollama_models`.
  pub ollama_models: Vec<String>,
  pub ollama_models_error: Option<String>,
  /// Whether at least one ollama fetch has completed, so a model missing
  /// from an empty list (never fetched yet) is not mistaken for one missing
  /// from a genuinely empty (never-pulled) ollama.
  pub ollama_fetched_once: bool,
  /// The Tools field as typed, comma separated. `draft.tools` is parsed from
  /// it on every edit, so a trailing comma or space survives while typing.
  #[serde(default)]
  pub tools_text: String,
  /// Highlighted row of the suggestion list under the Tools field, if any.
  #[serde(default)]
  pub tools_pick: Option<usize>,
  /// `(name, description)` of every tool an agent may be given, read when
  /// the form opens - see `tools::available_tools`.
  #[serde(default)]
  pub tools_available: Vec<(String, String)>,
}

impl Form {
  fn dirty(&self) -> bool {
    self.draft != self.original
  }
  fn fields(&self) -> Vec<Field> {
    visible_fields(&self.draft)
  }
  fn field(&self) -> Option<Field> {
    self.fields().get(self.cursor).copied()
  }
  /// What a text field shows: the Tools entry as typed, else the draft's value.
  fn text(&self, field: Field) -> String {
    if field == Field::Tools {
      self.tools_text.clone()
    } else {
      field_text(&self.draft, field)
    }
  }
  /// Every tool the agents file accepts.
  fn tool_names(&self) -> Vec<String> {
    self.tools_available.iter().map(|(n, _)| n.clone()).collect()
  }
  /// The tools the suggestion list offers: memory works without its tools,
  /// so they are left for the file (see `tools::MEMORY_TOOL_NAMES`).
  fn offered_tool_names(&self) -> Vec<String> {
    self
      .tools_available
      .iter()
      .map(|(n, _)| n.clone())
      .filter(|n| !crate::tools::MEMORY_TOOL_NAMES.contains(&n.as_str()))
      .collect()
  }
}

/// The whole popup. Kept in `AppState` so the daemon can mirror it to an
/// attached terminal, which renders it from its own copy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SettingsUi {
  pub open: bool,
  pub screen: Screen,
  /// The agents being edited.
  pub agents: Vec<AgentSettings>,
  /// The agents as they are in the file, to know whether anything changed.
  pub saved: Vec<AgentSettings>,
  /// Cursor of the list: an agent row, then the Save and Cancel buttons.
  pub cursor: usize,
  pub form: Form,
  /// A line shown at the bottom of the popup (what went wrong, what was done).
  pub notice: Option<String>,
  /// `notice` is a problem, not a confirmation.
  pub notice_is_error: bool,
  /// Whether the microphone was already gated when the popup opened. It is
  /// gated while you type, so a LIVE agent does not answer what you say to
  /// yourself, and put back the way it was on the way out.
  pub was_recording_paused: bool,
  /// The memory settings screen's working copy (see `MemoryEdit`).
  #[serde(default)]
  pub memory: MemoryEdit,
}

impl SettingsUi {
  fn on_save(&self) -> bool {
    self.cursor == self.agents.len()
  }
  fn on_cancel(&self) -> bool {
    self.cursor == self.agents.len() + 1
  }
  fn dirty(&self) -> bool {
    self.agents != self.saved
  }
  fn set_error(&mut self, message: impl Into<String>) {
    self.notice = Some(message.into());
    self.notice_is_error = true;
  }
  fn set_info(&mut self, message: impl Into<String>) {
    self.notice = Some(message.into());
    self.notice_is_error = false;
  }
}

/// Open the popup on the agents of the running agents file. Returns the UI
/// messages to send (the popup, or why it cannot be opened).
pub fn open(state: &AppState) -> Vec<String> {
  let agents_path = state.agents_path.lock().unwrap().clone();
  if agents_path.as_os_str().is_empty() {
    return vec!["line|\n\x1b[31m✗ No agents file in use, nothing to edit\x1b[0m\n".to_string()];
  }
  // straight from the file: the running agents may carry command line
  // overrides (`--ptt`), and those must not be written back as settings
  let agents = match crate::config::try_load_settings(&agents_path, &crate::config::plain_args())
  {
    Ok(agents) => agents,
    Err(e) => {
      return vec![format!(
        "line|\n\x1b[31m✗ Cannot edit {}: {}\x1b[0m\n",
        agents_path.display(),
        e
      )];
    }
  };
  let mut ui = state.settings_ui.lock().unwrap();
  let current = state.agent_name.lock().unwrap().clone();
  *ui = SettingsUi {
    open: true,
    screen: Screen::List,
    cursor: agents.iter().position(|a| a.name == current).unwrap_or(0),
    saved: agents.clone(),
    agents,
    form: Form::default(),
    notice: None,
    notice_is_error: false,
    was_recording_paused: state.recording_paused.swap(true, Ordering::Relaxed),
    memory: MemoryEdit::default(),
  };
  vec!["settings_show|".to_string()]
}

/// Handle one key press while the popup is open. Returns the UI messages the
/// caller has to send; the settings lock is never held while they are sent.
pub fn handle_key(state: &AppState, k: &KeyEvent) -> Vec<String> {
  if k.kind == KeyEventKind::Release {
    return Vec::new();
  }
  let mut commit = false;
  let mut commit_memory = false;
  let mut messages: Vec<String> = Vec::new();
  let mut restore_mic = None;
  {
    let mut ui = state.settings_ui.lock().unwrap();
    if !ui.open {
      return messages;
    }
    match ui.screen {
      Screen::List => list_key(&mut ui, k, &mut commit),
      Screen::Form => form_key(&mut ui, k),
      Screen::ConfirmDelete => confirm_delete_key(&mut ui, k),
      Screen::ConfirmDiscard => confirm_discard_key(&mut ui, k),
      Screen::ConfirmSaveSelect => confirm_save_select_key(&mut ui, k, &mut commit),
      Screen::Memory => memory_key(&mut ui, k, &mut commit_memory),
      Screen::PredicateForm => predicate_form_key(&mut ui, k),
      Screen::ConfirmDeletePredicate => confirm_delete_predicate_key(&mut ui, k),
      Screen::ConfirmDiscardMemory => confirm_discard_memory_key(&mut ui, k),
    }
    if ui.screen == Screen::Memory && !ui.memory.loaded {
      load_memory_edit(state, &mut ui);
    }
    if !ui.open {
      messages.push("settings_hide|".to_string());
      restore_mic = Some(ui.was_recording_paused);
    } else {
      messages.push("settings_update|".to_string());
    }
  }
  // closed without saving: the microphone goes back to what it was doing
  // (a save applies the agent instead, which sets this itself)
  if let Some(paused) = restore_mic {
    state.recording_paused.store(paused, Ordering::Relaxed);
  }
  if commit {
    messages.extend(save(state));
  }
  if commit_memory {
    messages.extend(save_memory(state));
  }
  messages
}

pub fn is_open(state: &AppState) -> bool {
  state.settings_ui.lock().unwrap().open
}

// Saving
// ------------------------------------------------------------------

/// Write the working copy to the agents file, load it back and make it the
/// running configuration. `selected_agent` is written to the settings file
/// separately. Anything rejected leaves the popup open with the reason, and
/// both files untouched.
fn save(state: &AppState) -> Vec<String> {
  let (agents, was, cursor, agents_path, settings_path) = {
    let ui = state.settings_ui.lock().unwrap();
    (
      ui.agents.clone(),
      ui.saved.clone(),
      ui.cursor,
      state.agents_path.lock().unwrap().clone(),
      state.settings_path.lock().unwrap().clone(),
    )
  };

  let fail = |message: String| -> Vec<String> {
    state.settings_ui.lock().unwrap().set_error(message);
    vec!["settings_update|".to_string()]
  };

  if let Err(problem) = check_agents(&agents) {
    return fail(problem);
  }

  // ENTER on an agent row asks for that one specifically - `cursor` is only
  // a valid agent index in that case, never on the Save button (parked past
  // the last row). Otherwise the session stays on the agent it was already
  // on: by name, and by its place in the list when that name was the one
  // just renamed.
  let current = state.agent_name.lock().unwrap().clone();
  let selected = agents
    .get(cursor)
    .or_else(|| agents.iter().find(|a| a.name == current))
    .or_else(|| {
      was
        .iter()
        .position(|a| a.name == current)
        .and_then(|at| agents.get(at))
    })
    .or_else(|| agents.first())
    .cloned();
  let Some(selected) = selected else {
    return fail("at least one agent is needed".to_string());
  };

  if let Err(e) = crate::config::save_settings(&agents_path, &agents) {
    return fail(format!("could not write {}: {}", agents_path.display(), e));
  }
  if let Err(e) = crate::config::persist_selected_agent(&settings_path, &selected.name) {
    return fail(format!("could not write {}: {}", settings_path.display(), e));
  }

  // read the file back, so what runs is exactly what is on disk
  let mut reloaded =
    match crate::config::try_load_settings(&agents_path, &crate::config::plain_args()) {
      Ok(agents) => agents,
      Err(e) => return fail(format!("saved, but reading it back failed: {}", e)),
    };
  // the command line still has the last word, as it does at startup
  if let Some(ptt) = *state.ptt_override.lock().unwrap() {
    for agent in reloaded.iter_mut() {
      agent.ptt = ptt;
    }
  }
  let active = reloaded
    .iter()
    .find(|a| a.name == selected.name)
    .cloned()
    .unwrap_or(selected);
  // `debate_agents` is a separate snapshot of the two participants, taken
  // when the debate started; refresh whichever of them this save touched.
  {
    let mut debate_agents = state.debate_agents.lock().unwrap();
    for da in debate_agents.iter_mut() {
      if let Some(fresh) = reloaded.iter().find(|a| a.name == da.name) {
        *da = fresh.clone();
      }
    }
  }
  *state.agents.lock().unwrap() = reloaded;
  state.apply_agent(&active);
  // Saving can change the active agent's tts, not just pick another agent.
  crate::tts::apply_residency(state);

  state.settings_ui.lock().unwrap().open = false;
  vec![
    "settings_hide|".to_string(),
    format!(
      "line|\n\x1b[32m✓ Settings saved - agent '\x1b[37m{}\x1b[32m' is live\x1b[0m\n",
      active.name
    ),
  ]
}

/// Everything that has to hold for the whole list, not only for one agent.
fn check_agents(agents: &[AgentSettings]) -> Result<(), String> {
  if agents.is_empty() {
    return Err("at least one agent is needed".to_string());
  }
  for (i, agent) in agents.iter().enumerate() {
    if let Some(problem) = crate::config::validate_agent(agent).first() {
      return Err(format!("'{}': {}", agent.name, problem));
    }
    if agents.iter().take(i).any(|other| other.name == agent.name) {
      return Err(format!("two agents are named '{}'", agent.name));
    }
  }
  Ok(())
}

/// Whether `agent` (at `index` in the working list) differs from what is on
/// disk: `None` when it matches an entry of `saved` with the same name
/// exactly, `Some("updated")` when that entry exists but differs, or when no
/// entry of `saved` has this name but one existed at this same position (a
/// rename - `close_form` always edits an existing row in place, so its
/// position in `saved` is still this one), and `Some("new")` only when
/// `index` itself is past the end of `saved` (a row `close_form` appended).
fn agent_status(index: usize, agent: &AgentSettings, saved: &[AgentSettings]) -> Option<&'static str> {
  if let Some(s) = saved.iter().find(|s| s.name == agent.name) {
    return if s == agent { None } else { Some("updated") };
  }
  if index < saved.len() {
    Some("updated")
  } else {
    Some("new")
  }
}

// Key handling
// ------------------------------------------------------------------

fn list_key(ui: &mut SettingsUi, k: &KeyEvent, commit: &mut bool) {
  let last = ui.agents.len() + 1; // rows, then Save, then Cancel
  match k.code {
    KeyCode::Esc => {
      if ui.dirty() {
        ui.screen = Screen::ConfirmDiscard;
      } else {
        ui.open = false;
      }
    }
    KeyCode::Up => {
      ui.notice = None;
      ui.cursor = if ui.cursor == 0 { last } else { ui.cursor - 1 };
    }
    KeyCode::Down => {
      ui.notice = None;
      ui.cursor = if ui.cursor >= last { 0 } else { ui.cursor + 1 };
    }
    KeyCode::Tab => {
      // Tab is for leaving the list: it goes straight to Save, wherever the
      // cursor is among the agents. Stepping down through a long list to
      // reach the buttons is what ↑/↓ are for.
      ui.notice = None;
      ui.cursor = if ui.on_save() {
        last // Save -> Cancel
      } else if ui.on_cancel() {
        0 // Cancel -> back to the top of the list
      } else {
        ui.agents.len() // any agent row -> Save
      };
    }
    KeyCode::Left | KeyCode::Right => {
      // the two buttons sit side by side
      if ui.on_save() {
        ui.cursor += 1;
      } else if ui.on_cancel() {
        ui.cursor -= 1;
      }
    }
    KeyCode::Enter => {
      if ui.on_cancel() {
        if ui.dirty() {
          ui.screen = Screen::ConfirmDiscard;
        } else {
          ui.open = false;
        }
      } else if ui.cursor < ui.agents.len() && ui.dirty() {
        // Picking a row also saves every pending edit across the whole
        // list, not only this one - worth asking first rather than
        // committing it all on a single ENTER.
        ui.screen = Screen::ConfirmSaveSelect;
      } else {
        // On the Save button this keeps whichever agent was already active;
        // on an agent row it makes that one the active agent instead - see
        // `save`'s selection logic.
        *commit = true;
      }
    }
    KeyCode::Char('s') | KeyCode::Char('S') if k.modifiers.contains(KeyModifiers::CONTROL) => {
      // Same as the Save button, wherever the cursor happens to be sitting -
      // parking it there is what tells `save` to keep the active agent
      // rather than switch to whatever row this is.
      ui.cursor = ui.agents.len();
      *commit = true;
    }
    KeyCode::Char(_) if k.modifiers.contains(KeyModifiers::CONTROL) => {}
    KeyCode::Char('n') | KeyCode::Char('N') => new_agent(ui),
    KeyCode::Char('e') | KeyCode::Char('E') => edit_agent(ui),
    KeyCode::Char('m') | KeyCode::Char('M') => {
      ui.notice = None;
      ui.memory.loaded = false;
      ui.screen = Screen::Memory;
    }
    KeyCode::Char('d') | KeyCode::Char('D') => {
      if ui.cursor < ui.agents.len() {
        if ui.agents.len() == 1 {
          ui.set_error("the last agent cannot be deleted");
        } else {
          ui.screen = Screen::ConfirmDelete;
        }
      }
    }
    _ => {}
  }
}

fn new_agent(ui: &mut SettingsUi) {
  // a new agent starts from the selected one: its provider, model and audio
  // levels are almost always what the next agent wants too
  let template = ui
    .agents
    .get(ui.cursor.min(ui.agents.len().saturating_sub(1)))
    .cloned()
    .unwrap_or_else(default_agent);
  let mut draft = AgentSettings {
    name: unique_name(&ui.agents, "new agent"),
    system_prompt_name: None,
    ..template
  };
  if draft.system_prompt.trim().is_empty() {
    draft.system_prompt = "You are a helpful assistant.".to_string();
  }
  ui.notice = None;
  ui.screen = Screen::Form;
  ui.form = Form {
    editing: None,
    caret: draft.name.chars().count(),
    original: draft.clone(),
    tools_text: crate::tools::collapse_tool_aliases(&draft.tools).join(", "),
    tools_available: available_tools(),
    draft,
    ..Form::default()
  };
  refresh_cli_models(ui);
  maybe_spawn_ollama_poller(ui);
}

fn edit_agent(ui: &mut SettingsUi) {
  let Some(agent) = ui.agents.get(ui.cursor).cloned() else {
    return;
  };
  ui.notice = None;
  ui.screen = Screen::Form;
  ui.form = Form {
    editing: Some(ui.cursor),
    caret: agent.name.chars().count(),
    original: agent.clone(),
    tools_text: crate::tools::collapse_tool_aliases(&agent.tools).join(", "),
    tools_available: available_tools(),
    draft: agent,
    ..Form::default()
  };
  refresh_cli_models(ui);
  maybe_spawn_ollama_poller(ui);
}

fn confirm_delete_key(ui: &mut SettingsUi, k: &KeyEvent) {
  match k.code {
    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => ui.screen = Screen::List,
    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
      if ui.cursor < ui.agents.len() {
        let removed = ui.agents.remove(ui.cursor);
        ui.set_info(format!("'{}' removed - not saved yet", removed.name));
      }
      if ui.cursor > ui.agents.len() {
        ui.cursor = ui.agents.len();
      }
      ui.screen = Screen::List;
    }
    _ => {}
  }
}

fn confirm_discard_key(ui: &mut SettingsUi, k: &KeyEvent) {
  match k.code {
    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => ui.screen = Screen::List,
    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => ui.open = false,
    _ => {}
  }
}

fn confirm_save_select_key(ui: &mut SettingsUi, k: &KeyEvent, commit: &mut bool) {
  match k.code {
    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => ui.screen = Screen::List,
    // `list_key`'s ENTER already left `ui.cursor` on the row that was
    // picked, so committing from here selects exactly what accepting was
    // supposed to mean.
    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => *commit = true,
    _ => {}
  }
}

/// ESCAPE out of the form, back to the list. There is no separate "commit"
/// step: each field already writes straight into `form.draft` as it is
/// typed, so leaving just puts that draft into the working list (an update
/// in place when editing, appended when new) - not written to the agents
/// file or the running state until the list itself is saved. An untouched
/// "new agent" form is dropped instead of adding a blank agent.
fn close_form(ui: &mut SettingsUi) {
  let mut draft = ui.form.draft.clone();
  draft.name = draft.name.trim().to_string();
  draft.baseurl = draft.baseurl.trim().to_string();
  draft.model = draft.model.trim().to_string();
  draft.api_key = draft.api_key.trim().to_string();
  draft.whisper_model_path = draft.whisper_model_path.trim().to_string();
  draft.system_prompt = draft.system_prompt.trim().to_string();

  let dirty = ui.form.dirty();
  match ui.form.editing {
    Some(index) if index < ui.agents.len() => {
      ui.agents[index] = draft;
      ui.cursor = index;
    }
    _ if dirty => {
      ui.cursor = ui.agents.len();
      ui.agents.push(draft);
    }
    _ => {}
  }
  ui.screen = Screen::List;
  ui.form = Form::default();
}

fn form_key(ui: &mut SettingsUi, k: &KeyEvent) {
  let last = ui.form.fields().len() - 1; // no buttons here: the cursor only ever walks the fields
  let field = ui.form.field();
  let in_text = matches!(
    field,
    Some(Field::Name)
      | Some(Field::BaseUrl)
      | Some(Field::Tools)
      | Some(Field::ApiKey)
      | Some(Field::WhisperModel)
      | Some(Field::SystemPrompt)
  ) || (field == Some(Field::Model) && !model_is_select(&ui.form.draft.provider));
  // Model on a cli with no listing command but a static seed list, or
  // WhisperModel when there are models sitting in ~/.whisper-models: still
  // an editable text field (typing anything always works), but ←/→ cycles
  // the seed/found list instead of moving the caret one character at a time
  let model_cycles_while_editable = (field == Some(Field::Model)
    && crate::llm_cli::is_cli_provider(&ui.form.draft.provider)
    && !crate::llm_cli::static_models(&ui.form.draft.provider).is_empty())
    || (field == Some(Field::WhisperModel) && !crate::config::whisper_models_available().is_empty());

  // The Tools field has a suggestion list hanging under it: ↑/↓ walk it and
  // TAB / ENTER take the highlighted tool. With nothing highlighted those
  // keys do what they do on every other field.
  if field == Some(Field::Tools) && tools_key(ui, k) {
    return;
  }

  match k.code {
    KeyCode::Esc => {
      close_form(ui);
      return;
    }
    KeyCode::Tab => {
      move_cursor(ui, true, last);
      return;
    }
    KeyCode::BackTab => {
      move_cursor(ui, false, last);
      return;
    }
    KeyCode::Up | KeyCode::Down => {
      let forward = k.code == KeyCode::Down;
      // inside the prompt the arrows walk its lines first
      if field == Some(Field::SystemPrompt) && move_caret_line(ui, forward) {
        return;
      }
      move_cursor(ui, forward, last);
      return;
    }
    KeyCode::Enter => {
      if field == Some(Field::SystemPrompt) {
        insert_char(ui, '\n');
        return;
      }
      move_cursor(ui, true, last);
      return;
    }
    _ => {}
  }

  let Some(field) = field else {
    return;
  };

  match k.code {
    KeyCode::Left if model_cycles_while_editable => {
      step_value(ui, field, -1);
      ui.form.caret = ui.form.text(field).chars().count();
    }
    KeyCode::Right if model_cycles_while_editable => {
      step_value(ui, field, 1);
      ui.form.caret = ui.form.text(field).chars().count();
    }
    KeyCode::Left if in_text => {
      ui.form.caret = ui.form.caret.saturating_sub(1);
    }
    KeyCode::Right if in_text => {
      let len = ui.form.text(field).chars().count();
      ui.form.caret = (ui.form.caret + 1).min(len);
    }
    KeyCode::Left => step_value(ui, field, -1),
    KeyCode::Right => step_value(ui, field, 1),
    KeyCode::Home if in_text => ui.form.caret = 0,
    KeyCode::End if in_text => {
      ui.form.caret = ui.form.text(field).chars().count();
    }
    KeyCode::Backspace if in_text => {
      if ui.form.caret > 0 {
        let caret = ui.form.caret - 1;
        let mut text = ui.form.text(field);
        crate::text_field::remove_char_at(&mut text, caret);
        set_field_text(ui, field, text);
        ui.form.caret = caret;
      }
    }
    KeyCode::Delete if in_text => {
      let mut text = ui.form.text(field);
      if ui.form.caret < text.chars().count() {
        let caret = ui.form.caret;
        crate::text_field::remove_char_at(&mut text, caret);
        set_field_text(ui, field, text);
      }
    }
    KeyCode::Char(c) if in_text && !k.modifiers.contains(KeyModifiers::CONTROL) => {
      insert_char(ui, c);
    }
    _ => {}
  }
  if field == Field::Tools {
    after_tools_edit(ui);
  }
}

/// ↑/↓, TAB and ENTER on the Tools field, when the suggestion list takes
/// them: `true` when the key was consumed here. The list hangs under the
/// input like a dropdown: ↓ from the input highlights the first row, ↑ from
/// the first row goes back to the input, and ↑ from the input or ↓ past the
/// last row leave the field the way they do anywhere else.
fn tools_key(ui: &mut SettingsUi, k: &KeyEvent) -> bool {
  let names = ui.form.offered_tool_names();
  let suggestions = tool_suggestions(&ui.form.tools_text, ui.form.caret, &names);
  match k.code {
    KeyCode::Down if !suggestions.is_empty() => match ui.form.tools_pick {
      None => {
        ui.form.tools_pick = Some(0);
        true
      }
      Some(i) if i + 1 < suggestions.len() => {
        ui.form.tools_pick = Some(i + 1);
        true
      }
      Some(_) => {
        ui.form.tools_pick = None;
        false
      }
    },
    KeyCode::Up if !suggestions.is_empty() => match ui.form.tools_pick {
      Some(0) => {
        ui.form.tools_pick = None;
        true
      }
      Some(i) => {
        ui.form.tools_pick = Some((i - 1).min(suggestions.len() - 1));
        true
      }
      None => false,
    },
    KeyCode::Tab | KeyCode::Enter => match ui.form.tools_pick.and_then(|i| suggestions.get(i)) {
      Some(name) => {
        let (text, caret) = accept_tool(&ui.form.tools_text, ui.form.caret, name);
        set_field_text(ui, Field::Tools, text);
        ui.form.caret = caret;
        ui.form.tools_pick = None;
        true
      }
      None => false,
    },
    _ => false,
  }
}

/// After typing or moving the caret in the Tools field: the best match for
/// the entry being typed is highlighted, so ENTER or TAB takes it at once;
/// an empty entry highlights nothing, so those keys move on instead.
fn after_tools_edit(ui: &mut SettingsUi) {
  let (start, end) = tools_token_at(&ui.form.tools_text, ui.form.caret);
  let names = ui.form.offered_tool_names();
  ui.form.tools_pick = if start == end
    || tool_suggestions(&ui.form.tools_text, ui.form.caret, &names).is_empty()
  {
    None
  } else {
    Some(0)
  };
}

/// The comma separated entry the caret is in: `(start, end)` char indices
/// of its text, surrounding spaces left out (`start == end` for an empty one).
fn tools_token_at(text: &str, caret: usize) -> (usize, usize) {
  let chars: Vec<char> = text.chars().collect();
  let caret = caret.min(chars.len());
  let raw_start = chars[..caret].iter().rposition(|c| *c == ',').map_or(0, |i| i + 1);
  let raw_end = chars[caret..].iter().position(|c| *c == ',').map_or(chars.len(), |i| caret + i);
  let mut start = raw_start;
  let mut end = raw_end;
  while start < end && chars[start].is_whitespace() {
    start += 1;
  }
  while end > start && chars[end - 1].is_whitespace() {
    end -= 1;
  }
  (start, end)
}

/// The entries of a `tools` text as typed: trimmed, empty ones dropped. The
/// "to-do" entry stays as is here - the suggestion list, the typo check and
/// the file all work in these names; only `draft.tools` gets it expanded to
/// the `todo_*` tools the model is given (see `set_field_text`).
fn parse_tools_text(text: &str) -> Vec<String> {
  text
    .split(',')
    .map(str::trim)
    .filter(|t| !t.is_empty())
    .map(str::to_string)
    .collect()
}

/// Tools worth offering for the entry at the caret: those not already listed
/// in another entry, narrowed to the ones containing what is typed there
/// (case-insensitive), the ones starting with it first.
fn tool_suggestions(text: &str, caret: usize, available: &[String]) -> Vec<String> {
  let (start, end) = tools_token_at(text, caret);
  let typed: String = text
    .chars()
    .skip(start)
    .take(end - start)
    .collect::<String>()
    .to_lowercase();
  let chars: Vec<char> = text.chars().collect();
  let before: String = chars[..start.min(chars.len())].iter().collect();
  let after: String = chars[end.min(chars.len())..].iter().collect();
  let listed: Vec<String> = parse_tools_text(&before)
    .into_iter()
    .chain(parse_tools_text(&after))
    .map(|t| t.to_lowercase())
    .collect();
  let mut starts: Vec<String> = Vec::new();
  let mut contains: Vec<String> = Vec::new();
  for name in available {
    let lower = name.to_lowercase();
    if listed.contains(&lower) {
      continue;
    }
    if lower.starts_with(&typed) {
      starts.push(name.clone());
    } else if lower.contains(&typed) {
      contains.push(name.clone());
    }
  }
  starts.extend(contains);
  starts
}

/// `text` with the entry at the caret replaced by `name`, and where the
/// caret lands: after a fresh `, ` when the entry was the last one, so the
/// next tool can be typed straight away, else right after the name.
fn accept_tool(text: &str, caret: usize, name: &str) -> (String, usize) {
  let (start, end) = tools_token_at(text, caret);
  let chars: Vec<char> = text.chars().collect();
  let before: String = chars[..start.min(chars.len())].iter().collect();
  let after: String = chars[end.min(chars.len())..].iter().collect();
  let mut entries = parse_tools_text(&before);
  entries.push(name.to_string());
  let rest = parse_tools_text(&after);
  if rest.is_empty() {
    let text = format!("{}, ", entries.join(", "));
    let caret = text.chars().count();
    (text, caret)
  } else {
    let head = entries.join(", ");
    let caret = head.chars().count();
    entries.extend(rest);
    (entries.join(", "), caret)
  }
}

/// Every tool an agent may be given, as the form keeps it.
fn available_tools() -> Vec<(String, String)> {
  crate::tools::available_tools()
    .into_iter()
    .map(|t| (t.name, t.description))
    .collect()
}

fn move_cursor(ui: &mut SettingsUi, forward: bool, last: usize) {
  ui.form.tools_pick = None;
  ui.form.cursor = if forward {
    if ui.form.cursor >= last {
      0
    } else {
      ui.form.cursor + 1
    }
  } else if ui.form.cursor == 0 {
    last
  } else {
    ui.form.cursor - 1
  };
  place_caret(ui, forward);
}

/// Where the caret lands when the cursor arrives on a field: at the end of a
/// one line value, so typing carries on from what is there, and on the near
/// edge of the system prompt - its first line when coming down into it, its
/// last when coming up. Landing on the far edge would send the very next
/// arrow press straight back out of the prompt, with no way to walk its lines
/// from the side the cursor came from.
fn place_caret(ui: &mut SettingsUi, forward: bool) {
  ui.form.caret = match ui.form.field() {
    Some(Field::SystemPrompt) if forward => 0,
    Some(field) => ui.form.text(field).chars().count(),
    None => 0,
  };
}

/// Move the caret one visual row up or down inside the prompt box - the row
/// actually rendered, which word-wrap can split a single `\n`-delimited
/// line into several of. `false` when there is no such row, so the arrow
/// moves to another field instead.
fn move_caret_line(ui: &mut SettingsUi, down: bool) -> bool {
  let room = system_prompt_room();
  match move_prompt_caret_row(&ui.form.draft.system_prompt, ui.form.caret, room, down) {
    Some(caret) => {
      ui.form.caret = caret;
      true
    }
    None => false,
  }
}

fn insert_char(ui: &mut SettingsUi, c: char) {
  let Some(field) = ui.form.field() else {
    return;
  };
  let mut text = ui.form.text(field);
  if field == Field::Name && text.chars().count() >= NAME_MAX {
    return;
  }
  let caret = ui.form.caret.min(text.chars().count());
  crate::text_field::insert_char_at(&mut text, caret, c);
  set_field_text(ui, field, text);
  ui.form.caret = caret + 1;
}

/// Move a select one step, or a slider by one step of its range.
fn step_value(ui: &mut SettingsUi, field: Field, direction: i32) {
  // read before the draft is borrowed below: whichever list ←/→ cycles
  // through for Model under the current provider - a cli's live-fetched
  // models, its static seed list when it has no listing command, or
  // ollama's
  let provider = ui.form.draft.provider.trim().to_lowercase();
  let model_options: Vec<String> = if field != Field::Model {
    Vec::new()
  } else if crate::llm_cli::has_model_listing(&provider) {
    ui.form.cli_models.clone()
  } else if crate::llm_cli::is_cli_provider(&provider) {
    crate::llm_cli::static_models(&provider)
      .iter()
      .map(|s| s.to_string())
      .collect()
  } else if provider == "ollama" {
    ui.form.ollama_models.clone()
  } else {
    Vec::new()
  };
  let whisper_options: Vec<String> = if field == Field::WhisperModel {
    crate::config::whisper_models_available()
  } else {
    Vec::new()
  };
  let draft = &mut ui.form.draft;
  match field {
    Field::Tts => {
      let options: Vec<String> = TTS_ENGINES.iter().map(|s| s.to_string()).collect();
      draft.tts = cycle(&options, &draft.tts, direction);
      // the language and the voice belong to an engine: keep them possible
      let languages = languages_for(&draft.tts);
      if !languages.iter().any(|l| *l == draft.language) {
        draft.language = languages.first().cloned().unwrap_or_default();
      }
      let voices = crate::tts::get_voices_for(&draft.tts, &draft.language);
      if !voices.iter().any(|v| *v == draft.voice) {
        draft.voice = voices.first().cloned().unwrap_or_default();
      }
    }
    Field::Language => {
      let languages = languages_for(&draft.tts);
      draft.language = cycle(&languages, &draft.language, direction);
      let voices = crate::tts::get_voices_for(&draft.tts, &draft.language);
      if !voices.iter().any(|v| *v == draft.voice) {
        draft.voice = voices.first().cloned().unwrap_or_default();
      }
    }
    Field::Voice => {
      let voices = crate::tts::get_voices_for(&draft.tts, &draft.language);
      draft.voice = cycle(&voices, &draft.voice, direction);
    }
    Field::Provider => {
      draft.provider = cycle(&providers(), &draft.provider, direction);
      maybe_default_baseurl(draft);
    }
    Field::Model if !model_options.is_empty() => {
      draft.model = cycle(&model_options, &draft.model, direction);
    }
    Field::WhisperModel if !whisper_options.is_empty() => {
      draft.whisper_model_path = cycle(&whisper_options, &draft.whisper_model_path, direction);
    }
    Field::Ptt => draft.ptt = !draft.ptt,
    Field::MemorySave => draft.memory_save = !draft.memory_save,
    Field::MemoryRemember => draft.memory_remember = !draft.memory_remember,
    Field::MemoryRecall => {
      draft.memory_recall_max = if direction > 0 {
        (draft.memory_recall_max + 1).min(crate::config::MEMORY_RECALL_MAX_LIMIT)
      } else {
        draft.memory_recall_max.saturating_sub(1)
      }
    }
    Field::VoiceSpeed => {
      let steps = ((draft.voice_speed - 0.6) * 10.0).round() as i32 + direction;
      draft.voice_speed = 0.6 + (steps.clamp(0, 12) as f32) / 10.0;
    }
    Field::Threshold => {
      let steps = (draft.sound_threshold_peak * 20.0).round() as i32 + direction;
      draft.sound_threshold_peak = (steps.clamp(0, 20) as f32) / 20.0;
    }
    Field::EndSilence => {
      let steps = (draft.end_silence_ms as i64 / END_SILENCE_STEP_MS as i64) as i32 + direction;
      draft.end_silence_ms = (steps.clamp(1, 40) as u64) * END_SILENCE_STEP_MS;
    }
    _ => {}
  }
  if field == Field::Provider {
    refresh_cli_models(ui);
    maybe_spawn_ollama_poller(ui);
  }
}

/// Fills `baseurl` with the new provider's own default, unless it already
/// holds something other than one of the known local-provider defaults - a
/// value the user typed in by hand, which is left alone.
fn maybe_default_baseurl(draft: &mut crate::config::AgentSettings) {
  let Some(default) = crate::llm::default_baseurl_for(&draft.provider) else {
    return;
  };
  let current = draft.baseurl.trim();
  let looks_hand_typed = !current.is_empty()
    && crate::llm::LOCAL_PROVIDERS
      .iter()
      .filter_map(|p| crate::llm::default_baseurl_for(p))
      .all(|known_default| current != known_default);
  if !looks_hand_typed {
    draft.baseurl = default.to_string();
  }
}

/// The value after (or before) `current` in `options`, wrapping around. An
/// unknown current value lands on the first option.
fn cycle(options: &[String], current: &str, direction: i32) -> String {
  if options.is_empty() {
    return current.to_string();
  }
  let len = options.len() as i32;
  let at = options.iter().position(|o| o == current).unwrap_or(0) as i32;
  let next = ((at + direction) % len + len) % len;
  options[next as usize].clone()
}

// Field values
// ------------------------------------------------------------------

/// Slider granularity of `end_silence_ms`, in milliseconds.
pub const END_SILENCE_STEP_MS: u64 = 250;

impl Field {
  pub fn label(self) -> &'static str {
    match self {
      Field::Name => "Name",
      Field::Tts => "TTS engine",
      Field::Language => "Language",
      Field::Voice => "Voice",
      Field::VoiceSpeed => "Voice speed",
      Field::Ptt => "Push to talk",
      Field::Provider => "LLM provider",
      Field::BaseUrl => "Base url",
      Field::Model => "LLM model",
      Field::MemorySave => "Memory (save)",
      Field::MemoryRemember => "Memory (remember)",
      Field::MemoryRecall => "Recall max",
      Field::Tools => "Tools",
      Field::ApiKey => "Api key",
      Field::WhisperModel => "Whisper model",
      Field::Threshold => "Mic threshold",
      Field::EndSilence => "End silence",
      Field::SystemPrompt => "System prompt",
    }
  }

  /// The one line of instructions shown while the field has the focus.
  pub fn hint(self) -> &'static str {
    match self {
      Field::Name => "type a name, up to 200 characters - it labels the agent in the status bar",
      Field::Tts => "←/→ pick the voice engine; it decides the languages and voices below",
      Field::Language => "←/→ pick a language of this engine; also used to transcribe you",
      Field::Voice => "←/→ pick a voice of this engine and language",
      Field::VoiceSpeed => "←/→ how fast the agent speaks (0.6 to 1.8)",
      Field::Ptt => "←/→ ON holds SPACE to talk, OFF listens and cuts on silence (LIVE)",
      Field::Provider => "←/→ where the answers come from; hosted ones need an api key",
      Field::BaseUrl => "host and port of a local server, empty for a hosted provider's default",
      Field::Model => "model name as the provider spells it, e.g. llama3.2:3b",
      Field::MemorySave => "←/→ ON extracts the facts in what you say to this agent and stores them",
      Field::MemoryRemember => "←/→ ON adds the stored memories relevant to what you said to this agent's replies",
      Field::MemoryRecall => "←/→ memories recalled into each reply's prompt (0 to 10)",
      Field::Tools => "type to filter, ↑/↓ pick a tool, TAB or ENTER adds it; a comma separates them",
      Field::ApiKey => "hosted providers only; empty falls back to the provider's env var",
      Field::WhisperModel => "path of the whisper .bin used to transcribe (applies on restart)",
      Field::Threshold => "←/→ how loud you have to be to be heard (LIVE mode)",
      Field::EndSilence => "←/→ silence that ends what you say (LIVE mode)",
      Field::SystemPrompt => {
        "what the agent is; ENTER makes a new line, over 5 lines is stored as a block"
      }
    }
  }

  fn is_slider(self) -> bool {
    matches!(
      self,
      Field::VoiceSpeed | Field::Threshold | Field::EndSilence
    )
  }

  fn is_select(self) -> bool {
    matches!(
      self,
      Field::Tts
        | Field::Language
        | Field::Voice
        | Field::Provider
        | Field::Ptt
        | Field::MemorySave
        | Field::MemoryRemember
        | Field::MemoryRecall
    )
  }
}

fn field_text(agent: &AgentSettings, field: Field) -> String {
  match field {
    Field::Name => agent.name.clone(),
    Field::BaseUrl => agent.baseurl.clone(),
    Field::Model => agent.model.clone(),
    Field::ApiKey => agent.api_key.clone(),
    Field::WhisperModel => agent.whisper_model_path.clone(),
    Field::SystemPrompt => agent.system_prompt.clone(),
    _ => String::new(),
  }
}

fn set_field_text(ui: &mut SettingsUi, field: Field, value: String) {
  if field == Field::Tools {
    ui.form.draft.tools = crate::tools::expand_tool_aliases(parse_tools_text(&value));
    ui.form.tools_text = value;
    return;
  }
  let draft = &mut ui.form.draft;
  match field {
    Field::Name => draft.name = value,
    Field::BaseUrl => draft.baseurl = value,
    Field::Model => draft.model = value,
    Field::ApiKey => draft.api_key = value,
    Field::WhisperModel => draft.whisper_model_path = value,
    Field::SystemPrompt => draft.system_prompt = value,
    _ => {}
  }
}

// Live model lists (cli providers, and ollama)
// ------------------------------------------------------------------

/// Refetches the Model picker's options for a cli provider, in the
/// background so a slow or hung cli never freezes the settings popup.
/// Static-list providers resolve near-instantly; a provider with a real
/// listing command runs it in its own thread, `llm_cli::list_models`
/// bounding that with its own timeout.
fn refresh_cli_models(ui: &mut SettingsUi) {
  let provider = ui.form.draft.provider.trim().to_lowercase();

  // reachability indicator (the Provider field's tick / red treatment): a
  // cli's binary on PATH, or a local server actually answering. ollama
  // manages this itself, continuously, from its own poller below; llama-
  // server gets a one-shot check here, the same as a cli's PATH check.
  if provider == "ollama" {
    if ui.form.provider_reachable_for != provider {
      ui.form.provider_reachable_for = provider.clone();
      ui.form.provider_reachable = None; // poll_ollama_models fills this in
    }
  } else if provider == "llama-server" {
    if ui.form.provider_reachable_for != provider {
      ui.form.provider_reachable_for = provider.clone();
      ui.form.provider_reachable = None;
      let baseurl = ui.form.draft.baseurl.clone();
      std::thread::spawn(move || {
        publish_provider_reachable("llama-server", local_server_reachable(&baseurl));
      });
    }
  } else if crate::llm_cli::is_cli_provider(&provider) {
    if ui.form.provider_reachable_for != provider {
      ui.form.provider_reachable_for = provider.clone();
      ui.form.provider_reachable = None;
      let provider_for_check = provider.clone();
      std::thread::spawn(move || {
        publish_provider_reachable(&provider_for_check, crate::llm_cli::is_installed(&provider_for_check));
      });
    }
  } else {
    ui.form.provider_reachable = None;
    ui.form.provider_reachable_for.clear();
  }

  if !crate::llm_cli::is_cli_provider(&provider) {
    ui.form.cli_models.clear();
    ui.form.cli_models_provider.clear();
    ui.form.cli_models_error = None;
    return;
  }

  // model listing: only for the clis that actually have a command for it -
  // no invented list stands in for the rest, the Model field stays free
  // text for them instead (see `model_is_select`)
  if !crate::llm_cli::has_model_listing(&provider) {
    ui.form.cli_models.clear();
    ui.form.cli_models_provider.clear();
    ui.form.cli_models_error = None;
    return;
  }
  if ui.form.cli_models_provider == provider
    && (!ui.form.cli_models.is_empty() || ui.form.cli_models_error.is_some())
  {
    return; // already fetched (or already failed) for this provider
  }
  ui.form.cli_models_provider = provider.clone();
  ui.form.cli_models.clear();
  ui.form.cli_models_error = None;
  std::thread::spawn(move || {
    let result = crate::llm_cli::list_models(&provider);
    let Some(state) = crate::state::GLOBAL_STATE.get().cloned() else {
      return;
    };
    {
      let mut ui = state.settings_ui.lock().unwrap();
      // the user may have moved on to a different provider while this was
      // in flight; a stale answer would otherwise clobber the new one
      if ui.form.draft.provider.trim().to_lowercase() != provider {
        return;
      }
      match result {
        Ok(models) => {
          ui.form.cli_models = models;
          ui.form.cli_models_error = None;
        }
        Err(e) => ui.form.cli_models_error = Some(e),
      }
    }
    if let Some(tx) = crate::log::tx_ui_sender() {
      let _ = tx.send("settings_update|".to_string());
    }
  });
}

/// Publishes a reachability result for `provider`'s Provider-field tick /
/// red treatment, if the draft is still on that same provider (a stale
/// in-flight check must not clobber a newer one), and nudges a redraw.
fn publish_provider_reachable(provider: &str, reachable: bool) {
  if let Some(state) = crate::state::GLOBAL_STATE.get().cloned() {
    let mut ui = state.settings_ui.lock().unwrap();
    if ui.form.draft.provider.trim().to_lowercase() == provider {
      ui.form.provider_reachable = Some(reachable);
    }
  }
  if let Some(tx) = crate::log::tx_ui_sender() {
    let _ = tx.send("settings_update|".to_string());
  }
}

/// Whether something answers an http request at `baseurl` at all right now
/// - not whether it returns anything meaningful, just whether it is up and
/// speaking http. Used for llama-server's reachability check; ollama uses
/// its own richer poller (`poll_ollama_models`) for the same purpose.
fn local_server_reachable(baseurl: &str) -> bool {
  let url = format!("{}/", crate::llm::base_url_with_scheme(baseurl));
  reqwest::blocking::Client::builder()
    .timeout(std::time::Duration::from_secs(3))
    .build()
    .and_then(|c| c.get(&url).send())
    .is_ok()
}

/// At most one ollama poller runs at a time, regardless of how many times
/// the form is opened or the provider cycled through ollama.
static OLLAMA_POLLER_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the background poller (see `poll_ollama_models`) if the draft is
/// now an ollama agent and nothing is already polling for it.
fn maybe_spawn_ollama_poller(ui: &mut SettingsUi) {
  if ui.form.draft.provider.trim().to_lowercase() != "ollama" {
    return;
  }
  if OLLAMA_POLLER_RUNNING
    .compare_exchange(
      false,
      true,
      std::sync::atomic::Ordering::SeqCst,
      std::sync::atomic::Ordering::SeqCst,
    )
    .is_err()
  {
    return; // one is already running; it re-checks the current draft itself
  }
  std::thread::spawn(poll_ollama_models);
}

/// Runs every 5s while the popup shows an ollama agent, refreshing the
/// model list a ◂ ▸ picker offers; exits (clearing the running flag) as soon
/// as the popup closes or moves off ollama, so at most one of these ever
/// runs.
fn poll_ollama_models() {
  loop {
    let Some(state) = crate::state::GLOBAL_STATE.get().cloned() else {
      break;
    };
    let baseurl = {
      let ui = state.settings_ui.lock().unwrap();
      let still_relevant = ui.open
        && ui.screen == Screen::Form
        && ui.form.draft.provider.trim().to_lowercase() == "ollama";
      if !still_relevant {
        break;
      }
      ui.form.draft.baseurl.clone()
    };
    let result = fetch_ollama_models(&baseurl);
    let reachable = result.is_ok();
    {
      let mut ui = state.settings_ui.lock().unwrap();
      if ui.open
        && ui.screen == Screen::Form
        && ui.form.draft.provider.trim().to_lowercase() == "ollama"
      {
        match result {
          Ok(models) => {
            ui.form.ollama_models = models;
            ui.form.ollama_models_error = None;
          }
          Err(e) => ui.form.ollama_models_error = Some(e),
        }
        ui.form.ollama_fetched_once = true;
        ui.form.provider_reachable = Some(reachable);
      }
    }
    if let Some(tx) = crate::log::tx_ui_sender() {
      let _ = tx.send("settings_update|".to_string());
    }
    std::thread::sleep(std::time::Duration::from_secs(5));
  }
  OLLAMA_POLLER_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// One model name per line, from ollama's native tag listing.
fn fetch_ollama_models(baseurl: &str) -> Result<Vec<String>, String> {
  let url = format!("{}/api/tags", crate::llm::base_url_with_scheme(baseurl));
  let client = reqwest::blocking::Client::builder()
    .timeout(std::time::Duration::from_secs(4))
    .build()
    .map_err(|e| e.to_string())?;
  let resp = client
    .get(&url)
    .send()
    .map_err(|e| format!("cannot reach ollama at {}: {}", baseurl, e))?;
  if !resp.status().is_success() {
    return Err(format!("ollama at {} returned {}", baseurl, resp.status()));
  }
  let body: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
  let models: Vec<String> = body
    .get("models")
    .and_then(|m| m.as_array())
    .map(|arr| {
      arr
        .iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect()
    })
    .unwrap_or_default();
  Ok(models)
}

/// The languages an engine can speak, i.e. those it has voices for.
pub fn languages_for(tts: &str) -> Vec<String> {
  crate::tts::get_all_available_languages()
    .into_iter()
    .filter(|lang| !crate::tts::get_voices_for(tts, lang).is_empty())
    .map(|lang| lang.to_string())
    .collect()
}

/// Every provider vtmate can talk to: local servers first, then each hosted
/// api next to its matching cli subscription (so the two ways of reaching
/// the same brand sit together), then whichever of the two has no
/// counterpart.
pub fn providers() -> Vec<String> {
  const PAIRS: &[(&str, &str)] = &[
    ("anthropic-api", "claude-cli"),
    ("openai-api", "codex-cli"),
    ("google-api", "gemini-cli"),
    ("mistral-api", "vibe-cli"),
    ("xai-api", "grok-cli"),
  ];
  let paired: Vec<&str> = PAIRS.iter().flat_map(|(api, cli)| [*api, *cli]).collect();

  let mut out: Vec<String> = crate::llm::LOCAL_PROVIDERS
    .iter()
    .map(|p| p.to_string())
    .collect();
  for (api, cli) in PAIRS {
    out.push(api.to_string());
    out.push(cli.to_string());
  }
  out.extend(
    crate::llm::CLOUD_PROVIDERS
      .iter()
      .filter(|p| !paired.contains(*p))
      .map(|p| p.to_string()),
  );
  out.extend(
    crate::llm_cli::CLI_PROVIDERS
      .iter()
      .filter(|p| !paired.contains(*p))
      .map(|p| p.to_string()),
  );
  out
}

/// Fields shown for `agent`: cli providers use the model a cli reports
/// instead of a base url / api key, so those two are hidden for them; ollama
/// keeps them (it is still addressed over http) but gets its model list from
/// the running server instead of free text. Mic threshold and end silence
/// only matter in LIVE mode (voice-activity detection deciding when you've
/// stopped talking), so they are hidden while push to talk is on.
fn visible_fields(agent: &AgentSettings) -> Vec<Field> {
  let p = agent.provider.trim().to_lowercase();
  let hide_api_key = crate::llm_cli::is_cli_provider(&p);
  // no hosted -api provider takes a custom endpoint - that is what the
  // local openai-compatible-api provider is for (LOCAL_PROVIDERS already
  // keeps baseurl visible for every local provider, so no exception is
  // needed here for it); every cli provider makes no network call of
  // vtmate's own to redirect either
  let hide_base_url = hide_api_key || crate::llm::is_cloud_provider(&p);
  let hide_live_only = agent.ptt;
  // a recall count means nothing while the agent does not recall
  let hide_recall = !agent.memory_remember;
  FIELDS
    .iter()
    .copied()
    .filter(|f| {
      !(hide_api_key && *f == Field::ApiKey)
        && !(hide_base_url && *f == Field::BaseUrl)
        && !(hide_live_only && matches!(f, Field::Threshold | Field::EndSilence))
        && !(hide_recall && *f == Field::MemoryRecall)
    })
    .collect()
}

/// Whether the Provider field shows a reachability tick/red for `provider`:
/// every cli provider (its binary on PATH), plus ollama and llama-server
/// (their address actually answering). The other local/hosted providers get
/// no such check - openai-compatible-api's endpoint varies too freely to
/// probe usefully, and hosted apis are reached fresh on every request
/// anyway.
fn has_reachability_check(provider: &str) -> bool {
  let p = provider.trim().to_lowercase();
  crate::llm_cli::is_cli_provider(&p) || p == "ollama" || p == "llama-server"
}

/// Whether the Model field is a picker rather than free text: a cli that
/// actually has a model-listing command of its own, or ollama. A cli with
/// no listing command has nothing real to offer a picker, so its Model
/// field stays plain text instead of showing an invented list.
fn model_is_select(provider: &str) -> bool {
  let provider = provider.trim().to_lowercase();
  crate::llm_cli::has_model_listing(&provider) || provider == "ollama"
}

/// A name no agent of the list uses yet ("new agent", "new agent 2"...).
fn unique_name(agents: &[AgentSettings], wanted: &str) -> String {
  let mut name = wanted.to_string();
  let mut suffix = 2;
  while agents.iter().any(|a| a.name == name) {
    name = format!("{} {}", wanted, suffix);
    suffix += 1;
  }
  name
}

/// The agent a brand new one is built from when the list is empty.
fn default_agent() -> AgentSettings {
  let tts = "supertonic3".to_string();
  let language = languages_for(&tts)
    .first()
    .cloned()
    .unwrap_or_else(|| "en".to_string());
  let voice = crate::tts::get_voices_for(&tts, &language)
    .first()
    .cloned()
    .unwrap_or_default();
  AgentSettings {
    name: "new agent".to_string(),
    language,
    tts,
    voice,
    provider: "ollama".to_string(),
    baseurl: "http://127.0.0.1:11434".to_string(),
    model: "llama3.2:3b".to_string(),
    api_key: String::new(),
    memory_model: String::new(),
    memory_save: false,
    memory_remember: false,
    memory_recall_max: crate::config::DEFAULT_MEMORY_RECALL_MAX,
    system_prompt: "You are a helpful assistant.".to_string(),
    ptt: true,
    whisper_model_path: "~/.whisper-models/ggml-tiny.bin".to_string(),
    sound_threshold_peak: 0.12,
    end_silence_ms: 2500,
    voice_speed: 1.1,
    system_prompt_name: None,
    tools: Vec::new(),
  }
}

// Rendering
// ------------------------------------------------------------------

pub(crate) const BG: &str = "\x1b[48;5;234m";
pub(crate) const BG_ROW: &str = "\x1b[48;5;238m";
pub(crate) const FG: &str = "\x1b[97m";
pub(crate) const DIM: &str = "\x1b[90m";
pub(crate) const YELLOW: &str = "\x1b[33m";
pub(crate) const RED: &str = "\x1b[91m";
pub(crate) const GREEN: &str = "\x1b[92m";
pub(crate) const CYAN: &str = "\x1b[96m";
/// Back to the default foreground, keeping the popup's background.
pub(crate) const OFF: &str = "\x1b[39m";

/// Columns of the agent list: heading, narrowest it may get, and the width it
/// wants. The system prompt takes whatever room is left after them.
const COLUMNS: [(&str, usize, usize); 8] = [
  ("NAME", 12, 12),
  ("LANG", 4, 4),
  ("MODE", 4, 4),
  ("TTS", 6, 11),
  ("VOICE", 5, 8),
  ("SPD", 4, 4),
  ("PROVIDER", 8, 17),
  ("MODEL", 7, 14),
];

/// Narrowest system prompt column worth showing.
const PROMPT_MIN: usize = 10;

/// Draw the popup of the running session over a dimmed copy of the
/// conversation, or nothing when it is closed.
pub fn render<W: Write>(out: &mut W, buffer: &[String]) {
  let Some(state) = crate::state::GLOBAL_STATE.get() else {
    return;
  };
  let ui = state.settings_ui.lock().unwrap().clone();
  let active_name = state.agent_name.lock().unwrap().clone();
  draw(out, &ui, buffer, &active_name);
}

/// Draw one popup. Split out of `render` so it can be exercised on a
/// `SettingsUi` of its own, without a running session. `active_name` is the
/// agent actually running right now (`state.agent_name`), highlighted in the
/// list regardless of where the cursor is - only meaningful for `Screen::List`.
pub fn draw<W: Write>(out: &mut W, ui: &SettingsUi, buffer: &[String], active_name: &str) {
  if !ui.open {
    return;
  }
  let ui = ui.clone();
  let (cols, rows) = terminal::size().unwrap_or((80, 24));
  if cols < 34 || rows < 10 {
    return;
  }
  let width = cols.saturating_sub(4).min(120).max(30);
  let inner = width as usize - 4;

  // the memory screens take at most MEMORY_POPUP_HEIGHT_PCT of the height
  let memory_screen = matches!(
    ui.screen,
    Screen::Memory | Screen::PredicateForm | Screen::ConfirmDeletePredicate | Screen::ConfirmDiscardMemory
  );
  let pct = if memory_screen { MEMORY_POPUP_HEIGHT_PCT } else { 100 };
  let rows_for = popup_rows(rows, pct);
  let (title, lines, footer) = match ui.screen {
    Screen::List => list_lines(&ui, inner, rows, active_name),
    Screen::Form => form_lines(&ui, inner, rows),
    Screen::Memory => memory_lines(&ui, inner, rows_for),
    Screen::PredicateForm => predicate_form_lines(&ui, inner),
    Screen::ConfirmDelete
    | Screen::ConfirmDiscard
    | Screen::ConfirmSaveSelect
    | Screen::ConfirmDeletePredicate
    | Screen::ConfirmDiscardMemory => confirm_lines(&ui, inner),
  };

  draw_frame_pct(out, buffer, &title, lines, footer, pct);
}

/// Draw a popup frame with `title`, body `lines` and a `footer` that is never
/// cut, centred over the dimmed conversation `buffer`. Shared by every popup
/// built like this one (the memory browser reuses it).
pub(crate) fn draw_frame<W: Write>(
  out: &mut W,
  buffer: &[String],
  title: &str,
  lines: Vec<String>,
  footer: Vec<String>,
) {
  draw_frame_pct(out, buffer, title, lines, footer, 100);
}

/// Share of the terminal height the memory popups may take: they list many
/// rows and would otherwise cover the whole screen.
pub(crate) const MEMORY_POPUP_HEIGHT_PCT: u16 = 60;

/// Rows a popup drawn with `draw_frame_pct(.., height_pct)` has for its body
/// lines plus footer, so a screen can size its own scrolling to the frame.
pub(crate) fn popup_rows(rows: u16, height_pct: u16) -> u16 {
  (rows as u32 * height_pct as u32 / 100).max(10) as u16
}

/// `draw_frame` limited to `height_pct` of the terminal height.
pub(crate) fn draw_frame_pct<W: Write>(
  out: &mut W,
  buffer: &[String],
  title: &str,
  lines: Vec<String>,
  footer: Vec<String>,
  height_pct: u16,
) {
  let (cols, rows) = terminal::size().unwrap_or((80, 24));
  if cols < 34 || rows < 10 {
    return;
  }
  let width = cols.saturating_sub(4).min(120).max(30);
  let inner = width as usize - 4;
  // the bottom bar keeps the last row; the footer (buttons, shortcuts) is
  // never the part that gets cut when the terminal is short
  let room = (popup_rows(rows, height_pct).saturating_sub(1) as usize).saturating_sub(2);
  let footer_len = footer.len().min(room);
  let lines: Vec<String> = lines.into_iter().take(room - footer_len).collect();
  let height = (lines.len() + footer_len + 2) as u16;
  let x = (cols - width) / 2;
  let y = (rows.saturating_sub(1)).saturating_sub(height) / 2;

  // the conversation stays visible behind the popup, dimmed
  execute!(out, Clear(ClearType::All), MoveTo(0, 0)).unwrap();
  let visible = rows.saturating_sub(1) as usize;
  let view_start = buffer.len().saturating_sub(visible);
  for (i, line) in buffer.iter().enumerate().skip(view_start).take(visible) {
    execute!(
      out,
      MoveTo(0, (i - view_start) as u16),
      Clear(ClearType::CurrentLine),
      Print(format!("{}{}\x1b[0m", DIM, strip_ansi(line)))
    )
    .unwrap();
  }

  let title_bar = pad(
    &format!("{}\x1b[1m {} \x1b[22m{}", FG, title, OFF),
    width as usize - 2,
    '─',
  );
  execute!(
    out,
    MoveTo(x, y),
    Print(format!("{}{}┌{}┐\x1b[0m", BG, FG, title_bar))
  )
  .unwrap();

  let body: Vec<String> = lines
    .into_iter()
    .chain(footer.into_iter().take(footer_len))
    .collect();
  for (i, line) in body.iter().enumerate() {
    execute!(
      out,
      MoveTo(x, y + 1 + i as u16),
      Print(format!(
        "{}{}│{} {} {}{}│\x1b[0m",
        BG,
        FG,
        OFF,
        pad(line, inner, ' '),
        FG,
        BG
      ))
    )
    .unwrap();
  }
  execute!(
    out,
    MoveTo(x, y + height - 1),
    Print(format!(
      "{}{}└{}┘\x1b[0m",
      BG,
      FG,
      "─".repeat(width as usize - 2)
    ))
  )
  .unwrap();
  out.flush().unwrap();
}

fn list_lines(
  ui: &SettingsUi,
  inner: usize,
  rows: u16,
  active_name: &str,
) -> (String, Vec<String>, Vec<String>) {
  let (widths, prompt_width) = column_widths(inner);
  let mut header = String::new();
  for (i, (name, _, _)) in COLUMNS.iter().enumerate() {
    if let Some(w) = widths.get(i) {
      header.push_str(&format!("{:<width$} ", cut(name, *w), width = *w));
    }
  }
  if let Some(width) = prompt_width {
    header.push_str(&cut("PROMPT", width));
  }

  // Room for the agent rows. `draw` gives the body `rows - 3` lines (the
  // bottom bar and the two borders are its own), and out of those the footer
  // takes its separator, shortcuts, a blank line, the buttons and any
  // notice, while the list itself spends one line on the header, one under
  // it, one on the scroll hint, a blank line, one on the edited-agents
  // summary and one above the footer. Reserving the hint and summary lines
  // whether or not they are used keeps the count from depending on its own
  // outcome.
  let footer_len = 4 + usize::from(ui.notice.is_some());
  let room = (rows as usize).saturating_sub(9 + footer_len).max(1);
  let scroll = scroll_for(ui.cursor.min(ui.agents.len()), ui.agents.len(), room);

  let mut lines = vec![format!("{}{}{}", DIM, header, OFF), String::new()];
  let mut edited_count = 0;
  for (i, agent) in ui.agents.iter().enumerate() {
    let status = agent_status(i, agent, &ui.saved);
    if status.is_some() {
      edited_count += 1;
    }
    if i < scroll || i >= scroll + room {
      continue;
    }
    lines.push(agent_row(
      agent,
      &widths,
      prompt_width,
      i == ui.cursor,
      agent.name == active_name,
      status,
      inner,
    ));
  }
  if ui.agents.len() > room {
    // which slice of the list is on screen, so a long list can be walked
    // without losing track of where in it the cursor is
    lines.push(format!(
      "{}  showing {}-{} of {} - ↑/↓ to scroll{}",
      DIM,
      scroll + 1,
      (scroll + room).min(ui.agents.len()),
      ui.agents.len(),
      OFF
    ));
  }
  if edited_count > 0 {
    lines.push(String::new());
    lines.push(format!(
      "{}{} agent{} edited. Press Save to apply the changes.{}",
      RED,
      edited_count,
      if edited_count == 1 { "" } else { "s" },
      OFF
    ));
  }
  lines.push(String::new());

  let mut footer = vec![
    format!("{}{}{}", DIM, "─".repeat(inner), OFF),
    format!(
      "{}n{} new agent   {}e{} edit agent   {}ENTER{} select   {}d{} delete agent   {}m{} memory   {}↑/↓{} move",
      YELLOW, DIM, YELLOW, DIM, YELLOW, DIM, YELLOW, DIM, YELLOW, DIM, FG, DIM
    ),
    String::new(),
    format!(
      "  {}   {}",
      button("Save", ui.on_save()),
      button("Cancel", ui.on_cancel())
    ),
  ];
  if let Some(notice) = &ui.notice {
    footer.push(format!(
      "{}{}{}",
      if ui.notice_is_error { RED } else { GREEN },
      cut(notice, inner),
      OFF
    ));
  }
  (
    format!("Settings - {} agents", ui.agents.len()),
    lines,
    footer,
  )
}

fn agent_row(
  agent: &AgentSettings,
  widths: &[usize],
  prompt_width: Option<usize>,
  selected: bool,
  active: bool,
  status: Option<&'static str>,
  inner: usize,
) -> String {
  let cells = [
    agent.name.clone(),
    agent.language.clone(),
    if agent.ptt { "PTT" } else { "LIVE" }.to_string(),
    agent.tts.clone(),
    agent.voice.clone(),
    format!("{:.1}x", agent.voice_speed),
    agent.provider.clone(),
    agent.model.clone(),
  ];
  let mut row = String::new();
  let name_color = if active { GREEN } else { YELLOW };
  for (i, cell) in cells.iter().enumerate() {
    let Some(w) = widths.get(i) else { break };
    let text = cut(cell, *w);
    if i == 0 {
      row.push_str(&format!("{}{:<width$}{} ", name_color, text, OFF, width = *w));
    } else {
      row.push_str(&format!("{:<width$} ", text, width = *w));
    }
  }
  if let Some(width) = prompt_width {
    // a status tag (not saved yet) eats into the prompt's own room rather
    // than a column of its own - there is none to spare
    let tag = status.map(|s| format!(" [{}]", s));
    let tag_len = tag.as_ref().map(|t| t.chars().count()).unwrap_or(0);
    let prompt_width = width.saturating_sub(tag_len);
    let prompt = agent.system_prompt.replace('\n', " ");
    row.push_str(&format!("{}{}{}", DIM, cut(&prompt, prompt_width), OFF));
    if let Some(tag) = tag {
      row.push_str(&format!("{}{}{}", RED, tag, OFF));
    }
  }
  if selected {
    format!("{}{}{}{}", BG_ROW, pad(&row, inner, ' '), BG, OFF)
  } else {
    row
  }
}

/// How wide each column of the list gets in `inner` characters: the widths
/// they want, shrunk towards their minimum to make room for the system
/// prompt, and columns dropped from the right only when even that is not
/// enough. The second value is the room left for the prompt.
fn column_widths(inner: usize) -> (Vec<usize>, Option<usize>) {
  let mut widths: Vec<usize> = COLUMNS.iter().map(|(_, _, wanted)| *wanted).collect();
  // one space follows every column
  let total = |widths: &Vec<usize>| widths.iter().sum::<usize>() + widths.len();

  while total(&widths) + PROMPT_MIN > inner {
    // give back a character of the widest column that can still spare one
    let widest = widths
      .iter()
      .enumerate()
      .filter(|(i, w)| **w > COLUMNS[*i].1)
      .max_by_key(|(_, w)| **w)
      .map(|(i, _)| i);
    match widest {
      Some(i) => widths[i] -= 1,
      None => break,
    }
  }
  while total(&widths) > inner && widths.len() > 1 {
    widths.pop();
  }
  let left = inner.saturating_sub(total(&widths));
  (widths, (left >= PROMPT_MIN).then_some(left))
}

fn form_lines(ui: &SettingsUi, inner: usize, rows: u16) -> (String, Vec<String>, Vec<String>) {
  let form = &ui.form;
  let label_width = FORM_LABEL_WIDTH;
  let value_width = field_value_width(inner);
  let mut lines: Vec<String> = Vec::new();
  // where each field starts, so the focused one can be scrolled into view
  let mut anchors: Vec<usize> = Vec::new();
  let fields = form.fields();
  let provider = form.draft.provider.trim().to_lowercase();
  let model_options: &[String] = if crate::llm_cli::is_cli_provider(&provider) {
    &form.cli_models
  } else if provider == "ollama" {
    &form.ollama_models
  } else {
    &[]
  };

  for (i, field) in fields.iter().enumerate() {
    let focused = form.cursor == i;
    anchors.push(lines.len());
    let label = format!(
      "{}{:<width$}{}",
      if focused { FG } else { DIM },
      cut(field.label(), label_width),
      OFF,
      width = label_width
    );
    if *field == Field::SystemPrompt {
      lines.push(format!("{} {}", label, prompt_summary(&form.draft)));
      let caret = if focused { form.caret } else { 0 };
      for line in prompt_box(&form.draft.system_prompt, caret, focused, value_width) {
        lines.push(format!("{:<width$} {}", "", line, width = label_width));
      }
    } else if *field == Field::Tools {
      let caret = if focused { form.caret } else { 0 };
      lines.push(format!(
        "{} {}",
        label,
        text_box(&form.tools_text, caret, focused, value_width)
      ));
      if focused {
        // its own hint and the suggestion list, instead of the generic hint
        for line in tools_suggestion_lines(form, value_width) {
          lines.push(format!("{:<width$} {}", "", line, width = label_width));
        }
      }
    } else {
      lines.push(format!(
        "{} {}",
        label,
        field_value(
          &form.draft,
          *field,
          focused,
          form.caret,
          value_width,
          model_options,
          if crate::llm_cli::has_model_listing(&provider) {
            !form.cli_models.is_empty()
          } else {
            provider == "ollama" && form.ollama_fetched_once
          },
          form.provider_reachable,
        )
      ));
    }
    if focused && *field != Field::Tools {
      let (hint, hint_color) = model_field_hint(field, &provider, form)
        .unwrap_or_else(|| (field.hint().to_string(), CYAN));
      lines.push(format!(
        "{:<width$} {}{}{}",
        "",
        hint_color,
        cut(&hint, value_width),
        OFF,
        width = label_width
      ));
    }
  }
  anchors.push(lines.len());

  // keep the focused field (and its hint) on screen
  let reserved = 7;
  let room = (rows.saturating_sub(1) as usize)
    .saturating_sub(reserved)
    .max(3);
  let anchor = anchors
    .get(form.cursor.min(fields.len()))
    .copied()
    .unwrap_or(0);
  let end = anchors
    .get(form.cursor + 1)
    .copied()
    .unwrap_or(lines.len())
    .min(lines.len());
  let mut start = 0usize;
  if end > room {
    start = end - room;
  }
  if start > anchor {
    start = anchor;
  }
  let visible: Vec<String> = lines.into_iter().skip(start).take(room).collect();

  let footer = vec![
    format!("{}{}{}", DIM, "─".repeat(inner), OFF),
    format!(
      "{}↑/↓{} field   {}←/→{} change   {}TAB{} next   {}ESC{} close",
      FG, DIM, FG, DIM, FG, DIM, FG, DIM
    ),
  ];

  let title = match form.editing {
    Some(_) => format!("Edit agent - {}", cut(&form.draft.name, 24)),
    None => "New agent".to_string(),
  };
  (title, visible, footer)
}

/// What hangs under the focused Tools field: a hint line (red when an entry
/// names no known tool), then the tools that match the entry at the caret,
/// the highlighted one marked, scrolled so it stays in view.
fn tools_suggestion_lines(form: &Form, width: usize) -> Vec<String> {
  // known: what the file accepts; offered: what the list suggests
  let names = form.tool_names();
  let suggestions = tool_suggestions(&form.tools_text, form.caret, &form.offered_tool_names());
  let (start, end) = tools_token_at(&form.tools_text, form.caret);
  let typing: String = form.tools_text.chars().skip(start).take(end - start).collect();
  let mut lines: Vec<String> = Vec::new();

  // a finished entry nobody offers is a typo the save would reject
  let unknown = parse_tools_text(&form.tools_text).into_iter().find(|entry| {
    !entry.eq_ignore_ascii_case(&typing) && !names.iter().any(|n| n.eq_ignore_ascii_case(entry))
  });
  let provider = form.draft.provider.trim().to_lowercase();
  lines.push(match unknown {
    Some(entry) => format!(
      "{}{}{}",
      RED,
      cut(&format!("✗ '{}' is not a tool vtmate knows - pick one from the list", entry), width),
      OFF
    ),
    // anthropic-api / google-api answer without tools for now: say so here
    // rather than letting the list be filled in for nothing
    None if !provider.is_empty() && !crate::llm::supports_tool_calling(&provider) => format!(
      "{}{}{}",
      RED,
      cut(&format!("✗ '{}' cannot carry tool calls yet - these tools would be ignored", provider), width),
      OFF
    ),
    None => format!("{}{}{}", CYAN, cut(Field::Tools.hint(), width), OFF),
  });

  if suggestions.is_empty() {
    let text = if typing.is_empty() {
      "every available tool is already listed".to_string()
    } else {
      format!("no tool matches '{}'", typing)
    };
    lines.push(format!("{}  {}{}", DIM, cut(&text, width.saturating_sub(2)), OFF));
    return lines;
  }

  let pick = form.tools_pick.filter(|p| *p < suggestions.len());
  let first = pick
    .map_or(0, |p| p.saturating_sub(TOOL_ROWS - 1))
    .min(suggestions.len().saturating_sub(TOOL_ROWS));
  let name_width = suggestions
    .iter()
    .map(|n| n.chars().count())
    .max()
    .unwrap_or(0);
  for (i, name) in suggestions.iter().enumerate().skip(first).take(TOOL_ROWS) {
    let description = form
      .tools_available
      .iter()
      .find(|(n, _)| n == name)
      .map(|(_, d)| d.as_str())
      .unwrap_or("");
    let picked = pick == Some(i);
    let row = format!(
      "{} {:<name_width$}  {}",
      if picked { "▸" } else { " " },
      name,
      description,
      name_width = name_width
    );
    lines.push(format!(
      "{}{}{}",
      if picked { FG } else { DIM },
      cut(&row, width),
      OFF
    ));
  }
  let shown_up_to = first + TOOL_ROWS;
  if suggestions.len() > shown_up_to {
    lines.push(format!(
      "{}  … {} more{}",
      DIM,
      suggestions.len() - shown_up_to,
      OFF
    ));
  }
  lines
}

/// Replaces the Provider/Model fields' static hint with something more
/// useful once a cli provider is picked: whether its binary was found on
/// PATH (red, with why, when it was not), and - for Model - what is
/// actually going on fetching its list (still loading, or what the cli/
/// ollama said went wrong). Returns the hint text and the color to show it
/// in; `None` leaves the field's normal static hint in place.
fn model_field_hint(field: &Field, provider: &str, form: &Form) -> Option<(String, &'static str)> {
  if *field == Field::BaseUrl && provider == "openai-compatible-api" {
    return Some((
      "an openai compatible endpoint, set the base url to use it".to_string(),
      CYAN,
    ));
  }
  if *field == Field::Provider {
    if crate::llm_cli::is_cli_provider(provider) {
      let bin = crate::llm_cli::binary_for(provider).unwrap_or(provider);
      return Some(match form.provider_reachable {
        Some(false) => (
          format!(
            "✗ '{}' was not found on PATH - install it (and log it in), then come back to this provider",
            bin
          ),
          RED,
        ),
        Some(true) => (
          format!("←/→ where the answers come from; runs the '{}' cli, found on PATH", bin),
          CYAN,
        ),
        None => (format!("checking whether '{}' is on PATH…", bin), CYAN),
      });
    }
    if provider == "ollama" || provider == "llama-server" {
      return Some(match form.provider_reachable {
        Some(false) => (
          format!(
            "✗ nothing answered at {} - make sure {} is running there",
            form.draft.baseurl, provider
          ),
          RED,
        ),
        Some(true) => (
          format!("←/→ where the answers come from; {} answered at {}", provider, form.draft.baseurl),
          CYAN,
        ),
        None => (format!("checking whether {} is reachable…", form.draft.baseurl), CYAN),
      });
    }
    return None;
  }
  if *field == Field::WhisperModel {
    let found = crate::config::whisper_models_available();
    if found.is_empty() {
      return None;
    }
    return Some((
      format!(
        "←/→ cycles the {} model(s) found in ~/.whisper-models, or type any path",
        found.len()
      ),
      CYAN,
    ));
  }
  if *field != Field::Model {
    return None;
  }
  if crate::llm_cli::is_cli_provider(provider) {
    if let Some(e) = &form.cli_models_error {
      return Some((format!("{} models: {}", provider, e), RED));
    }
    if !crate::llm_cli::has_model_listing(provider) {
      let bin = crate::llm_cli::binary_for(provider).unwrap_or(provider);
      return Some((
        format!(
          "'{}' has no command to list its models - ←/→ cycles a few known ones, or type any model id",
          bin
        ),
        CYAN,
      ));
    }
    if form.cli_models.is_empty() {
      return Some((format!("fetching models from {}…", provider), CYAN));
    }
  } else if provider == "ollama" {
    if let Some(e) = &form.ollama_models_error {
      return Some((format!("ollama models: {}", e), RED));
    }
    if !form.ollama_fetched_once {
      return Some(("fetching models from ollama…".to_string(), CYAN));
    }
  }
  None
}

/// The rendered value of one field: a box for text, `◂ value ▸` for a select,
/// a bar for a slider.
fn field_value(
  agent: &AgentSettings,
  field: Field,
  focused: bool,
  caret: usize,
  width: usize,
  model_options: &[String],
  model_options_authoritative: bool,
  provider_reachable: Option<bool>,
) -> String {
  let is_model_select = field == Field::Model && model_is_select(&agent.provider);
  if field.is_slider() {
    let (position, text) = match field {
      Field::VoiceSpeed => (
        ((agent.voice_speed - 0.6) / 1.2).clamp(0.0, 1.0),
        format!("{:.1}x", agent.voice_speed),
      ),
      Field::Threshold => (
        agent.sound_threshold_peak.clamp(0.0, 1.0),
        format!("{:.2}", agent.sound_threshold_peak),
      ),
      _ => (
        (agent.end_silence_ms as f32 / 10_000.0).clamp(0.0, 1.0),
        format!(
          "{}s",
          format!("{:.2}", agent.end_silence_ms as f32 / 1000.0)
            .trim_end_matches('0')
            .trim_end_matches('.')
        ),
      ),
    };
    return slider(position, &text, focused, width);
  }
  if field.is_select() || is_model_select {
    let (value, options, at) = match field {
      Field::Tts => {
        let options: Vec<String> = TTS_ENGINES.iter().map(|s| s.to_string()).collect();
        let at = options.iter().position(|o| *o == agent.tts);
        (agent.tts.clone(), options, at)
      }
      Field::Language => {
        let options = languages_for(&agent.tts);
        let at = options.iter().position(|o| *o == agent.language);
        (agent.language.clone(), options, at)
      }
      Field::Voice => {
        let options = crate::tts::get_voices_for(&agent.tts, &agent.language);
        let at = options.iter().position(|o| *o == agent.voice);
        (agent.voice.clone(), options, at)
      }
      Field::Provider => {
        let options = providers();
        let at = options.iter().position(|o| *o == agent.provider);
        (agent.provider.clone(), options, at)
      }
      Field::Model => {
        let options = model_options.to_vec();
        let at = options.iter().position(|o| *o == agent.model);
        (agent.model.clone(), options, at)
      }
      Field::MemorySave | Field::MemoryRemember => {
        let on = if field == Field::MemorySave {
          agent.memory_save
        } else {
          agent.memory_remember
        };
        let options = vec!["OFF".to_string(), "ON".to_string()];
        let value = if on { "ON" } else { "OFF" }.to_string();
        (value, options, Some(on as usize))
      }
      Field::MemoryRecall => {
        let options: Vec<String> = (0..=crate::config::MEMORY_RECALL_MAX_LIMIT)
          .map(|n| n.to_string())
          .collect();
        let value = agent.memory_recall_max.to_string();
        let at = options.iter().position(|o| *o == value);
        (value, options, at)
      }
      _ => {
        let options = vec!["OFF".to_string(), "ON".to_string()];
        let value = if agent.ptt { "ON" } else { "OFF" }.to_string();
        let at = Some(agent.ptt as usize);
        (value, options, at)
      }
    };
    let counter = match at {
      Some(i) => format!("{}/{}", i + 1, options.len()),
      None => format!("?/{}", options.len()),
    };
    let arrows = if focused { FG } else { DIM };
    // a reachable provider gets a tick after its name; not found is red
    // (see the color below) rather than decorated, the hint line says why
    let is_reachability_field = field == Field::Provider && has_reachability_check(&agent.provider);
    // a narrow tick, not the ✓ emoji: that one renders as 2 terminal
    // columns wide while counting as 1 char, which threw the padding math
    // below off by a column and pushed the popup's right border out of line
    let display_value = if is_reachability_field && provider_reachable == Some(true) {
      format!("{} ✓", value)
    } else {
      value.clone()
    };
    // padded, so the ▸ and the counter do not jump as the value changes
    let body_width = width.saturating_sub(counter.chars().count() + 6);
    let body = pad(&cut(&display_value, body_width), body_width, ' ');
    // a model picked while a cli or ollama no longer offers it (an ollama
    // pull removed, a subscription's catalog changed) is flagged in red
    // rather than silently shown as if it were still a live choice; a cli
    // provider not found on PATH gets the same treatment
    let missing =
      field == Field::Model && model_options_authoritative && at.is_none() && !value.trim().is_empty();
    let not_found = is_reachability_field && provider_reachable == Some(false);
    let value_color = if missing || not_found {
      RED
    } else if focused {
      FG
    } else {
      OFF
    };
    // Small triangles, not U+25C0/U+25B6: those are the bases of the colour
    // arrow emoji and a renderer may promote them to two-column glyphs.
    return format!(
      "{}◂{} {}{}{} {}▸{} {}{}{}",
      arrows, OFF, value_color, body, OFF, arrows, OFF, DIM, counter, OFF
    );
  }
  let text = field_text(agent, field);
  let shown = if field == Field::ApiKey && !text.is_empty() && !focused {
    "•".repeat(text.chars().count().min(24))
  } else {
    text
  };
  text_box(&shown, if focused { caret } else { 0 }, focused, width)
}

/// A one line text input, scrolled so the caret is always visible.
pub(crate) fn text_box(text: &str, caret: usize, focused: bool, width: usize) -> String {
  let room = width.saturating_sub(2).max(4);
  let chars: Vec<char> = text.chars().collect();
  let caret = caret.min(chars.len());
  let start = caret.saturating_sub(room.saturating_sub(1));
  let slice: String = chars.iter().skip(start).take(room).collect();
  let body = if focused {
    let at = caret - start;
    let mut shown = String::new();
    for (i, c) in slice.chars().enumerate() {
      if i == at {
        shown.push_str(&format!("\x1b[7m{}\x1b[27m", c));
      } else {
        shown.push(c);
      }
    }
    if at >= slice.chars().count() {
      shown.push_str("\x1b[7m \x1b[27m");
    }
    shown
  } else {
    slice
  };
  format!(
    "{}[{}{}{}]{}",
    if focused { FG } else { DIM },
    OFF,
    pad(&body, room, ' '),
    if focused { FG } else { DIM },
    OFF
  )
}

/// How many of `chars` (from wherever the previous row left off) fit in the
/// next row of at most `room` characters, and how many more past that to
/// skip before the row after starts.
///
/// A `\n` always ends the row right there, whether it was just typed with
/// Enter or loaded from the agents file. A single word too long for a
/// whole row is still hard-split, and a break's own space is dropped
/// rather than carried onto either row.
fn wrap_prompt_row(chars: &[char], room: usize) -> (usize, usize) {
  if let Some(at) = chars.iter().take(room + 1).position(|c| *c == '\n') {
    return (at, 1);
  }
  if chars.len() <= room {
    return (chars.len(), 0);
  }
  match chars[..room].iter().rposition(|c| *c == ' ') {
    Some(space_at) => (space_at, 1),
    None if chars.get(room) == Some(&' ') => (room, 1),
    None => (room, 0),
  }
}

/// Every row of `text` as `prompt_box` renders it - one entry per visual
/// row, in order, as the char offset (into `text`) it starts at and how
/// many characters it holds.
fn wrapped_prompt_rows(text: &str, room: usize) -> Vec<(usize, usize)> {
  let chars: Vec<char> = text.chars().collect();
  let mut rows = Vec::new();
  let mut at = 0usize;
  loop {
    let (take, skip) = wrap_prompt_row(&chars[at..], room);
    rows.push((at, take));
    at += take + skip;
    if at >= chars.len() {
      break;
    }
  }
  if let Some(&(last_start, last_take)) = rows.last() {
    let boundary = last_start + last_take;
    // A trailing `\n` leaves a blank row after it; an ordinary trailing
    // space, dropped at a break same as anywhere else, does not.
    if chars.get(boundary) == Some(&'\n') {
      rows.push((chars.len(), 0));
    }
  }
  rows
}

/// Move the caret to the equivalent column on the visual row above/below,
/// the row `prompt_box` actually renders - which a word-wrapped line splits
/// into several, unlike the `\n`-delimited lines `text_field`'s generic
/// vertical movement works from. `None` at the box's first (going up) or
/// last (going down) row, so the caller can fall back to leaving the field.
fn move_prompt_caret_row(text: &str, caret: usize, room: usize, down: bool) -> Option<usize> {
  let rows = wrapped_prompt_rows(text, room);
  let row_idx = rows.iter().rposition(|&(start, _)| caret >= start)?;
  let (row_start, _) = rows[row_idx];
  let column = caret - row_start;
  if down {
    let &(next_start, next_len) = rows.get(row_idx + 1)?;
    Some(next_start + column.min(next_len))
  } else {
    if row_idx == 0 {
      return None;
    }
    let (prev_start, prev_len) = rows[row_idx - 1];
    Some(prev_start + column.min(prev_len))
  }
}

/// Label column width every form row's field name is cut/padded to.
// wide enough for "Memory (remember)", the longest label
const FORM_LABEL_WIDTH: usize = 17;

/// Room left for a field's value once `FORM_LABEL_WIDTH` and the space after
/// it are taken from `inner` (the popup's full interior width).
fn field_value_width(inner: usize) -> usize {
  inner.saturating_sub(FORM_LABEL_WIDTH + 1).max(10)
}

/// The System Prompt box's current wrap width - the same chain `draw` and
/// `form_lines` use to size it from the live terminal, so caret movement
/// wraps exactly where the box renders.
fn system_prompt_room() -> usize {
  let (cols, _rows) = terminal::size().unwrap_or((80, 24));
  let width = cols.saturating_sub(4).min(120).max(30);
  let inner = width as usize - 4;
  field_value_width(inner).saturating_sub(2).max(8)
}

/// The prompt as an editable block, wrapped to the width of the box so no
/// part of a long line is hidden, and scrolled to wherever the caret is.
fn prompt_box(text: &str, caret: usize, focused: bool, width: usize) -> Vec<String> {
  let room = width.saturating_sub(2).max(8);
  let max_rows = 6usize;

  let ranges = wrapped_prompt_rows(text, room);
  let mut caret_row = 0usize;
  let mut caret_matched = false;
  for (i, &(start, take)) in ranges.iter().enumerate() {
    // A caret between this row and the next (on a break's own space, or a
    // demoted `\n`) shows at this row's end, since neither is displayed;
    // the last row also owns its own exact end, having no next row to
    // otherwise claim it.
    let upper = match ranges.get(i + 1) {
      Some(&(next_start, _)) => next_start,
      None => start + take + 1,
    };
    if caret >= start && caret < upper {
      caret_row = i;
      caret_matched = true;
    }
  }
  if !caret_matched {
    // Past every row's own range: the caret sits at the very end of the text.
    caret_row = ranges.len().saturating_sub(1);
  }
  let chars: Vec<char> = text.chars().collect();
  let rows: Vec<(usize, String)> = ranges
    .iter()
    .map(|&(start, take)| (start, chars[start..start + take].iter().collect()))
    .collect();

  let first = caret_row
    .saturating_sub(max_rows - 1)
    .min(rows.len().saturating_sub(max_rows.min(rows.len())));
  let mut out = Vec::new();
  for (i, (start, row)) in rows.iter().enumerate().skip(first).take(max_rows) {
    let body = if focused && i == caret_row {
      let at = caret.saturating_sub(*start);
      let mut shown = String::new();
      for (index, c) in row.chars().enumerate() {
        if index == at {
          shown.push_str(&format!("\x1b[7m{}\x1b[27m", c));
        } else {
          shown.push(c);
        }
      }
      if at >= row.chars().count() {
        shown.push_str("\x1b[7m \x1b[27m");
      }
      shown
    } else {
      row.clone()
    };
    out.push(format!(
      "{}│{} {}",
      if focused { FG } else { DIM },
      OFF,
      pad(&body, room, ' ')
    ));
  }
  if rows.len() > first + max_rows {
    out.push(format!(
      "{}│{} {}{} more rows below{}",
      if focused { FG } else { DIM },
      OFF,
      DIM,
      rows.len() - first - max_rows,
      OFF
    ));
  }
  out
}

/// How the prompt will be written to the agents file.
fn prompt_summary(agent: &AgentSettings) -> String {
  let lines = agent.system_prompt.split('\n').count();
  let inline = lines <= crate::config::INLINE_PROMPT_MAX_LINES;
  format!(
    "{}{} line{} - saved {}{}",
    DIM,
    lines,
    if lines == 1 { "" } else { "s" },
    if inline {
      "inline"
    } else {
      "as a [system_prompt] block"
    },
    OFF
  )
}

fn slider(position: f32, text: &str, focused: bool, width: usize) -> String {
  let room = width.saturating_sub(text.chars().count() + 4).clamp(8, 40);
  let filled = ((position * room as f32).round() as usize).min(room.saturating_sub(1));
  let mut bar = String::new();
  for i in 0..room {
    if i == filled {
      bar.push('●');
    } else if i < filled {
      bar.push('━');
    } else {
      bar.push('─');
    }
  }
  format!(
    "{}{}{} {}{}{}",
    if focused { GREEN } else { DIM },
    bar,
    OFF,
    if focused { FG } else { OFF },
    text,
    OFF
  )
}

fn button(text: &str, focused: bool) -> String {
  if focused {
    format!("\x1b[7m{}[ {} ]\x1b[27m{}", FG, text, OFF)
  } else {
    format!("{}[ {} ]{}", DIM, text, OFF)
  }
}

fn confirm_lines(ui: &SettingsUi, inner: usize) -> (String, Vec<String>, Vec<String>) {
  let (title, question, detail) = match ui.screen {
    Screen::ConfirmDelete => {
      let name = ui
        .agents
        .get(ui.cursor)
        .map(|a| a.name.clone())
        .unwrap_or_default();
      (
        "Delete agent".to_string(),
        format!("Delete the agent '{}'?", name),
        "It is removed from the list; the file is only written when you save.".to_string(),
      )
    }
    Screen::ConfirmSaveSelect => {
      let name = ui
        .agents
        .get(ui.cursor)
        .map(|a| a.name.clone())
        .unwrap_or_default();
      (
        "Unsaved changes".to_string(),
        format!("Save all changes and switch to '{}'?", name),
        "Every pending edit in the list is saved, not only this row.".to_string(),
      )
    }
    Screen::ConfirmDeletePredicate => {
      let name = ui
        .memory
        .predicate_at()
        .and_then(|i| ui.memory.settings.predicates.get(i))
        .map(|(c, _)| c.clone())
        .unwrap_or_default();
      (
        "Delete predicate".to_string(),
        format!("Delete the predicate '{}'?", name),
        "Memories already stored with it keep it; it leaves the list and its translations when you save.".to_string(),
      )
    }
    Screen::ConfirmDiscardMemory => (
      "Unsaved changes".to_string(),
      "Throw away the memory settings changes?".to_string(),
      "The settings file keeps what it has now.".to_string(),
    ),
    _ => (
      "Unsaved changes".to_string(),
      "Throw away the changes?".to_string(),
      "The agents file keeps what it has now.".to_string(),
    ),
  };
  let lines = vec![
    String::new(),
    format!("  {}{}{}", YELLOW, cut(&question, inner - 2), OFF),
    String::new(),
    format!("  {}{}{}", DIM, cut(&detail, inner - 2), OFF),
    String::new(),
  ];
  let footer = vec![
    format!("{}{}{}", DIM, "─".repeat(inner), OFF),
    format!(
      "  {}y{} / {}ENTER{} yes      {}n{} / {}ESC{} no",
      YELLOW, DIM, FG, DIM, YELLOW, DIM, FG, DIM
    ),
  ];
  (title, lines, footer)
}

// Text helpers
// ------------------------------------------------------------------

/// `text` cut to `max` visible characters, ending in '...' when it did not fit.
pub fn cut(text: &str, max: usize) -> String {
  let count = text.chars().count();
  if count <= max {
    return text.to_string();
  }
  if max <= 3 {
    return text.chars().take(max).collect();
  }
  let mut out: String = text.chars().take(max - 3).collect();
  out.push_str("...");
  out
}

/// `text` brought to exactly `width` visible characters: cut when it is
/// longer, padded with `fill` when it is shorter. Colour codes are copied
/// through and take no room; the caller ends every row with a full reset, so
/// a code left open by the cut cannot leak into the next one.
pub(crate) fn pad(text: &str, width: usize, fill: char) -> String {
  let mut out = String::with_capacity(text.len());
  let mut visible = 0usize;
  let mut chars = text.chars();
  while let Some(c) = chars.next() {
    if c == '\x1b' {
      out.push(c);
      for next in chars.by_ref() {
        out.push(next);
        if next.is_ascii_alphabetic() {
          break;
        }
      }
      continue;
    }
    if visible == width {
      break;
    }
    out.push(c);
    visible += 1;
  }
  out.extend(std::iter::repeat_n(fill, width.saturating_sub(visible)));
  out
}

/// The conversation lines behind the popup are dimmed as a whole, so their
/// own colours have to go.
pub(crate) fn strip_ansi(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut chars = text.chars();
  while let Some(c) = chars.next() {
    if c == '\x1b' {
      for next in chars.by_ref() {
        if next.is_ascii_alphabetic() {
          break;
        }
      }
    } else {
      out.push(c);
    }
  }
  out
}

/// First row to show so that `cursor` is inside a window of `room` rows.
pub(crate) fn scroll_for(cursor: usize, total: usize, room: usize) -> usize {
  if total <= room || cursor < room {
    return 0;
  }
  (cursor + 1 - room).min(total.saturating_sub(room))
}

#[cfg(test)]
mod prompt_wrap_tests {
  use super::*;

  fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
  }

  fn rows_of(text: &str, room: usize) -> Vec<String> {
    let chars = chars(text);
    let mut rows = Vec::new();
    let mut at = 0;
    loop {
      let (take, skip) = wrap_prompt_row(&chars[at..], room);
      rows.push(chars[at..at + take].iter().collect::<String>());
      at += take + skip;
      if at >= chars.len() {
        break;
      }
    }
    rows
  }

  #[test]
  fn a_word_that_fits_is_never_split() {
    assert_eq!(rows_of("hello world", 5), vec!["hello", "world"]);
  }

  #[test]
  fn the_break_space_is_dropped_not_carried() {
    for row in rows_of("the quick brown fox", 10) {
      assert!(!row.starts_with(' ') && !row.ends_with(' '), "{:?}", row);
    }
    assert_eq!(rows_of("the quick brown fox", 10), vec!["the quick", "brown fox"]);
  }

  #[test]
  fn a_word_longer_than_the_row_is_hard_split() {
    assert_eq!(rows_of("supercalifragilistic", 5), vec!["super", "calif", "ragil", "istic"]);
  }

  #[test]
  fn a_line_that_fits_is_one_row() {
    assert_eq!(rows_of("short", 10), vec!["short"]);
  }

  #[test]
  fn moving_down_lands_on_the_actual_wrapped_row_not_the_next_newline_line() {
    let text = "the quick brown fox\nshort";
    // "the quick brown fox" wraps into two rows at width 10 ("the quick" /
    // "brown fox"); moving down from inside the first must land on its own
    // second row, not skip straight to "short".
    assert_eq!(move_prompt_caret_row(text, 3, 10, true), Some(13));
    assert_eq!(move_prompt_caret_row(text, 13, 10, true), Some(23));
  }

  #[test]
  fn moving_up_mirrors_moving_down() {
    let text = "the quick brown fox\nshort";
    assert_eq!(move_prompt_caret_row(text, 23, 10, false), Some(13));
    assert_eq!(move_prompt_caret_row(text, 13, 10, false), Some(3));
  }

  #[test]
  fn there_is_no_row_past_the_first_or_last() {
    let text = "the quick brown fox\nshort";
    assert_eq!(move_prompt_caret_row(text, 3, 10, false), None);
    assert_eq!(move_prompt_caret_row(text, 23, 10, true), None);
  }

  #[test]
  fn the_column_clamps_to_a_shorter_destination_row() {
    let text = "the quick\nshort";
    assert_eq!(move_prompt_caret_row(text, 8, 10, true), Some(10 + 5));
  }

  fn rendered_rows_of(text: &str, room: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    wrapped_prompt_rows(text, room)
      .into_iter()
      .map(|(start, take)| chars[start..start + take].iter().collect())
      .collect()
  }

  #[test]
  fn a_stored_newline_always_breaks_regardless_of_position() {
    // Position 3 of a 30-wide row is nowhere near its end, but a `\n` -
    // whether just typed with Enter or loaded from the agents file -
    // always breaks the row right where it is.
    let text = "abc\ndef ghi jkl mno";
    assert_eq!(rendered_rows_of(text, 30), vec!["abc", "def ghi jkl mno"]);
  }

  #[test]
  fn a_trailing_newline_still_leaves_a_blank_row() {
    let text = "abcdefghij\n";
    assert_eq!(rendered_rows_of(text, 30), vec!["abcdefghij", ""]);
  }

  #[test]
  fn an_ordinary_trailing_space_does_not_grow_a_spurious_blank_row() {
    // The break's own space is dropped at the end of the text same as
    // anywhere else - unlike a trailing `\n`, it must not leave a row of
    // its own behind.
    let text = "aaaaaaaaaa ";
    assert_eq!(rendered_rows_of(text, 10), vec!["aaaaaaaaaa"]);
  }
}

// Memory settings screen (`m` on the agent list)
// ------------------------------------------------------------------

/// Switch rows above the predicate table: enabled, recall max, scope, pre-check.
/// Rows above the predicate table: scope and pre-check. (Whether an agent
/// remembers, and how many memories it recalls, are on the agent's form.)
const MEMORY_SWITCHES: usize = 2;

/// The memory settings being edited: the `[memory]` switches and the
/// predicate table (canonical wording plus the live agent's language), on a
/// working copy that `save_memory` writes to the settings file and applies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryEdit {
  pub settings: crate::config::MemorySettings,
  /// What the file holds, to know whether anything changed.
  pub saved: crate::config::MemorySettings,
  /// Read from the settings file when the screen opens.
  pub loaded: bool,
  /// Cursor: the switch rows, then one row per predicate, then Save, Back.
  pub cursor: usize,
  /// Language whose wording is shown and edited next to the canonical one:
  /// the live agent's, as a lower-case base code. Empty or "en": none.
  pub lang: String,
  pub form: PredicateForm,
}

/// The new / edit predicate form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PredicateForm {
  /// Index in the predicate list, or `None` for a new one.
  pub editing: Option<usize>,
  pub canonical: String,
  pub inverse: String,
  /// Wording in `MemoryEdit::lang` (shown only when there is such a language).
  pub name: String,
  pub name_inverse: String,
  pub field: usize,
  pub caret: usize,
}

impl MemoryEdit {
  fn rows(&self) -> usize {
    MEMORY_SWITCHES + self.settings.predicates.len()
  }
  fn on_save(&self) -> bool {
    self.cursor == self.rows()
  }
  fn on_back(&self) -> bool {
    self.cursor == self.rows() + 1
  }
  fn predicate_at(&self) -> Option<usize> {
    (self.cursor >= MEMORY_SWITCHES && self.cursor < self.rows()).then(|| self.cursor - MEMORY_SWITCHES)
  }
  fn dirty(&self) -> bool {
    self.settings != self.saved
  }
  fn has_lang(&self) -> bool {
    !self.lang.is_empty() && self.lang != "en"
  }
  /// `(name, inverse)` of `canonical` in `lang`, empty when not translated.
  fn translation(&self, canonical: &str) -> (String, String) {
    self
      .settings
      .translations
      .get(&self.lang)
      .and_then(|t| t.iter().find(|(c, _, _)| c == canonical))
      .map(|(_, n, i)| (n.clone(), i.clone()))
      .unwrap_or_default()
  }
  fn form_fields(&self) -> usize {
    if self.has_lang() { 4 } else { 2 }
  }
}

fn load_memory_edit(state: &AppState, ui: &mut SettingsUi) {
  let path = state.settings_path.lock().unwrap().clone();
  match crate::config::load_memory_settings(&path) {
    Ok(m) => {
      ui.memory = MemoryEdit {
        saved: m.clone(),
        settings: m,
        loaded: true,
        cursor: 0,
        lang: crate::memory::lang_key(&state.language.lock().unwrap()),
        form: PredicateForm::default(),
      };
    }
    Err(e) => {
      ui.set_error(format!("cannot read the memory settings: {e}"));
      ui.screen = Screen::List;
    }
  }
}

fn memory_key(ui: &mut SettingsUi, k: &KeyEvent, commit: &mut bool) {
  let last = ui.memory.rows() + 1; // switches, predicates, Save, Back
  match k.code {
    KeyCode::Esc => back_from_memory(ui),
    KeyCode::Up => {
      ui.notice = None;
      ui.memory.cursor = if ui.memory.cursor == 0 { last } else { ui.memory.cursor - 1 };
    }
    KeyCode::Down => {
      ui.notice = None;
      ui.memory.cursor = if ui.memory.cursor >= last { 0 } else { ui.memory.cursor + 1 };
    }
    KeyCode::Tab => {
      ui.memory.cursor = if ui.memory.on_save() {
        last
      } else if ui.memory.on_back() {
        0
      } else {
        ui.memory.rows()
      };
    }
    KeyCode::Left | KeyCode::Right => {
      let forward = k.code == KeyCode::Right;
      if ui.memory.on_save() {
        if forward {
          ui.memory.cursor += 1;
        }
      } else if ui.memory.on_back() {
        if !forward {
          ui.memory.cursor -= 1;
        }
      } else if ui.memory.predicate_at().is_none() {
        step_memory_switch(ui, forward);
      }
    }
    KeyCode::Enter => {
      if ui.memory.on_save() {
        *commit = true;
      } else if ui.memory.on_back() {
        back_from_memory(ui);
      } else if ui.memory.predicate_at().is_some() {
        edit_predicate(ui);
      } else {
        step_memory_switch(ui, true);
      }
    }
    KeyCode::Char('s') | KeyCode::Char('S') if k.modifiers.contains(KeyModifiers::CONTROL) => {
      *commit = true;
    }
    KeyCode::Char(_) if k.modifiers.contains(KeyModifiers::CONTROL) => {}
    KeyCode::Char('n') | KeyCode::Char('N') => {
      ui.memory.form = PredicateForm::default();
      ui.notice = None;
      ui.screen = Screen::PredicateForm;
    }
    KeyCode::Char('e') | KeyCode::Char('E') => edit_predicate(ui),
    KeyCode::Char('d') | KeyCode::Char('D') => {
      if ui.memory.predicate_at().is_some() {
        if ui.memory.settings.predicates.len() == 1 {
          ui.set_error("the last predicate cannot be deleted");
        } else {
          ui.screen = Screen::ConfirmDeletePredicate;
        }
      }
    }
    _ => {}
  }
}

fn back_from_memory(ui: &mut SettingsUi) {
  if ui.memory.dirty() {
    ui.screen = Screen::ConfirmDiscardMemory;
  } else {
    ui.notice = None;
    ui.screen = Screen::List;
  }
}

fn step_memory_switch(ui: &mut SettingsUi, forward: bool) {
  use crate::config::MemoryScope;
  let cursor = ui.memory.cursor;
  let m = &mut ui.memory.settings;
  let _ = forward; // both rows are two-way switches
  match cursor {
    0 => {
      m.scope = match m.scope {
        MemoryScope::Global => MemoryScope::Agent,
        MemoryScope::Agent => MemoryScope::Global,
      }
    }
    1 => m.precheck = !m.precheck,
    _ => {}
  }
}

fn edit_predicate(ui: &mut SettingsUi) {
  let Some(i) = ui.memory.predicate_at() else {
    return;
  };
  let (canonical, inverse) = ui.memory.settings.predicates[i].clone();
  let (name, name_inverse) = ui.memory.translation(&canonical);
  ui.memory.form = PredicateForm {
    editing: Some(i),
    caret: canonical.chars().count(),
    canonical,
    inverse,
    name,
    name_inverse,
    field: 0,
  };
  ui.notice = None;
  ui.screen = Screen::PredicateForm;
}

fn predicate_form_key(ui: &mut SettingsUi, k: &KeyEvent) {
  match k.code {
    KeyCode::Esc => {
      ui.screen = Screen::Memory;
      return;
    }
    KeyCode::Enter => {
      apply_predicate_form(ui);
      return;
    }
    _ => {}
  }
  let fields = ui.memory.form_fields();
  let f = &mut ui.memory.form;
  match k.code {
    KeyCode::Up | KeyCode::BackTab => {
      f.field = (f.field + fields - 1) % fields;
      f.caret = predicate_field(f, f.field).chars().count();
    }
    KeyCode::Down | KeyCode::Tab => {
      f.field = (f.field + 1) % fields;
      f.caret = predicate_field(f, f.field).chars().count();
    }
    KeyCode::Left => f.caret = f.caret.saturating_sub(1),
    KeyCode::Right => {
      let len = predicate_field(f, f.field).chars().count();
      f.caret = (f.caret + 1).min(len);
    }
    KeyCode::Home => f.caret = 0,
    KeyCode::End => f.caret = predicate_field(f, f.field).chars().count(),
    KeyCode::Backspace => {
      if f.caret > 0 {
        let caret = f.caret - 1;
        let field = f.field;
        let text = predicate_field_mut(f, field);
        let mut chars: Vec<char> = text.chars().collect();
        chars.remove(caret);
        *text = chars.into_iter().collect();
        f.caret = caret;
      }
    }
    KeyCode::Delete => {
      let caret = f.caret;
      let field = f.field;
      let text = predicate_field_mut(f, field);
      let mut chars: Vec<char> = text.chars().collect();
      if caret < chars.len() {
        chars.remove(caret);
        *text = chars.into_iter().collect();
      }
    }
    KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
      let caret = f.caret;
      let field = f.field;
      let text = predicate_field_mut(f, field);
      let mut chars: Vec<char> = text.chars().collect();
      chars.insert(caret.min(chars.len()), c);
      *text = chars.into_iter().collect();
      f.caret = caret + 1;
    }
    _ => {}
  }
}

fn predicate_field(f: &PredicateForm, field: usize) -> &str {
  match field {
    0 => &f.canonical,
    1 => &f.inverse,
    2 => &f.name,
    _ => &f.name_inverse,
  }
}

fn predicate_field_mut(f: &mut PredicateForm, field: usize) -> &mut String {
  match field {
    0 => &mut f.canonical,
    1 => &mut f.inverse,
    2 => &mut f.name,
    _ => &mut f.name_inverse,
  }
}

/// Lower-case and single-spaced, the shape the parser gives predicate names.
fn tidy_predicate(text: &str) -> String {
  text
    .to_lowercase()
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
}

/// ENTER on the predicate form: into the working copy (not the file).
fn apply_predicate_form(ui: &mut SettingsUi) {
  let f = ui.memory.form.clone();
  let canonical = tidy_predicate(&f.canonical);
  if canonical.is_empty() {
    ui.set_error("the predicate needs a name");
    return;
  }
  let duplicate = ui
    .memory
    .settings
    .predicates
    .iter()
    .enumerate()
    .any(|(i, (c, _))| *c == canonical && Some(i) != f.editing);
  if duplicate {
    ui.set_error(format!("'{}' is already in the list", canonical));
    return;
  }
  let inverse = tidy_predicate(&f.inverse);
  let name = tidy_predicate(&f.name);
  let name_inverse = tidy_predicate(&f.name_inverse);
  let has_lang = ui.memory.has_lang();
  let lang = ui.memory.lang.clone();

  let m = &mut ui.memory.settings;
  let old_canonical = f.editing.map(|i| m.predicates[i].0.clone());
  let index = match f.editing {
    Some(i) => {
      m.predicates[i] = (canonical.clone(), inverse);
      i
    }
    None => {
      m.predicates.push((canonical.clone(), inverse));
      m.predicates.len() - 1
    }
  };
  // a renamed predicate keeps its wording in every language
  if let Some(old) = old_canonical.filter(|old| *old != canonical) {
    for table in m.translations.values_mut() {
      for row in table.iter_mut() {
        if row.0 == old {
          row.0 = canonical.clone();
        }
      }
    }
  }
  if has_lang {
    let table = m.translations.entry(lang.clone()).or_default();
    table.retain(|(c, _, _)| *c != canonical);
    if !name.is_empty() {
      table.push((canonical.clone(), name, name_inverse));
    }
    if table.is_empty() {
      m.translations.remove(&lang);
    }
  }
  ui.memory.cursor = MEMORY_SWITCHES + index;
  ui.set_info(format!("'{}' {} - not saved yet", canonical, if f.editing.is_some() { "updated" } else { "added" }));
  ui.screen = Screen::Memory;
}

fn confirm_delete_predicate_key(ui: &mut SettingsUi, k: &KeyEvent) {
  match k.code {
    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => ui.screen = Screen::Memory,
    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
      if let Some(i) = ui.memory.predicate_at() {
        let (removed, _) = ui.memory.settings.predicates.remove(i);
        let m = &mut ui.memory.settings;
        for table in m.translations.values_mut() {
          table.retain(|(c, _, _)| *c != removed);
        }
        m.translations.retain(|_, table| !table.is_empty());
        ui.set_info(format!("'{}' removed - not saved yet", removed));
        if ui.memory.cursor >= ui.memory.rows() && ui.memory.cursor > MEMORY_SWITCHES {
          ui.memory.cursor -= 1;
        }
      }
      ui.screen = Screen::Memory;
    }
    _ => {}
  }
}

fn confirm_discard_memory_key(ui: &mut SettingsUi, k: &KeyEvent) {
  match k.code {
    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => ui.screen = Screen::Memory,
    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
      ui.memory.settings = ui.memory.saved.clone();
      ui.notice = None;
      ui.screen = Screen::List;
    }
    _ => {}
  }
}

/// Write the memory working copy to the settings file and apply it to the
/// running memory. Anything rejected leaves the screen up with the reason.
fn save_memory(state: &AppState) -> Vec<String> {
  let (m, settings_path) = {
    let ui = state.settings_ui.lock().unwrap();
    (ui.memory.settings.clone(), state.settings_path.lock().unwrap().clone())
  };
  let messages = vec!["settings_update|".to_string()];
  let mut ui = state.settings_ui.lock().unwrap();
  if m.predicates.is_empty() {
    ui.set_error("at least one predicate is needed");
    return messages;
  }
  // what is about to be written must read back as itself
  if let Err(e) = crate::config::parse_memory_settings(&crate::config::memory_sections_text(&m)) {
    ui.set_error(e.to_string());
    return messages;
  }
  if let Err(e) = crate::config::save_memory_settings(&settings_path, &m) {
    ui.set_error(format!("could not write {}: {}", settings_path.display(), e));
    return messages;
  }
  crate::memory::configure(m.clone());
  ui.memory.saved = m;
  ui.set_info("memory settings saved and applied");
  messages
}

fn memory_lines(ui: &SettingsUi, inner: usize, rows: u16) -> (String, Vec<String>, Vec<String>) {
  use crate::config::MemoryScope;
  let me = &ui.memory;
  let m = &me.settings;
  let switch = |label: &str, value: &str, focused: bool| {
    let edge = if focused { FG } else { DIM };
    format!(
      "{}{:<14}{} {}◂{} {}{}{} {}▸{}",
      edge,
      label,
      OFF,
      edge,
      OFF,
      if focused { FG } else { OFF },
      pad(&cut(value, 10), 10, ' '),
      OFF,
      edge,
      OFF
    )
  };
  let mut lines = vec![
    switch(
      "Scope",
      match m.scope {
        MemoryScope::Global => "global",
        MemoryScope::Agent => "agent",
      },
      me.cursor == 0,
    ),
    switch("Pre-check", if m.precheck { "ON" } else { "OFF" }, me.cursor == 1),
    format!(
      "{}saving, recalling and how much is recalled: per agent, in its form (Memory (save), Memory (remember), Recall max){}",
      DIM, OFF
    ),
    String::new(),
  ];

  let has_lang = me.has_lang();
  let cols = if has_lang { 4 } else { 2 };
  let col_w = inner.saturating_sub(2 + (cols - 1)) / cols;
  let mut header = format!("  {:<w$} {:<w$}", "PREDICATE", "INVERSE", w = col_w);
  if has_lang {
    let lang = me.lang.to_uppercase();
    header.push_str(&format!(
      " {:<w$} {:<w$}",
      cut(&format!("{lang} NAME"), col_w),
      cut(&format!("{lang} INVERSE"), col_w),
      w = col_w
    ));
  }
  lines.push(format!("{}{}{}", DIM, cut(&header, inner), OFF));

  // body = rows - 3; above: 6 lines so far; below: scroll hint, blank,
  // dirty line + blank, and the footer (separator, shortcuts, blank, buttons, notice)
  let footer_len = 4 + usize::from(ui.notice.is_some());
  let room = (rows as usize).saturating_sub(3 + lines.len() + 4 + footer_len).max(1);
  let n = m.predicates.len();
  let scroll = scroll_for(me.predicate_at().unwrap_or(0), n, room);
  for (i, (canonical, inverse)) in m.predicates.iter().enumerate() {
    if i < scroll || i >= scroll + room {
      continue;
    }
    let mut row = format!("{:<w$} {:<w$}", cut(canonical, col_w), cut(inverse, col_w), w = col_w);
    if has_lang {
      let (name, name_inverse) = me.translation(canonical);
      row.push_str(&format!(
        " {:<w$} {:<w$}",
        cut(&name, col_w),
        cut(&name_inverse, col_w),
        w = col_w
      ));
    }
    if me.cursor == MEMORY_SWITCHES + i {
      lines.push(format!("{}{}▶ {}{}", BG_ROW, FG, pad(&row, inner.saturating_sub(2), ' '), OFF));
    } else {
      lines.push(format!("  {}", row));
    }
  }
  if n > room {
    lines.push(format!("{}{} more, ↑/↓ to scroll{}", DIM, n - room, OFF));
  }
  lines.push(String::new());
  if me.dirty() {
    lines.push(format!(
      "{}Changed. Save writes the settings file and applies it to the running memory.{}",
      YELLOW, OFF
    ));
    lines.push(String::new());
  }

  let mut footer = vec![
    format!("{}{}{}", DIM, "─".repeat(inner), OFF),
    format!(
      "{}n{} new predicate   {}e{} edit   {}d{} delete   {}←/→{} change a switch   {}Ctrl+S{} save   {}Esc{} back",
      YELLOW, DIM, YELLOW, DIM, YELLOW, DIM, FG, DIM, YELLOW, DIM, YELLOW, DIM
    ),
    String::new(),
    format!("{}   {}", button("Save", me.on_save()), button("Back", me.on_back())),
  ];
  if let Some(notice) = &ui.notice {
    footer.push(format!(
      "{}{}{}",
      if ui.notice_is_error { RED } else { GREEN },
      cut(notice, inner),
      OFF
    ));
  }
  ("Memory settings".to_string(), lines, footer)
}

fn predicate_form_lines(ui: &SettingsUi, inner: usize) -> (String, Vec<String>, Vec<String>) {
  let f = &ui.memory.form;
  let label_w = 16;
  let box_w = inner.saturating_sub(label_w + 1).max(10);
  let row = |i: usize, label: String, text: &str| {
    let focused = f.field == i;
    format!(
      "{}{:<w$}{} {}",
      if focused { FG } else { DIM },
      cut(&label, label_w),
      OFF,
      text_box(text, if focused { f.caret } else { 0 }, focused, box_w),
      w = label_w
    )
  };
  let mut lines = vec![
    row(0, "Predicate".to_string(), &f.canonical),
    row(1, "Inverse".to_string(), &f.inverse),
  ];
  if ui.memory.has_lang() {
    let lang = ui.memory.lang.to_uppercase();
    lines.push(row(2, format!("Name ({lang})"), &f.name));
    lines.push(row(3, format!("Inverse ({lang})"), &f.name_inverse));
  }
  lines.push(String::new());
  let hint = match f.field {
    0 => "the canonical (English) wording, what the store writes, e.g. lives in",
    1 => "the same relation seen from the object, e.g. is home of (may be empty)",
    2 => "how it reads in the agent's language (empty keeps the English wording)",
    _ => "the inverse in the agent's language (empty keeps the English one)",
  };
  lines.push(format!("{}{}{}", DIM, cut(hint, inner), OFF));
  let footer = vec![
    String::new(),
    format!(
      "{}↑/↓{} field   {}Enter{} apply   {}Esc{} cancel (nothing is written until Save)",
      YELLOW, DIM, YELLOW, DIM, YELLOW, DIM
    ),
    String::new(),
  ];
  (
    if f.editing.is_some() { "Edit predicate" } else { "New predicate" }.to_string(),
    lines,
    footer,
  )
}

#[cfg(test)]
mod memory_screen_tests {
  use super::*;
  use crate::config::{MemoryScope, MemorySettings};

  fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
  }

  fn ui_on_memory(lang: &str) -> SettingsUi {
    let m = MemorySettings::default();
    SettingsUi {
      open: true,
      screen: Screen::Memory,
      memory: MemoryEdit {
        saved: m.clone(),
        settings: m,
        loaded: true,
        cursor: 0,
        lang: lang.to_string(),
        form: PredicateForm::default(),
      },
      ..SettingsUi::default()
    }
  }

  #[test]
  fn switches_toggle_and_step() {
    let mut ui = ui_on_memory("en");
    let mut commit = false;
    memory_key(&mut ui, &press(KeyCode::Enter), &mut commit);
    assert_eq!(ui.memory.settings.scope, MemoryScope::Agent);
    memory_key(&mut ui, &press(KeyCode::Right), &mut commit);
    assert_eq!(ui.memory.settings.scope, MemoryScope::Global);
    memory_key(&mut ui, &press(KeyCode::Down), &mut commit);
    memory_key(&mut ui, &press(KeyCode::Left), &mut commit);
    assert!(!ui.memory.settings.precheck);
    assert!(ui.memory.dirty());
    // Esc with changes asks first; `y` throws them away
    memory_key(&mut ui, &press(KeyCode::Esc), &mut commit);
    assert_eq!(ui.screen, Screen::ConfirmDiscardMemory);
    confirm_discard_memory_key(&mut ui, &press(KeyCode::Char('y')));
    assert_eq!(ui.screen, Screen::List);
    assert_eq!(ui.memory.settings, ui.memory.saved);
  }

  #[test]
  fn predicates_are_added_edited_and_deleted_with_translations() {
    let mut ui = ui_on_memory("es");
    let mut commit = false;
    let before = ui.memory.settings.predicates.len();
    // new predicate with a Spanish wording
    memory_key(&mut ui, &press(KeyCode::Char('n')), &mut commit);
    assert_eq!(ui.screen, Screen::PredicateForm);
    for c in "Flies To".chars() {
      predicate_form_key(&mut ui, &press(KeyCode::Char(c)));
    }
    predicate_form_key(&mut ui, &press(KeyCode::Down));
    for c in "is flown to by".chars() {
      predicate_form_key(&mut ui, &press(KeyCode::Char(c)));
    }
    predicate_form_key(&mut ui, &press(KeyCode::Down));
    for c in "vuela a".chars() {
      predicate_form_key(&mut ui, &press(KeyCode::Char(c)));
    }
    predicate_form_key(&mut ui, &press(KeyCode::Enter));
    assert_eq!(ui.screen, Screen::Memory);
    let m = &ui.memory.settings;
    assert_eq!(m.predicates.len(), before + 1);
    assert_eq!(m.predicates.last().unwrap(), &("flies to".to_string(), "is flown to by".to_string()));
    assert!(m.translations["es"].iter().any(|(c, n, i)| c == "flies to" && n == "vuela a" && i.is_empty()));
    assert_eq!(ui.memory.cursor, MEMORY_SWITCHES + before, "cursor lands on the new row");

    // a duplicate name is refused
    memory_key(&mut ui, &press(KeyCode::Char('n')), &mut commit);
    for c in "LIVES IN".chars() {
      predicate_form_key(&mut ui, &press(KeyCode::Char(c)));
    }
    predicate_form_key(&mut ui, &press(KeyCode::Enter));
    assert_eq!(ui.screen, Screen::PredicateForm);
    assert!(ui.notice_is_error);
    predicate_form_key(&mut ui, &press(KeyCode::Esc));

    // rename keeps the Spanish wording under the new name
    ui.memory.cursor = MEMORY_SWITCHES + before;
    memory_key(&mut ui, &press(KeyCode::Char('e')), &mut commit);
    assert_eq!(ui.memory.form.name, "vuela a");
    predicate_form_key(&mut ui, &press(KeyCode::End));
    for c in " fast".chars() {
      predicate_form_key(&mut ui, &press(KeyCode::Char(c)));
    }
    predicate_form_key(&mut ui, &press(KeyCode::Enter));
    let m = &ui.memory.settings;
    assert_eq!(m.predicates.last().unwrap().0, "flies to fast");
    assert!(m.translations["es"].iter().any(|(c, n, _)| c == "flies to fast" && n == "vuela a"));
    assert!(!m.translations["es"].iter().any(|(c, _, _)| c == "flies to"));

    // delete removes it and its translation
    memory_key(&mut ui, &press(KeyCode::Char('d')), &mut commit);
    assert_eq!(ui.screen, Screen::ConfirmDeletePredicate);
    confirm_delete_predicate_key(&mut ui, &press(KeyCode::Enter));
    let m = &ui.memory.settings;
    assert_eq!(m.predicates.len(), before);
    assert!(!m.translations["es"].iter().any(|(c, _, _)| c == "flies to fast"));
    assert!(ui.memory.cursor < ui.memory.rows());

    // Ctrl+S asks for a save
    memory_key(
      &mut ui,
      &KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
      &mut commit,
    );
    assert!(commit);
  }

  #[test]
  fn english_screen_has_no_translation_columns() {
    let ui = ui_on_memory("en");
    assert_eq!(ui.memory.form_fields(), 2);
    let (title, lines, _) = memory_lines(&ui, 100, 40);
    assert_eq!(title, "Memory settings");
    assert!(lines.iter().any(|l| l.contains("PREDICATE") && !l.contains("NAME")));
    let es = ui_on_memory("es");
    let (_, lines, _) = memory_lines(&es, 100, 40);
    assert!(lines.iter().any(|l| l.contains("ES NAME")));
    assert!(lines.iter().any(|l| l.contains("creyó")), "first predicate row shows its Spanish wording");
  }
}

#[cfg(test)]
mod tools_field_tests {
  use super::*;

  fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
  }

  /// The tools the list offers in these tests.
  fn names() -> Vec<String> {
    ["web_fetch", "search", "read_file", "grep"]
      .iter()
      .map(|s| s.to_string())
      .collect()
  }

  /// A form open on the Tools field, with `text` typed in it and the caret
  /// at its end.
  fn ui_on_tools(text: &str) -> SettingsUi {
    let draft = AgentSettings {
      name: "a".to_string(),
      provider: "ollama".to_string(),
      ..AgentSettings::default()
    };
    let cursor = visible_fields(&draft)
      .iter()
      .position(|f| *f == Field::Tools)
      .expect("Tools is always a visible field");
    let mut ui = SettingsUi {
      open: true,
      screen: Screen::Form,
      form: Form {
        editing: None,
        original: draft.clone(),
        draft,
        cursor,
        caret: text.chars().count(),
        tools_text: text.to_string(),
        // a memory tool is known (the file accepts it) but never offered
        tools_available: names()
          .into_iter()
          .chain(std::iter::once("remember".to_string()))
          .map(|n| (n.clone(), format!("does {}", n)))
          .collect(),
        ..Form::default()
      },
      ..SettingsUi::default()
    };
    set_field_text(&mut ui, Field::Tools, text.to_string());
    ui.form.caret = text.chars().count();
    after_tools_edit(&mut ui);
    ui
  }

  #[test]
  fn token_at_caret_ignores_surrounding_spaces_and_other_entries() {
    assert_eq!(tools_token_at("", 0), (0, 0));
    assert_eq!(tools_token_at("web_fetch", 3), (0, 9));
    assert_eq!(tools_token_at("web_fetch, sea", 14), (11, 14));
    assert_eq!(tools_token_at("web_fetch, ", 11), (11, 11));
    assert_eq!(tools_token_at("a ,  b  , c", 5), (5, 6));
  }

  #[test]
  fn entries_are_trimmed_and_empties_dropped() {
    assert_eq!(parse_tools_text(" web_fetch, , search ,"), vec!["web_fetch", "search"]);
    assert!(parse_tools_text(" , ").is_empty());
  }

  #[test]
  fn the_to_do_entry_expands_to_the_todo_tools_and_folds_back() {
    assert_eq!(parse_tools_text("web_fetch, to-do"), vec!["web_fetch", "to-do"]);
    let expanded = crate::tools::expand_tool_aliases(parse_tools_text("web_fetch, to-do"));
    assert_eq!(expanded[0], "web_fetch");
    assert_eq!(&expanded[1..], &crate::tools::todo::TOOL_NAMES[..]);
    assert_eq!(
      crate::tools::collapse_tool_aliases(&expanded),
      vec!["web_fetch".to_string(), "to-do".to_string()]
    );
  }

  #[test]
  fn suggestions_filter_on_the_entry_at_the_caret_and_skip_listed_tools() {
    let all = names();
    // nothing typed: everything not yet listed, in catalogue order
    assert_eq!(tool_suggestions("", 0, &all), all);
    assert_eq!(
      tool_suggestions("web_fetch, ", 11, &all),
      vec!["search", "read_file", "grep"]
    );
    // prefix matches come before plain substring matches, case-insensitive
    assert_eq!(tool_suggestions("RE", 2, &all), vec!["read_file", "grep"]);
    assert_eq!(tool_suggestions("ea", 2, &all), vec!["search", "read_file"]);
    // the entry being edited is not counted as already listed
    assert_eq!(tool_suggestions("search", 6, &all), vec!["search"]);
    assert!(tool_suggestions("zzz", 3, &all).is_empty());
  }

  #[test]
  fn accepting_replaces_the_entry_and_readies_the_next_one() {
    assert_eq!(accept_tool("we", 2, "web_fetch"), ("web_fetch, ".to_string(), 11));
    assert_eq!(
      accept_tool("web_fetch, sea", 14, "search"),
      ("web_fetch, search, ".to_string(), 19)
    );
    // in the middle of the list the rest stays, caret right after the name
    assert_eq!(
      accept_tool("web_fetch, sea, grep", 14, "search"),
      ("web_fetch, search, grep".to_string(), 17)
    );
  }

  #[test]
  fn typing_highlights_the_best_match_and_tab_takes_it() {
    let mut ui = ui_on_tools("");
    assert_eq!(ui.form.tools_pick, None, "an empty entry highlights nothing");
    form_key(&mut ui, &press(KeyCode::Char('w')));
    form_key(&mut ui, &press(KeyCode::Char('e')));
    assert_eq!(ui.form.tools_text, "we");
    assert_eq!(ui.form.tools_pick, Some(0));
    form_key(&mut ui, &press(KeyCode::Tab));
    assert_eq!(ui.form.tools_text, "web_fetch, ");
    assert_eq!(ui.form.draft.tools, vec!["web_fetch"]);
    assert_eq!(ui.form.caret, 11);
    assert_eq!(ui.form.tools_pick, None);
    // still on the Tools field: TAB added a tool, it did not move on
    assert_eq!(ui.form.field(), Some(Field::Tools));
  }

  #[test]
  fn arrows_walk_the_list_and_enter_takes_the_highlighted_tool() {
    let mut ui = ui_on_tools("web_fetch, ");
    form_key(&mut ui, &press(KeyCode::Down));
    assert_eq!(ui.form.tools_pick, Some(0));
    form_key(&mut ui, &press(KeyCode::Down));
    assert_eq!(ui.form.tools_pick, Some(1));
    form_key(&mut ui, &press(KeyCode::Up));
    form_key(&mut ui, &press(KeyCode::Up));
    assert_eq!(ui.form.tools_pick, None, "↑ from the first row returns to the input");
    form_key(&mut ui, &press(KeyCode::Down));
    form_key(&mut ui, &press(KeyCode::Down));
    form_key(&mut ui, &press(KeyCode::Enter));
    assert_eq!(ui.form.draft.tools, vec!["web_fetch", "read_file"]);
    assert_eq!(ui.form.tools_text, "web_fetch, read_file, ");
  }

  #[test]
  fn with_nothing_highlighted_tab_and_arrows_leave_the_field() {
    let mut ui = ui_on_tools("web_fetch, ");
    let tools_cursor = ui.form.cursor;
    form_key(&mut ui, &press(KeyCode::Tab));
    assert_eq!(ui.form.cursor, tools_cursor + 1);
    let mut ui = ui_on_tools("web_fetch, ");
    form_key(&mut ui, &press(KeyCode::Up));
    assert_eq!(ui.form.cursor, tools_cursor - 1);
    // ↓ past the last row moves on too
    let mut ui = ui_on_tools("web_fetch, search, read_file, ");
    form_key(&mut ui, &press(KeyCode::Down)); // grep, the only row left
    assert_eq!(ui.form.tools_pick, Some(0));
    form_key(&mut ui, &press(KeyCode::Down));
    assert_eq!(ui.form.cursor, tools_cursor + 1);
    assert_eq!(ui.form.tools_pick, None);
  }

  #[test]
  fn typing_a_comma_or_deleting_keeps_text_and_draft_in_step() {
    let mut ui = ui_on_tools("web_fetch");
    form_key(&mut ui, &press(KeyCode::Char(',')));
    assert_eq!(ui.form.tools_text, "web_fetch,", "a comma just typed is kept");
    assert_eq!(ui.form.draft.tools, vec!["web_fetch"]);
    form_key(&mut ui, &press(KeyCode::Backspace));
    form_key(&mut ui, &press(KeyCode::Backspace));
    assert_eq!(ui.form.tools_text, "web_fetc");
    assert_eq!(ui.form.draft.tools, vec!["web_fetc"]);
    assert_eq!(ui.form.tools_pick, Some(0), "still matches web_fetch");
  }

  #[test]
  fn the_list_marks_the_pick_and_flags_unknown_entries() {
    let mut ui = ui_on_tools("web_fetch, ");
    form_key(&mut ui, &press(KeyCode::Down));
    let lines = tools_suggestion_lines(&ui.form, 70);
    assert!(lines[0].contains("type to filter"), "hint first: {}", lines[0]);
    assert!(lines[1].contains("▸ search") && lines[1].contains("does search"));
    assert!(lines[2].contains("  read_file") && !lines[2].contains('▸'));
    assert!(!lines.iter().any(|l| l.contains("web_fetch")), "listed tools are not offered");

    let ui = ui_on_tools("web_fetsh, ");
    let lines = tools_suggestion_lines(&ui.form, 70);
    assert!(lines[0].contains(RED) && lines[0].contains("'web_fetsh' is not a tool"));

    // the entry being typed is not flagged while it is still being typed
    let ui = ui_on_tools("web_fetch, sea");
    let lines = tools_suggestion_lines(&ui.form, 70);
    assert!(lines[0].contains(CYAN));
    assert!(lines[1].contains("▸ search"));
  }

  #[test]
  fn memory_tools_are_known_but_never_offered() {
    let ui = ui_on_tools("remember, ");
    let lines = tools_suggestion_lines(&ui.form, 70);
    assert!(lines[0].contains(CYAN), "a listed memory tool is not a typo: {}", lines[0]);
    assert!(!lines.iter().any(|l| l.contains("remember")));
    let mut ui = ui_on_tools("rem");
    assert_eq!(ui.form.tools_pick, None, "nothing offered matches 'rem'");
    let lines = tools_suggestion_lines(&ui.form, 70);
    assert!(lines[1].contains("no tool matches 'rem'"), "{}", lines[1]);
    // TAB with nothing highlighted moves on, leaving the typed text alone
    let tools_cursor = ui.form.cursor;
    form_key(&mut ui, &press(KeyCode::Tab));
    assert_eq!(ui.form.cursor, tools_cursor + 1);
    assert_eq!(ui.form.tools_text, "rem");
  }

  #[test]
  fn memory_switches_start_off_and_remember_reveals_the_recall_count() {
    let mut ui = ui_on_tools("");
    assert!(!ui.form.draft.memory_save && !ui.form.draft.memory_remember, "memory is opt-in");
    assert!(!ui.form.fields().contains(&Field::MemoryRecall));
    assert!(ui.form.fields().contains(&Field::MemorySave));
    assert!(ui.form.fields().contains(&Field::MemoryRemember));
    // the save switch is independent of the recall count
    ui.form.cursor = ui.form.fields().iter().position(|f| *f == Field::MemorySave).unwrap();
    form_key(&mut ui, &press(KeyCode::Right));
    assert!(ui.form.draft.memory_save);
    assert!(!ui.form.fields().contains(&Field::MemoryRecall));
    ui.form.cursor = ui.form.fields().iter().position(|f| *f == Field::MemoryRemember).unwrap();
    form_key(&mut ui, &press(KeyCode::Right));
    assert!(ui.form.draft.memory_remember);
    assert!(ui.form.fields().contains(&Field::MemoryRecall));
    form_key(&mut ui, &press(KeyCode::Left));
    assert!(!ui.form.draft.memory_remember);
    assert!(!ui.form.fields().contains(&Field::MemoryRecall));
  }

  #[test]
  fn recall_max_steps_between_zero_and_the_limit() {
    let mut ui = ui_on_tools("");
    ui.form.draft.memory_remember = true;
    ui.form.cursor = ui.form.fields().iter().position(|f| *f == Field::MemoryRecall).unwrap();
    assert_eq!(ui.form.draft.memory_recall_max, crate::config::DEFAULT_MEMORY_RECALL_MAX);
    form_key(&mut ui, &press(KeyCode::Right));
    assert_eq!(ui.form.draft.memory_recall_max, 4);
    for _ in 0..20 {
      form_key(&mut ui, &press(KeyCode::Right));
    }
    assert_eq!(ui.form.draft.memory_recall_max, crate::config::MEMORY_RECALL_MAX_LIMIT);
    for _ in 0..20 {
      form_key(&mut ui, &press(KeyCode::Left));
    }
    assert_eq!(ui.form.draft.memory_recall_max, 0);
    let (_, lines, _) = form_lines(&ui, 90, 40);
    let plain: Vec<String> = lines.iter().map(|l| crate::util::_strip_ansi(l)).collect();
    assert!(
      plain.iter().any(|l| l.contains("Recall max") && l.contains("◂ 0")),
      "{:?}",
      plain
    );
  }

  #[test]
  fn a_provider_without_tool_calls_is_called_out() {
    let mut ui = ui_on_tools("");
    ui.form.draft.provider = "anthropic-api".to_string();
    let lines = tools_suggestion_lines(&ui.form, 90);
    assert!(lines[0].contains("cannot carry tool calls"), "{}", lines[0]);
  }
}
