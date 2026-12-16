// ------------------------------------------------------------------
//  Conversation
// ------------------------------------------------------------------

use crate::START_INSTANT;
use crate::playback::set_wav_tx;
use crate::state::AppState;
use crate::state::GLOBAL_STATE;
use crate::state::UtteranceKind;
use crate::util::terminate;
use chrono::Local;
use crossbeam_channel::{Receiver, Sender, select};
use std::fs;
use std::path::Path;
use std::sync::{
  Arc, Mutex, OnceLock,
  atomic::{AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};
use tokio::runtime::Builder as TokioBuilder;
use uuid::Uuid;

// API
// ------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ChatMessage {
  pub role: String,
  pub content: String,
  pub agent_name: Option<String>,
  /// Tool calls requested by an assistant turn, in OpenAI shape
  /// (`{id, type, function: {name, arguments}}`) with `arguments` as a parsed object.
  pub tool_calls: Option<Vec<serde_json::Value>>,
  /// For `role: "tool"` messages: id of the tool call this result answers.
  pub tool_call_id: Option<String>,
  /// For `role: "tool"` messages: name of the tool that produced the result.
  pub tool_name: Option<String>,
}

pub type ConversationHistory = std::sync::Arc<std::sync::Mutex<Vec<ChatMessage>>>;

/// Commands sent from keyboard to conversation thread
pub enum Command {
  Undo,
}

/// Work the conversation thread hands back to the daemon controller.
#[derive(Debug)]
pub enum DaemonAction {
  /// Paste this transcript at the cursor of the focused application.
  Paste(String),
}

