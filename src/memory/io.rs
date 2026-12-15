// ------------------------------------------------------------------
//  Memory import / export
// ------------------------------------------------------------------
//
// `--export-memories <file>` writes every unit as JSON lines; `--import-memories
// <file>` reads that format back, or a plain-text shorthand of one fact per
// line (`subject | predicate | object | location`), through the normal store
// path: predicate resolved against the configured list, embedded, deduplicated.

use super::{KnowledgeUnit, Predicate, Stored};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// API
// ------------------------------------------------------------------

/// One unit as it appears in an export file (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportedUnit {
  pub subject: String,
  pub predicate: String,
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub inverse: String,
  pub object: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub location: Option<String>,
  /// Unix time in seconds. Missing on import means "now".
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub timestamp: Option<u64>,
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub agent: String,
}

impl From<&KnowledgeUnit> for ExportedUnit {
  fn from(u: &KnowledgeUnit) -> Self {
    ExportedUnit {
      subject: u.subject.clone(),
      predicate: u.predicate.name.clone(),
      inverse: u.predicate.inverse.clone(),
      object: u.object.clone(),
      location: u.location.clone(),
      timestamp: Some(
        u.timestamp
          .duration_since(UNIX_EPOCH)
          .unwrap_or_default()
          .as_secs(),
      ),
      agent: u.agent.clone(),
    }
  }
}

/// Every stored unit as JSON lines, oldest first.
pub fn export_jsonl() -> anyhow::Result<String> {
  let units = super::with_memory(|m| Ok(m.all()))?;
  let mut out = String::new();
  for unit in &units {
    out.push_str(&serde_json::to_string(&ExportedUnit::from(unit))?);
    out.push('\n');
  }
  Ok(out)
}

/// What an import did, for the summary. Serializable: when a running vtmate
/// owns the store the import runs there and the report travels back over ipc.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportReport {
  pub stored: usize,
  pub refreshed: usize,
  /// `(line number, predicate written, predicate used)` where the written
  /// predicate was not configured and the closest one was used.
  pub mapped: Vec<(usize, String, String)>,
  /// `(line number, reason)` for lines that could not be imported.
  pub skipped: Vec<(usize, String)>,
}

/// Import `text`: JSON lines (the export format) or the shorthand
/// `subject | predicate | object | location`, one fact per line; blank lines
/// and lines starting with `#` are ignored. `default_agent` tags units whose
/// line names no agent.
pub fn import(text: &str, default_agent: Option<&str>) -> ImportReport {
  let mut report = ImportReport::default();
  for (idx, raw) in text.lines().enumerate() {
    let line_no = idx + 1;
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') {
      continue;
    }
    let parsed = match parse_line(line) {
      Ok(p) => p,
      Err(reason) => {
        report.skipped.push((line_no, reason));
        continue;
      }
    };
    let (predicate, mapped_from) = match super::resolve_predicate(&parsed.predicate, "") {
      Ok(p) => p,
      Err(e) => {
        report.skipped.push((line_no, format!("predicate '{}': {e:#}", parsed.predicate)));
        continue;
      }
    };
    if let Some(original) = mapped_from {
      report.mapped.push((line_no, original, predicate.name.clone()));
    }
    let agent = if parsed.agent.trim().is_empty() {
      default_agent.unwrap_or("").to_string()
    } else {
      parsed.agent.clone()
    };
    let unit = KnowledgeUnit {
      subject: parsed.subject,
      predicate,
      object: parsed.object,
      location: parsed.location,
      timestamp: parsed
        .timestamp
        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap_or_else(SystemTime::now),
      agent,
    };
    match super::remember_unit(unit) {
      Ok(Stored::New(_)) => report.stored += 1,
      Ok(Stored::Refreshed { .. }) => report.refreshed += 1,
      Err(e) => report.skipped.push((line_no, format!("{e:#}"))),
    }
  }
  report
}

