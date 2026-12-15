// ------------------------------------------------------------------
//  Memory extraction
// ------------------------------------------------------------------
//
// The write side of long-term memory: after a reply, a silent background LLM
// call reads the end of the conversation and calls `store_memory` /
// `forget_memory` for the facts worth keeping (or dropping). The read side,
// recall into the system prompt, is `memory::augment_system_prompt`.

use crate::conversation::{ChatMessage, ConversationHistory};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock};

// API
// ------------------------------------------------------------------

/// After a reply: ask the LLM, on a background thread and silently, to store
/// the facts worth keeping from this turn (and forget the ones the user
/// retracted). Skipped when `[memory] enabled` is off or the model is not
/// known to take tool schemas (`llm::model_supports_tools`, checked lazily).
/// Shares the turn's interrupt value: speaking again cancels it.
pub fn spawn(
  settings: &crate::config::AgentSettings,
  conversation_history: &ConversationHistory,
  interrupt_counter: &Arc<AtomicU64>,
  my_interrupt: u64,
) {
  if !crate::memory::settings().enabled {
    return;
  }
  // Extraction is a tool call: providers that cannot carry one (anthropic-api,
  // google-api) are skipped, with one notice per agent instead of an error
  // after every turn.
  if !crate::llm::supports_tool_calling(&settings.provider) {
    static WARNED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let mut warned = WARNED
      .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    if warned.insert(settings.name.clone()) {
      crate::log::log(
        "warning",
        &format!(
          "memory: provider '{}' of agent '{}' cannot carry tool calls, so no memories are extracted from its turns",
          settings.provider, settings.name
        ),
      );
    }
    return;
  }
  let target = crate::llm::LlmTarget::from_settings(settings);
  let language = settings.language.clone();
  let agent = settings.name.clone();
  let interrupt_counter = interrupt_counter.clone();
  // The reply is in the history by now: the last turns give the extractor
  // the context to resolve "it", "there", "yes, do that". The index of the
  // user message ties the stored facts to this turn, for Undo.
  let (history_tail, user_idx): (Vec<ChatMessage>, usize) = {
    let hist = conversation_history.lock().unwrap();
    let Some(user_idx) = hist.iter().rposition(|m| m.role == "user") else {
      return;
    };
    let start = hist.len().saturating_sub(MESSAGES);
    (hist[start..].to_vec(), user_idx)
  };
  std::thread::spawn(move || {
    // Tool calls run on this thread: journal them under this turn, tagged
    // with the agent.
    let _scope = crate::memory::journal::begin(user_idx, &agent, &language);
    let rt = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .unwrap();
    rt.block_on(async {
      if !crate::llm::model_supports_tools(&target.model, &target.provider, &target.baseurl).await {
        return;
      }
      let Some(messages) = messages(&history_tail, &language) else {
        return;
      };
      let mut on_piece = |_: &str| {};
      let mut on_tool_call = |tc: &serde_json::Value| {
        let call = crate::conversation::normalize_tool_call(tc, 1, 0);
        let payload =
          serde_json::json!({ "name": call.name, "arguments": call.arguments }).to_string();
        match crate::tools::handle_tool_call(&payload) {
          Ok(result) => crate::log::log("debug", &format!("memory extraction: {result}")),
          Err(e) => crate::log::log("warning", &format!("memory extraction tool failed: {e}")),
        }
      };
      if let Err(e) = crate::llm::llama_server_stream_response_into(
        &messages,
        &target,
        interrupt_counter,
        my_interrupt,
        &mut on_piece,
        true,
        &["store_memory".to_string(), "forget_memory".to_string()],
        Some(&mut on_tool_call),
        None,
        false,
      )
      .await
      {
        crate::log::log("error", &format!("memory extraction call failed: {e}"));
      }
    });
  });
}

/// History messages handed to the memory extraction call: the latest user
/// message and its reply, plus two earlier turns for context.
pub const MESSAGES: usize = 6;
/// Longest message quoted in the extraction transcript, in characters.
pub const MAX_CHARS: usize = 1500;

