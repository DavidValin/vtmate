# Memory System

Long-term memory for the assistant: facts extracted from conversations, stored
as *knowledge units* and recalled by meaning.

## 1. Data model

- **KnowledgeUnit**: `subject`, `predicate` (name + inverse), `object`,
  optional `location`, `timestamp`, and `agent`, the name of the agent whose
  turn stored it (empty for the CLI). Units written before the field existed
  decode with an empty agent (`decode_unit`).
- Each unit has a **sentence embedding** of
  `"<subject> <predicate> <object>[ in <location>]"`, produced by
  `intfloat/multilingual-e5-small` (int8 ONNX, 384 dimensions, ~100
  languages) running on the `ort` runtime vtmate already links
  (`src/embedding.rs`). Vectors are mean-pooled and L2-normalised; e5's
  `"passage: "` prefix is used for stored units, `"query: "` for lookups.

## 2. Storage (`~/.vtmate/memory/`, all binary)

| Path | Content |
|---|---|
| `store/` | sled database (one process at a time: sled takes an exclusive lock) |
| `store` tree `units` | id (u64 big-endian) → bincode(KnowledgeUnit) |
| `store` tree `embeddings` | id → f32 little-endian bytes |
| `store` trees `idx_subject`, `idx_predicate`, `idx_object`, `idx_location`, `idx_agent` | `lower(value) 0x00 id` → empty. Exact, case-insensitive lookups are a prefix scan |
| `store` tree `meta` | `next_id`, `dim` |
| `index.hnsw.graph`, `index.hnsw.data` | HNSW graph over the embeddings (hnsw_rs dump, cosine distance) |
| `embedding-model/` | `model.onnx` + `tokenizer.json`, extracted from the binary at startup (`assets.rs`); override with `VTMATE_MEMORY_EMBEDDING_DIRECTORY` |

The store is opened once per process (`memory::with_memory`). A store appends
a handful of keys and flushes; nothing is rewritten.

## 3. HNSW graph

At open, the dump is reloaded when its point count matches the `units` tree,
otherwise the graph is rebuilt from the `embeddings` tree and dumped again.
hnsw_rs does not guarantee that a reloaded graph accepts inserts, so the first
store of a process rebuilds the graph once (milliseconds for thousands of
units), then inserts go straight into the in-memory graph and the dump is
rewritten after each store.

## 4. Retrieval

- **Semantic**: `Memory::search(embedding, k)` returns the nearest units with
  cosine distances. `Memory::recall(embedding, max)` keeps those under
  `RECALL_MAX_DISTANCE` (0.25) and within `RECALL_RELATIVE_MARGIN` (0.08) of
  the best hit, so unrelated memories are never surfaced.
- **Exact**: `get_by_subject / predicate / object / location`, case-insensitive,
  via the inverted indexes.

## 5. LLM integration

Store (`src/memory/extraction.rs`): as soon as a user message is added to the history (spoken, typed, or a debate subject) a background LLM call gets
a transcript of the user's messages among the last 6 history entries (the
assistant's replies are left out, so nothing the assistant said can become a
fact; each message cut at 1500 characters) with the `store_memory` and
`forget_memory` tools. It is told to extract facts from the last message only,
to use the earlier ones to resolve references, to
write subject and object in the agent's `language`. Each `store_memory` call
becomes a unit through `memory::remember_unit` (embed, then store), after
`memory::reject_non_fact` has turned away subjects or objects that are
questions, requests or whole sentences ("do you know" / "canary islands"),
which small models produce when a message holds no fact. The call is
skipped when the model is not known to accept tools
(`llm::model_supports_tools`), and it is cancelled, like the spoken reply, when
the user speaks again.

Recall: before each reply in conversation mode (spoken or typed, never inside a
debate), `memory::augment_system_prompt` appends up to `recall_max` relevant
memories to the system prompt as a "What you remember from earlier
conversations" list, one plain-text line per unit
(`David said hello (in Madrid, 2026-09-17 11:50)`). The `remember` tool gives
the model the same recall on demand (up to 5).

Pre-check (`[memory] precheck`, default on): before the tool call, the same
transcript goes to the model once more with no tools and the question "does
the LAST message state a fact worth remembering?"; only a reply starting with
yes (`answer_is_yes`: the first yes/no word anywhere in the reply, a few
languages, markdown and `<think>` blocks ignored) leads to extraction. A
failed pre-check skips the message. The pre-check verdict, the extraction
start and a per-message summary (calls made, applied, refused with reasons)
are debug log lines, visible with `-v`.

Modes: extraction starts when the user message is recorded, in conversation
and debate mode alike, and runs alongside the reply; its "Memory saved" notice
is held back while a reply is in flight and shown when the turn ends. Quiet
mode does not extract (the process exits right after the reply). Recall is
conversation-only.

Tool calling for replies (`react_loop`) runs whenever the agent lists `tools`
and `llm::supports_tool_calling(provider)` holds, in every mode:

- local servers (ollama, llama-server, openai-compatible-api) and the
  OpenAI-protocol hosted providers (openai, groq, mistral, deepseek,
  openrouter, xai) over HTTP, with `tools` schemas and a bearer api key
  (`llm::tool_endpoints` picks the endpoint);
