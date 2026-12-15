// ------------------------------------------------------------------
//  Memory browser popup (`m`)
//
//  Every stored memory in a list over the dimmed conversation: date, agent,
//  subject, predicate, object, location, each in its own colour. ↑/↓ move,
//  `e` edits the selected one in a small form, `d` deletes it after a
//  confirmation, Tab (or ←/→) cycles an agent filter, `r` reloads, Esc
//  closes. Built on the same frame as the settings popup
//  (`settings_ui::draw_frame`) and routed the same way by the keyboard
//  thread and the UI thread (`memory_show` / `memory_update` / `memory_hide`).
// ------------------------------------------------------------------

use crate::memory::{KnowledgeUnit, Predicate};
use crate::settings_ui::{BG_ROW, CYAN, DIM, FG, GREEN, OFF, RED, YELLOW, cut, pad, scroll_for, text_box};
use crate::state::AppState;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io::Write;
use std::sync::atomic::Ordering;

// API
// ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Screen {
  #[default]
  List,
  Edit,
  ConfirmDelete,
}

/// One memory as listed: the store id (for edit and delete) and the unit.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Row {
  pub id: u64,
  pub unit: KnowledgeUnit,
}

/// The fields of the edit form, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Field {
  Subject,
  Predicate,
  Object,
  Location,
  Agent,
  Date,
}

pub const FIELDS: [Field; 6] = [
  Field::Subject,
  Field::Predicate,
  Field::Object,
  Field::Location,
  Field::Agent,
  Field::Date,
];

/// How the Date field is written and read: local time, minutes.
pub const DATE_FORMAT: &str = "%Y-%m-%d %H:%M";

/// The edit form for one memory.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Edit {
  /// A memory being created (`id` is then meaningless) rather than edited.
  pub is_new: bool,
  pub id: u64,
  pub subject: String,
  /// Index into the configured predicates (canonical order).
  pub predicate_idx: usize,
  pub object: String,
  pub location: String,
  /// Agent the memory is tagged with (empty: none).
  pub agent: String,
  /// `DATE_FORMAT` text; empty means now.
  pub date: String,
  pub field: usize,
  pub caret: usize,
}

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct MemoryUi {
  pub open: bool,
  pub screen: Screen,
  /// Every unit, oldest first.
  pub rows: Vec<Row>,
  /// Distinct agents among `rows`, for the filter.
  pub agents: Vec<String>,
  /// `None`: every agent; `Some(agent)`: that agent's units only.
  pub filter: Option<String>,
  /// Cursor into the filtered rows.
  pub cursor: usize,
  pub edit: Edit,
  pub notice: Option<String>,
  pub notice_is_error: bool,
  /// Language the predicates are shown in (the live agent's).
  pub language: String,
  /// The live agent's name: what a new memory is tagged with by default.
  pub agent: String,
  pub was_recording_paused: bool,
}

impl MemoryUi {
  /// The rows that pass the agent filter.
  pub fn visible(&self) -> Vec<&Row> {
    match &self.filter {
      None => self.rows.iter().collect(),
      Some(agent) => {
        let wanted = agent.to_lowercase();
        self
          .rows
          .iter()
          .filter(|r| r.unit.agent.to_lowercase() == wanted)
          .collect()
      }
    }
  }

  fn selected(&self) -> Option<Row> {
    self.visible().get(self.cursor).map(|r| (*r).clone())
  }

  fn clamp_cursor(&mut self) {
    let n = self.visible().len();
    if n == 0 {
      self.cursor = 0;
    } else if self.cursor >= n {
      self.cursor = n - 1;
    }
  }

  fn set_error(&mut self, message: impl Into<String>) {
    self.notice = Some(message.into());
    self.notice_is_error = true;
  }

  fn set_info(&mut self, message: impl Into<String>) {
    self.notice = Some(message.into());
    self.notice_is_error = false;
  }

  /// Replace the rows with what the store holds now, keeping the filter when
  /// its agent still exists and the cursor in range.
  fn load(&mut self) -> Result<(), String> {
    let rows = crate::memory::with_memory(|m| {
      Ok(
        m.all_with_ids()
          .into_iter()
          .map(|(id, unit)| Row { id, unit })
          .collect::<Vec<_>>(),
      )
    })
    .map_err(|e| format!("{e:#}"))?;
    let mut agents: Vec<String> = rows
      .iter()
      .map(|r| r.unit.agent.trim().to_string())
      .filter(|a| !a.is_empty())
      .collect();
    agents.sort_by_key(|a| a.to_lowercase());
    agents.dedup_by(|a, b| a.to_lowercase() == b.to_lowercase());
    if let Some(f) = &self.filter {
      if !agents.iter().any(|a| a.to_lowercase() == f.to_lowercase()) {
        self.filter = None;
      }
    }
    self.rows = rows;
    self.agents = agents;
    self.clamp_cursor();
    Ok(())
  }

