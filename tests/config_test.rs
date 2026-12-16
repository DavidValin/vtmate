use std::env::temp_dir;
use std::fs::File;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

// --- Stubs for binary modules ---------------------------------
mod tts {
  pub fn get_all_available_languages() -> Vec<&'static str> {
    vec!["en"]
  }
  pub fn voice_styles_dir_for(_tts: &str) -> Option<std::path::PathBuf> {
    None
  }
  pub fn get_voices_for(_tts: &str, lang: &str) -> Vec<String> {
    // Provide a voice matching the config
    if lang == "en" {
      vec!["bf_alice".to_string()]
    } else {
      vec![format!("voice-{}", lang)]
    }
  }
}

mod util {
  use std::path::PathBuf;
  pub fn get_user_home_path() -> Option<PathBuf> {
    Some(PathBuf::from("/tmp"))
  }
  pub fn terminate(code: i32) -> ! {
    std::process::exit(code)
  }
  /// Mirrors `crate::util::_strip_ansi`: config.rs's `--help` box-drawing
  /// (`wrap_in_box`/`build_options_body`) measures wrapped text width with
  /// this, so the stub needs to behave the same way, not just exist.
  pub fn _strip_ansi(s: &str) -> String {
    let mut result = String::new();
    let mut in_escape = false;
    for c in s.chars() {
      if in_escape {
        if c == 'm' {
          in_escape = false;
        }
        continue;
      }
      if c == '\x1b' {
        in_escape = true;
        continue;
      }
      result.push(c);
    }
    result
  }
}

mod log {
  pub fn log(_level: &str, _msg: &str) {}
}

mod llm {
  pub fn is_local_provider(provider: &str) -> bool {
    matches!(provider, "ollama" | "llama-server" | "openai-compatible")
  }
  pub fn is_cloud_provider(provider: &str) -> bool {
    matches!(provider, "openai" | "anthropic")
  }
  pub fn is_supported_provider(provider: &str) -> bool {
    is_local_provider(provider) || is_cloud_provider(provider)
  }
  pub fn supported_providers_list() -> String {
    "ollama, llama-server, openai-compatible, openai, anthropic".to_string()
  }
  pub fn api_key_env_var(_provider: &str) -> Option<&'static str> {
    Some("API_KEY")
  }
  pub fn resolve_api_key(_provider: &str, configured: &str) -> Option<String> {
    if configured.trim().is_empty() {
      None
    } else {
      Some(configured.to_string())
    }
  }
}

mod llm_cli {
  pub fn is_cli_provider(_provider: &str) -> bool {
    false
  }
}

mod tools {
  pub mod http_request {
    pub struct HttpToolDefinition {
      pub name: String,
    }
    pub struct HttpRequestDefinition {
      pub tool_definition: HttpToolDefinition,
    }
    pub fn load_http_request_definitions() -> Vec<HttpRequestDefinition> {
      vec![]
    }
  }
  // Mirrors `crate::tools::{todo::TOOL_NAMES, TODO_ALIAS, reserved_tool_names,
  // expand_tool_aliases, collapse_tool_aliases}`, which config.rs's tools
  // parsing, validation and writing call into.
  pub mod todo {
    pub const TOOL_NAMES: [&str; 7] = [
      "todo_define",
      "todo_update",
      "todo_list",
      "todo_get",
      "todo_get_item",
      "todo_set_status",
      "todo_delete",
    ];
  }
  pub const TODO_ALIAS: &str = "to-do";
  pub fn reserved_tool_names() -> Vec<&'static str> {
    let mut names = vec![
      "web_fetch",
      "search",
      "read_file",
      "glob",
      "grep",
      "apply_patch",
      "bash_command",
      "remember",
      "store_memory",
      "forget_memory",
      TODO_ALIAS,
    ];
    names.extend(todo::TOOL_NAMES);
    names
  }
  pub fn expand_tool_aliases<I, S>(names: I) -> Vec<String>
  where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
  {
    fn push(name: &str, out: &mut Vec<String>) {
      if !out.iter().any(|existing| existing == name) {
        out.push(name.to_string());
      }
    }
    let mut out: Vec<String> = Vec::new();
    for name in names {
      let name = name.as_ref().trim();
      if name.is_empty() {
        continue;
      }
      if name == TODO_ALIAS {
        for todo_name in todo::TOOL_NAMES {
          push(todo_name, &mut out);
        }
      } else {
        push(name, &mut out);
      }
    }
    out
  }
  pub fn collapse_tool_aliases(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
      if todo::TOOL_NAMES.contains(&name.as_str()) {
        if !out.iter().any(|n| n == TODO_ALIAS) {
          out.push(TODO_ALIAS.to_string());
        }
      } else if !out.iter().any(|n| n == name) {
        out.push(name.clone());
      }
    }
    out
  }
}

mod memory {
  // Mirrors the shape of src/memory/mod.rs; config.rs only needs the types
  // and a few entries to build its default [memory] / [predicates] sections.
  pub const DEFAULT_PREDICATES: &[(&str, &str)] = &[
    ("said", "was said by"),
    ("lives in", "is home of"),
    ("likes", "is liked by"),
  ];
  pub const DEFAULT_PREDICATES_ES: &[(&str, &str, &str)] = &[
    ("said", "dijo", "fue dicho por"),
    ("lives in", "vive en", "es el hogar de"),
    ("likes", "le gusta", "gusta a"),
  ];
  pub fn lang_key(language: &str) -> String {
    language.trim().to_lowercase().split(['-', '_']).next().unwrap_or("").to_string()
  }
}

#[path = "../src/config.rs"]
mod config;