pub fn conversation_thread(
  rx_utt: Receiver<crate::audio::Utterance>,
  interrupt_counter: Arc<AtomicU64>,
  model_path: String,
  settings: crate::config::AgentSettings,
  ui: crate::state::UiState,
  conversation_history: ConversationHistory,
  tx_ui: Sender<String>,
  tts_tx: Sender<(String, u64, String)>,
  tts_done_rx: Receiver<u64>,
  stop_play_tx: Sender<()>,
  rx_cmd: Receiver<Command>,
  init_prompt: Option<String>,
  quiet: bool,
  save: bool,
  save_html: bool,
  tx_action: Option<Sender<DaemonAction>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let whisper = crate::stt::init(&model_path)?;
  if let Some(state) = GLOBAL_STATE.get() {
    state.stt_ready.store(true, Ordering::SeqCst);
  }

  // WAV writer thread: activated when -s option is used, started lazily when
  // the first save path is created. Held in crate::playback's shared slot,
  // not a local variable here, so a reset from any thread can close it
  // immediately by clearing that slot (see AppState::reset_conversation).

  crate::log::log("info", &format!("LLM model: {}", settings.model));

  let settings_clone = settings.clone();

  //  –––––––––––––––––––––––––––––––––––––
  //   quiet mode
  //  –––––––––––––––––––––––––––––––––––––
  if quiet {
    crate::log::log("info", "Running in quiet mode");

    // Setup save path and WAV writer if saving is requested
    if save || save_html {
      maybe_setup_and_save(&conversation_history, &settings_clone, save, save_html)?;
    }

    let rt = TokioBuilder::new_current_thread()
      .enable_all()
      .build()
      .unwrap();

    if let Some(prompt) = &init_prompt {
      // Show user message in UI
      send_user_message_ui(&tx_ui, &prompt, false);
      push_user_message(&conversation_history, &prompt);
      perform_save(&conversation_history, &settings_clone);
      // Agents with tools on a provider that can take them: the tool loop
      // streams, speaks and saves the reply itself.
      let tools = usable_tools(&settings);
      if !tools.is_empty() {
        let state = GLOBAL_STATE.get().expect("AppState not initialized");
        react_loop(
          state,
          &settings,
          &conversation_history,
          &tx_ui,
          &tts_tx,
          &tts_done_rx,
          &rt,
          &interrupt_counter,
          prompt.clone(),
          &tools,
        );
        crate::html_export::close_turn();
        crate::log::log("info", "Quiet mode playback finished. Exiting.");
        terminate(0);
      }

      // already expanded by load_settings (inline escapes) or taken
      // verbatim from a [system_prompt] block
      let system_prompt = settings.system_prompt.clone();
      let messages = create_basic_messages(system_prompt, prompt.clone());

      let my_interrupt = interrupt_counter.load(Ordering::SeqCst);
      let messages_clone = messages.clone();
      let reply = rt
        .block_on(get_response(messages_clone, &settings))
        .unwrap_or_else(|e| {
          crate::log::log(
            "error",
            &format!("Error getting response in quiet mode: {}", e),
          );
          String::new()
        });
      if !reply.is_empty() {
        let turn_idx = {
          let mut hist = conversation_history.lock().unwrap();
          hist.push(ChatMessage {
            role: "assistant".to_string(),
            content: reply.clone(),
            agent_name: Some(settings.name.clone()),
            ..Default::default()
          });
          hist.len() - 1
        };
        crate::html_export::open_turn(turn_idx, &settings.name);
        perform_save(&conversation_history, &settings_clone);
        // Display in UI
        let label = format!("\x1b[48;5;22;37m{}\x1b[0m", settings.name);
        let _ = tx_ui.send(format!("line|{}", label));
        let _ = tx_ui.send(format!("stream|{}", reply.trim()));
        let _ = tx_ui.send("line|".to_string());
        process_tts_phrases(
          &reply,
          &tts_tx,
          &tts_done_rx,
          settings.voice.clone(),
          &interrupt_counter,
          my_interrupt,
        );
        let state = GLOBAL_STATE.get().expect("AppState not initialized");
        wait_for_playback(state, &interrupt_counter, my_interrupt);
        crate::html_export::close_turn();
      }
    }

    crate::log::log("info", "Quiet mode playback finished. Exiting.");
    terminate(0);
  }

  // Runtime to use for async debate responses
  let rt = TokioBuilder::new_current_thread()
    .enable_all()
    .build()
    .unwrap();

  // Track interruptions for debate mode
  let mut last_interrupt = interrupt_counter.load(Ordering::SeqCst);
  let mut debate_interrupted = false;
  let mut pending_user_msg: Option<String> = init_prompt;

  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  // Seed the live flags from the CLI switches; a daemon-attach client can
  // also flip these on later (ClientMsg::StartSave) once the daemon is
  // already running, which is why the loop below re-reads them each turn
  // instead of trusting the `save`/`save_html` parameters directly.
  if save {
    state.save_enabled.store(true, Ordering::Relaxed);
  }
  if save_html {
    state.save_html_enabled.store(true, Ordering::Relaxed);
  }

  //  –––––––––––––––––––––––––––––––––––––
  //   loop
  //  –––––––––––––––––––––––––––––––––––––
  loop {
    // A debate (re)started - `--debate` on the CLI (set in main.rs, before
    // this thread's loop, sometimes before this thread has even finished
    // loading the whisper model) or the Ctrl+D popup (mid-session) - flags
    // this with `debate_pending_submit` rather than watching `debate_enabled`
    // for a false-to-true edge: an edge check only works if this loop
    // happens to observe the exact instant it flips, which a slow-starting
    // thread or a fast keyboard-thread sequence can each miss silently. The
    // swap below can't be missed - whoever starts the debate sets this
    // before `debate_enabled`, and it is consumed exactly once, whenever
    // this loop next gets here, regardless of timing.
    if state.debate_enabled.load(Ordering::SeqCst)
      && state.debate_pending_submit.swap(false, Ordering::SeqCst)
    {
      pending_user_msg = None;
      debate_interrupted = false;
      last_interrupt = interrupt_counter.load(Ordering::SeqCst);

      // Submit the debate's initial message, if any, as a real first turn -
      // shown, recorded, and handed to turn 0 via `pending_user_msg` exactly
      // like a spoken interruption would.
      let subject = state.debate_subject.lock().unwrap().clone();
      if !subject.is_empty() {
        send_user_message_ui(&tx_ui, &subject, false);
        push_user_message(&conversation_history, &subject);
        perform_save(&conversation_history, &settings_clone);
        remember_user_turn(&settings_clone, &conversation_history, &interrupt_counter);
        pending_user_msg = Some(subject);
      }
    }

    ensure_save_setup(&conversation_history, &settings_clone)?;

    if !state.debate_enabled.load(Ordering::SeqCst) {
      if let Some(ref prompt) = pending_user_msg {
        send_user_message_ui(&tx_ui, prompt, false);
        push_user_message(&conversation_history, prompt);
        perform_save(&conversation_history, &settings_clone);
        remember_user_turn(&settings_clone, &conversation_history, &interrupt_counter);
        pending_user_msg = Some(prompt.clone());
      }
    }

    //  –––––––––––––––––––––––––––––––––––––
    //   debate mode
    //  –––––––––––––––––––––––––––––––––––––
    if state.debate_enabled.load(Ordering::SeqCst) {
      let debate_agents = state.debate_agents.lock().unwrap().clone();
      if debate_agents.len() >= 2 {
        // Check for interruption
        let current_interrupt = interrupt_counter.load(Ordering::SeqCst);
        if current_interrupt != last_interrupt {
          debate_interrupted = true;
          last_interrupt = current_interrupt;
          // Stop any ongoing playback
          state
            .playback
            .playback_active
            .store(false, Ordering::Relaxed);
          let _ = stop_play_tx.try_send(());
          // Skip to waiting for user input
          crate::log::log("debug", "Debate interrupted, waiting for user input");
        }

        // Check for user input or undo command with short timeout
        let mut got_undo = false;
        select! {
          recv(rx_utt) -> utt_result => {
            if let Ok(utt) = utt_result {
              // User provided input - process it
              ensure_save_setup(&conversation_history, &settings_clone)?;
              let state = GLOBAL_STATE.get().expect("AppState not initialized");
              state.conversation_paused.store(false, Ordering::Relaxed);
              // Resume debate if it was paused
              state.debate_paused.store(false, Ordering::SeqCst);
              state.processing_response.store(true, Ordering::Relaxed);

              // Apply settings of the agent that will respond next
              let debate_agents = state.debate_agents.lock().unwrap().clone();
              let turn = state.debate_turn.load(Ordering::SeqCst) as usize;
              let agent_count = debate_agents.len();
              if agent_count > 0 {
                let next_agent = &debate_agents[turn % agent_count];
                let _ = apply_agent_settings(state, next_agent);
              }

              if utt.kind == UtteranceKind::Discard {
                state.processing_response.store(false, Ordering::Relaxed);
                continue;
              }
              let user_text = match &utt.text {
                Some(t) => t.clone(),
                None => {
                  // Spinner while STT runs, same as the LLM step already gets -
                  // otherwise the bar just shows "paused"/"recording" through a
                  // window where the mic is actually done and something is
                  // busy, which reads as stuck rather than working.
                  ui.thinking.store(true, Ordering::Relaxed);
                  let result =
                    transcribe_utterance(whisper, &utt.audio, &state.language.lock().unwrap());
                  ui.thinking.store(false, Ordering::Relaxed);
                  result?
                }
              };
              let user_text = user_text.trim().to_string();
              if utt.text.is_none()
                && utt.kind == UtteranceKind::Llm
                && !user_text.is_empty()
                && crate::compose::append_transcript(state, &user_text)
              {
                state.processing_response.store(false, Ordering::Relaxed);
                let _ = tx_ui.send("compose_update|".to_string());
                continue;
              }
              if utt.kind == UtteranceKind::Paste {
                state.processing_response.store(false, Ordering::Relaxed);
                if let (false, Some(tx)) = (user_text.is_empty(), &tx_action) {
                  let _ = tx.send(DaemonAction::Paste(user_text));
                }
                continue;
              }
              let user_text = compose_user_text(user_text, utt.attachment.as_deref());

              if !user_text.is_empty() {
                // Clear STOP_STREAM flag to ensure user text displays fully
                crate::ui::STOP_STREAM.store(false, Ordering::Relaxed);
                send_user_message_ui(&tx_ui, &user_text, true);
                push_user_message(&conversation_history, &user_text);
                record_user_audio(&conversation_history, &utt.audio);
                perform_save(&conversation_history, &settings_clone);
                remember_user_turn(&settings_clone, &conversation_history, &interrupt_counter);

                // Store user message for next agent to respond to
                pending_user_msg = Some(user_text.clone());
                debate_interrupted = false;
                state
                  .playback
                  .playback_active
                  .store(false, Ordering::Relaxed);
              }
              continue;
            }
          }
          recv(rx_cmd) -> cmd_result => {
            if let Ok(Command::Undo) = cmd_result {
              handle_undo(state, &tx_ui, &conversation_history, &interrupt_counter, &stop_play_tx, &settings);
              got_undo = true;
            }
          }
          default(std::time::Duration::from_millis(100)) => {}
        }

        if got_undo {
          continue;
        }

        // If interrupted but no user input yet, skip AI turn
        if debate_interrupted && pending_user_msg.is_none() {
          std::thread::sleep(std::time::Duration::from_millis(50));
          continue;
        }

        // No user input - run debate turn
        let turn = state.debate_turn.load(Ordering::SeqCst) as usize;
        let agent_count = debate_agents.len();

        // Determine current agent and message. Turn 0's initial message
        // (--debate's own <subject> or -p/-i, or the popup's typed text)
        // always arrives here as `pending_user_msg`, the same as a spoken
        // interruption - see the pre-loop handling and the transition
        // detection above - so every turn either responds to a submitted
        // message or, lacking one, continues from the last assistant reply.
        let (current_agent, user_msg) = if let Some(msg) = pending_user_msg.take() {
          // User interrupted - current agent responds to user
          (&debate_agents[turn % agent_count], msg)
        } else {
          let current_agent = &debate_agents[turn % agent_count];
          // Get last assistant message as the prompt for next agent
          let hist = conversation_history.lock().unwrap();
          let user_msg = hist
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .map(|m| m.content.clone())
            .unwrap_or_else(|| state.debate_subject.lock().unwrap().clone());
          (current_agent, user_msg)
        };

        if state.debate_paused.load(Ordering::SeqCst) {
          thread::sleep(Duration::from_millis(100));
          continue;
        }
        if !user_msg.is_empty() {
          let my_interrupt = interrupt_counter.load(Ordering::SeqCst);
          // If interrupted before starting LLM request, skip
          if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
            continue;
          }
          // Set recording pause based on current agent's ptt
          state
            .recording_paused
            .store(current_agent.ptt, Ordering::Relaxed);
          // Stop any ongoing playback
          state
            .playback
            .playback_active
            .store(false, Ordering::Relaxed);
          let _ = stop_play_tx.try_send(());
          let _reply_opt = handle_reply(
            state,
            current_agent,
            &conversation_history,
            &tx_ui,
            &tts_tx,
            &tts_done_rx,
            &rt,
            &interrupt_counter,
            user_msg.clone(),
          );
          state.processing_response.store(false, Ordering::Relaxed);
          // important: next agent will reply to this response using history

          // Increment turn only if not interrupted
          if interrupt_counter.load(Ordering::SeqCst) == my_interrupt {
            if !state.debate_paused.load(Ordering::SeqCst) {
              let turns_done = state.debate_turn.fetch_add(1, Ordering::SeqCst) + 1;
              let max_turns = state.max_turns.load(Ordering::SeqCst);
              // the reply is saved and its audio has drained by now, so this is
              // where --max-turns ends the debate without cutting anything
              if max_turns > 0 && turns_done >= max_turns {
                if state.debate_started_via_cli.load(Ordering::SeqCst) {
                  // A `--debate ... --max-turns N` CLI run stays script-friendly:
                  // it exits the process once its turn limit is reached. Only a
                  // debate (re)started from the Ctrl+D popup switches back to
                  // conversation mode instead (see below).
                  crate::log::notice(
                    "info",
                    &format!("--max-turns {} reached, ending the debate", max_turns),
                  );
                  crate::util::EXIT_LINE_PRINTED.store(true, Ordering::Relaxed);
                  thread::sleep(Duration::from_millis(50));
                  terminate(0);
                }
                crate::log::notice(
                  "info",
                  &format!("--max-turns {} reached, switching to conversation mode", max_turns),
                );
                // Finalize the just-finished debate's html export (if any)
                // before `reset_conversation` below forgets it - the same
                // finalization `terminate()` does on the way out, needed here
                // too since this path doesn't exit the process.
                crate::html_export::finish();
                state.debate_enabled.store(false, Ordering::SeqCst);
                state.debate_agents.lock().unwrap().clear();
                state.debate_turn.store(0, Ordering::SeqCst);
                *state.debate_subject.lock().unwrap() = String::new();
                state.reset_conversation();
                // Back to the pre-debate agent: `handle_reply` already
                // restores it via `restore_agent_settings` after every turn,
                // so this just frees whichever debate-only engine(s) that
                // agent doesn't itself use.
                crate::tts::apply_residency(state);
                interrupt_counter.fetch_add(1, Ordering::SeqCst);
                state.playback.playback_active.store(false, Ordering::Relaxed);
                let _ = stop_play_tx.try_send(());
                let _ = tx_ui.send(format!(
                  "line|\n\x1b[33mDebate ended at {} max turns. Switched to conversation mode.\nYou can start a new debate by pressing Control+D\n\x1b[0m",
                  max_turns
                ));
                debate_interrupted = false;
                continue;
              }
            }
          }

          // Reset debate_interrupted flag
          debate_interrupted = false;
          // (turn already advanced)
        }

        continue;
      }
    }

    //  –––––––––––––––––––––––––––––––––––––
    //   conversation mode
    //  –––––––––––––––––––––––––––––––––––––
    if !state.debate_enabled.load(Ordering::SeqCst) {
      if let Some(user_msg) = pending_user_msg.take() {
        // Read fresh from state every turn, so a Ctrl+S save applies to the
        // very next reply in both bare and daemon mode.
        let live_settings = state.live_agent_settings();
        handle_reply(
          state,
          &live_settings,
          &conversation_history,
          &tx_ui,
          &tts_tx,
          &tts_done_rx,
          &rt,
          &interrupt_counter,
          user_msg,
        );
      }
    }

    select! {
      recv(rx_cmd) -> cmd => {
        if let Ok(command) = cmd {
          match command {
            Command::Undo => {
              let live_settings = state.live_agent_settings();
              handle_undo(state, &tx_ui, &conversation_history, &interrupt_counter, &stop_play_tx, &live_settings);
            }
          }
        }
      }
      recv(rx_utt) -> msg => {
        //  –––––––––––––––––––––––––––––––––––––
        //   user audio input handler
        //  –––––––––––––––––––––––––––––––––––––
        let Ok(utt) = msg else { break };
        if utt.kind == UtteranceKind::Discard {
          crate::log::log("debug", "Utterance discarded (reset)");
          continue;
        }
        ensure_save_setup(&conversation_history, &settings_clone)?;
        if let Some(wav_tx) = crate::playback::wav_tx() {
          wav_tx.send(utt.audio.clone()).unwrap_or(());
        }

        let state = GLOBAL_STATE.get().expect("AppState not initialized");
        state.conversation_paused.store(false, Ordering::Relaxed);
        // start rendering for this turn (agent response to user query)
        state.processing_response.store(true, Ordering::Relaxed);
        // Covers the whole turn, including the LLM-thinking and TTS-synthesis
        // windows before any audio is audible, so the mic can barge in during
        // those too (see `reply_in_flight`'s doc comment in state.rs).
        state.reply_in_flight.store(true, Ordering::Relaxed);

        crate::log::log("debug", &format!("Received audio chunk of len {}", utt.audio.data.len()));
        crate::log::log("debug", "Transcribing utterance...");
        let user_text = match &utt.text {
          Some(t) => t.clone(),
          None => {
            // Spinner while STT runs, same as the LLM step already gets -
            // otherwise the bar just shows "paused"/"recording" through a
            // window where the mic is actually done and something is busy,
            // which reads as stuck rather than working.
            ui.thinking.store(true, Ordering::Relaxed);
            let result = transcribe_utterance(whisper, &utt.audio, &state.language.lock().unwrap());
            ui.thinking.store(false, Ordering::Relaxed);
            result?
          }
        };
        crate::log::log("info", &format!("Transcribed: '{}'", user_text));
        let user_text = user_text.trim().to_string();

        // Speech while the compose popup is open is written into its message
        // field, not sent.
        if utt.text.is_none()
          && utt.kind == UtteranceKind::Llm
          && !user_text.is_empty()
          && crate::compose::append_transcript(state, &user_text)
        {
          state.processing_response.store(false, Ordering::Relaxed);
          state.reply_in_flight.store(false, Ordering::Relaxed);
          let _ = tx_ui.send("compose_update|".to_string());
          continue;
        }

        // Daemon dictation: the transcript goes to the clipboard/paste, not to the LLM.
        if utt.kind == UtteranceKind::Paste {
          state.processing_response.store(false, Ordering::Relaxed);
          state.reply_in_flight.store(false, Ordering::Relaxed);
          if user_text.is_empty() {
            crate::log::log("debug", "Transcription returned empty string; nothing to paste");
          } else if let Some(tx) = &tx_action {
            let _ = tx.send(DaemonAction::Paste(user_text));
          }
          continue;
        }

        if user_text.is_empty() {
          crate::log::log("debug", "Transcription returned empty string");
          continue;
        }

        let speech_end_ms = crate::util::SPEECH_END_AT.load(std::sync::atomic::Ordering::SeqCst);
        let mut first_phrase_logged = false;
        if user_text.is_empty() {
          crate::log::log("debug", "Transcription returned empty string");
          state.processing_response.store(false, Ordering::Relaxed);
          state.reply_in_flight.store(false, Ordering::Relaxed);
          continue;
        }
        // Daemon LLM turn with selected text: speech first, then the selection.
        let user_text = compose_user_text(user_text, utt.attachment.as_deref());

        let system_prompt = state.system_prompt.lock().unwrap().clone();
        // Conversation mode only: recall stored memories relevant to what the user
        // just said ([memory] recall_max of them) through the system prompt. A
        // debate turn never sends this prompt (it `continue`s below), so skip the
        // lookup for it.
        let in_debate = GLOBAL_STATE
          .get()
          .map_or(false, |s| s.debate_enabled.load(Ordering::SeqCst));
        let system_prompt = if in_debate || !state.memory_remember.load(Ordering::Relaxed) {
          system_prompt
        } else {
          let agent = state.agent_name.lock().unwrap().clone();
          let language = state.language.lock().unwrap().clone();
          let recall_max = state.memory_recall_max.load(Ordering::Relaxed) as usize;
          crate::memory::augment_system_prompt(system_prompt, &user_text, &agent, &language, recall_max)
        };
        let hist = conversation_history.lock().unwrap();
        let mut messages = Vec::new();
        messages.push(ChatMessage{role:"system".to_string(), content:system_prompt.clone(), agent_name:None, ..Default::default()});

        for m in hist.iter() {
          messages.push(m.clone());
        }
        // Release the conversation history lock before re-acquiring it to push the user message
        std::mem::drop(hist);
        messages.push(ChatMessage{role:"user".to_string(), content:user_text.clone(), agent_name:None, ..Default::default()});

        let my_interrupt = interrupt_counter.load(Ordering::SeqCst);
        if handle_interruption(&interrupt_counter, my_interrupt) {
          interrupt_counter.store(my_interrupt, Ordering::SeqCst);
          continue;
        }

        // Clear STOP_STREAM flag to ensure user text displays fully
        crate::ui::STOP_STREAM.store(false, Ordering::Relaxed);
        send_user_message_ui(&tx_ui, &user_text, false);
        push_user_message(&conversation_history, &user_text);
        record_user_audio(&conversation_history, &utt.audio);
        perform_save(&conversation_history, &settings_clone);
        // Memory extraction starts now, from the user's words alone, and runs
        // alongside the reply rather than after it.
        remember_user_turn(&settings_clone, &conversation_history, &interrupt_counter);

        // Check if debate mode is enabled
        let state = GLOBAL_STATE.get().expect("AppState not initialized");
        if state.debate_enabled.load(Ordering::SeqCst) {
        debate_interrupted = false;
          // User has interrupted the debate with new input
          // Update debate subject and continue debate
          {
            let mut subject = state.debate_subject.lock().unwrap();
            *subject = user_text.clone();
          }
          // Stop playback immediately
          let _ = stop_play_tx.try_send(());
          // Signal playback is done for user input
          state.playback.playback_active.store(false, Ordering::Relaxed);
          // No reply starts here - the debate loop picks this subject up on
          // its own next turn, via `handle_reply`, which manages the flag itself.
          state.reply_in_flight.store(false, Ordering::Relaxed);
          continue;
        }

        // Agents with tools on a provider that can take them: the tool loop
        // does the whole turn (streaming, phrase-by-phrase TTS, history, save).
        let live_settings = state.live_agent_settings();
        let tools = usable_tools(&live_settings);
        if !tools.is_empty() {
          react_loop(
            state,
            &live_settings,
            &conversation_history,
            &tx_ui,
            &tts_tx,
            &tts_done_rx,
            &rt,
            &interrupt_counter,
            user_text.clone(),
            &tools,
          );
          crate::memory::flush_ui_notices();
          state.processing_response.store(false, Ordering::Relaxed);
          continue;
        }

        ui.thinking.store(true, Ordering::Relaxed);

        // --save-html: the reply streamed below lands at this history index;
        // its audio is recorded until the next turn opens, because this path
        // does not wait for playback to drain before looping.
        crate::html_export::open_turn(
          conversation_history.lock().unwrap().len(),
          &settings_clone.name,
        );
        // Snapshot interruption counter for this assistant turn.
        let speaker_arc = std::sync::Arc::new(std::sync::Mutex::new(PhraseSpeaker::new()));

        let _ = tx_ui.send("line|".to_string());
        let _ = tx_ui.send(format!("line|{}", crate::ui::ASSIST_LABEL));

        // clones for the on_piece closure
        let speaker_arc_cloned_for_closure = speaker_arc.clone();
        let tx_ui_cloned_for_closure = tx_ui.clone();
        let tts_tx_cloned_for_closure = tts_tx.clone();
        // Cleared once this whole reply (request + streaming) is done, not on
        // the first token: the spinner should stay up through the entire
        // "busy generating" window, only stepping aside for the play icon
        // once audio actually starts (the bottom bar checks `play` first).
        let ui_thinking_cloned_for_closure = ui.thinking.clone();
        // Capture conversation history and assistant name for history updates
        let conv_hist_for_closure = conversation_history.clone();
        let assistant_name_for_closure = settings_clone.name.clone();

        // called on every chunk received from llm
        let voice_for_tts = state.voice.lock().unwrap().clone();
        let voice_for_tts_inner = voice_for_tts.clone();
        // Clone for use inside closure

        // reply accumulator for single ChatMessage
        let reply_accum = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let reply_accum_cloned = reply_accum.clone();
        let on_piece = move |piece: &str| {
          if piece.is_empty() {
            return;
          }
          // Short-lived lock: the guard is dropped at the end of this statement.
          let phrases = speaker_arc_cloned_for_closure.lock().unwrap().push_text(piece);
          for phrase in phrases {
            if !first_phrase_logged {
              let elapsed_ms = crate::util::now_ms(&START_INSTANT) - speech_end_ms;
              crate::log::log("info", &format!("Time from speech end to first phrase playback: {:.2?}", elapsed_ms));
              first_phrase_logged = true;
            }
              // accumulate reply for single ChatMessage
            if let Ok(mut acc) = reply_accum_cloned.lock() {
              acc.push_str(&phrase.text);
              acc.push(' ');
            }
            // send the complete phrase to tts (source code inside ``` is never spoken)
            let mut cleaned = phrase.tts.clone();
            if !cleaned.trim().is_empty() {
              cleaned.push(' ');
              crate::log::log("info", &format!("Sending phrase to TTS: '{}' (original: '{}'), interrupt={}", cleaned, phrase.text, my_interrupt));
              let _ = tts_tx_cloned_for_closure.send((cleaned, my_interrupt, voice_for_tts_inner.clone()));
            }
          }

          // Update conversation history with this piece (same as handle_reply does).
          // History first, then the UI: an attaching daemon client snapshots the
          // history and must not see a piece twice.
          push_or_update_last_assistant(&conv_hist_for_closure, piece, &assistant_name_for_closure);

          // send raw piece immediately
          let mut ui_piece = piece.to_string();
          if ui_piece.ends_with('.') || ui_piece.ends_with('!') || ui_piece.ends_with('?') {
            ui_piece.push(' ');
          }
          let _ = tx_ui_cloned_for_closure.send(format!("stream|{}", ui_piece));
        };

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let interrupt_counter_cloned = interrupt_counter.clone();
        let target = crate::llm::LlmTarget::from_state(state);
        let on_piece_cloned = std::sync::Arc::new(std::sync::Mutex::new(on_piece));
        let handle = std::thread::spawn(move || {
          rt.block_on(async {
            match crate::llm::stream_response_into(
              &messages,
              &target,
              interrupt_counter_cloned.clone(),
              my_interrupt,
              &mut *on_piece_cloned.lock().unwrap(),
            )
            .await
            {
              Ok(_) => Ok(()),
              Err(e) => {
                crate::log::log(
                  "error",
                  &format!("llm error ({}): {}. {}", target.provider, e, target.hint()),
                );
                Err(e)
              }
            }
          })
        });
        // ignore join result to prevent panic on llm error
        let _join_result = handle.join();

        // Memory notices held back while the reply streamed can show now.
        crate::memory::flush_ui_notices();
        ui_thinking_cloned_for_closure.store(false, Ordering::Relaxed);
        // Nothing was produced (request failed / interrupted before the first
        // token): no audio will ever clear the flag, so clear it here.
        let produced_nothing = reply_accum.lock().map(|a| a.trim().is_empty()).unwrap_or(true);
        if produced_nothing {
          state.processing_response.store(false, Ordering::Relaxed);
          state.reply_in_flight.store(false, Ordering::Relaxed);
        }
        // Prepare clones for post-closure use
        let speaker_arc_for_after = speaker_arc.clone();
        let reply_accum_for_after = reply_accum.clone();
        let tts_tx_for_after = tts_tx.clone();
        let voice_for_tts_for_after = voice_for_tts.clone();

        // Flush any remaining phrase from the speaker when stream ends
        let last_phrase = speaker_arc_for_after.lock().unwrap().flush();
        if let Some(last_phrase) = last_phrase {
          // accumulate reply
          if let Ok(mut acc) = reply_accum_for_after.lock() {
            acc.push_str(&last_phrase.text);
            acc.push(' ');
          }
          // send to TTS (source code inside ``` is never spoken)
          let mut cleaned = last_phrase.tts.clone();
          if !cleaned.trim().is_empty() {
            cleaned.push(' ');
            let _ = tts_tx_for_after.send((cleaned, my_interrupt, voice_for_tts_for_after.clone()));
          }
        }
        // Persist conversation after streaming (same as handle_reply does at line 970)
        perform_save(&conversation_history, &settings_clone);
        if !produced_nothing {
          // Hold `reply_in_flight` through the trailing synthesis/playback
          // too: phrases here are queued without waiting for each one's
          // synthesis to finish, so without this wait the flag would drop
          // while a later phrase is still being synthesized or played.
          wait_for_playback(state, &interrupt_counter, my_interrupt);
          state.reply_in_flight.store(false, Ordering::Relaxed);
        }
      }
      // Keeps the top-of-loop checks (including `debate_pending_submit`)
      // running while idle in conversation mode: starting a debate from the
      // Ctrl+D popup, or switching modes when `--max-turns` is reached,
      // sends nothing on `rx_cmd`/`rx_utt`, so without this timeout those
      // checks would only run again once the user spoke - by which point the
      // spoken utterance would already have overwritten the typed subject.
      default(std::time::Duration::from_millis(100)) => {}
    }
  }
  Ok(())
}