  /// Next filter in the cycle: all, then each agent in turn.
  fn cycle_filter(&mut self, forward: bool) {
    if self.agents.is_empty() {
      self.filter = None;
      return;
    }
    let at = self
      .filter
      .as_ref()
      .and_then(|f| self.agents.iter().position(|a| a.to_lowercase() == f.to_lowercase()));
    // positions: None = 0, agent i = i + 1
    let n = self.agents.len() + 1;
    let pos = at.map_or(0, |i| i + 1);
    let next = if forward { (pos + 1) % n } else { (pos + n - 1) % n };
    self.filter = if next == 0 {
      None
    } else {
      Some(self.agents[next - 1].clone())
    };
    self.cursor = 0;
  }
}

/// Open the popup on the stored memories. Returns the UI messages to send.
pub fn open(state: &AppState) -> Vec<String> {
  let mut ui = MemoryUi {
    open: true,
    language: state.language.lock().unwrap().clone(),
    agent: state.agent_name.lock().unwrap().clone(),
    was_recording_paused: state.recording_paused.swap(true, Ordering::Relaxed),
    ..MemoryUi::default()
  };
  if let Err(e) = ui.load() {
    state.recording_paused.store(ui.was_recording_paused, Ordering::Relaxed);
    return vec![format!("line|\n\x1b[31m✗ Cannot open the memory: {e}\x1b[0m\n")];
  }
  // newest first is what you usually want to look at
  ui.cursor = ui.visible().len().saturating_sub(1);
  *state.memory_ui.lock().unwrap() = ui;
  vec!["memory_show|".to_string()]
}

/// Handle one key while the popup is open. Returns the UI messages to send;
/// the popup lock is never held while the store is read or written.
pub fn handle_key(state: &AppState, k: &KeyEvent) -> Vec<String> {
  if k.kind == KeyEventKind::Release {
    return Vec::new();
  }
  let mut messages = Vec::new();
  let mut restore_mic = None;
  // Store changes (delete, save) run outside the lock; they are applied here
  // and the list is reloaded afterwards.
  let mut action: Option<Action> = None;
  {
    let mut ui = state.memory_ui.lock().unwrap();
    if !ui.open {
      return messages;
    }
    match ui.screen {
      Screen::List => list_key(&mut ui, k, &mut action),
      Screen::Edit => edit_key(&mut ui, k, &mut action),
      Screen::ConfirmDelete => confirm_key(&mut ui, k, &mut action),
    }
    if !ui.open {
      restore_mic = Some(ui.was_recording_paused);
    }
  }
  if let Some(action) = action {
    apply(state, action);
  }
  let open = state.memory_ui.lock().unwrap().open;
  messages.push(if open { "memory_update|" } else { "memory_hide|" }.to_string());
  if let Some(paused) = restore_mic {
    state.recording_paused.store(paused, Ordering::Relaxed);
  }
  messages
}

pub fn is_open(state: &AppState) -> bool {
  state.memory_ui.lock().unwrap().open
}

pub fn render<W: Write>(out: &mut W, buffer: &[String]) {
  let Some(state) = crate::state::GLOBAL_STATE.get() else {
    return;
  };
  let ui = state.memory_ui.lock().unwrap().clone();
  draw(out, &ui, buffer);
}

/// Draw the popup. Split out of `render` so it can run on a `MemoryUi` of its
/// own, without a session.
pub fn draw<W: Write>(out: &mut W, ui: &MemoryUi, buffer: &[String]) {
  if !ui.open {
    return;
  }
  let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
  if cols < 34 || rows < 10 {
    return;
  }
  let width = cols.saturating_sub(4).min(120).max(30);
  let inner = width as usize - 4;
  let pct = crate::settings_ui::MEMORY_POPUP_HEIGHT_PCT;
  let rows_for = crate::settings_ui::popup_rows(rows, pct);
  let (title, lines, footer) = match ui.screen {
    Screen::List => list_lines(ui, inner, rows_for),
    Screen::Edit => edit_lines(ui, inner),
    Screen::ConfirmDelete => confirm_lines(ui, inner),
  };
  crate::settings_ui::draw_frame_pct(out, buffer, &title, lines, footer, pct);
}

