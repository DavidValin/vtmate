// ------------------------------------------------------------------
//  Tests: store_memory / remember / forget_memory
// ------------------------------------------------------------------
//
// The other tools are tested from `tests/tools/` by including their single
// source file. These three reach into the crate (memory store, embedding
// model, settings), so they are tested here, inside the crate, against a
// temporary store (VTMATE_MEMORY_DIRECTORY) and a deterministic fake
// embedder instead of the ONNX model. One test function: the store is a
// process-wide singleton, so the scenario has to run in order.

use super::Tool;
use super::forget_memory::ForgetMemoryTool;
use super::remember::RememberTool;
use super::store_memory::StoreMemoryTool;
use serde_json::json;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Bag of words, L2-normalised, e5 prefixes dropped: shared words give a
/// small cosine distance, disjoint words a distance of 1. The words this test
/// uses get their own dimension so no hash collision can blur the distances.
fn fake_embed(text: &str) -> Vec<f32> {
  const KNOWN: &[&str] = &[
    "david", "lives", "in", "madrid", "spain", "likes", "coffee", "zebra", "quantum", "ana", "lisbon",
    "teleported", "to", "said", "is", "married", "related",
  ];
  let mut v = vec![0f32; 64];
  for word in text
    .to_lowercase()
    .split(|c: char| !c.is_alphanumeric())
    .filter(|w| !w.is_empty() && *w != "query" && *w != "passage")
  {
    let idx = match KNOWN.iter().position(|k| *k == word) {
      Some(i) => i,
      None => {
        let mut h = DefaultHasher::new();
        word.hash(&mut h);
        KNOWN.len() + (h.finish() as usize % (64 - KNOWN.len()))
      }
    };
    v[idx] += 1.0;
  }
  let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
  if norm > 0.0 {
    for x in v.iter_mut() {
      *x /= norm;
    }
  }
  v
}