use config::{
  Args, DaemonSettings, GeneralSettings, load_daemon_settings,
  load_general_settings, load_settings, persist_selected_agent, resolve_agents_path,
  resolve_settings_path, save_settings, select_agent, select_startup_agent, split_leading_sections,
  try_load_settings, validate_agent,
};

fn temp_settings(contents: &str) -> std::path::PathBuf {
  let mut path = temp_dir();
  path.push(format!(
    "vtmate_test_settings_{}_{}.ini",
    std::process::id(),
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos()
  ));
  let mut file = File::create(&path).expect("Failed to create temp config file");
  file
    .write_all(contents.as_bytes())
    .expect("Failed to write to temp config file");
  path
}

fn default_args() -> Args {
  Args {
    config: None,
    prompt: None,
    prompt_file: None,
    verbose: false,
    agent: None,
    list_voices: false,
    render_quicksheet_pdf: false,
    get_memories: false,
    get_memories_by_subject: None,
    get_memories_by_predicate: None,
    get_memories_by_object: None,
    get_memories_by_location: None,
    get_memories_by_agent: None,
    export_memories: None,
    import_memories: None,
    query_memory: None,
    ptt: None,
    debate: None,
    read_file: None,
    read_file_stdout: None,
    stt: None,
    quiet: false,
    save: false,
    save_html: false,
    max_turns: None,
    daemon: false,
    daemon_foreground: false,
    daemon_stop: false,
    daemon_status: false,
    no_banner: false,
    clone_voice: None,
    refine_voice: None,
  }
}

const AGENT_A: &str = r#"[agent]
name = main agent
language = en
tts = kokoro
voice = bf_alice
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You are a helpful assistant.
sound_threshold_peak = 0.1
end_silence_ms = 2000
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
voice_speed = 1.1
"#;

const AGENT_B: &str = r#"[agent]
name = explainer
language = en
tts = kokoro
voice = bf_alice
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You explain things.
sound_threshold_peak = 0.1
end_silence_ms = 2000
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
voice_speed = 1.1
"#;

#[test]
fn leading_sections_are_split_out_and_agents_still_parse() {
  // split_leading_sections works on either file: general/daemon go with the
  // settings file, system_prompt/agent with the agents file, but the parser
  // itself does not care which file it is fed.
  let contents = format!(
    "[general]\nselected_agent = explainer\n\n[daemon]\nllm_background_ptt_combo = ctrl+alt+q\n\n{}\n{}",
    AGENT_A, AGENT_B
  );
  let sections = split_leading_sections(&contents);
  assert!(sections.general.unwrap().contains("selected_agent = explainer"));
  assert!(sections.daemon.unwrap().contains("ctrl+alt+q"));
  assert!(sections.rest.starts_with("[agent]"));
  assert_eq!(sections.rest.matches("[agent]").count(), 2);

  // the agents file holds only [agent] (and [system_prompt]) sections
  let agents_path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let agents =
    load_settings(&agents_path, &default_args()).expect("agents parse on their own");
  assert_eq!(agents.len(), 2);
  assert_eq!(agents[0].name, "main agent");
  assert_eq!(agents[1].name, "explainer");

  // [general] and [daemon] live in the settings file instead
  let settings_path = temp_settings(&format!(
    "[general]\nselected_agent = explainer\n\n[daemon]\nllm_background_ptt_combo = ctrl+alt+q\n"
  ));
  let general = load_general_settings(&settings_path).unwrap();
  assert_eq!(general.selected_agent, "explainer");
  let daemon = load_daemon_settings(&settings_path).unwrap();
  assert_eq!(daemon.llm_background_ptt_combo, "ctrl+alt+q");
  assert_eq!(daemon.tts_background_combo, "ctrl+alt+r");
  assert_eq!(daemon.stt_and_paste_background_ptt_combo, "ctrl+alt+s");
  assert_eq!(daemon.llm_background_reset, DaemonSettings::default().llm_background_reset);
}

#[test]
fn try_load_settings_refuses_general_or_daemon_in_the_agents_file() {
  let path = temp_settings(&format!("[general]\nselected_agent = a\n\n{}", AGENT_A));
  let err = try_load_settings(&path, &default_args()).unwrap_err().to_string();
  assert!(err.contains("[general]"), "{}", err);

  let path = temp_settings(&format!(
    "[daemon]\nllm_background_reset = ctrl+q\n\n{}",
    AGENT_A
  ));
  let err = try_load_settings(&path, &default_args()).unwrap_err().to_string();
  assert!(err.contains("[daemon]"), "{}", err);
}

#[test]
fn agents_path_follows_dash_c_but_settings_path_never_does() {
  // the stubbed `util::get_user_home_path` above always returns /tmp
  assert_eq!(resolve_settings_path().unwrap(), std::path::PathBuf::from("/tmp/.vtmate/settings"));
  assert_eq!(resolve_agents_path(&default_args()).unwrap(), std::path::PathBuf::from("/tmp/.vtmate/agents"));

  let mut args = default_args();
  args.config = Some("/elsewhere/philosophers.txt".to_string());
  assert_eq!(
    resolve_agents_path(&args).unwrap(),
    std::path::PathBuf::from("/elsewhere/philosophers.txt")
  );
  // -c only ever redirects the agents file
  assert_eq!(resolve_settings_path().unwrap(), std::path::PathBuf::from("/tmp/.vtmate/settings"));
}

