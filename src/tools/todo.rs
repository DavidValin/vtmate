// ------------------------------------------------------------------
//  Tool: TODO lists
//
//  Named, persisted checklists at ~/.vtmate/todos/<slug>.json so the agent
//  can define a plan, work through it across turns, and resume an
//  in-progress one after a restart. Every tool call reads the relevant file
//  fresh, mutates it, and writes it back atomically (tmp file + rename) —
//  there is no in-memory cache, so these tools stay stateless the same way
//  the rest of src/tools/ is; disk is the only state.
// ------------------------------------------------------------------

use super::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

// API
// ------------------------------------------------------------------

pub struct TodoDefineTool;
pub struct TodoUpdateTool;
pub struct TodoGetTool;
pub struct TodoSetStatusTool;
pub struct TodoDeleteTool;

impl TodoDefineTool {
  pub fn new() -> Self {
    TodoDefineTool
  }
}
impl TodoUpdateTool {
  pub fn new() -> Self {
    TodoUpdateTool
  }
}
impl TodoGetTool {
  pub fn new() -> Self {
    TodoGetTool
  }
}
impl TodoSetStatusTool {
  pub fn new() -> Self {
    TodoSetStatusTool
  }
}
impl TodoDeleteTool {
  pub fn new() -> Self {
    TodoDeleteTool
  }
}

/// The todo_* tool names, registered together under the single "to-do"
/// alias in an agent's `tools=` line - see `config::parse_tools`. They all
/// act on the one TODO list there is (see `todo_path`).
pub const TOOL_NAMES: [&str; 5] = [
  "todo_define",
  "todo_update",
  "todo_get",
  "todo_set_status",
  "todo_delete",
];

/// The TODO list as stored on disk: title + description (both agent-supplied,
/// shown by the `t` popup) plus its tasks. There is exactly one: a new
/// `todo_define` replaces it, so the agent and the popup can never disagree
/// about which list is meant.
#[derive(Serialize, Deserialize)]
pub(crate) struct TodoDoc {
  title: String,
  #[serde(default)]
  description: String,
  #[serde(default)]
  tasks: Vec<TodoItem>,
}

/// The TODO list, if one has been defined - what the live `t` popup shows.
pub(crate) fn current_doc() -> Option<TodoDoc> {
  load_doc().ok()
}

/// Render a doc as `[ ]`/`[>]`/`[x]` checklist text, title and description
/// first — shared by every tool's return value and the `t` popup, so both
/// surfaces show the same thing.
pub(crate) fn render(doc: &TodoDoc) -> String {
  let mut out = format!("{}\n{}\n\n", doc.title, doc.description);
  render_items(&doc.tasks, 0, &mut out);
  out
}

// PRIVATE
// ------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TodoStatus {
  Pending,
  InProgress,
  Done,
}

impl TodoStatus {
  fn marker(&self) -> &'static str {
    match self {
      TodoStatus::Pending => " ",
      TodoStatus::InProgress => ">",
      TodoStatus::Done => "x",
    }
  }

  fn as_str(&self) -> &'static str {
    match self {
      TodoStatus::Pending => "pending",
      TodoStatus::InProgress => "in_progress",
      TodoStatus::Done => "done",
    }
  }

  fn parse(s: &str) -> Result<Self, String> {
    match s {
      "pending" => Ok(TodoStatus::Pending),
      "in_progress" => Ok(TodoStatus::InProgress),
      "done" => Ok(TodoStatus::Done),
      other => Err(format!(
        "Invalid status '{}': expected 'pending', 'in_progress', or 'done'",
        other
      )),
    }
  }
}

#[derive(Clone, Serialize, Deserialize)]
struct TodoItem {
  text: String,
  status: TodoStatus,
  #[serde(default)]
  subtasks: Vec<TodoItem>,
}

fn render_items(items: &[TodoItem], depth: usize, out: &mut String) {
  for item in items {
    out.push_str(&"    ".repeat(depth));
    out.push_str(&format!("[{}] {}\n", item.status.marker(), item.text));
    render_items(&item.subtasks, depth + 1, out);
  }
}