#[test]
fn store_recall_and_forget_through_the_tools() {
  let dir = std::env::temp_dir().join(format!("vtmate-memory-tools-{}", uuid::Uuid::new_v4()));
  unsafe {
    std::env::set_var("VTMATE_MEMORY_DIRECTORY", &dir);
  }
  crate::embedding::install_fake_embedder(fake_embed);

  // The schema's predicate enum is the configured list.
  let schema = StoreMemoryTool::new().json_schema().unwrap();
  let allowed = schema["function"]["parameters"]["properties"]["predicate"]["enum"]
    .as_array()
    .unwrap()
    .len();
  assert_eq!(allowed, crate::memory::predicate_names().len());
  assert_eq!(StoreMemoryTool::new().name(), "store_memory");
  assert_eq!(ForgetMemoryTool::new().name(), "forget_memory");
  assert_eq!(RememberTool::new().name(), "remember");

  // Argument validation.
  assert!(StoreMemoryTool::new().handle(&json!({ "subject": "David" })).is_err());
  assert!(StoreMemoryTool::new().handle(&json!({ "subject": " ", "predicate": "likes", "object": "x" })).is_err());
  assert!(ForgetMemoryTool::new().handle(&json!({})).is_err());
  assert!(RememberTool::new().handle(&json!({})).is_err());

  // Nothing stored yet: remember says so without touching the model.
  let none = RememberTool::new().handle(&json!({ "query": "David" })).unwrap();
  assert!(none.starts_with("No stored memories"), "{none}");

  // Store, then the same fact again (case differs, a location this time).
  let stored = StoreMemoryTool::new()
    .handle(&json!({ "subject": "David", "predicate": "Lives In", "object": "Madrid" }))
    .unwrap();
  assert_eq!(stored, "Stored memory: David lives in Madrid");
  let again = StoreMemoryTool::new()
    .handle(&json!({ "subject": "david", "predicate": "lives in", "object": "madrid", "location": "Spain" }))
    .unwrap();
  assert!(again.starts_with("Already known, refreshed"), "{again}");
  StoreMemoryTool::new()
    .handle(&json!({ "subject": "David", "predicate": "likes", "object": "coffee", "timestamp": 1_700_000_000 }))
    .unwrap();
  crate::memory::with_memory(|m| {
    assert_eq!(m.len(), 2);
    assert_eq!(m.get_by_location("spain").len(), 1, "refresh added the location");
    assert_eq!(m.get_by_predicate("is home of").len(), 1, "inverse is indexed");
    Ok(())
  })
  .unwrap();

  // Recall: the matching fact comes back, the unrelated one stays out.
  let out = RememberTool::new().handle(&json!({ "query": "David lives in Madrid" })).unwrap();
  assert!(out.contains("David lives in Madrid (in Spain,"), "{out}");
  assert!(!out.contains("coffee"), "{out}");
  let none = RememberTool::new().handle(&json!({ "query": "zebra quantum" })).unwrap();
  assert!(none.starts_with("No stored memories"), "{none}");

  // An invented predicate is never refused: it maps to the closest configured
  // one (with the fake embedder, "said to" is the only one sharing a word with
  // "teleported to"), the reply says so, and the unit is stored under it.
  let mapped = StoreMemoryTool::new()
    .handle(&json!({ "subject": "Ana", "predicate": "Teleported_To", "object": "Lisbon" }))
    .unwrap();
  assert!(mapped.starts_with("Stored memory: Ana said to Lisbon (predicate 'teleported to' is not allowed, used the closest allowed one 'said to'"), "{mapped}");
  assert!(mapped.contains("allowed: "), "{mapped}");
  crate::memory::with_memory(|m| {
    assert_eq!(m.get_by_predicate("said to").len(), 1);
    assert_eq!(m.len(), 3);
    Ok(())
  })
  .unwrap();
  ForgetMemoryTool::new().handle(&json!({ "subject": "Ana" })).unwrap();

  // Undo journal: changes made inside a turn scope are reverted once that
  // turn's user message (index 7 here) is no longer in the history.
  {
    let _scope = crate::memory::journal::begin(7, "tester", "en");
    StoreMemoryTool::new()
      .handle(&json!({ "subject": "Ana", "predicate": "likes", "object": "tea" }))
      .unwrap();
    // a refresh of an existing fact, with a new location
    StoreMemoryTool::new()
      .handle(&json!({ "subject": "David", "predicate": "lives in", "object": "Madrid", "location": "Portugal" }))
      .unwrap();
    // and a forget
    ForgetMemoryTool::new()
      .handle(&json!({ "subject": "David", "predicate": "likes" }))
      .unwrap();
  }
  crate::memory::with_memory(|m| {
    assert_eq!(m.get_by_subject("Ana").len(), 1);
    assert_eq!(m.get_by_location("portugal").len(), 1);
    assert!(m.get_by_predicate("likes").len() == 1, "only Ana likes tea now");
    Ok(())
  })
  .unwrap();
  assert_eq!(crate::memory::journal::undo_from(8), 0, "turn 7 is still in a history of 8");
  assert_eq!(crate::memory::journal::undo_from(7), 3);
  crate::memory::with_memory(|m| {
    assert!(m.get_by_subject("Ana").is_empty(), "added fact removed");
    assert_eq!(m.get_by_location("spain").len(), 1, "refresh rolled back");
    assert!(m.get_by_location("portugal").is_empty());
    assert_eq!(m.get_by_object("coffee").len(), 1, "forgotten fact restored");
    assert_eq!(m.len(), 2);
    Ok(())
  })
  .unwrap();
  // A change landing after its turn was undone is reverted on the spot.
  {
    let _scope = crate::memory::journal::begin(7, "tester", "en");
    StoreMemoryTool::new()
      .handle(&json!({ "subject": "Ana", "predicate": "likes", "object": "tea" }))
      .unwrap();
    assert_eq!(crate::memory::journal::undo_from(7), 1);
    StoreMemoryTool::new()
      .handle(&json!({ "subject": "Ana", "predicate": "likes", "object": "mate" }))
      .unwrap();
  }
  crate::memory::with_memory(|m| {
    assert!(m.get_by_subject("Ana").is_empty(), "late change for an undone turn is taken back");
    Ok(())
  })
  .unwrap();
  crate::memory::journal::clear();

  // Language: a Spanish turn sees Spanish predicate names in the schema, may
  // store with them, and gets replies and recall worded in Spanish, while
  // the store keeps the canonical predicate.
  {
    let _scope = crate::memory::journal::begin(11, "tester", "es");
    let schema = StoreMemoryTool::new().json_schema().unwrap();
    let names = schema["function"]["parameters"]["properties"]["predicate"]["enum"].clone();
    assert!(names.as_array().unwrap().iter().any(|n| n == "vive en"), "{names}");
    let stored = StoreMemoryTool::new()
      .handle(&json!({ "subject": "Ana", "predicate": "Vive en", "object": "Lisboa" }))
      .unwrap();
    assert_eq!(stored, "Stored memory: Ana vive en Lisboa");
    let out = RememberTool::new().handle(&json!({ "query": "Ana lives in Lisboa" })).unwrap();
    assert!(out.contains("Ana vive en Lisboa"), "{out}");
    let forgot = ForgetMemoryTool::new()
      .handle(&json!({ "subject": "Ana", "predicate": "vive en" }))
      .unwrap();
    assert!(forgot.starts_with("Forgot 1 memory:\nAna vive en Lisboa"), "{forgot}");
  }
  crate::memory::with_memory(|m| {
    assert!(m.get_by_subject("Ana").is_empty());
    assert_eq!(m.get_by_predicate("lives in").len(), 1, "canonical name is what is stored");
    Ok(())
  })
  .unwrap();
  crate::memory::journal::clear();

  // Forget: narrowed, nothing, then everything about the subject.
  let forgot = ForgetMemoryTool::new()
    .handle(&json!({ "subject": "david", "predicate": "likes" }))
    .unwrap();
  assert!(forgot.starts_with("Forgot 1 memory:\nDavid likes coffee"), "{forgot}");
  let nothing = ForgetMemoryTool::new()
    .handle(&json!({ "subject": "nobody", "object": "x" }))
    .unwrap();
  assert!(nothing.starts_with("No stored memory matches subject 'nobody', object 'x'"), "{nothing}");
  let rest = ForgetMemoryTool::new().handle(&json!({ "subject": "David" })).unwrap();
  assert!(rest.starts_with("Forgot 1 memory:\nDavid lives in Madrid"), "{rest}");
  crate::memory::with_memory(|m| {
    assert!(m.is_empty());
    Ok(())
  })
  .unwrap();

  let _ = std::fs::remove_dir_all(&dir);
}
