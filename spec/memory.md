# Memory System

Long-term memory for the assistant: facts extracted from conversations, stored
as *knowledge units* and recalled by meaning.

## 1. Data model

- **KnowledgeUnit**: `subject`, `predicate` (name + inverse), `object`,
  optional `location`, `timestamp`.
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
| `store` trees `idx_subject`, `idx_predicate`, `idx_object`, `idx_location` | `lower(value) 0x00 id` → empty. Exact, case-insensitive lookups are a prefix scan |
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

Store (`src/memory/extraction.rs`): after each spoken reply in conversation mode a background LLM call gets
a transcript of the user's messages among the last 6 history entries (the
assistant's replies are left out, so nothing the assistant said can become a
fact; each message cut at 1500 characters) with the `store_memory` and
`forget_memory` tools. It is told to extract facts from the last message only,
to use the earlier ones to resolve references, to
write subject and object in the agent's `language`. Each `store_memory` call
becomes a unit through `memory::remember_unit` (embed, then store). The call is
skipped when the model is not known to accept tools
(`llm::model_supports_tools`), and it is cancelled, like the spoken reply, when
the user speaks again.

Recall: before each reply in conversation mode (spoken or typed, never inside a
debate), `memory::augment_system_prompt` appends up to `recall_max` relevant
memories to the system prompt as a "What you remember from earlier
conversations" list, one plain-text line per unit
(`David said hello (in Madrid, 2026-09-17 11:50)`). The `remember` tool gives
the model the same recall on demand (up to 5).

Modes: extraction runs after conversation turns and after each debate turn
(`handle_reply`), not in quiet mode, whose process exits right after the reply.
Recall is conversation-only.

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
--query-memory <TEXT>                nearest units with their cosine distance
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
spelling and embedding stay. Otherwise a new unit is written (`Stored::New`).

`forget_memory` is a tool the LLM gets alongside `store_memory` in the
extraction call, and that users can list in `tools`. It deletes the units about
a subject, optionally narrowed by predicate and object (`memory::forget_units`
→ `Memory::find` + `Memory::remove_many`). hnsw_rs cannot delete a point, so a
deletion rebuilds the graph from the remaining embeddings and rewrites the dump
(or removes it when the store is empty).