/// One import line, either format, without touching the store.
pub fn parse_line(line: &str) -> Result<ExportedUnit, String> {
  let line = line.trim();
  if line.starts_with('{') {
    let mut unit: ExportedUnit =
      serde_json::from_str(line).map_err(|e| format!("invalid JSON: {e}"))?;
    unit.subject = unit.subject.trim().to_string();
    unit.predicate = unit.predicate.trim().to_string();
    unit.object = unit.object.trim().to_string();
    unit.location = unit
      .location
      .map(|l| l.trim().to_string())
      .filter(|l| !l.is_empty());
    if unit.subject.is_empty() || unit.predicate.is_empty() || unit.object.is_empty() {
      return Err("subject, predicate and object must all be non-empty".to_string());
    }
    return Ok(unit);
  }
  let parts: Vec<&str> = line.split('|').map(str::trim).collect();
  if parts.len() < 3 || parts.len() > 4 {
    return Err(
      "expected `subject | predicate | object` with an optional `| location`, or a JSON object"
        .to_string(),
    );
  }
  if parts[..3].iter().any(|p| p.is_empty()) {
    return Err("subject, predicate and object must all be non-empty".to_string());
  }
  Ok(ExportedUnit {
    subject: parts[0].to_string(),
    predicate: parts[1].to_string(),
    inverse: String::new(),
    object: parts[2].to_string(),
    location: parts.get(3).filter(|l| !l.is_empty()).map(|l| l.to_string()),
    timestamp: None,
    agent: String::new(),
  })
}

/// The export line of a unit built from import fields, for tests and tooling.
#[allow(dead_code)]
pub fn to_unit(e: &ExportedUnit, inverse: &str) -> KnowledgeUnit {
  KnowledgeUnit {
    subject: e.subject.clone(),
    predicate: Predicate {
      name: e.predicate.clone(),
      inverse: inverse.to_string(),
    },
    object: e.object.clone(),
    location: e.location.clone(),
    timestamp: e
      .timestamp
      .map(|s| UNIX_EPOCH + Duration::from_secs(s))
      .unwrap_or_else(SystemTime::now),
    agent: e.agent.clone(),
  }
}

// TESTS
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn shorthand_lines() {
    let u = parse_line("  David | lives in | Madrid | Spain ").unwrap();
    assert_eq!(u.subject, "David");
    assert_eq!(u.predicate, "lives in");
    assert_eq!(u.object, "Madrid");
    assert_eq!(u.location.as_deref(), Some("Spain"));
    assert_eq!(u.timestamp, None);
    let u = parse_line("Ana | likes | tea").unwrap();
    assert_eq!(u.location, None);
    assert!(parse_line("Ana | likes").is_err());
    assert!(parse_line("Ana | | tea").is_err());
    assert!(parse_line("a | b | c | d | e").is_err());
  }

  #[test]
  fn import_report_round_trips_over_json() {
    let report = ImportReport {
      stored: 2,
      refreshed: 1,
      mapped: vec![(3, "resides in".into(), "lives in".into())],
      skipped: vec![(5, "invalid JSON: expected value".into())],
    };
    let line = serde_json::to_string(&report).unwrap();
    let back: ImportReport = serde_json::from_str(&line).unwrap();
    assert_eq!(back, report);
  }

  #[test]
  fn json_lines_round_trip() {
    let unit = KnowledgeUnit {
      subject: "David".into(),
      predicate: Predicate {
        name: "lives in".into(),
        inverse: "is home of".into(),
      },
      object: "Madrid".into(),
      location: Some("Spain".into()),
      timestamp: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
      agent: "main agent".into(),
    };
    let exported = ExportedUnit::from(&unit);
    let line = serde_json::to_string(&exported).unwrap();
    assert!(line.contains("\"timestamp\":1700000000"));
    let parsed = parse_line(&line).unwrap();
    assert_eq!(parsed, exported);
    assert_eq!(to_unit(&parsed, &parsed.inverse), unit);

    // Optional fields may be missing in hand-written JSON.
    let minimal = parse_line(r#"{"subject":"Ana","predicate":"likes","object":"tea"}"#).unwrap();
    assert_eq!(minimal.location, None);
    assert_eq!(minimal.agent, "");
    assert!(parse_line(r#"{"subject":"Ana","predicate":"likes"}"#).is_err());
    assert!(parse_line(r#"{"subject":" ","predicate":"likes","object":"tea"}"#).is_err());
    assert!(parse_line("{not json").is_err());
  }
}
