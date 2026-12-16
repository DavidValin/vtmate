// ------------------------------------------------------------------
//  Tool: Store memory
// ------------------------------------------------------------------
//
// Lets the LLM save one fact as a knowledge unit. The predicate must be one
// of the configured ones ([predicates] in the settings file, or
// `memory::DEFAULT_PREDICATES`): the tool schema's enum is generated from
// them and the inverse is filled in from the same table.

use super::Tool;
use crate::memory::KnowledgeUnit;
use serde_json::Value;
use serde_json::json;
use std::time::SystemTime;

// API
// ------------------------------------------------------------------

pub struct StoreMemoryTool;

// PRIVATE
// ------------------------------------------------------------------

impl StoreMemoryTool {
  pub fn new() -> Self {
    StoreMemoryTool
  }
}

/// A tool argument as trimmed text: strings as they are, numbers and booleans
/// printed, arrays joined with ", ". `None` for missing, null, empty, a
/// placeholder a model writes instead of leaving a field out ("none",
/// "unknown", "n/a"), or anything else.
fn arg_text(value: Option<&Value>) -> Option<String> {
  let text = match value? {
    Value::String(s) => s.trim().to_string(),
    Value::Number(n) => n.to_string(),
    Value::Bool(b) => b.to_string(),
    Value::Array(items) => items
      .iter()
      .filter_map(|v| arg_text(Some(v)))
      .collect::<Vec<_>>()
      .join(", "),
    _ => return None,
  };
  const PLACEHOLDERS: &[&str] = &[
    "none", "null", "nil", "n/a", "na", "unknown", "nothing", "undefined", "-", "?",
    "ninguno", "ninguna", "nada", "desconocido", "desconocida",
  ];
  if text.is_empty() || PLACEHOLDERS.contains(&text.to_lowercase().as_str()) {
    return None;
  }
  Some(text)
}

impl Tool for StoreMemoryTool {
  fn name(&self) -> &str {
    "store_memory"
  }

  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Models hand back numbers, booleans or short lists where a string was
    // asked for ("object": 30, "object": ["tea", "coffee"]): all of those are
    // text to us. Only a missing, null or empty value is an error.
    // Models sometimes rename a field ("value" for the object, "who" for the
    // subject): the obvious aliases are accepted before giving up.
    let first_present = |keys: &[&str]| {
      keys
        .iter()
        .find_map(|k| arg_text(tool_call_args.get(*k)))
    };
    let subject = first_present(&["subject", "who", "person", "entity", "name"])
      .ok_or("Missing or empty 'subject': the person or thing the fact is about")?;
    let subject = subject.as_str();
    let predicate_name = first_present(&["predicate", "relation", "verb"])
      .ok_or("Missing or empty 'predicate': pick one of the allowed values")?;
    let predicate_name = predicate_name.as_str();
    let object = first_present(&["object", "value", "target", "detail", "what", "content"]).ok_or(
      "Missing or empty 'object': the value of the fact (what is liked, where, who...), never leave it out",
    )?;
    let object = object.as_str();

    // Questions and requests are not facts, however they were sliced up.
    if let Some(reason) = crate::memory::reject_non_fact(subject, object) {
      return Err(format!(
        "Not stored: {reason}. Only store facts the user states about themselves or their world; \
         a question, request or greeting gets no store_memory call."
      ).into());
    }

    // Never refuse a fact for its predicate: an unknown one is mapped to the
    // closest configured predicate (in the turn's language), and the reply says so.
    let language = crate::memory::journal::current_language().unwrap_or_default();
    let (predicate, mapped_from) = crate::memory::resolve_predicate(predicate_name, &language)?;

    // Optional fields
    let location = arg_text(tool_call_args.get("location"));
    let timestamp = match tool_call_args.get("timestamp") {
      Some(v) => {
        let secs = v.as_i64().ok_or("Invalid 'timestamp'")?;
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs.max(0) as u64)
      }
      None => SystemTime::now(),
    };

    let unit = KnowledgeUnit {
      subject: subject.to_string(),
      predicate: predicate.clone(),
      object: object.to_string(),
      location,
      timestamp,
      // The agent whose turn is running this tool (empty outside a turn).
      agent: crate::memory::journal::current_agent().unwrap_or_default(),
    };

    // Embed and persist through the process-wide store
    let shown = crate::memory::display_predicate(&predicate.name, &language);
    let fact = format!("{} {} {}", subject, shown, object);
    let note = match mapped_from {
      Some(original) => format!(
        " (predicate '{}' is not allowed, used the closest allowed one '{}'; allowed: {})",
        original,
        shown,
        crate::memory::predicate_names_for(&language).join(", ")
      ),
      None => String::new(),
    };
    Ok(match crate::memory::remember_unit(unit)? {
      crate::memory::Stored::New(_) => format!("Stored memory: {fact}{note}"),
      crate::memory::Stored::Refreshed { .. } => {
        format!("Already known, refreshed instead of duplicating: {fact}{note}")
      }
    })
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "store_memory",
        "description": "Use this tool to store relevant memories from the latest user message that can be useful in the future. Every call needs all three of subject, predicate and object: subject is who or what the fact is about, object is the value of the fact (what is liked, where, who, how much) and must never be empty. The Predicate MUST be one of the allowed values listed in its enum, written exactly as listed; never invent a predicate.",
        "parameters": {
          "type": "object",
          "properties": {
            "subject": {
              "type": ["string", "number"],
              "description": "the person or thing performing the action, or that the fact is about."
            },
            "predicate": {
              "type": "string",
              "description": "the verb or relation",
              "enum": crate::memory::predicate_names_for(
                &crate::memory::journal::current_language().unwrap_or_default()
              )
            },
            "object": {
              "type": ["string", "number", "boolean", "array"],
              "description": "the person or thing that receives the action of the verb, or the value of the fact (a place, a name, a thing, an amount). Required, never empty."
            },
            "location": {
              "type": ["string", "number"],
              "description": "optional location if its specified or inferred from the message"
            },
            "timestamp": {
              "type": "integer",
              "description": "optional unix timestamp (seconds) if its specified or inferred from the message"
            }
          },
          "required": [
            "subject",
            "predicate",
            "object"
          ]
        }
      }
    }))
  }
}
