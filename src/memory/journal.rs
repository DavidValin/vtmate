// ------------------------------------------------------------------
//  Memory undo journal
// ------------------------------------------------------------------
//
// Every memory change made on behalf of a conversation turn (facts the
// extractor stored or refreshed, facts it forgot, and the same through the
// tools a reply called) is recorded against the history index of that turn's
// user message. When Undo removes that message from the history, the changes
// are reverted in reverse order. A change that lands late, from an extraction
// still running for a turn that was already undone, is reverted on the spot.
//
// Scopes are per thread: the code that runs a turn's tools opens one with
// `begin`, and the store records through `record` while it is alive.

use super::KnowledgeUnit;
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, OnceLock};

// API
// ------------------------------------------------------------------

/// A memory change made for a turn, with what is needed to take it back.
pub enum Change {
  Added(u64),
  Refreshed { id: u64, before: KnowledgeUnit },
  Forgot(Vec<KnowledgeUnit>),
}

/// Memory changes made on this thread while the scope is alive belong to the
/// turn of `agent` whose user message is at `user_idx` in the conversation
/// history.
pub struct TurnScope {
  _private: (),
}

pub fn begin(user_idx: usize, agent: &str, language: &str) -> TurnScope {
  let seq = {
    let mut s = state();
    s.next_seq += 1;
    s.next_seq
  };
  SCOPE.with(|c| {
    *c.borrow_mut() = Some(Scope {
      seq,
      user_idx,
      agent: agent.to_string(),
      language: language.to_string(),
    })
  });
  TurnScope { _private: () }
}

/// The language of the turn running on this thread, if a scope is open.
pub fn current_language() -> Option<String> {
  SCOPE.with(|c| c.borrow().as_ref().map(|s| s.language.clone()))
}

impl Drop for TurnScope {
  fn drop(&mut self) {
    SCOPE.with(|c| *c.borrow_mut() = None);
  }
}

/// The agent of the turn running on this thread, if a scope is open.
pub fn current_agent() -> Option<String> {
  SCOPE.with(|c| c.borrow().as_ref().map(|s| s.agent.clone()))
}

/// Revert every change made by turns whose user message is no longer part of
/// a history of `history_len` messages. Returns how many changes were reverted.
pub fn undo_from(history_len: usize) -> usize {
  let gone: Vec<Entry> = {
    let mut s = state();
    let all = std::mem::take(&mut s.entries);
    let (gone, keep): (Vec<Entry>, Vec<Entry>) =
      all.into_iter().partition(|e| e.user_idx >= history_len);
    s.entries = keep;
    for e in &gone {
      s.cancelled.insert(e.seq);
    }
    gone
  };
  let count = gone.len();
  for entry in gone.into_iter().rev() {
    revert(entry.change);
  }
  count
}

/// A new conversation: nothing earlier can be undone any more.
pub fn clear() {
  let mut s = state();
  s.entries.clear();
  s.cancelled.clear();
}

/// Called by the store after a change, on the thread that made it. Outside a
/// scope (the CLI, an undo's own revert) nothing is recorded.
pub(super) fn record(change: Change) {
  let Some((seq, user_idx)) = SCOPE.with(|c| c.borrow().as_ref().map(|s| (s.seq, s.user_idx)))
  else {
    return;
  };
  let cancelled = state().cancelled.contains(&seq);
  if cancelled {
    // The turn was undone while this change was being made: take it back.
    revert(change);
    return;
  }
  state().entries.push(Entry {
    seq,
    user_idx,
    change,
  });
}

// PRIVATE
// ------------------------------------------------------------------

#[derive(Clone)]
struct Scope {
  seq: u64,
  user_idx: usize,
  agent: String,
  language: String,
}

thread_local! {
  static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

struct Entry {
  seq: u64,
  user_idx: usize,
  change: Change,
}

#[derive(Default)]
struct State {
  entries: Vec<Entry>,
  /// Turns already undone; a change still arriving for one is reverted at once.
  cancelled: HashSet<u64>,
  next_seq: u64,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> MutexGuard<'static, State> {
  STATE
    .get_or_init(|| Mutex::new(State::default()))
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn revert(change: Change) {
  let result: anyhow::Result<()> = match change {
    Change::Added(id) => super::with_memory(|m| m.remove_many(&[id]).map(|_| ())),
    Change::Refreshed { id, before } => super::with_memory(|m| m.restore(id, before)),
    Change::Forgot(units) => (|| -> anyhow::Result<()> {
      for unit in units {
        let embedding = crate::embedding::embed_passage(&unit.embedding_text())?;
        super::with_memory(|m| m.store(unit, embedding).map(|_| ()))?;
      }
      Ok(())
    })(),
  };
  if let Err(e) = result {
    crate::log::log("warning", &format!("memory: could not revert a change on undo: {e:#}"));
  }
}