// PRIVATE
// ------------------------------------------------------------------

/// Get response from LLM for debate mode (synchronous, non-streaming)
async fn get_response(
  messages: Vec<ChatMessage>,
  agent: &crate::config::AgentSettings,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
  let interrupt_counter = Arc::new(AtomicU64::new(0));
  let mut result = String::new();
  let mut on_piece = |piece: &str| {
    result.push_str(piece);
  };
  crate::llm::stream_response_into(
    &messages,
    &crate::llm::LlmTarget::from_settings(agent),
    interrupt_counter.clone(),
    0,
    &mut on_piece,
  )
  .await?;
  Ok(result)
}

/// Persist conversation history if needed
fn perform_save(
  conversation_history: &ConversationHistory,
  settings: &crate::config::AgentSettings,
) {
  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  let save_path = state.save_path.lock().unwrap().clone();
  if save_path.is_none() && !crate::html_export::is_active() {
    return;
  }
  let metadata = build_metadata(state, settings);
  if let Some(path) = save_path {
    let _ = save_conversation(conversation_history, Some(&path), Some(&metadata));
  }
  // the html export is rewritten from scratch on every turn, so the folder is
  // playable while the conversation is still going
  let snapshot = conversation_history.lock().unwrap().clone();
  crate::html_export::render(&snapshot, &metadata);
}

/// Describe the running conversation the way both exports need it.
fn build_metadata(state: &AppState, settings: &crate::config::AgentSettings) -> SaveMetadata {
  let is_debate = state.debate_enabled.load(Ordering::SeqCst);
  let agents = if is_debate {
    state.debate_agents.lock().unwrap().clone()
  } else {
    vec![settings.clone()]
  };
  SaveMetadata {
    start_date: state.start_date.lock().unwrap().clone(),
    agents,
    is_debate,
    system_prompt: settings.system_prompt.clone(),
    voice: settings.voice.clone(),
  }
}

/// Turn `-s`/`--save-html` on if newly requested (`state.save_enabled`/
/// `save_html_enabled`, flipped by a daemon-attach client's `StartSave`)
/// and not already set up. Called both at the top of the main loop and again
/// at the very start of each utterance received: the flag can flip between
/// one call and the next while the loop sits blocked in `select!` waiting on
/// exactly the utterance that would otherwise go unsaved, so the loop-top
/// call alone is one full turn too late for whichever utterance woke it.
fn ensure_save_setup(
  conversation_history: &ConversationHistory,
  settings_clone: &crate::config::AgentSettings,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  let save_now = state.save_enabled.load(Ordering::Relaxed);
  let save_html_now = state.save_html_enabled.load(Ordering::Relaxed);
  let needs_setup = (save_now && state.save_path.lock().unwrap().is_none())
    || (save_html_now && !crate::html_export::is_active());
  if needs_setup {
    maybe_setup_and_save(conversation_history, settings_clone, save_now, save_html_now)?;
  }
  Ok(())
}

/// Give the last pushed user message its own wav file (`--save-html`).
fn record_user_audio(conversation_history: &ConversationHistory, audio: &crate::audio::AudioChunk) {
  if !crate::html_export::is_active() {
    return;
  }
  let idx = conversation_history.lock().unwrap().len().saturating_sub(1);
  crate::html_export::record_audio_turn(idx, "user", audio);
}

fn maybe_setup_and_save(
  conversation_history: &ConversationHistory,
  settings_clone: &crate::config::AgentSettings,
  save: bool,
  save_html: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  if !save && !save_html {
    return Ok(());
  }
  let state = GLOBAL_STATE.get().expect("AppState not initialized");
  let need_txt = save && state.save_path.lock().unwrap().is_none();
  let need_html = save_html && !crate::html_export::is_active();

  if need_txt || need_html {
    let home = crate::util::get_user_home_path().ok_or("Unable to determine home directory")?;
    let conv_dir = home.join(".vtmate").join("conversations");
    fs::create_dir_all(&conv_dir)?;

    let now = Local::now();
    let date_str = {
      let started = state.start_date.lock().unwrap().clone();
      if started.is_empty() {
        now.format("%Y-%m-%d_%H-%M-%S").to_string()
      } else {
        started
      }
    };
    // -s and --save-html name their output after the same session, so both
    // sit in one `CONVERSATION-<stem>/` (or `DEBATE-<stem>/`) folder: reuse
    // whichever of the two is already running rather than starting a second
    // folder for it.
    let folder_name = active_save_folder(state).unwrap_or_else(|| {
      let kind = if state.debate_enabled.load(Ordering::SeqCst) {
        "DEBATE"
      } else {
        "CONVERSATION"
      };
      format!("{}-{}_{}", kind, date_str, &Uuid::new_v4().to_string()[..8])
    });
    let session_dir = conv_dir.join(&folder_name);

    if need_txt {
      fs::create_dir_all(&session_dir)?;
      let path = session_dir.join("conversation.txt");
      *state.save_path.lock().unwrap() = Some(path.clone());
      let wav_tx = crate::audio::init_wav_writer(&session_dir.join("conversation.wav"), 500);
      set_wav_tx(wav_tx);
    }
    if need_html {
      let start_idx = conversation_history.lock().unwrap().len();
      crate::html_export::init(&session_dir, start_idx)?;
    }
    *state.start_date.lock().unwrap() = date_str;
  }

  perform_save(conversation_history, settings_clone);
  Ok(())
}

/// Folder currently receiving `-s`/`--save-html` output, if either is
/// running: the `-s` text/wav export's own folder, or `--save-html`'s if
/// only that one is active. Used both to reuse one shared folder between the
/// two (see `maybe_setup_and_save` above) and by the Ctrl+E save popup to
/// show where the running session is being written.
pub fn active_save_folder(state: &AppState) -> Option<String> {
  state
    .save_path
    .lock()
    .unwrap()
    .as_ref()
    .and_then(|p| p.parent())
    .and_then(|p| p.file_name())
    .map(|s| s.to_string_lossy().to_string())
    .or_else(crate::html_export::dir_name)
}

/// Stop `-s`/`--save-html` mid-conversation (the Ctrl+E popup's "Stop
/// recording"): finalizes whatever is currently open and clears the flags,
/// without touching the conversation itself - unlike
/// `AppState::reset_conversation`, which a full history reset also goes
/// through and which throws the transcript away too.
pub fn stop_save(state: &AppState) {
  crate::html_export::finish();
  crate::playback::clear_wav_tx();
  crate::html_export::reset();
  *state.save_path.lock().unwrap() = None;
  state.save_enabled.store(false, Ordering::Relaxed);
  state.save_html_enabled.store(false, Ordering::Relaxed);
}

/// A phrase emitted by `PhraseSpeaker`.
struct SpokenPhrase {
  /// The phrase as displayed and stored in the history.
  text: String,
  /// What TTS gets: fenced ``` code removed, special chars stripped. Empty when
  /// the phrase was only code and must not be spoken.
  tts: String,
}

/// True when a trailing `.` reads as the end of a sentence, rather than a
/// list marker ("1.") or a decimal ("3.14") still streaming in - both have a
/// digit immediately before the period. Flushing on those splits a numbered
/// list's marker from its text and forces a stray line break between them.
fn ends_sentence(buf: &str) -> bool {
  let mut chars = buf.chars().rev();
  if chars.next() != Some('.') {
    return false;
  }
  !matches!(chars.next(), Some(c) if c.is_ascii_digit())
}

/// Emits phrases when punctuation/newline/length threshold happens.
///
/// Shared between threads behind a `Mutex`; each emitted phrase carries both
/// its display text and its TTS text, computed together in one call.
struct PhraseSpeaker {
  buf: String,
  /// true while inside a ``` fenced code block; code is displayed but never spoken
  in_code: bool,
}
impl PhraseSpeaker {
  fn new() -> Self {
    Self { buf: String::new(), in_code: false }
  }
  /// Phrases completed by `s`: one per line ended in the buffer so far, plus
  /// the remainder when it ends a sentence. Whatever follows the last newline
  /// stays buffered - a chunk such as ":\n\n1" (several tokens at once, as a
  /// server buffering for tool calls sends them) must not glue the "1" of a
  /// list marker onto the line before it.
  fn push_text(&mut self, s: &str) -> Vec<SpokenPhrase> {
    self.buf.push_str(s);
    let mut out = Vec::new();
    while let Some(nl) = self.buf.find('\n') {
      let rest = self.buf.split_off(nl + 1);
      out.extend(self.flush());
      self.buf = rest;
    }
    if ends_sentence(&self.buf) {
      out.extend(self.flush());
    }
    out
  }
  fn flush(&mut self) -> Option<SpokenPhrase> {
    let text = self.buf.trim_end().to_string();
    self.buf.clear();
    if text.is_empty() {
      return None;
    }
    let tts = crate::util::tts_text(&text, &mut self.in_code);
    Some(SpokenPhrase { text, tts })
  }
}

fn handle_interruption(interrupt_counter: &Arc<AtomicU64>, current: u64) -> bool {
  if interrupt_counter.load(Ordering::SeqCst) != current {
    true
  } else {
    false
  }
}

fn handle_undo(
  state: &AppState,
  tx_ui: &Sender<String>,
  conversation_history: &ConversationHistory,
  interrupt_counter: &Arc<AtomicU64>,
  stop_play_tx: &Sender<()>,
  settings: &crate::config::AgentSettings,
) {
  // Check if this undo was triggered during an ongoing response
  // (keyboard thread sets this flag and increments the interrupt counter)
  let was_interrupted = state.undo_pending.swap(false, Ordering::SeqCst);

  // If a response was in progress, interrupt it (same as Esc)
  if was_interrupted {
    // Remove partial assistant message if present
    let mut h = conversation_history.lock().unwrap();
    if let Some(last) = h.last() {
      if last.role == "assistant" {
        h.pop();
      }
    }
    drop(h);
    // Reset processing flag after interrupt
    state.processing_response.store(false, Ordering::Relaxed);
    state.reply_in_flight.store(false, Ordering::Relaxed);
    interrupt_counter.fetch_add(1, Ordering::SeqCst);
    let _ = stop_play_tx.try_send(());
    let _ = tx_ui.send("user_interrupt_show|".to_string());
    // The interrupted response was NOT saved to history (interrupt check in streaming code),
    // so we do NOT pop — the user message that triggered it stays.
  } else {
    // No ongoing response: remove the last message from history
    let mut h = conversation_history.lock().unwrap();
    h.pop();
    drop(h);
  }

  // Memories made for a turn whose user message is gone go with it.
  let history_len = conversation_history.lock().unwrap().len();
  let reverted = crate::memory::journal::undo_from(history_len);

  // Clear and re-render history
  let _ = tx_ui.send("redraw_full_history|".to_string());
  let _ = tx_ui.send("line|\n\x1b[32m↻ Last message reverted \x1b[0m\n".to_string());
  if reverted > 0 {
    let _ = tx_ui.send(format!(
      "line|\x1b[90m🧠 {} memory change{} reverted\x1b[0m",
      reverted,
      if reverted == 1 { "" } else { "s" }
    ));
  }

  // Persist conversation after undo
  perform_save(&conversation_history, settings);
}

/// Handle a single conversation reply when debate mode is disabled
// Helper to push or update last assistant message
fn push_or_update_last_assistant(
  conversation_history: &ConversationHistory,
  new_piece: &str,
  agent_name: &str,
) {
  let mut hist = conversation_history.lock().unwrap();
  if let Some(last) = hist.last_mut() {
    if last.role == "assistant" {
      let needs_gap = !last.content.is_empty()
        && !last.content.ends_with(char::is_whitespace)
        && !new_piece.starts_with(char::is_whitespace);
      if needs_gap {
        last.content.push(' ');
      }
      last.content.push_str(new_piece);
      return;
    }
  }
  hist.push(ChatMessage {
    role: "assistant".to_string(),
    content: new_piece.to_string(),
    agent_name: Some(agent_name.to_string()),
    ..Default::default()
  });
}

fn remove_empty_placeholder(conversation_history: &ConversationHistory) {
  let mut hist = conversation_history.lock().unwrap();
  if let Some(last) = hist.last() {
    if last.role == "assistant" && last.content.is_empty() {
      hist.pop();
    }
  }
}

