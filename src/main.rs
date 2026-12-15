use crate::util::{get_user_home_path, terminate};
use clap::Parser;
use cpal::traits::DeviceTrait;
use crossbeam_channel::{bounded, unbounded};
use crossterm::terminal::{self};

use ctrlc;
use std::io::IsTerminal;
use std::process;
use std::sync::{Arc, OnceLock, atomic::Ordering};
use std::thread;
use std::time::Duration;
use std::time::Instant;

mod assets;
mod attach;
mod audio;
mod compose;
mod config;
mod conversation;
mod daemon;
mod engine;
mod html_export;
mod keyboard;
mod llm;
mod llm_cli;
mod log;
mod playback;
mod record;
mod settings_ui;
mod spoken_numbers;
mod state;
mod stt;
mod text_field;
mod tools;
mod tts;
mod ui;
mod ui_file_browser;
mod util;
mod memory;
mod memory_ui;
mod embedding;

use crate::conversation::Command;

static START_INSTANT: OnceLock<Instant> = OnceLock::new();

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  // Internal: the compose popup runs this binary again to read a PDF, so a
  // file the parser chokes on can only ever take this child process down.
  {
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "--extract-pdf-text") {
      match raw.next() {
        Some(path) => crate::compose::print_pdf_text(std::path::Path::new(&path)),
        None => std::process::exit(2),
      }
    }
  }
  crate::audio::install_alsa_error_handler();
  crate::audio::ensure_alsa_plugin_dir();

  let argv = crate::config::normalize_argv(std::env::args_os());
  if argv.iter().any(|a| a == "--help" || a == "-h") {
    crate::config::print_help(&argv);
  }
  let mut args = crate::config::Args::parse_from(argv);

  // Force quiet mode if stdin is not a terminal and input is read from pipe
  let stdin_is_tty = std::io::stdin().is_terminal();
  if args.read_file.as_deref() == Some("-") || args.prompt_file.as_deref() == Some("-") {
    if !stdin_is_tty {
      // in stdin mode keyword poll doesn't work, therefore force quiet mode
      args.quiet = true;
    }
  }
  crate::log::set_verbose(args.verbose || false);
  let _ = START_INSTANT.get_or_init(Instant::now);

  // Ctrl-C handler to set should_exit flag
  let should_exit = Arc::new(std::sync::atomic::AtomicBool::new(false));
  ctrlc::set_handler(move || {
    crate::util::terminate(0);
  })
  .expect("Error setting Ctrl-C handler");

  // ---------------------------------------------------
  // handle --render-quicksheet-pdf
  // ---------------------------------------------------
  if args.render_quicksheet_pdf {
    let out_path = std::path::Path::new("quicksheet.pdf");
    match std::fs::write(out_path, assets::quicksheet_pdf_bytes()) {
      Ok(()) => {
        println!("quicksheet.pdf saved in the current directory");
        util::terminate(0);
      }
      Err(e) => {
        eprintln!("✗ failed to write {}: {}", out_path.display(), e);
        util::terminate(1);
      }
    }
  }

  // ---------------------------------------------------
  // daemon mode: control commands, the daemon itself, auto-attach
  // ---------------------------------------------------
  if args.daemon_status {
    daemon::print_status();
  }
  if args.daemon_stop {
    daemon::stop_running();
  }
  if args.daemon {
    daemon::spawn_detached(&args);
  }
  if args.daemon_foreground {
    daemon::run_foreground(&args);
  }
  let bare_conversation_mode = args.read_file.is_none()
    && args.read_file_stdout.is_none()
    && args.prompt.is_none()
    && args.prompt_file.is_none()
    && !args.quiet
    && args.debate.is_none()
    && !args.list_voices
    && args.stt.is_none();
  if bare_conversation_mode {
    // A terminal session answering instead of a daemon takes no attach: this
    // run goes on as its own session (without memory, which that one owns).
    if daemon::ipc::probe(Duration::from_millis(300)).is_some_and(|s| s.daemon) {
      attach::run(&args);
    }
    // A daemon process exists but did not answer in time (busy, still
    // starting): give it a few seconds before running a separate session.
    if let Some(pid) = daemon::paths::read_pid().filter(|p| daemon::paths::pid_alive(*p)) {
      for _ in 0..10 {
        thread::sleep(Duration::from_millis(300));
        if daemon::ipc::probe(Duration::from_millis(500)).is_some_and(|s| s.daemon) {
          attach::run(&args);
        }
      }
      println!(
        "▲  a vtmate daemon (pid {}) is running but does not answer; starting a separate terminal session",
        pid
      );
      thread::sleep(Duration::from_millis(1500));
    }
  }

  // make sure the user has the whisper + tts models unpacked
  assets::ensure_assets_env();
  assets::ensure_supertonic2_assets();
  assets::ensure_supertonic3_assets();
  assets::ensure_memory_embedding_assets();
  // long-term memory: load the sentence embedding model off the critical path
  embedding::warm_up();

  // ---------------------------------------------------
  // setup thread communication channels
  // ---------------------------------------------------
  let channels = engine::Channels::new();
  log::set_tx_ui_sender(channels.tx_ui.clone());

  if !util::terminal_supported() {
    log::log(
      "error",
      "Terminal does not support colors or emojis. Please use a different terminal. continuing...",
    );
    // do not exit; allow the program to continue for debugging
  }

  // ---------------------------------------------------
  // handle --list-voices
  // ---------------------------------------------------
  if args.list_voices {
    tts::print_voices();
    util::terminate(0);
  }

  // ---------------------------------------------------
  // handle -r-stdout <FILENAME|->
  // ---------------------------------------------------
  if let Some(ref read_stdout_input) = args.read_file_stdout {
    run_read_stdout_cli(read_stdout_input, &args);
  }

  // ---------------------------------------------------
  // handle --stt <WAV_FILE|->
  // ---------------------------------------------------
  if let Some(ref stt_input) = args.stt {
    run_stt_cli(stt_input, &args);
  }

  // ---------------------------------------------------
  // handle --clone-voice / --refine-voice
  // ---------------------------------------------------
  if let Some(clone_args) = &args.clone_voice {
    let [voice_name, language, wav_file, ref_text] = &clone_args[..] else {
      unreachable!("clap num_args = 4 guarantees exactly 4 values");
    };
    run_clone_voice_cli(voice_name, language, wav_file, ref_text, false);
  }
  if let Some(refine_args) = &args.refine_voice {
    let [voice_name, language, wav_file, ref_text] = &refine_args[..] else {
      unreachable!("clap num_args = 4 guarantees exactly 4 values");
    };
    run_clone_voice_cli(voice_name, language, wav_file, ref_text, true);
  }

  // ---------------------------------------------------
  // quiet mode validation
  // ---------------------------------------------------
  if args.quiet
    && args.prompt.is_none()
    && args.prompt_file.is_none()
    && !(args.read_file.as_deref() == Some("-"))
  {
    println!("✗ Quiet mode requires either one of the next options: -p or -i.\n");
    util::terminate(1);
  }

  // ---------------------------------------------------
  // handle --read-file
  // ---------------------------------------------------
  if let Some(ref filename) = args.read_file {
    // Enable raw mode for keyboard input
    let _ = terminal::enable_raw_mode();

    // Load settings first to get agent configuration
    let _ = config::ensure_settings_file();
    let _ = config::ensure_agents_file();
    let settings_path = config::resolve_settings_path()?;
    let agents_path = config::resolve_agents_path(&args)?;

    let agents = match config::load_settings(&agents_path, &args) {
      Ok(v) => v,
      Err(e) => {
        let _ = terminal::disable_raw_mode();
        eprintln!("✗ Failed to load settings: {}", e);
        std::process::exit(1);
      }
    };

    // Select agent: -a, else [general] selected_agent, else the first one
    let general = config::load_general_settings(&settings_path).unwrap_or_default();
    let settings = match config::select_startup_agent(&agents, &args, &general) {
      Ok(a) => a,
      Err(e) => {
        let _ = terminal::disable_raw_mode();
        eprintln!("✗ {}", e);
        std::process::exit(1);
      }
    };

    // Read the filename or stdin
    let content = util::read_file(filename);

    // Read-file mode speaks as one agent for the whole run, so its engine is
    // loaded up front and the first phrase does not pay for it. Conversation
    // mode follows the agents in play instead - see tts::apply_residency.
    tts::load_engine_named(&settings.tts)?;

    // Initialize global state for TTS thread
    let app_state = Arc::new(state::AppState::with_agent(
      settings.clone(),
      agents.clone(),
      args.quiet,
      settings_path.clone(),
      agents_path.clone(),
    ));
    state::GLOBAL_STATE.set(app_state.clone()).unwrap();

    // Setup audio output for TTS
    let host = cpal::default_host();
    let out_dev = audio::pick_output_stream(&host).unwrap_or_else(|msg| {
      crate::log::log("error", &format!("{}", msg));
      util::terminate(1)
    });

    let out_cfg_supported = out_dev.default_output_config()?;
    let out_cfg: cpal::StreamConfig = out_cfg_supported.clone().into();
    let out_sample_rate = out_cfg.sample_rate.0;
    let out_channels = out_cfg.channels;

    // Setup channels for TTS and playback
    let (tx_play, rx_play) = bounded::<audio::AudioChunk>(1);
    let (tx_tts, rx_tts) = unbounded::<(String, u64, String)>();
    let (tts_done_tx, tts_done_rx) = crossbeam_channel::unbounded();
    let (stop_play_tx, stop_play_rx) = unbounded::<()>();
    // Command channel for undo
    let (tx_cmd_conv, _rx_cmd_conv) = unbounded::<Command>();

    let interrupt_counter = app_state.interrupt_counter.clone();

    // Start TTS thread
    let _tts_handle = thread::spawn({
      let out_sample_rate = out_sample_rate.clone();
      let tx_play = tx_play.clone();
      let interrupt_counter = interrupt_counter.clone();
      let stop_play_tx = stop_play_tx.clone();

      move || {
        tts::tts_thread(
          out_sample_rate,
          tx_play,
          interrupt_counter,
          rx_tts,
          stop_play_tx,
          tts_done_tx,
        )
        .unwrap();
      }
    });

    // Start playback thread
    let playback_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate_until_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let volume = Arc::new(std::sync::Mutex::new(1.0_f32));

    let ui_state = state::UiState {
      thinking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      playing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      agent_speaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      peak: Arc::new(std::sync::Mutex::new(0.0)),
      spinner_index: 0,
      quiet: args.quiet,
    };

    // Setup WAV writer and txt export for read mode, same as conversation
    // mode: only when `-s` asks for it, not unconditionally, and named the
    // same way (`<localtime>_<uuid>`) rather than after the file being read,
    // so a second read of the same file never collides with the first.
    let home_dir = get_user_home_path().unwrap();
    let read_dir = home_dir.join(".vtmate").join("read-files");
    let mut txt_path: Option<std::path::PathBuf> = None;
    if args.save {
      std::fs::create_dir_all(&read_dir).ok();
      let stem = format!(
        "{}_{}",
        chrono::Local::now().format("%Y-%m-%d_%H-%M-%S"),
        &uuid::Uuid::new_v4().to_string()[..8]
      );
      let wav_path = read_dir.join(format!("{}.wav", stem));
      txt_path = Some(read_dir.join(format!("{}.txt", stem)));
      let wav_tx = audio::init_wav_writer(&wav_path, 0);
      playback::set_wav_tx(wav_tx);
    }

    let _play_handle = thread::spawn({
      let playback_active = playback_active.clone();
      let gate_until_ms = gate_until_ms.clone();
      let paused = paused.clone();
      let volume = volume.clone();

      move || {
        playback::playback_thread(
          &START_INSTANT,
          out_dev.clone(),
          out_cfg_supported.clone(),
          out_cfg.clone(),
          rx_play,
          stop_play_rx,
          playback_active,
          gate_until_ms,
          paused,
          out_channels,
          ui_state,
          volume,
        )
      }
    });

    // Split content into phrases (by newlines or periods). Reading a file
    // speaks the fenced ``` code as well: you asked for the file to be read,
    // and the code is part of it. Only an agent's replies skip it.
    // Speaking is split at punctuation, showing and navigating are not: a line
    // holding several sentences is one line on screen and one stop for the
    // arrows, and each of its sentences is spoken on its own.
    let split = util::split_text_for_tts(&content, false);
    let phrases: Vec<String> = split.iter().map(|p| p.text.clone()).collect();
    let tts_texts: Vec<String> = split.iter().map(|p| p.tts.clone()).collect();
    let line_of: Vec<usize> = split.iter().map(|p| p.line).collect();
    let line_starts: Vec<usize> = (0..split.len())
      .filter(|&i| i == 0 || split[i - 1].line != split[i].line)
      .collect();

    println!("≡ Reading {} phrases from '{}'", phrases.len(), filename);

    // State for phrase navigation
    let current_phrase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tts_paused = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Channel for triggering display updates
    let (display_update_tx, display_update_rx) = unbounded::<()>();

    // Spawn keyboard handler thread for read-file mode
    let _key_handle = thread::spawn({
      let current_phrase = current_phrase.clone();
      let tts_paused = tts_paused.clone();
      let should_exit = should_exit.clone();
      let interrupt_counter = interrupt_counter.clone();
      let stop_play_tx = stop_play_tx.clone();
      let display_update_tx = display_update_tx.clone();
      let line_of = line_of.clone();
      let line_starts = line_starts.clone();
      let (tx_ui_dummy, _rx_ui_dummy) = bounded::<String>(1); // Dummy channel for read-file mode

      move || {
        let read_file_mode = keyboard::ReadFileMode {
          current_phrase,
          tts_paused,
          should_exit,
          display_update_tx,
          line_of,
          line_starts,
        };

        keyboard::keyboard_thread(
          tx_ui_dummy,
          Arc::new(std::sync::atomic::AtomicBool::new(false)), // dummy recording_paused
          stop_play_tx,
          interrupt_counter,
          Some(read_file_mode),
          tx_cmd_conv,
          None,
        )
      }
    });

    // Clear screen and prepare for phrase display
    use crossterm::{cursor, execute, terminal as term};
    use std::io::{Write, stdout};
    let mut out = stdout();
    execute!(
      out,
      term::Clear(term::ClearType::All),
      cursor::MoveTo(0, 0),
      cursor::Hide
    )
    .unwrap();

    // The lines already read: everything above line `line`. Derived rather than
    // accumulated, so a line spoken as several phrases is shown once, and stays
    // highlighted until the last of them has been read.
    let lines_before = |line: usize| -> Vec<String> {
      line_starts[..line.min(line_starts.len())]
        .iter()
        .map(|&i| phrases[i].clone())
        .collect()
    };

    // A block can hold several source lines (see `split_text_for_tts`), so
    // the column has to be reset before each of them: raw mode does not
    // translate a bare '\n' into a carriage return, and without one every
    // line after the first keeps whatever column the previous line ended on.
    fn print_block(out: &mut std::io::Stdout, block: &str, highlight: bool) {
      for line in block.split('\n') {
        execute!(out, cursor::MoveToColumn(0)).unwrap();
        if highlight {
          println!("\x1b[33m{}\x1b[0m", line);
        } else {
          println!("{}", line);
        }
      }
    }

    // Helper function to update display
    let update_display =
      |out: &mut std::io::Stdout, completed: &[String], current: Option<&str>| {
        execute!(out, term::Clear(term::ClearType::All), cursor::MoveTo(0, 0)).unwrap();

        // Show all completed phrases (unhighlighted)
        for phrase in completed {
          print_block(out, phrase, false);
        }

        // Show current phrase with highlight (yellow background, black text)
        if let Some(curr) = current {
          print_block(out, curr, true);
        }

        out.flush().unwrap();
      };

    let mut last_idx = 0;
    // how many times the current phrase has been queued again after being
    // cancelled before it could be heard
    let mut retries = 0usize;

    // Main TTS loop
    loop {
      if should_exit.load(Ordering::SeqCst) {
        terminate(0)
      }

      let idx = current_phrase.load(Ordering::SeqCst);

      if idx >= phrases.len() {
        break;
      }

      // Handle keyboard navigation - user jumped to a different line
      if idx != last_idx {
        // show the new line as current straight away: waiting until it
        // starts speaking leaves the highlight a step behind the key presses
        update_display(&mut out, &lines_before(line_of[idx]), Some(&phrases[idx]));
      }

      // Which way the reader is travelling, so that phrases with nothing to
      // speak are stepped over in that direction rather than always forwards.
      let moving_back = idx < last_idx;
      if idx != last_idx {
        retries = 0;
      }

      // Always update last_idx to current
      last_idx = idx;

      // Check for display update requests from keyboard navigation
      while display_update_rx.try_recv().is_ok() {
        // Consume all pending updates
      }

      if tts_paused.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
        continue;
      }

      let phrase = &phrases[idx];

      if !phrase.is_empty() {
        // Text for TTS: code blocks removed, special characters stripped
        let cleaned = tts_texts[idx].clone();
        if cleaned.trim().is_empty() {
          // Nothing to speak here: source code inside ``` fences, or a line of
          // punctuation. Step over it, but in the direction of travel. Always
          // stepping forwards made it impossible to move back past a code
          // block: pressing UP landed on it and it immediately jumped forward
          // again. It is still shown, it is just never spoken.
          let step_to = if moving_back && idx > 0 {
            idx - 1
          } else {
            idx + 1
          };
          // only if nothing moved underneath us: a key press between the check
          // and the write used to skip a phrase
          let _ = current_phrase.compare_exchange(
            idx,
            step_to,
            Ordering::SeqCst,
            Ordering::SeqCst,
          );
        } else {
          // Show this line as current (highlighted) - THIS IS WHEN IT STARTS PLAYING
          update_display(&mut out, &lines_before(line_of[idx]), Some(phrase));

          // Throw away completion signals belonging to a phrase we navigated
          // away from. The TTS thread reports "done" for an interrupted phrase
          // too, and that stale signal would end this one the instant it
          // starts, sending us straight on to the next phrase: going back a
          // phrase would bounce forward again.
          while tts_done_rx.try_recv().is_ok() {}

          let expected_interrupt = interrupt_counter.load(Ordering::SeqCst);
          tx_tts
            .send((cleaned, expected_interrupt, settings.voice.clone()))
            .unwrap();

          // Wait for the synthesiser to report that THIS phrase is ready. The
          // report carries the phrase's interrupt epoch, so a late report from
          // a phrase we walked away from is recognised and ignored instead of
          // being taken as this one's, which used to end the phrase before a
          // sound came out and jump to the next.
          let mut navigated_away = false;
          let mut synthesized = false;
          let synth_deadline = Instant::now() + Duration::from_secs(30);
          while !synthesized {
            // keys that cancel out (UP then DOWN) leave us on the same phrase
            // but cancel the one already queued, so watch the epoch as well
            if current_phrase.load(Ordering::SeqCst) != idx
              || interrupt_counter.load(Ordering::SeqCst) != expected_interrupt
            {
              navigated_away = true;
              break;
            }
            if should_exit.load(Ordering::SeqCst) {
              break;
            }
            match tts_done_rx.try_recv() {
              Ok(epoch) if epoch == expected_interrupt => synthesized = true,
              Ok(_) => {} // an abandoned phrase reporting in late
              Err(_) => {
                if Instant::now() >= synth_deadline {
                  break;
                }
                thread::sleep(Duration::from_millis(10));
              }
            }
          }
          if navigated_away {
            continue; // queue this phrase again, or move to the chosen one
          }

          // Then wait for the sound itself. It follows synthesis within
          // milliseconds; if it never arrives the phrase was thrown away
          // somewhere, so queue it again rather than skip it or stall.
          let start_deadline = Instant::now() + Duration::from_secs(2);
          while !playback_active.load(Ordering::Relaxed) {
            if current_phrase.load(Ordering::SeqCst) != idx
              || interrupt_counter.load(Ordering::SeqCst) != expected_interrupt
            {
              navigated_away = true;
              break;
            }
            if should_exit.load(Ordering::SeqCst) {
              break;
            }
            if Instant::now() >= start_deadline {
              if retries < 2 {
                retries += 1;
                navigated_away = true; // send it again
              }
              break;
            }
            thread::sleep(Duration::from_millis(10));
          }
          if navigated_away {
            continue;
          }

          // NOW wait for playback to finish - PHRASE STAYS HIGHLIGHTED DURING PLAYBACK
          while playback_active.load(Ordering::Relaxed) {
            // Check if user navigated away
            if current_phrase.load(Ordering::SeqCst) != idx {
              navigated_away = true;
              break;
            }
            // interrupted while speaking, but left on this same phrase
            if interrupt_counter.load(Ordering::SeqCst) != expected_interrupt {
              navigated_away = true;
              break;
            }
            if should_exit.load(Ordering::SeqCst) {
              break;
            }
            thread::sleep(Duration::from_millis(20));
          }

          // Check if we navigated away before marking as completed
          if navigated_away {
            continue; // Skip to next iteration
          }

          // Add extra delay to ensure audio has fully played
          thread::sleep(Duration::from_millis(100));

          // NOW that playback is done, move the line from current to completed
          // (unhighlighted) - but only once its last phrase has been spoken,
          // otherwise the line loses its highlight halfway through being read
          let line_done =
            idx + 1 >= phrases.len() || line_of[idx + 1] != line_of[idx];
          if line_done {
            update_display(&mut out, &lines_before(line_of[idx] + 1), None);
          } else {
            update_display(&mut out, &lines_before(line_of[idx]), Some(phrase));
          }

          // Only auto-advance if we didn't navigate
          // Auto-advance only if we weren't interrupted or navigated away
          let start_idx = idx;
          // ... existing code remains ...
          // After playback finished
          let _ = current_phrase.compare_exchange(
            start_idx,
            start_idx + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
          );
        }
      } else {
        // Empty phrase (e.g. produced by a stray period on its own line): step
        // over it the same way, following the direction of travel.
        let step_to = if moving_back && idx > 0 {
          idx - 1
        } else {
          idx + 1
        };
        let _ = current_phrase.compare_exchange(
          idx,
          step_to,
          Ordering::SeqCst,
          Ordering::SeqCst,
        );
      }
    }

    print!("\r✓ All phrases completed\n\r");
    if let Some(txt_path) = &txt_path {
      if let Err(e) = audio::write_txt(txt_path, &content) {
        eprintln!("Failed to write txt: {}", e);
      }
    }

    execute!(out, cursor::Show).unwrap();
    let _ = terminal::disable_raw_mode();
    util::terminate(0);
  }

  let _ = terminal::enable_raw_mode();
  env_logger::init();
  // Not whisper_rs::install_logging_hooks(): it hands ggml's and whisper.cpp's
  // logs to the `log` crate through a backend feature release builds do not
  // enable, which silently dropped them - including the message behind a fatal
  // CUDA error. crate::log's callback always writes errors to stderr.
  crate::log::install_ggml_log_callback();

  // Memory inspection flags: print and exit.
  if args.get_memories
    || args.get_memories_by_subject.is_some()
    || args.get_memories_by_predicate.is_some()
    || args.get_memories_by_object.is_some()
    || args.get_memories_by_location.is_some()
    || args.get_memories_by_agent.is_some()
    || args.export_memories.is_some()
    || args.import_memories.is_some()
    || args.query_memory.is_some()
  {
    // Plain line-oriented output: raw mode was switched on above and would
    // leave every line hanging where the previous one ended.
    let _ = terminal::disable_raw_mode();
    process::exit(run_memory_cli(&args));
  }

  // ---------------------------------------------------
  // Load Settings
  // ---------------------------------------------------
  // force creation of default config files if unexisting
  let _ = config::ensure_settings_file();
  let _ = config::ensure_agents_file();
  let settings_path = config::resolve_settings_path()?;
  // [memory] / [predicates]: memory switches and the predicates the LLM may store
  match config::load_memory_settings(&settings_path) {
    Ok(m) => memory::configure(m),
    Err(e) => {
      let _ = terminal::disable_raw_mode();
      eprintln!("✗ Failed to load settings: {}", e);
      util::EXIT_LINE_PRINTED.store(true, Ordering::Relaxed);
      thread::sleep(Duration::from_millis(300));
      util::terminate(1);
    }
  }
  let agents_path = config::resolve_agents_path(&args)?;

  // load and file settings, merge cli args and validate
  let agents = match config::load_settings(&agents_path, &args) {
    Ok(v) => v,
    Err(e) => {
      let _ = terminal::disable_raw_mode();
      eprintln!("✗ Failed to load settings: {}", e);
      util::EXIT_LINE_PRINTED.store(true, Ordering::Relaxed);
      thread::sleep(Duration::from_millis(300));
      util::terminate(1);
    }
  };
  // Select agent: -a, else [general] selected_agent, else the first one
  let general = config::load_general_settings(&settings_path).unwrap_or_default();
  let settings = match config::select_startup_agent(&agents, &args, &general) {
    Ok(a) => a,
    Err(e) => {
      let _ = terminal::disable_raw_mode();
      eprintln!("✗ {}", e);
      util::EXIT_LINE_PRINTED.store(true, Ordering::Relaxed);
      thread::sleep(Duration::from_millis(300));
      util::terminate(1);
    }
  };

  // Initialize AppState with the selected voice
  let state: Arc<state::AppState> = Arc::new(state::AppState::with_agent(
    settings.clone(),
    agents.clone(),
    args.quiet,
    settings_path.clone(),
    agents_path.clone(),
  ));

  *state.ptt_override.lock().unwrap() = args.ptt;
  // caps a debate however it was started: --debate, or Control+D later on
  state
    .max_turns
    .store(args.max_turns.unwrap_or(0), Ordering::SeqCst);
  state::GLOBAL_STATE.set(state.clone()).unwrap();
  // Own the daemon socket for this session's lifetime: `vtmate
  // --import-memories` typed in another terminal is executed by this process,
  // the one holding the store (see daemon::serve_session_socket).
  daemon::serve_session_socket();
  // Set here rather than left for conversation_thread's own seeding: that
  // only runs after crate::stt::init loads the Whisper model, which can take
  // a few seconds, and the bottom bar (started right below) would otherwise
  // render without the SAVING tag until it does.
  if args.save {
    state.save_enabled.store(true, Ordering::Relaxed);
  }
  if args.save_html {
    state.save_html_enabled.store(true, Ordering::Relaxed);
  }

  // If initial prompt provided, process it before starting conversation thread
  // (initial prompt handling moved after TTS thread starts to avoid deadlock)
  let ui = state.ui.clone();
  let mut initial_prompt: Option<String> = None;
  let status_line = state.status_line.clone();
  let conversation_history = state.conversation_history.clone();

  // ---------------------------------------------------
  // Thread: UI
  // ---------------------------------------------------

  // Start UI thread
  let ui_handle = ui::spawn_ui_thread(
    ui.clone(),
    status_line.clone(),
    channels.rx_ui.clone(),
    conversation_history.clone(),
    args.no_banner,
  );

  // ---------------------------------------------------
  // Handle --prompt-file <file_name|-> / -i <file_name|->
  // ---------------------------------------------------
  if let Some(prompt_file) = args.prompt_file.clone() {
    let prompt_from_file = util::read_file(&prompt_file);
    initial_prompt = Some(prompt_from_file.clone());
  }

  // ---------------------------------------------------
  // Handle --prompt-text <prompt> / -p <prompt>
  // ---------------------------------------------------
  if let Some(prompt_text) = args.prompt.clone() {
    initial_prompt = Some(prompt_text);
  }

  // ---------------------------------------------------
  // Threads: tts, playback, record, conversation
  // ---------------------------------------------------
  let engine = engine::start(
    &state,
    &settings,
    channels,
    engine::EngineOptions {
      quiet: args.quiet,
      save: args.save,
      save_html: args.save_html,
      initial_prompt: initial_prompt.clone(),
      tx_action: None,
    },
  )?;

  // Set global UI sender for memory notifications
  crate::memory::TX_UI.set(engine.tx_ui.clone()).unwrap();

  // ---------------------------------------------------
  // Thread: keyboard
  // ---------------------------------------------------
  let key_handle = thread::spawn({
    let tx_ui = engine.tx_ui.clone();
    let recording_paused = state.recording_paused.clone();
    let stop_play_tx = engine.stop_play_tx.clone();
    let interrupt_counter = engine.interrupt_counter.clone();
    let tx_cmd_conv = engine.tx_cmd_conv.clone();
    let tx_utt = engine.tx_utt.clone();
    move || {
      keyboard::keyboard_thread(
        tx_ui,
        recording_paused,
        stop_play_tx,
        interrupt_counter,
        None, // No read-file mode
        tx_cmd_conv,
        Some(tx_utt),
      );
    }
  });

  // Enable debate mode if requested
  if let Some(ref debate_args) = args.debate {
    if debate_args.len() < 2 {
      crate::log::log("error", "--debate requires at least two agent names");
      util::terminate(1);
    }
    let agent1_name = &debate_args[0];
    let agent2_name = &debate_args[1];
    // A trailing <subject> and -p/-i are the same thing (the debate's
    // initial message, turn 0) - never both at once.
    let has_trailing_subject = debate_args.len() >= 3;
    if has_trailing_subject && initial_prompt.is_some() {
      crate::log::log(
        "error",
        "--debate: give the initial message either as a trailing <subject> or with -p/-i, not both",
      );
      util::terminate(1);
    }
    let subject = if has_trailing_subject {
      debate_args[2..].join(" ")
    } else if let Some(ref subj) = initial_prompt {
      subj.clone()
    } else {
      crate::log::log(
        "error",
        "--debate requires a subject when no prompt is provided",
      );
      util::terminate(1);
    };
    let agent1 = agents.iter().find(|a| a.name == *agent1_name).cloned();
    let agent2 = agents.iter().find(|a| a.name == *agent2_name).cloned();
    let (agent1, agent2) = match (agent1, agent2) {
      (Some(a1), Some(a2)) => (a1, a2),
      _ => {
        crate::log::log(
          "error",
          &format!(
            "Agents '{}' or '{}' not found. Available agents: {}",
            agent1_name,
            agent2_name,
            agents
              .iter()
              .map(|a| a.name.as_str())
              .collect::<Vec<&str>>()
              .join(", ")
          ),
        );
        util::terminate(1);
      }
    };
    *state.debate_subject.lock().unwrap() = subject;
    *state.debate_agents.lock().unwrap() = vec![agent1, agent2];
    state.debate_turn.store(0, Ordering::SeqCst);
    // --max-turns exits the process once reached, unlike a debate (re)started
    // from the Ctrl+D popup - see conversation::conversation_thread.
    state.debate_started_via_cli.store(true, Ordering::SeqCst);
    // Set before `debate_enabled`: conversation_thread may already be
    // running (it's spawned earlier, above) and reacts to that flag.
    state.debate_pending_submit.store(true, Ordering::SeqCst);
    state.debate_enabled.store(true, Ordering::SeqCst);
    tts::apply_residency(&state);
  }

  // If running in interactive terminal, block until keyboard thread exits.
  let _ = key_handle.join();

  // Join threads after debate flags set
  for h in engine.handles {
    let _ = h.join();
  }
  let _ = ui_handle.join();

  Ok(())
}

