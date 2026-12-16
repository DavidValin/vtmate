// ------------------------------------------------------------------
//  Memory
// ------------------------------------------------------------------
//
// Long-term memory: knowledge units (subject / predicate / object, optional
// location, timestamp), each with a sentence embedding from `embedding.rs`.
// Everything is binary on disk, under `~/.vtmate/memory/`:
//
//   store/                 sled database
//     units                id (u64 BE)              -> bincode(KnowledgeUnit)
//     embeddings           id (u64 BE)              -> f32 little-endian bytes
//     idx_subject          lower(value) 0x00 id BE  -> (empty)   exact lookups,
//     idx_predicate        ...                                   case-insensitive,
//     idx_object           ...                                   prefix scan per
//     idx_location         ...                                   value
//     meta                 "next_id" -> u64 BE, "dim" -> u64 BE
//   index.hnsw.graph       HNSW graph over the embeddings (hnsw_rs dump), cosine
//   index.hnsw.data        distance; reloaded at open, rebuilt from `embeddings`
//                          when missing or out of step with `units`
//   embedding-model/       ONNX model + tokenizer (assets.rs)
//
// The store is opened once per process (`with_memory`); sled holds an exclusive
// lock, so a second vtmate process cannot open it while the first runs. The
// process that owns it also owns the daemon socket, and `--import-memories`
// from another terminal is executed by it over ipc (daemon::server).

use crossbeam_channel::Sender;
use hnsw_rs::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

// API
// ------------------------------------------------------------------

pub mod extraction;
pub mod io;
pub mod journal;

pub static TX_UI: OnceLock<Sender<String>> = OnceLock::new();