/// The tools an agent's turn may use: its `tools` setting, when the provider
/// can carry tool calls (`llm::supports_tool_calling`: local servers, the
/// OpenAI-protocol hosted providers, every cli provider). An agent with tools
/// on any other provider (anthropic-api, google-api) is warned about once and
/// answers without them.
fn usable_tools(settings: &crate::config::AgentSettings) -> Vec<String> {
  if settings.tools.is_empty() {
    return vec![];
  }
  if crate::llm::supports_tool_calling(&settings.provider) {
    return settings.tools.clone();
  }
  static WARNED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
  let mut warned = WARNED
    .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
    .lock()
    .unwrap_or_else(|p| p.into_inner());
  if warned.insert(settings.name.clone()) {
    crate::log::log(
      "warning",
      &format!(
        "agent '{}' lists tools ({}) but provider '{}' cannot carry tool calls yet; answering without tools",
        settings.name,
        settings.tools.join(", "),
        settings.provider
      ),
    );
  }
  vec![]
}

/// One assistant turn with tool calling: the model may call the agent's tools
/// any number of times before its final answer; text is displayed, spoken and
/// persisted phrase by phrase as it streams. Same contract as `handle_reply`:
/// busy flags, assistant placeholder, html turn, playback drain, save.
fn react_loop(
  state: &AppState,
  settings: &crate::config::AgentSettings,
  conversation_history: &ConversationHistory,
  tx_ui: &Sender<String>,
  tts_tx: &Sender<(String, u64, String)>,
  tts_done_rx: &Receiver<u64>,
  rt: &tokio::runtime::Runtime,
  interrupt_counter: &Arc<AtomicU64>,
  user_msg: String,
  available_tools: &[String],
) -> Option<String> {
  let my_interrupt = interrupt_counter.load(Ordering::SeqCst);
  state.ui.thinking.store(true, Ordering::Relaxed);
  state.reply_in_flight.store(true, Ordering::Relaxed);
  // Assistant placeholder: the label, and the slot streamed phrases update.
  let turn_idx = {
    let mut hist = conversation_history.lock().unwrap();
    hist.push(ChatMessage {
      role: "assistant".to_string(),
      content: "".to_string(),
      agent_name: Some(settings.name.clone()),
      ..Default::default()
    });
    hist.len() - 1
  };
  crate::html_export::open_turn(turn_idx, &settings.name);

  let reply = react_loop_inner(
    state,
    settings,
    conversation_history,
    tx_ui,
    tts_tx,
    tts_done_rx,
    rt,
    interrupt_counter,
    user_msg,
    available_tools,
  );

  state.ui.thinking.store(false, Ordering::Relaxed);
  if interrupt_counter.load(Ordering::SeqCst) == my_interrupt {
    // Let the reply's audio drain before the next turn can start (the html
    // turn stays open until then, like `handle_reply` does).
    wait_for_playback(state, interrupt_counter, my_interrupt);
    perform_save(conversation_history, settings);
  }
  state.reply_in_flight.store(false, Ordering::Relaxed);
  reply
}

fn react_loop_inner(
  state: &AppState,
  settings: &crate::config::AgentSettings,
  conversation_history: &ConversationHistory,
  tx_ui: &Sender<String>,
  tts_tx: &Sender<(String, u64, String)>,
  tts_done_rx: &Receiver<u64>,
  rt: &tokio::runtime::Runtime,
  interrupt_counter: &Arc<AtomicU64>,
  user_msg: String,
  available_tools: &[String],
) -> Option<String> {
  let system_prompt = settings.system_prompt.replace("\\n", "\n");
  let system_prompt = augment_system_prompt(system_prompt, available_tools, &settings.language);
  // Long-term memory recall: conversation mode only, never inside a debate.
  let system_prompt = if state.debate_enabled.load(Ordering::SeqCst) || !settings.memory_remember {
    system_prompt
  } else {
    crate::memory::augment_system_prompt(
      system_prompt,
      &user_msg,
      &settings.name,
      &settings.language,
      settings.memory_recall_max,
    )
  };

  let assistant_name = settings.name.clone();
  let assistant_name_for_closure = assistant_name.clone();
  let my_interrupt = interrupt_counter.load(Ordering::SeqCst);
  let has_tools = !available_tools.is_empty();

  // react_messages carries full reAct context (tool calls + outputs) across iterations.
  // Only the final reply is pushed to conversation_history. The caller already
  // pushed the empty assistant placeholder (and usually the user message) to
  // the history: the placeholder is left out of the request, the user message
  // is appended only when the history does not end with it.
  let mut react_messages = vec![ChatMessage {
    role: "system".to_string(),
    content: system_prompt,
    agent_name: None,
    ..Default::default()
  }];
  {
    let hist = conversation_history.lock().unwrap();
    react_messages.extend(
      hist
        .iter()
        .filter(|m| !(m.role == "assistant" && m.content.is_empty() && m.tool_calls.is_none()))
        .cloned(),
    );
  }
  let already_last = react_messages
    .last()
    .map_or(false, |m| m.role == "user" && m.content == user_msg);
  if !already_last {
    react_messages.push(ChatMessage {
      role: "user".to_string(),
      content: user_msg,
      agent_name: None,
      ..Default::default()
    });
  }

  // Render assistant label once
  let label = format!("\x1b[48;5;22;37m{}:\x1b[0m", assistant_name);
  let _ = tx_ui.send("line|".to_string());
  let _ = tx_ui.send(format!("line|{}", label));

  let originals = apply_agent_settings(state, settings);

  let max_react_loop_iters = 20;
  // Tool calls that failed this turn, by their exact payload, with the error:
  // a model that answers a failure by sending the very same call again gets
  // told so instead of running it again, and a third time ends the turn.
  let mut failed_calls: std::collections::HashMap<String, String> = std::collections::HashMap::new();
  let mut repeated_failures: u32 = 0;
  let mut react_loop_count = 0;
  // Track the last reply text across iterations
  let mut last_reply = String::new();

  loop {
    react_loop_count += 1;
    if react_loop_count > max_react_loop_iters {
      crate::log::log(
        "warning",
        "react loop exceeded max iterations, using last text as final response",
      );
      // Prefer the last thing actually said; fall back to scanning react_messages.
      let final_reply = if !last_reply.is_empty() {
        last_reply.clone()
      } else {
        react_messages
          .iter()
          .rev()
          .find(|m| m.role == "assistant" && !m.content.is_empty())
          .map(|m| m.content.clone())
          .unwrap_or_else(|| {
            crate::log::log("error", "no text response found in react loop history");
            "Lo siento, no pude completar la solicitud tras varios intentos.".to_string()
          })
      };
      // last_reply was already displayed, spoken and pushed to conversation_history
      // when it was produced. Anything else still has to be shown and spoken.
      if last_reply.is_empty() {
        let _ = tx_ui.send(format!("line|{}", final_reply));
        let mut in_code = false;
        for phrase in split_into_phrases(&final_reply) {
          let spoken = crate::util::tts_text(&phrase, &mut in_code);
          if !spoken.trim().is_empty() {
            let _ = tts_tx.send((spoken, my_interrupt, settings.voice.clone()));
            let _ = tts_done_rx.recv();
          }
        }
        push_or_update_last_assistant(
          &conversation_history,
          &final_reply,
          &assistant_name_for_closure,
        );
      }
      perform_save(&conversation_history, settings);
      restore_agent_settings(state, originals);
      return Some(final_reply);
    }
    if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
      // Remove empty assistant placeholder if still empty
      remove_empty_placeholder(&conversation_history);
      restore_agent_settings(state, originals);
      perform_save(&conversation_history, settings);
      return Some("User interrupted the request.".to_string());
    }

    let mut tool_calls: Vec<serde_json::Value> = Vec::new();
    crate::log::log(
      "debug",
      &format!("react_loop: starting iteration {}", react_loop_count),
    );
    // Memory changes made by this iteration's tool calls belong to this turn's
    // user message (for Undo); the scope also tells the memory tools which
    // agent and language they serve, so their schemas list the right predicates.
    let user_idx = conversation_history
      .lock()
      .unwrap()
      .iter()
      .rposition(|m| m.role == "user");
    let _turn_scope =
      user_idx.map(|idx| crate::memory::journal::begin(idx, &settings.name, &settings.language));
    let speaker_arc = Arc::new(Mutex::new(PhraseSpeaker::new()));
    let reply_accum = Arc::new(Mutex::new(String::new()));
    // Separate accumulator for reasoning tokens (Gemma 4, DeepSeek, etc.)
    // Reasoning is displayed with a visual distinction but NOT spoken via TTS.
    let reasoning_accum = Arc::new(Mutex::new(String::new()));

    // Text content is normally prose, displayed, spoken and persisted phrase by
    // phrase as it streams. The exception, while tools are enabled, is a tool
    // call the model wrote into the text (see `text_tool_call_start`): from
    // where it begins, nothing goes to the screen or the speaker until the
    // stream ends and it is executed, answered as malformed, or released as
    // text after all. `hold_state` is (bytes of the reply fed to the speaker
    // so far, where a text-form call begins if one has).
    let hold_json = has_tools;
    let hold_state: Arc<Mutex<(usize, Option<usize>)>> = Arc::new(Mutex::new((0, None)));
    let mut on_piece = {
      let speaker_arc = speaker_arc.clone();
      let reply_accum = reply_accum.clone();
      let hold_state = hold_state.clone();
      let tx_ui = tx_ui.clone();
      let tts_tx = tts_tx.clone();
      let tts_done_rx = tts_done_rx.clone();
      let voice = settings.voice.clone();
      let conversation_history = conversation_history.clone();
      let assistant_name = assistant_name.clone();
      let my_interrupt = my_interrupt;
      move |piece: &str| {
        if piece.is_empty() {
          return;
        }
        let phrases = {
          let mut acc = reply_accum.lock().unwrap();
          acc.push_str(piece);
          let mut speaker = speaker_arc.lock().unwrap();
          if !hold_json {
            speaker.push_text(piece)
          } else {
            let mut hold = hold_state.lock().unwrap();
            let (fed, json_start) = *hold;
            if json_start.is_some() {
              Vec::new()
            } else if let Some(at) = text_tool_call_start(&acc[fed..]).map(|i| fed + i) {
              // prose before the call is spoken right away, whole
              let mut phrases = speaker.push_text(&acc[fed..at]);
              phrases.extend(speaker.flush());
              *hold = (at, Some(at));
              phrases
            } else {
              let end = speakable_end(&acc, fed);
              *hold = (end, None);
              speaker.push_text(&acc[fed..end])
            }
          }
        };
        for phrase in &phrases {
          speak_phrase(
            &tx_ui,
            &tts_tx,
            &tts_done_rx,
            &conversation_history,
            phrase,
            &assistant_name,
            my_interrupt,
            &voice,
          );
        }
      }
    };

    let mut on_tool_call = |tc: &serde_json::Value| {
      tool_calls.push(tc.clone());
    };

    // Reasoning callback: display with visual distinction, do NOT speak
    let mut on_reasoning_piece = {
      let reasoning_accum = reasoning_accum.clone();
      let tx_ui = tx_ui.clone();
      move |piece: &str| {
        if piece.is_empty() {
          return;
        }
        if let Ok(mut acc) = reasoning_accum.lock() {
          acc.push_str(piece);
        }
        // Display reasoning with grey styling
        let _ = tx_ui.send(format!("stream|\x1b[90m{}\x1b[0m", piece));
      }
    };

    crate::log::log(
      "debug",
      &format!(
        "react_loop: sending to LLM with tools: {:?}",
        available_tools
      ),
    );
    let stream_result = rt.block_on(crate::llm::llama_server_stream_response_into(
      &react_messages,
      &crate::llm::LlmTarget::from_settings(settings),
      interrupt_counter.clone(),
      my_interrupt,
      &mut on_piece,
      has_tools,
      available_tools,
      Some(&mut on_tool_call),
      Some(&mut on_reasoning_piece),
      // `think` (whether to request the model's "thinking" mode), not
      // `has_tools`: thinking stays off here like on every other path (see
      // `reasoning_effort: "none"` in llm.rs), otherwise a Qwen3-class model
      // reasons for a long while before every tool call and every reply.
      // `on_reasoning_piece` remains a display-only safety net for a model
      // that reasons unprompted (Gemma 4, DeepSeek, ...) despite this.
      false,
    ));

    if let Err(e) = stream_result {
      crate::log::log("error", &format!("Streaming error: {}", e));
      let _ = tx_ui.send(format!("line|\x1b[31mError getting response: {}\x1b[0m", e));
      // Remove empty assistant placeholder if still empty
      remove_empty_placeholder(&conversation_history);
      restore_agent_settings(state, originals);
      perform_save(&conversation_history, settings);
      return Some(format!("Error getting response: {}", e));
    }

    // Settle what the streaming callback held back. A text-form tool call
    // joins the tool calls and leaves the reply, so it never reaches the
    // screen, the speaker or the history; a broken attempt at one is answered
    // as a failed call below (`malformed_attempt`); anything else was prose
    // after all and is released now, as is a trailing bracket that was only
    // kept back in case.
    let mut malformed_attempt: Option<(String, String)> = None;
    if hold_json {
      let (fed, json_start) = *hold_state.lock().unwrap();
      let (prose, held, tail) = {
        let acc = reply_accum.lock().unwrap();
        match json_start {
          Some(at) => (acc[..at].to_string(), Some(acc[at..].to_string()), String::new()),
          None => (acc.clone(), None, acc[fed..].to_string()),
        }
      };
      let mut release: Option<String> = (!tail.is_empty()).then_some(tail);
      if let Some(held) = held {
        match tool_calls_from_text(&held, available_tools) {
          Some((calls, rest)) => {
            crate::log::log(
              "debug",
              &format!("react_loop: {} tool call(s) taken from the reply text", calls.len()),
            );
            tool_calls.extend(calls);
            *reply_accum.lock().unwrap() = format!("{}{}", prose, rest);
            release = (!rest.is_empty()).then_some(rest);
          }
          None if text_tool_call_attempt(&held, available_tools).is_some() => {
            let tool = text_tool_call_attempt(&held, available_tools).unwrap_or_default();
            crate::log::log(
              "debug",
              &format!("react_loop: malformed text-form call to {}: {}", tool, held),
            );
            malformed_attempt = Some((tool, held));
            *reply_accum.lock().unwrap() = prose;
          }
          None => release = Some(held),
        }
      }
      if let Some(text) = release {
        let phrases = speaker_arc.lock().unwrap().push_text(&text);
        for phrase in &phrases {
          speak_phrase(
            tx_ui,
            tts_tx,
            tts_done_rx,
            conversation_history,
            phrase,
            &assistant_name_for_closure,
            my_interrupt,
            &settings.voice,
          );
        }
      }
    }

    // Flush remaining phrase (text already in reply_accum from raw pieces)
    if let Some(last_phrase) = speaker_arc.lock().unwrap().flush() {
      speak_phrase(
        tx_ui,
        tts_tx,
        tts_done_rx,
        conversation_history,
        &last_phrase,
        &assistant_name_for_closure,
        my_interrupt,
        &settings.voice,
      );
    }

    // Final reply text
    let reply = {
      let mut acc = reply_accum.lock().unwrap();
      let cloned = acc.clone();
      acc.clear();
      cloned
    };

    // Extract accumulated reasoning text
    let reasoning = {
      let mut acc = reasoning_accum.lock().unwrap();
      let cloned = acc.clone();
      acc.clear();
      cloned
    };

    crate::log::log(
      "debug",
      &format!(
        "react_loop: after stream - reply.len={}, reasoning.len={}, tool_calls.len={}",
        reply.len(),
        reasoning.len(),
        tool_calls.len()
      ),
    );
    if !reply.is_empty() {
      // the reply as the model sent it, for telling a tool call the model wrote
      // as text apart from the model merely talking about one
      crate::log::log("debug", &format!("react_loop: raw reply: {:?}", reply));
    }

    // The model tried to call a tool by writing JSON into its reply and got the
    // JSON wrong: nothing to run, nothing to say. Hand it back as the failed
    // call it was, so the model retries through the tool-call channel (or
    // answers in words) instead of the user hearing JSON read aloud.
    if let Some((tool, raw)) = malformed_attempt.take() {
      let _ = tx_ui.send(format!(
        "line|\n\x1b[41m\x1b[97m {} \x1b[0m \x1b[90mmalformed tool call in the reply text, asking the model to retry\x1b[0m",
        tool
      ));
      let _ = tx_ui.send("line|".to_string());
      react_messages.push(ChatMessage {
        role: "assistant".to_string(),
        content: raw,
        agent_name: Some(assistant_name_for_closure.clone()),
        ..Default::default()
      });
      react_messages.push(ChatMessage {
        role: "user".to_string(),
        content: format!(
          "That was not a valid tool call: the JSON is malformed. Call the tool `{}` again through the tool-calling interface with valid arguments, or reply in plain words. Never write tool calls as text.",
          tool
        ),
        agent_name: None,
        ..Default::default()
      });
      continue;
    }

    // No tool calls: LLM produced reasoning text
    // ----------------------------------------------------------
    if tool_calls.is_empty() {
      if reply.is_empty() && reasoning.is_empty() {
        // LLM produced nothing - force it to give a final text response
        react_messages.push(ChatMessage {
          role: "user".to_string(),
          content: "Please provide your final response.".to_string(),
          agent_name: None,
          ..Default::default()
        });
        continue;
      }

      // Reply text was already displayed, spoken and pushed to history phrase by
      // phrase during streaming. Without tools the stream IS the final answer, and with
      // tools a text-only response ends the loop.
      if !reply.is_empty() || !has_tools {
        perform_save(&conversation_history, settings);
        restore_agent_settings(state, originals);
        return Some(reply);
      }

      // Tools available but the LLM only produced reasoning: keep it in context and
      // let the model continue.
      react_messages.push(ChatMessage {
        role: "assistant".to_string(),
        content: reasoning.clone(),
        agent_name: Some(assistant_name_for_closure.clone()),
        ..Default::default()
      });
      continue;
    }

    // Tool calls present. Any reply text was already displayed, spoken and persisted
    // during streaming; remember it as the last thing said.
    // ----------------------------------------------------------
    if !reasoning.is_empty() {
      let _ = tx_ui.send("line|".to_string());
    }
    if !reply.is_empty() {
      last_reply = reply.clone();
    } else if !tool_calls.is_empty() {
      // The model didn't comply with the "announce before calling a tool"
      // guideline in augment_system_prompt (a real possibility - it's a
      // prompt instruction, not enforced) - fall back to a generic spoken
      // announcement so a tool call is never silent.
      speak_filler(
        tx_ui,
        tts_tx,
        tts_done_rx,
        tool_call_announcement_filler(&settings.language),
        my_interrupt,
        &settings.voice,
      );
    }

    let calls: Vec<ToolCallSpec> = tool_calls
      .iter()
      .enumerate()
      .map(|(i, tc)| normalize_tool_call(tc, react_loop_count, i))
      .collect();

    // The assistant turn that requested the tools, with its tool_calls, so the provider
    // sees a proper tool exchange. Tool results must directly follow this message, so
    // reasoning is deliberately not inserted as a separate assistant message here.
    react_messages.push(ChatMessage {
      role: "assistant".to_string(),
      content: reply.clone(),
      agent_name: Some(assistant_name_for_closure.clone()),
      tool_calls: Some(calls.iter().map(ToolCallSpec::to_json).collect()),
      ..Default::default()
    });

    crate::log::log(
      "debug",
      &format!("react_loop: executing {} tool calls", calls.len()),
    );

    // Execute tool calls; each result goes back as a `tool` message tied to its call id.
    for call in &calls {
      if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
        crate::log::log("debug", "Interrupted during tool execution");
        remove_empty_placeholder(&conversation_history);
        restore_agent_settings(state, originals);
        perform_save(&conversation_history, settings);
        return Some("User interrupted the request.".to_string());
      }
      let payload =
        serde_json::json!({ "name": call.name, "arguments": call.arguments }).to_string();
      if let Some(previous_error) = failed_calls.get(&payload).cloned() {
        repeated_failures += 1;
        if repeated_failures >= 2 {
          // Twice told, still the same call: nothing new will come of a third
          // run, so the turn ends here rather than burning the iterations.
          let _ = tx_ui.send(format!(
            "line|\n\x1b[41m\x1b[97m {} \x1b[0m \x1b[90mthe model keeps repeating a call that fails; giving up on this turn\x1b[0m",
            call.name
          ));
          let _ = tx_ui.send("line|".to_string());
          speak_filler(
            tx_ui,
            tts_tx,
            tts_done_rx,
            tool_failure_filler(&settings.language),
            my_interrupt,
            &settings.voice,
          );
          perform_save(&conversation_history, settings);
          restore_agent_settings(state, originals);
          return Some(last_reply);
        }
        let _ = tx_ui.send(format!(
          "line|\n\x1b[43m\x1b[30m {} \x1b[0m \x1b[90msame call as the one that just failed - not run again\x1b[0m",
          call.name
        ));
        let _ = tx_ui.send("line|".to_string());
        react_messages.push(ChatMessage {
          role: "tool".to_string(),
          content: format!(
            "Tool error: this is exactly the call that just failed, with the same arguments, so it was not run again. The error was: {}. Change the arguments to fix that, or tell the user what is blocking you.",
            previous_error
          ),
          agent_name: None,
          tool_call_id: Some(call.id.clone()),
          tool_name: Some(call.name.clone()),
          ..Default::default()
        });
        continue;
      }
      // Show the call to the user as its name and a one-line summary of the
      // arguments (the raw JSON is in the log, see `handle_tool_call`).
      let _ = tx_ui.send(format!(
        "line|\n\x1b[42m\x1b[30m {} \x1b[0m \x1b[90m{}\x1b[0m",
        call.name,
        tool_call_summary(&call.arguments)
      ));
      let result = crate::tools::handle_tool_call(&payload);
      // handle_tool_call always returns Ok, wrapping errors in a JSON failure payload
      let output =
        result.unwrap_or_else(|e: Box<dyn std::error::Error + Send + Sync>| e.to_string());
      let parsed: Option<serde_json::Value> = serde_json::from_str(&output).ok();
      let is_failure = parsed
        .as_ref()
        .and_then(|v| v.get("status").and_then(|s| s.as_str()))
        .map(|s| s == "failed")
        .unwrap_or(false);
      let content = if is_failure {
        let reasons = parsed
          .as_ref()
          .and_then(|v| v.get("reasons"))
          .and_then(|r| r.as_array())
          .map(|arr| {
            arr
              .iter()
              .filter_map(|r| r.as_str().map(|s| s.to_string()))
              .collect::<Vec<_>>()
              .join(", ")
          })
          .unwrap_or_default();
        failed_calls.insert(payload.clone(), reasons.clone());
        // Display the tool failure in the UI
        let _ = tx_ui.send(format!("line|The tool `{}` failed: {}", call.name, reasons));
        let _ = tx_ui.send("line|".to_string());
        // Guaranteed spoken acknowledgment, independent of whether the model
        // itself comments on the failure in its next turn (see the "if a tool
        // call fails..." guideline in augment_system_prompt) - otherwise a
        // broken tool can go through several silent retries before anything
        // is heard.
        speak_filler(
          tx_ui,
          tts_tx,
          tts_done_rx,
          tool_failure_filler(&settings.language),
          my_interrupt,
          &settings.voice,
        );
        format!("Tool error: {}. Try a different approach.", reasons)
      } else {
        // Display the tool result in the UI
        let _ = tx_ui.send(format!("line|{}", output.trim()));
        let _ = tx_ui.send("line|".to_string());
        output
      };

      react_messages.push(ChatMessage {
        role: "tool".to_string(),
        content,
        agent_name: None,
        tool_call_id: Some(call.id.clone()),
        tool_name: Some(call.name.clone()),
        ..Default::default()
      });
    }

    // Loop: send updated messages back to LLM
  }
}