fn count_statuses(items: &[TodoItem], counts: &mut (usize, usize, usize)) {
  for item in items {
    match item.status {
      TodoStatus::Pending => counts.0 += 1,
      TodoStatus::InProgress => counts.1 += 1,
      TodoStatus::Done => counts.2 += 1,
    }
    count_statuses(&item.subtasks, counts);
  }
}

fn progress_summary(doc: &TodoDoc) -> String {
  let mut counts = (0usize, 0usize, 0usize);
  count_statuses(&doc.tasks, &mut counts);
  let total = counts.0 + counts.1 + counts.2;
  format!(
    "{}/{} done, {} in progress, {} pending",
    counts.2, total, counts.1, counts.0
  )
}

// Storage
// ------------------------------------------------------------------

fn todo_path() -> Result<PathBuf, String> {
  let home = crate::util::get_user_home_path().ok_or("Could not determine home directory")?;
  Ok(home.join(".vtmate").join("todo.json"))
}

const NO_TODO: &str = "No TODO defined yet. Use todo_define to create one.";

fn load_doc() -> Result<TodoDoc, String> {
  let path = todo_path()?;
  let content = fs::read_to_string(&path).map_err(|_| NO_TODO.to_string())?;
  serde_json::from_str(&content).map_err(|e| format!("Failed to parse the TODO: {}", e))
}

fn write_atomically(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
  let tmp = path.with_extension("json.tmp");
  {
    let mut f = fs::File::create(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
  }
  fs::rename(&tmp, path)
}

fn save_doc(doc: &TodoDoc) -> Result<(), String> {
  let path = todo_path()?;
  if let Some(dir) = path.parent() {
    fs::create_dir_all(dir).map_err(|e| format!("Failed to create the TODO directory: {}", e))?;
  }
  let contents = serde_json::to_string_pretty(doc)
    .map_err(|e| format!("Failed to serialize the TODO: {}", e))?;
  write_atomically(&path, &contents).map_err(|e| format!("Failed to write the TODO: {}", e))
}

fn delete_doc() -> Result<(), String> {
  let path = todo_path()?;
  fs::remove_file(&path).map_err(|_| NO_TODO.to_string())
}

// Tree navigation, addressed by an array of 0-based indices (e.g. [1, 0] =
// subtask 0 of top-level task 1).
// ------------------------------------------------------------------

fn get_item_mut<'a>(tasks: &'a mut [TodoItem], path: &[usize]) -> Result<&'a mut TodoItem, String> {
  let (&idx, rest) = path
    .split_first()
    .ok_or("'path' must not be empty".to_string())?;
  let count = tasks.len();
  let item = tasks.get_mut(idx).ok_or_else(|| match count {
    0 => format!("No task at path {:?}: this level has no tasks yet", path),
    n => format!(
      "No task at path {:?}: index {} is out of range, this level has {} task(s) (indices 0 to {})",
      path,
      idx,
      n,
      n - 1
    ),
  })?;
  if rest.is_empty() {
    Ok(item)
  } else {
    get_item_mut(&mut item.subtasks, rest)
  }
}

/// The sibling list `parent_path` addresses: the root list if empty, else
/// the subtasks of the item at that path.
fn get_container_mut<'a>(
  tasks: &'a mut Vec<TodoItem>,
  parent_path: &[usize],
) -> Result<&'a mut Vec<TodoItem>, String> {
  if parent_path.is_empty() {
    Ok(tasks)
  } else {
    Ok(&mut get_item_mut(tasks, parent_path)?.subtasks)
  }
}

/// Some local models mix in typographic quote characters (guillemets, curly
/// quotes) where a stringified JSON blob needs a plain `"` - seen in
/// practice as `«status»` and `«Define room layout»` alongside otherwise
/// normal `\"...\"` items in the same array. Only ever applied to a string
/// we're about to reparse as JSON (see `value_as_array`), never to an
/// already-valid native JSON value, so it can't mangle legitimate content.
fn normalize_quote_chars(s: &str) -> String {
  s.replace(['«', '»', '\u{201C}', '\u{201D}'], "\"")
}