#[test]
fn missing_sections_give_defaults() {
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let general = load_general_settings(&path).unwrap();
  assert_eq!(general.selected_agent, "");
  let daemon = load_daemon_settings(&path).unwrap();
  assert_eq!(daemon.llm_background_ptt_combo, DaemonSettings::default().llm_background_ptt_combo);
  let agents = load_settings(&path, &default_args()).unwrap();
  let picked = select_agent(&agents, None, &general).unwrap();
  assert_eq!(picked.name, "main agent");
}

#[test]
fn select_agent_precedence() {
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let agents = load_settings(&path, &default_args()).unwrap();
  let general = GeneralSettings { selected_agent: "explainer".to_string() };
  assert_eq!(select_agent(&agents, None, &general).unwrap().name, "explainer");
  // -a wins over the persisted selection
  assert_eq!(
    select_agent(&agents, Some("main agent"), &general).unwrap().name,
    "main agent"
  );
  // unknown -a is an error
  assert!(select_agent(&agents, Some("nobody"), &general).is_err());
  // unknown persisted selection falls back to the first agent
  let general = GeneralSettings { selected_agent: "nobody".to_string() };
  assert_eq!(select_agent(&agents, None, &general).unwrap().name, "main agent");
}

#[test]
fn select_startup_agent_ignores_general_selection_under_dash_c() {
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let agents = load_settings(&path, &default_args()).unwrap();
  let general = GeneralSettings { selected_agent: "explainer".to_string() };

  // without -c the persisted selection applies
  let args = default_args();
  assert_eq!(select_startup_agent(&agents, &args, &general).unwrap().name, "explainer");

  // with -c it belongs to another agents file: the first agent starts
  let mut args = default_args();
  args.config = Some("/tmp/other-agents".to_string());
  assert_eq!(select_startup_agent(&agents, &args, &general).unwrap().name, "main agent");

  // -a still picks, and still fails when unknown
  args.agent = Some("explainer".to_string());
  assert_eq!(select_startup_agent(&agents, &args, &general).unwrap().name, "explainer");
  args.agent = Some("nobody".to_string());
  assert!(select_startup_agent(&agents, &args, &general).is_err());
}

#[test]
fn persist_selected_agent_inserts_section_on_top_and_keeps_agents() {
  // persist_selected_agent is a plain text rewrite, unconcerned with which
  // file it runs on; the agent text below the [general] it inserts is left
  // untouched byte for byte, whatever that text happens to be.
  let original = format!("\n{}\n{}", AGENT_A, AGENT_B);
  let path = temp_settings(&original);
  persist_selected_agent(&path, "explainer").unwrap();
  let after = std::fs::read_to_string(&path).unwrap();
  assert!(after.starts_with("[general]\nselected_agent = explainer\n\n"));
  assert!(after.ends_with(original.trim_start_matches('\n')));
  assert_eq!(load_general_settings(&path).unwrap().selected_agent, "explainer");
  assert_eq!(after.matches("[agent]").count(), 2);
}

#[test]
fn persist_selected_agent_replaces_only_that_line() {
  let original = format!(
    "[general]\nselected_agent = \"main agent\"\nother = keep me\n\n[daemon]\ntts_background_combo = ctrl+alt+t\n\n{}",
    AGENT_A
  );
  let path = temp_settings(&original);
  persist_selected_agent(&path, "explainer").unwrap();
  let after = std::fs::read_to_string(&path).unwrap();
  let expected = original.replace("selected_agent = \"main agent\"", "selected_agent = explainer");
  assert_eq!(after, expected);
  // a section without the key gets it appended right after the header block
  let path = temp_settings(&format!("[general]\n\n{}", AGENT_A));
  persist_selected_agent(&path, "main agent").unwrap();
  let after = std::fs::read_to_string(&path).unwrap();
  assert!(after.starts_with("[general]\n\nselected_agent = main agent\n[agent]"));
  assert_eq!(load_general_settings(&path).unwrap().selected_agent, "main agent");
}

#[test]
fn daemon_section_validation() {
  let path = temp_settings(&format!("[daemon]\nllm_background_ptt_combo = ctrl+alt+\n\n{}", AGENT_A));
  let err = load_daemon_settings(&path).unwrap_err().to_string();
  assert!(err.contains("llm_background_ptt_combo"), "{}", err);

  let path = temp_settings(&format!(
    "[daemon]\nllm_background_ptt_combo = ctrl+alt+r\n\n{}",
    AGENT_A
  ));
  let err = load_daemon_settings(&path).unwrap_err().to_string();
  assert!(err.contains("same shortcut"), "{}", err);

  let path = temp_settings(&format!(
    "[daemon]\nllm_background_ptt_combo = \"Ctrl+Alt+Q\"\nllm_background_reset = shift+f5\n\n{}",
    AGENT_A
  ));
  let d = load_daemon_settings(&path).unwrap();
  assert_eq!(d.llm_background_ptt_combo, "ctrl+alt+q");
  assert_eq!(d.llm_background_reset, "shift+f5");
}