/// `-r-stdout <FILENAME|->`: like `-r`, but headless - no on-screen text, no
/// navigation, no audio device - streaming the synthesized speech as a
/// single wav to stdout instead, for piping (e.g. `vtmate -r-stdout
/// notes.txt | aplay -`). Never returns.
///
/// The wav header is written once, up front, with the streaming-length
/// convention (`0xFFFFFFFF` RIFF/data sizes) rather than patched afterwards:
/// stdout cannot be seeked back to fix it once the real length is known -
/// the same reason `hound`'s own writer (used for `-r -s`) needs a real,
/// seekable file. Every reader this codebase decodes wav with
/// (`stt::read_wav_mono`) already treats an oversized/placeholder `data`
/// size as "read until the stream actually ends", for exactly this reason.
fn run_read_stdout_cli(input: &str, args: &config::Args) -> ! {
  use std::io::Write as _;

  let _ = config::ensure_settings_file();
  let _ = config::ensure_agents_file();
  let settings_path = config::resolve_settings_path().unwrap_or_else(|e| {
    eprintln!("✗ Failed to resolve settings path: {}", e);
    std::process::exit(1);
  });
  let agents_path = config::resolve_agents_path(args).unwrap_or_else(|e| {
    eprintln!("✗ Failed to resolve agents path: {}", e);
    std::process::exit(1);
  });
  let agents = config::load_settings(&agents_path, args).unwrap_or_else(|e| {
    eprintln!("✗ Failed to load settings: {}", e);
    std::process::exit(1);
  });
  let general = config::load_general_settings(&settings_path).unwrap_or_default();
  let settings =
    config::select_startup_agent(&agents, &args, &general).unwrap_or_else(|e| {
      eprintln!("✗ {}", e);
      std::process::exit(1);
    });

  if let Err(e) = tts::load_engine_named(&settings.tts) {
    eprintln!("✗ Failed to load TTS engine '{}': {}", settings.tts, e);
    std::process::exit(1);
  }

  // supertonic2/3 read the voice speed from GLOBAL_STATE (`state::get_speed`),
  // which is otherwise only set up by the interactive/read-file startup path.
  let app_state = Arc::new(state::AppState::with_agent(
    settings.clone(),
    agents.clone(),
    true,
    settings_path.clone(),
    agents_path.clone(),
  ));
  state::GLOBAL_STATE.set(app_state).ok();

  let content = util::read_file(input);
  let phrases: Vec<String> = util::split_text_for_tts(&content, false)
    .into_iter()
    .map(|p| p.tts)
    .filter(|t| !t.trim().is_empty())
    .collect();

  let opentts_url = if settings.tts == "opentts" {
    config::OPENTTS_BASE_URL_DEFAULT.to_string()
  } else {
    settings.baseurl.clone()
  };

  let interrupt_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
  let (tx, rx) = unbounded::<audio::AudioChunk>();
  let stdout = std::io::stdout();
  let mut out = stdout.lock();
  let mut wav_sample_rate = 0u32;
  let mut wrote_header = false;

  for phrase in &phrases {
    if let Err(e) = tts::speak(
      phrase,
      &settings.tts,
      &opentts_url,
      &settings.language,
      &settings.voice,
      24_000,
      tx.clone(),
      interrupt_counter.clone(),
      0,
    ) {
      eprintln!("✗ TTS error: {}", e);
      continue;
    }
    while let Ok(chunk) = rx.try_recv() {
      if !wrote_header {
        wav_sample_rate = chunk.sample_rate;
        if let Err(e) = write_wav_stream_header(&mut out, wav_sample_rate) {
          eprintln!("✗ failed writing to stdout: {}", e);
          std::process::exit(1);
        }
        wrote_header = true;
      }
      let pcm = audio::f32_to_i16(&audio::normalize_to_mono(&chunk, wav_sample_rate));
      let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
      if let Err(e) = out.write_all(&bytes).and_then(|_| out.flush()) {
        eprintln!("✗ failed writing to stdout: {}", e);
        std::process::exit(1);
      }
    }
  }

  // nothing was actually spoken (empty input, or only code/punctuation
  // lines) - still emit a minimal, valid (silent) wav rather than nothing
  if !wrote_header {
    if let Err(e) = write_wav_stream_header(&mut out, 24_000) {
      eprintln!("✗ failed writing to stdout: {}", e);
      std::process::exit(1);
    }
  }
  let _ = out.flush();
  std::process::exit(0);
}

