// ------------------------------------------------------------------
//  Tool: Forget memory
// ------------------------------------------------------------------
//
// Lets the LLM delete stored knowledge units the user says are wrong,
// outdated or unwanted: everything about a subject, or only the units with a
// given predicate and/or object (exact, case-insensitive matches).

use super::Tool;
use crate::memory::Memory;
use serde_json::Value;
use serde_json::json;

// API
// ------------------------------------------------------------------

pub struct ForgetMemoryTool;

// PRIVATE
// ------------------------------------------------------------------

impl ForgetMemoryTool {
  pub fn new() -> Self {
    ForgetMemoryTool
  }
}

impl Tool for ForgetMemoryTool {
  fn name(&self) -> &str {
    "forget_memory"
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
    let optional = |key: &str| {
      tool_call_args
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    };
    // The model names predicates in its language; the store keeps canonical ones.
    let canonical = optional("predicate")
      .map(|p| {
        crate::memory::canonical_from_any(p)
          .map(|c| c.name)
          .unwrap_or_else(|| p.to_string())
      });
    let predicate = canonical.as_deref();
    let object = optional("object");
    let language = crate::memory::journal::current_language().unwrap_or_default();

    let removed = crate::memory::forget_units(subject, predicate, object)?;
    if removed.is_empty() {
      return Ok(format!(
        "No stored memory matches subject '{}'{}{}.",
        subject,
        predicate.map(|p| format!(", predicate '{p}'")).unwrap_or_default(),
        object.map(|o| format!(", object '{o}'")).unwrap_or_default()
      ));
    }
    Ok(format!(
      "Forgot {} memor{}:\n{}",
      removed.len(),
      if removed.len() == 1 { "y" } else { "ies" },
      Memory::build_context_in(&removed, &language)
    ))
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "forget_memory",
        "description": "Delete stored memories that the user says are wrong, outdated or should not be kept. Give the subject exactly as remembered and, to narrow it down, the predicate and object of the memory to forget; without them every memory about the subject is deleted.",
        "parameters": {
          "type": "object",
          "properties": {
            "subject": {
              "type": "string",
              "description": "the subject of the memories to forget, as it was stored"
            },
            "predicate": {
              "type": "string",
              "description": "optional: only forget memories with this predicate",
              "enum": crate::memory::predicate_names_for(
                &crate::memory::journal::current_language().unwrap_or_default()
              )
            },
            "object": {
              "type": "string",
              "description": "optional: only forget memories with this object"
            }
          },
          "required": [
            "subject"
          ]
        }
      }
    }))
  }
}
