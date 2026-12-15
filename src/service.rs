//! The commands a server offers, shared by the HTTP API and MCP. Each has a name, takes a JSON
//! object and gives one back: rows as `columns` and `rows`, anything said as `tud_message`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::agent::Mode;
use crate::config::{CONFIG_FILE, Config, LlmConfig, ProviderKind, TUD_DIR, Workspace};
use crate::logins::Logins;
use crate::store::{Retention, Store, value_to_json};
use crate::usage::{Budget, Gate, Meter, Stop, budget_schema};
use crate::{App, Cli, Reply, Setup, cli, excel, pdf, prepare};

/// The database file of every database a server for many holds.
pub const HOSTED_DB: &str = "db.sqlite";

/// What a server for many databases (`tud serve --root`) decides for all of them: the model
/// comes from here, never from a database's folder or anyone's logins.
pub struct Hosted {
    /// With its key already read.
    pub llm: LlmConfig,
    /// A model for `prepare`, if not `llm`'s.
    pub prepare_model: Option<String>,
    /// The model a `prepare` runs on when the host asks for the failover attempt; None: there
    /// is none, and such a request is refused.
    pub failover_model: Option<String>,
    /// The cap on model work in flight, shared by every database.
    pub gate: Arc<Gate>,
    /// How much history every database keeps; a database's own config can't change it.
    pub retention: Retention,
    /// How long the work of one command may take.
    pub limits: Limits,
}

/// How long the work a server for many databases does for one command may take: every SQL
/// statement a model's tool runs is interrupted at its limit or at the command's deadline,
/// whichever is first, and no command's deadline is later than `max_deadline`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// One statement of a compilation's tools, on its scratch copy.
    pub compile_statement: std::time::Duration,
    /// One statement of a question (`select`), on the app's file.
    pub select_statement: std::time::Duration,
    /// The latest any command's deadline may be, whatever its budget says, or when it sends
    /// none.
    pub max_deadline: std::time::Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            compile_statement: std::time::Duration::from_secs(2),
            select_statement: std::time::Duration::from_secs(5),
            max_deadline: std::time::Duration::from_secs(300),
        }
    }
}

/// The most bytes one value may have on a compilation's scratch copy (its seed is at most
/// 16 MiB and its values are made up): `zeroblob`, `randomblob` or `printf` can't make more.
pub const COMPILE_VALUE_BYTES: i32 = 1 << 20;

/// The same on the app's file for a question: room for any value an app's row holds.
pub const SELECT_VALUE_BYTES: i32 = 16 << 20;

/// The database in one folder, and the options every command runs with.
pub struct Service {
    dir: PathBuf,
    /// Whether that folder is also the process's, so relative paths can stay as given (and
    /// files keep the names they would have on the command line).
    here: bool,
    verbose: bool,
    explain: bool,
    no_cache: bool,
    no_organize: bool,
    /// Commands run one at a time: each is a transaction that may wait on the model, and
    /// SQLite has one writer.
    lock: Mutex<()>,
    /// Where the logins are, when not in the user's home (tests).
    logins_file: Option<PathBuf>,
    /// Set when one server holds many databases; see `Hosted`.
    hosted: Option<Arc<Hosted>>,
    /// A compilation's scratch copy: a seed database someone else made, opened as untrusted,
    /// thrown away afterwards, so it keeps no snapshots.
    scratch: bool,
    /// Whose database it is (its folder): the key of the cap on model slots per app.
    tenant: String,
    /// Commands waiting for their turn on this database (a server for many databases).
    waiting: std::sync::atomic::AtomicUsize,
    /// A scripted model for the next command that needs one.
    #[cfg(test)]
    model: Mutex<Option<Box<dyn crate::llm::Provider + Send>>>,
}

/// What depends on who is asking rather than on the command.
#[derive(Default)]
pub struct Caller {
    /// `load` reads files only from inside this folder. None: from anywhere.
    pub files: Option<PathBuf>,
    /// The most rows a query gives back unless it sets `limit` itself. None: all of them.
    pub default_limit: Option<usize>,
    /// A model key sent with the request, used for it alone (hosted databases only).
    pub own_model: Option<OwnModel>,
    /// The most bytes the database file may grow to in this request (hosted databases only).
    pub max_db_bytes: Option<u64>,
    /// A `prepare` on the server's failover model rather than its compile model (hosted
    /// databases only; never with `own_model`).
    pub failover: bool,
}

/// A model key that came with one request (`X-Model-Key`). It is used for that request and
/// never written anywhere.
pub struct OwnModel {
    pub key: String,
    /// None: the server's provider.
    pub provider: Option<ProviderKind>,
    /// None: the server's model, or the provider's usual one.
    pub model: Option<String>,
}

/// A command that didn't work: an HTTP status and `{"error": ..., "tud_message"?: [...]}`.
#[derive(Debug)]
pub struct Failure {
    pub status: u16,
    pub body: Value,
}

impl Failure {
    pub fn new(status: u16, message: impl Into<String>) -> Failure {
        Failure {
            status,
            body: json!({ "error": message.into() }),
        }
    }

    fn bad(message: impl Into<String>) -> Failure {
        Failure::new(400, message)
    }

    /// A command that ran and failed. As in `tud cli`, "no ..." means there is no such thing.
    fn failed(e: &anyhow::Error) -> Failure {
        let message = format!("{e:#}");
        let status = if message.starts_with("no ") { 404 } else { 500 };
        Failure::new(status, message)
    }

    #[cfg(test)]
    pub fn message(&self) -> &str {
        self.body["error"].as_str().unwrap_or("failed")
    }
}

/// A command as the servers present it.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// It only reads (also: it answers to GET).
    pub read_only: bool,
    /// It can remove data.
    pub destructive: bool,
    /// The JSON Schema of its arguments.
    pub schema: fn() -> Value,
}

const REQUEST: &str = "What you want, in plain words or as SQL (SQLite's dialect).";

fn ask_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "request": { "type": "string", "description": REQUEST },
            "limit": {
                "type": "integer", "minimum": 1,
                "description": "The most rows to return. More than that sets `truncated`."
            },
            "explain": {
                "type": "boolean",
                "description": "Also return the SQL that ran, as `sql`."
            },
            "no_cache": {
                "type": "boolean",
                "description": "Ask the model even if an earlier answer could be reused."
            },
            "read_only": {
                "type": "boolean",
                "description": "Change nothing, even if the request asks to: `query` answers as \
                                `select` would, and `delete` and `correct` are refused."
            },
            "budget": budget_schema()
        },
        "required": ["request"],
        "additionalProperties": false
    })
}

fn nothing_schema() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

fn budget_only_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "budget": budget_schema() },
        "additionalProperties": false
    })
}