fn augment_system_prompt(
  mut system_prompt: String,
  available_tools: &[String],
  language: &str,
) -> String {
  if !available_tools.is_empty() {
    let current_date = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let cwd = std::env::current_dir()
      .unwrap_or_default()
      .to_string_lossy()
      .to_string();
    system_prompt.push_str("\n\nAvailable tools:\n");
    for tool in available_tools {
      match tool.as_str() {
        "read_file" => {
          system_prompt.push_str(
            "        - read_file: Read file contents, including multiple range reads at once\n",
          );
        }
        "apply_patch" => {
          system_prompt
            .push_str("        - apply_patch: applies a patch to a file using diff notation\n");
        }
        "bash_command" => {
          system_prompt
            .push_str("        - bash_command: Execute bash commands (ls, grep, find, etc.)\n");
        }
        "glob" => {
          system_prompt
            .push_str("        - glob: search for files using glob patterns like **/*.js or *\n");
        }
        "grep" => {
          system_prompt.push_str("        - grep: search matching content across files in a directory using full regex syntax\n");
        }
        "search" => {
          system_prompt.push_str("        - search: search online urls for a search term\n");
        }
        "web_fetch" => {
          system_prompt.push_str("        - web_fetch: get page links and content of a url\n");
        }
        "store_memory" => {
          system_prompt.push_str(
            "        - store_memory: store a useful fact from the conversation for later recall\n",
          );
        }
        "forget_memory" => {
          system_prompt.push_str(
            "        - forget_memory: delete stored memories the user says are wrong or outdated\n",
          );
        }
        "remember" => {
          system_prompt
            .push_str("        - remember: retrieve relevant memories based on a query\n");
        }
        "todo_define" => {
          system_prompt.push_str("        - todo_define: define the TODO list (title, description, initial tasks with optional nested subtasks); there is only one list and this replaces it\n");
        }
        "todo_update" => {
          system_prompt.push_str("        - todo_update: apply add/edit/remove/reorder operations to the TODO list's tasks, addressed by a 0-based path array (e.g. [1, 0] = subtask 0 of top-level task 1); applied atomically\n");
        }
        "todo_get" => {
          system_prompt.push_str("        - todo_get: read the TODO list with its progress\n");
        }
        "todo_set_status" => {
          system_prompt.push_str("        - todo_set_status: set one task's status ('pending', 'in_progress', or 'done') in the TODO list\n");
        }
        "todo_delete" => {
          system_prompt.push_str("        - todo_delete: delete the TODO list\n");
        }
        _ => {}
      }
    }
    // Add dynamic HTTP request tools
    let http_defs = crate::tools::http_request::load_http_request_definitions();
    for def in http_defs {
      if available_tools.contains(&def.tool_definition.name) {
        system_prompt.push_str(&format!(
          "        - {}: {}\n",
          def.tool_definition.name, def.tool_definition.description
        ));
      }
    }
    system_prompt.push_str("\n");
    // Every guideline below names only tools this agent actually has: a model
    // told about a tool it cannot see (an agent without `search` told to
    // search, say) announces a call it cannot make and the turn ends there.
    let has = |name: &str| available_tools.iter().any(|t| t == name);
    let works_with_files = has("read_file") || has("bash_command") || has("apply_patch") || has("glob") || has("grep");
    system_prompt.push_str("      Guidelines:\n");
    if has("read_file") && has("bash_command") {
      system_prompt.push_str("        - Use read_file to examine files instead of bash_command.\n");
    }
    if has("bash_command") {
      system_prompt.push_str("        - Use bash_command for file operations like ls, rg, find... or to build a smart command for a complex task in one go\n");
      system_prompt.push_str(
        "        - Use bash_command for new files, complete rewrites or append to end of file\n",
      );
    }
    if has("apply_patch") {
      system_prompt.push_str("        - Use apply_patch for precise file changes, unified diff patch should match exactly\n");
      system_prompt.push_str("        - When changing multiple separate locations in one file, use one apply_patch call with multiple entries instead of multiple apply_patch calls\n");
      system_prompt.push_str("        - Each apply_patch call uses the current file state, not old file states before applying changes to it. Do not emit overlapping or nested edits. Merge nearby changes into one apply_patch.\n");
      system_prompt.push_str("        - Keep apply_patch as small as possible while still being unique in the file. Do not pad with large unchanged regions.\n");
    }
    system_prompt.push_str("        - Be concise in your responses\n");
    if works_with_files {
      system_prompt.push_str("        - Show file paths clearly when working with files\n");
    }
    system_prompt.push_str("\n");
    if has("search") && has("web_fetch") {
      system_prompt.push_str("        - If you need new information, use search to find results and then web_fetch to inspect the page content\n\n");
    } else if has("search") {
      system_prompt.push_str("        - If you need new information, use search to find results\n\n");
    } else if has("web_fetch") {
      system_prompt.push_str("        - If you need the content of a known url, use web_fetch\n\n");
    }
    system_prompt.push_str("        - Only call the tools listed above. If something would need a tool you do not have, say so plainly instead of announcing or pretending to use one.\n");
    if available_tools.iter().any(|t| crate::tools::todo::TOOL_NAMES.contains(&t.as_str())) {
      system_prompt.push_str("        - There is one TODO list and it persists across restarts. Call todo_get at the start of work that might already be tracked and continue it with todo_update and todo_set_status; todo_define replaces the whole list, so use it only for new work. Add subtasks with todo_update (op add, path of the parent task).\n");
    }
    system_prompt.push_str("        - Before calling a tool, say a brief phrase (3-6 words) in the same language as the rest of your reply, saying in your own words what you are about to do, as normal reply text without quotation marks, not inside the tool call itself. Never write out a tool's result yourself: call the tool and let its result speak.\n");
    system_prompt.push_str("        - If a tool call fails or its result doesn't actually help, briefly say so (in the same language) before trying a different approach, instead of silently retrying.\n");
    system_prompt.push_str(&format!("        Current date: {}\n", current_date));
    system_prompt.push_str(&format!("        Current working directory: {}\n", cwd));
    system_prompt.push_str(&format!("        Respond in language: {}\n", language));
  }

  system_prompt
}