/// Writes a canonical 44-byte mono 16-bit PCM wav header. See
/// `run_read_stdout_cli` for why the RIFF/data sizes are the streaming
/// placeholder rather than the real (not yet known) length.
///
/// The placeholder is `0xFFFF_FFFE`, not the more obvious `0xFFFF_FFFF`:
/// hound (this codebase's own wav reader, see `stt::read_wav_mono`) requires
/// the `data` size to be an exact multiple of the sample block size before
/// it will even start reading, and `0xFFFF_FFFF` is odd - not a multiple of
/// this 16-bit mono file's 2-byte block size - so it would refuse the file
/// outright instead of reading it until the stream actually ends.
fn write_wav_stream_header<W: std::io::Write>(out: &mut W, sample_rate: u32) -> std::io::Result<()> {
  let channels: u16 = 1;
  let bits_per_sample: u16 = 16;
  let byte_rate = sample_rate * channels as u32 * bits_per_sample as u32 / 8;
  let block_align = channels * bits_per_sample / 8;
  let streaming_len = 0xFFFF_FFFEu32;
  out.write_all(b"RIFF")?;
  out.write_all(&streaming_len.to_le_bytes())?;
  out.write_all(b"WAVE")?;
  out.write_all(b"fmt ")?;
  out.write_all(&16u32.to_le_bytes())?;
  out.write_all(&1u16.to_le_bytes())?; // PCM
  out.write_all(&channels.to_le_bytes())?;
  out.write_all(&sample_rate.to_le_bytes())?;
  out.write_all(&byte_rate.to_le_bytes())?;
  out.write_all(&block_align.to_le_bytes())?;
  out.write_all(&bits_per_sample.to_le_bytes())?;
  out.write_all(b"data")?;
  out.write_all(&streaming_len.to_le_bytes())?;
  Ok(())
}

