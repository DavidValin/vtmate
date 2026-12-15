// ------------------------------------------------------------------
//  Daemon mode: detached background vtmate driven by global shortcuts
// ------------------------------------------------------------------

pub mod controller;
pub mod desktop;
pub mod hotkeys;
pub mod ipc;
pub mod paths;
pub mod server;

use crate::config::{self, Args};
use crate::engine;
use crate::state::{self, GLOBAL_STATE};
use crate::util;
use crossbeam_channel::unbounded;
use global_hotkey::GlobalHotKeyManager;
use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::prelude::*;
use ipc::{ClientMsg, ServerMsg, StatusView};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

// API
// ------------------------------------------------------------------

/// Exit code of the child when a shortcut could not be grabbed.
pub const EXIT_HOTKEYS_TAKEN: i32 = 3;
/// Exit code of the child when the settings could not be loaded.
pub const EXIT_BAD_SETTINGS: i32 = 2;

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

static STOPPING: AtomicBool = AtomicBool::new(false);

/// `vtmate --daemon`: validate the settings here (we have a terminal), then
/// start the detached child and wait until it answers on the socket.
pub fn spawn_detached(args: &Args) -> ! {
  if let Some(status) = ipc::probe(PROBE_TIMEOUT) {
    if status.daemon {
      println!(
        "vtmate daemon already running (pid {}, agent '{}'). Run `vtmate` to attach.",
        status.pid, status.agent
      );
    } else {
      // Its socket must stay: removing the runtime files here would cut it off.
      println!(
        "✗ a vtmate terminal session (pid {}) is running and owns the memory store. Close it first, then start the daemon.",
        status.pid
      );
    }
    plain_exit(1);
  }
  paths::remove_runtime_files();

  // Settings errors print here instead of in the child (whose output is discarded).
  let _ = config::ensure_settings_file();
  let _ = config::ensure_agents_file();
  let settings_path = match config::resolve_settings_path() {
    Ok(p) => p,
    Err(e) => {
      println!("✗ {}", e);
      plain_exit(1);
    }
  };
  let agents_path = match config::resolve_agents_path(args) {
    Ok(p) => p,
    Err(e) => {
      println!("✗ {}", e);
      plain_exit(1);
    }
  };
  let mut check_args = args.clone();
  check_args.ptt = Some(true);
  let agents = match config::load_settings(&agents_path, &check_args) {
    Ok(a) => a,
    Err(e) => {
      println!("✗ Failed to load settings: {}", e);
      plain_exit(1);
    }
  };
  let general = config::load_general_settings(&settings_path).unwrap_or_default();
  if let Err(e) = config::select_agent(&agents, args.agent.as_deref(), &general) {
    println!("✗ {}", e);
    plain_exit(1);
  }
  let daemon_settings = match config::load_daemon_settings(&settings_path) {
    Ok(d) => d,
    Err(e) => {
      println!("✗ {}", e);
      plain_exit(1);
    }
  };
  if let Err(e) = config::load_memory_settings(&settings_path) {
    println!("✗ Failed to load settings: {}", e);
    plain_exit(1);
  }

  let exe = match std::env::current_exe() {
    Ok(p) => p,
    Err(e) => {
      println!("✗ cannot locate the vtmate executable: {}", e);
      plain_exit(1);
    }
  };
  let mut cmd = Command::new(exe);
  cmd.arg("--daemon-foreground");
  if let Some(cfg) = &args.config {
    cmd.arg("-c").arg(cfg);
  }
  if let Some(agent) = &args.agent {
    cmd.arg("-a").arg(agent);
  }
  if args.verbose {
    cmd.arg("--verbose");
  }
  if args.save {
    cmd.arg("-s");
  }
  if args.save_html {
    cmd.arg("--save-html");
  }
  cmd
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
  #[cfg(unix)]
  {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe and only touches this process.
    unsafe {
      cmd.pre_exec(|| {
        libc::setsid();
        Ok(())
      });
    }
  }
  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
  }
  let mut child = match cmd.spawn() {
    Ok(c) => c,
    Err(e) => {
      println!("✗ cannot start the daemon: {}", e);
      plain_exit(1);
    }
  };

  print!("⋯ starting vtmate daemon...");
  let _ = std::io::Write::flush(&mut std::io::stdout());
  let deadline = Instant::now() + Duration::from_secs(60);
  loop {
    if let Ok(Some(status)) = child.try_wait() {
      println!("\r\x1b[K");
      match std::fs::read_to_string(paths::start_error_file()) {
        Ok(err) if status.code() == Some(EXIT_HOTKEYS_TAKEN) => {
          println!(
            "✗ vtmate daemon not started: these shortcuts are already taken by another application:"
          );
          for line in err.lines().filter(|l| !l.trim().is_empty()) {
            println!("   {}", line);
          }
          println!(
            "   Change them in {} under [daemon].",
            settings_path.display()
          );
        }
        Ok(err) => {
          println!("✗ vtmate daemon not started:");
          for line in err.lines().filter(|l| !l.trim().is_empty()) {
            println!("   {}", line);
          }
        }
        Err(_) => {
          println!(
            "✗ vtmate daemon failed to start (exit {}), see {}",
            status.code().unwrap_or(-1),
            paths::log_file().display()
          );
        }
      }
      let _ = std::fs::remove_file(paths::start_error_file());
      plain_exit(1);
    }
    if let Some(status) = ipc::probe(Duration::from_millis(300)) {
      println!(
        "\r\x1b[K✓ vtmate daemon started (pid {}), agent '{}'",
        status.pid, status.agent
      );
      print_shortcut_help(&daemon_settings);
      plain_exit(0);
    }
    if Instant::now() >= deadline {
      println!(
        "\r\x1b[K▲  daemon did not answer within 60s; it may still be loading models. See {}",
        paths::log_file().display()
      );
      plain_exit(1);
    }
    thread::sleep(Duration::from_millis(100));
  }
}