fn handle_reply(
  state: &AppState,
  settings: &crate::config::AgentSettings,
  conversation_history: &ConversationHistory,
  tx_ui: &Sender<String>,
  tts_tx: &Sender<(String, u64, String)>,
  tts_done_rx: &Receiver<u64>,
  rt: &tokio::runtime::Runtime,
  interrupt_counter: &Arc<AtomicU64>,
  user_msg: String,
) -> Option<String> {
  let my_interrupt = interrupt_counter.load(Ordering::SeqCst);

  // Agents with tools on a provider that can take them: the tool loop does
  // the whole turn, with the same flags, playback drain and save as below.
  let tools = usable_tools(settings);
  if !tools.is_empty() {
    let reply = react_loop(
      state,
      settings,
      conversation_history,
      tx_ui,
      tts_tx,
      tts_done_rx,
      rt,
      interrupt_counter,
      user_msg,
      &tools,
    );
    crate::memory::flush_ui_notices();
    return reply;
  }

  // Build messages for LLM. Long-term memory recall goes into the system
  // prompt in conversation mode only, never inside a debate.
  let system_prompt = settings.system_prompt.clone();
  let system_prompt = if state.debate_enabled.load(Ordering::SeqCst) || !settings.memory_remember {
    system_prompt
  } else {
    crate::memory::augment_system_prompt(
      system_prompt,
      &user_msg,
      &settings.name,
      &settings.language,
      settings.memory_recall_max,
    )
  };
  let messages =
    create_full_context_messages(system_prompt, user_msg.clone(), conversation_history);

  // Spinner for the request + streaming window - debate mode otherwise shows
  // no "busy" indicator at all here. Cleared once streaming ends (below),
  // not held through playback: the bottom bar already shows the play icon
  // for that, checked ahead of the spinner.
  state.ui.thinking.store(true, Ordering::Relaxed);
  // Covers the whole turn - LLM streaming, TTS synthesis and playback - so
  // the mic's barge-in check (record.rs) can interrupt at any point in it.
  // Cleared on every path out of this function, below.
  state.reply_in_flight.store(true, Ordering::Relaxed);
  // Speaker for incremental buffering
  let speaker_arc = Arc::new(Mutex::new(PhraseSpeaker::new()));
  let reply_accum = Arc::new(Mutex::new(String::new()));
  // Pre-add assistant placeholder to history for label display
  let turn_idx = {
    let mut hist = conversation_history.lock().unwrap();
    hist.push(ChatMessage {
      role: "assistant".to_string(),
      content: "".to_string(),
      agent_name: Some(settings.name.clone()),
      ..Default::default()
    });
    hist.len() - 1
  };
  crate::html_export::open_turn(turn_idx, &settings.name);
  let originals = apply_agent_settings(state, settings);
  let assistant_name = settings.name.clone();
  let assistant_name_for_closure = assistant_name.clone();
  let interrupt_counter_clone = interrupt_counter.clone();
  let my_interrupt_clone = my_interrupt;

  // render assistant label
  let label = format!("\x1b[48;5;22;37m{}\x1b[0m", assistant_name);
  let _ = tx_ui.send("line|".to_string());
  let _ = tx_ui.send(format!("line|{}", label));

  let mut on_piece = {
    let speaker_arc = speaker_arc.clone();
    let reply_accum = reply_accum.clone();
    let tts_tx = tts_tx.clone();
    let tx_ui = tx_ui.clone();
    let voice = settings.voice.clone();
    let conversation_history = conversation_history.clone();
    move |piece: &str| {
      if piece.is_empty() {
        return;
      }
      // Keep the partial reply in history while streaming, so the history can be
      // rendered in real‑time
      push_or_update_last_assistant(&conversation_history, piece, &assistant_name);
      // Accumulate reply
      if let Ok(mut acc) = reply_accum.lock() {
        acc.push_str(piece);
      }
      // Buffer via speaker and get the phrases completed by this piece
      let phrases = {
        let mut speaker = speaker_arc.lock().unwrap();
        speaker.push_text(piece)
      };
      for phrase in &phrases {
        let _ = tx_ui.send(format!("stream|{}", phrase.text));
        let _ = tx_ui.send("line|".to_string());
        // TTS (source code inside ``` is never spoken)
        let cleaned = phrase.tts.clone();
        if !cleaned.trim().is_empty() {
          let _ = tts_tx.send((cleaned, my_interrupt, voice.clone()));
          // Deliberately unbounded: `wait_for_playback` (further down this
          // turn) trusts that every phrase has already been fully
          // synthesized and handed to the playback queue by the time it
          // starts polling for "done". A timeout here lets `on_piece` move
          // on to the next phrase while this one is still stuck (e.g.
          // behind a slow engine load), which desyncs that assumption -
          // `wait_for_playback` then sees a stray gap in the queue, decides
          // the turn is over, and the next turn's `stop_play_tx` clears the
          // queue out from under audio that was still in flight, cutting it
          // off. Slow-but-not-hung engine loads are handled at the source
          // instead (the per-engine mutex in src/tts/*.rs is held for the
          // whole build), so this can just wait.
          let _ = tts_done_rx.recv();
        }
      }
      if interrupt_counter_clone.load(Ordering::SeqCst) != my_interrupt_clone {
        if let Some(rem) = speaker_arc.lock().unwrap().flush() {
          // Prevents the partially‑generated text from being lost when the user interrupts
          push_or_update_last_assistant(&conversation_history, &rem.text, &assistant_name);
        }
      }
    }
  };

  let stream_result = rt.block_on(crate::llm::stream_response_into(
    &messages,
    &crate::llm::LlmTarget::from_settings(settings),
    interrupt_counter.clone(),
    my_interrupt,
    &mut on_piece,
  ));
  state.ui.thinking.store(false, Ordering::Relaxed);
  if let Err(e) = stream_result {
    crate::log::log("error", &format!("Streaming error: {}", e));
    // Drop the assistant placeholder if the request failed before any content
    // was streamed — some backends reject empty-content messages, which would
    // otherwise break every subsequent turn until the user manually undoes.
    {
      let mut h = conversation_history.lock().unwrap();
      if let Some(last) = h.last() {
        if last.role == "assistant" && last.content.is_empty() {
          h.pop();
        }
      }
    }
    restore_agent_settings(state, originals);
    crate::html_export::close_turn();
    // Persist conversation on interruption
    perform_save(&conversation_history, settings);
    state.reply_in_flight.store(false, Ordering::Relaxed);
    crate::memory::flush_ui_notices();
    return None;
  }

  // Flush remaining phrase
  let last_phrase = speaker_arc.lock().unwrap().flush();
  if let Some(last_phrase) = last_phrase {
    if !last_phrase.tts.trim().is_empty() {
      let _ = tts_tx.send((last_phrase.tts.clone(), my_interrupt, settings.voice.clone()));
      // wait for it like every other phrase does: an unconsumed "done" would be
      // handed to the first phrase of the next turn, putting the reply one
      // phrase ahead of its own audio for the rest of the debate
      let _ = tts_done_rx.recv_timeout(Duration::from_secs(60));
    }
    let _ = tx_ui.send(format!("stream|{}", last_phrase.text));
    let _ = tx_ui.send("line|".to_string());
    // Add the final, un‑puncuated fragment to the history
    // (handles replies that end without a punctuation mark or newline)
    push_or_update_last_assistant(
      &conversation_history,
      &last_phrase.text,
      &assistant_name_for_closure,
    );
  }

  // Final reply string
  let reply = {
    let mut acc = reply_accum.lock().unwrap();
    let cloned = acc.clone();
    acc.clear();
    cloned
  };
  // If interrupted, flush any remaining buffered text to history
  if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
    if let Some(rem) = speaker_arc.lock().unwrap().flush() {
      // Flushes any remaining buffered text if the user interrupted
      // after streaming but before the conversation was saved
      // (covers the edge‑case where the user hits Esc right after the stream ends
      // but before the conversation file is written )
      push_or_update_last_assistant(&conversation_history, &rem.text, &assistant_name_for_closure);
    }
  }

  // Persist conversation after streaming
  perform_save(&conversation_history, settings);

  // Restore settings and wait playback
  restore_agent_settings(state, originals);
  wait_for_playback(state, &interrupt_counter, my_interrupt);
  // The turn's wav is deliberately left open: `wait_for_playback` returns as
  // soon as the speakers fall quiet, which can happen between two phrases of
  // the same reply. The next turn opening closes it, and so does exiting, so
  // audio that arrives late still lands in the turn it belongs to.
  perform_save(&conversation_history, settings);
  state.reply_in_flight.store(false, Ordering::Relaxed);
  // Memory notices held back while the reply was in flight can show now.
  crate::memory::flush_ui_notices();
  Some(reply)
}

/// A user message was just added to the history: extract its facts in the
/// background, alongside the reply (the extractor only reads the user's
/// words, so nothing from the reply is needed).
fn remember_user_turn(
  settings: &crate::config::AgentSettings,
  conversation_history: &ConversationHistory,
  interrupt_counter: &Arc<AtomicU64>,
) {
  let my_interrupt = interrupt_counter.load(Ordering::SeqCst);
  crate::memory::extraction::spawn(settings, conversation_history, interrupt_counter, my_interrupt);
}

/// A tool call requested by the model, normalized to a single shape regardless of how
/// the provider reported it.
pub(crate) struct ToolCallSpec {
  pub(crate) id: String,
  pub(crate) name: String,
  /// Parsed argument object (never a JSON string).
  pub(crate) arguments: serde_json::Value,
}

impl ToolCallSpec {
  /// OpenAI-shaped tool call as stored on the assistant turn that requested it.
  fn to_json(&self) -> serde_json::Value {
    serde_json::json!({
      "id": self.id,
      "type": "function",
      "function": {
        "name": self.name,
        "arguments": self.arguments
      }
    })
  }
}

/// Normalize a raw tool call. OpenAI-style servers send `arguments` as a JSON string and
/// always provide an `id`; Ollama's native API sends an object and no id, so a stable id
/// is synthesized to pair the result message with the call.
/// A tool call's arguments as one readable line for the conversation view:
/// `key: value` pairs, strings unquoted, long values cut short, and lists or
/// objects summed up by size instead of dumped. The full JSON still goes to
/// the log (and to the tool), this is only what the user sees.
pub(crate) fn tool_call_summary(args: &serde_json::Value) -> String {
  const MAX_VALUE_CHARS: usize = 60;
  fn short(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > MAX_VALUE_CHARS {
      let cut: String = s.chars().take(MAX_VALUE_CHARS - 1).collect();
      format!("{}…", cut.trim_end())
    } else {
      s
    }
  }
  fn value(v: &serde_json::Value) -> String {
    match v {
      serde_json::Value::String(s) => short(s),
      serde_json::Value::Array(items) => match items.len() {
        0 => "[]".to_string(),
        1 => "[1 item]".to_string(),
        n => format!("[{} items]", n),
      },
      serde_json::Value::Object(map) => match map.len() {
        0 => "{}".to_string(),
        1 => "{1 field}".to_string(),
        n => format!("{{{} fields}}", n),
      },
      other => short(&other.to_string()),
    }
  }
  match args {
    serde_json::Value::Object(map) if !map.is_empty() => map
      .iter()
      .map(|(k, v)| format!("{}: {}", k, value(v)))
      .collect::<Vec<_>>()
      .join("  "),
    serde_json::Value::Object(_) | serde_json::Value::Null => String::new(),
    other => value(other),
  }
}

/// Byte offset where a tool call written into the reply text begins: the
/// first `{` (or `[` opening a list of them) followed by a `"name"` key. A
/// small local model (llama3.2 through Ollama's /v1 endpoint, say) writes
/// its template's bare `{"name": ..., "parameters": ...}` as content, often
/// after a sentence of prose and sometimes on the same line, and the server
/// passes it through unparsed. Text before that point is prose.
pub(crate) fn text_tool_call_start(text: &str) -> Option<usize> {
  let bytes = text.as_bytes();
  (0..bytes.len())
    .filter(|&i| bytes[i] == b'{' || bytes[i] == b'[')
    .find(|&i| {
      let compact: String = text[i..].chars().filter(|c| !c.is_whitespace()).take(10).collect();
      compact.starts_with("{\"name\":") || compact.starts_with("[{\"name\":")
    })
}

/// Whether `tail`, a reply's text from some `{` or `[` on, could still turn
/// into a tool call once more of it has streamed in (`{"na` is one such
/// start). Such a tail is kept from the speaker until the question settles.
fn may_begin_text_tool_call(tail: &str) -> bool {
  let compact: String = tail.chars().filter(|c| !c.is_whitespace()).collect();
  compact.is_empty() || "{\"name\":".starts_with(&compact) || "[{\"name\":".starts_with(&compact)
}

/// How far `text` from `from` on can go to the speaker right now: up to the
/// last `{` or `[` that may still begin a tool call, else all of it. Offsets
/// are byte-based and only ever land on an ASCII bracket or the end.
pub(crate) fn speakable_end(text: &str, from: usize) -> usize {
  let bytes = text.as_bytes();
  match (from..bytes.len()).rev().find(|&i| bytes[i] == b'{' || bytes[i] == b'[') {
    Some(i) if may_begin_text_tool_call(&text[i..]) => i,
    _ => text.len(),
  }
}

/// Tool calls a model wrote into its reply text instead of the tool-call
/// channel, from `text` starting at `text_tool_call_start`: the first JSON
/// value there is one call object or an array of them, each naming one of
/// `available_tools`, with `arguments` or `parameters` as an object (or a
/// JSON string holding one). Returns the calls in the OpenAI shape
/// `normalize_tool_call` reads, plus whatever prose follows the JSON.
/// `None` when the JSON is broken or it is not a tool call at all.
pub(crate) fn tool_calls_from_text(
  text: &str,
  available_tools: &[String],
) -> Option<(Vec<serde_json::Value>, String)> {
  let text = text.trim_start();
  if !(text.starts_with('{') || text.starts_with('[')) {
    return None;
  }
  let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
  let value = stream.next()?.ok()?;
  let rest = text[stream.byte_offset()..].trim().to_string();
  let items: Vec<serde_json::Value> = match value {
    serde_json::Value::Array(items) => items,
    other => vec![other],
  };
  if items.is_empty() {
    return None;
  }
  let mut calls = Vec::with_capacity(items.len());
  for item in items {
    // either flat (`name` at the top) or already wrapped in `function`
    let func = item.get("function").unwrap_or(&item);
    let name = func.get("name").and_then(|n| n.as_str())?;
    if !available_tools.iter().any(|t| t == name) {
      return None;
    }
    let args = func
      .get("arguments")
      .or_else(|| func.get("parameters"))
      .cloned()
      .unwrap_or_else(|| serde_json::json!({}));
    let args = match args {
      serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(&s).ok()?,
      other => other,
    };
    if !args.is_object() {
      return None;
    }
    calls.push(serde_json::json!({
      "type": "function",
      "function": { "name": name, "arguments": args }
    }));
  }
  Some((calls, rest))
}