/// Some local models stringify a nested array argument instead of emitting
/// real JSON for it (seen in practice: `"tasks": "[{...}, {...}]"` instead
/// of `"tasks": [...]`, at any depth including "subtasks" and "operations").
/// Accept both: a real array is used as-is, a JSON-encoded string is parsed
/// (after normalizing stray typographic quotes).
fn value_as_array(v: &Value) -> Option<Vec<Value>> {
  match v {
    Value::Array(arr) => Some(arr.clone()),
    Value::String(s) => serde_json::from_str::<Vec<Value>>(s)
      .or_else(|_| serde_json::from_str::<Vec<Value>>(&normalize_quote_chars(s)))
      // last resort: a Python-style list, `['a', 'b']` (seen from llama3.2)
      .or_else(|_| serde_json::from_str::<Vec<Value>>(&s.replace('\'', "\"")))
      .ok(),
    _ => None,
  }
}

fn get_array(args: &Value, key: &str) -> Result<Vec<Value>, String> {
  match args.get(key) {
    Some(v) => value_as_array(v).ok_or_else(|| {
      format!(
        "'{}' must be an array (or a JSON-encoded array string)",
        key
      )
    }),
    None => Err(format!("Missing '{}' argument", key)),
  }
}

fn parse_path(tool_call_args: &Value) -> Result<Vec<usize>, String> {
  get_array(tool_call_args, "path")?
    .iter()
    .map(|v| {
      v.as_u64()
        .map(|n| n as usize)
        .ok_or_else(|| "'path' must be an array of non-negative integers".to_string())
    })
    .collect()
}

/// A `path` field inside one `todo_update` operation — same leniency as
/// `parse_path`, but as a serde `deserialize_with` since operations are
/// deserialized as a batch via `Operation`'s derive.
fn parse_operation_path<'de, D>(deserializer: D) -> Result<Vec<usize>, D::Error>
where
  D: serde::de::Deserializer<'de>,
{
  let v = Value::deserialize(deserializer)?;
  value_as_array(&v)
    .ok_or_else(|| {
      serde::de::Error::custom("'path' must be an array (or a JSON-encoded array string)")
    })?
    .iter()
    .map(|item| {
      item.as_u64().map(|n| n as usize).ok_or_else(|| {
        serde::de::Error::custom("'path' must be an array of non-negative integers")
      })
    })
    .collect()
}

fn parse_task(v: &Value) -> Result<TodoItem, String> {
  // A bare string (`"tasks": ["Gather ingredients", "Mix dough"]`) is a
  // reasonable shorthand a model reaches for when a task has no status or
  // subtasks yet - accepted as just that task's text, defaulting the rest.
  if let Some(text) = v.as_str() {
    return Ok(TodoItem {
      text: text.to_string(),
      status: TodoStatus::Pending,
      subtasks: Vec::new(),
    });
  }
  let text = v
    .get("text")
    .and_then(|x| x.as_str())
    .ok_or("Each task requires a 'text' field")?
    .to_string();
  let status = match v.get("status").and_then(|x| x.as_str()) {
    Some(s) => TodoStatus::parse(s)?,
    None => TodoStatus::Pending,
  };
  let subtasks = match v.get("subtasks").and_then(value_as_array) {
    Some(arr) => arr.iter().map(parse_task).collect::<Result<Vec<_>, _>>()?,
    None => Vec::new(),
  };
  Ok(TodoItem {
    text,
    status,
    subtasks,
  })
}

// todo_update operations
// ------------------------------------------------------------------

#[derive(Deserialize)]
struct Operation {
  op: String,
  #[serde(default, deserialize_with = "parse_operation_path")]
  path: Vec<usize>,
  text: Option<String>,
  status: Option<String>,
  index: Option<usize>,
}

