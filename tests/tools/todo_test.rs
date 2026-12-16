use serde_json::Value;

// Minimal Tool trait required by the included source module
pub trait Tool {
  fn name(&self) -> &str;
  fn handle(
    &self,
    tool_call_args: &Value,
  ) -> Result<String, Box<dyn std::error::Error + Send + Sync>>;
  fn json_schema(&self) -> Result<Value, Box<dyn std::error::Error + Send + Sync>>;
}

// `todo.rs` resolves its storage file through `crate::util::get_user_home_path()`;
// pointing it at a scratch directory keeps this test binary off the real ~/.vtmate.
mod util {
  pub fn get_user_home_path() -> Option<std::path::PathBuf> {
    Some(std::env::temp_dir().join(format!("vtmate_todo_test_{}", std::process::id())))
  }
}

#[path = "../../src/tools/todo.rs"]
mod todo;

use self::todo::{TodoDefineTool, TodoDeleteTool, TodoGetTool, TodoSetStatusTool, TodoUpdateTool};
use serde_json::json;
use std::sync::{Mutex, MutexGuard};

/// There is one TODO list on disk, so the tests take turns: each starts by
/// defining the list it needs (which replaces whatever the previous test
/// left) and holds this lock until it is done.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn exclusive() -> MutexGuard<'static, ()> {
  ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn define(tasks: Value) -> String {
  TodoDefineTool::new()
    .handle(&json!({ "title": "Test list", "description": "a test list", "tasks": tasks }))
    .unwrap()
}

#[test]
fn define_then_get_round_trips() {
  let _lock = exclusive();
  let out = define(json!([
    { "text": "first" },
    { "text": "second", "status": "in_progress", "subtasks": [
      { "text": "nested" }
    ] }
  ]));
  assert!(out.starts_with("Test list\na test list\n"), "{out}");
  assert!(out.contains("[ ] first"));
  assert!(out.contains("[>] second"));
  assert!(out.contains("    [ ] nested"));

  let got = TodoGetTool::new().handle(&json!({})).unwrap();
  assert!(got.starts_with(&out), "todo_get starts with the same rendering:\n{got}");
  assert!(got.contains("0/2 done, 1 in progress, 1 pending"), "{got}");
}

#[test]
fn define_replaces_the_previous_list() {
  let _lock = exclusive();
  define(json!(["old task"]));
  let out = TodoDefineTool::new()
    .handle(&json!({ "title": "Another", "description": "d2", "tasks": ["new task"] }))
    .unwrap();
  assert!(out.contains("[ ] new task"));
  assert!(!out.contains("old task"));
  let got = TodoGetTool::new().handle(&json!({})).unwrap();
  assert!(got.starts_with("Another\nd2\n"), "{got}");
  assert!(!got.contains("old task"));
}

#[test]
fn define_accepts_a_stringified_tasks_array() {
  // Reproduces a real failure: a local model emitted `"tasks"` as a
  // JSON-encoded string instead of a real array (with `"status": null`,
  // which must still default to pending).
  let _lock = exclusive();
  let out = define(json!(
    "[{\"text\": \"Acquire ingredients\", \"status\": null}, {\"text\": \"Mix dough\", \"status\": null}, {\"text\": \"Bake bread\", \"status\": null}]"
  ));
  assert!(out.contains("[ ] Acquire ingredients"));
  assert!(out.contains("[ ] Mix dough"));
  assert!(out.contains("[ ] Bake bread"));
}

#[test]
fn define_accepts_bare_string_tasks() {
  // Reproduces a real failure: a local model sent "tasks" as an array of
  // plain strings instead of objects with a "text" field.
  let _lock = exclusive();
  let out = define(json!(["Gather ingredients", "Mix dough", "Knead and rest dough", "Shape and bake"]));
  assert!(out.contains("[ ] Gather ingredients"));
  assert!(out.contains("[ ] Mix dough"));
  assert!(out.contains("[ ] Knead and rest dough"));
  assert!(out.contains("[ ] Shape and bake"));
}

#[test]
fn define_accepts_a_stringified_array_of_bare_string_tasks() {
  // The two model quirks combined: "tasks" stringified AND each item a bare
  // string rather than an object.
  let _lock = exclusive();
  let out = define(json!("[\"Prepare ingredients\", \"Mix dough\", \"Bake bread\"]"));
  assert!(out.contains("[ ] Prepare ingredients"));
  assert!(out.contains("[ ] Mix dough"));
  assert!(out.contains("[ ] Bake bread"));
}