#[test]
fn test_load_settings_with_double_quotes() {
  // Create a temporary config file with quoted values
  let mut path = temp_dir();
  path.push(format!(
    "vtmate_test_config_{}.ini",
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos()
  ));

  let contents = r#"
[agent]
name = "main agent"
language = "en"
tts = "kokoro"
voice = "bf_alice"
provider = "ollama"
baseurl = "http://127.0.0.1:11434"
model = "llama3.2:3b"
system_prompt = "You are a helpful assistant.\nYou assist the user without questions"
sound_threshold_peak = "0.1"
end_silence_ms = "2000"
ptt = "false"
whisper_model_path = "~/.whisper-models/ggml-tiny.bin"
voice_speed = 1.1
tools = web_fetch
"#;

  let mut file = File::create(&path).expect("Failed to create temp config file");
  file
    .write_all(contents.as_bytes())
    .expect("Failed to write to temp config file");

  // Prepare args with defaults
  let args = Args {
    config: None,
    prompt: None,
    prompt_file: None,
    verbose: false,
    agent: Some("main agent".to_string()),
    list_voices: false,
    render_quicksheet_pdf: false,
    get_memories: false,
    get_memories_by_subject: None,
    get_memories_by_predicate: None,
    get_memories_by_object: None,
    get_memories_by_location: None,
    get_memories_by_agent: None,
    export_memories: None,
    import_memories: None,
    query_memory: None,
    ptt: Some(true),
    debate: None,
    read_file: None,
    read_file_stdout: None,
    stt: None,
    quiet: false,
    save: false,
    save_html: false,
    max_turns: None,
    daemon: false,
    daemon_foreground: false,
    daemon_stop: false,
    daemon_status: false,
    no_banner: false,
    clone_voice: None,
    refine_voice: None,
  };

  let agents = load_settings(&path, &args).expect("Failed to load settings");
  assert_eq!(agents.len(), 1);
  let agent = &agents[0];
  assert_eq!(agent.name, "main agent");
  assert_eq!(agent.language, "en");
  assert_eq!(agent.tts, "kokoro");
  assert_eq!(agent.voice, "bf_alice");
  assert_eq!(agent.provider, "ollama");
  assert_eq!(agent.baseurl, "http://127.0.0.1:11434");
  assert_eq!(agent.model, "llama3.2:3b");
  assert_eq!(
    agent.system_prompt,
    "You are a helpful assistant.\nYou assist the user without questions"
  );
  assert_eq!(agent.ptt, true);
  assert_eq!(agent.sound_threshold_peak, 0.1);
  assert_eq!(agent.end_silence_ms, 2000);
  assert_eq!(agent.voice_speed, 1.1);
  assert_eq!(agent.whisper_model_path, "~/.whisper-models/ggml-tiny.bin");
  assert_eq!(agent.tools, vec!["web_fetch".to_string()]);
}

#[test]
fn test_tools_to_do_alias_expands_and_dedupes() {
  let mut path = temp_dir();
  path.push(format!(
    "vtmate_test_config_todo_alias_{}.ini",
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos()
  ));

  // "to-do" expands to all seven todo_* tools; repeating the alias must not
  // produce duplicates.
  let contents = r#"
[agent]
name = "main agent"
language = "en"
tts = "kokoro"
voice = "bf_alice"
provider = "ollama"
baseurl = "http://127.0.0.1:11434"
model = "llama3.2:3b"
system_prompt = "You are a helpful assistant."
sound_threshold_peak = "0.1"
end_silence_ms = "2000"
ptt = "false"
whisper_model_path = "~/.whisper-models/ggml-tiny.bin"
voice_speed = 5.0
tools = to-do, to-do, web_fetch
"#;

  let mut file = File::create(&path).expect("Failed to create temp config file");
  file
    .write_all(contents.as_bytes())
    .expect("Failed to write to temp config file");

  let args = Args {
    config: None,
    prompt: None,
    prompt_file: None,
    verbose: false,
    agent: Some("main agent".to_string()),
    list_voices: false,
    render_quicksheet_pdf: false,
    get_memories: false,
    get_memories_by_subject: None,
    get_memories_by_predicate: None,
    get_memories_by_object: None,
    get_memories_by_location: None,
    get_memories_by_agent: None,
    export_memories: None,
    import_memories: None,
    query_memory: None,
    ptt: Some(true),
    debate: None,
    read_file: None,
    read_file_stdout: None,
    stt: None,
    quiet: false,
    save: false,
    save_html: false,
    max_turns: None,
    daemon: false,
    daemon_foreground: false,
    daemon_stop: false,
    daemon_status: false,
    no_banner: false,
    clone_voice: None,
    refine_voice: None,
  };

  let agents = load_settings(&path, &args).expect("Failed to load settings");
  let agent = &agents[0];
  assert_eq!(
    agent.tools,
    vec![
      "todo_define".to_string(),
      "todo_update".to_string(),
      "todo_list".to_string(),
      "todo_get".to_string(),
      "todo_get_item".to_string(),
      "todo_set_status".to_string(),
      "todo_delete".to_string(),
      "web_fetch".to_string(),
    ]
  );
}

#[test]
fn test_tools_rejects_an_individual_todo_tool_listed_on_its_own() {
  let mut path = temp_dir();
  path.push(format!(
    "vtmate_test_config_todo_individual_{}.ini",
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos()
  ));

  // "todo_get" listed directly (not via "to-do") must be refused, so an
  // agent can never end up with only part of the todo tool set.
  let contents = r#"
[agent]
name = "main agent"
language = "en"
tts = "kokoro"
voice = "bf_alice"
provider = "ollama"
baseurl = "http://127.0.0.1:11434"
model = "llama3.2:3b"
system_prompt = "You are a helpful assistant."
sound_threshold_peak = "0.1"
end_silence_ms = "2000"
ptt = "false"
whisper_model_path = "~/.whisper-models/ggml-tiny.bin"
voice_speed = 5.0
tools = todo_get
"#;

  let mut file = File::create(&path).expect("Failed to create temp config file");
  file
    .write_all(contents.as_bytes())
    .expect("Failed to write to temp config file");

  let args = Args {
    config: None,
    prompt: None,
    prompt_file: None,
    verbose: false,
    agent: Some("main agent".to_string()),
    list_voices: false,
    render_quicksheet_pdf: false,
    get_memories: false,
    get_memories_by_subject: None,
    get_memories_by_predicate: None,
    get_memories_by_object: None,
    get_memories_by_location: None,
    get_memories_by_agent: None,
    export_memories: None,
    import_memories: None,
    query_memory: None,
    ptt: Some(true),
    debate: None,
    read_file: None,
    read_file_stdout: None,
    stt: None,
    quiet: false,
    save: false,
    save_html: false,
    max_turns: None,
    daemon: false,
    daemon_foreground: false,
    daemon_stop: false,
    daemon_status: false,
    no_banner: false,
    clone_voice: None,
    refine_voice: None,
  };

  let err = load_settings(&path, &args).expect_err("an individual todo_* tool must be refused");
  assert!(
    err.to_string().contains("to-do"),
    "error should point at the 'to-do' alias: {}",
    err
  );
}