fn apply_operation(tasks: &mut Vec<TodoItem>, op_idx: usize, op: &Operation) -> Result<(), String> {
  let what = match &op.text {
    Some(text) => format!("{} '{}'", op.op, text),
    None => op.op.clone(),
  };
  let wrap = |e: String| format!("Operation {} ({}) failed: {}", op_idx, what, e);
  match op.op.as_str() {
    "add" => {
      let text = op
        .text
        .clone()
        .ok_or_else(|| wrap("'add' requires 'text'".to_string()))?;
      let status = match &op.status {
        Some(s) => TodoStatus::parse(s).map_err(wrap)?,
        None => TodoStatus::Pending,
      };
      let container = get_container_mut(tasks, &op.path).map_err(|e| {
        wrap(format!(
          "{}. For 'add', 'path' is the PARENT task to add under ([] for a new top-level task), not the position of the new task; a task must exist before subtasks are added under it",
          e
        ))
      })?;
      let insert_at = op.index.unwrap_or(container.len()).min(container.len());
      container.insert(
        insert_at,
        TodoItem {
          text,
          status,
          subtasks: Vec::new(),
        },
      );
      Ok(())
    }
    "edit" => {
      let text = op
        .text
        .clone()
        .ok_or_else(|| wrap("'edit' requires 'text'".to_string()))?;
      let item = get_item_mut(tasks, &op.path).map_err(wrap)?;
      item.text = text;
      Ok(())
    }
    "remove" => {
      let (&idx, parent_path) = op
        .path
        .split_last()
        .ok_or_else(|| wrap("'remove' requires a non-empty 'path'".to_string()))?;
      let container = get_container_mut(tasks, parent_path).map_err(wrap)?;
      if idx >= container.len() {
        return Err(wrap(format!("No task at path {:?}", op.path)));
      }
      container.remove(idx);
      Ok(())
    }
    "reorder" => {
      let new_index = op
        .index
        .ok_or_else(|| wrap("'reorder' requires 'index'".to_string()))?;
      let (&idx, parent_path) = op
        .path
        .split_last()
        .ok_or_else(|| wrap("'reorder' requires a non-empty 'path'".to_string()))?;
      let container = get_container_mut(tasks, parent_path).map_err(wrap)?;
      if idx >= container.len() {
        return Err(wrap(format!("No task at path {:?}", op.path)));
      }
      let item = container.remove(idx);
      container.insert(new_index.min(container.len()), item);
      Ok(())
    }
    other => Err(wrap(format!("Unknown operation '{}'", other))),
  }
}

// Tool impls
// ------------------------------------------------------------------

impl Tool for TodoDefineTool {
  fn name(&self) -> &str {
    "todo_define"
  }

  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let title = tool_call_args
      .get("title")
      .and_then(|v| v.as_str())
      .ok_or("Missing 'title' argument")?
      .to_string();
    let description = tool_call_args
      .get("description")
      .and_then(|v| v.as_str())
      .ok_or("Missing 'description' argument")?
      .to_string();
    let tasks_val = get_array(tool_call_args, "tasks")?;
    let tasks = tasks_val
      .iter()
      .map(parse_task)
      .collect::<Result<Vec<_>, _>>()?;

    let doc = TodoDoc {
      title,
      description,
      tasks,
    };
    save_doc(&doc)?;
    Ok(render(&doc))
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "todo_define",
        "description": "Define the TODO list: a title, a description, and its initial tasks (which may have nested subtasks). There is only one TODO list; this replaces any existing one, so to continue the current list use todo_update or todo_set_status instead.",
        "parameters": {
          "type": "object",
          "properties": {
            "title": { "type": "string", "description": "Short name for this TODO list" },
            "description": { "type": "string", "description": "Short description of what this TODO list is for" },
            "tasks": {
              "type": "array",
              "description": "Initial top-level tasks. Each item is either a plain string (just that task's text, status defaults to 'pending') or an object with 'text' and optionally 'status'/'subtasks'.",
              "items": {
                "type": "object",
                "properties": {
                  "text": { "type": "string", "description": "The task's text" },
                  "status": { "type": "string", "enum": ["pending", "in_progress", "done"], "description": "Defaults to 'pending' if omitted" },
                  "subtasks": { "type": "array", "description": "Nested subtasks, each with the same shape as a task (a plain string, or text/optional status/optional subtasks)" }
                },
                "required": ["text"]
              }
            }
          },
          "required": ["title", "description", "tasks"]
        }
      }
    }))
  }
}

