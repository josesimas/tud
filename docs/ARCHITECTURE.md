# TUD architecture

TUD is one executable. Six front ends drive the same command layer, which decides for each
request whether it can be answered directly (plain SQL, the cache, a remembered file layout) or
needs the agent. The agent talks to a model through a provider and works on the database only
through its tools, inside an operation that the store can undo.

```mermaid
flowchart TB
    person(["Person"])
    agentic(["Script or agent"])

    subgraph fronts["Front ends"]
        direction LR
        args["Command line<br/><code>tud select …</code><br/>main.rs"]
        repl["Interpreter<br/><code>tud -i</code><br/>repl.rs"]
        tui["Full-screen UI<br/><code>tud tui</code><br/>tui/"]
        jcli["JSON commands<br/><code>tud cli …</code><br/>cli.rs"]
        http["HTTP API<br/><code>tud serve</code><br/>server.rs"]
        mcp["MCP server<br/><code>tud mcp</code> · <code>/mcp</code><br/>mcp.rs"]
    end
    service["Service<br/>service.rs<br/>commands as JSON in, JSON out,<br/>one at a time"]

    person --> args & repl & tui
    agentic --> jcli & args & http & mcp
    http --> mcp
    http & mcp --> service

    subgraph core["Command layer (main.rs)"]
        direction LR
        cmds["insert · load · select · delete · correct · free-form<br/>organize · history · undo · cache · optimise · init<br/>prepare (servers only)"]
        direct["Direct SQL<br/>(no model)"]
    end

    args & repl & service --> cmds
    cmds --> direct

    subgraph reuse["Reuse"]
        cache["Cache<br/>cache.rs<br/>answers + file layouts,<br/>expiry by schema, data versions,<br/>prompt, age, correct"]
        opt["Optimiser<br/>optimise.rs<br/>workload from cache + history,<br/>query plans, index trials"]
    end

    cmds --> cache
    cmds --> opt
    tui --> cache

    subgraph agentbox["Agent (agent/)"]
        loop["Tool loop<br/>mod.rs"]
        tools["Tools<br/>tools.rs<br/>describe_schema · sql_query · sql_execute<br/>read_blob · bulk_load · mark_blob · catalog · notes<br/>list/undo operations · return_query · reply<br/>propose_optimisations · return_plan · refuse_plan"]
        prompt["System prompt<br/>prompts/system.md<br/>or ./system.md<br/>+ prompts/prepare.md for prepare"]
        loop --> tools
        prompt --> loop
    end

    cmds -- "miss, or a change" --> loop
    opt -- "ideas" --> loop

    subgraph models["Models (llm/)"]
        prov["Provider trait<br/>mod.rs · retries · model listing"]
        anth["Anthropic<br/>anthropic.rs"]
        oai["OpenAI-compatible<br/>openai.rs<br/>OpenAI · Ollama · OpenCode · OpenRouter"]
        prov --> anth & oai
    end

    loop <--> prov
    anth <--> claude[("Claude API")]
    oai <--> others[("Other model APIs<br/>or a local server")]

    subgraph settings["Settings"]
        cfg["Workspace config<br/>config.rs<br/>.tud/config.toml<br/>login · llm · cache"]
        logins["Model logins<br/>logins.rs<br/>~/.tud/logins.toml"]
        keychain[("OS keychain<br/>API keys")]
        logins --> keychain
    end

    cmds --> cfg
    cfg --> logins
    logins -- "resolved model" --> prov
    tui & jcli --> logins

    subgraph storebox["Store (store.rs)"]
        guard["Guard<br/>SQLite authorizer:<br/>no writes to _tud_*,<br/>no ATTACH / triggers"]
        ops["Operations<br/>one transaction each,<br/>session changeset,<br/>snapshot on schema change"]
        db[("SQLite database<br/>user tables<br/>+ _tud_meta · _tud_blobs · _tud_ops<br/>_tud_journal · _tud_catalog · _tud_notes<br/>_tud_table_versions · _tud_cache")]
        snaps[(".tud/snapshots/")]
        guard --> db
        ops --> db
        ops --> snaps
    end

    tools --> guard
    tools --> ops
    direct --> guard
    cmds --> ops
    cache --> db
    opt --> ops
    tui & jcli --> ops

    render["Output<br/>render.rs · progress.rs<br/>table · CSV · TSV · JSON · XML"]
    cmds --> render
```

## The parts