/// One memory as a coloured line: `date  agent  subject predicate object (in
/// location)`, predicate worded in `language`. Public so the CLI and tests
/// can share the look.
pub fn colored_row(unit: &KnowledgeUnit, language: &str, agent_width: usize) -> String {
  let when = chrono::DateTime::<chrono::Local>::from(unit.timestamp)
    .format("%Y-%m-%d %H:%M")
    .to_string();
  let agent = if unit.agent.trim().is_empty() {
    "-".to_string()
  } else {
    unit.agent.clone()
  };
  let predicate = crate::memory::display_predicate(&unit.predicate.name, language);
  let mut line = format!(
    "{YELLOW}{when}{OFF}  {DIM}{:<w$}{OFF}  {GREEN}{}{OFF} {BLUE}{}{OFF} {MAGENTA}{}{OFF}",
    cut(&agent, agent_width),
    unit.subject,
    predicate,
    unit.object,
    w = agent_width
  );
  if let Some(loc) = unit.location.as_deref().filter(|l| !l.trim().is_empty()) {
    line.push_str(&format!(" {DIM}in{OFF} {CYAN}{loc}{OFF}"));
  }
  line
}

// PRIVATE
// ------------------------------------------------------------------

const BLUE: &str = "\x1b[94m";
const MAGENTA: &str = "\x1b[95m";
const PAGE: usize = 10;

/// A store change decided under the lock and applied outside it.
enum Action {
  Delete(u64),
  Save { id: u64, unit: KnowledgeUnit },
  Create(KnowledgeUnit),
  Reload,
}

fn list_key(ui: &mut MemoryUi, k: &KeyEvent, action: &mut Option<Action>) {
  let n = ui.visible().len();
  match k.code {
    KeyCode::Esc | KeyCode::Char('q') => ui.open = false,
    KeyCode::Char('m') if k.modifiers.contains(KeyModifiers::CONTROL) => ui.open = false,
    KeyCode::Up => ui.cursor = ui.cursor.saturating_sub(1),
    KeyCode::Down => {
      if ui.cursor + 1 < n {
        ui.cursor += 1;
      }
    }
    KeyCode::PageUp => ui.cursor = ui.cursor.saturating_sub(PAGE),
    KeyCode::PageDown => ui.cursor = (ui.cursor + PAGE).min(n.saturating_sub(1)),
    KeyCode::Home => ui.cursor = 0,
    KeyCode::End => ui.cursor = n.saturating_sub(1),
    KeyCode::Tab | KeyCode::Right => ui.cycle_filter(true),
    KeyCode::BackTab | KeyCode::Left => ui.cycle_filter(false),
    KeyCode::Char('a') | KeyCode::Char('A') => ui.cycle_filter(true),
    KeyCode::Char('r') | KeyCode::Char('R') => *action = Some(Action::Reload),
    KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Delete => {
      if ui.selected().is_some() {
        ui.screen = Screen::ConfirmDelete;
      }
    }
    KeyCode::Char('e') | KeyCode::Char('E') | KeyCode::Enter => {
      if let Some(row) = ui.selected() {
        let names = crate::memory::predicate_names();
        let predicate_idx = names
          .iter()
          .position(|p| p.eq_ignore_ascii_case(&row.unit.predicate.name))
          .unwrap_or(0);
        ui.edit = Edit {
          is_new: false,
          id: row.id,
          subject: row.unit.subject.clone(),
          predicate_idx,
          object: row.unit.object.clone(),
          location: row.unit.location.clone().unwrap_or_default(),
          agent: row.unit.agent.clone(),
          date: format_date(row.unit.timestamp),
          field: 0,
          caret: row.unit.subject.chars().count(),
        };
        ui.notice = None;
        ui.screen = Screen::Edit;
      }
    }
    KeyCode::Char('n') | KeyCode::Char('N') => {
      // a memory typed in by hand: tagged with the live agent, dated now
      ui.edit = Edit {
        is_new: true,
        id: 0,
        subject: String::new(),
        predicate_idx: 0,
        object: String::new(),
        location: String::new(),
        agent: ui.agent.clone(),
        date: format_date(std::time::SystemTime::now()),
        field: 0,
        caret: 0,
      };
      ui.notice = None;
      ui.screen = Screen::Edit;
    }
    _ => {}
  }
}

/// A timestamp as the Date field shows it (local time).
pub fn format_date(t: std::time::SystemTime) -> String {
  chrono::DateTime::<chrono::Local>::from(t)
    .format(DATE_FORMAT)
    .to_string()
}

