<p align="center">
  <img src="https://raw.githubusercontent.com/DavidValin/vtmate/main/assets/vtmate-logo-box.png" width="128" height="128" alt="vtmate" />
</p>

<h1 align="center">vtmate</h1>

<p align="center">
  <strong>Local voice AI conversations in your terminal.</strong><br />
  Realistic voices. Extremely low latency. 41 languages.
</p>

<p align="center">
  <a href="https://github.com/DavidValin/vtmate/releases"><img src="https://img.shields.io/github/v/release/DavidValin/vtmate?style=flat&label=release&color=brightgreen" alt="Latest release" /></a>
  <a href="https://github.com/DavidValin/vtmate"><img src="https://img.shields.io/github/stars/DavidValin/vtmate?style=flat&logo=github&label=Star" alt="GitHub stars" /></a>
</p>

<p align="center">
  <a href="https://vtmate.eu/en"><strong>https://vtmate.eu/en</strong></a>
</p>

The final AI voice conversational system all running in your terminal! vtmate is a Powerful terminal-based voice ai toolkit with many realistic voices, extremely low latency, 41 languages supported. Allows you to voice conversate with local ai models (or cloud based), pipe data and save into files.

### Installation
```
curl -fsSL https://raw.githubusercontent.com/DavidValin/vtmate/main/installer.sh | sh
```

The program self-contains all TTS models and voices and necessary files to recognize speech and speak with voice with no external installations ensuring maximum portability.

