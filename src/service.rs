//! The commands a server offers, shared by the HTTP API and MCP. Each has a name, takes a JSON
//! object and gives one back: rows as `columns` and `rows`, anything said as `tud_message`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::agent::Mode;
use crate::config::Workspace;
use crate::logins::Logins;
use crate::store::value_to_json;
use crate::{App, Cli, Reply, cli, excel, pdf, prepare};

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
            }
        },
        "required": ["request"],
        "additionalProperties": false
    })
}

fn nothing_schema() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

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
                    }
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
        schema: nothing_schema,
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
                        "description": "Allow undoing a schema change, with everything after it."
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
        schema: prepare::schema,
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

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
            #[cfg(test)]
            model: Mutex::new(None),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The name of the database here, if there is one.
    pub fn database(&self) -> Result<String> {
        let ws = Workspace::discover(&self.dir)?;
        let store = crate::Store::open(&ws.db_path(), ws.snapshot_dir())?;
        Ok(store.meta("name")?.unwrap_or_else(|| "?".into()))
    }

    /// Runs the command called `name`.
    pub fn call(&self, name: &str, args: &Value, caller: &Caller) -> Result<Value, Failure> {
        if !args.is_object() && !args.is_null() {
            return Err(Failure::bad("the arguments must be a JSON object"));
        }
        match name {
            "status" => {
                parse::<Nothing>(args)?;
                self.managed(cli::status)
            }
            "history" => {
                let a: History = parse(args)?;
                self.managed(|ctx| cli::history(ctx, a.limit.unwrap_or(20), a.after_id))
            }
            "select" => self.ask(Mode::Select, args, caller),
            "query" => self.ask(Mode::Free, args, caller),
            "delete" => self.ask(Mode::Delete, args, caller),
            "correct" => self.ask(Mode::Correct, args, caller),
            "prepare" => self.prepare(parse(args)?),
            "insert" => self.insert(parse(args)?),
            "load" => self.load(parse(args)?, caller),
            "organize" => {
                parse::<Nothing>(args)?;
                self.run(&self.cli(false, false), None, |app| {
                    if !app.organize(true)? {
                        app.say("Nothing to organize");
                    }
                    Ok(())
                })
            }
            "undo" => {
                let a: Undo = parse(args)?;
                let mut out = self.run(&self.cli(false, false), None, |app| {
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

    /// Runs a command with its output captured, one at a time.
    fn run(
        &self,
        cli: &Cli,
        max_rows: Option<usize>,
        work: impl FnOnce(&App) -> Result<()>,
    ) -> Result<Value, Failure> {
        // A command that panicked has rolled back; the next one can go ahead.
        let _one_at_a_time = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (reply, result) =
            crate::capture(&self.dir, cli, max_rows, work).map_err(|e| Failure::failed(&e))?;
        match result {
            Ok(()) => Ok(reply_json(reply, max_rows)),
            Err(e) => {
                let mut failure = Failure::failed(&e);
                if !reply.messages.is_empty() {
                    failure.body["tud_message"] = reply.messages.into();
                }
                Err(failure)
            }
        }
    }

    /// The commands `tud cli` has too; they only read, so they don't wait for their turn.
    fn managed(
        &self,
        work: impl FnOnce(&cli::Ctx) -> Result<(Value, String)>,
    ) -> Result<Value, Failure> {
        let ctx = || -> Result<cli::Ctx> {
            Ok(cli::Ctx {
                ws: Workspace::discover(&self.dir).ok(),
                logins: match &self.logins_file {
                    Some(file) => Logins::load_from(file)?,
                    None => Logins::load()?,
                },
                stdin: Box::new(|| bail!("nothing to read")),
            })
        };
        ctx()
            .and_then(|ctx| work(&ctx))
            .map(|(value, _)| value)
            .map_err(|e| Failure::failed(&e))
    }

    fn ask(&self, mode: Mode, args: &Value, caller: &Caller) -> Result<Value, Failure> {
        let a: Ask = parse(args)?;
        if a.request.trim().is_empty() {
            return Err(Failure::bad("`request` is empty"));
        }
        if a.limit == Some(0) {
            return Err(Failure::bad("`limit` must be at least 1"));
        }
        let max_rows = a.limit.or(caller.default_limit);
        self.run(&self.cli(a.explain, a.no_cache), max_rows, |app| {
            app.command(mode, &a.request)
        })
    }

    fn prepare(&self, mut brief: prepare::Brief) -> Result<Value, Failure> {
        brief.validate().map_err(Failure::bad)?;
        // The plan is the whole answer, as it is: no rows, nothing said beside it.
        let plan = std::cell::Cell::new(None);
        self.run(&self.cli(false, false), None, |app| {
            #[cfg(test)]
            if let Some(model) = self.model.lock().unwrap().take() {
                let _ = app.provider.set(model);
            }
            plan.set(Some(app.prepare(&brief)?));
            Ok(())
        })?;
        Ok(plan.into_inner().unwrap_or_default())
    }

    fn insert(&self, a: Insert) -> Result<Value, Failure> {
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
        self.run(&self.cli(false, false), None, |app| {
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

    fn load(&self, a: Load, caller: &Caller) -> Result<Value, Failure> {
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
        self.run(&self.cli(false, false), None, |app| {
            app.load(&paths, a.recursive, a.batch.unwrap_or(8))
        })
    }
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
                "ddl", "input", "op_id", "outcome", "output", "steps", "tables"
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
        let v = call(&s, "prepare", brief).unwrap();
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
}