/// The Date field read back: `YYYY-MM-DD HH:MM`, `YYYY-MM-DD HH:MM:SS` or
/// `YYYY-MM-DD` (midnight), in local time; empty means now.
pub fn parse_date(text: &str) -> Result<std::time::SystemTime, String> {
  use chrono::TimeZone;
  let text = text.trim();
  if text.is_empty() {
    return Ok(std::time::SystemTime::now());
  }
  let naive = chrono::NaiveDateTime::parse_from_str(text, DATE_FORMAT)
    .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S"))
    .or_else(|_| {
      chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .map(|d| d.and_hms_opt(0, 0, 0).expect("midnight exists"))
    })
    .map_err(|_| format!("date must look like 2026-12-15 18:00 (or just 2026-12-15), got '{text}'"))?;
  let local = chrono::Local
    .from_local_datetime(&naive)
    .single()
    .or_else(|| chrono::Local.from_local_datetime(&naive).earliest())
    .ok_or_else(|| format!("'{text}' is not a valid local time"))?;
  Ok(local.into())
}

fn confirm_key(ui: &mut MemoryUi, k: &KeyEvent, action: &mut Option<Action>) {
  match k.code {
    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => ui.screen = Screen::List,
    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Char('d') => {
      if let Some(row) = ui.selected() {
        *action = Some(Action::Delete(row.id));
      }
      ui.screen = Screen::List;
    }
    _ => {}
  }
}

fn edit_key(ui: &mut MemoryUi, k: &KeyEvent, action: &mut Option<Action>) {
  let field = FIELDS[ui.edit.field.min(FIELDS.len() - 1)];
  let names = crate::memory::predicate_names();
  match k.code {
    KeyCode::Esc => {
      ui.screen = Screen::List;
    }
    KeyCode::Enter => {
      let subject = ui.edit.subject.trim().to_string();
      let object = ui.edit.object.trim().to_string();
      if subject.is_empty() || object.is_empty() {
        ui.set_error("subject and object cannot be empty");
        return;
      }
      let Some(predicate) = names
        .get(ui.edit.predicate_idx)
        .and_then(|p| crate::memory::predicate(p))
      else {
        ui.set_error("pick a predicate");
        return;
      };
      let timestamp = match parse_date(&ui.edit.date) {
        Ok(t) => t,
        Err(e) => {
          ui.set_error(e);
          return;
        }
      };
      if !ui.edit.is_new && !ui.rows.iter().any(|r| r.id == ui.edit.id) {
        ui.set_error("that memory is gone; reloading");
        *action = Some(Action::Reload);
        ui.screen = Screen::List;
        return;
      }
      let location = ui.edit.location.trim();
      let unit = KnowledgeUnit {
        subject,
        predicate: Predicate {
          name: predicate.name,
          inverse: predicate.inverse,
        },
        object,
        location: (!location.is_empty()).then(|| location.to_string()),
        timestamp,
        agent: ui.edit.agent.trim().to_string(),
      };
      *action = Some(if ui.edit.is_new {
        Action::Create(unit)
      } else {
        Action::Save {
          id: ui.edit.id,
          unit,
        }
      });
      ui.screen = Screen::List;
    }
    KeyCode::Up | KeyCode::BackTab => {
      ui.edit.field = (ui.edit.field + FIELDS.len() - 1) % FIELDS.len();
      ui.edit.caret = field_text(&ui.edit).chars().count();
    }
    KeyCode::Down | KeyCode::Tab => {
      ui.edit.field = (ui.edit.field + 1) % FIELDS.len();
      ui.edit.caret = field_text(&ui.edit).chars().count();
    }
    KeyCode::Left if field == Field::Predicate => {
      if !names.is_empty() {
        ui.edit.predicate_idx = (ui.edit.predicate_idx + names.len() - 1) % names.len();
      }
    }
    KeyCode::Right if field == Field::Predicate => {
      if !names.is_empty() {
        ui.edit.predicate_idx = (ui.edit.predicate_idx + 1) % names.len();
      }
    }
    KeyCode::Left => ui.edit.caret = ui.edit.caret.saturating_sub(1),
    KeyCode::Right => {
      let len = field_text(&ui.edit).chars().count();
      ui.edit.caret = (ui.edit.caret + 1).min(len);
    }
    KeyCode::Home => ui.edit.caret = 0,
    KeyCode::End => ui.edit.caret = field_text(&ui.edit).chars().count(),
    KeyCode::Backspace if field != Field::Predicate => {
      if ui.edit.caret > 0 {
        let caret = ui.edit.caret - 1;
        let text = field_text_mut(&mut ui.edit);
        let mut chars: Vec<char> = text.chars().collect();
        chars.remove(caret);
        *text = chars.into_iter().collect();
        ui.edit.caret = caret;
      }
    }
    KeyCode::Delete if field != Field::Predicate => {
      let caret = ui.edit.caret;
      let text = field_text_mut(&mut ui.edit);
      let mut chars: Vec<char> = text.chars().collect();
      if caret < chars.len() {
        chars.remove(caret);
        *text = chars.into_iter().collect();
      }
    }
    KeyCode::Char(c) if field != Field::Predicate && !k.modifiers.contains(KeyModifiers::CONTROL) => {
      let caret = ui.edit.caret;
      let text = field_text_mut(&mut ui.edit);
      let mut chars: Vec<char> = text.chars().collect();
      chars.insert(caret.min(chars.len()), c);
      *text = chars.into_iter().collect();
      ui.edit.caret = caret + 1;
    }
    _ => {}
  }
}