/// The request for the background memory extraction call: an instruction and
/// the user's recent messages as one transcript, oldest first. Only what the
/// user said is shown, so nothing the assistant replied can be stored as a
/// fact; the facts come from the last message, the earlier ones resolve
/// references. `None` when there is no user message to extract from.
pub fn messages(history_tail: &[ChatMessage], language: &str) -> Option<Vec<ChatMessage>> {
  let spoken: Vec<&ChatMessage> = history_tail
    .iter()
    .filter(|m| m.role == "user" && !m.content.trim().is_empty())
    .collect();
  spoken.last()?;

  let mut transcript = String::new();
  for m in spoken {
    let text = m.content.trim();
    let text: String = if text.chars().count() > MAX_CHARS {
      let cut: String = text.chars().take(MAX_CHARS).collect();
      format!("{cut}…")
    } else {
      text.to_string()
    };
    transcript.push_str(m.role.as_str());
    transcript.push_str(": ");
    transcript.push_str(&text);
    transcript.push('\n');
  }

  let instruction = format!(
    "You maintain the assistant's long-term memory about the user. You will receive the user's \
     recent messages (the assistant's replies are left out: only what the user said counts, \
     never store anything the assistant said or that is not in these messages). Extract the \
     facts worth remembering from the LAST message only; use the earlier ones just to resolve \
     references (names, places, \"it\", \"there\", \"yes, do that\"). Store each fact with the \
     store_memory tool, writing subject \
     and object in {}. The predicate MUST be exactly one of these, and nothing else: {}. \
     Pick the closest one; for a plain fact about someone use a state predicate such as \
     \"is\", \"has\", \"likes\", \"lives in\" or \"works at\". If the user says a previously \
     known fact is wrong, outdated or should be forgotten, call forget_memory with its subject \
     (and predicate and object when known). Only call a tool when there is something concrete \
     to store or forget; do not answer in prose.",
    language_name(language),
    crate::memory::predicate_names_for(language).join(", ")
  );
  Some(vec![
    ChatMessage {
      role: "system".to_string(),
      content: instruction,
      ..Default::default()
    },
    ChatMessage {
      role: "user".to_string(),
      content: format!("The user's messages, oldest first:\n{transcript}"),
      ..Default::default()
    },
  ])
}

/// English name of an agent `language` code, for prompts; the code itself when unknown.
pub fn language_name(code: &str) -> String {
  let code = code.trim().to_lowercase();
  let base = code.split(['-', '_']).next().unwrap_or("");
  match base {
    "en" => "English",
    "es" => "Spanish",
    "fr" => "French",
    "de" => "German",
    "it" => "Italian",
    "pt" => "Portuguese",
    "nl" => "Dutch",
    "ca" => "Catalan",
    "eu" => "Basque",
    "gl" => "Galician",
    "ru" => "Russian",
    "uk" => "Ukrainian",
    "pl" => "Polish",
    "sv" => "Swedish",
    "da" => "Danish",
    "no" => "Norwegian",
    "fi" => "Finnish",
    "tr" => "Turkish",
    "ar" => "Arabic",
    "he" => "Hebrew",
    "hi" => "Hindi",
    "zh" => "Chinese",
    "ja" => "Japanese",
    "ko" => "Korean",
    "" => "the user's language",
    _ => return format!("the language with code '{code}'"),
  }
  .to_string()
}

// TESTS
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
  use super::*;


  fn msg(role: &str, content: &str) -> ChatMessage {
    ChatMessage {
      role: role.to_string(),
      content: content.to_string(),
      ..Default::default()
    }
  }

  #[test]
  fn transcript_has_only_user_messages_in_order() {
    let tail = vec![
      msg("user", "I moved to Madrid"),
      msg("assistant", "Nice, how is it? I hear the Prado is great."),
      msg("tool", "{\"ignored\": true}"),
      msg("user", "Great, my sister lives there too"),
      msg("assistant", ""),
    ];
    let messages = messages(&tail, "es").unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "system");
    assert!(messages[0].content.contains("in Spanish"));
    assert!(messages[0].content.contains("lives in"), "lists the allowed predicates");
    assert_eq!(messages[1].role, "user");
    assert_eq!(
      messages[1].content,
      "The user's messages, oldest first:\nuser: I moved to Madrid\nuser: Great, my sister lives there too\n"
    );
    assert!(!messages[1].content.contains("Prado"), "assistant replies never reach the extractor");
  }

  #[test]
  fn nothing_to_extract_without_a_user_message() {
    assert!(messages(&[], "en").is_none());
    assert!(messages(&[msg("assistant", "Hello")], "en").is_none());
  }

  #[test]
  fn long_messages_are_cut() {
    let long = "x".repeat(MAX_CHARS + 10);
    let messages = messages(&[msg("user", &long)], "en").unwrap();
    let line = messages[1].content.lines().nth(1).unwrap();
    assert_eq!(line.chars().count(), "user: ".len() + MAX_CHARS + 1);
    assert!(line.ends_with('…'));
  }

  #[test]
  fn language_names() {
    assert_eq!(language_name("es"), "Spanish");
    assert_eq!(language_name("pt-BR"), "Portuguese");
    assert_eq!(language_name(""), "the user's language");
    assert_eq!(language_name("xx"), "the language with code 'xx'");
  }
}
