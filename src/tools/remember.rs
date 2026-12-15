// ------------------------------------------------------------------
//  Tool: Remember
// ------------------------------------------------------------------

use super::Tool;
use crate::memory::Memory;
use serde_json::Value;
use serde_json::json;

// API
// ------------------------------------------------------------------

pub struct RememberTool;

// PRIVATE
// ------------------------------------------------------------------

impl RememberTool {
  pub fn new() -> Self {
    RememberTool
  }
}

impl Tool for RememberTool {
  fn name(&self) -> &str {
    "remember"
  }

  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Validation handled in tools.rs
    // Extract query string
    let query = tool_call_args
      .get("query")
      .and_then(|v| v.as_str())
      .ok_or("Missing or invalid 'query'")?;

    // Same relevance-filtered recall the system prompt uses, a little wider.
    let agent = crate::memory::journal::current_agent().unwrap_or_default();
    let recalled = crate::memory::recall_text(query, 5, &agent)?;
    if recalled.is_empty() {
      return Ok("No stored memories are relevant to this query.".to_string());
    }
    let units: Vec<_> = recalled.into_iter().map(|r| r.unit).collect();
    let language = crate::memory::journal::current_language().unwrap_or_default();
    Ok(Memory::build_context_in(&units, &language))
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "remember",
        "description": "Retrieves relevant memories based on a query",
        "parameters": {
          "type": "object",
          "properties": {
            "query": {
              "type": "string"
            }
          },
          "required": [
            "query"
          ]
        }
      }
    }))
  }
}