fn field_text(edit: &Edit) -> &str {
  match FIELDS[edit.field.min(FIELDS.len() - 1)] {
    Field::Subject => &edit.subject,
    Field::Object => &edit.object,
    Field::Location => &edit.location,
    Field::Agent => &edit.agent,
    Field::Date => &edit.date,
    Field::Predicate => "",
  }
}

fn field_text_mut(edit: &mut Edit) -> &mut String {
  match FIELDS[edit.field.min(FIELDS.len() - 1)] {
    Field::Subject => &mut edit.subject,
    Field::Object => &mut edit.object,
    Field::Location => &mut edit.location,
    Field::Agent => &mut edit.agent,
    Field::Date => &mut edit.date,
    // never reached: the predicate is cycled, not typed
    Field::Predicate => &mut edit.location,
  }
}

/// Apply a store change and reload the list. The UI edits are deliberate
/// user actions, outside any turn, so Undo does not revert them.
fn apply(state: &AppState, action: Action) {
  let outcome: Result<String, String> = match action {
    Action::Reload => Ok(String::new()),
    Action::Delete(id) => crate::memory::with_memory(|m| m.remove_many(&[id]))
      .map(|removed| match removed.first() {
        Some(u) => format!("deleted: {} {} {}", u.subject, u.predicate.name, u.object),
        None => "nothing to delete".to_string(),
      })
      .map_err(|e| format!("{e:#}")),
    Action::Save { id, unit } => (|| -> anyhow::Result<String> {
      let embedding = crate::embedding::embed_passage(&unit.embedding_text())?;
      let fact = format!("{} {} {}", unit.subject, unit.predicate.name, unit.object);
      crate::memory::with_memory(|m| {
        m.remove_many(&[id])?;
        m.store(unit, embedding)
      })?;
      Ok(format!("saved: {fact}"))
    })()
    .map_err(|e| format!("{e:#}")),
    Action::Create(unit) => (|| -> anyhow::Result<String> {
      let embedding = crate::embedding::embed_passage(&unit.embedding_text())?;
      let fact = format!("{} {} {}", unit.subject, unit.predicate.name, unit.object);
      // the usual store path: an identical or near-identical fact refreshes
      Ok(match crate::memory::with_memory(|m| m.store(unit, embedding))? {
        crate::memory::Stored::New(_) => format!("added: {fact}"),
        crate::memory::Stored::Refreshed { .. } => format!("already stored, refreshed: {fact}"),
      })
    })()
    .map_err(|e| format!("{e:#}")),
  };
  let mut ui = state.memory_ui.lock().unwrap();
  match outcome {
    Ok(message) => {
      if let Err(e) = ui.load() {
        ui.set_error(e);
      } else if !message.is_empty() {
        ui.set_info(message);
      } else {
        ui.notice = None;
      }
    }
    Err(e) => ui.set_error(e),
  }
}