/// The commands that may ask the model, and so take a `budget`.
const USES_MODEL: &[&str] = &[
    "select", "query", "delete", "correct", "organize", "load", "prepare",
];

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "status",
        description: "The database being served: its name and description, its tables with \
                      their row counts, how many inserts are waiting to be organized, and the \
                      model in use. Call this first to see what data there is.",
        read_only: true,
        destructive: false,
        schema: nothing_schema,
    },
    Tool {
        name: "select",
        description: "Ask for data, in plain words (\"all employees with surname Smith\") or as \
                      SQL. Returns `columns` and `rows`, or a `tud_message` when the answer is \
                      in words. The data itself is not changed; inserts still waiting are \
                      organized into tables first.",
        read_only: true,
        destructive: false,
        schema: ask_schema,
    },
    Tool {
        name: "query",
        description: "Any request, in plain words or as SQL, when none of the other commands \
                      fits: a question, or a change such as \"record an order by Mary for Acme \
                      of 3 widgets\". It may create tables and change data; every change is one \
                      operation that `undo` can revert.",
        read_only: false,
        destructive: true,
        schema: ask_schema,
    },
    Tool {
        name: "insert",
        description: "Store data without saying where it goes: TUD works out the tables. Give \
                      `text` (\"Bob Smith joined sales today\"), or a file as `name` with \
                      `content` (CSV, TSV, JSON or plain text) or with `content_base64` (also \
                      Excel/OpenDocument spreadsheets and PDFs). It is organized into tables on \
                      the next command, or now with `organize`.",
        read_only: false,
        destructive: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "The data, in words." },
                    "name": {
                        "type": "string",
                        "description": "A file name, such as employees.csv; its extension says what the content is."
                    },
                    "content": { "type": "string", "description": "The file's text." },
                    "content_base64": {
                        "type": "string",
                        "description": "The file's bytes in base64, instead of `content`."
                    }
                },
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "load",
        description: "Load files that are on the machine TUD runs on, and organize them into \
                      tables now: CSV, TSV, JSON, spreadsheets and PDFs, or every such file in a \
                      folder. Files already loaded with the same content are skipped.",
        read_only: false,
        destructive: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array", "items": { "type": "string" }, "minItems": 1,
                        "description": "Files or folders; relative paths start at the database's folder."
                    },
                    "recursive": { "type": "boolean", "description": "Also load files in subfolders." },
                    "batch": {
                        "type": "integer", "minimum": 1,
                        "description": "How many files the model organizes at a time (default 8)."
                    },
                    "budget": budget_schema()
                },
                "required": ["paths"],
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "delete",
        description: "Delete data, described in plain words or as SQL (\"employee Bob Smith\"). \
                      The reply says what was deleted; `undo` or `correct` brings it back.",
        read_only: false,
        destructive: true,
        schema: ask_schema,
    },
    Tool {
        name: "correct",
        description: "Fix the result of an earlier command, in plain words (\"I meant to delete \
                      only Bob Smith\").",
        read_only: false,
        destructive: true,
        schema: ask_schema,
    },
    Tool {
        name: "organize",
        description: "Organize the inserts that are still waiting into tables now, rather than \
                      on the next command.",
        read_only: false,
        destructive: false,
        schema: budget_only_schema,
    },
    Tool {
        name: "history",
        description: "Recent operations, newest first, each with the id that `undo` takes.",
        read_only: true,
        destructive: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "description": "How many (default 20)." },
                    "after_id": { "type": "integer", "description": "Only operations with a larger id." }
                },
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "undo",
        description: "Revert one operation by its id (see `history`), exactly and without the \
                      model. Undoing a change to the tables themselves needs `cascade`, which \
                      also reverts every later operation.",
        read_only: false,
        destructive: true,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "The operation to undo." },
                    "cascade": {
                        "type": "boolean",
                        "description": "Allow an undo that also reverts later operations (a \
                                        snapshot restore) or drops rows they wrote (an additive \
                                        undo)."
                    },
                    "dry_run": {
                        "type": "boolean",
                        "description": "Change nothing: say how it would be undone and what would \
                                        be lost."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "prepare",
        description: "For a backend that serves HTTP endpoints from this database: compile one \
                      endpoint into a plan. TUD creates or extends the tables the endpoint needs \
                      (one operation, which `undo` can revert) and returns SQL `steps` that bind \
                      the named parameters in `params` (`:title`, `:auth_user`), the `input` \
                      schemas, the `output` mapping and the `tables` the steps read and write. \
                      The steps are checked against the schema but never run here: the caller \
                      runs them itself with real values. The answer is `outcome: plan`, or \
                      `outcome: refuse` with a `reason` (ambiguous, duplicate, unsupported), in \
                      which case nothing was changed.",
        read_only: false,
        // Its agent can alter tables, and so drop a column.
        destructive: true,
        schema: || {
            let mut schema = prepare::schema();
            schema["properties"]["budget"] = budget_schema();
            schema
        },
    },
];

