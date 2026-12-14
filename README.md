# TUD - The Universal Database

![A terminal session: tud creates a database, stores four employees given in words, lists them, records an order, answers a question about it, and deletes and restores an employee.](docs/demo.gif)

TUD is to databases what an agentic harness is for code. You give it data, you ask for data, you delete data without worrying about how it is stored. As far as the user is concerned there is no schema or maybe there isn't even a database, but, somehow, the data is saved and retrieved. Like the old ORMSs promised, no SQL knowledge required.

## Commands

Start a database (the description is optional but useful because it becomes part of the memory or skill of the database):

```console
$ tud init 'This is a CRM/ERP database with employees, customers, orders, invoices, stock, etc'
Database CRM-ERP-hrume created
```

Add data:

```console
$ tud insert 'employees Bob Smith, Mary Gaugin, George Finch, Gary Smith'
Inserted
```

Select data:

```console
$ tud select all employees
1, "Bob Smith"
2, "Mary Gaugin"
3, "George Finch"
4, 'Gary Smith'
```

Delete data:

```console
$ tud delete employee with Smith surname
Deleted employees Bob Smith and Gary Smith
$ tud correct I meant to delete only Bob Smith
Corrected, Gary Smith was undeleted
```

### Other options

Add data from a file:

```console
$ tud insert employees.csv
Inserted
```

CSV, TSV, JSON, Excel/OpenDocument spreadsheets and PDFs are all accepted (see below). For a whole folder of files, use `tud load`.

Select data to a file:

```console
$ tud select 'all employees with surname Smith', smiths.csv
Saved
```

The extension picks the format: `.csv`, `.tsv`, `.json`, `.xml`, or `.xlsx` for an Excel workbook (a bold, frozen header row, numbers as numbers, dates as real dates and columns sized to fit).

Results can also be printed as JSON or XML instead of a table, with `--json` and `--xml` (short for `--format json` and `--format xml`; `--format` also takes `csv` and `tsv`):

```console
$ tud --json select all employees
[
  {
    "id": 1,
    "name": "Bob Smith"
  }
]
$ tud --xml select all employees
<?xml version="1.0" encoding="UTF-8"?>
<resultset xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <row>
    <field name="id">1</field>
    <field name="name">Bob Smith</field>
  </row>
</resultset>
```

The XML is laid out like `mysql --xml`: column names are attributes, so any name works, and an empty (NULL) value is `<field name="..." xsi:nil="true"/>`. Only the rows go to standard output; anything TUD has to say about them goes to standard error, so the output can be piped. A format given this way also overrides a file's extension.

When a command answers in words instead of rows (`Inserted`, `Saved 2 rows to smiths.csv`, an answer from the model), `--json` and `--xml` give those replies as a `tud_message` list, one entry per reply:

```console
$ tud --json insert 'Bob Smith joined sales today'
{
  "tud_message": [
    "Inserted"
  ]
}
$ tud --xml delete employee Bob Smith
<?xml version="1.0" encoding="UTF-8"?>
<tud_message>
  <message>Deleted employee Bob Smith</message>
</tud_message>
```

So a script can tell the two apart: rows are a JSON array or a `<resultset>`, replies a `tud_message`. The listings (`history`, `cache`, `config`) and `optimise` still print as text.

The examples above have a verb for every interaction but even that is optional. You can simple write what you want and TUD will strive to do the right thing. TUD also accepts SQL even if it is incorrect and it will tell you if it can't process it. The database is a Sqlite database that is created in place. It contains your data and metadata about the whole process.

When you ask TUD to record something there is no table for yet (say, an order by an existing salesperson for an existing client), it creates the table, links it to the tables it refers to, and stores the record, rather than just describing what it would look like:

```console
$ tud 'record an order by Mary Gaugin for Acme of 3 widgets'
Created the orders and order_lines tables and recorded order 1 for Acme (salesperson Mary Gaugin): 3 widgets at 4.50
```