#[test]
fn test_load_settings() {
  // Create a temporary config file with quoted values
  let mut path = temp_dir();
  path.push(format!(
    "vtmate_test_config_{}.ini",
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos()
  ));

  let contents = r#"
[agent]
name = main agent
language = en
tts = kokoro
voice = bf_alice
provider = ollama
baseurl = http://127.0.0.1:11434
model = llama3.2:3b
system_prompt = You are a helpful assistant.\nYou assist the user without questions
sound_threshold_peak = 0.1
end_silence_ms = 2000
ptt = true
whisper_model_path = ~/.whisper-models/ggml-tiny.bin
voice_speed = 1.1
tools = web_fetch
"#;

  let mut file = File::create(&path).expect("Failed to create temp config file");
  file
    .write_all(contents.as_bytes())
    .expect("Failed to write to temp config file");

  // Prepare args with defaults
  let args = Args {
    config: None,
    prompt: None,
    prompt_file: None,
    verbose: false,
    agent: Some("Test Agent".to_string()),
    list_voices: false,
    render_quicksheet_pdf: false,
    get_memories: false,
    get_memories_by_subject: None,
    get_memories_by_predicate: None,
    get_memories_by_object: None,
    get_memories_by_location: None,
    get_memories_by_agent: None,
    export_memories: None,
    import_memories: None,
    query_memory: None,
    ptt: None,
    debate: None,
    read_file: None,
    read_file_stdout: None,
    stt: None,
    quiet: false,
    save: false,
    save_html: false,
    max_turns: None,
    daemon: false,
    daemon_foreground: false,
    daemon_stop: false,
    daemon_status: false,
    no_banner: false,
    clone_voice: None,
    refine_voice: None,
  };

  let agents = load_settings(&path, &args).expect("Failed to load settings");
  assert_eq!(agents.len(), 1);
  let agent = &agents[0];
  assert_eq!(agent.name, "main agent");
  assert_eq!(agent.language, "en");
  assert_eq!(agent.tts, "kokoro");
  assert_eq!(agent.voice, "bf_alice");
  assert_eq!(agent.provider, "ollama");
  assert_eq!(agent.baseurl, "http://127.0.0.1:11434");
  assert_eq!(agent.model, "llama3.2:3b");
  assert_eq!(
    agent.system_prompt,
    "You are a helpful assistant.\nYou assist the user without questions"
  );
  assert_eq!(agent.ptt, true);
  assert_eq!(agent.sound_threshold_peak, 0.1);
  assert_eq!(agent.end_silence_ms, 2000);
  assert_eq!(agent.voice_speed, 1.1);
  assert_eq!(agent.whisper_model_path, "~/.whisper-models/ggml-tiny.bin");
  assert_eq!(agent.tools, vec!["web_fetch".to_string()]);
}

#[test]
fn unknown_section_is_reported_and_headers_are_case_insensitive() {
  // a typo'd header used to be swallowed into the first agent block and
  // surface as `missing field name`
  let path = temp_settings(
    "[Deamon]\nllm_background_reset = ctrl+alt+x\n\n[agent]\nname = a\nlanguage = en\ntts = supertonic3\nvoice = M1\nprovider = ollama\nmodel = m\nbaseurl = http://127.0.0.1:11434\nsystem_prompt = x\n",
  );
  let err = load_settings(&path, &default_args()).unwrap_err().to_string();
  assert!(err.contains("unknown section [Deamon]"), "{}", err);

  let sections = split_leading_sections("[General]\nselected_agent = a\n[DAEMON]\n[Agent]\nname = a\n");
  assert!(sections.unknown.is_empty());
  assert!(sections.general.is_some() && sections.daemon.is_some());
  assert!(sections.rest.starts_with("[agent]\n"), "{:?}", sections.rest);
}


// ---------------------------------------------------------------
//  [system_prompt] blocks
// ---------------------------------------------------------------

/// An agent block whose `system_prompt` line is `prompt`.
fn agent_with_prompt(name: &str, prompt: &str) -> String {
  format!(
    "[agent]\nname = {}\nlanguage = en\ntts = kokoro\nvoice = bf_alice\nprovider = ollama\nbaseurl = http://127.0.0.1:11434\nmodel = llama3.2:3b\nsystem_prompt = {}\nsound_threshold_peak = 0.1\nend_silence_ms = 2000\nptt = true\nwhisper_model_path = ~/.whisper-models/ggml-tiny.bin\nvoice_speed = 1.1\n",
    name, prompt
  )
}