impl Tool for TodoUpdateTool {
  fn name(&self) -> &str {
    "todo_update"
  }

  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let operations_val = match get_array(tool_call_args, "operations") {
      Ok(ops) => ops,
      // Shorthand a model reaches for instead of operations: `tasks` (or
      // `subtasks`) to add, under the task at `path` when given, else at the
      // top level - the same as one `add` operation per item.
      Err(no_operations) => {
        let items = get_array(tool_call_args, "tasks")
          .or_else(|_| get_array(tool_call_args, "subtasks"))
          .map_err(|_| no_operations)?;
        let path = match tool_call_args.get("path") {
          Some(_) => parse_path(tool_call_args)?,
          None => Vec::new(),
        };
        items
          .iter()
          .map(|item| {
            let task = parse_task(item)?;
            Ok(json!({ "op": "add", "path": path, "text": task.text, "status": task.status.as_str() }))
          })
          .collect::<Result<Vec<Value>, String>>()?
      }
    };
    let operations: Vec<Operation> = operations_val
      .into_iter()
      .map(serde_json::from_value)
      .collect::<Result<_, _>>()
      .map_err(|e| format!("Invalid operation: {}", e))?;

    let doc = load_doc()?;
    let mut tasks = doc.tasks.clone();
    // Applied to a clone, saved only once every operation has succeeded — an
    // update batch is all-or-nothing, so a failing operation never leaves the
    // list half-changed.
    for (i, op) in operations.iter().enumerate() {
      apply_operation(&mut tasks, i, op)?;
    }
    let new_doc = TodoDoc {
      title: doc.title,
      description: doc.description,
      tasks,
    };
    save_doc(&new_doc)?;
    Ok(render(&new_doc))
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "todo_update",
        "description": "Apply an ordered list of operations to the TODO list's tasks, addressed by tree position. Applied atomically: if any operation fails, nothing is changed.",
        "parameters": {
          "type": "object",
          "properties": {
            "operations": {
              "type": "array",
              "description": "Operations applied in order. Each is an OBJECT (never a bare array or string) of the form {op, path, text?, status?, index?}: op is 'add'|'edit'|'remove'|'reorder'; path is an array of 0-based indices, e.g. [1, 0] = subtask 0 of top-level task 1. 'add': path is the PARENT path ([] for a new top-level task), text is required, status optional (default 'pending'), index optional insert position (default: append). 'edit': path + text (required). 'remove': path (required). 'reorder': path + index, the new position among its current siblings (both required). Example adding one top-level task and one subtask of it: [{\"op\": \"add\", \"path\": [], \"text\": \"Buy groceries\"}, {\"op\": \"add\", \"path\": [0], \"text\": \"Get milk\"}]",
              "items": { "type": "object" }
            }
          },
          "required": ["operations"]
        }
      }
    }))
  }
}

impl Tool for TodoGetTool {
  fn name(&self) -> &str {
    "todo_get"
  }

  fn handle(
    &self,
    _tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let doc = load_doc()?;
    Ok(format!("{}\n{}\n", render(&doc), progress_summary(&doc)))
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "todo_get",
        "description": "Get the full contents of the TODO list, with a progress summary. Call this first when work might already be tracked, to resume it instead of redefining it.",
        "parameters": { "type": "object", "properties": {} }
      }
    }))
  }
}

impl Tool for TodoSetStatusTool {
  fn name(&self) -> &str {
    "todo_set_status"
  }

  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let path = parse_path(tool_call_args)?;
    let status_str = tool_call_args
      .get("status")
      .and_then(|v| v.as_str())
      .ok_or("Missing 'status' argument")?;
    let status = TodoStatus::parse(status_str)?;

    let mut doc = load_doc()?;
    {
      let item = get_item_mut(&mut doc.tasks, &path)?;
      item.status = status;
    }
    save_doc(&doc)?;
    Ok(render(&doc))
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "todo_set_status",
        "description": "Set one task's status in the TODO list: 'pending', 'in_progress', or 'done'.",
        "parameters": {
          "type": "object",
          "properties": {
            "path": {
              "type": "array",
              "description": "0-based tree position, e.g. [1, 0] = subtask 0 of top-level task 1",
              "items": { "type": "integer" }
            },
            "status": { "type": "string", "enum": ["pending", "in_progress", "done"] }
          },
          "required": ["path", "status"]
        }
      }
    }))
  }
}

impl Tool for TodoDeleteTool {
  fn name(&self) -> &str {
    "todo_delete"
  }

  fn handle(
    &self,
    _tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    delete_doc()?;
    Ok("Deleted the TODO list.".to_string())
  }

  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    Ok(json!({
      "type": "function",
      "function": {
        "name": "todo_delete",
        "description": "Delete the TODO list entirely.",
        "parameters": { "type": "object", "properties": {} }
      }
    }))
  }
}