/// `--stt <WAV_FILE|->`: transcribes one wav input (a file, or STDIN for
/// `-`) with the whisper model of the selected agent (`-a`, else the general
/// default) and streams the plain text to stdout - no timestamps, no LLM, no
/// TTS. Never returns.
///
/// Exits via `std::process::exit`, not `util::terminate`: this mode never
/// touches the terminal (no raw mode, no alternate screen), but `terminate`
/// unconditionally writes a cursor-show/clear-line escape sequence to
/// stdout, which would corrupt the transcript for a caller piping it.
fn run_stt_cli(input: &str, args: &config::Args) -> ! {
  // Same as the normal conversation path: route whisper.cpp/ggml's own
  // logging through crate::log (which drops anything below warning/error
  // outside --verbose) instead of leaving it on its raw, very chatty
  // default stderr output.
  crate::log::install_ggml_log_callback();
  let _ = config::ensure_settings_file();
  let _ = config::ensure_agents_file();
  let settings_path = config::resolve_settings_path().unwrap_or_else(|e| {
    eprintln!("✗ Failed to resolve settings path: {}", e);
    std::process::exit(1);
  });
  let agents_path = config::resolve_agents_path(args).unwrap_or_else(|e| {
    eprintln!("✗ Failed to resolve agents path: {}", e);
    std::process::exit(1);
  });
  let agents = config::load_settings(&agents_path, args).unwrap_or_else(|e| {
    eprintln!("✗ Failed to load settings: {}", e);
    std::process::exit(1);
  });
  let general = config::load_general_settings(&settings_path).unwrap_or_default();
  let settings =
    config::select_startup_agent(&agents, &args, &general).unwrap_or_else(|e| {
      eprintln!("✗ {}", e);
      std::process::exit(1);
    });

  let model_path = config::resolved_whisper_model_path(&settings.whisper_model_path);
  let whisper = stt::init(&model_path).unwrap_or_else(|e| {
    eprintln!("✗ Failed to load whisper model '{}': {}", model_path, e);
    std::process::exit(1);
  });

  match stt::transcribe_wav(whisper, input, &settings.language) {
    Ok(text) => {
      println!("{}", text);
      use std::io::Write;
      let _ = std::io::stdout().flush();
      std::process::exit(0);
    }
    Err(e) => {
      eprintln!("✗ Speech-to-text failed: {}", e);
      std::process::exit(1);
    }
  }
}