/// Cosine distance (1 - cos) above which a neighbour is not relevant. e5
/// similarities cluster high, so this is deliberately tight; `--query-memory`
/// prints distances to help tune it.
pub const RECALL_MAX_DISTANCE: f32 = 0.25;
/// Neighbours farther than this from the best hit are dropped even under the cap.
pub const RECALL_RELATIVE_MARGIN: f32 = 0.08;
/// Two units with the same subject and predicate whose embeddings are this
/// close (cosine distance) state the same fact in different words. Tight on
/// purpose: e5 puts "planned Thailand" and "planned Canary Islands" within
/// 0.1 of each other, so distance alone cannot tell "the same fact" from
/// "the same kind of fact". `object_overlap` is the other way in.
pub const NEAR_DUPLICATE_DISTANCE: f32 = 0.02;
/// Share of the objects' words (Jaccard) from which two units with the same
/// subject and predicate are the same fact reworded ("a trip to the Canary
/// Islands" / "plan a trip to the Canary Islands").
pub const NEAR_DUPLICATE_OVERLAP: f32 = 0.5;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Predicate {
  pub name: String,
  pub inverse: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeUnit {
  pub subject: String,
  pub predicate: Predicate,
  pub object: String,
  pub location: Option<String>,
  pub timestamp: SystemTime,
  /// Name of the agent whose turn stored it (empty for the CLI or units
  /// written before agents were tracked). `[memory] scope = agent` restricts
  /// recall to the current agent's units; `global` ignores it.
  pub agent: String,
}

/// On-disk layout of units written before `agent` existed; still readable.
#[derive(Deserialize)]
struct LegacyUnit {
  subject: String,
  predicate: Predicate,
  object: String,
  location: Option<String>,
  timestamp: SystemTime,
}

fn decode_unit(bytes: &[u8]) -> Option<KnowledgeUnit> {
  if let Ok(unit) = bincode::deserialize::<KnowledgeUnit>(bytes) {
    return Some(unit);
  }
  bincode::deserialize::<LegacyUnit>(bytes)
    .ok()
    .map(|l| KnowledgeUnit {
      subject: l.subject,
      predicate: l.predicate,
      object: l.object,
      location: l.location,
      timestamp: l.timestamp,
      agent: String::new(),
    })
}

impl KnowledgeUnit {
  /// The text that is embedded for semantic retrieval.
  pub fn embedding_text(&self) -> String {
    let mut text = format!("{} {} {}", self.subject, self.predicate.name, self.object);
    if let Some(loc) = self.location.as_deref().filter(|l| !l.trim().is_empty()) {
      text.push_str(" in ");
      text.push_str(loc);
    }
    text
  }
}

/// A unit returned by semantic search, with its cosine distance (0 = identical).
#[derive(Clone, Debug)]
pub struct Recalled {
  pub distance: f32,
  pub unit: KnowledgeUnit,
}

/// Outcome of `Memory::store`.
#[derive(Clone, Debug, PartialEq)]
pub enum Stored {
  /// A new unit was written under this id.
  New(u64),
  /// The same subject / predicate / object (case-insensitive) already existed:
  /// its timestamp, and its location when one was given, were refreshed
  /// instead. `before` is the unit as it was, so the refresh can be undone.
  Refreshed { id: u64, before: KnowledgeUnit },
}

pub struct Memory {
  dir: PathBuf,
  db: sled::Db,
  units: sled::Tree,
  embeddings: sled::Tree,
  idx_subject: sled::Tree,
  idx_predicate: sled::Tree,
  idx_object: sled::Tree,
  idx_location: sled::Tree,
  idx_agent: sled::Tree,
  meta: sled::Tree,
  next_id: u64,
  dim: Option<usize>,
  hnsw: Hnsw<'static, f32, DistCosine>,
  /// True while `hnsw` is the graph reloaded from disk. hnsw_rs does not
  /// promise a reloaded graph accepts inserts, so it is rebuilt from the
  /// `embeddings` tree before the first store of the process.
  hnsw_reloaded: bool,
}

impl Memory {
  /// Open (or create) the store in `dir`, reloading or rebuilding the HNSW graph.
  pub fn open(dir: &Path) -> anyhow::Result<Self> {
    std::fs::create_dir_all(dir)?;
    let db = sled::open(dir.join("store"))?;
    let units = db.open_tree("units")?;
    let embeddings = db.open_tree("embeddings")?;
    let idx_subject = db.open_tree("idx_subject")?;
    let idx_predicate = db.open_tree("idx_predicate")?;
    let idx_object = db.open_tree("idx_object")?;
    let idx_location = db.open_tree("idx_location")?;
    let idx_agent = db.open_tree("idx_agent")?;
    let meta = db.open_tree("meta")?;
    let next_id = meta.get(META_NEXT_ID)?.map(|v| be_u64(&v)).unwrap_or(0);
    let dim = meta.get(META_DIM)?.map(|v| be_u64(&v) as usize);
    let hnsw = Self::empty_hnsw(units.len());
    let mut memory = Memory {
      dir: dir.to_path_buf(),
      db,
      units,
      embeddings,
      idx_subject,
      idx_predicate,
      idx_object,
      idx_location,
      idx_agent,
      meta,
      next_id,
      dim,
      hnsw,
      hnsw_reloaded: false,
    };
    memory.load_hnsw();
    Ok(memory)
  }

  pub fn len(&self) -> usize {
    self.units.len()
  }

  pub fn is_empty(&self) -> bool {
    self.units.is_empty()
  }

  /// Embedding dimension of the stored vectors, once anything is stored.
  pub fn dim(&self) -> Option<usize> {
    self.dim
  }

  /// Persist a unit with its embedding, or refresh the existing unit that states
  /// the same fact, whichever agent stored it (see `Stored`).
  pub fn store(&mut self, unit: KnowledgeUnit, embedding: Vec<f32>) -> anyhow::Result<Stored> {
    self.store_with(unit, embedding, false)
  }

  /// `store`, with the duplicate check limited to the same agent's units when
  /// `per_agent` is set (`[memory] scope = agent`: each agent keeps its own
  /// copy of a fact).
  pub fn store_with(
    &mut self,
    unit: KnowledgeUnit,
    embedding: Vec<f32>,
    per_agent: bool,
  ) -> anyhow::Result<Stored> {
    anyhow::ensure!(!embedding.is_empty(), "empty embedding");

    // Same fact already stored? (`find` also matches a predicate's inverse, so
    // the name is compared again here.)
    let same_fact = self
      .find(&unit.subject, Some(&unit.predicate.name), Some(&unit.object))
      .into_iter()
      .find(|(_, u)| {
        normalize(&u.predicate.name) == normalize(&unit.predicate.name)
          && (!per_agent || normalize(&u.agent) == normalize(&unit.agent))
      });
    if let Some((id, existing)) = same_fact {
      return self.refresh(id, existing, &unit);
    }

    match self.dim {
      Some(d) if d != embedding.len() => anyhow::bail!(
        "embedding has {} dimensions but the store holds {}-dimensional vectors",
        embedding.len(),
        d
      ),
      Some(_) => {}
      None => {
        self
          .meta
          .insert(META_DIM, (embedding.len() as u64).to_be_bytes().to_vec())?;
        self.dim = Some(embedding.len());
      }
    }

    // Same fact in other words ("plan a trip to the Canary Islands" after
    // "a trip to the Canary Islands", both `user wanted`): a model often
    // stores one piece of information twice in one message. A unit with the
    // same subject and predicate is the same fact when its embedding is all
    // but identical or its object shares most of its words; it is refreshed
    // and the first wording is kept. A different object about the same
    // subject ("planned Thailand" after "planned Canary Islands") is a new
    // fact, however close the embeddings sit.
    if !self.is_empty() {
      let near = self
        .hnsw
        .search(&embedding, 8, 64)
        .into_iter()
        .filter_map(|n| self.unit(n.d_id as u64).map(|u| (n.d_id as u64, u, n.distance)))
        .find(|(_, u, distance)| {
          normalize(&u.subject) == normalize(&unit.subject)
            && normalize(&u.predicate.name) == normalize(&unit.predicate.name)
            && (!per_agent || normalize(&u.agent) == normalize(&unit.agent))
            && (*distance <= NEAR_DUPLICATE_DISTANCE
              || object_overlap(&u.object, &unit.object) >= NEAR_DUPLICATE_OVERLAP)
        });
      if let Some((id, existing, distance)) = near {
        crate::log::log(
          "debug",
          &format!(
            "memory: '{}' is the same fact as '{}' (distance {distance:.3}); refreshing",
            unit.object, existing.object
          ),
        );
        return self.refresh(id, existing, &unit);
      }
    }

    let id = self.next_id;
    self.units.insert(id_key(id), bincode::serialize(&unit)?)?;
    self
      .embeddings
      .insert(id_key(id), embedding_bytes(&embedding))?;
    self
      .idx_subject
      .insert(index_key(&unit.subject, id), Vec::new())?;
    self
      .idx_predicate
      .insert(index_key(&unit.predicate.name, id), Vec::new())?;
    // The inverse is the same relation seen from the object: searchable too.
    if !unit.predicate.inverse.trim().is_empty() {
      self
        .idx_predicate
        .insert(index_key(&unit.predicate.inverse, id), Vec::new())?;
    }
    self
      .idx_object
      .insert(index_key(&unit.object, id), Vec::new())?;
    if let Some(loc) = unit.location.as_deref().filter(|l| !l.trim().is_empty()) {
      self.idx_location.insert(index_key(loc, id), Vec::new())?;
    }
    if !unit.agent.trim().is_empty() {
      self.idx_agent.insert(index_key(&unit.agent, id), Vec::new())?;
    }
    self.next_id = id + 1;
    self
      .meta
      .insert(META_NEXT_ID, self.next_id.to_be_bytes().to_vec())?;
    self.db.flush()?;

    if self.hnsw_reloaded {
      // Picks up the embedding just written, and dumps the fresh graph.
      self.rebuild_hnsw();
    } else {
      self.hnsw.insert((&embedding, id as usize));
      self.dump_hnsw();
    }

    notify_ui(format!(
      "🧠 Memory saved: {} {} {}",
      unit.subject, unit.predicate.name, unit.object
    ));
    Ok(Stored::New(id))
  }

  /// The stored `existing` unit states the same fact as `unit`: bump its
  /// timestamp, take the new location when one was given, keep its wording.
  fn refresh(
    &mut self,
    id: u64,
    mut existing: KnowledgeUnit,
    unit: &KnowledgeUnit,
  ) -> anyhow::Result<Stored> {
    let before = existing.clone();
    existing.timestamp = unit.timestamp;
    if let Some(loc) = unit.location.as_deref().filter(|l| !l.trim().is_empty()) {
      if existing.location.as_deref() != Some(loc) {
        if let Some(old) = existing.location.as_deref().filter(|l| !l.trim().is_empty()) {
          self.idx_location.remove(index_key(old, id))?;
        }
        self.idx_location.insert(index_key(loc, id), Vec::new())?;
        existing.location = Some(loc.to_string());
      }
    }
    self.units.insert(id_key(id), bincode::serialize(&existing)?)?;
    self.db.flush()?;
    notify_ui(format!(
      "🧠 Memory refreshed: {} {} {}",
      existing.subject, existing.predicate.name, existing.object
    ));
    Ok(Stored::Refreshed { id, before })
  }

  /// Put a unit back as it was (undo of a refresh): same id and embedding,
  /// the unit's fields and location index from `unit`.
  pub fn restore(&mut self, id: u64, unit: KnowledgeUnit) -> anyhow::Result<()> {
    let Some(current) = self.unit(id) else {
      anyhow::bail!("memory {id} no longer exists");
    };
    if let Some(loc) = current.location.as_deref().filter(|l| !l.trim().is_empty()) {
      self.idx_location.remove(index_key(loc, id))?;
    }
    if let Some(loc) = unit.location.as_deref().filter(|l| !l.trim().is_empty()) {
      self.idx_location.insert(index_key(loc, id), Vec::new())?;
    }
    self.units.insert(id_key(id), bincode::serialize(&unit)?)?;
    self.db.flush()?;
    Ok(())
  }

  /// Units about `subject`, optionally narrowed by predicate and object, all
  /// matched exactly and case-insensitively through the indexes.
  pub fn find(
    &self,
    subject: &str,
    predicate: Option<&str>,
    object: Option<&str>,
  ) -> Vec<(u64, KnowledgeUnit)> {
    let by_predicate: Option<HashSet<u64>> =
      predicate.map(|p| Self::ids_with_value(&self.idx_predicate, p).into_iter().collect());
    let by_object: Option<HashSet<u64>> =
      object.map(|o| Self::ids_with_value(&self.idx_object, o).into_iter().collect());
    Self::ids_with_value(&self.idx_subject, subject)
      .into_iter()
      .filter(|id| by_predicate.as_ref().map_or(true, |s| s.contains(id)))
      .filter(|id| by_object.as_ref().map_or(true, |s| s.contains(id)))
      .filter_map(|id| self.unit(id).map(|u| (id, u)))
      .collect()
  }

  /// Delete units by id. Returns the removed units. hnsw_rs cannot delete a
  /// point, so the graph is rebuilt once from what remains.
  pub fn remove_many(&mut self, ids: &[u64]) -> anyhow::Result<Vec<KnowledgeUnit>> {
    let mut removed = Vec::new();
    for &id in ids {
      let Some(unit) = self.unit(id) else {
        continue;
      };
      self.units.remove(id_key(id))?;
      self.embeddings.remove(id_key(id))?;
      self.idx_subject.remove(index_key(&unit.subject, id))?;
      self
        .idx_predicate
        .remove(index_key(&unit.predicate.name, id))?;
      if !unit.predicate.inverse.trim().is_empty() {
        self
          .idx_predicate
          .remove(index_key(&unit.predicate.inverse, id))?;
      }
      self.idx_object.remove(index_key(&unit.object, id))?;
      if let Some(loc) = unit.location.as_deref().filter(|l| !l.trim().is_empty()) {
        self.idx_location.remove(index_key(loc, id))?;
      }
      if !unit.agent.trim().is_empty() {
        self.idx_agent.remove(index_key(&unit.agent, id))?;
      }
      removed.push(unit);
    }
    if !removed.is_empty() {
      self.db.flush()?;
      self.rebuild_hnsw();
    }
    Ok(removed)
  }

  /// Every unit with its id, oldest first.
  pub fn all_with_ids(&self) -> Vec<(u64, KnowledgeUnit)> {
    self
      .units
      .iter()
      .filter_map(|item| item.ok())
      .filter_map(|(k, v)| decode_unit(&v).map(|u| (be_u64(&k), u)))
      .collect()
  }

  /// Every unit, oldest first.
  pub fn all(&self) -> Vec<KnowledgeUnit> {
    self
      .units
      .iter()
      .filter_map(|item| item.ok())
      .filter_map(|(_, v)| decode_unit(&v))
      .collect()
  }

  /// Exact, case-insensitive lookups through the inverted indexes.
  pub fn get_by_subject(&self, subject: &str) -> Vec<KnowledgeUnit> {
    self.units_for(Self::ids_with_value(&self.idx_subject, subject))
  }

  pub fn get_by_predicate(&self, predicate: &str) -> Vec<KnowledgeUnit> {
    self.units_for(Self::ids_with_value(&self.idx_predicate, predicate))
  }

  pub fn get_by_object(&self, object: &str) -> Vec<KnowledgeUnit> {
    self.units_for(Self::ids_with_value(&self.idx_object, object))
  }

  pub fn get_by_location(&self, location: &str) -> Vec<KnowledgeUnit> {
    self.units_for(Self::ids_with_value(&self.idx_location, location))
  }

  /// Units stored during this agent's turns (case-insensitive).
  pub fn get_by_agent(&self, agent: &str) -> Vec<KnowledgeUnit> {
    self.units_for(Self::ids_with_value(&self.idx_agent, agent))
  }

  /// The `k` nearest units to `embedding`, closest first, with distances.
  pub fn search(&self, embedding: &[f32], k: usize) -> Vec<Recalled> {
    if k == 0 || self.is_empty() {
      return vec![];
    }
    if let Some(d) = self.dim {
      if d != embedding.len() {
        crate::log::log(
          "warning",
          &format!(
            "memory: query embedding has {} dimensions, store holds {}; skipping search",
            embedding.len(),
            d
          ),
        );
        return vec![];
      }
    }
    let k = k.min(self.len());
    let mut hits: Vec<Recalled> = self
      .hnsw
      .search(embedding, k, k.max(64))
      .into_iter()
      .filter_map(|n| {
        self.unit(n.d_id as u64).map(|unit| Recalled {
          distance: n.distance,
          unit,
        })
      })
      .collect();
    hits.sort_by(|a, b| a.distance.total_cmp(&b.distance));
    hits
  }

  /// Up to `max` units relevant to `embedding`: nearest neighbours under
  /// `RECALL_MAX_DISTANCE` and within `RECALL_RELATIVE_MARGIN` of the best hit.
  /// With `agent`, only that agent's units count (a wider neighbourhood is
  /// searched, since the filter runs after the nearest-neighbour step).
  pub fn recall(&self, embedding: &[f32], max: usize, agent: Option<&str>) -> Vec<Recalled> {
    let k = if agent.is_some() {
      (max * 8).max(24)
    } else {
      (max * 3).max(10)
    };
    let wanted = agent.map(normalize);
    let hits: Vec<Recalled> = self
      .search(embedding, k)
      .into_iter()
      .filter(|h| wanted.as_ref().map_or(true, |a| normalize(&h.unit.agent) == *a))
      .collect();
    let Some(best) = hits.first().map(|h| h.distance) else {
      return vec![];
    };
    hits
      .into_iter()
      .filter(|h| h.distance <= RECALL_MAX_DISTANCE && h.distance <= best + RECALL_RELATIVE_MARGIN)
      .take(max)
      .collect()
  }

  /// One plain-text line per unit, readable by both the LLM and a human:
  /// `David said hello (in Madrid, 2026-09-17 11:50)`, predicates in their
  /// canonical (English) wording.
  pub fn build_context_from_units(units: &[KnowledgeUnit]) -> String {
    Self::build_context_in(units, "")
  }

  /// `build_context_from_units` with the predicates worded in `language`
  /// (the agent's `[predicates-<lang>]` table, canonical wording otherwise).
  pub fn build_context_in(units: &[KnowledgeUnit], language: &str) -> String {
    let localized = localized_predicates(language);
    units
      .iter()
      .map(|unit| {
        let when = chrono::DateTime::<chrono::Local>::from(unit.timestamp)
          .format("%Y-%m-%d %H:%M")
          .to_string();
        let where_when = match &unit.location {
          Some(loc) if !loc.trim().is_empty() => format!("in {}, {}", loc, when),
          _ => when,
        };
        let predicate = localized
          .iter()
          .find(|(c, _, _)| *c == normalize(&unit.predicate.name))
          .map(|(_, name, _)| name.as_str())
          .unwrap_or(unit.predicate.name.as_str());
        format!(
          "{} {} {} ({})",
          unit.subject, predicate, unit.object, where_when
        )
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  // PRIVATE
  // ----------------------------------------------------------------

  fn empty_hnsw(expected: usize) -> Hnsw<'static, f32, DistCosine> {
    // `max_layer` must be hnsw_rs's NB_LAYER_MAX (16): its dump refuses any
    // other layer count ("unexpected error"), and reload expects the same.
    Hnsw::new(
      HNSW_MAX_NB_CONNECTION,
      expected.max(1000),
      HNSW_MAX_LAYER,
      HNSW_EF_CONSTRUCTION,
      DistCosine {},
    )
  }

  fn graph_files(&self) -> (PathBuf, PathBuf) {
    (
      self.dir.join(format!("{HNSW_BASENAME}.hnsw.graph")),
      self.dir.join(format!("{HNSW_BASENAME}.hnsw.data")),
    )
  }

  /// Reload the dumped graph when it matches the store, else rebuild it.
  fn load_hnsw(&mut self) {
    let count = self.len();
    let (graph, data) = self.graph_files();
    if count > 0 && graph.exists() && data.exists() {
      // Check the dump header first: `load_hnsw` is not guaranteed to fail
      // gracefully on a file that is not a dump at all.
      let header_ok = std::fs::File::open(&graph)
        .map_err(|e| e.to_string())
        .and_then(|f| {
          let mut reader = std::io::BufReader::new(f);
          hnsw_rs::hnswio::load_description(&mut reader).map_err(|e| e.to_string())
        });
      if let Err(e) = header_ok {
        crate::log::log(
          "warning",
          &format!("memory: HNSW dump unreadable, rebuilding: {e}"),
        );
        self.rebuild_hnsw();
        return;
      }
      // The reloaded graph borrows its loader; leaking one small struct per
      // process is the price of a 'static graph.
      let loader: &'static mut HnswIo = Box::leak(Box::new(HnswIo::new(&self.dir, HNSW_BASENAME)));
      match loader.load_hnsw::<f32, DistCosine>() {
        Ok(hnsw) if hnsw.get_nb_point() == count => {
          self.hnsw = hnsw;
          self.hnsw_reloaded = true;
          return;
        }
        Ok(hnsw) => crate::log::log(
          "warning",
          &format!(
            "memory: HNSW dump has {} points but the store has {}; rebuilding",
            hnsw.get_nb_point(),
            count
          ),
        ),
        Err(e) => crate::log::log(
          "warning",
          &format!("memory: could not reload HNSW dump, rebuilding: {e}"),
        ),
      }
    }
    self.rebuild_hnsw();
  }

  /// Fresh graph from the `embeddings` tree, dumped to disk when non-empty.
  fn rebuild_hnsw(&mut self) {
    let hnsw = Self::empty_hnsw(self.len());
    for item in self.embeddings.iter() {
      match item {
        Ok((k, v)) => hnsw.insert((&embedding_from_bytes(&v), be_u64(&k) as usize)),
        Err(e) => crate::log::log("warning", &format!("memory: unreadable embedding: {e}")),
      }
    }
    self.hnsw = hnsw;
    self.hnsw_reloaded = false;
    if self.is_empty() {
      let (graph, data) = self.graph_files();
      let _ = std::fs::remove_file(graph);
      let _ = std::fs::remove_file(data);
    } else {
      self.dump_hnsw();
    }
  }

  fn dump_hnsw(&self) {
    if let Err(e) = self.hnsw.file_dump(&self.dir, HNSW_BASENAME) {
      crate::log::log(
        "warning",
        &format!("memory: could not write HNSW dump (will rebuild next start): {e}"),
      );
    }
  }

  fn unit(&self, id: u64) -> Option<KnowledgeUnit> {
    self
      .units
      .get(id_key(id))
      .ok()
      .flatten()
      .and_then(|v| decode_unit(&v))
  }

  fn units_for(&self, ids: Vec<u64>) -> Vec<KnowledgeUnit> {
    ids.into_iter().filter_map(|id| self.unit(id)).collect()
  }

  fn ids_with_value(tree: &sled::Tree, value: &str) -> Vec<u64> {
    tree
      .scan_prefix(index_prefix(value))
      .filter_map(|item| item.ok())
      .filter_map(|(k, _)| id_from_index_key(&k))
      .collect()
  }
}

/// Show a memory notice in the UI on its own dimmed line. While a reply is
/// streaming or speaking it is held back, so it cannot cut the reply's text,
/// and `flush_ui_notices` shows it once the turn is over.
pub fn notify_ui(text: String) {
  let in_flight = crate::state::GLOBAL_STATE
    .get()
    .map_or(false, |s| s.reply_in_flight.load(std::sync::atomic::Ordering::Relaxed));
  if in_flight {
    PENDING_NOTICES
      .get_or_init(|| Mutex::new(Vec::new()))
      .lock()
      .unwrap_or_else(|p| p.into_inner())
      .push(text);
    schedule_flush_when_idle();
    return;
  }
  send_notice(&text);
}

/// Extraction usually finishes while the reply is still being spoken, so the
/// turn-end flush has already run. One waiter thread at a time watches
/// `reply_in_flight` and flushes the held notices as soon as it clears.
fn schedule_flush_when_idle() {
  use std::sync::atomic::{AtomicBool, Ordering};
  static WAITING: AtomicBool = AtomicBool::new(false);
  if WAITING.swap(true, Ordering::SeqCst) {
    return;
  }
  std::thread::spawn(|| {
    let started = std::time::Instant::now();
    loop {
      std::thread::sleep(std::time::Duration::from_millis(200));
      let in_flight = crate::state::GLOBAL_STATE
        .get()
        .map_or(false, |s| s.reply_in_flight.load(Ordering::Relaxed));
      // A reply never takes minutes; after that, show the notices anyway.
      if !in_flight || started.elapsed() > std::time::Duration::from_secs(180) {
        break;
      }
    }
    WAITING.store(false, Ordering::SeqCst);
    flush_ui_notices();
  });
}

/// Show the notices held back during the reply that just finished.
pub fn flush_ui_notices() {
  let pending: Vec<String> = match PENDING_NOTICES.get() {
    Some(p) => std::mem::take(&mut *p.lock().unwrap_or_else(|p| p.into_inner())),
    None => return,
  };
  for text in pending {
    send_notice(&text);
  }
}

fn send_notice(text: &str) {
  if let Some(sender) = TX_UI.get() {
    // Leading newline: a `line|` message continues the current UI line
    // unless it ends that line first.
    let _ = sender.send(format!("line|\n\x1b[90m{text}\x1b[0m"));
  }
}

/// The process-wide store (`~/.vtmate/memory`), opened on first use.
pub fn with_memory<R>(f: impl FnOnce(&mut Memory) -> anyhow::Result<R>) -> anyhow::Result<R> {
  let mut guard = MEMORY
    .get_or_init(|| Mutex::new(None))
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  if guard.is_none() {
    if let Some(reason) = UNAVAILABLE.get() {
      anyhow::bail!("{reason}");
    }
    *guard = Some(Memory::open(&memory_dir())?);
  }
  f(guard.as_mut().expect("memory opened above"))
}

/// Declare the store off limits for this process: another vtmate owns it (it
/// holds the daemon socket, see `daemon::serve_session_socket`), so every
/// `with_memory` call fails with `reason` instead of sled's lock error. No
/// effect once the store is open; the first call wins.
pub fn mark_unavailable(reason: String) {
  let _ = UNAVAILABLE.set(reason);
}

/// `~/.vtmate/memory`, or the VTMATE_MEMORY_DIRECTORY environment variable.
pub fn memory_dir() -> PathBuf {
  if let Some(dir) = std::env::var_os("VTMATE_MEMORY_DIRECTORY") {
    return PathBuf::from(dir);
  }
  crate::util::get_user_home_path()
    .unwrap_or_else(|| PathBuf::from("."))
    .join(".vtmate")
    .join("memory")
}

/// Predicates the LLM may store memories with when the settings file has no
/// `[predicates]` section: `(predicate, inverse)`. The inverse phrases the same
/// fact from the object's side ("Ana wanted coffee" / "coffee was wanted by Ana").
/// Event predicates first, then states, which plain facts about a person need.
pub const DEFAULT_PREDICATES: &[(&str, &str)] = &[
  // events
  ("believed", "was believed by"),
  ("assumed", "was assumed by"),
  ("made", "was made by"),
  ("saw", "was seen by"),
  ("heard", "was heard by"),
  ("said", "was said by"),
  ("said to", "was told by"),
  ("failed at", "was a failure of"),
  ("wanted", "was wanted by"),
  ("thought", "was thought by"),
  ("asked about", "was asked about by"),
  ("planned", "was planned by"),
  ("requested", "was requested by"),
  ("ordered", "was ordered by"),
  ("complained about", "was complained about by"),
  ("occurred at", "was the scene of"),
  ("created", "was created by"),
  ("met with", "met with"),
  ("destroyed", "was destroyed by"),
  ("modified", "was modified by"),
  ("examined", "was examined by"),
  ("inspected", "was inspected by"),
  ("evaluated", "was evaluated by"),
  ("tested", "was tested by"),
  ("analyzed", "was analyzed by"),
  ("calculated", "was calculated by"),
  ("estimated", "was estimated by"),
  ("predicted", "was predicted by"),
  ("performed", "was performed by"),
  ("executed", "was executed by"),
  ("completed", "was completed by"),
  ("succeeded at", "was a success of"),
  ("confirmed", "was confirmed by"),
  ("approved", "was approved by"),
  ("denied", "was denied by"),
  ("received", "was received by"),
  ("sent", "was sent by"),
  ("delivered", "was delivered by"),
  ("communicated", "was communicated by"),
  ("informed", "was informed by"),
  ("informed about", "was informed about by"),
  ("questioned", "was questioned by"),
  ("inquired about", "was inquired about by"),
  ("participated in", "had as participant"),
  ("attended", "was attended by"),
  ("presented", "was presented by"),
  ("displayed", "was displayed by"),
  ("demonstrated", "was demonstrated by"),
  // states
  ("is", "describes"),
  ("is called", "is the name of"),
  ("has", "belongs to"),
  ("owns", "is owned by"),
  ("likes", "is liked by"),
  ("dislikes", "is disliked by"),
  ("prefers", "is preferred by"),
  ("is interested in", "interests"),
  ("knows", "is known by"),
  ("needs", "is needed by"),
  ("uses", "is used by"),
  ("lives in", "is home of"),
  ("was born in", "is the birthplace of"),
  ("works at", "employs"),
  ("works as", "is the occupation of"),
  ("studies", "is studied by"),
  ("speaks", "is spoken by"),
  ("is married to", "is married to"),
  ("is friends with", "is friends with"),
  ("is related to", "is related to"),
];

/// Spanish wording of `DEFAULT_PREDICATES`, `(canonical, name, inverse)`, the
/// default `[predicates-es]` table. `[predicates]` itself is the English one.
pub const DEFAULT_PREDICATES_ES: &[(&str, &str, &str)] = &[
  ("believed", "creyó", "fue creído por"),
  ("assumed", "supuso", "fue supuesto por"),
  ("made", "hizo", "fue hecho por"),
  ("saw", "vio", "fue visto por"),
  ("heard", "oyó", "fue oído por"),
  ("said", "dijo", "fue dicho por"),
  ("said to", "le dijo a", "fue informado por"),
  ("failed at", "fracasó en", "fue un fracaso de"),
  ("wanted", "quiso", "fue querido por"),
  ("thought", "pensó", "fue pensado por"),
  ("asked about", "preguntó por", "fue preguntado por"),
  ("planned", "planeó", "fue planeado por"),
  ("requested", "solicitó", "fue solicitado por"),
  ("ordered", "pidió", "fue pedido por"),
  ("complained about", "se quejó de", "recibió quejas de"),
  ("occurred at", "ocurrió en", "fue escenario de"),
  ("created", "creó", "fue creado por"),
  ("met with", "se reunió con", "se reunió con"),
  ("destroyed", "destruyó", "fue destruido por"),
  ("modified", "modificó", "fue modificado por"),
  ("examined", "examinó", "fue examinado por"),
  ("inspected", "inspeccionó", "fue inspeccionado por"),
  ("evaluated", "evaluó", "fue evaluado por"),
  ("tested", "probó", "fue probado por"),
  ("analyzed", "analizó", "fue analizado por"),
  ("calculated", "calculó", "fue calculado por"),
  ("estimated", "estimó", "fue estimado por"),
  ("predicted", "predijo", "fue predicho por"),
  ("performed", "realizó", "fue realizado por"),
  ("executed", "ejecutó", "fue ejecutado por"),
  ("completed", "completó", "fue completado por"),
  ("succeeded at", "tuvo éxito en", "fue un éxito de"),
  ("confirmed", "confirmó", "fue confirmado por"),
  ("approved", "aprobó", "fue aprobado por"),
  ("denied", "negó", "fue negado por"),
  ("received", "recibió", "fue recibido por"),
  ("sent", "envió", "fue enviado por"),
  ("delivered", "entregó", "fue entregado por"),
  ("communicated", "comunicó", "fue comunicado por"),
  ("informed", "informó a", "fue informado por"),
  ("informed about", "informó sobre", "fue explicado por"),
  ("questioned", "cuestionó", "fue cuestionado por"),
  ("inquired about", "indagó sobre", "fue indagado por"),
  ("participated in", "participó en", "tuvo como participante a"),
  ("attended", "asistió a", "contó con la asistencia de"),
  ("presented", "presentó", "fue presentado por"),
  ("displayed", "mostró", "fue mostrado por"),
  ("demonstrated", "demostró", "fue demostrado por"),
  ("is", "es", "describe a"),
  ("is called", "se llama", "es el nombre de"),
  ("has", "tiene", "pertenece a"),
  ("owns", "posee", "es propiedad de"),
  ("likes", "le gusta", "gusta a"),
  ("dislikes", "no le gusta", "disgusta a"),
  ("prefers", "prefiere", "es preferido por"),
  ("is interested in", "le interesa", "interesa a"),
  ("knows", "conoce", "es conocido por"),
  ("needs", "necesita", "es necesitado por"),
  ("uses", "usa", "es usado por"),
  ("lives in", "vive en", "es el hogar de"),
  ("was born in", "nació en", "es el lugar de nacimiento de"),
  ("works at", "trabaja en", "emplea a"),
  ("works as", "trabaja como", "es la ocupación de"),
  ("studies", "estudia", "es estudiado por"),
  ("speaks", "habla", "es hablado por"),
  ("is married to", "está casado con", "está casado con"),
  ("is friends with", "es amigo de", "es amigo de"),
  ("is related to", "está emparentado con", "está emparentado con"),
];

/// Install the `[memory]` / `[predicates]` settings for the process: at startup,
/// and again whenever the settings popup saves them. Without a call,
/// `MemorySettings::default()` applies.
pub fn configure(settings: crate::config::MemorySettings) {
  *settings_slot().lock().unwrap_or_else(|p| p.into_inner()) = Arc::new(settings);
  SETTINGS_VERSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// The current memory settings (cheap: an `Arc` clone).
pub fn settings() -> Arc<crate::config::MemorySettings> {
  settings_slot()
    .lock()
    .unwrap_or_else(|p| p.into_inner())
    .clone()
}

fn settings_slot() -> &'static Mutex<Arc<crate::config::MemorySettings>> {
  SETTINGS.get_or_init(|| Mutex::new(Arc::new(crate::config::MemorySettings::default())))
}

/// Canonical predicate names (the `[predicates]` table, English), in settings order.
pub fn predicate_names() -> Vec<String> {
  settings().predicates.iter().map(|(p, _)| p.clone()).collect()
}

/// The configured predicate with this canonical `name` (case-insensitive).
pub fn predicate(name: &str) -> Option<Predicate> {
  let wanted = normalize_predicate_name(name);
  settings()
    .predicates
    .iter()
    .find(|(p, _)| *p == wanted)
    .map(|(p, i)| Predicate {
      name: p.clone(),
      inverse: i.clone(),
    })
}

/// The key a `[predicates-<lang>]` table is stored under for an agent
/// `language`: lower-case base code ("es-ES" → "es").
pub fn lang_key(language: &str) -> String {
  language
    .trim()
    .to_lowercase()
    .split(['-', '_'])
    .next()
    .unwrap_or("")
    .to_string()
}

/// Every configured predicate as `(canonical, name, inverse)` in `language`:
/// the translation table's wording where it has an entry, the canonical
/// (English) wording otherwise. A language without a table is reported once.
pub fn localized_predicates(language: &str) -> Vec<(String, String, String)> {
  let cfg = settings();
  let key = lang_key(language);
  let table = cfg.translations.get(&key);
  if table.is_none() && !key.is_empty() && key != "en" {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut warned = WARNED
      .get_or_init(|| Mutex::new(HashSet::new()))
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    if warned.insert(key.clone()) {
      crate::log::log(
        "warning",
        &format!(
          "memory: no [predicates-{key}] table in the settings file; using the English predicate names for language '{language}'"
        ),
      );
    }
  }
  cfg
    .predicates
    .iter()
    .map(|(canonical, inverse)| {
      match table.and_then(|t| t.iter().find(|(c, _, _)| c == canonical)) {
        Some((_, name, inv)) => (
          canonical.clone(),
          name.clone(),
          if inv.is_empty() { inverse.clone() } else { inv.clone() },
        ),
        None => (canonical.clone(), canonical.clone(), inverse.clone()),
      }
    })
    .collect()
}

/// The predicate names the LLM may pick from for an agent in `language`.
pub fn predicate_names_for(language: &str) -> Vec<String> {
  localized_predicates(language)
    .into_iter()
    .map(|(_, name, _)| name)
    .collect()
}

/// How a stored (canonical) predicate reads in `language`.
pub fn display_predicate(canonical: &str, language: &str) -> String {
  let wanted = normalize(canonical);
  localized_predicates(language)
    .into_iter()
    .find(|(c, _, _)| *c == wanted)
    .map(|(_, name, _)| name)
    .unwrap_or_else(|| canonical.to_string())
}

/// The configured predicate written as `name` in any language: a canonical
/// name, or a translated name or inverse from any `[predicates-<lang>]` table.
pub fn canonical_from_any(name: &str) -> Option<Predicate> {
  if let Some(p) = predicate(name) {
    return Some(p);
  }
  let wanted = normalize_predicate_name(name);
  let cfg = settings();
  for table in cfg.translations.values() {
    if let Some((canonical, _, _)) = table
      .iter()
      .find(|(_, n, inv)| normalize(n) == wanted || (!inv.is_empty() && normalize(inv) == wanted))
    {
      return predicate(canonical);
    }
  }
  None
}

/// A configured predicate for whatever the model wrote in `language`: the
/// exact one when it exists in any language, else the configured predicate
/// whose `language` wording is closest in meaning (by the same sentence
/// embeddings recall uses). A memory is never refused for its predicate; the
/// mapping is logged and returned (as the original wording) so the caller can
/// report it. Errors only when the embedding model is unavailable.
pub fn resolve_predicate(
  name: &str,
  language: &str,
) -> anyhow::Result<(Predicate, Option<String>)> {
  if let Some(p) = canonical_from_any(name) {
    return Ok((p, None));
  }
  let wanted = normalize_predicate_name(name);
  anyhow::ensure!(!wanted.is_empty(), "empty predicate");
  let query = crate::embedding::embed_query(&wanted)?;
  let localized = localized_predicates(language);
  let table = predicate_embeddings(language, &localized)?;
  let (best_idx, best_dist) = table
    .iter()
    .enumerate()
    .map(|(i, e)| (i, cosine_distance(&query, e)))
    .min_by(|a, b| a.1.total_cmp(&b.1))
    .ok_or_else(|| anyhow::anyhow!("no predicates configured"))?;
  let (canonical, name, _) = &localized[best_idx];
  crate::log::log(
    "debug",
    &format!(
      "memory: predicate '{wanted}' is not configured, using the closest one '{name}' ({canonical}, distance {best_dist:.3})"
    ),
  );
  let p = predicate(canonical).ok_or_else(|| anyhow::anyhow!("predicate table changed"))?;
  Ok((p, Some(wanted)))
}

/// Why `subject` / `object` cannot be a fact, if they cannot: a question or a
/// request got turned into a triple ("do you know" / "canary islands"), a
/// question mark survived, or a part is a whole sentence rather than a name
/// or value. `None` when the pair looks like a fact. A guard against models
/// that call the tool on every message; the extraction instruction says the
/// same in words.
pub fn reject_non_fact(subject: &str, object: &str) -> Option<String> {
  // Unmistakable question / request / filler openers only. Plain verbs ("is",
  // "has", "es", "está") and words that double as conjunctions ("como",
  // "cuando", "que") stay out: a model that writes "es enfermera" as the
  // object misplaced the verb, but the fact is still there.
  const OPENERS: &[&str] = &[
    // English
    "do you", "did you", "can you", "could you", "would you", "will you", "are you", "is it",
    "is there", "are there", "have you", "what", "where", "when", "who", "whom", "whose",
    "which", "why", "how", "tell me", "give me", "show me", "let's", "please", "hello", "hi",
    "hey", "thanks", "thank you", "ok", "okay", "yes", "no",
    // Spanish
    "sabes", "conoces", "puedes", "podrías", "quieres", "qué", "dónde", "cuándo", "quién",
    "cuál", "cómo", "por qué", "dime", "dame", "cuéntame", "muéstrame", "hola", "gracias",
    "vale", "sí",
  ];
  for (field, text) in [("subject", subject), ("object", object)] {
    let t = text.trim();
    let lower = t.to_lowercase();
    if t.contains('?') || t.contains('¿') {
      return Some(format!("the {field} '{t}' is a question, not a fact"));
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    let starts_with = |opener: &str| {
      let n = opener.split_whitespace().count();
      words.len() >= n && words[..n].join(" ") == opener
    };
    // A one-word subject/object that is itself an opener ("yes", "no",
    // "hola") is noise; a longer phrase starting with one is a sentence.
    if OPENERS.iter().any(|o| starts_with(o)) && (words.len() > 1 || words.len() == 1 && OPENERS.contains(&lower.as_str())) {
      return Some(format!(
        "the {field} '{t}' reads like a question or a request, not like a person, thing or value"
      ));
    }
    if words.len() > 12 {
      return Some(format!("the {field} is a whole sentence, not a name or value: '{t}'"));
    }
  }
  None
}

/// Lower-case, single-spaced, without the punctuation and leading "to" models
/// sometimes add ("Lives_In", "lives in:", "to live in").
fn normalize_predicate_name(name: &str) -> String {
  let cleaned: String = name
    .trim()
    .to_lowercase()
    .chars()
    .map(|c| if c == '_' || c == '-' { ' ' } else { c })
    .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '\'')
    .collect();
  cleaned
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
}

/// Embeddings of the predicate names in one language, computed once per
/// language per process.
fn predicate_embeddings(
  language: &str,
  localized: &[(String, String, String)],
) -> anyhow::Result<Vec<Vec<f32>>> {
  static TABLES: OnceLock<Mutex<std::collections::HashMap<String, Vec<Vec<f32>>>>> = OnceLock::new();
  let key = format!(
    "{}|{}",
    SETTINGS_VERSION.load(std::sync::atomic::Ordering::SeqCst),
    lang_key(language)
  );
  let tables = TABLES.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
  if let Some(t) = tables.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
    return Ok(t.clone());
  }
  let mut table = Vec::with_capacity(localized.len());
  for (_, name, _) in localized {
    table.push(crate::embedding::embed_query(name)?);
  }
  tables
    .lock()
    .unwrap_or_else(|p| p.into_inner())
    .insert(key, table.clone());
  Ok(table)
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f32 {
  let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
  let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
  let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
  if na == 0.0 || nb == 0.0 {
    1.0
  } else {
    (1.0 - dot / (na * nb)).max(0.0)
  }
}

/// Embed and store a unit, or refresh the existing one stating the same fact.
/// Errors when the embedding model or the store is unavailable.
pub fn remember_unit(unit: KnowledgeUnit) -> anyhow::Result<Stored> {
  let embedding = crate::embedding::embed_passage(&unit.embedding_text())?;
  let per_agent = settings().scope == crate::config::MemoryScope::Agent;
  let stored = with_memory(|m| m.store_with(unit, embedding, per_agent))?;
  journal::record(match &stored {
    Stored::New(id) => journal::Change::Added(*id),
    Stored::Refreshed { id, before } => journal::Change::Refreshed {
      id: *id,
      before: before.clone(),
    },
  });
  Ok(stored)
}

/// The agent whose units the current turn may see: the turn's agent under
/// `[memory] scope = agent`, nobody in particular (everything) under `global`.
fn scope_agent() -> Option<String> {
  if settings().scope == crate::config::MemoryScope::Agent {
    journal::current_agent()
  } else {
    None
  }
}

/// Delete the units about `subject`, optionally narrowed by predicate and
/// object, within the current scope. Returns what was removed.
pub fn forget_units(
  subject: &str,
  predicate: Option<&str>,
  object: Option<&str>,
) -> anyhow::Result<Vec<KnowledgeUnit>> {
  let agent = scope_agent().map(|a| normalize(&a));
  let removed = with_memory(|m| {
    let ids: Vec<u64> = m
      .find(subject, predicate, object)
      .into_iter()
      .filter(|(_, u)| agent.as_ref().map_or(true, |a| normalize(&u.agent) == *a))
      .map(|(id, _)| id)
      .collect();
    m.remove_many(&ids)
  })?;
  if !removed.is_empty() {
    journal::record(journal::Change::Forgot(removed.clone()));
  }
  Ok(removed)
}

/// Up to `max` memories relevant to `query`, for `agent`'s turn: only that
/// agent's units under `[memory] scope = agent`, everything under `global`.
/// Cheap when nothing is stored: the embedding model is only consulted once
/// there is something to search.
pub fn recall_text(query: &str, max: usize, agent: &str) -> anyhow::Result<Vec<Recalled>> {
  if max == 0 || query.trim().is_empty() || !with_memory(|m| Ok(!m.is_empty()))? {
    return Ok(vec![]);
  }
  let embedding = crate::embedding::embed_query(query)?;
  let filter = (settings().scope == crate::config::MemoryScope::Agent).then_some(agent);
  with_memory(|m| Ok(m.recall(&embedding, max, filter)))
}

/// Appends up to `recall_max` memories (the agent's `memory_recall_max`)
/// relevant to `user_text` to the system prompt as a short "What you
/// remember" section, for `agent`'s turn, with predicates worded in the
/// agent's `language`. Returns the prompt unchanged when `recall_max` is 0,
/// nothing relevant is stored, or memory is unavailable (the failure is
/// logged). Whether the agent uses memory at all is the caller's check.
pub fn augment_system_prompt(
  system_prompt: String,
  user_text: &str,
  agent: &str,
  language: &str,
  recall_max: usize,
) -> String {
  let recalled = match recall_text(user_text, recall_max, agent) {
    Ok(r) => r,
    Err(e) => {
      crate::log::log("warning", &format!("memory: recall failed: {e:#}"));
      return system_prompt;
    }
  };
  if recalled.is_empty() {
    return system_prompt;
  }
  crate::log::log(
    "debug",
    &format!(
      "memory: injecting {} memorie(s) into the system prompt (distances {:?})",
      recalled.len(),
      recalled.iter().map(|r| r.distance).collect::<Vec<_>>()
    ),
  );
  let units: Vec<KnowledgeUnit> = recalled.into_iter().map(|r| r.unit).collect();
  let mut prompt = system_prompt;
  prompt.push_str(
    "\n\nWhat you remember from earlier conversations (each line: who did what, where, when):\n",
  );
  for line in Memory::build_context_in(&units, language).lines() {
    prompt.push_str("- ");
    prompt.push_str(line);
    prompt.push('\n');
  }
  prompt
}

// PRIVATE
// ------------------------------------------------------------------

static MEMORY: OnceLock<Mutex<Option<Memory>>> = OnceLock::new();
static SETTINGS: OnceLock<Mutex<Arc<crate::config::MemorySettings>>> = OnceLock::new();
/// Bumped by `configure`; the per-language predicate embedding cache is keyed by it.
static SETTINGS_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PENDING_NOTICES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
/// Set by `mark_unavailable`: why this process must not open the store.
static UNAVAILABLE: OnceLock<String> = OnceLock::new();

const META_NEXT_ID: &[u8] = b"next_id";
const META_DIM: &[u8] = b"dim";
const HNSW_BASENAME: &str = "index";
const HNSW_MAX_NB_CONNECTION: usize = 16;
/// hnsw_rs's NB_LAYER_MAX; the only layer count its dump format accepts.
const HNSW_MAX_LAYER: usize = 16;
const HNSW_EF_CONSTRUCTION: usize = 200;

fn id_key(id: u64) -> [u8; 8] {
  id.to_be_bytes()
}

fn be_u64(bytes: &[u8]) -> u64 {
  let mut buf = [0u8; 8];
  let n = bytes.len().min(8);
  buf[8 - n..].copy_from_slice(&bytes[bytes.len() - n..]);
  u64::from_be_bytes(buf)
}

fn normalize(value: &str) -> String {
  value.trim().to_lowercase()
}

/// Jaccard overlap of the words (3+ letters, lower-case) of two objects:
/// 1.0 for the same words, 0.0 for none in common.
fn object_overlap(a: &str, b: &str) -> f32 {
  let words = |s: &str| -> HashSet<String> {
    s.to_lowercase()
      .split(|c: char| !c.is_alphanumeric())
      .filter(|w| w.chars().count() >= 3)
      .map(str::to_string)
      .collect()
  };
  let (a, b) = (words(a), words(b));
  if a.is_empty() && b.is_empty() {
    return 1.0;
  }
  let shared = a.intersection(&b).count() as f32;
  let total = a.union(&b).count() as f32;
  if total == 0.0 { 0.0 } else { shared / total }
}

/// `lower(value) 0x00`: the prefix shared by every index key of one value.
fn index_prefix(value: &str) -> Vec<u8> {
  let mut key = normalize(value).into_bytes();
  key.push(0);
  key
}

fn index_key(value: &str, id: u64) -> Vec<u8> {
  let mut key = index_prefix(value);
  key.extend_from_slice(&id.to_be_bytes());
  key
}

fn id_from_index_key(key: &[u8]) -> Option<u64> {
  (key.len() >= 8).then(|| be_u64(&key[key.len() - 8..]))
}

fn embedding_bytes(v: &[f32]) -> Vec<u8> {
  v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn embedding_from_bytes(bytes: &[u8]) -> Vec<f32> {
  bytes
    .chunks_exact(4)
    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
    .collect()
}

// TESTS
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
  use super::*;

  fn temp_dir() -> PathBuf {
    std::env::temp_dir().join(format!("vtmate-memory-test-{}", uuid::Uuid::new_v4()))
  }

  fn unit(subject: &str, predicate: &str, object: &str, location: Option<&str>) -> KnowledgeUnit {
    KnowledgeUnit {
      subject: subject.into(),
      predicate: Predicate {
        name: predicate.into(),
        inverse: format!("was {predicate} by"),
      },
      object: object.into(),
      location: location.map(Into::into),
      timestamp: SystemTime::now(),
      agent: "tester".into(),
    }
  }

  fn normalized(v: [f32; 3]) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / n).collect()
  }

  #[test]
  fn store_lookup_search_and_reopen() {
    let dir = temp_dir();
    {
      let mut m = Memory::open(&dir).unwrap();
      assert!(m.is_empty());
      m.store(unit("David", "said", "hello", Some("Madrid")), normalized([1.0, 0.0, 0.0])).unwrap();
      m.store(unit("Ana", "wanted", "coffee", None), normalized([0.0, 1.0, 0.0])).unwrap();
      m.store(unit("david", "planned", "a trip", Some("madrid")), normalized([0.9, 0.1, 0.0])).unwrap();
      assert_eq!(m.len(), 3);
      assert_eq!(m.dim(), Some(3));

      // Inverted indexes: exact, case-insensitive.
      assert_eq!(m.get_by_subject("DAVID").len(), 2);
      assert_eq!(m.get_by_predicate("wanted")[0].object, "coffee");
      assert_eq!(m.get_by_predicate("WAS wanted BY")[0].object, "coffee");
      assert_eq!(m.get_by_object("hello").len(), 1);
      assert_eq!(m.get_by_location("Madrid").len(), 2);
      assert!(m.get_by_subject("nobody").is_empty());

      // Semantic recall: the orthogonal unit is filtered out by distance.
      let recalled = m.recall(&normalized([1.0, 0.0, 0.0]), 3, None);
      assert_eq!(recalled.len(), 2);
      assert_eq!(recalled[0].unit.object, "hello");
      assert_eq!(recalled[1].unit.object, "a trip");
      assert!(recalled[0].distance < 1e-5);

      // Agent tagging: indexed, and recall can be limited to one agent.
      assert_eq!(m.get_by_agent("TESTER").len(), 3);
      assert!(m.get_by_agent("other").is_empty());
      let mut from_other = unit("Eve", "said", "hi", None);
      from_other.agent = "other".into();
      m.store(from_other, normalized([0.95, 0.05, 0.0])).unwrap();
      assert_eq!(m.recall(&normalized([1.0, 0.0, 0.0]), 5, Some("other")).len(), 1);
      assert_eq!(m.recall(&normalized([1.0, 0.0, 0.0]), 5, Some("tester")).len(), 2);
      assert_eq!(m.recall(&normalized([1.0, 0.0, 0.0]), 5, None).len(), 3);
      // Near-duplicate: same subject and predicate, almost the same embedding,
      // other wording -> refresh, first wording kept. A different predicate or
      // subject with the same embedding is still a new unit.
      m.store(unit("Ana", "wanted", "coffee", None), normalized([0.0, 1.0, 0.0])).unwrap();
      let reworded = m
        .store(unit("ana", "wanted", "a cup of coffee", None), normalized([0.02, 0.999, 0.0]))
        .unwrap();
      assert!(matches!(reworded, Stored::Refreshed { .. }), "{reworded:?}");
      assert_eq!(m.get_by_object("coffee").len(), 1);
      assert!(m.get_by_object("a cup of coffee").is_empty());
      let other_predicate = m
        .store(unit("Ana", "likes", "coffee", None), normalized([0.02, 0.999, 0.0]))
        .unwrap();
      assert!(matches!(other_predicate, Stored::New(_)));
      // Same subject and predicate but another object, embeddings merely close
      // (distance ~0.09): a new fact, not a refresh.
      let other_object = m
        .store(unit("Ana", "wanted", "tea", None), normalized([0.4, 0.9, 0.0]))
        .unwrap();
      assert!(matches!(other_object, Stored::New(_)), "{other_object:?}");
      // Reworded object with most words in common: a refresh even when the
      // embeddings differ.
      let reworded_far = m
        .store(unit("Ana", "wanted", "a cup of hot coffee please", None), normalized([0.5, 0.5, 0.7]))
        .unwrap();
      assert!(matches!(reworded_far, Stored::New(_)), "only one word of five shared: new");
      let reworded_close = m
        .store(unit("Ana", "wanted", "the coffee", None), normalized([0.5, 0.5, 0.7]))
        .unwrap();
      assert!(matches!(reworded_close, Stored::Refreshed { .. }), "'coffee' is all the words: refresh");
      let cleanup: Vec<u64> = m
        .find("ana", Some("wanted"), None)
        .into_iter()
        .filter(|(_, u)| u.object != "coffee")
        .map(|(id, _)| id)
        .collect();
      m.remove_many(&cleanup).unwrap();
      let ids: Vec<u64> = m.find("ana", Some("likes"), None).into_iter().map(|(id, _)| id).collect();
      m.remove_many(&ids).unwrap();

      // Per-agent duplicate check: the same fact from another agent is a new unit
      // only when asked for; globally it refreshes the existing one.
      let mut dup = unit("Eve", "said", "hi", None);
      dup.agent = "tester".into();
      assert!(matches!(m.store_with(dup.clone(), normalized([0.95, 0.05, 0.0]), true).unwrap(), Stored::New(_)));
      assert!(matches!(m.store_with(dup, normalized([0.95, 0.05, 0.0]), false).unwrap(), Stored::Refreshed { .. }));
      let eve_ids: Vec<u64> = m.find("eve", None, None).into_iter().map(|(id, _)| id).collect();
      assert_eq!(eve_ids.len(), 2);
      m.remove_many(&eve_ids).unwrap();
      assert!(m.get_by_agent("other").is_empty());
      assert_eq!(m.len(), 3);

      // Wrong dimension never reaches the graph.
      assert!(m.search(&[1.0, 0.0], 3).is_empty());
      assert!(m.store(unit("x", "y", "z", None), vec![1.0]).is_err());
    }

    // Reopen: data and the dumped graph come back, and storing after a reload works.
    {
      let mut m = Memory::open(&dir).unwrap();
      assert_eq!(m.len(), 3);
      assert!(m.hnsw_reloaded, "graph should be reloaded from the dump");
      assert_eq!(m.hnsw.get_nb_point(), 3);
      assert_eq!(m.search(&normalized([0.0, 1.0, 0.0]), 1)[0].unit.subject, "Ana");

      m.store(unit("Ana", "said", "thanks", None), normalized([0.0, 0.9, 0.1])).unwrap();
      assert!(!m.hnsw_reloaded);
      assert_eq!(m.hnsw.get_nb_point(), 4);
      assert_eq!(m.all().len(), 4);
      assert_eq!(m.all()[3].object, "thanks");
    }
    {
      let m = Memory::open(&dir).unwrap();
      assert_eq!(m.len(), 4);
      assert_eq!(m.hnsw.get_nb_point(), 4);
      assert_eq!(m.search(&normalized([0.0, 1.0, 0.0]), 2).len(), 2);
    }
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn duplicates_refresh_and_forget_removes() {
    let dir = temp_dir();
    {
      let mut m = Memory::open(&dir).unwrap();
      let first = m
        .store(unit("David", "lives in", "Madrid", None), normalized([1.0, 0.0, 0.0]))
        .unwrap();
      assert_eq!(first, Stored::New(0));

      // Same fact, different case, a location this time, a later timestamp.
      let mut again = unit("david", "Lives In", "madrid", Some("Spain"));
      again.timestamp = SystemTime::now() + std::time::Duration::from_secs(60);
      let later = again.timestamp;
      let second = m.store(again, normalized([1.0, 0.0, 0.0])).unwrap();
      let before = match second {
        Stored::Refreshed { id: 0, before } => before,
        other => panic!("expected a refresh, got {other:?}"),
      };
      assert_eq!(before.location, None, "snapshot is the unit before the refresh");

      // Undo of a refresh: the old fields and location index come back.
      m.restore(0, before).unwrap();
      assert_eq!(m.all()[0].location, None);
      assert!(m.get_by_location("spain").is_empty());
      let mut redo = unit("David", "lives in", "Madrid", Some("Spain"));
      redo.timestamp = later;
      let second = m.store(redo, normalized([1.0, 0.0, 0.0])).unwrap();
      assert!(matches!(second, Stored::Refreshed { id: 0, .. }));
      assert_eq!(m.len(), 1);
      let kept = &m.all()[0];
      assert_eq!(kept.subject, "David", "original spelling is kept");
      assert_eq!(kept.location.as_deref(), Some("Spain"));
      assert_eq!(kept.timestamp, later);
      assert_eq!(m.get_by_location("spain").len(), 1);

      m.store(unit("David", "likes", "coffee", None), normalized([0.0, 1.0, 0.0])).unwrap();
      m.store(unit("Ana", "likes", "tea", None), normalized([0.0, 0.0, 1.0])).unwrap();
      assert_eq!(m.len(), 3);
      assert_eq!(m.find("david", Some("likes"), None).len(), 1);
      assert_eq!(m.find("david", None, None).len(), 2);
      assert!(m.find("david", Some("likes"), Some("tea")).is_empty());

      let ids: Vec<u64> = m.find("david", None, None).into_iter().map(|(id, _)| id).collect();
      let removed = m.remove_many(&ids).unwrap();
      assert_eq!(removed.len(), 2);
      assert_eq!(m.len(), 1);
      assert!(m.get_by_subject("David").is_empty());
      assert!(m.get_by_predicate("lives in").is_empty());
      assert!(m.get_by_location("Spain").is_empty());
      assert_eq!(m.get_by_predicate("likes").len(), 1);
      assert_eq!(m.hnsw.get_nb_point(), 1);
      assert_eq!(m.search(&normalized([0.0, 0.0, 1.0]), 3)[0].unit.subject, "Ana");
      assert!(m.remove_many(&[99]).unwrap().is_empty());
    }
    // After deletes the dump and the store still agree.
    {
      let mut m = Memory::open(&dir).unwrap();
      assert_eq!(m.len(), 1);
      assert_eq!(m.hnsw.get_nb_point(), 1);
      let ids: Vec<u64> = m.find("ana", None, None).into_iter().map(|(id, _)| id).collect();
      m.remove_many(&ids).unwrap();
      assert!(m.is_empty());
      let (graph, data) = m.graph_files();
      assert!(!graph.exists() && !data.exists(), "empty store keeps no dump");
    }
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn stale_graph_is_rebuilt() {
    let dir = temp_dir();
    {
      let mut m = Memory::open(&dir).unwrap();
      m.store(unit("a", "b", "c", None), normalized([1.0, 0.0, 0.0])).unwrap();
      m.store(unit("d", "e", "f", None), normalized([0.0, 1.0, 0.0])).unwrap();
    }
    let (graph, _) = Memory::open(&dir).unwrap().graph_files();
    std::fs::write(&graph, b"garbage").unwrap();
    let m = Memory::open(&dir).unwrap();
    assert!(!m.hnsw_reloaded);
    assert_eq!(m.hnsw.get_nb_point(), 2);
    assert_eq!(m.search(&normalized([1.0, 0.0, 0.0]), 1)[0].unit.subject, "a");
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn index_keys_round_trip() {
    let key = index_key("  Café Madrid ", 42);
    assert!(key.starts_with(b"caf\xc3\xa9 madrid\0"));
    assert_eq!(id_from_index_key(&key), Some(42));
    assert_eq!(embedding_from_bytes(&embedding_bytes(&[1.5, -2.0])), vec![1.5, -2.0]);
    assert_eq!(be_u64(&7u64.to_be_bytes()), 7);
  }
}

#[cfg(test)]
mod fact_guard_tests {
  use super::reject_non_fact;

  #[test]
  fn questions_and_requests_are_rejected() {
    for (s, o) in [
      ("do you know", "canary islands"),
      ("Do you know the Canary Islands", "yes"),
      ("David", "where is Madrid?"),
      ("¿Conoces", "las Canarias"),
      ("tell me", "a joke"),
      ("hola", "hola"),
      ("Dime", "la capital de Perú"),
      ("the user", "I would like to know whether you can recommend me a good book about the history of Rome please"),
    ] {
      assert!(reject_non_fact(s, o).is_some(), "{s} / {o}");
    }
  }

  #[test]
  fn facts_pass() {
    for (s, o) in [
      ("David", "Madrid"),
      ("user", "coffee"),
      ("Ana", "nurse"),
      ("David's dog", "Rex"),
      ("Whoville", "small"),          // starts with "who" but is one word
      ("Esteban", "30"),
      ("the project", "done by Friday"),
      ("Hay", "a horse food"),        // plain verbs and common words are not openers
    ] {
      assert!(reject_non_fact(s, o).is_none(), "{s} / {o}: {:?}", reject_non_fact(s, o));
    }
  }
}