#[test]
fn define_accepts_a_stringified_subtasks_array() {
  let _lock = exclusive();
  let out = define(json!([{ "text": "parent", "subtasks": "[{\"text\": \"child\"}]" }]));
  assert!(out.contains("    [ ] child"));
}

#[test]
fn define_accepts_stringified_tasks_with_stray_guillemets() {
  // Reproduces a real failure: a local model mixed guillemets (« ») in for
  // straight double quotes partway through an otherwise normal stringified
  // array, e.g. `\"Plan interior design\", «Define room layout»`.
  let _lock = exclusive();
  let out = define(json!(
    "[\"Define floor plan\", \"Plan interior design\", «Define room layout», «Create architectural drawings\", «Obtain necessary permits\"]"
  ));
  assert!(out.contains("[ ] Define floor plan"));
  assert!(out.contains("[ ] Plan interior design"));
  assert!(out.contains("[ ] Define room layout"));
  assert!(out.contains("[ ] Create architectural drawings"));
  assert!(out.contains("[ ] Obtain necessary permits"));
}

#[test]
fn define_rejects_malformed_stringified_tasks_with_a_clear_error() {
  let _lock = exclusive();
  let err = TodoDefineTool::new()
    .handle(&json!({ "title": "t", "description": "d", "tasks": "not valid json at all" }))
    .unwrap_err();
  assert!(err.to_string().contains("'tasks' must be an array"), "{}", err);
}

#[test]
fn update_accepts_a_stringified_operations_array() {
  let _lock = exclusive();
  define(json!([]));
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": "[{\"op\": \"add\", \"path\": [], \"text\": \"one\"}]" }))
    .unwrap();
  assert!(out.contains("[ ] one"));
}

#[test]
fn update_accepts_a_stringified_path_within_an_operation() {
  let _lock = exclusive();
  define(json!([{ "text": "top" }]));
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": [ { "op": "add", "path": "[0]", "text": "sub" } ] }))
    .unwrap();
  assert!(out.contains("    [ ] sub"));
}

#[test]
fn update_adds_subtasks_under_an_existing_task() {
  // What the agent does after defining a plan: add subtasks to task 0 -
  // they must show up indented under it, in the same single list.
  let _lock = exclusive();
  define(json!(["Plan the layout", "Hire contractors"]));
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": [
      { "op": "add", "path": [0], "text": "Sketch rooms" },
      { "op": "add", "path": [0], "text": "Pick materials" }
    ] }))
    .unwrap();
  assert_eq!(
    out,
    "Test list\na test list\n\n[ ] Plan the layout\n    [ ] Sketch rooms\n    [ ] Pick materials\n[ ] Hire contractors\n"
  );
  // and the popup reads the same thing
  let doc = todo::current_doc().expect("a current list");
  assert_eq!(todo::render(&doc), out);
}

#[test]
fn set_status_updates_task() {
  let _lock = exclusive();
  define(json!([{ "text": "a task" }]));
  let out = TodoSetStatusTool::new()
    .handle(&json!({ "path": [0], "status": "done" }))
    .unwrap();
  assert!(out.contains("[x] a task"));
}

#[test]
fn set_status_rejects_invalid_status_and_missing_path() {
  let _lock = exclusive();
  define(json!([{ "text": "a task" }]));
  let err = TodoSetStatusTool::new()
    .handle(&json!({ "path": [0], "status": "not-a-status" }))
    .unwrap_err();
  assert!(err.to_string().contains("Invalid status"));
  let err = TodoSetStatusTool::new()
    .handle(&json!({ "path": [5], "status": "done" }))
    .unwrap_err();
  assert!(err.to_string().contains("No task at path"));
}

#[test]
fn update_add_edit_remove_reorder() {
  let _lock = exclusive();
  define(json!([{ "text": "one" }, { "text": "two" }]));

  // add a top-level task and a subtask of it
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": [
      { "op": "add", "path": [], "text": "three" },
      { "op": "add", "path": [2], "text": "three-a" }
    ] }))
    .unwrap();
  assert!(out.contains("[ ] three"));
  assert!(out.contains("    [ ] three-a"));

  // edit
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": [ { "op": "edit", "path": [0], "text": "one (edited)" } ] }))
    .unwrap();
  assert!(out.contains("[ ] one (edited)"));

  // reorder: move "two" (index 1) to the front
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": [ { "op": "reorder", "path": [1], "index": 0 } ] }))
    .unwrap();
  let two_pos = out.find("two").unwrap();
  let edited_pos = out.find("one (edited)").unwrap();
  assert!(two_pos < edited_pos, "expected 'two' to now come first:\n{}", out);

  // remove
  let out = TodoUpdateTool::new()
    .handle(&json!({ "operations": [ { "op": "remove", "path": [0] } ] }))
    .unwrap();
  assert!(!out.contains("[ ] two"));
}