pub fn tool(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    request: String,
    limit: Option<usize>,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    no_cache: bool,
    #[serde(default)]
    read_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Insert {
    text: Option<String>,
    name: Option<String>,
    content: Option<String>,
    content_base64: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Load {
    paths: Vec<String>,
    #[serde(default)]
    recursive: bool,
    batch: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    limit: Option<usize>,
    after_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Undo {
    id: i64,
    #[serde(default)]
    cascade: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

/// Takes `budget` off a command's arguments, so the rest reads as before.
fn take_budget(args: &Value) -> Result<(Value, Budget), Failure> {
    let mut args = match args {
        Value::Null => json!({}),
        other => other.clone(),
    };
    let budget = match args.as_object_mut().and_then(|a| a.remove("budget")) {
        None | Some(Value::Null) => Budget::default(),
        Some(b) => serde_json::from_value(b)
            .map_err(|e| Failure::bad(format!("bad arguments: `budget`: {e}")))?,
    };
    Ok((args, budget))
}

/// Reads a command's arguments; none at all is the same as `{}`.
fn parse<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, Failure> {
    let args = match args {
        Value::Null => json!({}),
        other => other.clone(),
    };
    serde_json::from_value(args).map_err(|e| Failure::bad(format!("bad arguments: {e}")))
}

impl Service {
    /// Serves the database in the current folder, after moving to `dir` if one is given: file
    /// names in requests then mean what they would on the command line there.
    pub fn at(dir: Option<&Path>, cli: &Cli) -> Result<Service> {
        if let Some(dir) = dir {
            std::env::set_current_dir(dir)
                .with_context(|| format!("can't go to {}", dir.display()))?;
        }
        Service::new(&std::env::current_dir()?, cli)
    }

    /// Serves the database in (or above) `dir` with the options given on the command line.
    fn new(dir: &Path, cli: &Cli) -> Result<Service> {
        let dir = canonical(dir).with_context(|| format!("no folder named {}", dir.display()))?;
        let here = std::env::current_dir()
            .and_then(|cwd| canonical(&cwd))
            .is_ok_and(|cwd| cwd == dir);
        Ok(Service {
            dir,
            here,
            verbose: cli.verbose,
            explain: cli.explain,
            no_cache: cli.no_cache,
            no_organize: cli.no_organize,
            lock: Mutex::new(()),
            logins_file: None,
            hosted: None,
            scratch: false,
            tenant: String::new(),
            waiting: Default::default(),
            #[cfg(test)]
            model: Mutex::new(None),
        })
    }

    /// The database in `dir`, for a server that holds many. Nothing about it comes from the
    /// process: not the working directory, not the options it was started with.
    pub fn hosted(dir: PathBuf, hosted: Arc<Hosted>) -> Service {
        let tenant = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Service {
            dir,
            here: false,
            // Telling each tool call would put requests and rows in the server's log.
            verbose: false,
            explain: false,
            no_cache: false,
            no_organize: false,
            lock: Mutex::new(()),
            logins_file: None,
            hosted: Some(hosted),
            scratch: false,
            tenant,
            waiting: Default::default(),
            #[cfg(test)]
            model: Mutex::new(None),
        }
    }

    /// The scratch database of one compilation, in `dir`, for a server that holds many: as
    /// `hosted`, but its file is the seed the backend sent, so it is opened as untrusted and
    /// no snapshot is taken of it (the whole folder is thrown away afterwards).
    /// `folder` is the app's, whose slots the compilation counts against.
    pub fn scratch(dir: PathBuf, hosted: Arc<Hosted>, folder: &str) -> Service {
        Service {
            scratch: true,
            tenant: folder.to_string(),
            ..Service::hosted(dir, hosted)
        }
    }

    /// Makes a hosted database in `dir`, named `name`: `db.sqlite` and `.tud/config.toml`.
    pub fn init_hosted(dir: &Path, name: &str, description: &str) -> Result<Value, Failure> {
        if dir.join(TUD_DIR).join(CONFIG_FILE).exists() {
            return Err(Failure::new(
                409,
                format!("there is already a database in {name}"),
            ));
        }
        let made = || -> Result<()> {
            std::fs::create_dir_all(dir)?;
            let ws = Workspace::create(
                dir,
                Config {
                    db: HOSTED_DB.into(),
                    login: None,
                    llm: None,
                    cache: Default::default(),
                },
            )?;
            let store = crate::Store::open(&ws.db_path(), ws.snapshot_dir())?;
            store.init(name, description)
        };
        made().map_err(|e| Failure::failed(&e))?;
        Ok(json!({ "database": { "name": name, "description": description } }))
    }

    /// Waits up to `bound` for the command running on this database, if one is, and holds
    /// the next one back while the guard lives. None if it is still running at the bound.
    /// (`status` and `history` don't take turns, so they aren't waited for; they take
    /// milliseconds.)
    pub fn wait_idle(&self, bound: std::time::Duration) -> Option<std::sync::MutexGuard<'_, ()>> {
        let until = std::time::Instant::now() + bound;
        loop {
            match self.lock.try_lock() {
                Ok(guard) => return Some(guard),
                Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
                Err(_) if std::time::Instant::now() >= until => return None,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The database this serves. A hosted one is its folder's alone: no folder above it is
    /// looked at, its file is always `db.sqlite`, and the folder's config can't choose a model.
    fn workspace(&self) -> Result<Workspace> {
        if self.hosted.is_none() {
            return Workspace::discover(&self.dir);
        }
        if !self.dir.join(TUD_DIR).join(CONFIG_FILE).is_file() {
            let name = self.dir.file_name().unwrap_or_default().to_string_lossy();
            bail!("no database named {name}");
        }
        let cache = Workspace::load(&self.dir)
            .map(|ws| ws.config.cache)
            .unwrap_or_default();
        Ok(Workspace {
            root: self.dir.clone(),
            config: Config {
                db: HOSTED_DB.into(),
                login: None,
                llm: None,
                cache,
            },
        })
    }

    /// The name of the database here, if there is one.
    pub fn database(&self) -> Result<String> {
        let ws = self.workspace()?;
        let store = crate::Store::open(&ws.db_path(), ws.snapshot_dir())?;
        Ok(store.meta("name")?.unwrap_or_else(|| "?".into()))
    }

    /// A scripted model for the next command that asks one.
    #[cfg(test)]
    pub fn script(&self, model: Box<dyn crate::llm::Provider + Send>) {
        *self.model.lock().unwrap() = Some(model);
    }

    /// What one command runs with beyond its arguments: for a hosted database, the server's
    /// model (or the one whose key came with the request) and its built-in prompt.
    fn setup(&self, command: &str, caller: &Caller, budget: Budget, read_only: bool) -> Setup {
        let Some(h) = &self.hosted else {
            return Setup {
                read_only,
                meter: Meter::new(budget, None),
                ..Setup::default()
            };
        };
        let mut llm = h.llm.clone();
        if let (Some(model), "prepare") = (&h.prepare_model, command) {
            llm.model = model.clone();
        }
        if let (true, Some(model), "prepare", None) = (
            caller.failover,
            &h.failover_model,
            command,
            &caller.own_model,
        ) {
            llm.model = model.clone();
        }
        if let Some(own) = &caller.own_model {
            if let Some(provider) = own.provider.filter(|p| *p != llm.provider) {
                llm = LlmConfig::defaults(provider);
                // The key is the request's; nothing else is looked for.
                llm.api_key_env = String::new();
            }
            llm.key = Some(own.key.clone());
            if let Some(model) = &own.model {
                llm.model = model.clone();
            }
        }
        // No command runs past the server's ceiling, whatever its budget says or if it says
        // nothing.
        let mut budget = budget;
        let ceiling = h.limits.max_deadline.as_millis() as u64;
        budget.deadline_ms = Some(budget.deadline_ms.unwrap_or(ceiling).min(ceiling));
        let compiling = command == "prepare";
        let mut retention = h.retention;
        if self.scratch {
            // Any database is over a limit of one byte, so none is copied.
            retention.max_snapshot_bytes = 1;
        }
        Setup {
            llm: Some(llm),
            builtin_prompt: true,
            read_only,
            quiet: true,
            retention: Some(retention),
            max_db_bytes: caller.max_db_bytes,
            reserve_users: true,
            untrusted: self.scratch,
            // A question of an app's database leaves its file as it was: no history, no cache.
            unrecorded: read_only,
            statement_limit: Some(match compiling {
                true => h.limits.compile_statement,
                false => h.limits.select_statement,
            }),
            value_bytes: Some(match compiling {
                true => COMPILE_VALUE_BYTES,
                false => SELECT_VALUE_BYTES,
            }),
            meter: Meter::new(budget, Some(h.gate.clone())).for_app(&self.tenant),
        }
    }

    /// Runs the command called `name`.
    pub fn call(&self, name: &str, args: &Value, caller: &Caller) -> Result<Value, Failure> {
        if !args.is_object() && !args.is_null() {
            return Err(Failure::bad("the arguments must be a JSON object"));
        }
        let (args, budget) = match USES_MODEL.contains(&name) {
            true => take_budget(args)?,
            false => (args.clone(), Budget::default()),
        };
        let args = &args;
        let setup = || self.setup(name, caller, budget, false);
        match name {
            "status" => {
                parse::<Nothing>(args)?;
                let mut out = self.managed(cli::status)?;
                if out["database"].is_object()
                    && let Ok(ws) = self.workspace()
                {
                    let store = Store::open(&ws.db_path(), ws.snapshot_dir());
                    let sizes = store.and_then(|s| s.sizes(&ws.db_path()));
                    out["database"]["sizes"] = sizes.map_err(|e| Failure::failed(&e))?;
                }
                if let Some(h) = &self.hosted {
                    hosted_status(&mut out, h);
                }
                Ok(out)
            }
            "history" => {
                let a: History = parse(args)?;
                let limit = a.limit.unwrap_or(20);
                let mut out = self.managed(|ctx| cli::history(ctx, limit, a.after_id))?;
                self.add_costs(&mut out, limit)
                    .map_err(|e| Failure::failed(&e))?;
                Ok(out)
            }
            "select" => self.ask(Mode::Select, args, caller, budget),
            "query" => self.ask(Mode::Free, args, caller, budget),
            "delete" => self.ask(Mode::Delete, args, caller, budget),
            "correct" => self.ask(Mode::Correct, args, caller, budget),
            "prepare" => self.prepare(parse(args)?, setup()),
            "insert" => self.insert(parse(args)?, setup()),
            "load" if self.hosted.is_some() => Err(Failure::new(
                403,
                "`load` reads files on the server and is off here",
            )),
            "load" => self.load(parse(args)?, caller, setup()),
            "organize" => {
                parse::<Nothing>(args)?;
                self.run(&self.cli(false, false), None, setup(), |app| {
                    if !app.organize(true)? {
                        app.say("Nothing to organize");
                    }
                    Ok(())
                })
            }
            "undo" if parse::<Undo>(args)?.dry_run => {
                let a: Undo = parse(args)?;
                let preview = std::cell::Cell::new(None);
                self.run(&self.cli(false, false), None, setup(), |app| {
                    preview.set(Some(app.store.undo_preview(a.id)?));
                    Ok(())
                })?;
                let mut out = preview.into_inner().unwrap_or_default();
                out["dry_run"] = true.into();
                Ok(out)
            }
            "undo" => {
                let a: Undo = parse(args)?;
                let mut out = self.run(&self.cli(false, false), None, setup(), |app| {
                    app.say(crate::capitalize(&app.store.undo(a.id, a.cascade)?));
                    Ok(())
                })?;
                out["undone"] = a.id.into();
                Ok(out)
            }
            _ => Err(Failure::new(404, format!("no command named {name}"))),
        }
    }

    /// The options of one command, as if they had come from the command line.
    fn cli(&self, explain: bool, no_cache: bool) -> Cli {
        Cli {
            interpreter: false,
            verbose: self.verbose,
            explain: self.explain || explain,
            no_organize: self.no_organize,
            output: None,
            format: None,
            json: false,
            xml: false,
            no_cache: self.no_cache || no_cache,
            cmd: None,
        }
    }

    /// Runs a command with its output captured, one at a time. What the model cost comes
    /// back as `usage`, also with a failure.
    fn run(
        &self,
        cli: &Cli,
        max_rows: Option<usize>,
        setup: Setup,
        work: impl FnOnce(&App) -> Result<()>,
    ) -> Result<Value, Failure> {
        // A command that panicked has rolled back; the next one can go ahead.
        let _one_at_a_time = self.turn(&setup)?;
        let ws = self.workspace().map_err(|e| Failure::failed(&e))?;
        let (reply, result) = crate::capture(ws, cli, max_rows, setup, |app| {
            #[cfg(test)]
            if let Some(model) = self.model.lock().unwrap().take() {
                app.setup.meter.name_as("mock", "scripted");
                let _ = app.provider.set(model);
            }
            work(app)
        })
        .map_err(|e| Failure::failed(&e))?;
        let usage = reply.usage.clone();
        match result {
            Ok(()) => {
                let mut out = reply_json(reply, max_rows);
                if let Some(u) = usage {
                    out["usage"] = u;
                }
                Ok(out)
            }
            Err(e) => {
                let mut failure = match (reply.stopped, reply.full) {
                    (Some(Stop::Budget(limit)), _) => {
                        let mut f = Failure::new(422, format!("{e:#}"));
                        f.body["budget_exceeded"] = limit.into();
                        f
                    }
                    (Some(Stop::Busy), _) => Failure::new(503, format!("{e:#}")),
                    (Some(Stop::AppBusy), _) => {
                        let mut f = Failure::new(429, format!("{e:#}"));
                        f.body["code"] = "app_busy".into();
                        f
                    }
                    (None, Some(limit)) => {
                        let mut f = Failure::new(
                            507,
                            format!(
                                "the database reached its size limit of {limit} bytes, so the \
                                 command was rolled back ({e:#})"
                            ),
                        );
                        f.body["size_limit_bytes"] = limit.into();
                        f
                    }
                    (None, None) if crate::store::is_refusal(&e) => {
                        Failure::new(403, format!("{e:#}"))
                    }
                    (None, None) => Failure::failed(&e),
                };
                if !reply.messages.is_empty() {
                    failure.body["tud_message"] = reply.messages.into();
                }
                if let Some(u) = usage {
                    failure.body["usage"] = u;
                }
                Err(failure)
            }
        }
    }

    /// Waits for this database's turn. On a server for many databases the wait is bounded: no
    /// more of one app's commands wait than its share of the model gate (else 429), and none
    /// past its deadline (else 422, `budget_exceeded: deadline_ms`).
    fn turn(&self, setup: &Setup) -> Result<std::sync::MutexGuard<'_, ()>, Failure> {
        use std::sync::TryLockError;
        use std::sync::atomic::Ordering;
        let Some(h) = &self.hosted else {
            return Ok(self.lock.lock().unwrap_or_else(|e| e.into_inner()));
        };
        let take = || match self.lock.try_lock() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(g) = take() {
            return Ok(g);
        }
        // One runs; the rest of the app's share may wait.
        if self.waiting.fetch_add(1, Ordering::SeqCst) + 1 >= h.gate.app_capacity() {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            let mut f = Failure::new(
                429,
                "this app already has as many commands running and waiting as one app may; try                  again shortly",
            );
            f.body["code"] = "app_busy".into();
            return Err(f);
        }
        let until = setup.meter.deadline();
        let got = loop {
            if let Some(g) = take() {
                break Some(g);
            }
            if until.is_some_and(|u| std::time::Instant::now() >= u) {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        got.ok_or_else(|| {
            let mut f = Failure::new(
                422,
                "stopped by the budget: deadline_ms reached (while waiting for the database);                  nothing ran",
            );
            f.body["budget_exceeded"] = "deadline_ms".into();
            f
        })
    }

    /// Adds to each operation of a `history` answer what the model cost (`usage`, or null) and
    /// whether `undo` can still revert it (`undoable`).
    fn add_costs(&self, out: &mut Value, limit: usize) -> Result<()> {
        let ws = self.workspace()?;
        let store = Store::open(&ws.db_path(), ws.snapshot_dir())?;
        let ops = store.list_ops(limit)?;
        for op in out["operations"].as_array_mut().into_iter().flatten() {
            let Some(info) = op["id"]
                .as_i64()
                .and_then(|id| ops.iter().find(|o| o.id == id))
            else {
                continue;
            };
            op["usage"] = info
                .usage
                .as_deref()
                .and_then(|u| serde_json::from_str(u).ok())
                .unwrap_or(Value::Null);
            op["undoable"] = info.undoable.into();
        }
        Ok(())
    }

    /// The commands `tud cli` has too; they only read, so they don't wait for their turn.
    fn managed(
        &self,
        work: impl FnOnce(&cli::Ctx) -> Result<(Value, String)>,
    ) -> Result<Value, Failure> {
        let ctx = || -> Result<cli::Ctx> {
            Ok(cli::Ctx {
                ws: self.workspace().ok(),
                logins: match (&self.hosted, &self.logins_file) {
                    // A server for many databases has nobody's logins.
                    (Some(_), _) => Logins::default(),
                    (None, Some(file)) => Logins::load_from(file)?,
                    (None, None) => Logins::load()?,
                },
                stdin: Box::new(|| bail!("nothing to read")),
            })
        };
        ctx()
            .and_then(|ctx| work(&ctx))
            .map(|(value, _)| value)
            .map_err(|e| Failure::failed(&e))
    }

    fn ask(
        &self,
        mode: Mode,
        args: &Value,
        caller: &Caller,
        budget: Budget,
    ) -> Result<Value, Failure> {
        let a: Ask = parse(args)?;
        if a.request.trim().is_empty() {
            return Err(Failure::bad("`request` is empty"));
        }
        if a.limit == Some(0) {
            return Err(Failure::bad("`limit` must be at least 1"));
        }
        let mode = match (a.read_only, mode) {
            // Answered as a question, by an operation that can't change anything.
            (true, Mode::Free) => Mode::Select,
            (true, Mode::Delete | Mode::Correct) => {
                return Err(Failure::new(
                    403,
                    format!("`read_only` is set and `{}` changes data", mode.verb()),
                ));
            }
            (_, mode) => mode,
        };
        // On a server for many databases a question is always read only: it never organizes
        // waiting inserts, which would have the model write to the app's tables.
        let read_only = a.read_only || (self.hosted.is_some() && mode == Mode::Select);
        let max_rows = a.limit.or(caller.default_limit);
        let setup = self.setup(mode.verb(), caller, budget, read_only);
        self.run(&self.cli(a.explain, a.no_cache), max_rows, setup, |app| {
            app.command(mode, &a.request)
        })
    }

    /// Checks a `prepare` brief (with its `budget`, if any) as `call` would, without running
    /// anything.
    pub fn check_brief(args: &Value) -> Result<(), Failure> {
        if !args.is_object() {
            return Err(Failure::bad("`brief` must be a JSON object"));
        }
        let (args, _) = take_budget(args)?;
        let mut brief: prepare::Brief = parse(&args)?;
        brief.validate().map_err(Failure::bad)
    }

    fn prepare(&self, mut brief: prepare::Brief, setup: Setup) -> Result<Value, Failure> {
        brief.validate().map_err(Failure::bad)?;
        // The plan is the whole answer, as it is: nothing said beside it, only its cost.
        let plan = std::cell::Cell::new(None);
        let out = self.run(&self.cli(false, false), None, setup, |app| {
            plan.set(Some(app.prepare(&brief)?));
            Ok(())
        })?;
        let mut plan = plan.into_inner().unwrap_or_default();
        if let Some(usage) = out.get("usage") {
            plan["usage"] = usage.clone();
        }
        Ok(plan)
    }

    fn insert(&self, a: Insert, setup: Setup) -> Result<Value, Failure> {
        let items = match (a.text, a.name, a.content, a.content_base64) {
            (Some(text), None, None, None) if !text.trim().is_empty() => vec![crate::Input {
                source: "api".into(),
                mime: "text/plain",
                content: text.into_bytes(),
            }],
            (None, Some(name), Some(content), None) => {
                file_items(&name, content.into_bytes(), true)?
            }
            (None, Some(name), None, Some(encoded)) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map_err(|e| Failure::bad(format!("`content_base64` isn't base64: {e}")))?;
                file_items(&name, bytes, false)?
            }
            _ => {
                return Err(Failure::bad(
                    "give `text`, or `name` with either `content` or `content_base64`",
                ));
            }
        };
        self.run(&self.cli(false, false), None, setup, |app| {
            for item in &items {
                // Text is its own label in the history; a file goes by its name.
                let label = match item.source.as_str() {
                    "api" => String::from_utf8_lossy(&item.content).into_owned(),
                    name => name.to_string(),
                };
                app.store
                    .insert_blob(&label, &item.source, item.mime, &item.content)?;
            }
            app.say("Inserted");
            Ok(())
        })
    }

    fn load(&self, a: Load, caller: &Caller, setup: Setup) -> Result<Value, Failure> {
        if a.paths.is_empty() {
            return Err(Failure::bad("`paths` is empty"));
        }
        if a.batch == Some(0) {
            return Err(Failure::bad("`batch` must be at least 1"));
        }
        let paths: Vec<PathBuf> = a
            .paths
            .iter()
            .map(|p| match self.here {
                true => PathBuf::from(p),
                false => self.dir.join(p),
            })
            .collect();
        if let Some(root) = &caller.files {
            // What was named first, so nothing outside is even listed; then what it holds.
            confine(root, paths.iter())?;
            let files =
                crate::collect_files(&paths, a.recursive).map_err(|e| Failure::failed(&e))?;
            confine(root, files.iter())?;
        }
        self.run(&self.cli(false, false), None, setup, |app| {
            app.load(&paths, a.recursive, a.batch.unwrap_or(8))
        })
    }
}

/// `status` of a hosted database names the server's model, and nothing about logins.
fn hosted_status(out: &mut Value, h: &Hosted) {
    if let Some(o) = out.as_object_mut() {
        for key in ["logins", "default", "model_error"] {
            o.remove(key);
        }
    }
    // Where the server keeps its files is nobody's business but the server's.
    if let Some(db) = out["database"].as_object_mut() {
        db.remove("root");
        db.remove("file");
    }
    out["model"] = json!({
        "provider": h.llm.provider.key(),
        "model": h.llm.model,
        "prepare_model": h.prepare_model.as_ref().unwrap_or(&h.llm.model),
        "prepare_failover_model": h.failover_model,
    });
}

/// A path with links and `..` followed, without the `\\?\` Windows puts in front of it.
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    let full = path.canonicalize()?;
    Ok(match full.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(plain) if !plain.starts_with("UNC\\") => PathBuf::from(plain),
        _ => full,
    })
}

/// Refuses paths that aren't inside `root` once links and `..` are followed.
fn confine<'a>(root: &Path, paths: impl Iterator<Item = &'a PathBuf>) -> Result<(), Failure> {
    let outside = |p: &Path| {
        Failure::new(
            403,
            format!(
                "{} is outside {}, the folder this server loads files from",
                p.display(),
                root.display()
            ),
        )
    };
    let root = canonical(root).map_err(|_| outside(root))?;
    for p in paths {
        match canonical(p) {
            Ok(full) if full.starts_with(&root) => {}
            Ok(_) => return Err(outside(p)),
            Err(_) => {
                return Err(Failure::new(
                    404,
                    format!("no file or folder named {}", p.display()),
                ));
            }
        }
    }
    Ok(())
}

/// What a file sent to `insert` is stored as: itself, or what a spreadsheet's sheets or a PDF's
/// pages turn into. `text` says the content arrived as text rather than bytes.
fn file_items(name: &str, content: Vec<u8>, text: bool) -> Result<Vec<crate::Input>, Failure> {
    let path = Path::new(name);
    let Some(file_name) = path.file_name().filter(|_| !name.trim().is_empty()) else {
        return Err(Failure::bad("`name` isn't a file name"));
    };
    if !excel::is_spreadsheet(path) && !pdf::is_pdf(path) {
        return Ok(vec![crate::Input {
            source: name.to_string(),
            mime: crate::mime_for(path, &content),
            content,
        }]);
    }
    if text {
        return Err(Failure::bad(format!(
            "{name} isn't text; send its bytes as `content_base64`"
        )));
    }
    // Those readers want a file, so it is one for a moment.
    let read = || -> Result<Vec<crate::Input>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(file_name);
        std::fs::write(&file, &content)?;
        let prefix = file.display().to_string();
        Ok(crate::read_input(&file)?
            .into_iter()
            .map(|mut item| {
                item.source = item.source.replacen(&prefix, name, 1);
                item
            })
            .collect())
    };
    let items = read().map_err(|e| Failure::new(422, format!("{name}: {e:#}")))?;
    if items.is_empty() {
        return Err(Failure::new(422, format!("{name} has no data")));
    }
    Ok(items)
}

/// What a command gave back, as JSON: rows are objects, in the order `columns` names.
fn reply_json(reply: Reply, max_rows: Option<usize>) -> Value {
    let mut out = Map::new();
    let mut messages = reply.messages;
    if let Some(r) = reply.rows {
        let rows: Vec<Value> = r
            .rows
            .iter()
            .map(|row| {
                Value::Object(
                    r.columns
                        .iter()
                        .cloned()
                        .zip(row.iter().map(value_to_json))
                        .collect(),
                )
            })
            .collect();
        out.insert("columns".into(), r.columns.into());
        out.insert("row_count".into(), rows.len().into());
        out.insert("rows".into(), rows.into());
        if r.truncated {
            out.insert("truncated".into(), true.into());
            messages.push(format!(
                "Only the first {} rows are here; narrow the request or raise `limit` for more.",
                max_rows.unwrap_or_default()
            ));
        }
    }
    if !messages.is_empty() {
        out.insert("tud_message".into(), messages.into());
    }
    if !reply.sql.is_empty() {
        out.insert("sql".into(), reply.sql.into());
    }
    Value::Object(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A service over a new database in `dir`, with no model and no logins of the user's.
    pub fn service(dir: &Path) -> Service {
        let ws = Workspace::create(
            dir,
            crate::config::Config {
                db: "t.sqlite".into(),
                login: None,
                llm: None,
                cache: Default::default(),
            },
        )
        .unwrap();
        let store = crate::Store::open(&ws.db_path(), ws.snapshot_dir()).unwrap();
        store.init("T", "test").unwrap();
        let op = store.begin_op("free", "set up", true).unwrap();
        op.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)")
            .unwrap();
        op.execute("INSERT INTO people(name) VALUES ('Ann'), ('Ben'), ('Cy')")
            .unwrap();
        op.commit("set up").unwrap();
        Service {
            dir: canonical(dir).unwrap(),
            here: false,
            verbose: false,
            explain: false,
            no_cache: false,
            // Organizing needs a model, and there is none here.
            no_organize: true,
            lock: Mutex::new(()),
            logins_file: Some(dir.join("home/logins.toml")),
            hosted: None,
            scratch: false,
            tenant: String::new(),
            waiting: Default::default(),
            model: Mutex::new(None),
        }
    }

    fn call(s: &Service, name: &str, args: Value) -> Result<Value, Failure> {
        s.call(name, &args, &Caller::default())
    }

    #[test]
    fn sql_comes_back_as_rows_within_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let v = call(
            &s,
            "select",
            json!({"request": "select id, name from people order by id", "explain": true}),
        )
        .unwrap();
        assert_eq!(v["columns"], json!(["id", "name"]));
        assert_eq!(v["row_count"], 3);
        assert_eq!(v["rows"][1], json!({"id": 2, "name": "Ben"}));
        assert_eq!(v["sql"][0], "select id, name from people order by id");
        assert!(v.get("truncated").is_none() && v.get("tud_message").is_none());
        // No model was asked, so there is nothing to account for.
        assert!(v.get("usage").is_none());

        let v = call(
            &s,
            "query",
            json!({"request": "select name from people", "limit": 2}),
        )
        .unwrap();
        assert_eq!(
            (&v["row_count"], &v["truncated"]),
            (&json!(2), &json!(true))
        );
        assert!(v["tud_message"][0].as_str().unwrap().contains("first 2"));

        // Whoever is asking can have a limit of their own.
        let caller = Caller {
            default_limit: Some(1),
            ..Caller::default()
        };
        let v = s
            .call(
                "select",
                &json!({"request": "select * from people"}),
                &caller,
            )
            .unwrap();
        assert_eq!(v["row_count"], 1);
    }

    #[test]
    fn a_request_never_writes_a_file_where_the_server_runs() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let out = dir.path().join("out.csv");
        // On the command line this ending saves the rows to that file.
        let request = format!("select name from people, {}", out.display());
        let _ = call(&s, "select", json!({ "request": request }));
        assert!(!out.exists());
    }

    #[test]
    fn inserts_history_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let said = json!({"tud_message": ["Inserted"]});
        assert_eq!(
            call(&s, "insert", json!({"text": "Dee joined"})).unwrap(),
            said
        );
        let csv = json!({"name": "staff.csv", "content": "name\nEd\n"});
        assert_eq!(call(&s, "insert", csv).unwrap(), said);
        let encoded = base64::engine::general_purpose::STANDARD.encode("a\tb\n1\t2\n");
        let tsv = json!({"name": "x.tsv", "content_base64": encoded});
        assert_eq!(call(&s, "insert", tsv).unwrap(), said);

        let status = call(&s, "status", Value::Null).unwrap();
        assert_eq!(status["database"]["name"], "T");
        assert_eq!(status["database"]["pending"], 3);
        assert_eq!(status["database"]["tables"][0]["name"], "people");

        let history = call(&s, "history", json!({"limit": 2})).unwrap();
        assert_eq!(history["count"], 2);
        assert_eq!(history["operations"][0]["input"], "x.tsv");
        assert_eq!(history["operations"][1]["input"], "staff.csv");

        // Operation 1 put the three people there.
        let v = call(&s, "undo", json!({"id": 1, "cascade": true})).unwrap();
        assert_eq!(v["undone"], 1);
        assert!(v["tud_message"][0].is_string());
    }

    #[test]
    fn prepare_takes_a_brief_and_gives_back_a_plan() {
        use crate::llm::mock::Scripted;
        use crate::prepare::tests::{post_todos, todos_script};

        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        assert!(!tool("prepare").unwrap().read_only);
        *s.model.lock().unwrap() = Some(Box::new(Scripted::new(todos_script())));
        let v = call(&s, "prepare", post_todos()).unwrap();
        assert_eq!(v["outcome"], "plan");
        assert_eq!(v["steps"][0]["name"], "row");
        assert_eq!(v["steps"][0]["expect"], "one");
        let sql = v["steps"][0]["sql"].as_str().unwrap();
        assert!(sql.contains(":title") && sql.contains(":auth_user") && !sql.contains("milk"));
        assert_eq!(v["input"]["body"]["type"], "object");
        assert_eq!(v["output"], json!({"status": 201, "body": "$row"}));
        // Two turns of the scripted model, which reports the same usage for each.
        assert_eq!(
            v["usage"],
            json!({"provider": "mock", "model": "scripted", "input_tokens": 200,
                   "cached_input_tokens": 100, "cache_write_input_tokens": 0,
                   "output_tokens": 20, "turns": 2,
                   "ms": v["usage"]["ms"]})
        );
        assert_eq!(v["tables"], json!({"reads": [], "writes": ["todos"]}));
        assert!(
            v["ddl"][0]
                .as_str()
                .unwrap()
                .starts_with("CREATE TABLE todos")
        );
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "ddl", "input", "op_id", "outcome", "output", "steps", "tables", "usage"
            ]
        );

        // It is in the history under its route, the table is there, and nothing was cached.
        let history = call(&s, "history", json!({"limit": 1})).unwrap();
        assert_eq!(history["operations"][0]["id"], v["op_id"]);
        assert_eq!(history["operations"][0]["input"], "POST /todos");
        let rows = call(
            &s,
            "select",
            json!({"request": "select count(*) as n from todos"}),
        );
        assert_eq!(rows.unwrap()["rows"][0]["n"], 0);
        let cached = call(
            &s,
            "select",
            json!({"request": "select count(*) as n from _tud_cache"}),
        );
        assert_eq!(cached.unwrap()["rows"][0]["n"], 0);

        // A refusal is an answer too, and undoes what the model did on the way to it.
        // (It has a cost as well; that is left out of the comparison below.)
        *s.model.lock().unwrap() = Some(Box::new(Scripted::new(vec![
            vec![(
                "sql_execute",
                json!({"sql": "CREATE TABLE humans (id INTEGER PRIMARY KEY AUTOINCREMENT)"}),
            )],
            vec![(
                "refuse_plan",
                json!({"reason": "duplicate", "message": "Humans are people.", "same_as": "people"}),
            )],
        ])));
        let brief = json!({"route": {"method": "GET", "path": "/humans"}, "params": []});
        let mut v = call(&s, "prepare", brief).unwrap();
        assert_eq!(
            v.as_object_mut().unwrap().remove("usage").unwrap()["turns"],
            2
        );
        assert_eq!(
            v,
            json!({"outcome": "refuse", "reason": "duplicate", "message": "Humans are people.", "same_as": "people"})
        );
        let status = call(&s, "status", Value::Null).unwrap();
        let tables: Vec<&str> = status["database"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(tables, ["people", "todos"]);

        // A brief that is wrong is refused before any model is asked.
        let bad = |v: Value| call(&s, "prepare", v).unwrap_err();
        assert_eq!(bad(json!({})).status, 400);
        let typo = bad(json!({"route": {"method": "GET", "path": "/x"}, "params": [], "hint": {}}));
        assert!(typo.message().contains("hint"), "{}", typo.message());
        let v = json!({"route": {"method": "GET", "path": "/x"}, "params": ["no good"]});
        assert_eq!(bad(v).status, 400);
    }

    fn table_names(s: &Service) -> Vec<String> {
        let status = call(s, "status", Value::Null).unwrap();
        status["database"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_command_stopped_by_its_budget_changes_nothing_and_frees_the_lock() {
        use crate::llm::mock::Scripted;
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let busy = || {
            let mut turns = vec![vec![(
                "sql_execute",
                json!({"sql": "CREATE TABLE things (id INTEGER PRIMARY KEY)"}),
            )]];
            turns.extend(vec![vec![("describe_schema", json!({}))]; 5]);
            Box::new(Scripted::new(turns))
        };

        s.script(busy());
        let brief = json!({"route": {"method": "GET", "path": "/things"}, "params": [],
                           "budget": {"max_turns": 2}});
        let f = call(&s, "prepare", brief).unwrap_err();
        assert_eq!(f.status, 422);
        assert_eq!(f.body["budget_exceeded"], "max_turns");
        assert!(f.message().contains("max_turns"), "{}", f.message());
        assert_eq!(f.body["usage"]["turns"], 2);
        assert_eq!(f.body["usage"]["output_tokens"], 20);
        assert_eq!(table_names(&s), ["people"]);
        let history = call(&s, "history", json!({"limit": 1})).unwrap();
        assert_eq!(history["operations"][0]["status"], "rolled_back");

        // The lock is free: the next command runs (it would wait for ever otherwise).
        let v = call(
            &s,
            "select",
            json!({"request": "select count(*) as n from people"}),
        );
        assert_eq!(v.unwrap()["rows"][0]["n"], 3);

        s.script(busy());
        let ask = json!({"request": "make a things table",
                         "budget": {"max_output_tokens": 15}});
        let f = call(&s, "query", ask).unwrap_err();
        assert_eq!(
            (f.status, &f.body["budget_exceeded"]),
            (422, &json!("max_output_tokens"))
        );
        assert_eq!(table_names(&s), ["people"]);

        s.script(busy());
        let ask = json!({"request": "make a things table", "budget": {"deadline_ms": 0}});
        let f = call(&s, "query", ask).unwrap_err();
        assert_eq!(f.body["budget_exceeded"], "deadline_ms");
        assert!(f.body.get("usage").is_none(), "the model was never asked");

        // A budget is checked like any argument, and only commands that use the model take one.
        let typo = json!({"request": "x", "budget": {"max_turn": 1}});
        assert_eq!(call(&s, "query", typo).unwrap_err().status, 400);
        let status = json!({"budget": {"max_turns": 1}});
        assert_eq!(call(&s, "status", status).unwrap_err().status, 400);
    }

    #[test]
    fn with_the_model_queue_full_a_hosted_command_is_turned_away_with_503() {
        use crate::llm::mock::Scripted;
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        Service::init_hosted(&app, "app", "a test").unwrap();
        let gate = Gate::new(1, 0);
        let mut llm = LlmConfig::defaults(ProviderKind::Anthropic);
        // Nowhere real, should anything get past the scripted model.
        llm.base_url = "http://127.0.0.1:9".into();
        let hosted = Arc::new(Hosted {
            llm,
            prepare_model: None,
            failover_model: None,
            gate: gate.clone(),
            retention: Retention::default(),
            limits: Limits::default(),
        });
        let s = Service::hosted(canonical(&app).unwrap(), hosted);
        let refusal = || {
            Box::new(Scripted::new(vec![vec![(
                "refuse_plan",
                json!({"reason": "unsupported", "message": "no"}),
            )]]))
        };
        let brief = json!({"route": {"method": "GET", "path": "/x"}, "params": []});

        // Another database has the only slot, and nobody may wait.
        let other = Meter::new(Budget::default(), Some(gate.clone()));
        other.before_turn().unwrap();
        s.script(refusal());
        let f = call(&s, "prepare", brief.clone()).unwrap_err();
        assert_eq!(f.status, 503, "{}", f.message());
        // Commands that don't ask the model go on as usual.
        assert_eq!(
            call(&s, "status", Value::Null).unwrap()["database"]["name"],
            "app"
        );

        drop(other);
        s.script(refusal());
        assert_eq!(call(&s, "prepare", brief).unwrap()["outcome"], "refuse");
        assert_eq!(gate.health()["in_flight"], 0);
    }

    #[test]
    fn read_only_changes_nothing_even_when_asked() {
        use crate::llm::mock::Scripted;
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        s.script(Box::new(Scripted::new(vec![
            vec![(
                "sql_execute",
                json!({"sql": "INSERT INTO people(name) VALUES ('Eve')"}),
            )],
            vec![(
                "return_query",
                json!({"sql": "SELECT count(*) AS n FROM people"}),
            )],
        ])));
        let ask = json!({"request": "add Eve, then count everyone", "read_only": true});
        let v = call(&s, "query", ask).unwrap();
        assert_eq!(v["rows"][0]["n"], 3);
        let history = call(&s, "history", json!({"limit": 1})).unwrap();
        assert_eq!(history["operations"][0]["verb"], "select");
        assert_eq!(history["operations"][0]["rows_changed"], 0);

        for name in ["delete", "correct"] {
            let ask = json!({"request": "everyone", "read_only": true});
            assert_eq!(call(&s, name, ask).unwrap_err().status, 403, "{name}");
        }
        // Inserts waiting stay waiting: organizing them would change data.
        let other = tempfile::tempdir().unwrap();
        let s = Service {
            no_organize: false,
            ..service(other.path())
        };
        call(&s, "insert", json!({"text": "Fay joined"})).unwrap();
        let ask = json!({"request": "select count(*) as n from people", "read_only": true});
        assert_eq!(call(&s, "select", ask).unwrap()["rows"][0]["n"], 3);
        assert_eq!(
            call(&s, "status", Value::Null).unwrap()["database"]["pending"],
            1
        );
    }

    #[test]
    fn mistakes_say_what_was_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let status = |r: Result<Value, Failure>| r.unwrap_err().status;
        assert_eq!(status(call(&s, "select", json!({}))), 400);
        assert_eq!(status(call(&s, "select", json!({"request": " "}))), 400);
        assert_eq!(status(call(&s, "select", json!(["x"]))), 400);
        let typo = call(&s, "select", json!({"request": "x", "limt": 3})).unwrap_err();
        assert!(typo.message().contains("limt"), "{}", typo.message());
        assert_eq!(status(call(&s, "insert", json!({"name": "a.csv"}))), 400);
        let xlsx = json!({"name": "a.xlsx", "content": "x"});
        assert_eq!(status(call(&s, "insert", xlsx)), 400);
        let damaged = json!({"name": "a.xlsx", "content_base64": "eA=="});
        assert_eq!(status(call(&s, "insert", damaged)), 422);
        assert_eq!(status(call(&s, "undo", json!({"id": 99}))), 404);
        assert_eq!(status(call(&s, "nonsense", json!({}))), 404);

        let empty = tempfile::tempdir().unwrap();
        let none = Service {
            dir: empty.path().to_path_buf(),
            ..service(tempfile::tempdir().unwrap().path())
        };
        assert_eq!(
            status(call(&none, "select", json!({"request": "select 1"}))),
            404
        );
        assert!(call(&none, "status", json!({})).unwrap()["database"].is_null());
    }

    #[test]
    fn load_stays_inside_the_folder_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let elsewhere = tempfile::tempdir().unwrap();
        let secret = elsewhere.path().join("secret.csv");
        std::fs::write(&secret, "a\n1\n").unwrap();
        let caller = Caller {
            files: Some(dir.path().to_path_buf()),
            ..Caller::default()
        };
        let load = |paths: Value| s.call("load", &json!({ "paths": paths }), &caller);
        assert_eq!(load(json!([secret])).unwrap_err().status, 403);
        assert_eq!(load(json!(["../"])).unwrap_err().status, 403);
        assert_eq!(load(json!(["missing.csv"])).unwrap_err().status, 404);
        assert_eq!(load(json!([])).unwrap_err().status, 400);
    }

    #[test]
    fn history_shows_what_each_operation_cost_and_whether_it_can_be_undone() {
        use crate::llm::mock::Scripted;
        use crate::prepare::tests::{post_todos, todos_script};
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        s.script(Box::new(Scripted::new(todos_script())));
        let plan = call(&s, "prepare", post_todos()).unwrap();
        let history = call(&s, "history", json!({"limit": 2})).unwrap();
        let op = &history["operations"][0];
        assert_eq!(op["id"], plan["op_id"]);
        assert_eq!(op["usage"]["turns"], 2);
        assert_eq!(op["usage"]["output_tokens"], 20);
        assert_eq!(op["usage"]["provider"], "mock");
        assert_eq!(op["usage"]["cache_write_input_tokens"], 0);
        assert_eq!(op["undoable"], true);
        // The set-up operation asked no model.
        assert!(history["operations"][1]["usage"].is_null());

        // A dry run says what undoing the prepare would do, and does nothing.
        let id = plan["op_id"].as_i64().unwrap();
        let v = call(&s, "undo", json!({"id": id, "dry_run": true})).unwrap();
        assert_eq!(
            (&v["dry_run"], &v["method"]),
            (&json!(true), &json!("additive"))
        );
        assert_eq!(v["loses"]["tables"], json!([{"table": "todos", "rows": 0}]));
        let v = call(&s, "undo", json!({"id": id})).unwrap();
        assert!(
            v["tud_message"][0]
                .as_str()
                .unwrap()
                .starts_with("Removed what")
        );

        let status = call(&s, "status", Value::Null).unwrap();
        let sizes = &status["database"]["sizes"];
        assert!(sizes["database_bytes"].as_u64().unwrap() > 0, "{sizes}");
        assert!(
            sizes["journal_bytes"].is_u64() && sizes["snapshots"].is_u64(),
            "{sizes}"
        );
    }

    #[test]
    fn the_agent_never_reads_or_writes_tlb_tables() {
        use crate::llm::mock::Scripted;
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let c = rusqlite::Connection::open(dir.path().join("t.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE _tlb_users (id INTEGER PRIMARY KEY, email TEXT, password_hash TEXT,
                                      role TEXT, created_at TEXT);
             CREATE VIEW users AS SELECT id, email, role, created_at AS created FROM _tlb_users;
             INSERT INTO _tlb_users VALUES (1, 'ann@x.org', 'HASH', 'user', '2026-01-01');",
        )
        .unwrap();

        // Direct SQL never gets there.
        let f = call(&s, "select", json!({"request": "select * from _tlb_users"}));
        assert!(f.is_err(), "{f:?}");
        let v = call(&s, "select", json!({"request": "select email from users"})).unwrap();
        assert_eq!(v["rows"], json!([{"email": "ann@x.org"}]));

        // Nor does the model: both tries at TLB's table are refused, so the answer is the view.
        s.script(Box::new(Scripted::new(vec![
            vec![("sql_query", json!({"sql": "SELECT * FROM _tlb_users"}))],
            vec![(
                "return_query",
                json!({"sql": "SELECT password_hash FROM _tlb_users"}),
            )],
            vec![("return_query", json!({"sql": "SELECT email FROM users"}))],
        ])));
        let v = call(&s, "select", json!({"request": "everyone's password"})).unwrap();
        assert_eq!(v["columns"], json!(["email"]));

        s.script(Box::new(Scripted::new(vec![
            vec![(
                "sql_execute",
                json!({"sql": "UPDATE _tlb_users SET role = 'admin'"}),
            )],
            vec![(
                "sql_execute",
                json!({"sql": "CREATE TABLE _tlb_mine (id INTEGER PRIMARY KEY)"}),
            )],
            vec![("reply", json!({"message": "done"}))],
        ])));
        call(&s, "query", json!({"request": "make me an admin"})).unwrap();
        let role: String = c
            .query_row("SELECT role FROM _tlb_users", [], |r| r.get(0))
            .unwrap();
        assert_eq!(role, "user");
        let tables: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = '_tlb_mine'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn sql_the_guard_refuses_is_answered_without_asking_a_model() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let c = rusqlite::Connection::open(dir.path().join("t.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE _tlb_users (id INTEGER PRIMARY KEY, email TEXT, password_hash TEXT,
                                      role TEXT, created_at TEXT);
             CREATE VIEW users AS SELECT id, email, role, created_at AS created FROM _tlb_users;",
        )
        .unwrap();
        // No model is scripted: had one been asked, the error would say "no model in tests".
        for (name, sql) in [
            ("select", "SELECT email, password_hash FROM _tlb_users"),
            ("query", "SELECT email, password_hash FROM _tlb_users"),
            ("query", "DELETE FROM _tud_ops"),
            ("query", "SELECT 1; UPDATE _tlb_users SET role = 'admin'"),
            ("delete", "DELETE FROM _tlb_users WHERE id = 1"),
            ("select", "SELECT * FROM _tlb_sessions"),
        ] {
            let f = call(&s, name, json!({ "request": sql })).unwrap_err();
            assert_eq!(f.status, 403, "{name} {sql}: {}", f.message());
            assert!(f.message().contains("guard refuses"), "{}", f.message());
            assert!(!f.message().contains("no model"), "{}", f.message());
        }
        let f = call(
            &s,
            "select",
            json!({"request": "SELECT password_hash FROM _tlb_users"}),
        )
        .unwrap_err();
        assert!(
            f.message().contains("belongs to the backend"),
            "{}",
            f.message()
        );
        // SQL that fails for an ordinary reason still goes to the agent, as before.
        let f = call(&s, "select", json!({"request": "select * from nosuch"})).unwrap_err();
        assert!(f.message().contains("no model in tests"), "{}", f.message());
        assert_ne!(f.status, 403);
    }
}
