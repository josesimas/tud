# TUD in Rust: implementation plan

Decisions taken up front:

- **LLM backend:** Anthropic plus an OpenAI-compatible endpoint (Ollama, llama.cpp, OpenAI).
- **Organization:** lazy. `insert` stores a blob; organizing happens before the next read/write or on `tud organize`.
- **DB access:** the agent gets a raw SQL tool, guarded and journaled.
- **Location:** database file in the current directory, config in `./.tud/`.

## Architecture

```
tud (single static binary)
├── cli        clap: init | insert | select | delete | correct | organize | prompt | <free text>
├── workspace  finds .tud/ by walking up from cwd (like git); loads config
├── store      rusqlite (bundled): meta tables, blobs, SQL guard, undo journal
├── llm        Provider trait → AnthropicProvider, OpenAiCompatProvider, MockProvider
├── agent      tool-use loop, tool registry, system prompt assembly
└── render     tables (comfy-table) / CSV / JSON output
```

**Crates:** `clap`, `anyhow`, `serde`, `serde_json`, `toml`, `rusqlite` (`bundled`, `session`, `hooks`),
`ureq` (blocking, rustls), `csv`, `comfy-table`, `directories`, `rand`; `insta` for tests.

## On-disk layout

```
./CRM-ERP-hrume.sqlite     user data + _tud_* metadata
./.tud/config.toml         provider, model, base_url, api_key_env, db file name
./system.md                optional override of the embedded prompt (as the README says)
```

API keys come from an environment variable, falling back to `~/.tud/credentials.toml`.
Keys never go in the project's `.tud/`.

## Metadata schema (all prefixed `_tud_`)

| Table | Purpose |
|---|---|
| `_tud_meta` | name, description (the "skill"), schema version |
| `_tud_blobs` | id, source (text or file path), mime, content, `status` = pending / organized / failed, notes |
| `_tud_ops` | one row per user command: verb, text, agent summary, timestamp |
| `_tud_journal` | per op: SQLite session changeset (data changes) and DDL text with a pre-op snapshot path (schema changes) |
| `_tud_catalog` | agent-maintained descriptions of user tables and columns, plus which blobs fed them |
| `_tud_notes` | the agent's own learned conventions |

## Key design decisions

1. **Lazy organization.** `insert` only stores a blob and returns immediately, with no LLM call. Any command
   that reads or changes data (`select`, `delete`, free text) first runs an organize pass over pending blobs.
   `tud organize` runs that pass on its own; `--no-organize` skips it.
2. **SQL guard.** A SQLite authorizer hook stops the agent writing to `_tud_*` tables and blocks `ATTACH`
   and dangerous PRAGMAs. Read-only tools check `Statement::readonly()`. Each user command runs in one
   transaction with a session recording a changeset.
3. **Undo and `correct`.** Inverting the changeset undoes data changes exactly. Before schema changes the CLI
   takes a `VACUUM INTO .tud/snapshots/op-N.sqlite` copy. `correct` is an agent turn that sees recent ops,
   can call `undo_operation(op_id)`, and then redo part of the work.
4. **Results come from SQL, not LLM text.** For `select`, the agent's final step is `return_query(sql)`.
   The CLI runs it and renders the rows. `--explain` shows the SQL.
5. **Large files are loaded by Rust.** For CSV/JSON the agent sees the header plus samples and calls
   `bulk_load(blob_id, table, column_mapping)`; Rust streams the rows in. Text gets chunked reads.
6. **SQL input** is passed to the agent marked "user wrote SQL"; it fixes it against the real schema or
   explains why it can't run it.

## Agent tools

`describe_schema`, `sql_query` (read-only, row-capped), `sql_execute` (journaled), `list_pending_blobs`,
`read_blob(id, offset, len)`, `bulk_load`, `mark_blob`, `update_catalog`, `save_note`, `list_operations`,
`undo_operation`, `return_query`, `reply(message)`.

The loop stops on `reply` or `return_query`, or at a turn budget; on budget exhaustion the transaction rolls back.

## System prompt

Embedded with `include_str!("prompts/system.md")`. `tud prompt dump` writes it to `./system.md`, which is
used if present. At runtime the prompt is: base prompt + init description + `_tud_notes` + a compact
schema/catalog summary.

## Milestones

| # | Deliverable | LLM? |
|---|---|---|
| M0 | clap commands, workspace discovery, `tud init` creating DB, meta tables, config, local name generation | No |
| M1 | Store: blobs, ops, authorizer guard, session changesets, snapshots, undo, unit tests | No |
| M2 | `Provider` trait, Anthropic Messages tool use, OpenAI-compatible chat/tools, `MockProvider` | — |
| M3 | Agent loop, tool registry, prompt assembly, organize pass | Yes |
| M4 | `select` with CLI-run queries, table/CSV output (`-o file` and `'…', file.csv`), `delete`, `correct` | Yes |
| M5 | File inserts (CSV/JSON/text, `bulk_load`), free text with no verb, SQL passthrough | Yes |
| M6 | `--explain`/`--verbose`, token line, retries, release builds, README sync | — |

## Testing

- Store and guard tested against real SQLite (deterministic).
- Agent behaviour tested with `MockProvider` scripts.
- Opt-in `#[ignore]` end-to-end tests against a real model.

## Risks

- LLM nondeterminism → journal, undo and `--explain` keep actions visible and reversible.
- Destructive DDL → snapshots before schema changes; keep the last N.
- Lazy organization makes the first read after a big insert slow → progress output, `tud organize`.