| Part | Files | What it does |
|---|---|---|
| Command line | `main.rs` | Parses arguments with clap and runs one command. |
| Interpreter | `repl.rs` | `tud -i`: a prompt where each line is a command; also runs piped lines. |
| JSON commands | `cli.rs` | `tud cli`: status, logins, model, providers, history, undo, cache. JSON when piped, JSON errors, exit codes 0/1/2/3. |
| Full-screen UI | `tui/` | `tud tui`: Overview, Logins, History and Cache tabs (ratatui). Uses the same code as the commands, in-process. |
| HTTP API | `server.rs` | `tud serve`: each command is a path that takes and returns JSON; MCP is at `/mcp`. Checks the token and the `Origin` of every request. Plain HTTP on a few threads (tiny_http). |
| MCP server | `mcp.rs` | The commands as tools for agents, as JSON-RPC over standard input and output (`tud mcp`) or over HTTP. |
| Service | `service.rs` | What both servers call: the commands by name with JSON arguments and their JSON Schemas. Runs them one at a time with their output captured instead of printed, confines `load` to a folder, and caps rows for agents. |
| Command layer | `main.rs` (`App`) | Decides how to serve each request: direct SQL, the cache, remembered layouts, or the agent. Organizes pending inserts first, and records every command as an operation. |
| Cache | `cache.rs` | Answers (the model's final SQL, rerun on each use) and file layouts (how a CSV header was loaded). Entries expire when the tables they read change shape, when rows they were worked out from change, when the instructions change, with age, or on `correct`. |
| Optimiser | `optimise.rs` | Collects the common queries from the cache and history, asks the model for index ideas, tests each index against the queries' plans and timings, and offers only those that help. |
| Agent | `agent/` | Sends the request, schema and pending inserts to the model, runs the tools it calls inside the operation, and stops at `reply`, `return_query` or `propose_optimisations` (for `prepare`: `return_plan` or `refuse_plan`, checked in `agent/plan.rs`). |
| Prepare | `prepare.rs` | The `prepare` command: reads and checks a brief about one HTTP endpoint, lays it out for the model, and turns the agent's outcome into a plan (committed) or a refusal (rolled back). |
| Models | `llm/` | One `Provider` trait with an Anthropic backend and an OpenAI-compatible one (OpenAI, Ollama, OpenCode, OpenRouter). Retries, and listing a provider's models. |
| Settings | `config.rs`, `logins.rs` | The database's `.tud/config.toml` (which login, an own model, cache limits) and the person's logins in `~/.tud/logins.toml`, with keys in the OS keychain. |
| Store | `store.rs` | The SQLite database. The guard (an authorizer) keeps the agent away from TUD's own tables. Each operation is one transaction recorded as a session changeset (and a snapshot when the schema changes), so any operation can be undone. Commits record which tables' rows changed, for the cache. |
| Output | `render.rs`, `progress.rs` | Query results as a table, CSV, TSV, JSON, XML or an Excel workbook; progress lines for large files. |

## A request's path

1. A front end turns input into a command.
2. Pending inserts are organized first: files whose header matches a remembered layout are loaded without the model, the rest go to the agent.
3. Valid read-only SQL runs directly. Otherwise the cache is checked; a valid answer's SQL is rerun.
4. On a miss, the agent works inside an operation: it reads the schema, queries, changes data through the guard, and finishes with an answer.
5. The operation commits (or rolls back on failure), the answer is shown, and a reusable answer is saved in the cache.

## Preparing an endpoint

`prepare` serves a different kind of caller: a backend that answers HTTP endpoints from this database and runs the SQL itself, on its own connection to the same file. TUD only compiles. The command is offered by the servers (`POST /prepare`, the MCP tool `prepare`), not on the command line.

```mermaid
flowchart LR
    brief["Brief<br/>route · sample · hints (untrusted)<br/>params · policy · rules · related · extend"]
    agent["Agent, mode Prepare<br/>describe_schema · sql_query<br/>sql_execute (schema only) · update_catalog"]
    check["check_plan<br/>agent/plan.rs + Store::check_step"]
    plan["Plan<br/>steps · input · output · tables<br/>op_id · ddl"]
    refuse["Refusal<br/>reason · message · same_as"]

    brief --> agent
    agent -- "return_plan" --> check
    check -- "rejected: the error goes back" --> agent
    check -- "accepted: commit" --> plan
    agent -- "refuse_plan: roll back" --> refuse
```

1. `service.rs` reads the brief and `prepare.rs` validates it (the method, the path, the parameter names). What came from the client (`route`, `sample`, `hints`) is given to the model as one JSON document inside `<endpoint>`, with `<` and `>` escaped so it can't close the tag; `prompts/prepare.md`, sent with it, says it is data.
2. The agent runs in one mutating operation (verb `prepare`, input the route). Its tools are a subset: no blobs, no undo, no notes, no `reply` and no `return_query`. Its `sql_execute` goes through `Op::execute_schema`, which undoes a call that changed any row, so the sample can't end up stored and an instruction hidden in it can't rewrite or delete rows. It can still alter or drop a table: that is what the operation's snapshot and the caller's own check of `ddl` are for.
3. `return_plan` is checked before it is accepted, and the error is returned to the model so it can try again within the loop. Each step is prepared, not run, by `Store::check_step` under the guard: it must be exactly one statement that fits the current schema (including tables made earlier in this operation), must not change the schema, and can't touch `_tud_*` tables or use transaction control because the guard denies those. Every parameter must be `:name` with the name in `params`; `?`, `?1`, `@name` and `$name` are rejected. A step that expects rows must return columns. A step's `otherwise` (what the call answers instead of 404 when the step finds no row) is `{status: 409, message}` only, on a step with `expect: one` after one with `expect: one` and no `otherwise`, with a message of one plain line of at most 120 characters and no value in it; the backend checks it again and decides. `output.body` may refer only to steps that exist, and `input` may not declare an `auth_` property.
4. `tables.reads` and `tables.writes` come from the authorizer while the steps are prepared (as `tables_read_by` does for cached answers), never from the model. A table the plan writes is listed under `writes` only.
5. A plan commits the operation with a summary naming the route, and the answer carries its id and the schema statements it ran. The plan is checked once more just before the commit. A refusal, a model that only talks, an error or running out of turns rolls the operation back, so no schema change is left behind. Plans never enter the cache.

What TUD does not check, because the caller's verifier does: that owned rows are stamped and filtered with `:auth_user`, that a read route only reads, and that an extension is additive. The prompt asks for all three.