#[test]
fn system_prompt_block_is_referenced_with_at_and_kept_verbatim() {
  let contents = format!(
    "[system_prompt]\nname = planner\n---\nYou assist the user.\n\nStandards:\n  1. Tasks and subtasks.\n  2. Each task is \"[ ] <task name>\".\n---\n\n{}",
    agent_with_prompt("planner", "@planner")
  );
  let sections = split_leading_sections(&contents);
  assert!(sections.prompt_errors.is_empty(), "{:?}", sections.prompt_errors);
  assert_eq!(sections.prompts.len(), 1);
  // the block never reaches the text that gets split on [agent]
  assert!(
    sections.rest.trim_start().starts_with("[agent]"),
    "{:?}",
    sections.rest
  );

  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).expect("agent with @ref parses");
  assert_eq!(
    agents[0].system_prompt,
    "You assist the user.\n\nStandards:\n  1. Tasks and subtasks.\n  2. Each task is \"[ ] <task name>\"."
  );
}

#[test]
fn block_body_keeps_backslash_n_but_inline_prompt_expands_it() {
  // a multiline block already has real new lines: \n stays as typed
  let contents = format!(
    "[system_prompt]\nname = raw\n---\nline one\nliteral \\n stays\n---\n\n{}{}",
    agent_with_prompt("block", "@raw"),
    agent_with_prompt("inline", "You are nice\\nreply nicely")
  );
  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents[0].system_prompt, "line one\nliteral \\n stays");
  assert_eq!(agents[1].system_prompt, "You are nice\nreply nicely");
}

#[test]
fn inline_prompts_keep_working() {
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents[0].system_prompt, "You are a helpful assistant.");

  // quoted, and a literal leading '@' via the @@ escape. Only the first
  // character is escaped: a '@' anywhere else needs nothing.
  let contents = format!(
    "{}{}",
    agent_with_prompt("quoted", "\"You are @home\\nbe brief\""),
    agent_with_prompt("at", "@@everyone listen")
  );
  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents[0].system_prompt, "You are @home\nbe brief");
  assert_eq!(agents[1].system_prompt, "@everyone listen");
}

#[test]
fn body_may_contain_headers_comments_and_keys() {
  let body = "[agent] is just text here\n# not a comment\n; neither is this\nkey = value\n  [ ] indented task";
  let contents = format!(
    "[system_prompt]\nname = tricky\n---\n{}\n---\n\n{}",
    body,
    agent_with_prompt("a", "@tricky")
  );
  let sections = split_leading_sections(&contents);
  assert!(sections.unknown.is_empty(), "{:?}", sections.unknown);
  assert_eq!(sections.rest.matches("[agent]").count(), 1);

  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents.len(), 1);
  assert_eq!(agents[0].system_prompt, body);
}

#[test]
fn a_longer_fence_wraps_a_body_containing_three_dashes() {
  let contents = format!(
    "[system_prompt]\nname = md\n----\nintro\n---\noutro\n----\n\n{}",
    agent_with_prompt("a", "@md")
  );
  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents[0].system_prompt, "intro\n---\noutro");
}

#[test]
fn blocks_can_be_declared_after_the_agents_that_use_them() {
  let contents = format!(
    "{}\n[system_prompt]\nname = late\n---\ndefined below\n---\n",
    agent_with_prompt("a", "@late")
  );
  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents[0].system_prompt, "defined below");
}

#[test]
fn malformed_blocks_and_unknown_refs_are_reported() {
  let cases: [(&str, &str); 4] = [
    // unterminated fence
    (
      "[system_prompt]\nname = a\n---\nbody with no closing fence\n",
      "is not closed",
    ),
    // no name
    ("[system_prompt]\n---\nbody\n---\n", "has no 'name'"),
    // duplicated name
    (
      "[system_prompt]\nname = dup\n---\none\n---\n[system_prompt]\nname = dup\n---\ntwo\n---\n",
      "duplicated [system_prompt] name 'dup'",
    ),
    // invalid name
    (
      "[system_prompt]\nname = two words\n---\nbody\n---\n",
      "invalid [system_prompt] name",
    ),
  ];
  for (block, expected) in cases {
    let path = temp_settings(&format!("{}\n{}", block, agent_with_prompt("a", "hi")));
    let err = load_settings(&path, &default_args())
      .unwrap_err()
      .to_string();
    assert!(err.contains(expected), "{} -> {}", expected, err);
  }

  let path = temp_settings(&format!(
    "[system_prompt]\nname = known\n---\nbody\n---\n\n{}",
    agent_with_prompt("a", "@missing")
  ));
  let err = load_settings(&path, &default_args())
    .unwrap_err()
    .to_string();
  assert!(err.contains("unknown system_prompt '@missing'"), "{}", err);
  assert!(err.contains("known"), "{}", err);
}

#[test]
fn a_crlf_body_arrives_without_carriage_returns() {
  let sections =
    split_leading_sections("[system_prompt]\r\nname = a\r\n---\r\nline one\r\nline two\r\n---\r\n");
  assert_eq!(
    sections.prompts.get("a").map(|s| s.as_str()),
    Some("line one\nline two")
  );
}

#[test]
fn system_prompt_header_is_case_insensitive() {
  let sections = split_leading_sections("[SYSTEM_PROMPT]\nname = a\n---\nbody\n---\n");
  assert!(sections.unknown.is_empty(), "{:?}", sections.unknown);
  assert_eq!(sections.prompts.get("a").map(|s| s.as_str()), Some("body"));
}