fn list_lines(ui: &MemoryUi, inner: usize, rows: u16) -> (String, Vec<String>, Vec<String>) {
  let visible = ui.visible();
  let filter_label = match &ui.filter {
    None => "all agents".to_string(),
    Some(a) => a.clone(),
  };
  let title = format!("Memory ({} of {})", visible.len(), ui.rows.len());
  let mut lines = vec![
    format!(
      "{DIM}Agent:{OFF} {FG}◂ {} ▸{OFF}   {DIM}Tab / ←→ to change{OFF}",
      filter_label
    ),
    String::new(),
  ];
  if visible.is_empty() {
    lines.push(format!("{DIM}no memories{}{OFF}", if ui.filter.is_some() { " for this agent" } else { " stored yet" }));
  } else {
    let agent_width = ui
      .agents
      .iter()
      .map(|a| a.chars().count())
      .max()
      .unwrap_or(1)
      .clamp(1, 16);
    // body = rows - 3 (bar + borders); header 2 lines, footer 3 (+ notice)
    let footer_len = 3 + usize::from(ui.notice.is_some());
    let room = (rows as usize).saturating_sub(3 + 2 + footer_len).max(1);
    let scroll = scroll_for(ui.cursor, visible.len(), room);
    for (i, row) in visible.iter().enumerate().skip(scroll).take(room) {
      let text = colored_row(&row.unit, &ui.language, agent_width);
      if i == ui.cursor {
        lines.push(format!("{BG_ROW}{FG}▶ {}{}", pad(&text, inner.saturating_sub(2), ' '), OFF));
      } else {
        lines.push(format!("  {text}"));
      }
    }
    if visible.len() > room {
      lines.push(format!("{DIM}{} more above/below, ↑↓ PgUp PgDn{OFF}", visible.len() - room));
    }
  }
  let mut footer = vec![
    String::new(),
    format!("{DIM}↑↓ move   n new   e edit   d delete   Tab filter agent   r reload   Esc close{OFF}"),
  ];
  if let Some(n) = &ui.notice {
    footer.push(format!("{}{}{OFF}", if ui.notice_is_error { RED } else { GREEN }, cut(n, inner)));
  }
  footer.push(String::new());
  (title, lines, footer)
}

fn edit_lines(ui: &MemoryUi, inner: usize) -> (String, Vec<String>, Vec<String>) {
  let names = crate::memory::predicate_names();
  let predicate = names.get(ui.edit.predicate_idx).cloned().unwrap_or_default();
  let shown = crate::memory::display_predicate(&predicate, &ui.language);
  let label_w = 10;
  let box_w = inner.saturating_sub(label_w + 1).max(10);
  let focused = |f: Field| FIELDS[ui.edit.field.min(FIELDS.len() - 1)] == f;
  let row = |label: &str, f: Field, text: &str| {
    format!(
      "{}{:<w$}{OFF} {}",
      if focused(f) { FG } else { DIM },
      label,
      text_box(text, if focused(f) { ui.edit.caret } else { 0 }, focused(f), box_w),
      w = label_w
    )
  };
  let predicate_line = format!(
    "{}{:<w$}{OFF} {}◂ {}{}{} ▸{OFF}{}",
    if focused(Field::Predicate) { FG } else { DIM },
    "Predicate",
    if focused(Field::Predicate) { FG } else { DIM },
    BLUE,
    shown,
    if focused(Field::Predicate) { FG } else { DIM },
    if shown != predicate { format!("  {DIM}({predicate}){OFF}") } else { String::new() },
    w = label_w
  );
  let mut lines = vec![
    row("Subject", Field::Subject, &ui.edit.subject),
    predicate_line,
    row("Object", Field::Object, &ui.edit.object),
    row("Location", Field::Location, &ui.edit.location),
    row("Agent", Field::Agent, &ui.edit.agent),
    row("Date", Field::Date, &ui.edit.date),
    String::new(),
  ];
  let hint = match FIELDS[ui.edit.field.min(FIELDS.len() - 1)] {
    Field::Subject => "who or what the fact is about (the user, a person, a thing)",
    Field::Predicate => "←/→ pick one of the configured predicates",
    Field::Object => "the value of the fact, with all its detail",
    Field::Location => "where it applies, or empty",
    Field::Agent => "agent the memory is tagged with (matters with scope = agent); may be empty",
    Field::Date => "local time as 2026-12-15 18:00, or 2026-12-15 for midnight; empty means now",
  };
  lines.push(format!("{DIM}{}{OFF}", cut(hint, inner)));
  let mut footer = vec![
    String::new(),
    format!("{DIM}↑↓ / Tab field   ←→ caret or predicate   Enter save   Esc cancel{OFF}"),
  ];
  if let Some(n) = &ui.notice {
    footer.push(format!("{}{}{OFF}", if ui.notice_is_error { RED } else { GREEN }, cut(n, inner)));
  }
  footer.push(String::new());
  let title = if ui.edit.is_new { "New memory" } else { "Edit memory" };
  (title.to_string(), lines, footer)
}