- every cli provider through the text protocol in `llm_cli`: the tools are
  described in the system prompt, the model writes
  `<tool_call>{"name": .., "arguments": {..}}</tool_call>`, which
  `ToolCallTextFilter` strips from the spoken text and turns into an
  OpenAI-shaped call; earlier calls and results are rendered back into the
  transcript.

anthropic-api and google-api answer without tools and log one warning per
agent at the first turn.

Environment overrides: `VTMATE_MEMORY_DIRECTORY` (the store directory) and
`VTMATE_MEMORY_EMBEDDING_DIRECTORY` (the model files). The memory tools are
tested inside the crate (`src/tools/memory_tools_tests.rs`) against a
temporary store and a fake embedder, because unlike the other tools they
depend on the rest of the crate.

## 6. CLI

```
--get-memories                       every unit, oldest first
--get-memories-by-subject <S>        exact lookups (case-insensitive)
--get-memories-by-predicate <P>
--get-memories-by-object <O>
--get-memories-by-location <L>
--get-memories-by-agent <A>          stored during that agent's turns
--query-memory <TEXT>                nearest units with their cosine distance
--export-memories <FILE>             every unit as JSON lines (`-`: stdout)
--import-memories <FILE>             JSON lines or `subject | predicate | object | location`
                                     per line (`-`: stdin); -a tags untagged lines
```

`--query-memory` prints the 20 nearest units regardless of the recall
threshold, to help tune `RECALL_MAX_DISTANCE`.

## 7. Settings

Two sections of `~/.vtmate/settings` (defaults written into a fresh file by
`config::ensure_settings_file`, same text as the repo's `settings` template):

```
[memory]
enabled = true        # store after each reply, recall before the next one
recall_max = 3        # memories injected into the system prompt per turn
scope = global        # global | agent
precheck = true       # yes/no fact question before extracting

[predicates]
said = was said by    # predicate = inverse, one per line
lives in = is home of
...
```

`[predicates]` is the closed list the LLM may store with: the `store_memory`
tool's enum is generated from it, an unknown predicate is rejected with the
allowed list, and the inverse is filled in from the same table and indexed, so
`--get-memories-by-predicate "was said by"` finds what `said` stored. Without
the section, `memory::DEFAULT_PREDICATES` applies (events plus states such as
`is`, `has`, `likes`, `lives in`, `works at`). An empty or duplicated entry is
a settings error at startup.

## 8. Duplicates and forgetting

`Memory::store` first looks for a unit with the same subject, predicate and
object (exact, case-insensitive, through the indexes). When one exists it is
refreshed, not duplicated: its timestamp becomes the new one and its location
is replaced when the new unit brings one (`Stored::Refreshed`); the original
spelling and embedding stay. A unit with the same subject and predicate whose
embedding is all but identical (`NEAR_DUPLICATE_DISTANCE`, 0.02) or whose object
shares most of its words (`NEAR_DUPLICATE_OVERLAP`, Jaccard 0.5) is treated the
same way: the same fact in other words ("a trip to the Canary Islands" /
"plan a trip to the Canary Islands"), the first wording kept. Otherwise a new
unit is written (`Stored::New`). Placeholder values a model writes instead of
leaving a field out ("none", "unknown", "n/a") count as missing in the tool.

`forget_memory` is a tool the LLM gets alongside `store_memory` in the
extraction call, and that users can list in `tools`. It deletes the units about
a subject, optionally narrowed by predicate and object (`memory::forget_units`
→ `Memory::find` + `Memory::remove_many`). hnsw_rs cannot delete a point, so a
deletion rebuilds the graph from the remaining embeddings and rewrites the dump
(or removes it when the store is empty).

## 9. Undo

`src/memory/journal.rs`. Every memory change made for a turn (stored,
refreshed or forgotten units, from the extractor or from tools the reply
called) is recorded against the history index of that turn's user message,
inside a per-thread `TurnScope`. `handle_undo` calls `journal::undo_from(len)`
after popping: changes whose user message is no longer in the history are
reverted in reverse order (added units removed, refreshed units restored with
their previous fields, forgotten units re-embedded and stored), and the UI
shows "N memory changes reverted". A change still arriving from an extraction
of an undone turn is reverted on the spot. A new conversation clears the
journal; the memories themselves stay.

## 10. Scope: one store, tagged by agent

All agents share the store. Each unit carries the `agent` that stored it (the
turn's agent, carried on the journal's `TurnScope`; `journal::current_agent`),
and `idx_agent` indexes it. `[memory] scope` (`config::MemoryScope`) decides
what a turn sees:

- `global` (default): recall searches every unit; a repeated fact refreshes
  the existing unit whichever agent stored it; `forget_memory` matches every
  agent's units.
- `agent`: `recall` filters to the turn's agent (searching a wider
  neighbourhood first, since the filter runs after the nearest-neighbour
  step); `store_with(.., per_agent = true)` only treats the same agent's unit
  as a duplicate, so each agent keeps its own copy; `forget_units` only removes
  the agent's own units.