#[test]
fn persist_selected_agent_leaves_prompt_blocks_untouched() {
  // a body holding lines that look like headers and like the key we rewrite
  let contents = format!(
    "[general]\nselected_agent = a\n\n[system_prompt]\nname = p\n---\n[general]\nselected_agent = NOT THIS\n---\n\n{}",
    agent_with_prompt("a", "@p")
  );
  let path = temp_settings(&contents);
  persist_selected_agent(&path, "b").unwrap();
  let written = std::fs::read_to_string(&path).unwrap();
  assert!(written.contains("selected_agent = b"), "{}", written);
  assert!(written.contains("selected_agent = NOT THIS"), "{}", written);
  assert_eq!(load_general_settings(&path).unwrap().selected_agent, "b");
  // the prompt block's body reads back exactly as written, '[general]' line
  // and all - it is never mistaken for a real section header
  let sections = split_leading_sections(&written);
  assert_eq!(
    sections.prompts.get("p").map(|s| s.as_str()),
    Some("[general]\nselected_agent = NOT THIS")
  );
}

// --- writing the settings file back (the Ctrl+S popup) ----------

/// The prompt of the agent named `name` once the file has been read back.
fn prompt_of(path: &std::path::Path, name: &str) -> String {
  load_settings(path, &default_args())
    .unwrap()
    .into_iter()
    .find(|a| a.name == name)
    .unwrap()
    .system_prompt
}

#[test]
fn saving_writes_only_prompt_and_agent_sections() {
  // save_settings only ever writes the agents file: no [general], no
  // [daemon] - selected_agent is persist_selected_agent's job, on the
  // settings file, and [daemon] is never touched from here at all.
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let agents = load_settings(&path, &default_args()).unwrap();

  save_settings(&path, &agents).unwrap();

  let written = std::fs::read_to_string(&path).unwrap();
  assert!(!written.contains("[general]"), "{}", written);
  assert!(!written.contains("[daemon]"), "{}", written);
  assert!(written.starts_with("[agent]"), "{}", written);
  // every value survives the round trip, in order
  assert_eq!(load_settings(&path, &default_args()).unwrap(), agents);
}

#[test]
fn every_agent_section_comes_before_every_system_prompt_section() {
  // agents are what most people open the file to look at - a block-worthy
  // prompt on the very first agent must not push it below the rest.
  let long = (1..=8)
    .map(|i| format!("line {}", i))
    .collect::<Vec<_>>()
    .join("\\n");
  let path = temp_settings(&format!("{}{}", agent_with_prompt("a", &long), AGENT_A));
  let agents = load_settings(&path, &default_args()).unwrap();

  save_settings(&path, &agents).unwrap();

  let written = std::fs::read_to_string(&path).unwrap();
  let last_agent = written.rfind("[agent]").expect("an [agent] section");
  let first_prompt = written.find("[system_prompt]").expect("a [system_prompt] section");
  assert!(last_agent < first_prompt, "{}", written);
}

#[test]
fn an_added_agent_is_written_and_an_removed_one_is_gone() {
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let mut agents = load_settings(&path, &default_args()).unwrap();
  agents.remove(0);
  let mut extra = agents[0].clone();
  extra.name = "third".to_string();
  extra.system_prompt = "You are the third one.".to_string();
  agents.push(extra);

  save_settings(&path, &agents).unwrap();

  let reloaded = load_settings(&path, &default_args()).unwrap();
  let names: Vec<&str> = reloaded.iter().map(|a| a.name.as_str()).collect();
  assert_eq!(names, vec!["explainer", "third"]);
  assert_eq!(prompt_of(&path, "third"), "You are the third one.");
}

#[test]
fn a_prompt_over_five_lines_is_written_as_a_block() {
  let long = (1..=8)
    .map(|i| format!("line {}", i))
    .collect::<Vec<_>>()
    .join("\\n");
  let path = temp_settings(&agent_with_prompt("a", &long));
  let agents = load_settings(&path, &default_args()).unwrap();
  assert_eq!(agents[0].system_prompt.lines().count(), 8);

  save_settings(&path, &agents).unwrap();

  let written = std::fs::read_to_string(&path).unwrap();
  assert!(written.contains("[system_prompt]"), "{}", written);
  assert!(written.contains("name = a_prompt"), "{}", written);
  assert!(written.contains("system_prompt = @a_prompt"), "{}", written);
  assert_eq!(prompt_of(&path, "a"), agents[0].system_prompt);
}

#[test]
fn a_prompt_of_five_lines_or_less_stays_inline() {
  let short = "one\\ntwo\\nthree";
  let path = temp_settings(&agent_with_prompt("a", short));
  let agents = load_settings(&path, &default_args()).unwrap();

  save_settings(&path, &agents).unwrap();

  let written = std::fs::read_to_string(&path).unwrap();
  assert!(!written.contains("[system_prompt]"), "{}", written);
  assert!(
    written.contains("system_prompt = one\\ntwo\\nthree"),
    "{}",
    written
  );
  assert_eq!(prompt_of(&path, "a"), "one\ntwo\nthree");
}

#[test]
fn a_prompt_that_came_from_a_block_keeps_its_name() {
  let body = "l1\nl2\nl3\nl4\nl5\nl6\nl7";
  let contents = format!(
    "[system_prompt]\nname = shared\n---\n{}\n---\n\n{}\n{}",
    body,
    agent_with_prompt("a", "@shared"),
    agent_with_prompt("b", "@shared")
  );
  let path = temp_settings(&contents);
  let agents = load_settings(&path, &default_args()).unwrap();

  save_settings(&path, &agents).unwrap();

  let written = std::fs::read_to_string(&path).unwrap();
  assert!(written.contains("name = shared"), "{}", written);
  // both agents share the one block, so no copy of it is made
  assert_eq!(written.matches("[system_prompt]").count(), 1, "{}", written);
  assert_eq!(prompt_of(&path, "a"), body);
  assert_eq!(prompt_of(&path, "b"), body);
}