/// One `How: <colored combo in the middle>` line, wrapping the rest of the
/// sentence in yellow and the shortcut itself in green.
fn how_line(before: &str, combo: &str, after: &str) {
  println!("    How: \x1b[33m{}\x1b[32m{}\x1b[33m{}\x1b[0m", before, combo, after);
}

/// What each [daemon] shortcut does and how to use it, printed once right
/// after the daemon starts. `--daemon-status` shows the bare combos instead
/// (see `print_status_view`) - this is the one-time onboarding version.
fn print_shortcut_help(d: &config::DaemonSettings) {
  println!();
  println!("  llm_background_ptt_combo:");
  how_line(
    "Push ",
    &d.llm_background_ptt_combo,
    " while you talk and then release (select a text to add context)",
  );
  println!("    What: Ask the selected agent via voice and listen the reply");
  println!(
    "    e.g. ai voice conversation, find information, ask about a text selection, ..."
  );
  println!();

  println!("  llm_background_reset:");
  how_line("Press ", &d.llm_background_reset, " once");
  println!("    What: stops ongoing playback");
  println!();
  how_line("Press ", &d.llm_background_reset, " twice");
  println!("    What: resets the llm conversation (and stops saving if session is being saved)");

  println!();

  println!("  tts_background_combo:");
  how_line("Select a text and press ", &d.tts_background_combo, " once");
  println!("    What: Reads with voice the selected text");
  println!("    e.g. read emails, books, articles, websites, ...");
  println!();

  println!("  stt_and_paste_background_ptt_combo:");
  how_line(
    "Push ",
    &d.stt_and_paste_background_ptt_combo,
    " while you talk and then release",
  );
  println!("    What: turns your voice speech into text and pastes it in the screen");
  println!("    e.g. write emails with voice, write notes quickly with voice, ...");
  println!();

  println!("vtmate is running in background, use shortcuts above to use it or");
  println!("run vtmate to attach, vtmate --daemon-stop to stop.");
}