#[test]
fn update_batch_is_atomic_on_failure() {
  let _lock = exclusive();
  define(json!([{ "text": "keep me" }]));

  let err = TodoUpdateTool::new()
    .handle(&json!({ "operations": [
      { "op": "edit", "path": [0], "text": "changed" },
      { "op": "remove", "path": [9] }
    ] }))
    .unwrap_err();
  assert!(err.to_string().contains("Operation 1"));

  let got = TodoGetTool::new().handle(&json!({})).unwrap();
  assert!(got.contains("[ ] keep me"), "edit from the failed batch must not have applied:\n{}", got);
}

#[test]
fn delete_removes_the_list_and_everything_reports_none_defined() {
  let _lock = exclusive();
  define(json!([]));
  TodoDeleteTool::new().handle(&json!({})).unwrap();
  assert!(todo::current_doc().is_none());
  for err in [
    TodoGetTool::new().handle(&json!({})).unwrap_err(),
    TodoSetStatusTool::new()
      .handle(&json!({ "path": [0], "status": "done" }))
      .unwrap_err(),
    TodoUpdateTool::new().handle(&json!({ "operations": [] })).unwrap_err(),
    TodoDeleteTool::new().handle(&json!({})).unwrap_err(),
  ] {
    assert!(err.to_string().contains("No TODO defined yet"), "{}", err);
  }
}

#[test]
fn no_tool_takes_a_title_except_define() {
  for tool in [
    TodoUpdateTool::new().json_schema().unwrap(),
    TodoGetTool::new().json_schema().unwrap(),
    TodoSetStatusTool::new().json_schema().unwrap(),
    TodoDeleteTool::new().json_schema().unwrap(),
  ] {
    let props = &tool["function"]["parameters"]["properties"];
    assert!(props.get("title").is_none(), "{}", tool["function"]["name"]);
  }
  assert_eq!(todo::TOOL_NAMES.len(), 5);
}

#[test]
fn update_accepts_path_plus_tasks_as_a_shorthand_for_adding_subtasks() {
  // What llama3.2 produced instead of operations: a parent path and a list
  // of tasks, the list even Python-quoted. Each becomes an `add` under it.
  let _lock = exclusive();
  define(json!(["Hire an architect", "Plan the floor plan"]));
  let out = TodoUpdateTool::new()
    .handle(&json!({ "path": "[0]", "tasks": "['Interview three firms', 'Sign the contract']" }))
    .unwrap();
  assert_eq!(
    out,
    "Test list\na test list\n\n[ ] Hire an architect\n    [ ] Interview three firms\n    [ ] Sign the contract\n[ ] Plan the floor plan\n"
  );
  // without a path the tasks go to the top level; `subtasks` is a synonym
  let out = TodoUpdateTool::new()
    .handle(&json!({ "subtasks": [{ "text": "Secure financing", "status": "in_progress" }] }))
    .unwrap();
  assert!(out.ends_with("[>] Secure financing\n"), "{out}");
  // neither operations nor tasks: the original error
  let err = TodoUpdateTool::new().handle(&json!({ "path": [0] })).unwrap_err();
  assert!(err.to_string().contains("'operations'"), "{err}");
}

#[test]
fn add_under_a_missing_task_explains_what_exists_and_what_path_means() {
  // The real failure: 12 operations, the 7th adding under top-level task 1
  // when only one top-level task existed at that point. The error must say
  // which indices exist and that add's path is the parent, so the model can
  // correct its operations instead of resending them.
  let _lock = exclusive();
  define(json!(["Only task"]));
  let err = TodoUpdateTool::new()
    .handle(&json!({ "operations": [
      { "op": "add", "path": [0], "text": "fine" },
      { "op": "add", "path": [1], "text": "Research designs" }
    ] }))
    .unwrap_err()
    .to_string();
  assert!(err.contains("Operation 1 (add 'Research designs') failed"), "{err}");
  assert!(err.contains("index 1 is out of range, this level has 1 task(s) (indices 0 to 0)"), "{err}");
  assert!(err.contains("'path' is the PARENT task"), "{err}");
  // atomic: the first, valid add did not apply either
  let got = TodoGetTool::new().handle(&json!({})).unwrap();
  assert!(!got.contains("fine"), "{got}");
}
