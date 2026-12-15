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
  let mut target = crate::llm::LlmTarget::from_settings(settings);
  if !settings.memory_model.trim().is_empty() {
    // a dedicated extraction model, on the agent's provider
    target.model = settings.memory_model.trim().to_string();
  }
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
      // Pre-check: a plain yes/no question the model answers far more reliably
      // than it exercises restraint during extraction. "no" means no tool call.
      if crate::memory::settings().precheck {
        let Some(check) = precheck_messages(&history_tail) else {
          return;
        };
        let mut answer = String::new();
        let mut collect = |piece: &str| answer.push_str(piece);
        if let Err(e) = crate::llm::llama_server_stream_response_into(
          &check,
          &target,
          interrupt_counter.clone(),
          my_interrupt,
          &mut collect,
          false,
          &[],
          None,
          None,
          false,
        )
        .await
        {
          crate::log::log(
            "warning",
            &format!("memory: fact pre-check failed, not extracting from this message: {e}"),
          );
          return;
        }
        let yes = answer_is_yes(&answer);
        crate::log::log(
          "debug",
          &format!(
            "memory: pre-check {} for the last message (model said: {:?})",
            if yes { "passed" } else { "found no fact to remember" },
            answer.trim().chars().take(60).collect::<String>()
          ),
        );
        if !yes {
          return;
        }
      }
      crate::log::log(
        "debug",
        &format!("memory: extracting from the user's message #{user_idx} with {}", target.model),
      );
      let mut calls = 0usize;
      let mut applied: Vec<String> = Vec::new();
      let mut refused: Vec<String> = Vec::new();
      let mut on_piece = |_: &str| {};
      let mut on_tool_call = |tc: &serde_json::Value| {
        calls += 1;
        let call = crate::conversation::normalize_tool_call(tc, 1, 0);
        let payload =
          serde_json::json!({ "name": call.name, "arguments": call.arguments }).to_string();
        // A rejected call (empty object, a question as subject...) is the model's
        // slip on a background task: it goes to the log, never to the user as an error.
        match crate::tools::handle_tool_call_quiet(&payload) {
          Ok(result) => applied.push(result),
          Err(e) => refused.push(format!("{} ({}): {e}", call.name, call.arguments)),
        }
      };
      let result = crate::llm::llama_server_stream_response_into(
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
      .await;
      match result {
        Err(e) => crate::log::log("error", &format!("memory extraction call failed: {e}")),
        Ok(()) => {
          let mut summary = format!(
            "memory: extraction of message #{user_idx} done: {calls} tool call(s), {} applied, {} refused",
            applied.len(),
            refused.len()
          );
          for line in applied.iter().chain(refused.iter()) {
            summary.push_str("\n  ");
            summary.push_str(line);
          }
          crate::log::log("debug", &summary);
        }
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

  // Earlier messages are visibly context only; facts come from the one marked
  // LAST. Without the marking, small models re-store facts from the context.
  let mut transcript = String::new();
  let count = spoken.len();
  for (i, m) in spoken.into_iter().enumerate() {
    let text = m.content.trim();
    let text: String = if text.chars().count() > MAX_CHARS {
      let cut: String = text.chars().take(MAX_CHARS).collect();
      format!("{cut}…")
    } else {
      text.to_string()
    };
    transcript.push_str(if i + 1 == count {
      "LAST (store facts from this one): "
    } else {
      "earlier (context only, already handled): "
    });
    transcript.push_str(&text);
    transcript.push('\n');
  }

  let localized = crate::memory::localized_predicates(language);
  let guide = predicate_guidance(&localized);
  let allowed: Vec<&str> = localized.iter().map(|(_, name, _)| name.as_str()).collect();
  let instruction = format!(
    "You maintain the assistant's long-term memory about the user. You will receive the user's \
     recent messages (the assistant's replies are left out: only what the user said counts, \
     never store anything the assistant said or that is not in these messages). Look at the \
     LAST message only; use the earlier ones just to resolve references (names, places, \
     \"it\", \"there\", \"yes, do that\").\n\
     \n\
     A memory is a FACT the user states about themselves, about people and things in their \
     life, or about what they did, want or decided. Store nothing else. In particular, do NOT \
     store: questions the user asks (\"do you know X?\", \"what is Y?\"), requests and \
     commands (\"tell me a joke\", \"translate this\"), \
     greetings, small talk, opinions about the assistant, or anything the user merely asks \
     about or mentions in passing. A message with no fact gets no tool call at all: then do \
     nothing and reply with nothing.\n\
     \n\
     Each fact is subject / predicate / object. The subject is the person or thing the fact is \
     about: the user themselves when they talk about themselves (their name if they have said \
     it, otherwise the word \"user\"), but when the user reports what someone else said, did, \
     wants or is, that person is the subject, never the user.{} Never a verb or a piece of the \
     sentence as subject. The object is \
     the value of the fact and carries ALL the detail the user gave: the place, the thing, the \
     amount, and every qualifier the user gave (price, time, companions, purpose). Never shorten \
     it to one generic word: keep the place and the qualifiers in the object. A message with \
     several distinct pieces of information yields several facts. Write subject and object in \
     {}. The predicate MUST be exactly one of these, and nothing else: {}.{}\n\
     \n\
     An event the user mentions (an interview, a meeting, an appointment, a trip, a deadline) \
     is stored as the event{}, with what it is for and when it is \
     inside the object, and with the timestamp argument set when the user gives a time. For a \
     wish or plan the object is the thing wished or planned in full, place included: the whole \
     \"a trip to <place>\", never just the place name. Never turn a \
     future, hoped-for or hypothetical thing into a present fact: an interview for a role \
     does not mean the user has the role; wanting to visit a place does not mean they live \
     there.{}\n\
     \n\
     Store only what the LAST message itself says. Facts from the earlier messages were \
     already stored; do not store them again, and never store anything that is not in the \
     LAST message, including anything written in these instructions. If the LAST message only \
     answers the assistant's question with a detail (a place, a date, a choice), store that \
     detail as the fact, with the full detail in the object (for example the chosen place, not \
     just \"a trip\"). A question, a request or small talk gets no tool call at all.\n\
     \n\
     If the user says a previously known fact is wrong, outdated or should be forgotten, call \
     forget_memory with its subject (and predicate and object when known). Do not answer in \
     prose.",
    guide.reported_speech,
    language_name(language),
    allowed.join(", "),
    guide.choose,
    guide.event_under,
    guide.states
  );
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

/// The pre-check request: the same user transcript with a one-word question,
/// no tools. `None` when there is no user message.
pub fn precheck_messages(history_tail: &[ChatMessage]) -> Option<Vec<ChatMessage>> {
  let spoken: Vec<&ChatMessage> = history_tail
    .iter()
    .filter(|m| m.role == "user" && !m.content.trim().is_empty())
    .collect();
  let last = spoken.last()?;
  let mut transcript = String::new();
  for m in &spoken[..spoken.len() - 1] {
    transcript.push_str("earlier: ");
    transcript.push_str(m.content.trim());
    transcript.push('\n');
  }
  transcript.push_str("LAST: ");
  transcript.push_str(last.content.trim());
  transcript.push('\n');
  Some(vec![
    ChatMessage {
      role: "system".to_string(),
      content: "You are the filter in front of an assistant's long-term memory. You will see the \
                user's recent messages; only the one marked LAST matters, the others are context. \
                Does the LAST message tell you something about the user that is worth remembering \
                later: a fact about them, a wish or plan (\"I want to visit...\", \"I would like\"), \
                a preference or taste, something they did or decided, or a fact about the people \
                and things in their life? Answer yes for any of those. Answer no when the message \
                is only a question to the assistant, a request or command (\"tell me\", \
                \"translate\"), a greeting, small talk, or an opinion about the assistant. Reply \
                with exactly one word, in English: yes or no."
        .to_string(),
      ..Default::default()
    },
    ChatMessage {
      role: "user".to_string(),
      content: transcript,
      ..Default::default()
    },
  ])
}

/// Whether a pre-check reply means "yes": the first yes/no word in the reply
/// decides, whatever markdown, quotes, newlines or a `<think>` block the model
/// wrapped it in; a few languages are accepted. No yes/no word at all counts
/// as no.
pub fn answer_is_yes(answer: &str) -> bool {
  // Skip a reasoning block, if the model emitted one despite think = false.
  let visible = match answer.rfind("</think>") {
    Some(end) => &answer[end + "</think>".len()..],
    None => answer,
  };
  for word in visible
    .to_lowercase()
    .split(|c: char| !c.is_alphabetic())
    .filter(|w| !w.is_empty())
  {
    match word {
      "yes" | "sí" | "si" | "oui" | "ja" | "sim" | "да" | "yeah" | "yep" => return true,
      "no" | "non" | "nein" | "não" | "нет" | "nope" => return false,
      _ => {}
    }
  }
  false
}

/// Sentences of the extraction instruction that name predicates. Built from
/// the configured table in the agent's language, so a renamed or removed
/// predicate is never recommended and a Spanish agent is told about
/// "vive en", not "lives in". Each sentence is empty when the predicates it
/// would mention are not configured.
#[derive(Debug, Default, PartialEq)]
pub struct PredicateGuidance {
  /// " For reported speech the predicate is ..." (leading space), or empty.
  pub reported_speech: String,
  /// " Choose the one that says ..." (leading space), or empty.
  pub choose: String,
  /// ", under X or Y" (leading comma), or empty.
  pub event_under: String,
  /// " State predicates (...) are only for ..." (leading space), or empty.
  pub states: String,
}

/// `localized` is `memory::localized_predicates(language)`: `(canonical, name, inverse)`.
pub fn predicate_guidance(localized: &[(String, String, String)]) -> PredicateGuidance {
  let name = |canonical: &str| -> Option<String> {
    localized
      .iter()
      .find(|(c, _, _)| c == canonical)
      .map(|(_, n, _)| format!("\"{n}\""))
  };
  let names = |canonicals: &[&str]| -> Vec<String> { canonicals.iter().filter_map(|c| name(c)).collect() };

  let mut g = PredicateGuidance::default();

  if let Some(said) = name("said") {
    let to = name("said to")
      .map(|s| format!(" (or {s} with the listener as object)"))
      .unwrap_or_default();
    g.reported_speech = format!(
      " For reported speech the predicate is {said}{to} and the object is what was said, in full."
    );
  }

  let mut hints: Vec<String> = Vec::new();
  if let Some(p) = name("wanted") {
    hints.push(format!("{p} for wishes and plans (\"I want to visit\", \"I would like\")"));
  }
  if let Some(p) = name("planned") {
    hints.push(format!("{p} for decided plans and scheduled events"));
  }
  let tastes = names(&["likes", "dislikes", "prefers"]);
  if !tastes.is_empty() {
    hints.push(format!("{} for tastes", tastes.join(" / ")));
  }
  let states = names(&["is", "has", "lives in", "works at"]);
  if !states.is_empty() {
    hints.push(format!("{} for plain facts about someone", states.join(" / ")));
  }
  if let Some(p) = name("heard") {
    hints.push(format!("{p} for something the user says they heard, with what they heard as the object"));
  }
  if let Some(p) = name("knows") {
    hints.push(format!("{p} only when the user says they know someone or something"));
  }
  if !hints.is_empty() {
    g.choose = format!(" Choose the one that says what the user did or feels: {}.", hints.join("; "));
  }

  let under = names(&["planned", "has"]);
  if !under.is_empty() {
    g.event_under = format!(", under {}", under.join(" or "));
  }

  let state_list = names(&["is", "has", "lives in", "works at", "owns", "is called"]);
  if !state_list.is_empty() {
    g.states = format!(
      " State predicates ({}) are only for what is true of the user right now.",
      state_list.join(", ")
    );
  }
  g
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
    assert!(messages[0].content.contains("vive en"), "lists the allowed predicates in the agent's language");
    assert!(!messages[0].content.contains("\"lives in\""), "no English predicate names for a Spanish agent");
    assert_eq!(messages[1].role, "user");
    assert_eq!(
      messages[1].content,
      "The user's messages, oldest first:\nearlier (context only, already handled): I moved to Madrid\nLAST (store facts from this one): Great, my sister lives there too\n"
    );
    assert!(!messages[0].content.contains("cheap"), "no copyable example content in the instruction");
    assert!(!messages[1].content.contains("Prado"), "assistant replies never reach the extractor");
  }

  #[test]
  fn precheck_marks_the_last_message_and_parses_answers() {
    let tail = vec![
      msg("user", "I moved to Madrid"),
      msg("assistant", "Nice!"),
      msg("user", "Do you know the Canary Islands?"),
    ];
    let check = precheck_messages(&tail).unwrap();
    assert_eq!(check.len(), 2);
    assert!(check[0].content.contains("exactly one word"));
    assert_eq!(
      check[1].content,
      "earlier: I moved to Madrid\nLAST: Do you know the Canary Islands?\n"
    );
    assert!(!check[1].content.contains("Nice"));
    assert!(precheck_messages(&[msg("assistant", "x")]).is_none());

    for yes in [
      "yes",
      "Yes.",
      "YES, it does",
      " sí",
      "Si",
      "oui",
      "**Yes**",
      "\"Yes\"",
      "\n\nYes",
      "Answer: yes",
      "<think>the user states a plan, so...</think>\nYes",
    ] {
      assert!(answer_is_yes(yes), "{yes:?}");
    }
    for no in [
      "no",
      "No.",
      "Nope",
      "",
      "The message is a question",
      "yesterday",
      "**No**, it is a question",
      "<think>yes it could be... no</think> No",
    ] {
      assert!(!answer_is_yes(no), "{no:?}");
    }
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
    assert_eq!(line.chars().count(), "LAST (store facts from this one): ".len() + MAX_CHARS + 1);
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

#[cfg(test)]
mod guidance_tests {
  use super::*;

  fn table(rows: &[(&str, &str)]) -> Vec<(String, String, String)> {
    rows.iter().map(|(c, n)| (c.to_string(), n.to_string(), String::new())).collect()
  }

  #[test]
  fn names_only_configured_predicates_in_their_wording() {
    let g = predicate_guidance(&table(&[
      ("said", "dijo"),
      ("said to", "le dijo a"),
      ("wanted", "quiso"),
      ("lives in", "vive en"),
      ("planned", "planeó"),
    ]));
    assert!(g.reported_speech.contains("\"dijo\"") && g.reported_speech.contains("\"le dijo a\""));
    assert!(g.choose.contains("\"quiso\" for wishes"));
    assert!(g.choose.contains("\"vive en\" for plain facts"));
    assert!(!g.choose.contains("likes") && !g.choose.contains("heard"), "{}", g.choose);
    assert_eq!(g.event_under, ", under \"planeó\"");
    assert_eq!(g.states, " State predicates (\"vive en\") are only for what is true of the user right now.");
    assert!(!format!("{g:?}").contains("\"wanted\""), "English names never leak into a translated table");
  }

  #[test]
  fn empty_when_nothing_relevant_is_configured() {
    let g = predicate_guidance(&table(&[("flew to", "flew to"), ("met with", "met with")]));
    assert_eq!(g, PredicateGuidance::default());
    let full = messages(&[ChatMessage { role: "user".into(), content: "x".into(), ..Default::default() }], "en").unwrap();
    assert!(full[0].content.contains("\"heard\" for something the user says they heard"), "defaults are all there in English");
  }
}