/// `vtmate --daemon-stop`
pub fn stop_running() -> ! {
  // a terminal session answering on the socket is not ours to stop
  let Some(status) = ipc::probe(PROBE_TIMEOUT).filter(|s| s.daemon) else {
    println!("vtmate daemon is not running.");
    plain_exit(0);
  };
  let pid = status.pid;
  if let Ok(stream) = ipc::connect() {
    let (reader, mut writer) = stream.split();
    let mut reader = std::io::BufReader::new(reader);
    if ipc::write_msg(&mut writer, &ClientMsg::Stop).is_ok() {
      let _ = ipc::read_msg::<_, ServerMsg>(&mut reader);
    }
  }
  let deadline = Instant::now() + Duration::from_secs(5);
  while paths::pid_alive(pid) && Instant::now() < deadline {
    thread::sleep(Duration::from_millis(100));
  }
  if paths::pid_alive(pid) {
    println!("▲  vtmate daemon (pid {}) did not stop in time.", pid);
    plain_exit(1);
  }
  paths::remove_runtime_files();
  println!("✓ vtmate daemon stopped (pid {}).", pid);
  plain_exit(0);
}

/// `vtmate --daemon-status`
pub fn print_status() -> ! {
  match ipc::probe(PROBE_TIMEOUT) {
    Some(s) if s.daemon => {
      print_status_view(&s);
      plain_exit(0);
    }
    Some(s) => {
      println!(
        "vtmate daemon is not running (a vtmate terminal session, pid {}, owns the memory store).",
        s.pid
      );
      plain_exit(1);
    }
    None => {
      println!("vtmate daemon is not running.");
      plain_exit(1);
    }
  }
}

pub fn print_status_view(s: &StatusView) {
  println!(
    "vtmate daemon running: pid {}, version {}, {}",
    s.pid,
    s.version,
    if s.ready { "ready" } else { "loading models" }
  );
  println!("   agent:   {}", s.agent);
  println!("   clients: {}", s.clients);
  println!("   uptime:  {}s", s.uptime_s);
  for (setting, combo) in &s.hotkeys {
    println!("   {:<36} {}", setting, combo);
  }
}

/// Orderly stop from any thread (IPC Stop, signal). Never blocks the caller.
pub fn request_stop() {
  if STOPPING.swap(true, Ordering::SeqCst) {
    return;
  }
  thread::spawn(|| {
    crate::log::log("info", "daemon stopping");
    on_exit();
    std::process::exit(0);
  });
}

/// Terminal sessions (conversation, quiet, debate): own the daemon socket for
/// as long as the process runs, so `vtmate --import-memories` typed in another
/// terminal is executed by this process, the only one sled lets open the store
/// (`server::handle_connection` answers status and imports, refuses attach
/// and control). When another vtmate already owns the socket it also owns
/// the store, so this session runs without memory and says so, instead of
/// failing on sled's lock at the first recall. Nothing to own when memory is
/// off in the settings.
pub fn serve_session_socket() {
  if !crate::memory::settings().enabled {
    return;
  }
  match bind_listener() {
    Ok(listener) => {
      let _ = server::INFO.set(server::DaemonInfo {
        hotkeys: Vec::new(),
        started: Instant::now(),
      });
      // `util::terminate` is the exit path every close funnels through; a
      // crash leaves the file behind, and `probe` / `bind_listener` treat a
      // socket nobody answers on as stale.
      util::set_exit_hook(Box::new(|| {
        #[cfg(unix)]
        {
          let _ = std::fs::remove_file(paths::socket_file());
        }
      }));
      // no controller in a terminal session: the client-event receiver is
      // dropped, and the server only ever reaches it for daemon messages
      let (tx_client, _rx_client) = unbounded::<server::ClientEvent>();
      thread::spawn(move || server::server_thread(listener, tx_client));
    }
    Err(e) => {
      let reason = format!("{}; this session runs without memory", e);
      crate::log::log("warning", &format!("memory: {}", reason));
      crate::memory::mark_unavailable(reason);
    }
  }
}

/// Tell attached clients goodbye and remove the runtime files. Runs from
/// `util::terminate` (exit hook), the panic hook and `request_stop`.
pub fn on_exit() {
  if let Some(reg) = server::REGISTRY.get() {
    reg.broadcast(ServerMsg::Bye {
      reason: "stopping".to_string(),
    });
    // give the writer threads a moment to flush
    thread::sleep(Duration::from_millis(150));
  }
  paths::remove_runtime_files();
}

