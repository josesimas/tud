# TUD - The Universal Database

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
$ tud select 'all employees'
1, "Bob Smith"
2, "Mary Gaugin"
3, "George Finch"
4, 'Gary Smith'
```

Delete data:

```console
$ tud delete 'employee with Smith surname'
Deleted employees Bob Smith and Gary Smith
$ tud correct 'I meant to delete only Bob Smith'
Corrected, Gary Smith was undeleted
```

### Other options

Add data from a file:

```console
$ tud insert employees.csv
Inserted
```

Select data to a file:

```console
$ tud select 'all employees with surname Smith', smiths.csv
Saved
```

The examples above have a verb for every interaction but even that is optional. You can simple write what you want and TUD will strive to do the right thing. TUD also accepts SQL even if it is incorrect and it will tell you if it can't process it. The database is a Sqlite database that is created in place. It contains your data and metadata about the whole process.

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

The implementation plan is in [docs/PLAN.md](docs/PLAN.md).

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

`tud prompt dump` writes the built-in system prompt to `./system.md`; edit it and TUD uses it instead.

## Housekeeping commands

```console
$ tud organize          # organize pending inserts now (otherwise it happens on the next command)
$ tud history           # recent operations
$ tud undo 5            # revert operation 5 without involving the LLM
$ tud --explain select 'all employees'   # also show the SQL that ran
$ tud -v delete '...'   # show every tool call the agent makes
```

Every command runs in one transaction and is journaled as a SQLite session changeset, so any data change can be reverted precisely. Commands that change the schema also keep a snapshot in `.tud/snapshots/`.