/// Shared tail of `--clone-voice` and `--refine-voice`: opens the progress
/// popup, runs the training (`refine` picks which of the two the crate
/// actually runs), prints the final green/red message and exits. Never
/// returns.
fn run_clone_voice_cli(voice_name: &str, language: &str, wav_file: &str, ref_text: &str, refine: bool) -> ! {
  let popup_title = if refine {
    format!("Cloning voice (refining {})", voice_name)
  } else {
    format!("Cloning voice \"{}\"", voice_name)
  };
  ui::open_clone_progress_popup();
  // Catch a panic here (there should not be one) so the alternate screen
  // opened above is always left before this process exits one way or
  // another - otherwise the terminal would be stranded on a blank screen.
  let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let render_progress = move |p: tts::supertonic3_tts::CloneProgressInfo| {
      ui::render_clone_progress_popup(
        &popup_title,
        &p.stages,
        p.done_steps,
        p.total_steps,
        p.fraction,
      );
    };
    if refine {
      tts::supertonic3_tts::refine_voice(voice_name, language, wav_file, ref_text, render_progress)
    } else {
      tts::supertonic3_tts::clone_voice(voice_name, language, wav_file, ref_text, render_progress)
    }
  }));
  ui::close_clone_progress_popup();
  let result = match result {
    Ok(r) => r,
    Err(panic) => std::panic::resume_unwind(panic),
  };
  match result {
    Ok(r) => {
      println!(
        "\n\x1b[32m Voice \"{}\" ready in supertonic3!\x1b[0m",
        r.voice_name
      );
      match r.speaker_similarity {
        Some(sim) => println!(
          "\x1b[90m   loss {:.3} -> {:.3}, speaker similarity {:.2} (rough guide: >0.7 usually the same speaker, <0.3 a different one)\x1b[0m\n\n",
          r.initial_loss, r.loss, sim
        ),
        None => println!(
          "\x1b[90m   loss {:.3} -> {:.3} (no speaker embedding model was found, so identity was not part of the search - the clone will sound a lot less like the reference)\x1b[0m\n\n",
          r.initial_loss, r.loss
        ),
      }
      util::terminate(0);
    }
    Err(e) => {
      println!("\n\x1b[31m Voice cloning failed: {}\x1b[0m\n\n", e);
      crate::log::log("error", &format!("voice cloning failed: {}", e));
      util::terminate(1);
    }
  }
}