/// The tool a text-form call was aiming at when `tool_calls_from_text`
/// could not parse it: the text opens like JSON and names one of
/// `available_tools` under a `"name"` key, but the JSON is broken (a small
/// model dropping a `":`, say). Such a reply is a failed call to answer with
/// an error, not prose to read aloud.
fn text_tool_call_attempt(reply: &str, available_tools: &[String]) -> Option<String> {
  let text = reply.trim_start();
  if !(text.starts_with('{') || text.starts_with('[')) || !text.contains("\"name\"") {
    return None;
  }
  available_tools
    .iter()
    .find(|tool| text.contains(&format!("\"{}\"", tool)))
    .cloned()
}

pub(crate) fn normalize_tool_call(tc: &serde_json::Value, iteration: i32, index: usize) -> ToolCallSpec {
  let func = tc
    .get("function")
    .cloned()
    .unwrap_or(serde_json::Value::Null);
  let name = func
    .get("name")
    .and_then(|n| n.as_str())
    .unwrap_or("unknown")
    .to_string();
  let id = tc
    .get("id")
    .and_then(|v| v.as_str())
    .filter(|s| !s.is_empty())
    .map(str::to_string)
    .unwrap_or_else(|| format!("call_{}_{}", iteration, index));
  let args_value = func
    .get("arguments")
    .or_else(|| func.get("parameters"))
    .cloned()
    .unwrap_or(serde_json::Value::Null);
  let arguments = match args_value {
    serde_json::Value::String(s) => serde_json::from_str(&s).ok(),
    serde_json::Value::Object(o) => Some(serde_json::Value::Object(o)),
    _ => None,
  }
  .filter(|v| v.is_object())
  .unwrap_or_else(|| serde_json::json!({}));
  ToolCallSpec {
    id,
    name,
    arguments,
  }
}

/// Display (dimmed) and speak one of vtmate's own fillers. Unlike `speak_phrase`
/// it leaves the history alone: the filler is not the model's words, and a
/// model that finds "Okay, one moment." in its past turns starts saying it
/// itself, then imitating the tool output that followed it, instead of
/// calling the tool.
fn speak_filler(
  tx_ui: &Sender<String>,
  tts_tx: &Sender<(String, u64, String)>,
  tts_done_rx: &Receiver<u64>,
  text: &str,
  my_interrupt: u64,
  voice: &str,
) {
  let _ = tx_ui.send(format!("stream|\x1b[90m{}\x1b[0m", text));
  let _ = tx_ui.send("line|".to_string());
  let _ = tts_tx.send((text.to_string(), my_interrupt, voice.to_string()));
  let _ = tts_done_rx.recv();
}

/// Generic spoken announcement used right before executing tool calls when
/// the model produced no reply text of its own that iteration - see the
/// "announce before calling a tool" guideline in `augment_system_prompt`,
/// which this backs up rather than replaces: it only fires when the model
/// didn't already say something. Same language coverage and fallback as
/// `tool_failure_filler` below.
fn tool_call_announcement_filler(language: &str) -> &'static str {
  match language.trim_matches('"') {
    "ar" => "حسنًا، لحظة من فضلك.",
    "bg" => "Добре, един момент.",
    "bn" => "ঠিক আছে, একটু অপেক্ষা করুন।",
    "ca" => "D'acord, un moment.",
    "cs" => "Dobře, moment.",
    "da" => "Okay, et øjeblik.",
    "de" => "Okay, einen Moment.",
    "el" => "Εντάξει, μια στιγμή.",
    "en" => "Okay, one moment.",
    "es" => "Vale, un momento.",
    "et" => "Selge, üks hetk.",
    "fi" => "Selvä, hetki vain.",
    "fr" => "D'accord, un instant.",
    "gu" => "ઠીક છે, એક ક્ષણ.",
    "hi" => "ठीक है, एक पल.",
    "hr" => "Dobro, trenutak.",
    "hu" => "Rendben, egy pillanat.",
    "id" => "Baik, sebentar.",
    "it" => "Ok, un momento.",
    "ja" => "はい、少々お待ちください。",
    "kn" => "ಸರಿ, ಒಂದು ಕ್ಷಣ.",
    "ko" => "네, 잠시만요.",
    "lt" => "Gerai, akimirką.",
    "lv" => "Labi, mirkli.",
    "mr" => "ठीक आहे, एक क्षण.",
    "nl" => "Oké, een moment.",
    "pa" => "ਠੀਕ ਹੈ, ਇੱਕ ਪਲ.",
    "pl" => "Dobrze, chwileczkę.",
    "pt" => "Ok, um momento.",
    "ro" => "Bine, un moment.",
    "ru" => "Хорошо, одну секунду.",
    "sk" => "Dobre, chvíľu.",
    "sl" => "V redu, trenutek.",
    "sv" => "Okej, ett ögonblick.",
    "sw" => "Sawa, dakika moja.",
    "ta" => "சரி, ஒரு கணம்.",
    "te" => "సరే, ఒక్క క్షణం.",
    "tr" => "Tamam, bir saniye.",
    "uk" => "Добре, хвилинку.",
    "vi" => "Được, chờ một chút.",
    "zh" => "好的，请稍等。",
    _ => "Okay, one moment.",
  }
}

/// Short, fixed filler spoken right when a tool call hard-fails (see the
/// `is_failure` branch above), so the user always hears *something*
/// immediately rather than possibly waiting through several silent retries
/// for the model to comment on it. Deterministic and not model-dependent, so
/// unlike the model's own remarks it can't draw on the reply's language -
/// picked from `settings.language` instead. Covers every language code any
/// TTS backend here supports (union of `KOKORO_VOICES_PER_LANGUAGE`,
/// `DEFAULT_OPENTTS_VOICES_PER_LANGUAGE`, `SUPERTONIC2_LANGS` and
/// supertonic3's `SUPPORTED_LANGS`); falls back to English for anything else.
fn tool_failure_filler(language: &str) -> &'static str {
  match language.trim_matches('"') {
    "ar" => "حسنًا، لم ينجح ذلك.",
    "bg" => "Хм, това не проработи.",
    "bn" => "উফ, এটা কাজ করেনি।",
    "ca" => "Vaja, això no ha funcionat.",
    "cs" => "Hmm, to nezafungovalo.",
    "da" => "Hmm, det virkede ikke.",
    "de" => "Hmm, das hat nicht geklappt.",
    "el" => "Χμ, αυτό δεν πέτυχε.",
    "en" => "Hmm, that didn't work.",
    "es" => "Vaya, eso no funcionó.",
    "et" => "Hmm, see ei õnnestunud.",
    "fi" => "Hmm, se ei toiminut.",
    "fr" => "Hmm, ça n'a pas marché.",
    "gu" => "અરે, એ કામ ન થયું.",
    "hi" => "अरे, वो काम नहीं हुआ.",
    "hr" => "Hmm, to nije uspjelo.",
    "hu" => "Hmm, ez nem sikerült.",
    "id" => "Hmm, itu tidak berhasil.",
    "it" => "Uhm, non ha funzionato.",
    "ja" => "うーん、うまくいかなかった。",
    "kn" => "ಅಯ್ಯೋ, ಅದು ಕೆಲಸ ಮಾಡಲಿಲ್ಲ.",
    "ko" => "음, 그게 안 됐어요.",
    "lt" => "Hmm, tai nepavyko.",
    "lv" => "Hmm, tas neizdevās.",
    "mr" => "अरे, ते झालं नाही.",
    "nl" => "Hmm, dat werkte niet.",
    "pa" => "ਓਹ, ਇਹ ਕੰਮ ਨਹੀਂ ਕੀਤਾ.",
    "pl" => "Hmm, to nie zadziałało.",
    "pt" => "Hmm, isso não funcionou.",
    "ro" => "Hmm, asta n-a mers.",
    "ru" => "Хм, не получилось.",
    "sk" => "Hmm, to nefungovalo.",
    "sl" => "Hmm, to ni delovalo.",
    "sv" => "Hmm, det fungerade inte.",
    "sw" => "Aa, hilo halikufanya kazi.",
    "ta" => "அய்யோ, அது வேலை செய்யவில்லை.",
    "te" => "అయ్యో, అది పని చేయలేదు.",
    "tr" => "Hmm, bu işe yaramadı.",
    "uk" => "Хм, це не спрацювало.",
    "vi" => "Ừm, cái đó không được.",
    "zh" => "嗯，没成功。",
    _ => "Hmm, that didn't work.",
  }
}

/// Display a completed phrase, hand it to TTS immediately and persist it in history.
fn speak_phrase(
  tx_ui: &Sender<String>,
  tts_tx: &Sender<(String, u64, String)>,
  tts_done_rx: &Receiver<u64>,
  conversation_history: &ConversationHistory,
  phrase: &SpokenPhrase,
  assistant_name: &str,
  my_interrupt: u64,
  voice: &str,
) {
  let _ = tx_ui.send(format!("stream|{}", phrase.text));
  let _ = tx_ui.send("line|".to_string());
  if !phrase.tts.is_empty() {
    let _ = tts_tx.send((phrase.tts.clone(), my_interrupt, voice.to_string()));
    let _ = tts_done_rx.recv();
  }
  push_or_update_last_assistant(conversation_history, &phrase.text, assistant_name);
}

/// Split text into phrases for TTS (used in debate mode)
fn split_into_phrases(text: &str) -> Vec<String> {
  let mut phrases = Vec::new();
  let mut buf = String::new();
  for c in text.chars() {
    buf.push(c);
    if c == '\n' || c == '.' {
      let trimmed = buf.trim();
      if !trimmed.is_empty() {
        phrases.push(trimmed.to_string());
      }
      buf.clear();
    }
  }
  if !buf.trim().is_empty() {
    phrases.push(buf.trim().to_string());
  }
  phrases
}

fn send_user_message_ui(tx_ui: &Sender<String>, text: &str, use_stream: bool) {
  let _ = tx_ui.send("line|\n".to_string());
  let _ = tx_ui.send(format!("line|{}", crate::ui::USER_LABEL));
  let msg = if use_stream {
    format!("stream|{}", text)
  } else {
    format!("line|{}", text)
  };
  let _ = tx_ui.send(msg);
  let _ = tx_ui.send("line|".to_string());
}

fn push_user_message(history: &ConversationHistory, text: &str) {
  history.lock().unwrap().push(ChatMessage {
    role: "user".to_string(),
    content: text.to_string(),
    agent_name: None,
    ..Default::default()
  });
}

/// Run whisper on one captured utterance.
fn transcribe_utterance(
  whisper: &crate::stt::Whisper,
  audio: &crate::audio::AudioChunk,
  language: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
  let mono_f32 = crate::audio::convert_to_mono(audio);
  whisper.transcribe(&mono_f32, audio.sample_rate, language)
}

/// Speech first, then a blank line, then the selected text (if any).
fn compose_user_text(transcript: String, attachment: Option<&str>) -> String {
  match attachment.map(str::trim) {
    Some(a) if !a.is_empty() => format!("{}\n\n{}", transcript, a),
    _ => transcript,
  }
}

pub fn wait_for_playback(
  state: &crate::state::AppState,
  interrupt_counter: &Arc<AtomicU64>,
  my_interrupt: u64,
) {
  let playback_active = state.playback.playback_active.clone();
  // Wait until playback starts if it hasn't already. The last phrase has been
  // synthesized and handed to the playback thread by now, so audio starts within
  // milliseconds. Give up after two seconds: a reply with nothing to speak
  // (e.g. only a ``` code block) never starts playback.
  let start_deadline = Instant::now() + Duration::from_millis(2000);
  while !playback_active.load(Ordering::SeqCst) {
    if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
      return;
    }
    if Instant::now() >= start_deadline {
      return;
    }
    thread::sleep(Duration::from_millis(10));
  }
  // Playback is active, wait until it stops
  while playback_active.load(Ordering::SeqCst) {
    if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
      return;
    }
    thread::sleep(Duration::from_millis(10));
  }
}

fn process_tts_phrases(
  reply: &str,
  tts_tx: &Sender<(String, u64, String)>,
  tts_done_rx: &Receiver<u64>,
  voice: String,
  interrupt_counter: &Arc<AtomicU64>,
  my_interrupt: u64,
) {
  let phrases = split_into_phrases(reply);
  let mut in_code = false;
  for phrase in phrases {
    if interrupt_counter.load(Ordering::SeqCst) != my_interrupt {
      break;
    }
    // source code inside ``` is never spoken
    let cleaned = crate::util::tts_text(&phrase, &mut in_code);
    if cleaned.trim().is_empty() {
      continue;
    }
    let _ = tts_tx.send((cleaned, my_interrupt, voice.clone()));
    let _ = tts_done_rx.recv();
  }
}

fn create_basic_messages(system_prompt: String, user_msg: String) -> Vec<ChatMessage> {
  vec![
    ChatMessage {
      role: "system".to_string(),
      content: system_prompt,
      agent_name: None,
      ..Default::default()
    },
    ChatMessage {
      role: "user".to_string(),
      content: user_msg,
      agent_name: None,
      ..Default::default()
    },
  ]
}

/// Build messages including full conversation history.
fn create_full_context_messages(
  system_prompt: String,
  user_msg: String,
  conversation_history: &ConversationHistory,
) -> Vec<ChatMessage> {
  let mut messages = Vec::new();
  // system message
  messages.push(ChatMessage {
    role: "system".to_string(),
    content: system_prompt,
    agent_name: None,
    ..Default::default()
  });
  // history messages
  let hist = conversation_history.lock().unwrap();
  for m in hist.iter() {
    messages.push(m.clone());
  }
  // user message, unless the caller already appended it to the history
  let already_last = hist
    .last()
    .map_or(false, |m| m.role == "user" && m.content == user_msg);
  if !already_last {
    messages.push(ChatMessage {
      role: "user".to_string(),
      content: user_msg,
      agent_name: None,
      ..Default::default()
    });
  }
  messages
}


fn apply_agent_settings(
  state: &crate::state::AppState,
  agent: &crate::config::AgentSettings,
) -> (
  String,
  String,
  String,
  String,
  String,
  String,
  String,
  bool,
  u32,
) {
  // Store original settings
  let original_voice = state.voice.lock().unwrap().clone();
  let original_tts = state.tts.lock().unwrap().clone();
  let original_language = state.language.lock().unwrap().clone();
  let original_baseurl = state.baseurl.lock().unwrap().clone();
  let original_provider = state.provider.lock().unwrap().clone();
  let original_model = state.model.lock().unwrap().clone();
  let original_system_prompt = state.system_prompt.lock().unwrap().clone();
  let original_ptt = state.ptt.load(std::sync::atomic::Ordering::Relaxed);
  let original_speed = state.speed.load(std::sync::atomic::Ordering::Relaxed);

  // Apply new agent settings
  *state.voice.lock().unwrap() = agent.voice.clone();
  *state.tts.lock().unwrap() = agent.tts.clone();
  *state.language.lock().unwrap() = agent.language.clone();
  *state.baseurl.lock().unwrap() = agent.baseurl.clone();
  *state.provider.lock().unwrap() = agent.provider.clone();
  *state.model.lock().unwrap() = agent.model.clone();
  *state.system_prompt.lock().unwrap() = agent.system_prompt.clone();
  state
    .ptt
    .store(agent.ptt, std::sync::atomic::Ordering::Relaxed);
  state.speed.store(
    (agent.voice_speed * 10.0) as u32,
    std::sync::atomic::Ordering::Relaxed,
  );

  (
    original_voice,
    original_tts,
    original_language,
    original_baseurl,
    original_provider,
    original_model,
    original_system_prompt,
    original_ptt,
    original_speed,
  )
}