* [🎥 Video demos](https://vtmate.eu/en/showcase)
* [⬇️  Download](https://github.com/DavidValin/vtmate/releases) (⭐ MacOS ⭐ Linux and ⭐ Windows supported)
* [📄 Documentation](https://vtmate.eu/en/docs)
* [🤠 Quicksheet (PDF)](https://raw.githubusercontent.com/DavidValin/vtmate/refs/heads/main/docs/en/quicksheet.pdf) (🖨️ print ready for easy access)

![vtmate screenshot](preview.png)

## Features

- 📌 Continuous Voice chat (LIVE conversation) with voice interruption
- 🚀 AI agents debates (2 agents talking to each other; use can also participate in between)
- 📌 Realtime agent swap
- 📌 Mid interrupt response via keyboard
- 📌 Mid interrupt response via voice
- 📌 Reset session (fresh history)
- 📌 "Undo" last response (remove last response from history)
- 📌 Recording Pause / Resume via keyboard in LIVE conversation mode
- 📌 Push to Talk mode (PTT)
- 📌 Save conversation as audio and text
- 📌 Read a text file with voice, phrase by phrase, with keyboard navigation and pause/resume
- 📌 Read text with voice from STDIN, phrase by phrase, with keyboard navigation and pause/resume
- 📌 Save audio speech of a text file or STDIN content
- 📌 Load separate settings file with different agents
- 📌 Integrated `whisper` speech recognition system (no external intallation required)
- 📌 Integrated `kokoro TTS`, `supertonic2 TTS` and `supertonic3 TTS` systems (no external intallation required)
- 📌 Interface with `OpenTTS` system (requires external docker service)
- 📌 Source code in the replies (text inside ``` blocks) is shown on screen but never spoken
- 📌 Use any gguf model from huggingface.com (using llama-server), any ollama model, or a hosted provider (OpenAI, Anthropic, Google, Groq, Mistral, OpenRouter, DeepSeek, xAI)
- 📌 Run in background mode and chat with llm via voice, ask about selection, read selected text or turn your speech into text pasted into screen
- 🧰 Tool calling: file, shell, web search and fetch tools, plus your own HTTP request tools from JSON files (see [Tools](#tools))
- 🧠 Long-term memory across conversations, recalled by meaning in ~100 languages, with a terminal browser and import/export (see [Memory](#memory))

* Background mode features can be used to assist your daily routine with ai powered voice responses while you use other apps, voice read your favourite books or articles, write emails via vo>

## Documentation

- [Configure agents](https://vtmate.eu/en/docs/configuration/agents)
- [How to use it](https://vtmate.eu/en/docs)
  - [Conversation mode](https://vtmate.eu/en/docs/how-to-use-it/conversation-mode)
  - [Debate mode](https://vtmate.eu/en/docs/how-to-use-it/debate-mode)
  - [Background mode (global shortcuts)](https://vtmate.eu/en/docs/how-to-use-it/background-mode)
  - [Read mode (file to speech)](https://vtmate.eu/en/docs/how-to-use-it/read-mode)
  - [PTT/LIVE modes](https://vtmate.eu/en/docs/how-to-use-it/ptt-live)
  - [Single run mode](https://vtmate.eu/en/docs/how-to-use-it/single-run-mode)
  - [CLI: STT / TTS](https://vtmate.eu/en/docs/how-to-use-it/cli-stt-tts)
- [Saving sessions](https://vtmate.eu/en/docs/saving-sessions)
- [Tools](#tools) (in this README)
- [Memory](#memory) (in this README)

## Tools

Available tools:

* `glob`: Search for files using glob patterns like **/*.js or src/**/*.ts
* `grep`: Fast content search across files in a directory using full regex syntax
* `read_file`: Reads specific line ranges from a file
* `apply_patch`: Applies a unified diff patch to a file
* `bash_command`: Executes a bash command on the host system
* `search`: Searches the web for a term (q) and return a list of results (title+url)
* `web_fetch`: Fetches a single web page using a url and returns a JSON containing its content and links
* `remember`: Retrieves memories relevant to a query (see [Memory](#memory))
* `store_memory` / `forget_memory`: Store or delete a memory on demand; both are also used automatically after each turn (see [Memory](#memory))

The three memory tools are not needed for memory to work (extraction and recall run on their own, see [Memory](#memory)), so the Tools field of the `Control+S` form does not offer them; write one into the `tools` line by hand if you want the model to look memories up, store or delete them explicitly while talking.

Tool calling works with the local servers (`ollama`, `llama-server`, `openai-compatible-api`), with the hosted providers that speak the OpenAI protocol (`openai-api`, `groq-api`, `mistral-api`, `deepseek-api`, `openrouter-api`, `xai-api`) and with every `*-cli` provider. A cli has no function-calling API, so vtmate describes the tools in the system prompt and the model writes a call as a `<tool_call>{"name": ..., "arguments": {...}}</tool_call>` block, which vtmate executes and feeds back; the block is never spoken. `anthropic-api` and `google-api` answer without tools for now (a warning is logged once per agent).

vtmate supports **dynamic HTTP request tools** — custom API call definitions loaded from JSON files. Each definition registers a new tool that the LLM can call.

Create a JSON file in `~/.vtmate/tools/http_requests/` with this structure:

```json
{
  "tool_definition": {
    "name": "get_weather",
    "description": "Get current weather for a city",
    "parameters": {
      "city": {
        "type": "string",
        "description": "City name"
      },
      "units": {
        "type": "string",
        "description": "Metric or imperial",
        "default": "metric"
      }
    }
  },
  "tool_http_handler": {
    "method": "GET",
    "url": "https://api.weather.com/v1/forecast?city=PICK_FROM['city']&units=PICK_FROM['units']",
    "headers": {
      "Authorization": "Bearer your_api_key"
    },
    "body": {}
  }
}
```

The `tool_definition` provides the JSON schema for the LLM tool call. The `tool_http_handler` translates the LLM's call into an actual HTTP request — values can reference call arguments with `PICK_FROM['key']` template syntax. Parameters with a `default` are optional; all others are required.

To enable tools for an agent, press `Control+S` while vtmate is running, open the agent and fill in its **Tools** field: the tools you have not picked yet are listed under the input with a one-line description each, typing narrows them down, `↑`/`↓` move along the list and `TAB` or `ENTER` add the highlighted one (with nothing highlighted they move to the next field, as everywhere else). The field is the same comma-separated list that ends up in the agents file, so you can also type or paste names straight in; an entry that names no known tool is flagged in red there and refused by Save. In `~/.vtmate/agents` it is the `tools` setting of the `[agent]`:

```ini
tools = web_fetch, bash_command, search, get_weather
```

Your own HTTP request tools (below) appear in the list by the name of their definition. `anthropic-api` and `google-api` cannot carry tool calls yet; the field says so for an agent on one of them.

## Memory

vtmate keeps a long-term memory across conversations. As soon as what you said is transcribed (conversation and debate turns alike), a silent background call asks the model to extract the facts worth keeping from your words alone, as `subject / predicate / object` units with an optional location and time, for example `David / lives in / Madrid`. Before each reply in conversation mode, the memories relevant to what you said are added to the system prompt, so the assistant can use them. Memory extraction needs a provider that can carry tool calls (see [Tools](#tools)).

Memories are stored under `~/.vtmate/memory/` as binary data (a sled database with exact indexes on subject, predicate, object and location) plus a vector index for recall by meaning. Recall uses the multilingual `intfloat/multilingual-e5-small` sentence-embedding model (bundled with vtmate, ~100 languages), so a fact stored in one wording is found from another. The same fact is never stored twice: a repeat refreshes its timestamp instead. The model can also delete memories you say are wrong or outdated (`forget_memory`).

Settings, in `~/.vtmate/settings`:

```ini
[memory]
scope = global        # global | agent, see below
precheck = true       # yes/no "is there a fact here?" question before extracting, see below

[predicates]
# predicate = inverse. The model may only use these predicates when it stores
# a memory; the inverse phrases the same fact from the object's side.
said = was said by
lives in = is home of
likes = is liked by
...
```

A fresh settings file comes with the full default list (events such as `said`, `wanted`, `planned`, and states such as `is`, `has`, `likes`, `lives in`, `works at`). Edit, add or remove lines freely; without the section the defaults apply.

**Languages.** `[predicates]` is the canonical, English table: the names in it are what the store writes, whatever language an agent speaks. A `[predicates-<lang>]` section gives another language's wording for those same predicates, one line per predicate, `canonical = name | inverse`:

```ini
[predicates-es]
lives in = vive en | es el hogar de
likes = le gusta | gusta a
said = dijo | fue dicho por
```

An agent whose `language` is `es` then stores facts with the Spanish names, sees them in its tool's list of allowed predicates, and gets its recalled memories worded in Spanish ("David vive en Madrid"), while the memory itself stays shared with every other agent because the stored predicate is the canonical one. A table can be partial: predicates it does not list keep their English wording. Spanish ships by default; add a table for any other language the same way. An agent whose language has no table uses the English names, with one warning in the log. The language code is the agent's `language` setting reduced to its base (`es-ES` counts as `es`).

**A separate model for memory.** Extraction is a harder job than chatting, and a small conversational model often compresses facts badly. Each agent can name a `memory_model` in its `[agent]` section (a file-only setting, the `Control+S` form does not show it): a model on the same provider that runs the memory extraction and the pre-check instead of the agent's own model. Leave it empty and the agent's `model` is used.

```ini
[agent]
name = main agent
provider = ollama
model = llama3.2:3b
memory_save = true
memory_remember = true
memory_model = llama3.1:8b
```

**Memory per agent.** Memory is opt-in, agent by agent, from its `Control+S` form or its `[agent]` section; the default agents come with it off. **Memory (save)** (`memory_save = true|false`) extracts the facts in what you say to that agent and stores them. **Memory (remember)** (`memory_remember = true|false`) adds the stored memories relevant to what you said to that agent's replies, and **Recall max** (`memory_recall_max = 3`, 0 to 10) is how many; the field only shows while remember is on. The two switches are written to the file on every save, like `ptt`; the count only when it differs from 3. Save without remember stores for later or for other agents; remember without save recalls what others (or an import) stored. An `enabled` or `recall_max` line left in `[memory]` from an older settings file is ignored, with a warning in the log.

**Editing the memory settings in the popup.** In the `Control+S` popup, press `m` on the agent list to open the memory settings: the two switches (scope, pre-check) change with `←`/`→`, and below them the predicate table lists every predicate with its inverse and, when the running agent speaks a language that has a `[predicates-<lang>]` table, its wording in that language. `n` adds a predicate, `e` edits the selected one (its canonical name, inverse, and the translations), `d` deletes it, `Ctrl+S` or the Save button writes the sections to `~/.vtmate/settings` and applies them to the running memory at once; `Esc` goes back, asking first if there are unsaved changes.

**Pre-check.** Small models are poor at holding back: given tools, they turn "do you know the Canary Islands?" into a memory. With `precheck = true` (the default) vtmate first asks the model a one-word question with no tools, whether the message states a fact worth remembering, and only runs the extraction on a yes. That is one extra short call per message; set `precheck = false` to skip it with a model that already shows restraint. Independently of this, a stored fact must still have a subject and object that look like a person, thing or value: questions, requests and whole sentences are refused.

**Scope.** There is one memory store for all your agents, and every memory is tagged with the agent whose turn stored it. `scope` decides what an agent gets to see:

* `global` (default): every agent recalls every memory. Right when the memories are facts about you that should follow you from the planner to the explainer.
* `agent`: an agent recalls only the memories stored during its own turns, the same fact stored by two agents is kept once per agent, and `forget_memory` only removes the current agent's copy. Right for role-play or debate agents whose "facts" belong to their persona.

Switching between the two loses nothing, since the tag is always stored: memories from before the switch simply become visible or hidden according to the new rule.

**Browse and edit from the terminal.** Press `m` during a conversation to open the memory browser over the conversation: one memory per row with its date, the agent that stored it, and subject, predicate, object and location each in its own colour, newest at the bottom. `↑`/`↓` (and `PgUp`/`PgDn`, `Home`/`End`) move, `Tab` or `←`/`→` cycle the agent filter (all agents, then one at a time), `e` or `Enter` opens the selected memory in a small form where subject, object, location, agent and date are typed and the predicate is picked with `←`/`→` from the allowed list, `n` opens the same form empty to write a memory by hand (tagged with the running agent and dated now unless you change them; the date is local time as `2026-12-15 18:00`, or just the day), `d` deletes the selected memory after a `y`/`n` confirmation, `r` reloads, `Esc` closes. Edits and deletions made here apply immediately and are not part of Undo. The microphone is gated while the popup is open, so what you type is not heard as speech. (Ctrl+M is the same key as Enter in a terminal, which is why the plain `m` is used, like `u` for undo.)

Inspect the memory from the command line:

```
vtmate --get-memories                          # every memory, oldest first
vtmate --get-memories-by-subject "David"       # exact lookups, case-insensitive
vtmate --get-memories-by-predicate "lives in"  # also by inverse: "is home of"
vtmate --get-memories-by-object "Madrid"
vtmate --get-memories-by-location "Spain"
vtmate --get-memories-by-agent "main agent"    # stored during that agent's turns
vtmate --query-memory "where does David live"  # nearest memories, with their distance
```

Each printed memory reads `[main agent] David lives in Madrid (in Spain, 2026-12-15 10:42)`, prefixed with the agent that stored it and coloured by part on a terminal (plain when piped). Undo (the same key that reverts the last message) also reverts the memories that message produced.

Export and import memories, for backups, moving between machines or seeding facts by hand:

```
vtmate --export-memories memories.jsonl        # every memory, one JSON object per line (- for stdout)
vtmate --import-memories memories.jsonl        # load them back (- for stdin)
vtmate --import-memories facts.txt -a "main agent"
```

An export line looks like `{"subject":"David","predicate":"lives in","inverse":"is home of","object":"Madrid","location":"Spain","timestamp":1765795320,"agent":"main agent"}`; only `subject`, `predicate` and `object` are required when you write JSON yourself. For hand-written files the shorthand is one fact per line, `subject | predicate | object | location`, with the location optional; blank lines and lines starting with `#` are ignored:

```
David | lives in | Madrid | Spain
David | likes | coffee
Ana | works at | the hospital
```

Imported facts go through the same path as the model's: the predicate must be one of the configured ones (an unknown one is mapped to the closest, and the summary says so), each fact is embedded for recall, and a fact already stored is refreshed rather than duplicated, so importing the same file twice is harmless. Lines that name no agent are tagged with the agent given with `-a`, or left untagged. The exit code is 2 when any line was skipped, with the line numbers and reasons printed.

Importing works while vtmate is running, daemon or not, with no restart: the store can only be open in one process at a time, so a running vtmate owns it and `--import-memories` hands the file to that process, which embeds and stores the facts itself (its model is already loaded, so this is the fast case) and sends the summary back. The memories are usable in the very next turn, and the session shows an `Imported N memories` line. With no vtmate running, the import opens the store directly. The other memory commands (`--get-memories…`, `--query-memory`, `--export-memories`) open the store themselves, so they ask you to close vtmate first; while it runs, browse with the `m` key instead. To make this possible a plain terminal session (conversation, quiet or debate mode) listens on the same local socket as the daemon while it runs, only for memory imports: it takes no attach, `vtmate` typed meanwhile starts a second session without memory, and `vtmate --daemon` asks you to close the session first.

Environment overrides: `VTMATE_MEMORY_DIRECTORY` (the store) and `VTMATE_MEMORY_EMBEDDING_DIRECTORY` (the embedding model files).


## LLM integration

Local servers (no api key needed):

- ✅ ollama (default, version 0.13 or newer)
- ✅ llama-server
- ✅ any OpenAI-compatible server such as LM Studio or vLLM (`provider = openai-compatible`)

Hosted providers (api key needed, set `api_key` in the agent or the provider's environment variable):

- ✅ openai, anthropic, google, groq, mistral, openrouter, deepseek, xai

You can run the models locally (by default) or remotely by configuring the base url of each agent.
Thinking / reasoning is disabled on local servers so replies start speaking right away.
Tool calling (see [Tools](#tools)) works with the local servers, the hosted providers that speak the OpenAI protocol and every `*-cli` provider.

## TTS engine support

- ✅ Kokoro (integrated)
- ✅ Supertonic 2 (integrated)
- ✅ Supertonic 3 (integrated)
- ✅ OpenTTS (requires external docker service)

## Acceleration support

Do you have GPU? (nvidia? an apple computer?) Great! then vtmate speed is at lighting speed =)

* To be able to use acceleration, pick the built version for your hardware from [Releases list](https://github.com/DavidValin/vtmate/releases)
* For CUDA install the CUDA Toolkit (12.x or 13.x) and cuDNN 9 (on Windows, put cuDNN's `bin\<cuda major>.x` directory on PATH, or copy its DLLs next to the other vtmate libraries). `installer.sh` checks both are reachable and falls back to the Vulkan/CPU build otherwise. For Vulkan install VULKAN SDK

```
macOS:            ✅ CPU    ✅ Metal
Linux (amd64):    ✅ CPU    ✅ CUDA     ✅ Vulkan
Linux (arm64):    ✅ CPU    ❌ CUDA     ✅ Vulkan
Windows (x86_64)  ✅ CPU    ✅ CUDA     ✅ Vulkan
```

## Build vtmate from source code

**Full configurable builds (OS, arch and GPU acceleration)**

see:
```
build_linux.sh
build_macos.sh
build_windows.ps1
```

Have fun o:)