#[test]
fn two_agents_editing_a_shared_prompt_apart_get_a_block_each() {
  let body = "l1\nl2\nl3\nl4\nl5\nl6\nl7";
  let contents = format!(
    "[system_prompt]\nname = shared\n---\n{}\n---\n\n{}\n{}",
    body,
    agent_with_prompt("a", "@shared"),
    agent_with_prompt("b", "@shared")
  );
  let path = temp_settings(&contents);
  let mut agents = load_settings(&path, &default_args()).unwrap();
  agents[1].system_prompt = format!("{}\nand more", body);

  save_settings(&path, &agents).unwrap();

  let written = std::fs::read_to_string(&path).unwrap();
  assert_eq!(written.matches("[system_prompt]").count(), 2, "{}", written);
  assert_eq!(prompt_of(&path, "a"), body);
  assert_eq!(prompt_of(&path, "b"), format!("{}\nand more", body));
}

#[test]
fn a_prompt_the_inline_form_would_eat_is_written_as_a_block() {
  for prompt in [
    "  padded with spaces  ",
    "# looks like a comment",
    "\"fully quoted\"",
    "a literal \\n escape",
    "@starts with an at sign",
  ] {
    let path = temp_settings(&agent_with_prompt("a", "placeholder"));
    let mut agents = load_settings(&path, &default_args()).unwrap();
    agents[0].system_prompt = prompt.to_string();
    save_settings(&path, &agents).unwrap();
    assert_eq!(prompt_of(&path, "a"), prompt, "prompt: {:?}", prompt);
  }
}

#[test]
fn a_body_holding_a_fence_is_wrapped_in_a_longer_one() {
  let body = "l1\nl2\n---\nl4\nl5\nl6\nl7";
  let path = temp_settings(&agent_with_prompt("a", "placeholder"));
  let mut agents = load_settings(&path, &default_args()).unwrap();
  agents[0].system_prompt = body.to_string();
  save_settings(&path, &agents).unwrap();
  assert_eq!(prompt_of(&path, "a"), body);
}

#[test]
fn saving_over_a_missing_file_writes_a_whole_one() {
  let path = temp_settings(&format!("{}\n{}", AGENT_A, AGENT_B));
  let agents = load_settings(&path, &default_args()).unwrap();
  std::fs::remove_file(&path).unwrap();

  save_settings(&path, &agents).unwrap();

  assert_eq!(load_settings(&path, &default_args()).unwrap(), agents);
}

#[test]
fn validate_agent_reports_what_load_settings_would_refuse() {
  let path = temp_settings(AGENT_A);
  let mut agent = load_settings(&path, &default_args()).unwrap().remove(0);
  assert!(validate_agent(&agent).is_empty());

  agent.provider = "not a provider".to_string();
  agent.voice_speed = 12.0;
  let problems = validate_agent(&agent);
  assert_eq!(problems.len(), 2, "{:?}", problems);

  // and the file it would produce is refused the same way when read back
  save_settings(&path, &[agent]).unwrap();
  assert!(try_load_settings(&path, &default_args()).is_err());
}

/// `--save-html` is a normal long flag; `-s-html` is the single dash spelling
/// rewritten by `normalize_argv`, since clap only knows long options after `--`.
#[test]
fn save_html_is_accepted_in_both_spellings_and_is_independent_from_save() {
  use clap::Parser;
  let parse = |argv: &[&str]| config::Args::parse_from(config::normalize_argv(argv.to_vec()));

  let bare = parse(&["vtmate"]);
  assert!(!bare.save && !bare.save_html);

  let long = parse(&["vtmate", "--save-html"]);
  assert!(long.save_html && !long.save);

  let dashed = parse(&["vtmate", "-s-html"]);
  assert!(dashed.save_html && !dashed.save);

  // both exports at once: a .txt with the whole session audio, and the folder
  let both = parse(&["vtmate", "-s", "-s-html"]);
  assert!(both.save && both.save_html);

  // -s alone must not turn the html export on
  let txt_only = parse(&["vtmate", "--save"]);
  assert!(txt_only.save && !txt_only.save_html);
}

/// `--max-turns` caps a debate; it takes a count of one or more and is optional.
#[test]
fn max_turns_is_optional_and_refuses_a_zero_count() {
  use clap::Parser;
  let parse = |argv: &[&str]| config::Args::try_parse_from(config::normalize_argv(argv.to_vec()));

  assert_eq!(parse(&["vtmate"]).unwrap().max_turns, None);
  assert_eq!(
    parse(&["vtmate", "--debate", "a", "b", "why", "--max-turns", "6"])
      .unwrap()
      .max_turns,
    Some(6)
  );
  // a debate of zero turns is not a debate
  assert!(parse(&["vtmate", "--max-turns", "0"]).is_err());
  assert!(parse(&["vtmate", "--max-turns", "-1"]).is_err());
}

/// The daemon is voice-only and hotkey driven: a debate cannot run inside it.
#[test]
fn debate_cannot_be_combined_with_daemon_mode() {
  use clap::Parser;
  let parse = |argv: &[&str]| config::Args::try_parse_from(config::normalize_argv(argv.to_vec()));

  // each on its own is fine
  assert!(parse(&["vtmate", "--debate", "god", "devil", "why"]).is_ok());
  assert!(parse(&["vtmate", "--daemon"]).is_ok());

  // together they are refused, whichever order they are written in
  assert!(parse(&["vtmate", "--daemon", "--debate", "god", "devil", "why"]).is_err());
  assert!(parse(&["vtmate", "--debate", "god", "devil", "why", "--daemon"]).is_err());
  assert!(parse(&["vtmate", "--daemon-foreground", "--debate", "god", "devil", "why"]).is_err());
}