/// `vtmate --daemon-foreground`: the daemon process itself.
pub fn run_foreground(args: &Args) -> ! {
  let _ = crate::log::set_file_sink(&paths::log_file());
  crate::log::log(
    "info",
    &format!("vtmate daemon {} starting", env!("CARGO_PKG_VERSION")),
  );
  util::set_exit_hook(Box::new(on_exit));
  std::panic::set_hook(Box::new(|info| {
    crate::log::log("error", &format!("panic: {}", info));
    on_exit();
  }));
  let _ = std::fs::remove_file(paths::start_error_file());

  // ---------------------------------------------------
  // settings
  // ---------------------------------------------------
  let _ = config::ensure_settings_file();
  let _ = config::ensure_agents_file();
  let settings_path =
    config::resolve_settings_path().unwrap_or_else(|e| fail_start(&e.to_string(), EXIT_BAD_SETTINGS));
  let mut args = args.clone();
  args.ptt = Some(true); // the mic opens only while a push-to-talk combo is held
  let agents_path = config::resolve_agents_path(&args)
    .unwrap_or_else(|e| fail_start(&e.to_string(), EXIT_BAD_SETTINGS));
  let agents = config::load_settings(&agents_path, &args).unwrap_or_else(|e| {
    fail_start(
      &format!("Failed to load settings: {}", e),
      EXIT_BAD_SETTINGS,
    )
  });
  let general = config::load_general_settings(&settings_path).unwrap_or_default();
  let settings = config::select_agent(&agents, args.agent.as_deref(), &general)
    .unwrap_or_else(|e| fail_start(&e, EXIT_BAD_SETTINGS));
  let daemon_settings = config::load_daemon_settings(&settings_path)
    .unwrap_or_else(|e| fail_start(&e.to_string(), EXIT_BAD_SETTINGS));
  crate::memory::configure(
    config::load_memory_settings(&settings_path)
      .unwrap_or_else(|e| fail_start(&e.to_string(), EXIT_BAD_SETTINGS)),
  );

  // ---------------------------------------------------
  // global shortcuts: must all be free, else we do not start
  // ---------------------------------------------------
  if std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var_os("DISPLAY").is_none() {
    crate::log::log(
      "warning",
      "Wayland session: global shortcuts need X11 (or XWayland with DISPLAY set)",
    );
  }
  let hotkeys = hotkeys::HotkeySet::parse(&daemon_settings)
    .unwrap_or_else(|e| fail_start(&e, EXIT_BAD_SETTINGS));
  let manager = GlobalHotKeyManager::new().unwrap_or_else(|e| {
    fail_start(
      &format!(
        "cannot access the desktop for global shortcuts: {} (global shortcuts need X11 on Linux)",
        e
      ),
      EXIT_BAD_SETTINGS,
    )
  });
  if let Err(taken) = hotkeys.register_all(&manager) {
    let mut msg = String::new();
    for (setting, combo) in &taken {
      msg.push_str(&format!("{} ({})\n", combo, setting));
    }
    fail_start(&msg, EXIT_HOTKEYS_TAKEN);
  }
  let _ = server::INFO.set(server::DaemonInfo {
    hotkeys: hotkeys.describe(),
    started: Instant::now(),
  });

  // ---------------------------------------------------
  // pid + socket (before the models, so `--daemon` returns quickly)
  // ---------------------------------------------------
  if let Err(e) = paths::write_pid() {
    fail_start(
      &format!("cannot write {}: {}", paths::pid_file().display(), e),
      EXIT_BAD_SETTINGS,
    );
  }
  let listener = bind_listener().unwrap_or_else(|e| {
    fail_start(
      &format!("cannot open the daemon socket: {}", e),
      EXIT_BAD_SETTINGS,
    )
  });
  let (tx_client, rx_client) = unbounded::<server::ClientEvent>();
  thread::spawn({
    let tx_client = tx_client.clone();
    move || server::server_thread(listener, tx_client)
  });

  // ---------------------------------------------------
  // state
  // ---------------------------------------------------
  let state = std::sync::Arc::new(state::AppState::with_agent(
    settings.clone(),
    agents.clone(),
    false,
    settings_path.clone(),
    agents_path.clone(),
  ));
  state.daemon_mode.store(true, Ordering::Relaxed);
  state.recording_paused.store(true, Ordering::Relaxed);
  // the daemon only opens the mic while a combo is held, whatever the file says
  *state.ptt_override.lock().unwrap() = args.ptt;
  GLOBAL_STATE.set(state.clone()).ok();
  // Set here rather than left for conversation_thread's own seeding: that
  // only runs after crate::stt::init loads the Whisper model, which can take
  // a few seconds, and an attaching client's bottom bar would otherwise miss
  // the SAVING tag until it does.
  if args.save {
    state.save_enabled.store(true, Ordering::Relaxed);
  }
  if args.save_html {
    state.save_html_enabled.store(true, Ordering::Relaxed);
  }

  // ---------------------------------------------------
  // assets, channels, threads
  // ---------------------------------------------------
  crate::assets::ensure_assets_env();
  crate::assets::ensure_supertonic2_assets();
  crate::assets::ensure_supertonic3_assets();
  if crate::memory::settings().enabled {
    // extraction, recall and ipc imports all embed with this model
    crate::assets::ensure_memory_embedding_assets();
    crate::embedding::warm_up();
  }

  let channels = engine::Channels::new();
  crate::log::set_tx_ui_sender(channels.tx_ui.clone());
  thread::spawn({
    let rx_ui = channels.rx_ui.clone();
    let state = state.clone();
    move || server::ui_sink_thread(rx_ui, state)
  });

  let (tx_action, rx_action) = unbounded::<crate::conversation::DaemonAction>();
  let eng = engine::start(
    &state,
    &settings,
    channels,
    engine::EngineOptions {
      quiet: false,
      save: args.save,
      save_html: args.save_html,
      initial_prompt: None,
      tx_action: Some(tx_action),
    },
  )
  .unwrap_or_else(|e| fail_start(&format!("audio setup failed: {}", e), EXIT_BAD_SETTINGS));
  // memory notices ("Imported 3 memories", "Remembered: ...") reach attached
  // terminals through the UI sink like every other line
  let _ = crate::memory::TX_UI.set(eng.tx_ui.clone());

  thread::spawn({
    let inputs = controller::ControllerInputs {
      state: state.clone(),
      hotkeys,
      rx_action,
      rx_client,
      tx_ui: eng.tx_ui.clone(),
      tx_tts: eng.tx_tts.clone(),
      tts_done_rx: eng.tts_done_rx.clone(),
      tx_utt: eng.tx_utt.clone(),
      stop_play_tx: eng.stop_play_tx.clone(),
      tx_cmd_conv: eng.tx_cmd_conv.clone(),
    };
    move || controller::controller_thread(inputs)
  });

  crate::log::log(
    "info",
    &format!(
      "daemon ready to take shortcuts (agent '{}', pid {})",
      settings.name,
      std::process::id()
    ),
  );
  // The hotkey manager must stay alive for the whole daemon life.
  let _keep = manager;
  hotkeys::run_platform_loop()
}