fn restore_agent_settings(
  state: &crate::state::AppState,
  originals: (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    u32,
  ),
) {
  let (voice, tts, language, baseurl, provider, model, system_prompt, ptt, speed) = originals;
  *state.voice.lock().unwrap() = voice;
  *state.tts.lock().unwrap() = tts;
  *state.language.lock().unwrap() = language;
  *state.baseurl.lock().unwrap() = baseurl;
  *state.provider.lock().unwrap() = provider;
  *state.model.lock().unwrap() = model;
  *state.system_prompt.lock().unwrap() = system_prompt;
  state.ptt.store(ptt, std::sync::atomic::Ordering::Relaxed);
  state
    .speed
    .store(speed, std::sync::atomic::Ordering::Relaxed);
}

#[derive(Clone)]
pub struct SaveMetadata {
  pub start_date: String,
  pub agents: Vec<crate::config::AgentSettings>,
  pub is_debate: bool,
  pub system_prompt: String,
  pub voice: String,
}

pub fn save_conversation(
  history: &ConversationHistory,
  path: Option<&Path>,
  metadata: Option<&SaveMetadata>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let home = crate::util::get_user_home_path().ok_or("Unable to determine home directory")?;
  let conv_dir = home.join(".vtmate").join("conversations");

  if !conv_dir.exists() {
    fs::create_dir_all(&conv_dir)?;
  }

  let filepath = if let Some(p) = path {
    p.to_path_buf()
  } else {
    let now = Local::now();
    let date_str = now.format("%Y-%m-%d_%H-%M-%S").to_string();
    let uuid_str = &Uuid::new_v4().to_string()[..8];
    conv_dir.join(format!("{}_{}.txt", date_str, uuid_str))
  };

  let hist = history.lock().unwrap();
  let mut content = String::new();

  content.push_str(crate::ui::get_banner_plain());
  content.push_str("\n\n");

  for msg in hist.iter() {
    let label = if msg.role == "user" {
      "USER"
    } else if msg.role == "assistant" {
      if metadata.map_or(false, |m| m.is_debate) {
        msg.agent_name.as_deref().unwrap_or("ASSISTANT")
      } else {
        "ASSISTANT"
      }
    } else {
      &msg.role
    };
    content.push_str(&format!("{}:\n{}\n\n", label, msg.content));
  }

  if let Some(meta) = metadata {
    content.push_str("\n\n##########################################\n");
    content.push_str("\n");
    if meta.is_debate {
      content.push_str(" This was a conversation between:\n");
      if meta.agents.len() >= 2 {
        let a1 = &meta.agents[0];
        let a2 = &meta.agents[1];
        content.push_str(&format!(" user, '{}' and '{}'\n\n", a1.name, a2.name));
        content.push_str("~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~\n");
        content.push_str(&format!("  Agent name:          {}\n", a1.name));
        content.push_str(&format!("  Agent TTS:           {}\n", a1.tts));
        content.push_str(&format!("  Agent model:         {}\n", a1.model));
        content.push_str(&format!("  Agent voice:         {}\n", a1.voice));
        content.push_str(&format!("  Agent system prompt: {}\n", a1.system_prompt));
        content.push_str("~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~\n");
        content.push_str(&format!("  Agent name:          {}\n", a2.name));
        content.push_str(&format!("  Agent TTS:           {}\n", a2.tts));
        content.push_str(&format!("  Agent model:         {}\n", a2.model));
        content.push_str(&format!("  Agent voice:         {}\n", a2.voice));
        content.push_str(&format!("  Agent system prompt: {}\n", a2.system_prompt));
      }
    } else if let Some(agent) = meta.agents.first() {
      content.push_str(" This conversation was a conversation between a user and an ai agent\n\n");
      content.push_str("~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~\n");
      content.push_str(&format!("  Agent name:            {}\n", agent.name));
      content.push_str(&format!("  Agent TTS:             {}\n", agent.tts));
      content.push_str(&format!("  Agent model:           {}\n", agent.model));
      content.push_str(&format!("  Agent voice:           {}\n", meta.voice));
      content.push_str(&format!(
        "  Agent system prompt:   {}\n",
        meta.system_prompt
      ));
    }
    content.push_str("~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~\n\n");
    content.push_str(&format!("  - Date: {}\n", meta.start_date));
    content.push_str("  - Created with vtmate - www.github.com/DavidValin/vtmate\n\n");
    content.push_str("##########################################\n");
  }

  fs::write(filepath, content)?;
  Ok(())
}

#[cfg(test)]
mod phrase_speaker_tests {
  use super::*;

  #[test]
  fn a_list_markers_period_does_not_end_the_sentence() {
    assert!(!ends_sentence("1."));
    assert!(!ends_sentence("10."));
    assert!(!ends_sentence("Step 2."));
  }

  #[test]
  fn a_decimal_still_streaming_in_does_not_end_the_sentence() {
    assert!(!ends_sentence("The value is 3."));
  }

  #[test]
  fn a_real_sentence_period_still_ends_it() {
    assert!(ends_sentence("This is a sentence."));
    assert!(ends_sentence("."));
  }

  #[test]
  fn a_numbered_list_item_streams_as_one_phrase_not_split_at_its_marker() {
    let mut speaker = PhraseSpeaker::new();
    assert!(speaker.push_text("1").is_empty());
    assert!(speaker.push_text(".").is_empty());
    assert!(speaker.push_text(" first line here").is_empty());
    let phrases = speaker.push_text(".");
    assert_eq!(phrases.len(), 1, "sentence period flushes");
    assert_eq!(phrases[0].text, "1. first line here.");
  }

  #[test]
  fn text_after_a_newline_in_the_same_chunk_stays_buffered() {
    // Several tokens in one chunk, the way a server buffering for tool calls
    // delivers them: the "1" belongs to the next line, not to this one.
    let mut speaker = PhraseSpeaker::new();
    let phrases = speaker.push_text("Here is the plan:\n\n1");
    assert_eq!(phrases.len(), 1);
    assert_eq!(phrases[0].text, "Here is the plan:");
    assert!(speaker.push_text(". Hire an architect").is_empty());
    let phrases = speaker.push_text("\n2");
    assert_eq!(phrases.len(), 1);
    assert_eq!(phrases[0].text, "1. Hire an architect");
    assert!(speaker.push_text(". Get permits").is_empty());
    let last = speaker.flush().expect("remainder flushes at the end");
    assert_eq!(last.text, "2. Get permits");
  }

  #[test]
  fn several_lines_in_one_chunk_become_one_phrase_each() {
    let mut speaker = PhraseSpeaker::new();
    let phrases = speaker.push_text("- milk\n- eggs\n\n- bread\nDone.");
    let texts: Vec<&str> = phrases.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, vec!["- milk", "- eggs", "- bread", "Done."]);
    assert!(speaker.flush().is_none());
  }
}

#[cfg(test)]
mod tool_gate_tests {
  use super::*;

  #[test]
  fn tools_follow_provider_support() {
    let mut agent = crate::config::AgentSettings::default();
    agent.name = "t".into();
    agent.tools = vec!["bash_command".into(), "remember".into()];
    agent.provider = "ollama".into();
    assert_eq!(usable_tools(&agent), agent.tools);
    agent.provider = "openai-compatible-api".into();
    assert_eq!(usable_tools(&agent), agent.tools);
    agent.provider = "openai-api".into();
    assert_eq!(usable_tools(&agent), agent.tools);
    agent.provider = "claude-cli".into();
    assert_eq!(usable_tools(&agent), agent.tools);
    agent.provider = "anthropic".into();
    assert!(usable_tools(&agent).is_empty());
    agent.provider = "ollama".into();
    agent.tools.clear();
    assert!(usable_tools(&agent).is_empty());
  }

}

#[cfg(test)]
mod tool_call_summary_tests {
  use super::*;

  #[test]
  fn arguments_read_as_key_value_pairs_not_json() {
    let args = serde_json::json!({
      "title": "Building a House Plan",
      "description": "Initial top-level tasks",
      "tasks": [{"text": "a"}, {"text": "b"}, {"text": "c"}]
    });
    let out = tool_call_summary(&args);
    assert!(out.contains("title: Building a House Plan"), "{out}");
    assert!(out.contains("tasks: [3 items]"), "{out}");
    assert!(!out.contains('{') && !out.contains('"'), "{out}");
  }

  #[test]
  fn long_values_are_cut_and_empty_arguments_show_nothing() {
    let long = "x".repeat(200);
    let out = tool_call_summary(&serde_json::json!({ "query": long }));
    assert!(out.ends_with('…'), "{out}");
    assert!(out.chars().count() < 80, "{out}");
    assert_eq!(tool_call_summary(&serde_json::json!({})), "");
    assert_eq!(tool_call_summary(&serde_json::Value::Null), "");
  }
}

#[cfg(test)]
mod text_tool_call_tests {
  use super::*;

  fn tools() -> Vec<String> {
    crate::tools::todo::TOOL_NAMES.iter().map(|s| s.to_string()).collect()
  }

  #[test]
  fn a_bare_json_tool_call_in_the_reply_becomes_a_tool_call() {
    // llama3.2's own template shape, as Ollama's /v1 endpoint streams it back
    // unparsed: `parameters`, not `arguments`, and a value that is itself a
    // JSON string.
    let reply = r#"{"name":"todo_define","parameters":{"title":"Build a small plan to build a house","description":"Create a plan","tasks":"[\"Gather materials\", \"Research designs\"]"}}"#;
    let (calls, rest) = tool_calls_from_text(reply, &tools()).expect("one tool call");
    assert_eq!(calls.len(), 1);
    assert_eq!(rest, "");
    let spec = normalize_tool_call(&calls[0], 1, 0);
    assert_eq!(spec.name, "todo_define");
    assert_eq!(spec.arguments["title"], "Build a small plan to build a house");
    assert!(spec.arguments["tasks"].is_string());
  }

  #[test]
  fn arrays_and_openai_shaped_objects_are_accepted_too() {
    let reply = r#"[{"function":{"name":"todo_delete","arguments":"{}"}}, {"name":"todo_get","arguments":{"title":"x"}}]"#;
    let (calls, _) = tool_calls_from_text(reply, &tools()).expect("two tool calls");
    assert_eq!(calls.len(), 2);
    assert_eq!(normalize_tool_call(&calls[0], 1, 0).name, "todo_delete");
    assert_eq!(normalize_tool_call(&calls[1], 1, 1).arguments["title"], "x");
  }

  #[test]
  fn prose_unknown_tools_and_broken_json_stay_text() {
    assert!(tool_calls_from_text("Sure, here is the plan.", &tools()).is_none());
    assert!(tool_calls_from_text(r#"{"name":"search","parameters":{}}"#, &tools()).is_none());
    assert!(tool_calls_from_text(r#"{"name":"todo_delete","parameters":"#, &tools()).is_none());
    assert!(tool_calls_from_text(r#"{"title":"no name here"}"#, &tools()).is_none());
    assert!(tool_calls_from_text("[]", &tools()).is_none());
  }

  #[test]
  fn a_call_is_found_wherever_it_starts_in_the_reply() {
    assert_eq!(text_tool_call_start(r#"{"name": "todo_get", "parameters": {}}"#), Some(0));
    let after_prose = "Let me check that file\n{\"name\": \"todo_get\", \"parameters\": {}}";
    assert_eq!(text_tool_call_start(after_prose), Some(23));
    let same_line = "I'll add them. {\"name\": \"todo_update\", \"parameters\": {}}";
    assert_eq!(text_tool_call_start(same_line), Some(15));
    assert_eq!(text_tool_call_start("  [ {\"name\":\"x\"} ]"), Some(2));
    assert_eq!(text_tool_call_start("Okay, {let me} think"), None);
    assert_eq!(text_tool_call_start(r#"{"title": "not a call"}"#), None);
    assert_eq!(text_tool_call_start(""), None);
  }

  #[test]
  fn prose_is_released_up_to_a_bracket_that_may_still_start_a_call() {
    // nothing ambiguous: everything can be spoken
    assert_eq!(speakable_end("Sure, here it is.", 0), 17);
    // a trailing `{"na` may become `{"name":` - keep it back
    assert_eq!(speakable_end("Let me check {\"na", 0), 13);
    assert_eq!(speakable_end("Let me check {", 0), 13);
    // a bracket that cannot be a call any more is just text
    assert_eq!(speakable_end("Okay, {let me} think", 0), 20);
    // only text from `from` on is considered
    assert_eq!(speakable_end("{\"name\": 1} and more", 12), 20);
  }

  #[test]
  fn prose_after_the_call_comes_back_as_rest() {
    let text = "{\"name\": \"todo_get\", \"parameters\": {}}\nThat is the list.";
    let (calls, rest) = tool_calls_from_text(text, &tools()).expect("a call");
    assert_eq!(calls.len(), 1);
    assert_eq!(rest, "That is the list.");
  }
}

#[cfg(test)]
mod malformed_text_tool_call_tests {
  use super::*;

  #[test]
  fn broken_json_aimed_at_a_known_tool_is_an_attempt_not_prose() {
    let tools: Vec<String> = crate::tools::todo::TOOL_NAMES.iter().map(|s| s.to_string()).collect();
    // the `":` after "parameters" is missing - what a 3B model produced
    let broken = r#"{"name":"todo_define","parameters{"title":"Building a House","tasks":[]}}"#;
    assert!(tool_calls_from_text(broken, &tools).is_none());
    assert_eq!(text_tool_call_attempt(broken, &tools).as_deref(), Some("todo_define"));
    // valid JSON is not an "attempt", it is a call
    assert!(tool_calls_from_text(r#"{"name":"todo_delete","parameters":{}}"#, &tools).is_some());
    // prose, or JSON about something else, is neither
    assert!(text_tool_call_attempt("Here is the plan: {step one}", &tools).is_none());
    assert!(text_tool_call_attempt(r#"{"title":"todo_define is a tool"}"#, &tools).is_none());
    assert!(text_tool_call_attempt(r#"{"name":"search","parameters{"#, &tools).is_none());
  }
}