The tag is written in both modes, so the setting can change later without
losing information. `--get-memories-by-agent` lists one agent's units, and
every CLI line is prefixed `[agent]`.

## 11. Import / export

`src/memory/io.rs`. `--export-memories` writes `ExportedUnit` JSON lines
(subject, predicate, inverse, object, location, unix timestamp, agent), oldest
first. `--import-memories` accepts that format or the shorthand `subject |
predicate | object | location` (blank and `#` lines ignored) and stores each
line through `remember_unit`: predicate via `resolve_predicate` (unknown ones
mapped to the closest configured one and reported), embedding computed,
duplicates refreshed. `ImportReport` carries stored / refreshed counts, the
predicate mappings and the skipped lines with reasons; the CLI exits 2 when
anything was skipped. Imports run outside a turn scope, so they are not part
of Undo.

## 12. Predicates per language

`[predicates]` is canonical (English) and is what units store. `[predicates-
<lang>]` sections (`config::MemorySettings::translations`, keyed by
`memory::lang_key`, the lower-case base of the agent's `language`) hold
`canonical = name | inverse` lines; `DEFAULT_PREDICATES_ES` ships Spanish, and
a settings file that lists its own tables replaces the defaults. Lines naming
a predicate that is not in `[predicates]`, duplicates, or an empty wording are
settings errors.

The turn's language travels on the journal `TurnScope` (`current_language`).
`localized_predicates(lang)` is the per-language view (canonical wording for
untranslated entries; one warning per language without a table);
`predicate_names_for` feeds the tool enums and the extraction instruction, whose
predicate advice (`extraction::predicate_guidance`) is generated from the same
table, so it only names configured predicates, in the agent's wording;
`build_context_in` words recall text, the `remember` output and the
`forget_memory` reply; `canonical_from_any` maps a name or inverse written in
any language back to the canonical predicate (exact), and `resolve_predicate`
falls back to the closest name in the agent's language by embedding
(cached per language). Import resolves against the canonical names; the
CLI prints canonical names.

## 13. Memory browser popup (`m`)

`src/memory_ui.rs`, built like the settings popup: the model (`MemoryUi` in
`AppState`, mirrored to attached daemon terminals through the ipc snapshot),
key handling (`handle_key`, returning `memory_update` / `memory_hide`
messages) and drawing (`draw`, on `settings_ui::draw_frame`, whose helpers
and colours became `pub(crate)` for this). The keyboard thread opens it on a
plain `m` (Ctrl+M is Enter in a terminal) and routes every key to it while it
is open; the UI thread renders it on `memory_show` / `memory_update`, over
the dimmed conversation, and after any other message while it is up.

List screen: rows from `Memory::all_with_ids`, oldest first, cursor on the
newest at open; `colored_row` paints date (yellow), agent (grey), subject
(green), predicate (blue, worded in the live agent's language), object
(magenta), location (cyan); an agent filter cycles through the distinct
agents. Edit screen (also reached empty with `n`, for a memory written by hand):
subject / object / location / agent / date text boxes with a caret
(`parse_date`: local `YYYY-MM-DD HH:MM`, `HH:MM:SS` or a bare day; empty is
now), predicate cycled through the canonical list and shown localized; Enter
re-embeds and stores the unit (edit: remove + store; new: store, so an
identical fact refreshes), Esc cancels. Both memory popups are drawn at most
`MEMORY_POPUP_HEIGHT_PCT` (85%) of the terminal height (`draw_frame_pct`). Delete asks `y`/`n`. Store changes are decided under the popup
lock and applied outside it (`Action`), then the list reloads. They are
deliberate user actions outside any turn, so Undo does not revert them. The
microphone is gated while the popup is open and restored on close.

## 14. Memory model per agent, and the memory settings screen

`AgentSettings::memory_model` (agents file key `memory_model`, settings popup
field "Memory model"): when non-empty, `extraction::spawn` runs the pre-check
and the extraction with that model on the agent's provider; empty means the
agent's own `model`. Tracked in `AppState::memory_model` so `live_agent_settings`
keeps it, and written by `save_settings` (which now also writes `tools`, which
it used to drop).

In the `Ctrl+S` popup, `m` on the agent list opens `Screen::Memory`
(`settings_ui::MemoryEdit`): the `[memory]` switches and the predicate table,
edited on a working copy loaded from the settings file (`load_memory_edit`).
`PredicateForm` adds or edits a predicate: canonical name, inverse, and, when
the live agent's language has or can have a `[predicates-<lang>]` table, the
wording and inverse in that language; a rename carries the translations along,
a delete removes them, an empty table is dropped. Save (`Ctrl+S` or the
button, `save_memory`) re-parses what it will write, writes the memory
sections into `~/.vtmate/settings` with `config::save_memory_settings`
(`replace_memory_sections` keeps every other section and `[system_prompt]`
body intact) and calls `memory::configure`, which now replaces the settings
live (`settings()` returns an `Arc`; the per-language predicate embedding
cache is keyed by a version bumped on each configure). Esc with unsaved
changes asks first.