// PRIVATE
// ------------------------------------------------------------------

/// Exit from a control command: no raw mode was enabled, so no terminal
/// restoration is needed (and its escape sequences would just be printed).
fn plain_exit(code: i32) -> ! {
  let _ = std::io::Write::flush(&mut std::io::stdout());
  std::process::exit(code)
}

fn fail_start(msg: &str, code: i32) -> ! {
  crate::log::log("error", &format!("daemon not started: {}", msg.trim()));
  let _ = std::fs::write(paths::start_error_file(), format!("{}\n", msg.trim()));
  let _ = std::fs::remove_file(paths::pid_file());
  #[cfg(unix)]
  {
    let _ = std::fs::remove_file(paths::socket_file());
  }
  std::process::exit(code);
}

fn bind_listener() -> std::io::Result<interprocess::local_socket::Listener> {
  let name = paths::socket_name()?;
  match ListenerOptions::new().name(name.clone()).create_sync() {
    Ok(l) => Ok(l),
    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
      if let Some(status) = ipc::probe(PROBE_TIMEOUT) {
        let who = if status.daemon {
          "another vtmate daemon"
        } else {
          "a vtmate terminal session"
        };
        return Err(std::io::Error::new(
          std::io::ErrorKind::AddrInUse,
          format!("{} (pid {}) is running and owns the memory store", who, status.pid),
        ));
      }
      #[cfg(unix)]
      {
        let _ = std::fs::remove_file(paths::socket_file());
      }
      ListenerOptions::new().name(name).create_sync()
    }
    Err(e) => Err(e),
  }
}