fn confirm_lines(ui: &MemoryUi, inner: usize) -> (String, Vec<String>, Vec<String>) {
  let what = ui
    .selected()
    .map(|r| colored_row(&r.unit, &ui.language, 16))
    .unwrap_or_default();
  let lines = vec![
    "Delete this memory?".to_string(),
    String::new(),
    pad(&what, inner, ' '),
  ];
  let footer = vec![
    String::new(),
    format!("{DIM}y / Enter delete   n / Esc keep{OFF}"),
    String::new(),
  ];
  ("Delete memory".to_string(), lines, footer)
}

// TESTS
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::SystemTime;

  fn row(id: u64, agent: &str, subject: &str) -> Row {
    Row {
      id,
      unit: KnowledgeUnit {
        subject: subject.into(),
        predicate: Predicate {
          name: "likes".into(),
          inverse: "is liked by".into(),
        },
        object: "tea".into(),
        location: None,
        timestamp: SystemTime::now(),
        agent: agent.into(),
      },
    }
  }

  fn ui() -> MemoryUi {
    MemoryUi {
      open: true,
      rows: vec![row(1, "main agent", "Ana"), row(2, "explainer", "David"), row(3, "main agent", "Eve")],
      agents: vec!["explainer".into(), "main agent".into()],
      ..MemoryUi::default()
    }
  }

  #[test]
  fn filter_cycles_and_restricts_rows() {
    let mut u = ui();
    assert_eq!(u.visible().len(), 3);
    u.cycle_filter(true);
    assert_eq!(u.filter.as_deref(), Some("explainer"));
    assert_eq!(u.visible().len(), 1);
    u.cycle_filter(true);
    assert_eq!(u.filter.as_deref(), Some("main agent"));
    assert_eq!(u.visible().iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 3]);
    u.cycle_filter(true);
    assert_eq!(u.filter, None);
    u.cycle_filter(false);
    assert_eq!(u.filter.as_deref(), Some("main agent"));
  }

  #[test]
  fn list_keys_move_and_open_edit_or_delete() {
    let mut u = ui();
    let mut action = None;
    let press = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
    list_key(&mut u, &press(KeyCode::Down), &mut action);
    list_key(&mut u, &press(KeyCode::Down), &mut action);
    list_key(&mut u, &press(KeyCode::Down), &mut action);
    assert_eq!(u.cursor, 2, "stops at the last row");
    list_key(&mut u, &press(KeyCode::Char('e')), &mut action);
    assert_eq!(u.screen, Screen::Edit);
    assert_eq!(u.edit.id, 3);
    assert_eq!(u.edit.subject, "Eve");
    assert_eq!(u.edit.caret, 3);
    u.screen = Screen::List;
    list_key(&mut u, &press(KeyCode::Char('d')), &mut action);
    assert_eq!(u.screen, Screen::ConfirmDelete);
    confirm_key(&mut u, &press(KeyCode::Char('n')), &mut action);
    assert_eq!(u.screen, Screen::List);
    assert!(action.is_none());
    list_key(&mut u, &press(KeyCode::Char('d')), &mut action);
    confirm_key(&mut u, &press(KeyCode::Enter), &mut action);
    assert!(matches!(action, Some(Action::Delete(3))));
    list_key(&mut u, &press(KeyCode::Esc), &mut action);
    assert!(!u.open);
  }

  #[test]
  fn edit_keys_type_and_cycle() {
    let mut u = ui();
    let mut action = None;
    let press = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
    u.edit = Edit {
      is_new: false,
      id: 1,
      subject: "Ana".into(),
      predicate_idx: 0,
      object: "tea".into(),
      location: String::new(),
      agent: "main agent".into(),
      date: String::new(),
      field: 0,
      caret: 3,
    };
    u.screen = Screen::Edit;
    edit_key(&mut u, &press(KeyCode::Char('!')), &mut action);
    assert_eq!(u.edit.subject, "Ana!");
    edit_key(&mut u, &press(KeyCode::Backspace), &mut action);
    edit_key(&mut u, &press(KeyCode::Home), &mut action);
    edit_key(&mut u, &press(KeyCode::Delete), &mut action);
    assert_eq!(u.edit.subject, "na");
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    assert_eq!(FIELDS[u.edit.field], Field::Predicate);
    edit_key(&mut u, &press(KeyCode::Right), &mut action);
    assert_eq!(u.edit.predicate_idx, 1);
    edit_key(&mut u, &press(KeyCode::Left), &mut action);
    edit_key(&mut u, &press(KeyCode::Left), &mut action);
    assert_eq!(u.edit.predicate_idx, crate::memory::predicate_names().len() - 1, "wraps around");
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    assert_eq!(FIELDS[u.edit.field], Field::Location);
    for c in "Lisbon".chars() {
      edit_key(&mut u, &press(KeyCode::Char(c)), &mut action);
    }
    edit_key(&mut u, &press(KeyCode::Enter), &mut action);
    let Some(Action::Save { id: 1, unit }) = action else {
      panic!("expected a save");
    };
    assert_eq!(unit.subject, "na");
    assert_eq!(unit.location.as_deref(), Some("Lisbon"));
    assert_eq!(unit.agent, "main agent", "agent and timestamp are kept");
    assert_eq!(u.screen, Screen::List);
  }

  #[test]
  fn new_memory_form_is_prefilled_and_creates() {
    let mut u = ui();
    u.agent = "main agent".into();
    let mut action = None;
    let press = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
    list_key(&mut u, &press(KeyCode::Char('n')), &mut action);
    assert_eq!(u.screen, Screen::Edit);
    assert!(u.edit.is_new);
    assert_eq!(u.edit.agent, "main agent");
    assert_eq!(u.edit.date.len(), "2026-12-15 18:00".len(), "dated now");
    for c in "Ana".chars() {
      edit_key(&mut u, &press(KeyCode::Char(c)), &mut action);
    }
    edit_key(&mut u, &press(KeyCode::Down), &mut action); // predicate: keep the first
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    for c in "tea".chars() {
      edit_key(&mut u, &press(KeyCode::Char(c)), &mut action);
    }
    // jump to the date and type a specific one
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    edit_key(&mut u, &press(KeyCode::Down), &mut action);
    assert_eq!(FIELDS[u.edit.field], Field::Date);
    u.edit.date.clear();
    u.edit.caret = 0;
    for c in "2024-02-29 08:30".chars() {
      edit_key(&mut u, &press(KeyCode::Char(c)), &mut action);
    }
    edit_key(&mut u, &press(KeyCode::Enter), &mut action);
    let Some(Action::Create(unit)) = action else {
      panic!("expected a create");
    };
    assert_eq!(unit.subject, "Ana");
    assert_eq!(unit.object, "tea");
    assert_eq!(unit.agent, "main agent");
    assert_eq!(format_date(unit.timestamp), "2024-02-29 08:30");
    assert_eq!(u.screen, Screen::List);
  }

  #[test]
  fn dates_parse_and_bad_ones_are_refused() {
    assert_eq!(format_date(parse_date("2026-12-15 18:00").unwrap()), "2026-12-15 18:00");
    assert_eq!(format_date(parse_date("2026-12-15").unwrap()), "2026-12-15 00:00");
    assert_eq!(format_date(parse_date("2026-12-15 18:00:30").unwrap()), "2026-12-15 18:00");
    assert!(parse_date("").is_ok(), "empty means now");
    for bad in ["yesterday", "15/12/2026", "2026-13-01", "2026-12-15 25:00"] {
      assert!(parse_date(bad).is_err(), "{bad}");
    }
    let mut u = ui();
    let mut action = None;
    u.edit = Edit { is_new: true, subject: "Ana".into(), object: "tea".into(), date: "soon".into(), ..Edit::default() };
    u.screen = Screen::Edit;
    edit_key(&mut u, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut action);
    assert!(action.is_none());
    assert!(u.notice_is_error);
    assert_eq!(u.screen, Screen::Edit);
  }

  #[test]
  fn empty_subject_is_refused() {
    let mut u = ui();
    let mut action = None;
    u.edit = Edit { id: 1, subject: "  ".into(), object: "x".into(), ..Edit::default() };
    u.screen = Screen::Edit;
    edit_key(&mut u, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut action);
    assert!(action.is_none());
    assert!(u.notice_is_error);
    assert_eq!(u.screen, Screen::Edit);
  }

  #[test]
  fn row_is_colored_by_part() {
    let r = row(1, "main agent", "Ana");
    let line = colored_row(&r.unit, "en", 10);
    assert!(line.contains(&format!("{GREEN}Ana{OFF}")));
    assert!(line.contains(&format!("{BLUE}likes{OFF}")));
    assert!(line.contains(&format!("{MAGENTA}tea{OFF}")));
    assert!(line.contains("main agent"));
    let es = colored_row(&r.unit, "es", 10);
    assert!(es.contains("le gusta"), "{es}");
  }
}