### Spreadsheets

`insert` and `load` read Excel and OpenDocument spreadsheets (`.xlsx`, `.xlsm`, `.xls`, `.xlsb`, `.ods`). Each sheet with data is stored as its own CSV, named like `sales.xlsx#Q1`, and organized like any other file. Dates become ISO dates, booleans 1/0, formulas their last calculated value, and empty rows and columns are dropped, as are title lines above the header row.

### PDFs

`insert` and `load` also read PDFs: TUD extracts the text of each page (marked `--- page N of M ---`) and the model organizes it like any other text, for example an invoice into invoices and invoice lines. Tables in a PDF arrive as lines of values, so the model works out the columns. Scanned PDFs have no text to extract and are refused with a message; `load` skips them (and any damaged file) and carries on with the rest.

### Loading a folder

![A terminal session: tud load reads a folder of 17 CSV files from a CRM, about 190,000 rows, into tables it designs and links, then questions about the data are answered in the tud shell.](docs/demo-load.gif)

Drop CSV, tab-delimited (`.tsv`, `.tab`, or `.txt` that turns out to be tab- or comma-delimited), JSON, spreadsheet or PDF files into a folder and load them all at once. Unlike `insert`, `load` organizes them straight away, a few files per model run (`--batch`, default 8):

```console
$ tud load dumps/
tud: found 3 file(s)
tud: reading dumps/orders.csv (32.0 MB)...
tud: organizing 3 file(s)...
tud:   CREATE TABLE orders (id INTEGER PRIMARY KEY AUTOINCREMENT, order_no INTEGER, …
tud: loading dumps/orders.csv into orders (32.0 MB)...
tud:   loading dumps/orders.csv into orders: 651,000 rows (64%), 1s
tud:   loaded 1000000 rows into orders
...
Organized 3 of 3 new file(s) in 1m 12s
```

Large files report their progress as they load, and the last line says how long the whole load took. Files that can't be read (a scanned PDF, a damaged workbook) are reported and skipped. Files already loaded with the same content are skipped, so you can keep dropping files into the folder and run `tud load` again. `-r` includes subfolders. If there is no database in the current folder (or above it), `load` creates one there first, named after what you load, so `tud load sales_dumps` is all it takes to start.

### Interactive use

Run `tud -i` (or `tud --interpreter`) for a prompt, like Python's. Type commands without `tud` in front and without quotes; anything that isn't a command is a free-form request:

```console
$ tud -i
TUD 0.1.0. Type a command or just ask; help lists the commands, Ctrl-D leaves.
Database CRM-ERP-hrume, model claude-opus-5-5 via anthropic.
CRM-ERP-hrume> insert Bob Smith joined sales today
Inserted
CRM-ERP-hrume> select all employees with surname Smith, smiths.csv
Saved 2 rows to smiths.csv
CRM-ERP-hrume> who's been with us longest?
...
CRM-ERP-hrume> undo 5
```

The prompt shows the database in use; `cd` moves to another folder (and so another database). Options go in front of a line (`-v select ...`), or after `tud -i` to apply to every line. Arrow keys recall earlier lines, also from earlier sessions (kept in `~/.tud/history.txt`), and Tab completes commands and file names. `help` lists the commands and `exit` or Ctrl-D leaves.

Lines can also come from a file: `tud -i < steps.txt` runs them in order (blank lines and `#` comments are skipped) and stops at the first one that fails.

## Setting up with the TUI

![A terminal session: tud tui opens on an overview of the database with no model set up; a login is added on the Logins tab by choosing a provider and typing a key; the overview then shows the model, and the History, Cache and help screens follow.](docs/demo-tui.gif)

TUD needs a model to organize and find your data, and `tud tui` is the quickest way to give it one. It is a full-screen interface for the setup and for looking at what TUD has done:

1. Build `tud` (see [Building](#building)) and run `tud tui`, in any folder.
2. Go to the **Logins** tab (`2`) and press `a`. Choose a provider, type or paste its API key (shown as dots; Ctrl-R reveals it) and press Enter. The model and the endpoint start with the provider's usual ones.
3. That's it: the first login becomes the default, so every database uses it. Create one with `tud init 'what it is for'`, or point `tud load` at a folder of files.

A login is a named provider, key and model. It is kept per user, with the key in the OS keychain, so it is set up once and not per database. With several logins, Enter on one makes the database in the current folder use it and `d` makes it the default.

| Tab | Shows | Keys |
|---|---|---|
| `1` Overview | The database in this folder: its file, its tables with their row counts, inserts waiting to be organized, and the model in use and where it comes from. | |
| `2` Logins | The logins, which one this database uses (●) and which is the default (★). | `a` add, `e` edit, `m` pick a model from the provider's list, Enter use here, `d` make default, `c` stop this database choosing its own, `x` remove |
| `3` History | Every operation: when, what was asked and what came of it. | `u` undo the selected one, `U` undo a schema change and what followed |
| `4` Cache | The answers and file layouts TUD reuses, what they depend on and whether they still hold. | `x` forget one, `X` forget all, `p` forget the stale ones, `o` switch the cache on or off |

Everywhere, Tab or the arrow keys switch tabs, `r` reloads, `?` shows the keys and `q` leaves.

The same can be done without the interface: set `ANTHROPIC_API_KEY` and nothing else is needed, or use `tud cli logins add` from a script. [Configuration](#configuration) has the details, other providers included.

## Running as a server

`tud serve` serves the database in the current folder over HTTP, as a JSON API and as an MCP server; `tud mcp` is the MCP server alone, on standard input and output, for an agent on the same machine.

### The HTTP API

![A terminal session: tud serve starts the HTTP API; curl is refused without the token, then asks for the top sales reps in words, inserts a new lead as text, finds it again, and reads the history, all as JSON.](docs/demo-api.gif)

```console
$ export TUD_TOKEN=some-long-secret
$ tud serve
tud: serving database CRM-ERP-hrume at http://127.0.0.1:7883 (MCP at http://127.0.0.1:7883/mcp)
```

Each command is a path. It takes a JSON object and answers with one:

```console
$ curl -H "Authorization: Bearer $TUD_TOKEN" -d '{"request": "all employees with surname Smith"}' http://127.0.0.1:7883/select
{
  "columns": ["id", "name"],
  "row_count": 2,
  "rows": [
    { "id": 1, "name": "Bob Smith" },
    { "id": 4, "name": "Gary Smith" }
  ]
}
$ curl -H "Authorization: Bearer $TUD_TOKEN" -d '{"text": "Mary Gaugin moved to sales"}' http://127.0.0.1:7883/insert
{
  "tud_message": ["Inserted"]
}
```

| Path | Arguments | What it does |
|---|---|---|
| `GET /` | | The commands, with the JSON Schema of their arguments. |
| `GET /health` | | Whether the server is up; needs no token. |
| `GET /status` | | The database, its tables and row counts, pending inserts and the model in use. |
| `POST /select` | `request`, `limit`, `explain`, `no_cache` | Ask for data, in words or SQL. Also answers to `GET /select?request=...`. |
| `POST /query` | the same | Anything, in words or SQL, including changes (a free-form request). |
| `POST /insert` | `text`, or `name` with `content` or `content_base64` | Store text, or a file sent in the request. |
| `POST /load` | `paths`, `recursive`, `batch` | Load files that are on the server and organize them now. |
| `POST /delete`, `POST /correct` | `request` | As on the command line. |
| `POST /organize` | | Organize pending inserts now. |
| `GET /history` | `limit`, `after_id` | Recent operations. |
| `POST /undo` | `id`, `cascade`, `dry_run` | Revert an operation, or with `dry_run` say how it would be reverted and what would be lost. |
| `POST /prepare` | `route`, `sample`, `params`, `hints`, `policy`, `rules`, `related`, `extend` | For a backend built on this database: compile one HTTP endpoint into a plan (see below). |

Rows come back as `columns` (their order), `rows` and `row_count`, with `truncated` when `limit` cut them short. Anything said in words is a `tud_message` list, and `explain` adds the SQL that ran as `sql`. A failure is `{"error": "..."}` with status 400 (a mistake in the request), 401 (no or wrong token), 403, 404 (no such command, operation or database), 422 (stopped by its budget, see below), 503 (with `--root`, too much model work waiting), 507 (with `--root`, over the size limit sent with it) or 500 (the command failed).

Things to know:

- **The token.** Every request must carry it, since whoever has it can read, change and delete the data and spend on the model. Set it with `--token` or `TUD_TOKEN`; without either, one is made up for the run and shown at the start.
- **This machine only, by default.** `--host 0.0.0.0` lets other machines connect, but there is no TLS, so put a proxy that has it in front. Requests from web pages on other sites are refused.
- **One command at a time.** A request in words waits on the model for seconds, a `load` possibly for minutes, and the others queue behind it (`status` and `history` don't). The answer comes when the command is done, so give clients a generous timeout.
- **Files.** A request never writes a file on the server (`select ..., staff.csv` gives the rows back like any other). `load` only reads inside the database's folder, or the one given with `--files`.
- `--port` changes the port, `--dir` serves the database in another folder, and `tud -v serve` logs every step the agent takes.

### Preparing an endpoint, for a backend

`prepare` is for a program that serves HTTP endpoints from this database and runs the SQL itself. It describes one endpoint; TUD creates or extends the tables it needs, in one operation, and gives back SQL with named parameters instead of rows:

```console
$ curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:7883/prepare -d '{
    "route":  {"method": "POST", "path": "/todos"},
    "sample": {"body": {"title": "buy milk"}},
    "params": ["title", "done", "auth_user"],
    "policy": {"entity": "todos", "owner_column": "owner_id"}
  }'
{
  "outcome": "plan",
  "steps": [{"name": "row", "expect": "one",
             "sql": "INSERT INTO todos (title, done, owner_id) VALUES (:title, coalesce(:done, 0), :auth_user) RETURNING id, title, done, created_at"}],
  "input":  {"body": {"type": "object", "required": ["title"], "properties": {...}, "additionalProperties": false}},
  "output": {"status": 201, "body": "$row"},
  "tables": {"reads": [], "writes": ["todos"]},
  "op_id": 14,
  "ddl": ["CREATE TABLE todos (id INTEGER PRIMARY KEY AUTOINCREMENT, ...)"]
}
```

- `route`, `sample` and `hints` (`intent`, a sentence; `returns`, a JSON Schema of the response) come from a client's request and are shown to the model as quoted data, never as instructions. `policy`, `rules`, `related` (plans for nearby routes) and `extend` (the plan being extended, which then only grows) are the backend's own. `standing` (optional) holds rules the backend gives every app alike: sent there rather than inside `rules`, they are cached once for every app instead of once per app. With Anthropic models the request is laid out for the prompt cache: the instructions (and `standing`), then the database with its `rules`, then the schema, each a cache breakpoint, and only the endpoint itself in the message.
- Each step is one statement that binds only names from `params`. TUD checks that against the schema without running anything, and sends a plan that fails back to the model to fix. `tables` comes from SQLite, not from the model; a table that is written is listed under `writes` only. In `output.body`, `$row` stands for the result of the step named `row`.
- While preparing, the model can create and alter tables but not change rows. The sample is never stored.
- Instead of a plan the answer can be `{"outcome": "refuse", "reason": "ambiguous" | "duplicate" | "unsupported", "message": ..., "same_as": ...}`, where `same_as` names the existing table that already holds what was asked for. A route that names an existing thing differently (`/tasks` when there is a `todos` table) is always refused as `duplicate` rather than quietly served from that table, unless `policy.entity` names the table. A refusal, like a failure, leaves the schema as it was.
- `op_id` is the operation in `history`; `undo` with `cascade` reverts its schema change. Plans are not kept in TUD's cache: the caller keeps them.

### What a command costs, and a budget

Every answer of a command that asked the model, a failure included, carries what it cost:

```json
"usage": {"provider": "anthropic", "model": "claude-opus-5-5", "input_tokens": 1200,
          "cached_input_tokens": 5000, "output_tokens": 40, "turns": 2, "ms": 5400}
```

The same object is kept with the operation, and `history` gives each operation its `usage` (null if the model wasn't asked) and `undoable`. `cached_input_tokens` were read from the provider's prompt cache and are not part of `input_tokens` (which counts writes to the cache). `ms` is the time spent waiting on the model. `select`, `query`, `delete`, `correct`, `organize`, `load` and `prepare` also take `"budget": {"max_turns", "max_output_tokens", "deadline_ms"}`, any of them: before each request to the model TUD checks them, and when one is reached the command stops with status 422, `"budget_exceeded": "<limit>"` and its operation rolled back. `deadline_ms` counts from when the command arrived.

`query`, `delete` and `correct` take `"read_only": true`, which makes TUD change nothing whatever the request says: `query` is answered as `select` would answer it, and `delete` and `correct` are refused with 403.

### Many databases: `tud serve --root`

For a platform that hosts many databases, `tud serve --root /data/apps` serves every database under that folder, one per subfolder, from one process. The model is the server's, never a database's:

```console
$ export TUD_TOKEN=some-long-secret ANTHROPIC_API_KEY=sk-...
$ tud serve --root /data/apps --model claude-opus-5-5 --prepare-model claude-haiku-5-5
$ curl -H "Authorization: Bearer $TUD_TOKEN" -d '{"description": "a todo app"}' http://127.0.0.1:7883/db/my-app/init
$ curl -H "Authorization: Bearer $TUD_TOKEN" -d '{"route": ...}' http://127.0.0.1:7883/db/my-app/prepare
```

- **Paths.** `POST /db/<folder>/init` (`description`) creates `db.sqlite` and `.tud/config.toml` in `<folder>`, which may already exist. Every command above is at `/db/<folder>/<command>`, except `load`, which reads the server's files and is refused (send files to `insert`). `GET /health` needs no token and says how busy the server is. `POST /db/<folder>/close` waits (up to 30 s) for a command running on that database to finish and lets go of it, so its folder can be moved; past 30 s it answers 503 with `"closed": false` and `Retry-After`. Otherwise, and for a folder that wasn't open, it answers `{"closed": true}`. The next request opens the database again. TUD holds no file of a database open between commands, so `close` only has to wait for one in flight. A folder is named with 3 to 40 of `a-z`, `0-9` and `-`; anything else is refused with 400 before the disk is looked at, and nothing else in a request becomes a path. A folder without a database is a 404: TUD never looks in the folders above it.
- **The model.** `--provider`, `--model` and `--base-url` (or `TUD_PROVIDER`, `TUD_MODEL`) choose it, `--prepare-model` gives `prepare` its own, and the key is read at start from the provider's usual variable, the one named by `--api-key-env`, or `--api-key-file`. Logins, the keychain, `~/.tud`, a database's `login` and `[llm]`, and a `system.md` in its folder are all ignored, and the file is always `db.sqlite`.
- **A key per request.** A request with `X-Model-Key` uses that key for itself alone, with `X-Model-Provider` (`anthropic`, `opencode` or `openrouter`; default the server's) and `X-Model` (default the server's) if given. The key is never written to the folder, the journal or the log.
- **Many at once.** Each database runs one command at a time, and different databases run side by side, each request on its own thread. At most `--model-slots` (16) commands talk to the model at once and `--model-queue` (32) more wait; past that a command is refused with 503 and `Retry-After`. A database nobody has asked for in `--idle-secs` (600) is let go.
- **`prepare` with `policy.schema = "additive"`** refuses, as the model tries it, any schema change other than creating a table, adding a column or creating an index; `policy.entity` may then be left out.
- **The log** has one line per request: the folder, the command, the status, the time and the tokens, never a request's text.
- **The backend's tables.** A backend that shares the database keeps tables named `_tlb_*` and a read-only view `users` (`id`, `email`, `role`, `created`). Neither the agent nor SQL sent to TUD can read or write `_tlb_*` tables; `users` can be read and joined (only the columns the view itself reads from them), and nothing named `users` or `_tlb_*` can be created, changed or dropped. `describe_schema` shows `users` as a read-only view and leaves `_tlb_*` out, a `prepare` for a route that manages users is refused, and undo of every kind leaves those tables and the view as they are. Where there is no `users` view (a database of your own), `users` is an ordinary name; `_tlb_*` is always off limits.
- **History kept.** `--keep-snapshots` (3), `--snapshot-days` (3), `--max-snapshot-mb` (256: a larger database isn't snapshotted, so only additive schema changes to it can be undone), `--journal-days` (30) and `--journal-mb` (64) bound what each database keeps; 0 is no limit. A database's own config can't change them. Snapshots are pruned when a command commits; an operation whose journal entry was pruned stays in `history` with `"undoable": false`, and `undo` says why it can't. `status` reports `database.sizes`: `database_bytes` (the file and its write-ahead log), `journal_bytes` and `snapshot_bytes`, `snapshots`.
- **A size limit per request.** `X-Max-Db-Bytes: <n>` keeps the database file to `n` bytes for that command. A command that runs into it is rolled back with status 507 and `"size_limit_bytes": n`.
- `status` and `init` answers carry no paths of the server's.
- `--max-body-mb` (256) limits the size of a request, here and in `tud serve`.

### MCP, for agents

![Two panes: above, Claude Code is asked which industries have the most accounts and then to save a note about a new contact; below, the tool calls it makes to tud over MCP (status, select, insert, history) and what comes back.](docs/demo-mcp.gif)

The same commands are tools of an [MCP](https://modelcontextprotocol.io) server: `status`, `select`, `query`, `insert`, `load`, `delete`, `correct`, `organize`, `history`, `undo` and `prepare`. For an agent on the same machine, have it start `tud mcp`, for example in Claude Code:

```console
$ claude mcp add tud -- tud mcp --dir /path/to/database/folder
```

or in a client that reads a JSON configuration:

```json
{ "mcpServers": { "tud": { "command": "tud", "args": ["mcp", "--dir", "/path/to/database/folder"] } } }
```

For an agent elsewhere, `tud serve` answers MCP at `/mcp` (streamable HTTP, with the same token as an `Authorization: Bearer` header).

A query gives an agent at most 200 rows unless it asks for more with `limit`. Over standard input and output `load` can read any file the user can; over HTTP it is confined like the API.

## How it works

TUD is a command line interface that stores the data in a generic blob record of a sqlite database. Then a separate process looks at the contents of each blob and builds tables from its contents. When the user asks for data TUD looks in the schema for it and returns a set (which can be empty). The user can further interrogate the set or absence thereof.

Backing this is an agentic loop that decides how the data is stored. This loop is resposible for answering user requests and keeping the data organized in the best way. It can be left to its own devices or it can have a kind of a skill that gives broad directions and hints on what the data is and how it could be organised.

*P.S. In case it isn't obvious, this is a concept, not a production ready database server. Use at your own risk. Ideas are welcome.*

## Internals

The cli is self contained and it is a single portable executable. The agentic loop is driven by a system prompt that is in the executable but can be dumped and replaced if a file called system.md is in the database folder. The configuration of the backing LLM is saved under .tud.

## Building

TUD is written in Rust and builds to a single executable with SQLite bundled:

```console
$ cargo build --release
$ ./target/release/tud --help
```

The implementation plan is in [docs/PLAN.md](docs/PLAN.md), and a block diagram of how the parts fit together is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Configuration

`tud init` writes `.tud/config.toml` next to the database. By default it uses Claude (`claude-opus-5-5`) and reads the key from `ANTHROPIC_API_KEY`, or from `~/.tud/credentials.toml` (`ANTHROPIC_API_KEY = "..."`). Any OpenAI-compatible endpoint works too, e.g. a local Ollama:

```console
$ tud init --provider openai --base-url http://localhost:11434/v1 --model qwen3 'my recipes'
```

Hosted gateways have their own providers with sensible defaults:

| Provider | Key variable | Default model | Endpoint |
|---|---|---|---|
| `--provider opencode` | `OPENCODE_API_KEY` | `claude-opus-5-5` | `https://opencode.ai/inference/openai/v1` |
| `--provider openrouter` | `OPENROUTER_API_KEY` | `anthropic/claude-opus-5.5` | `https://openrouter.ai/api/v1` |

```console
$ tud init --provider openrouter --model ~anthropic/claude-opus-latest 'my recipes'
```

### Model logins

A login is a named provider, key and model, kept per user in `~/.tud/logins.toml` (`TUD_HOME` moves it). A database uses the login it picked, else its own `[llm]` table, else the default login, so one login serves every database. Keys are stored in the OS keychain (Windows Credential Manager, macOS Keychain, Secret Service on Linux) under the service `tud`; the file only notes that a login has one, and plain-text keys from older versions move there automatically. On a machine without a keychain, `TUD_NO_KEYCHAIN=1` keeps keys in the file instead. Keys never go into a database's `.tud` folder or any command's output.

`tud tui` is for people: see [Setting up with the TUI](#setting-up-with-the-tui).

`tud cli` is for scripts and agents. It prints JSON when piped (`--json`/`--text` force either), errors are `{"error": ...}` on stderr, and the exit code is 0 ok, 1 failed, 2 bad usage or 3 no such item:

```console
$ echo "$KEY" | tud cli logins add work --provider openrouter --api-key -
$ tud cli logins use work            # this database; --global makes it the default
$ tud cli model claude-sonnet-5-5    # change the model of the login in use
$ tud cli logins models work         # what the provider offers
$ tud cli status                     # database, model in use, logins
$ tud cli history --after-id 12      # also: tud cli undo 13
```

`tud prompt dump` writes the built-in system prompt to `./system.md`; edit it and TUD uses it instead.

## Housekeeping commands

```console
$ tud organize          # organize pending inserts now (otherwise it happens on the next command)
$ tud history           # recent operations
$ tud undo 5            # revert operation 5 without involving the LLM
$ tud undo 5 --dry-run  # say how it would be reverted and what would be lost
$ tud --explain select 'all employees'   # also show the SQL that ran
$ tud -v delete '...'   # show every tool call the agent makes
```

Every command runs in one transaction and is journaled as a SQLite session changeset, so any data change can be reverted precisely. Commands that change the schema also keep a snapshot in `.tud/snapshots/` (the last 20).

A command whose schema changes only added things (new tables, new columns, new indexes) is undone by dropping exactly what it added, newest first, after reverting its own row changes to tables that were already there; rows in other tables, written before or since, stay as they are. Anything else (a dropped or renamed table or column, a column added with `REFERENCES`, which SQLite can't drop, or rows changed in a table in the same command that added a column to it) is undone by restoring the snapshot, which also reverts every later command and so needs `cascade`. If dropping fails when the undo runs (say a later command indexed the new column), TUD restores the snapshot instead, if it still has one. An additive undo whose tables or columns later commands wrote rows to also needs `cascade`, since those rows go with them; `--dry-run` (`dry_run` in the API) lists them first.

`tud history` shows what each command cost in tokens and which can no longer be undone.


## The cache

![A terminal session: the same question is asked twice, taking 4.1 seconds the first time and 0.05 seconds when answered from the cache; tud cache lists the saved answers and what they depend on, and tud cache clear forgets one.](docs/demo-cache.gif)

TUD remembers work the model did and reuses it while nothing it depended on has changed, so repeating a request costs no model call:

- **Answers.** A repeated `select` (or a free-form question that changed nothing) reuses the SQL the model wrote. That SQL runs again every time, so new rows show up; the answer only has to be worked out again when the tables it reads change shape. If the model looked at rows to work out its answer (say, to find the newest customer), the answer also expires when those tables' rows change. Requests that differ only in spacing or a trailing `?` count as the same.
- **File layouts.** A CSV or TSV with exactly the same header as one organized before (`orders_jan.csv`, then `orders_feb.csv`) is loaded into the same table with the same column mapping, without the model. Loads that also changed rows with SQL, or filled a column with a constant (often taken from the file name), aren't reused.

An entry also expires when the system prompt, the database description or the saved notes change, when it gets older than 30 days, and when you `correct` the answer it gave. Undoing a change counts as a change.

```console
$ tud cache                     # entries, what they depend on, and whether they still hold
$ tud cache clear               # forget everything (also: tud cache expire)
$ tud cache clear 4 7           # forget entries 4 and 7
$ tud cache clear --match smith # forget entries whose request mentions smith
$ tud cache prune               # forget only the entries that no longer hold
$ tud --no-cache select '...'   # ask the model anyway; its answer replaces the saved one
```

The limits live in `.tud/config.toml`:

```toml
[cache]
enabled = true
max_age_days = 30     # 0: no age limit
max_entries = 1000    # least recently used go first
```

Agents can use `tud cli cache list|clear|prune` for the same in JSON. Changes made to the database file outside TUD aren't tracked; run `tud cache clear` after those.

## Optimising

![A terminal session: tud optimise lists the queries that read a whole table or sort, asks the model for index ideas, tests six indexes against the queries with before and after timings and plans, keeps four and creates them.](docs/demo-optimise.gif)

`tud optimise` (or `optimize`) looks for indexes that would make the queries this database actually gets faster:

1. It gathers the common queries from the cache (an answer reused often counts for more) and from the history of `select`s, including SQL you typed yourself.
2. It reads SQLite's plan for each and reports the ones that read a whole table or sort.
3. The model gets the schema, row counts, existing indexes and those queries with their plans, may look at the data (for example, how selective a column is), and suggests indexes, and possibly new tables.
4. TUD tests every suggested index for real: it creates it, compares each affected query's plan and timing before and after, and drops it again. Each one is measured on top of those already accepted, so it has to beat them, not just the bare table. Only indexes that avoid a scan or sort, or clearly speed up a slow query, are kept. `UNIQUE` indexes are refused, since they change which rows can be stored.

```console
$ tud optimise
tud:   #1 (run 3x, 23.7 ms) SELECT * FROM orders WHERE customer = 'c7': SCAN orders
Indexes
  ✓ CREATE INDEX idx_orders_customer ON orders(customer)
      #1: 23.7 ms → 0.5 ms; SCAN orders → SEARCH orders USING INDEX idx_orders_customer (customer=?)
  ✗ CREATE INDEX idx_orders_note ON orders(note)
      not kept: SQLite didn't use it to avoid a scan or sort, and no query got faster
Create 1 index(es)? [y/N] y
Created idx_orders_customer (undo with `tud undo 6`)
```

`--yes` creates them without asking and `--dry-run` only reports. Creating them is one operation, so `tud undo` removes them again. Suggested new tables (a summary of a large table, a lookup table) are only shown as ideas: a derived table would go stale as the data changes. Adding an index doesn't expire cached answers, since it changes how fast a query runs, not what it returns.