/// `--get-memories*` and `--query-memory`: print the matching units, one per
/// line, and return the exit code. `--query-memory` lists the nearest units
/// with their cosine distance (0 = identical) regardless of the recall
/// threshold, so the threshold can be tuned against real data.
fn run_memory_cli(args: &config::Args) -> i32 {
  use crate::memory::with_memory;

  // [memory] / [predicates]: a local import resolves predicates against the
  // configured list, like the running instance does.
  let _ = config::ensure_settings_file();
  match config::resolve_settings_path().and_then(|p| config::load_memory_settings(&p)) {
    Ok(m) => memory::configure(m),
    Err(e) => {
      eprintln!("✗ Failed to load settings: {}", e);
      return 1;
    }
  }

  if let Some(path) = &args.import_memories {
    return import_memories(path, args.agent.as_deref());
  }
  // Everything below opens the store here, which sled refuses while another
  // vtmate holds it: say which one, instead of surfacing its lock error.
  if let Some(status) = daemon::ipc::probe(Duration::from_millis(300)) {
    eprintln!(
      "✗ vtmate (pid {}) is running and owns the memory store. Only --import-memories works meanwhile (the running vtmate performs it); for the rest use its memory browser (`m`) or close it first.",
      status.pid
    );
    return 1;
  }
  if let Some(path) = &args.export_memories {
    return export_memories(path);
  }

  let lines: anyhow::Result<Vec<String>> = if let Some(query) = &args.query_memory {
    crate::embedding::embed_query(query).and_then(|embedding| {
      with_memory(|m| Ok(m.search(&embedding, 20))).map(|hits| {
        hits
          .into_iter()
          .map(|h| {
            format!(
              "{:.3}  {}",
              h.distance,
              describe_memory(&h.unit)
            )
          })
          .collect()
      })
    })
  } else {
    with_memory(|m| {
      Ok(if args.get_memories {
        m.all()
      } else if let Some(s) = &args.get_memories_by_subject {
        m.get_by_subject(s)
      } else if let Some(p) = &args.get_memories_by_predicate {
        m.get_by_predicate(p)
      } else if let Some(o) = &args.get_memories_by_object {
        m.get_by_object(o)
      } else if let Some(a) = &args.get_memories_by_agent {
        m.get_by_agent(a)
      } else if let Some(l) = &args.get_memories_by_location {
        m.get_by_location(l)
      } else {
        vec![]
      })
    })
    .map(|units| {
      units
        .into_iter()
        .map(|u| describe_memory(&u))
        .collect()
    })
  };

  match lines {
    Ok(lines) if lines.is_empty() => {
      eprintln!("No matching memories");
      0
    }
    Ok(lines) => {
      if args.query_memory.is_some() {
        eprintln!(
          "distance  memory   (recall keeps distances <= {:.2})",
          crate::memory::RECALL_MAX_DISTANCE
        );
      }
      for line in lines {
        println!("{line}");
      }
      0
    }
    Err(e) => {
      eprintln!("memory error: {e:#}");
      1
    }
  }
}

