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

impl Tool for StoreMemoryTool {
  fn name(&self) -> &str {
    "store_memory"
  }

  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let subject = tool_call_args
      .get("subject")
      .and_then(|v| v.as_str())
      .map(str::trim)
      .filter(|s| !s.is_empty())
      .ok_or("Missing or invalid 'subject'")?;
    let predicate_name = tool_call_args
      .get("predicate")
      .and_then(|v| v.as_str())
      .ok_or("Missing or invalid 'predicate'")?;
    let object = tool_call_args
      .get("object")
      .and_then(|v| v.as_str())
      .map(str::trim)
      .filter(|s| !s.is_empty())
      .ok_or("Missing or invalid 'object'")?;

    // Never refuse a fact for its predicate: an unknown one is mapped to the
    // closest configured predicate (in the turn's language), and the reply says so.
    let language = crate::memory::journal::current_language().unwrap_or_default();
    let (predicate, mapped_from) = crate::memory::resolve_predicate(predicate_name, &language)?;

    // Optional fields
    let location = tool_call_args
      .get("location")
      .and_then(|v| v.as_str())
      .map(str::trim)
      .filter(|s| !s.is_empty())
      .map(str::to_string);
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
        "description": "Use this tool to store relevant memories from the latest user message that can be useful in the future. Use accurate Subject and Object. The Predicate MUST be one of the allowed values listed in its enum, written exactly as listed; never invent a predicate.",
        "parameters": {
          "type": "object",
          "properties": {
            "subject": {
              "type": "string",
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
              "type": "string",
              "description": "the person or thing that receives the action of the verb, or the value of the fact"
            },
            "location": {
              "type": "string",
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