/// One memory as the CLI prints it: `[agent] subject predicate object (in
/// location, date)`, each part in its own colour on a terminal, plain text
/// when piped.
fn describe_memory(unit: &crate::memory::KnowledgeUnit) -> String {
  let colour = std::io::stdout().is_terminal();
  let paint = |code: &str, text: &str| -> String {
    if colour {
      format!("\x1b[{code}m{text}\x1b[0m")
    } else {
      text.to_string()
    }
  };
  let when = chrono::DateTime::<chrono::Local>::from(unit.timestamp)
    .format("%Y-%m-%d %H:%M")
    .to_string();
  let mut line = String::new();
  if !unit.agent.trim().is_empty() {
    line.push_str(&paint("90", &format!("[{}]", unit.agent)));
    line.push(' ');
  }
  line.push_str(&paint("32", &unit.subject)); // green
  line.push(' ');
  line.push_str(&paint("34", &unit.predicate.name)); // blue
  line.push(' ');
  line.push_str(&paint("35", &unit.object)); // magenta
  line.push_str(" (");
  if let Some(loc) = unit.location.as_deref().filter(|l| !l.trim().is_empty()) {
    line.push_str("in ");
    line.push_str(&paint("36", loc)); // cyan
    line.push_str(", ");
  }
  line.push_str(&paint("33", &when)); // yellow
  line.push(')');
  line
}

/// `--export-memories <file>`: every memory as JSON lines; `-` writes to stdout.
fn export_memories(path: &str) -> i32 {
  let text = match crate::memory::io::export_jsonl() {
    Ok(t) => t,
    Err(e) => {
      eprintln!("memory error: {e:#}");
      return 1;
    }
  };
  let count = text.lines().count();
  let written = if path == "-" {
    use std::io::Write;
    std::io::stdout().write_all(text.as_bytes()).map_err(|e| e.to_string())
  } else {
    std::fs::write(path, &text).map_err(|e| format!("writing {path}: {e}"))
  };
  match written {
    Ok(()) => {
      if path != "-" {
        eprintln!("Exported {count} memories to {path}");
      }
      0
    }
    Err(e) => {
      eprintln!("memory error: {e}");
      1
    }
  }
}

/// `--import-memories <file>`: JSON lines or `subject | predicate | object | location`
/// per line; `-` reads stdin. Lines without an agent get `default_agent` (-a).
/// While a vtmate runs (daemon or terminal session) it owns the store, so the
/// import is sent to it over ipc and performed there; otherwise it is done
/// here. Same report and exit codes either way.
fn import_memories(path: &str, default_agent: Option<&str>) -> i32 {
  let text = if path == "-" {
    let mut s = String::new();
    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s) {
      eprintln!("memory error: reading stdin: {e}");
      return 1;
    }
    s
  } else {
    match std::fs::read_to_string(path) {
      Ok(s) => s,
      Err(e) => {
        eprintln!("memory error: reading {path}: {e}");
        return 1;
      }
    }
  };
  let report = if let Some(status) = daemon::ipc::probe(Duration::from_millis(300)) {
    match daemon::ipc::import_into_running(&text, default_agent) {
      Ok(report) => {
        eprintln!(
          "Imported through the running vtmate (pid {}); the memories are live there already",
          status.pid
        );
        report
      }
      Err(e) => {
        eprintln!("memory error: import through the running vtmate (pid {}) failed: {e}", status.pid);
        return 1;
      }
    }
  } else {
    // Open the store first: a failure here (another process holds it) is one
    // clear line rather than the same error repeated for every fact.
    if let Err(e) = crate::memory::with_memory(|_| Ok(())) {
      eprintln!("memory error: {e:#}");
      return 1;
    }
    crate::memory::io::import(&text, default_agent)
  };
  eprintln!(
    "Imported {} new, refreshed {} existing, skipped {}",
    report.stored,
    report.refreshed,
    report.skipped.len()
  );
  for (line, from, to) in &report.mapped {
    eprintln!("  line {line}: predicate '{from}' is not configured, stored as '{to}'");
  }
  for (line, reason) in &report.skipped {
    eprintln!("  line {line}: skipped: {reason}");
  }
  if report.skipped.is_empty() { 0 } else { 2 }
}
