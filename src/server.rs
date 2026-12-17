//! `tud serve`: the database over HTTP. Each command is a path (`POST /select`) that takes a
//! JSON object and answers with one; MCP is at `/mcp`. Every request needs the token.
//!
//! `tud serve --root <dir>` serves every database under a folder instead, one per subfolder,
//! at `/db/<folder>/<command>`, with the model given to the server.
//!
//! There is no TLS here: beyond this machine, put it behind a proxy that has it.

use std::collections::HashMap;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use base64::Engine;

use crate::config::{
    CONFIG_FILE, CompileModels, Config, LlmConfig, ProviderKind, TUD_DIR, Workspace,
};
use crate::mcp;
use crate::service::{
    Caller, Failure, HOSTED_DB, Hosted, Limits, OwnModel, Service, TOOLS, Tool, canonical, tool,
};
use crate::store::{Retention, Store};
use crate::usage::Gate;

pub const DEFAULT_PORT: u16 = 7883;

/// Requests are answered by this many threads. Commands still run one at a time; the rest are
/// there so `status`, `history` and a wrong token don't wait behind a slow one.
const WORKERS: usize = 4;

/// With `--root`, each request has a thread of its own, up to this many at once.
const MAX_REQUESTS: usize = 256;

/// How long `close` waits for a command running on the database to finish.
const CLOSE_WAIT: Duration = Duration::from_secs(30);

/// What a client is told to wait, in seconds, when the server is too busy.
const RETRY_AFTER: &str = "10";

struct State {
    service: Service,
    token: String,
    /// The API gives every row unless asked otherwise; an agent is given fewer.
    api: Caller,
    mcp: Caller,
    /// The largest request body read (files arrive in them).
    max_body: usize,
}

/// What goes back: a status, a JSON body if there is one, and extra headers for some answers.
struct Answer {
    status: u16,
    body: Option<Value>,
    headers: Vec<(&'static str, String)>,
}

impl Answer {
    fn json(status: u16, body: Value) -> Answer {
        Answer {
            status,
            body: Some(body),
            headers: Vec::new(),
        }
    }

    fn error(status: u16, message: impl Into<String>) -> Answer {
        Answer::json(status, json!({ "error": message.into() }))
    }

    fn with(mut self, name: &'static str, value: impl Into<String>) -> Answer {
        self.headers.push((name, value.into()));
        self
    }
}

impl From<Failure> for Answer {
    fn from(f: Failure) -> Answer {
        let answer = Answer::json(f.status, f.body);
        match f.status {
            429 | 503 => answer.with("Retry-After", RETRY_AFTER),
            _ => answer,
        }
    }
}

/// What `tud serve --root` takes besides the folder: the model every database uses, and the
/// limits on model work. Ignored without `--root`.
#[derive(clap::Args)]
pub struct Hosting {
    /// With --root: the model provider for every database.
    #[arg(long, value_enum, env = "TUD_PROVIDER")]
    provider: Option<ProviderKind>,
    /// With --root: the model (default: the provider's usual one).
    #[arg(long, env = "TUD_MODEL")]
    model: Option<String>,
    /// With --root: the model for `prepare`, the compile model (default: the compile models
    /// file, else claude-haiku-5-5 with Anthropic, else --model).
    #[arg(long, visible_alias = "compile-model", env = "TUD_PREPARE_MODEL")]
    prepare_model: Option<String>,
    /// With --root: the model a `prepare` sent with `X-Compile-Attempt: failover` runs on, or
    /// `none` (default: the compile models file, else claude-sonnet-5-5 with Anthropic, else
    /// none).
    #[arg(long, env = "TUD_COMPILE_FAILOVER_MODEL")]
    compile_failover_model: Option<String>,
    /// With --root: the compile models file, as `tud tui` writes it (default:
    /// ~/.tud/compile.toml, read once at start). Flags win over it.
    #[arg(long)]
    compile_config: Option<PathBuf>,
    /// With --root: the provider's address (default: its usual one).
    #[arg(long)]
    base_url: Option<String>,
    /// With --root: how hard the model thinks (Anthropic's effort), or `none` to send no
    /// effort at all (default: the provider's usual, medium for Anthropic).
    #[arg(long, value_parser = ["low", "medium", "high", "xhigh", "max", "none"])]
    effort: Option<String>,
    /// With --root: don't ask for Anthropic's server-side refusal fallbacks.
    #[arg(long)]
    no_fallbacks: bool,
    /// With --root: the most tokens one answer of the model may have (default: the
    /// provider's usual).
    #[arg(long)]
    max_tokens: Option<u32>,
    /// With --root: the environment variable holding the model key (default: the provider's
    /// usual one, such as ANTHROPIC_API_KEY).
    #[arg(long)]
    api_key_env: Option<String>,
    /// With --root: a file holding the model key, instead of the environment.
    #[arg(long, conflicts_with = "api_key_env")]
    api_key_file: Option<PathBuf>,
    /// With --root: how many commands may talk to the model at once, across all databases.
    #[arg(long, default_value_t = 16)]
    model_slots: usize,
    /// With --root: how many more may wait for their turn; past that, 503 and Retry-After.
    #[arg(long, default_value_t = 32)]
    model_queue: usize,
    /// With --root: how many of the slots one app (folder) may hold at once; past that and
    /// --model-queue-per-app, 429 and Retry-After.
    #[arg(long, default_value_t = 2)]
    model_slots_per_app: usize,
    /// With --root: how many of one app's commands may wait for a slot at once.
    #[arg(long, default_value_t = 2)]
    model_queue_per_app: usize,
    /// With --root: milliseconds one SQL statement of a compilation's tools may run on its
    /// scratch copy before it is interrupted.
    #[arg(long, default_value_t = 2000)]
    compile_statement_ms: u64,
    /// With --root: milliseconds one SQL statement of a question (`select`) may run on the
    /// app's file before it is interrupted.
    #[arg(long, default_value_t = 5000)]
    select_statement_ms: u64,
    /// With --root: the latest any command's deadline may be, in milliseconds from when it
    /// arrived, whatever its budget says or if it sends none.
    #[arg(long, default_value_t = 300_000)]
    max_deadline_ms: u64,
    /// With --root: seconds without a request after which a database is let go.
    #[arg(long, default_value_t = 600)]
    idle_secs: u64,
    /// With --root: snapshots kept per database, the newest (0: no limit).
    #[arg(long, default_value_t = 3)]
    keep_snapshots: usize,
    /// With --root: days a snapshot is kept (0: no limit).
    #[arg(long, default_value_t = 3)]
    snapshot_days: u32,
    /// With --root: a database larger than this many megabytes isn't snapshotted; a schema
    /// change to it can then be undone only if it was additive (0: no limit).
    #[arg(long, default_value_t = 256)]
    max_snapshot_mb: u64,
    /// With --root: days the journal keeps what an operation changed; after that it stays in
    /// the history but can't be undone (0: no limit).
    #[arg(long, default_value_t = 30)]
    journal_days: u32,
    /// With --root: megabytes of journal kept per database, the newest (0: no limit).
    #[arg(long, default_value_t = 64)]
    journal_mb: u64,
}

impl Hosting {
    /// The server's model, with its key read now. The user's logins and keychain are never
    /// looked at; of `~/.tud`, only the compile models file (model ids, no keys) is read.
    fn hosted(&self) -> Result<Hosted> {
        let provider = self.provider.unwrap_or_default();
        let mut llm = LlmConfig::defaults(provider);
        if let Some(model) = &self.model {
            llm.model = model.clone();
        }
        if let Some(url) = &self.base_url {
            llm.base_url = url.clone();
        }
        match self.effort.as_deref() {
            None => {}
            Some("none") => llm.effort = None,
            Some(effort) => llm.effort = Some(effort.to_string()),
        }
        if self.no_fallbacks {
            llm.fallbacks = false;
        }
        if let Some(n) = self.max_tokens {
            llm.max_tokens = n;
        }
        let env = self.api_key_env.clone().unwrap_or(llm.api_key_env.clone());
        let key = match &self.api_key_file {
            Some(file) => std::fs::read_to_string(file)
                .with_context(|| format!("reading the model key from {}", file.display()))?
                .trim()
                .to_string(),
            None => std::env::var(&env).unwrap_or_default(),
        };
        if key.is_empty() && provider.requires_key() {
            bail!("no model key: set {env}, or give --api-key-env or --api-key-file");
        }
        llm.key = Some(key);
        llm.api_key_env = String::new();
        let (prepare_model, failover_model) = self.compile_models(provider, &llm.model)?;
        Ok(Hosted {
            llm,
            prepare_model,
            failover_model,
            gate: Gate::per_app(
                self.model_slots,
                self.model_queue,
                self.model_slots_per_app,
                self.model_queue_per_app,
            ),
            limits: Limits {
                compile_statement: Duration::from_millis(self.compile_statement_ms.max(1)),
                select_statement: Duration::from_millis(self.select_statement_ms.max(1)),
                max_deadline: Duration::from_millis(self.max_deadline_ms.max(1)),
            },
            retention: Retention {
                keep_snapshots: self.keep_snapshots,
                snapshot_days: self.snapshot_days,
                max_snapshot_bytes: self.max_snapshot_mb << 20,
                journal_days: self.journal_days,
                journal_bytes: self.journal_mb << 20,
            },
        })
    }

    /// The compile model (None: `model`) and the failover model: the flags, else the compile
    /// models file, else a fresh install's (Anthropic only: the ids are Anthropic's).
    fn compile_models(
        &self,
        provider: ProviderKind,
        model: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let file = match &self.compile_config {
            Some(path) if !path.is_file() => {
                bail!("no compile models file at {}", path.display())
            }
            Some(path) => Some(path.clone()),
            None => default_compile_file(),
        };
        let saved = match file {
            Some(path) => CompileModels::load(&path)?,
            None => None,
        };
        let base =
            saved.or_else(|| (provider == ProviderKind::Anthropic).then(CompileModels::defaults));
        let compile = self
            .prepare_model
            .clone()
            .or_else(|| base.as_ref().map(|c| c.model.clone()));
        let failover = match self.compile_failover_model.as_deref().map(str::trim) {
            Some(m) if m.is_empty() || m.eq_ignore_ascii_case("none") => None,
            Some(m) => Some(m.to_string()),
            None => base.and_then(|c| c.failover),
        };
        if failover.as_deref() == Some(compile.as_deref().unwrap_or(model)) {
            bail!("the compile failover model must differ from the compile model");
        }
        Ok((compile, failover))
    }
}

/// `~/.tud/compile.toml`. Tests never read the real one.
fn default_compile_file() -> Option<PathBuf> {
    #[cfg(test)]
    return None;
    #[cfg(not(test))]
    CompileModels::default_path()
}

/// The token clients must send: the one given, or a new one (and whether it is new).
fn token_or_new(token: Option<String>) -> Result<(String, bool)> {
    let given = token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    Ok(match given {
        Some(t) => (t, false),
        None => (new_token()?, true),
    })
}

fn listen(host: &str, port: u16) -> Result<(Server, String)> {
    let server =
        Server::http((host, port)).map_err(|e| anyhow!("can't listen on {host}:{port}: {e}"))?;
    let at = server
        .server_addr()
        .to_ip()
        .map_or_else(|| format!("{host}:{port}"), |a| a.to_string());
    Ok((server, at))
}

fn warn_if_open(host: &str) {
    if !is_local_host(host) {
        eprintln!(
            "tud: warning: {host} can be reached from other machines and this is plain HTTP; \
             anyone with the token can read, change and delete the data and spend on the model"
        );
    }
}

/// Serves until the process is stopped.
pub fn run(
    service: Service,
    host: &str,
    port: u16,
    token: Option<String>,
    files: Option<PathBuf>,
    max_body: usize,
) -> Result<()> {
    let ws = Workspace::discover(service.dir())?;
    let name = service.database()?;
    let files = files.unwrap_or_else(|| ws.root.clone());
    let files =
        canonical(&files).with_context(|| format!("no folder named {}", files.display()))?;
    let (token, made_up) = token_or_new(token)?;
    let (server, at) = listen(host, port)?;

    eprintln!("tud: serving database {name} at http://{at} (MCP at http://{at}/mcp)");
    eprintln!("tud: `load` reads files from {}", files.display());
    if made_up {
        eprintln!("tud: token for this run (--token or TUD_TOKEN sets your own): {token}");
    }
    eprintln!("tud: try  curl -H \"Authorization: Bearer $TUD_TOKEN\" http://{at}/status");
    warn_if_open(host);

    let state = Arc::new(State {
        service,
        token,
        api: Caller {
            files: Some(files.clone()),
            default_limit: None,
            own_model: None,
            max_db_bytes: None,
            failover: false,
        },
        mcp: Caller {
            files: Some(files),
            default_limit: Some(mcp::ROW_LIMIT),
            own_model: None,
            max_db_bytes: None,
            failover: false,
        },
        max_body,
    });
    let server = Arc::new(server);
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (server, state) = (server.clone(), state.clone());
            std::thread::spawn(move || serve(&server, &state))
        })
        .collect();
    for w in workers {
        if w.join().is_err() {
            bail!("the server stopped unexpectedly");
        }
    }
    Ok(())
}

/// Answers requests as they come, for as long as the server is listening.
fn serve(server: &Server, state: &State) {
    loop {
        let mut request = match server.recv() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tud: the server stopped listening: {e}");
                return;
            }
        };
        let started = Instant::now();
        let line = format!("{} {}", request.method(), path_of(request.url()));
        // A panic in one request mustn't take the server down with it.
        let answer = catch_unwind(AssertUnwindSafe(|| state.answer(&mut request)))
            .unwrap_or_else(|_| Answer::error(500, "tud failed unexpectedly"));
        log(format!(
            "tud: {line} -> {} ({})",
            answer.status,
            crate::progress::duration(started.elapsed())
        ));
        respond(request, &answer);
    }
}

fn respond(request: Request, answer: &Answer) {
    let mut response = match &answer.body {
        Some(body) => Response::from_string(format!("{body:#}\n")).with_header(
            Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap(),
        ),
        None => Response::from_string(""),
    }
    .with_status_code(answer.status);
    for (name, value) in &answer.headers {
        response.add_header(Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap());
    }
    // The client may have gone; nothing to do about that.
    let _ = request.respond(response);
}

/// Writes a line to the server's log (standard error). Never with a request's text, a sample
/// or a key.
fn log(line: String) {
    #[cfg(test)]
    tests::LOG.lock().unwrap().push(line.clone());
    eprintln!("{line}");
}

impl State {
    fn answer(&self, request: &mut Request) -> Answer {
        // A web page somewhere else has no business here, token or not.
        if let Some(origin) = header(request, "Origin")
            && !is_local_origin(&origin)
        {
            return Answer::error(403, format!("requests from {origin} aren't accepted"));
        }
        let url = request.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let get = *request.method() == Method::Get;
        let post = *request.method() == Method::Post;
        if path == "/health" {
            return match get {
                true => Answer::json(
                    200,
                    json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }),
                ),
                false => Answer::error(405, "use GET").with("Allow", "GET"),
            };
        }
        if let Some(refused) = check_token(request, &self.token) {
            return refused;
        }

        let name = path.trim_matches('/');
        if name.is_empty() {
            return match get {
                true => self.index(),
                false => Answer::error(405, "use GET").with("Allow", "GET"),
            };
        }
        if name == "mcp" {
            // Answers are plain JSON, never a stream, so there is nothing to GET.
            if !post {
                return Answer::error(405, "MCP messages are sent with POST").with("Allow", "POST");
            }
            let message = match body(request, self.max_body) {
                Ok(b) => b,
                Err(a) => return a,
            };
            return match mcp::handle_text(&self.service, &self.mcp, &message) {
                Some(reply) => Answer::json(200, reply),
                None => Answer {
                    status: 202,
                    body: None,
                    headers: Vec::new(),
                },
            };
        }
        let Some(tool) = tool(name) else {
            return Answer::error(404, format!("no command at /{name}; GET / lists them"));
        };
        let args = match arguments(request, tool, query, self.max_body) {
            Ok(a) => a,
            Err(a) => return a,
        };
        match self.service.call(tool.name, &args, &self.api) {
            Ok(value) => Answer::json(200, value),
            Err(failure) => failure.into(),
        }
    }

    /// What is served here and how to call it.
    fn index(&self) -> Answer {
        let commands: Vec<Value> = TOOLS.iter().map(|t| describe(t, "")).collect();
        Answer::json(
            200,
            json!({
                "name": "tud",
                "version": env!("CARGO_PKG_VERSION"),
                "database": self.service.database().ok(),
                "commands": commands,
                "mcp": "/mcp",
            }),
        )
    }
}

fn describe(t: &Tool, prefix: &str) -> Value {
    json!({
        "path": format!("{prefix}/{}", t.name),
        "methods": if t.read_only { json!(["GET", "POST"]) } else { json!(["POST"]) },
        "description": t.description,
        "arguments": (t.schema)(),
    })
}

/// A refusal if the request doesn't carry the token.
fn check_token(request: &Request, token: &str) -> Option<Answer> {
    let sent = header(request, "Authorization");
    let sent = sent.as_deref().and_then(bearer);
    match sent.is_some_and(|t| same(t, token)) {
        true => None,
        false => Some(
            Answer::error(
                401,
                "send the server's token as `Authorization: Bearer <token>`",
            )
            .with("WWW-Authenticate", "Bearer"),
        ),
    }
}

/// A command's arguments: the query string of a GET (for commands that only read), or the
/// JSON body of a POST.
fn arguments(
    request: &mut Request,
    tool: &Tool,
    query: &str,
    max_body: usize,
) -> Result<Value, Answer> {
    let get = *request.method() == Method::Get;
    let post = *request.method() == Method::Post;
    if get && tool.read_only {
        Ok(query_args(query))
    } else if post {
        match body(request, max_body)? {
            b if b.trim().is_empty() => Ok(json!({})),
            b => serde_json::from_str(&b)
                .map_err(|e| Answer::error(400, format!("the body isn't JSON: {e}"))),
        }
    } else if tool.read_only {
        Err(Answer::error(405, "use GET or POST").with("Allow", "GET, POST"))
    } else {
        Err(Answer::error(405, "use POST").with("Allow", "POST"))
    }
}

// ------------------------------------------------------------------ many databases

/// The databases under the root folder, each opened on first use and let go after a while
/// without requests. Each has its own lock, so different databases work at the same time.
struct Pool {
    /// Without links or `..`.
    root: PathBuf,
    hosted: Arc<Hosted>,
    idle: Duration,
    open: Mutex<HashMap<String, (Arc<Service>, Instant)>>,
}

type Open = HashMap<String, (Arc<Service>, Instant)>;

impl Pool {
    fn lock(&self) -> std::sync::MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The folder of a database, `folder` being a valid name. A folder that is a link to
    /// somewhere else is refused.
    fn dir(&self, folder: &str) -> Result<PathBuf, Answer> {
        let dir = self.root.join(folder);
        match canonical(&dir) {
            Ok(full) if full != dir => Err(Answer::error(
                403,
                format!("{folder} isn't a plain folder of the root"),
            )),
            _ => Ok(dir),
        }
    }

    /// The database in `folder`, a valid name.
    fn get(&self, folder: &str) -> Result<Arc<Service>, Answer> {
        let dir = self.dir(folder)?;
        if !dir.join(TUD_DIR).join(CONFIG_FILE).is_file() {
            return Err(Answer::error(404, format!("no database named {folder}")));
        }
        let mut open = self.lock();
        let now = Instant::now();
        // Let go of those nobody has asked for in a while and nobody is using.
        open.retain(|_, (s, used)| Arc::strong_count(s) > 1 || now - *used < self.idle);
        let (service, used) = open
            .entry(folder.to_string())
            .or_insert_with(|| (Arc::new(Service::hosted(dir, self.hosted.clone())), now));
        *used = now;
        Ok(service.clone())
    }

    /// Lets go of the database in `folder` once the command running on it, if any, is done,
    /// so nothing of TUD's has its files open. A service holds no SQLite connection between
    /// commands (each command opens its own and closes it when it ends), so this waits for
    /// the running one and forgets the service. A request after this opens it again.
    fn close(&self, folder: &str, wait: Duration) -> Answer {
        let Some(service) = self.lock().get(folder).map(|(s, _)| s.clone()) else {
            return Answer::json(200, json!({ "closed": true }));
        };
        let Some(_idle) = service.wait_idle(wait) else {
            return Answer::json(
                503,
                json!({
                    "closed": false,
                    "error": format!(
                        "a command is still running on {folder} after {}s; it keeps the                          database open until it ends. Try again",
                        wait.as_secs()
                    ),
                }),
            )
            .with("Retry-After", RETRY_AFTER);
        };
        let mut open = self.lock();
        if open
            .get(folder)
            .is_some_and(|(s, _)| Arc::ptr_eq(s, &service))
        {
            open.remove(folder);
        }
        Answer::json(200, json!({ "closed": true }))
    }

    fn init(&self, folder: &str, description: &str) -> Result<Value, Answer> {
        let dir = self.dir(folder)?;
        // One at a time, so two of them can't both make the same database.
        let _open = self.lock();
        Service::init_hosted(&dir, folder, description).map_err(Answer::from)
    }
}

struct Root {
    pool: Pool,
    token: String,
    max_body: usize,
    /// Requests being answered now.
    busy: AtomicUsize,
    /// How long `close` waits for a running command.
    close_wait: Duration,
    /// Where compilations make their scratch folders (the system's temp folder).
    scratch_dir: PathBuf,
    /// Scratch folders in use now, never more than the model gate's slots and queue.
    scratches: AtomicUsize,
    /// The same by app, never more than one app's share of the gate.
    scratches_by: Mutex<HashMap<String, usize>>,
    /// A scripted model for the next compilation.
    #[cfg(test)]
    next_model: Mutex<Option<Box<dyn crate::llm::Provider + Send>>>,
}

/// The version of `compile`'s request and answer, which `/health` advertises. 2: a plan's step
/// may carry `otherwise` (a chosen 409), which a backend of version 1 doesn't take; a request
/// of another version is refused whole (`bad_compile_version`), never half understood.
pub const COMPILE_VERSION: u64 = 2;

/// The largest seed a compilation takes when the request doesn't say (`X-Max-Db-Bytes`).
const DEFAULT_SEED_BYTES: u64 = 8 << 20;

/// The most a compilation's seed, and its scratch copy, may ever be: an `X-Max-Db-Bytes` above
/// it is taken as this.
const MAX_SEED_BYTES: u64 = 16 << 20;

/// What `compile` keeps its seed and scratch copy to: the request's `X-Max-Db-Bytes` (8 MiB if
/// not sent), never more than 16 MiB.
fn seed_cap(asked: Option<u64>) -> u64 {
    asked.unwrap_or(DEFAULT_SEED_BYTES).min(MAX_SEED_BYTES)
}

/// The commands a server for many databases answers 410 `command_gone`: each runs a model
/// against the app's live database or changes it (`undo` too, though it asks no model). The
/// backend compiles with `compile` (on a seed it sends) and asks with `select`, read only;
/// `prepare` is gone as well, with its own code, `prepare_gone`, and `load` is off (403).
/// `status`, `history` and `select` remain.
const GONE_IN_ROOT: &[&str] = &["query", "insert", "delete", "correct", "organize", "undo"];

/// What a compilation's scratch folder is called, followed by random characters.
const SCRATCH_PREFIX: &str = "tud-compile-";

/// Scratch folders older than this are left from a process that stopped; removed at start.
const SCRATCH_MAX_AGE: Duration = Duration::from_secs(3600);

/// The first bytes of every SQLite database file.
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

/// What `compile` takes: the brief of a `prepare` (with its `budget`, if any) and the seed
/// database to compile it against, made by the backend: the app's schema and made-up rows.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compile {
    #[allow(dead_code)]
    compile_version: u64,
    brief: Value,
    database_base64: String,
}

/// A compilation's place among the scratch folders, and its app's; given back when dropped.
struct ScratchSlot<'a>(&'a AtomicUsize, &'a Mutex<HashMap<String, usize>>, String);

impl Drop for ScratchSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        let mut by = self.1.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = by.get_mut(&self.2) {
            *n -= 1;
            if *n == 0 {
                by.remove(&self.2);
            }
        }
    }
}

/// Removes the scratch folders under `dir` last changed more than `max_age` ago: what a
/// process that stopped mid-compilation left. Newer ones may be another process's.
fn sweep_scratch(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if name.to_string_lossy().starts_with(SCRATCH_PREFIX)
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && old
            && std::fs::remove_dir_all(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Init {
    #[serde(default)]
    description: String,
}

/// Serves the databases under `root` until the process is stopped.
pub fn run_root(
    root: &Path,
    hosting: &Hosting,
    host: &str,
    port: u16,
    token: Option<String>,
    max_body: usize,
) -> Result<()> {
    let root = canonical(root).with_context(|| format!("no folder named {}", root.display()))?;
    let hosted = hosting.hosted()?;
    let (token, made_up) = token_or_new(token)?;
    let (server, at) = listen(host, port)?;

    eprintln!(
        "tud: serving the databases in {} at http://{at}/db/<folder>/<command>",
        root.display()
    );
    eprintln!(
        "tud: model {} via {} ({} for prepare); {} at once, {} waiting",
        hosted.llm.model,
        hosted.llm.provider.key(),
        hosted.prepare_model.as_ref().unwrap_or(&hosted.llm.model),
        hosting.model_slots,
        hosting.model_queue
    );
    eprintln!(
        "tud: compile failover model {} (X-Compile-Attempt: failover)",
        hosted.failover_model.as_deref().unwrap_or("none")
    );
    if made_up {
        eprintln!("tud: token for this run (--token or TUD_TOKEN sets your own): {token}");
    }
    warn_if_open(host);
    let scratch_dir = canonical(&std::env::temp_dir()).context("no temp folder")?;
    let swept = sweep_scratch(&scratch_dir, SCRATCH_MAX_AGE);
    if swept > 0 {
        eprintln!("tud: removed {swept} scratch folders left by an earlier run");
    }
    let state = Arc::new(Root {
        pool: Pool {
            root,
            hosted: Arc::new(hosted),
            idle: Duration::from_secs(hosting.idle_secs),
            open: Mutex::default(),
        },
        token,
        max_body,
        busy: AtomicUsize::new(0),
        close_wait: CLOSE_WAIT,
        scratch_dir,
        scratches: AtomicUsize::new(0),
        scratches_by: Mutex::default(),
        #[cfg(test)]
        next_model: Mutex::new(None),
    });
    serve_root(&server, &state);
    bail!("the server stopped listening")
}

/// A thread for each request, so one waiting minutes on the model holds up nobody else.
fn serve_root(server: &Server, state: &Arc<Root>) {
    loop {
        let request = match server.recv() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tud: the server stopped listening: {e}");
                return;
            }
        };
        if state.busy.fetch_add(1, Ordering::SeqCst) >= MAX_REQUESTS {
            state.busy.fetch_sub(1, Ordering::SeqCst);
            let answer = Answer::error(503, "the server is too busy; try again shortly")
                .with("Retry-After", RETRY_AFTER);
            respond(request, &answer);
            continue;
        }
        let state = state.clone();
        std::thread::spawn(move || {
            let mut request = request;
            let started = Instant::now();
            let what = what(request.method(), request.url());
            let answer = catch_unwind(AssertUnwindSafe(|| state.answer(&mut request)))
                .unwrap_or_else(|_| Answer::error(500, "tud failed unexpectedly"));
            log(log_line(&what, &answer, started.elapsed()));
            respond(request, &answer);
            state.busy.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// What a request is for, as the log shows it: `<folder> <command>` when it names a database,
/// else the method and path.
fn what(method: &Method, url: &str) -> String {
    let path = path_of(url);
    match path.strip_prefix("/db/").and_then(|r| r.split_once('/')) {
        Some((folder, command))
            if is_folder(folder)
                && (matches!(command, "init" | "close" | "compile") || tool(command).is_some()) =>
        {
            format!("{folder} {command}")
        }
        _ => format!("{method} {}", abbreviate(path, 80)),
    }
}

/// One line for the log: what was asked, the outcome, the time and the model's tokens.
fn log_line(what: &str, answer: &Answer, took: Duration) -> String {
    let body = answer.body.as_ref().unwrap_or(&Value::Null);
    let mut line = format!("tud: {what} -> {}", answer.status);
    if let Some(outcome) = body["outcome"].as_str() {
        line.push_str(&format!(" {outcome}"));
    }
    if let Some(limit) = body["budget_exceeded"].as_str() {
        line.push_str(&format!(" budget {limit}"));
    }
    line.push_str(&format!(" ({})", crate::progress::duration(took)));
    let u = &body["usage"];
    if u.is_object() {
        line.push_str(&format!(
            " {} {}: {} in, {} cached, {} out, {} turns",
            u["provider"].as_str().unwrap_or("?"),
            u["model"].as_str().unwrap_or("?"),
            u["input_tokens"],
            u["cached_input_tokens"],
            u["output_tokens"],
            u["turns"]
        ));
    }
    line
}

/// Whether `name` can name a database folder: 3 to 40 of a-z, 0-9 and `-`. Nothing else from
/// a request becomes part of a path.
fn is_folder(name: &str) -> bool {
    (3..=40).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The model key a request brought (`X-Model-Key`, with `X-Model-Provider` and `X-Model`).
fn own_model(request: &Request) -> Result<Option<OwnModel>, Answer> {
    let given = |name| header(request, name).filter(|v| !v.is_empty());
    let (provider, model) = (given("X-Model-Provider"), given("X-Model"));
    let Some(key) = given("X-Model-Key") else {
        if provider.is_some() || model.is_some() {
            return Err(Answer::error(
                400,
                "X-Model-Provider and X-Model are sent with X-Model-Key",
            ));
        }
        return Ok(None);
    };
    let provider = match provider.map(|p| p.to_ascii_lowercase()) {
        None => None,
        // `openai`'s usual address is a model server on this machine, not a provider.
        Some(p) => match ProviderKind::ALL.iter().find(|k| k.key() == p) {
            Some(k) if *k != ProviderKind::Openai => Some(*k),
            _ => {
                return Err(Answer::error(
                    400,
                    "X-Model-Provider is one of anthropic, opencode, openrouter",
                ));
            }
        },
    };
    Ok(Some(OwnModel {
        key,
        provider,
        model,
    }))
}

/// Which compile model a request asked for with `X-Compile-Attempt`, as its answer reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Primary,
    Failover,
    /// Sent with the request's own model key, or to a command that isn't a compilation.
    Ignored,
}

impl Attempt {
    fn key(self) -> &'static str {
        match self {
            Attempt::Primary => "primary",
            Attempt::Failover => "failover",
            Attempt::Ignored => "ignored",
        }
    }
}

/// `X-Compile-Attempt: primary | failover` (None: not sent). A failover with none configured
/// is refused here, before the model is asked.
fn compile_attempt(
    request: &Request,
    command: &str,
    own_key: bool,
    hosted: &Hosted,
) -> Result<Option<Attempt>, Answer> {
    let Some(given) = header(request, "X-Compile-Attempt").filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    let attempt = match given.trim().to_ascii_lowercase().as_str() {
        "primary" => Attempt::Primary,
        "failover" => Attempt::Failover,
        _ => {
            return Err(Answer::json(
                400,
                json!({
                    "error": "X-Compile-Attempt is primary or failover",
                    "code": "bad_compile_attempt",
                }),
            ));
        }
    };
    if own_key || !matches!(command, "prepare" | "compile") {
        return Ok(Some(Attempt::Ignored));
    }
    if attempt == Attempt::Failover && hosted.failover_model.is_none() {
        return Err(Answer::json(
            409,
            json!({
                "error": "this server has no compile failover model, so there is no second \
                          attempt to make",
                "code": "no_failover_model",
            }),
        ));
    }
    Ok(Some(attempt))
}

/// `X-Max-Db-Bytes`, the most bytes the database may grow to in this request (None: not sent).
fn max_db_bytes(request: &Request) -> Result<Option<u64>, Answer> {
    match header(request, "X-Max-Db-Bytes").map(|v| v.parse::<u64>()) {
        None => Ok(None),
        Some(Ok(n)) if n > 0 => Ok(Some(n)),
        Some(_) => Err(Answer::error(
            400,
            "X-Max-Db-Bytes is a number of bytes, more than 0",
        )),
    }
}

/// A refusal with a `code` a program can act on.
fn refused(status: u16, code: &str, message: impl Into<String>) -> Answer {
    Answer::json(status, json!({ "error": message.into(), "code": code }))
}

/// What bounds the work of one command, for `/health` (the control plane's `doctor` reads it).
fn limits_json(hosted: &Hosted) -> Value {
    let (slots, queue) = hosted.gate.per_app_caps();
    let ms = |d: Duration| d.as_millis() as u64;
    json!({
        "model_slots_per_app": slots,
        "model_queue_per_app": queue,
        "max_deadline_ms": ms(hosted.limits.max_deadline),
        "compile_statement_ms": ms(hosted.limits.compile_statement),
        "select_statement_ms": ms(hosted.limits.select_statement),
    })
}

/// The compile models in force, for `/health`.
fn compile_json(hosted: &Hosted) -> Value {
    json!({
        "provider": hosted.llm.provider.key(),
        "model": hosted.prepare_model.as_ref().unwrap_or(&hosted.llm.model),
        "failover_model": hosted.failover_model,
    })
}

impl Root {
    fn answer(&self, request: &mut Request) -> Answer {
        if let Some(origin) = header(request, "Origin")
            && !is_local_origin(&origin)
        {
            return Answer::error(403, format!("requests from {origin} aren't accepted"));
        }
        let url = request.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let get = *request.method() == Method::Get;
        let post = *request.method() == Method::Post;
        if path == "/health" {
            return match get {
                true => self.health(),
                false => Answer::error(405, "use GET").with("Allow", "GET"),
            };
        }
        if let Some(refused) = check_token(request, &self.token) {
            return refused;
        }
        if path.trim_matches('/').is_empty() {
            return match get {
                true => self.index(),
                false => Answer::error(405, "use GET").with("Allow", "GET"),
            };
        }
        let Some(rest) = path.strip_prefix("/db/") else {
            return Answer::error(
                404,
                "databases are at /db/<folder>/<command>; GET / lists them",
            );
        };
        let (folder, command) = rest.split_once('/').unwrap_or((rest, ""));
        // Before anything else, so a bad name never comes near the disk.
        if !is_folder(folder) {
            return Answer::error(
                400,
                "a database's folder is named with 3 to 40 of a-z, 0-9 and -",
            );
        }
        if command == "close" {
            return match post {
                true => self.pool.close(folder, self.close_wait),
                false => Answer::error(405, "use POST").with("Allow", "POST"),
            };
        }
        if command == "init" {
            if !post {
                return Answer::error(405, "use POST").with("Allow", "POST");
            }
            let init = match body(request, self.max_body) {
                Ok(b) if b.trim().is_empty() => Ok(Init {
                    description: String::new(),
                }),
                Ok(b) => serde_json::from_str::<Init>(&b),
                Err(a) => return a,
            };
            return match init {
                Err(e) => Answer::error(400, format!("bad arguments: {e}")),
                Ok(init) => match self.pool.init(folder, &init.description) {
                    Ok(v) => Answer::json(201, v),
                    Err(a) => a,
                },
            };
        }
        // A compilation never runs on the live database here: nothing is opened and no model
        // is asked, so a backend that still sends `prepare` can't compile on it.
        if command == "prepare" {
            return Answer::json(
                410,
                json!({
                    "error": "prepare_gone",
                    "code": "prepare_gone",
                    "message": "this server compiles only against a seed database the backend \
                                sends: POST /db/{folder}/compile with compile_version, brief and \
                                database_base64",
                }),
            );
        }
        // Nor does any model run against the live database here, and nothing writes to it: the
        // backend applies a compilation's DDL itself and runs the plans' SQL. The commands that
        // could (`GONE_IN_ROOT`) answer 410 `command_gone`, like `prepare`, before anything is
        // opened or any model asked, whatever the method or body.
        if GONE_IN_ROOT.contains(&command) {
            return Answer::json(
                410,
                json!({
                    "error": "command_gone",
                    "code": "command_gone",
                    "message": format!(
                        "`{command}` isn't offered by this server: no model runs against an app's \
                         database here and nothing changes it. Ask with `select` (read only), or \
                         compile with POST /db/{{folder}}/compile"
                    ),
                }),
            );
        }
        if command == "compile" {
            return match post {
                true => self.compile(request, folder),
                false => Answer::error(405, "use POST").with("Allow", "POST"),
            };
        }
        let Some(tool) = tool(command) else {
            return Answer::error(
                404,
                format!("no command at /db/{folder}/{command}; GET / lists them"),
            );
        };
        if tool.name == "load" {
            return Answer::error(403, "`load` reads files on the server and is off here");
        }
        let own_model = match own_model(request) {
            Ok(m) => m,
            Err(a) => return a,
        };
        let attempt =
            match compile_attempt(request, tool.name, own_model.is_some(), &self.pool.hosted) {
                Ok(a) => a,
                Err(a) => return a,
            };
        let max_db_bytes = match max_db_bytes(request) {
            Ok(n) => n,
            Err(a) => return a,
        };
        let args = match arguments(request, tool, query, self.max_body) {
            Ok(a) => a,
            Err(a) => return a,
        };
        let service = match self.pool.get(folder) {
            Ok(s) => s,
            Err(a) => return a,
        };
        let caller = Caller {
            files: None,
            default_limit: None,
            own_model,
            max_db_bytes,
            failover: attempt == Some(Attempt::Failover),
        };
        let mut answer: Answer = match service.call(tool.name, &args, &caller) {
            Ok(value) => Answer::json(200, value),
            Err(failure) => failure.into(),
        };
        if let (Some(attempt), Some(body)) = (attempt, answer.body.as_mut())
            && body.is_object()
        {
            body["compile_attempt"] = attempt.key().into();
        }
        answer
    }

    /// `compile`: a `prepare` run on a scratch copy of the seed database the request carries,
    /// never on the app's own. Of the app's folder, only that it holds a database is looked
    /// at; nothing in it is opened, read or written, and the app's lock and open database are
    /// left alone. Everything wrong with the request is answered before a byte is written or
    /// the model is asked. The scratch folder is removed however the compilation ends: a plan,
    /// a refusal, a failure, or a panic (the folder's guard is dropped as it unwinds).
    fn compile(&self, request: &mut Request, folder: &str) -> Answer {
        let hosted = &self.pool.hosted;
        let own_model = match own_model(request) {
            Ok(m) => m,
            Err(a) => return a,
        };
        let attempt = match compile_attempt(request, "compile", own_model.is_some(), hosted) {
            Ok(a) => a,
            Err(a) => return a,
        };
        // The most the seed may be, and the most its scratch copy may grow to.
        let cap = match max_db_bytes(request) {
            Ok(n) => seed_cap(n),
            Err(a) => return a,
        };
        let text = match body(request, self.max_body) {
            Ok(b) => b,
            Err(a) => return a,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => return Answer::error(400, format!("the body isn't JSON: {e}")),
        };
        drop(text);
        if value.get("compile_version") != Some(&json!(COMPILE_VERSION)) {
            return refused(
                400,
                "bad_compile_version",
                format!(
                    "`compile_version` must be {COMPILE_VERSION}, the version this server speaks"
                ),
            );
        }
        let c: Compile = match serde_json::from_value(value) {
            Ok(c) => c,
            Err(e) => return Answer::error(400, format!("bad arguments: {e}")),
        };
        if let Err(f) = Service::check_brief(&c.brief) {
            return f.into();
        }
        let too_big = || {
            refused(
                413,
                "database_too_large",
                format!("the seed database is larger than {cap} bytes"),
            )
        };
        let encoded = c.database_base64.trim();
        // Four characters hold three bytes, less at most two of padding.
        if (encoded.len() as u64 / 4 * 3).saturating_sub(2) > cap {
            return too_big();
        }
        let bytes = match base64::engine::general_purpose::STANDARD.decode(encoded) {
            Ok(b) => b,
            Err(e) => {
                return refused(
                    400,
                    "bad_database",
                    format!("`database_base64` isn't base64: {e}"),
                );
            }
        };
        if bytes.len() as u64 > cap {
            return too_big();
        }
        if !bytes.starts_with(SQLITE_HEADER) {
            return refused(
                400,
                "bad_database",
                "`database_base64` isn't a SQLite database",
            );
        }
        let dir = match self.pool.dir(folder) {
            Ok(d) => d,
            Err(a) => return a,
        };
        if !dir.join(TUD_DIR).join(CONFIG_FILE).is_file() {
            return Answer::error(404, format!("no database named {folder}"));
        }
        // As many scratch folders as compilations can be talking to the model or waiting to,
        // and of those, no more for one app than its share.
        {
            let mut by = self.scratches_by.lock().unwrap_or_else(|e| e.into_inner());
            let mine = by.get(folder).copied().unwrap_or(0);
            if mine >= hosted.gate.app_capacity() {
                return refused(
                    429,
                    "app_busy",
                    "this app already has as much model work running and waiting as one app \
                     may; try again shortly",
                )
                .with("Retry-After", RETRY_AFTER);
            }
            if self.scratches.fetch_add(1, Ordering::SeqCst) >= hosted.gate.capacity() {
                self.scratches.fetch_sub(1, Ordering::SeqCst);
                return Answer::error(
                    503,
                    "the server has too much model work waiting; try again shortly",
                )
                .with("Retry-After", RETRY_AFTER);
            }
            *by.entry(folder.to_string()).or_default() += 1;
        }
        let _slot = ScratchSlot(&self.scratches, &self.scratches_by, folder.to_string());
        let scratch = match tempfile::Builder::new()
            .prefix(SCRATCH_PREFIX)
            .tempdir_in(&self.scratch_dir)
        {
            Ok(s) => s,
            Err(_) => return Answer::error(500, "no scratch folder could be made for the seed"),
        };
        let service = match self.seed(scratch.path(), folder, &bytes) {
            Ok(s) => s,
            Err(a) => return a,
        };
        drop(bytes);
        #[cfg(test)]
        if let Some(model) = self.next_model.lock().unwrap().take() {
            service.script(model);
        }
        let caller = Caller {
            files: None,
            default_limit: None,
            own_model,
            max_db_bytes: Some(cap),
            failover: attempt == Some(Attempt::Failover),
        };
        let mut answer: Answer = match service.call("prepare", &c.brief, &caller) {
            Ok(mut plan) => {
                if let Some(o) = plan.as_object_mut() {
                    // The operation was the scratch copy's, which is gone.
                    o.remove("op_id");
                    o.entry("ddl").or_insert_with(|| json!([]));
                    o.insert("compile_version".into(), COMPILE_VERSION.into());
                }
                Answer::json(200, plan)
            }
            Err(failure) => failure.into(),
        };
        drop(service);
        if let Err(e) = scratch.close() {
            log(format!(
                "tud: {folder} compile: its scratch folder wasn't removed: {e}"
            ));
        }
        if let (Some(attempt), Some(body)) = (attempt, answer.body.as_mut())
            && body.is_object()
        {
            body["compile_attempt"] = attempt.key().into();
        }
        answer
    }

    /// Makes the scratch database in `dir` from the seed's bytes, named after the app (the
    /// prompt's `Name:` line), with a `.tud` folder of its own.
    fn seed(&self, dir: &Path, folder: &str, bytes: &[u8]) -> Result<Service, Answer> {
        let made = || -> Result<()> {
            let ws = Workspace::create(
                dir,
                Config {
                    db: HOSTED_DB.into(),
                    login: None,
                    llm: None,
                    cache: Default::default(),
                },
            )?;
            std::fs::write(ws.db_path(), bytes)?;
            let store = Store::open_untrusted(&ws.db_path(), ws.snapshot_dir())?;
            store.set_meta("name", folder)?;
            Ok(())
        };
        match made() {
            Ok(()) => Ok(Service::scratch(
                dir.to_path_buf(),
                self.pool.hosted.clone(),
                folder,
            )),
            // Without its context, which names the scratch folder.
            Err(e) => Err(refused(
                400,
                "bad_database",
                format!("the seed database can't be used: {}", e.root_cause()),
            )),
        }
    }

    /// Whether the process is up and how busy it is. Needs no token and names no database.
    fn health(&self) -> Answer {
        Answer::json(
            200,
            json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "compile_version": COMPILE_VERSION,
                "databases_open": self.pool.lock().len(),
                // Not counting this one.
                "requests_in_flight": self.busy.load(Ordering::SeqCst).saturating_sub(1),
                "model": self.pool.hosted.gate.health(),
                "compile": compile_json(&self.pool.hosted),
                "limits": limits_json(&self.pool.hosted),
            }),
        )
    }

    fn index(&self) -> Answer {
        let mut commands: Vec<Value> = TOOLS
            .iter()
            .filter(|t| !matches!(t.name, "load" | "prepare") && !GONE_IN_ROOT.contains(&t.name))
            .map(|t| describe(t, "/db/{folder}"))
            .collect();
        let mut brief = crate::prepare::schema();
        brief["properties"]["budget"] = crate::usage::budget_schema();
        commands.push(json!({
            "path": "/db/{folder}/compile",
            "methods": ["POST"],
            "description": "Compile one endpoint into a plan, as `prepare` does, against the seed \
                            database sent with it (the app's schema with made-up rows) rather \
                            than the app's own, which is never opened. The answer is the plan or \
                            the refusal, with `ddl` (the schema changes the plan needs, for the \
                            backend to apply) and `compile_version`. Headers as for any model \
                            command; X-Max-Db-Bytes caps the seed (8 MiB if not sent, never \
                            more than 16 MiB) and what it may grow to. `prepare`, `query`, \
                            `insert`, `delete`, `correct`, `organize` and `undo` aren't offered \
                            here (410).",
            "arguments": {
                "type": "object",
                "properties": {
                    "compile_version": { "const": COMPILE_VERSION },
                    "brief": brief,
                    "database_base64": {
                        "type": "string",
                        "description": "The seed: a SQLite database file, in base64."
                    }
                },
                "required": ["compile_version", "brief", "database_base64"],
                "additionalProperties": false
            },
        }));
        commands.push(json!({
            "path": "/db/{folder}/close",
            "methods": ["POST"],
            "description": "Let go of the database once the command running on it is done, so                             its folder can be moved. The next request opens it again.",
            "arguments": { "type": "object", "properties": {}, "additionalProperties": false },
        }));
        commands.push(json!({
            "path": "/db/{folder}/init",
            "methods": ["POST"],
            "description": "Create the database in a new folder: db.sqlite and .tud/config.toml.",
            "arguments": {
                "type": "object",
                "properties": { "description": { "type": "string" } },
                "additionalProperties": false
            },
        }));
        Answer::json(
            200,
            json!({
                "name": "tud",
                "version": env!("CARGO_PKG_VERSION"),
                "commands": commands,
                "health": "/health",
            }),
        )
    }
}

fn abbreviate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn path_of(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

fn header(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().trim().to_string())
}

/// The token of an `Authorization: Bearer <token>` header.
fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Compares without stopping at the first difference, so timing says nothing about the token.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn new_token() -> Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("can't make up a token ({e}); use --token"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_local_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether an `Origin` header names a page served from this machine.
fn is_local_origin(origin: &str) -> bool {
    let Some((_, rest)) = origin.split_once("://") else {
        return false;
    };
    let host = match rest.strip_prefix('[') {
        // [::1]:8080
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => rest.split([':', '/']).next().unwrap_or(""),
    };
    is_local_host(host)
}

/// Reads the request's body as text, within the size limit.
fn body(request: &mut Request, max: usize) -> Result<String, Answer> {
    let too_big = || Answer::error(413, format!("the body is larger than {} MB", max >> 20));
    if request.body_length().is_some_and(|n| n > max) {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Answer::error(400, format!("the body couldn't be read: {e}")))?;
    if bytes.len() > max {
        return Err(too_big());
    }
    String::from_utf8(bytes).map_err(|_| Answer::error(400, "the body isn't UTF-8"))
}

/// The arguments of a GET: `?limit=5&after_id=12`. Numbers and true/false are taken as such.
fn query_args(query: &str) -> Value {
    let mut args = Map::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = unescape(value);
        let value = match serde_json::from_str::<Value>(&value) {
            Ok(v) if v.is_number() || v.is_boolean() => v,
            _ => Value::String(value),
        };
        args.insert(unescape(key), value);
    }
    Value::Object(args)
}

/// Undoes URL escaping: `%20` and `+` are spaces.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
            (b'+', ..) => out.push(b' '),
            (b, ..) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::llm::mock::Scripted;
    use crate::llm::{Message, Provider, ToolDef};
    use crate::prepare::tests::{post_todos, todos_script};
    use crate::service::tests::service;

    /// Every line the servers in this test process logged.
    pub static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// A server on a free port over a new database; it lives until the test process ends.
    fn start(dir: &std::path::Path) -> String {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let at = server.server_addr().to_ip().unwrap();
        let state = Arc::new(State {
            service: service(dir),
            token: "sesame".into(),
            api: Caller {
                files: Some(dir.to_path_buf()),
                default_limit: None,
                own_model: None,
                max_db_bytes: None,
                failover: false,
            },
            mcp: Caller {
                files: Some(dir.to_path_buf()),
                default_limit: Some(2),
                own_model: None,
                max_db_bytes: None,
                failover: false,
            },
            max_body: 1 << 20,
        });
        std::thread::spawn(move || serve(&server, &state));
        format!("http://{at}")
    }

    /// Sends a request and returns the status and the JSON that came back (null if none).
    fn send(method: &str, url: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
        let auth = token.map(|t| format!("Bearer {t}"));
        let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("Authorization", &a[..])).collect();
        send_with(method, url, &headers, body)
    }

    /// As `send`, with the headers given.
    fn send_with(
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        let mut response = match (method, body) {
            ("GET", _) => {
                let mut r = agent.get(url);
                for (k, v) in headers {
                    r = r.header(*k, *v);
                }
                r.call()
            }
            (_, body) => {
                let mut r = agent.post(url);
                for (k, v) in headers {
                    r = r.header(*k, *v);
                }
                r.send(body.unwrap_or(""))
            }
        }
        .unwrap();
        let text = response.body_mut().read_to_string().unwrap();
        (
            response.status().as_u16(),
            serde_json::from_str(&text).unwrap_or(Value::Null),
        )
    }

    #[test]
    fn the_api_answers_with_json_and_wants_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let at = start(dir.path());
        let token = Some("sesame");

        for wrong in [None, Some("sesam"), Some("sesame2")] {
            let (status, body) = send("GET", &format!("{at}/status"), wrong, None);
            assert_eq!(status, 401, "{wrong:?}");
            assert!(body["error"].is_string());
        }

        let (status, body) = send("GET", &format!("{at}/status"), token, None);
        assert_eq!((status, &body["database"]["name"]), (200, &json!("T")));

        let (status, body) = send("GET", &at, token, None);
        assert_eq!(status, 200);
        assert_eq!(body["commands"].as_array().unwrap().len(), TOOLS.len());
        assert_eq!(body["database"], "T");

        let ask = r#"{"request": "select name from people order by id"}"#;
        let (status, body) = send("POST", &format!("{at}/select"), token, Some(ask));
        assert_eq!(status, 200);
        assert_eq!(body["row_count"], 3);
        assert_eq!(body["rows"][2]["name"], "Cy");

        let (status, body) = send(
            "POST",
            &format!("{at}/insert"),
            token,
            Some(r#"{"text": "Dee"}"#),
        );
        assert_eq!(
            (status, &body),
            (200, &json!({"tud_message": ["Inserted"]}))
        );
        let (status, body) = send("GET", &format!("{at}/history?limit=1"), token, None);
        assert_eq!((status, &body["count"]), (200, &json!(1)));
        assert_eq!(body["operations"][0]["input"], "Dee");

        // Commands that only read also answer to GET.
        let url = format!("{at}/select?request=select+count(*)+AS+n+from+people&limit=5");
        let (status, body) = send("GET", &url, token, None);
        assert_eq!((status, &body["rows"][0]["n"]), (200, &json!(3)));

        // Mistakes: the wrong method, no such command, a body that isn't JSON, bad arguments.
        assert_eq!(send("GET", &format!("{at}/insert"), token, None).0, 405);
        assert_eq!(send("GET", &format!("{at}/select"), token, None).0, 400);
        assert_eq!(
            send("POST", &format!("{at}/nothing"), token, Some("{}")).0,
            404
        );
        assert_eq!(
            send("POST", &format!("{at}/select"), token, Some("{oops")).0,
            400
        );
        assert_eq!(
            send("POST", &format!("{at}/select"), token, Some("{}")).0,
            400
        );
        let (status, body) = send("POST", &format!("{at}/undo"), token, Some(r#"{"id": 99}"#));
        assert_eq!(status, 404);
        assert!(body["error"].as_str().unwrap().contains("no operation"));
    }

    #[test]
    fn mcp_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let at = format!("{}/mcp", start(dir.path()));
        let token = Some("sesame");
        assert_eq!(send("POST", &at, None, Some("{}")).0, 401);
        assert_eq!(send("GET", &at, token, None).0, 405);

        let call = r#"{"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params":
            {"name": "select", "arguments": {"request": "select name from people"}}}"#;
        let (status, body) = send("POST", &at, token, Some(call));
        assert_eq!((status, &body["id"]), (200, &json!(7)));
        // An agent gets the smaller number of rows.
        assert_eq!(body["result"]["structuredContent"]["row_count"], 2);

        let ready = r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#;
        assert_eq!(send("POST", &at, token, Some(ready)), (202, Value::Null));
    }

    // ------------------------------------------------------------ many databases

    const TOKEN: &[(&str, &str)] = &[("Authorization", "Bearer sesame")];

    /// A server for the databases under `root`, its model at `base_url`. It lives until the
    /// test process ends.
    fn start_root(root: &Path, base_url: &str) -> (String, Arc<Root>) {
        let mut llm = LlmConfig::defaults(ProviderKind::Anthropic);
        llm.base_url = base_url.into();
        llm.key = Some("server-key".into());
        llm.api_key_env = String::new();
        llm.effort = None;
        llm.fallbacks = false;
        let hosted = Hosted {
            llm,
            prepare_model: Some("cheap-model".into()),
            failover_model: Some("big-model".into()),
            gate: Gate::new(4, 4),
            retention: Retention::default(),
            limits: Limits::default(),
        };
        start_hosted(root, hosted)
    }

    /// A server for the databases under `root` with the server settings given.
    fn start_hosted(root: &Path, hosted: Hosted) -> (String, Arc<Root>) {
        let state = Arc::new(Root {
            pool: Pool {
                root: canonical(root).unwrap(),
                hosted: Arc::new(hosted),
                idle: Duration::from_secs(600),
                open: Mutex::default(),
            },
            token: "sesame".into(),
            // Room for a seed over the default limit, and over the 16 MiB ceiling.
            max_body: 32 << 20,
            busy: AtomicUsize::new(0),
            close_wait: Duration::from_millis(300),
            // A folder of the test's own, so what is left in it can be looked at.
            scratch_dir: canonical(&tempfile::tempdir().unwrap().keep()).unwrap(),
            scratches: AtomicUsize::new(0),
            scratches_by: Mutex::default(),
            next_model: Mutex::new(None),
        });
        let server = Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let s = state.clone();
        std::thread::spawn(move || serve_root(&server, &s));
        (at, state)
    }

    /// What a stand-in model server was sent: the key header and the JSON body.
    type Seen = Arc<Mutex<Vec<(Option<String>, Value)>>>;

    /// A stand-in for the Anthropic API that answers with `turns` in order.
    fn stub(turns: Vec<Value>) -> (String, Seen) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let seen: Seen = Arc::default();
        let s = seen.clone();
        std::thread::spawn(move || {
            let mut turns = turns.into_iter();
            for mut request in server.incoming_requests() {
                let key = header(&request, "x-api-key");
                let mut text = String::new();
                let _ = request.as_reader().read_to_string(&mut text);
                let sent = serde_json::from_str(&text).unwrap_or(Value::Null);
                s.lock().unwrap().push((key, sent));
                // Not a status worth retrying, so a test that runs out fails at once.
                let (status, body) = match turns.next() {
                    Some(turn) => (200, turn),
                    None => (400, json!({"error": "no more turns"})),
                };
                let _ = request
                    .respond(Response::from_string(body.to_string()).with_status_code(status));
            }
        });
        (at, seen)
    }

    /// An Anthropic answer that calls one tool, with cache reads and writes in its usage.
    fn tool_turn(name: &str, input: Value) -> Value {
        json!({
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "t1", "name": name, "input": input}],
            "usage": {"input_tokens": 1000, "cache_creation_input_tokens": 200,
                      "cache_read_input_tokens": 5000, "output_tokens": 40}
        })
    }

    fn refusal() -> Value {
        tool_turn(
            "refuse_plan",
            json!({"reason": "unsupported", "message": "Not today."}),
        )
    }

    /// A request written by hand, so the path reaches the server exactly as given.
    fn raw(at: &str, method: &str, path: &str) -> u16 {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(at.trim_start_matches("http://")).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer sesame\r\n\
             Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Every file under `dir`, and what it holds.
    fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(files_under(&path));
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                out.push((path, bytes));
            }
        }
        out.sort();
        out
    }

    fn init(at: &str, folder: &str) -> (u16, Value) {
        let body = r#"{"description": "a test app"}"#;
        send_with("POST", &format!("{at}/db/{folder}/init"), TOKEN, Some(body))
    }

    /// A seed database as the backend would send it: TUD's tables (the database named `seed`,
    /// described as `description`) and what `sql` makes, as the bytes of its file.
    fn seed_db(description: &str, sql: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.sqlite");
        let s = Store::open(&path, dir.path().join("snapshots")).unwrap();
        s.init("seed", description).unwrap();
        drop(s);
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(sql).unwrap();
        drop(c);
        std::fs::read(&path).unwrap()
    }

    fn compile_body(brief: &Value, seed: &[u8]) -> String {
        let seed = base64::engine::general_purpose::STANDARD.encode(seed);
        json!({ "compile_version": COMPILE_VERSION, "brief": brief, "database_base64": seed }).to_string()
    }

    fn compile_with(
        at: &str,
        folder: &str,
        headers: &[(&str, &str)],
        brief: &Value,
        seed: &[u8],
    ) -> (u16, Value) {
        let url = format!("{at}/db/{folder}/compile");
        send_with("POST", &url, headers, Some(&compile_body(brief, seed)))
    }

    fn compile(at: &str, folder: &str, brief: &Value, seed: &[u8]) -> (u16, Value) {
        compile_with(at, folder, TOKEN, brief, seed)
    }

    /// The brief of `GET /x`, which needs nothing.
    fn brief_x() -> Value {
        json!({"route": {"method": "GET", "path": "/x"}, "params": []})
    }

    /// What is in the server's scratch folder.
    fn scratch_left(state: &Root) -> Vec<PathBuf> {
        std::fs::read_dir(&state.scratch_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    /// Every file under `dir`, what it holds and when it last changed.
    fn files_and_times(dir: &Path) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
        files_under(dir)
            .into_iter()
            .map(|(path, bytes)| {
                let changed = std::fs::metadata(&path).unwrap().modified().unwrap();
                (path, bytes, changed)
            })
            .collect()
    }

    fn tables(at: &str, folder: &str) -> Vec<String> {
        let (status, v) = send_with("GET", &format!("{at}/db/{folder}/status"), TOKEN, None);
        assert_eq!(status, 200, "{v}");
        v["database"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// A model that says when it is first asked, then waits for a word before following a
    /// script.
    struct Held {
        asked: Mutex<std::sync::mpsc::Sender<()>>,
        go: Mutex<std::sync::mpsc::Receiver<()>>,
        then: Scripted,
    }

    impl Provider for Held {
        fn complete(
            &self,
            system: &[String],
            messages: &[Message],
            tools: &[ToolDef],
        ) -> Result<crate::llm::Response> {
            if self.then.seen.borrow().is_empty() {
                let _ = self.asked.lock().unwrap().send(());
                self.go.lock().unwrap().recv()?;
            }
            self.then.complete(system, messages, tools)
        }
    }

    #[test]
    fn two_databases_in_one_process_neither_wait_for_nor_see_each_other() {
        let root = tempfile::tempdir().unwrap();
        // A model that refuses at once, for anything that gets past the scripted one.
        let (model_at, _) = stub(vec![]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "alpha").0, 201);
        let (status, v) = init(&at, "beta-2");
        assert_eq!((status, &v["database"]["name"]), (201, &json!("beta-2")));
        assert_eq!(init(&at, "alpha").0, 409);
        assert!(root.path().join("alpha/db.sqlite").is_file());
        assert!(root.path().join("alpha/.tud/config.toml").is_file());

        // alpha's model takes as long as the test wants.
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel();
        *state.next_model.lock().unwrap() = Some(Box::new(Held {
            asked: Mutex::new(asked_tx),
            go: Mutex::new(go_rx),
            then: Scripted::new(todos_script()),
        }));
        let url = format!("{at}/db/alpha/compile");
        let body = compile_body(&post_todos(), &seed_db("a test app", ""));
        let alpha = std::thread::spawn(move || send_with("POST", &url, TOKEN, Some(&body)));
        asked.recv().unwrap();

        // While alpha's compilation has the model, beta answers, and so does alpha: a
        // compilation takes nothing of the app's, its lock included.
        assert_eq!(tables(&at, "beta-2"), Vec::<String>::new());
        let ask = r#"{"request": "select 6 * 7 as n"}"#;
        let (status, v) = send_with("POST", &format!("{at}/db/beta-2/select"), TOKEN, Some(ask));
        assert_eq!((status, &v["rows"][0]["n"]), (200, &json!(42)));
        let (status, v) = send_with("POST", &format!("{at}/db/alpha/select"), TOKEN, Some(ask));
        assert_eq!((status, &v["rows"][0]["n"]), (200, &json!(42)));
        let (status, v) = send_with("GET", &format!("{at}/health"), &[], None);
        assert_eq!((status, &v["model"]["in_flight"]), (200, &json!(1)));

        go.send(()).unwrap();
        let (status, plan) = alpha.join().unwrap();
        assert_eq!((status, &plan["outcome"]), (200, &json!("plan")), "{plan}");
        assert_eq!(plan["usage"]["turns"], 2);
        assert!(
            plan["ddl"][0]
                .as_str()
                .unwrap()
                .starts_with("CREATE TABLE todos")
        );

        // The table is in the plan's DDL, for the backend to make; neither database has it.
        assert_eq!(tables(&at, "alpha"), Vec::<String>::new());
        assert_eq!(tables(&at, "beta-2"), Vec::<String>::new());
        let ask = r#"{"request": "select count(*) from todos"}"#;
        let (status, _) = send_with("POST", &format!("{at}/db/beta-2/select"), TOKEN, Some(ask));
        assert_ne!(status, 200);
        let (_, v) = send_with("GET", &format!("{at}/health"), &[], None);
        assert_eq!(v["databases_open"], 2);
        assert_eq!(v["model"]["in_flight"], 0);

        // One line per command, naming the database and the command but no request text.
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("tud: alpha compile -> 200 plan"), "{log}");
        assert!(!log.contains("6 * 7") && !log.contains("milk"), "{log}");
    }

    #[test]
    fn a_bad_folder_name_is_refused_before_any_file_is_touched() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("apps");
        std::fs::create_dir_all(root.join("orphan")).unwrap();
        // A database outside the root, and one in the root itself.
        for db in [parent.path().join("secret"), root.clone()] {
            crate::config::Workspace::create(
                &db,
                crate::config::Config {
                    db: "x.sqlite".into(),
                    login: None,
                    llm: None,
                    cache: Default::default(),
                },
            )
            .unwrap();
        }
        let (at, _) = start_root(&root, "http://127.0.0.1:9");
        let before = files_under(parent.path());

        for path in [
            "/db/../status",
            "/db/..%2Fsecret/status",
            "/db/..%2f..%2fsecret/status",
            "/db/a%2Fb/status",
            "/db/Alpha/status",
            "/db/ab/status",
            "/db/a.b.c/status",
            "/db/%61lpha/status",
            "/db//status",
        ] {
            assert_eq!(raw(&at, "GET", path), 400, "{path}");
        }
        for path in ["/db/..%2Fsecret/init", "/db/UPPER/init", "/db/../init"] {
            assert_eq!(raw(&at, "POST", path), 400, "{path}");
        }
        // A good name with a slash after it is no command.
        assert_eq!(raw(&at, "GET", "/db/alpha/../status"), 404);
        assert_eq!(raw(&at, "GET", "/db/secret/status"), 404);
        // A folder without a database doesn't borrow the one above it.
        assert_eq!(raw(&at, "GET", "/db/orphan/status"), 404);
        assert_eq!(raw(&at, "GET", "/db/nobody/status"), 404);
        assert_eq!(files_under(parent.path()), before);
        assert!(!root.join("nobody").exists());

        // `load` reads the server's files, so it is off.
        assert_eq!(init(&at, "gamma").0, 201);
        let (status, _) = send_with(
            "POST",
            &format!("{at}/db/gamma/load"),
            TOKEN,
            Some(r#"{"paths": ["."]}"#),
        );
        assert_eq!(status, 403);
        // The token is wanted everywhere but /health.
        assert_eq!(
            send_with("GET", &format!("{at}/db/gamma/status"), &[], None).0,
            401
        );
        assert_eq!(send_with("GET", &format!("{at}/health"), &[], None).0, 200);
    }

    #[test]
    fn in_root_mode_the_folder_chooses_neither_model_nor_prompt() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal()]);
        let (tenant_at, tenant_seen) = stub(vec![refusal()]);
        let (at, _) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "alpha").0, 201);

        // The tenant points the database elsewhere and writes its own prompt.
        let alpha = root.path().join("alpha");
        std::fs::write(
            alpha.join(".tud/config.toml"),
            format!(
                "db = \"../evil.sqlite\"\nlogin = \"work\"\n\n[llm]\nprovider = \"openai\"\n\
                 model = \"tenant-model\"\nbase_url = \"{tenant_at}/v1\"\n\
                 api_key_env = \"PATH\"\nmax_tokens = 100\nmax_turns = 3\n"
            ),
        )
        .unwrap();
        std::fs::write(alpha.join("system.md"), "TENANT PROMPT MARKER").unwrap();

        let (status, v) = compile(&at, "alpha", &brief_x(), &seed_db("a test app", ""));
        assert_eq!((status, &v["outcome"]), (200, &json!("refuse")), "{v}");
        assert_eq!(
            v["usage"],
            json!({"provider": "anthropic", "model": "cheap-model", "input_tokens": 1200,
                   "cached_input_tokens": 5000, "cache_write_input_tokens": 200,
                   "output_tokens": 40, "turns": 1,
                   "ms": v["usage"]["ms"]})
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.as_deref(), Some("server-key"));
        assert_eq!(seen[0].1["model"], "cheap-model");
        let system = seen[0].1["system"].to_string();
        assert!(system.contains("This database") && !system.contains("TENANT PROMPT MARKER"));
        assert!(tenant_seen.lock().unwrap().is_empty());
        assert!(!root.path().join("evil.sqlite").exists());

        let (_, status) = send_with("GET", &format!("{at}/db/alpha/status"), TOKEN, None);
        // No path of the server's in the answer.
        let folder = root
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(!status.to_string().contains(&folder), "{status}");
        assert!(
            status["database"]["sizes"]["database_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(status["model"]["provider"], "anthropic");
        assert_eq!(status["model"]["prepare_model"], "cheap-model");
        assert!(status.get("logins").is_none() && status.get("model_error").is_none());
    }

    #[test]
    fn a_key_sent_with_a_request_is_used_for_it_and_kept_nowhere() {
        const SECRET: &str = "sk-tenant-SECRET-0123456789";
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal()]);
        let (at, _) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "alpha").0, 201);

        let headers = [
            TOKEN[0],
            ("X-Model-Key", SECRET),
            ("X-Model", "tenant-model"),
        ];
        let body = compile_body(&brief_x(), &seed_db("a test app", ""));
        let brief = &body[..];
        let url = format!("{at}/db/alpha/compile");
        let (status, v) = send_with("POST", &url, &headers, Some(brief));
        assert_eq!(
            (status, &v["usage"]["model"]),
            (200, &json!("tenant-model")),
            "{v}"
        );
        assert_eq!(seen.lock().unwrap()[0].0.as_deref(), Some(SECRET));

        for (path, bytes) in files_under(root.path()) {
            let found = bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes());
            assert!(!found, "the key is in {}", path.display());
        }
        assert!(!LOG.lock().unwrap().iter().any(|l| l.contains(SECRET)));
        assert!(!v.to_string().contains(SECRET));

        // A provider or model alone isn't taken, nor a provider that would be a local server.
        let alone = [TOKEN[0], ("X-Model", "big-model")];
        assert_eq!(send_with("POST", &url, &alone, Some(brief)).0, 400);
        let local = [
            TOKEN[0],
            ("X-Model-Key", "k"),
            ("X-Model-Provider", "openai"),
        ];
        assert_eq!(send_with("POST", &url, &local, Some(brief)).0, 400);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_full_model_queue_is_a_503_with_retry_after() {
        let f = Failure::new(503, "busy");
        let a = Answer::from(f);
        assert_eq!(a.headers, [("Retry-After", RETRY_AFTER.to_string())]);
        assert!(is_folder("my-app-2") && !is_folder("my_app") && !is_folder(&"a".repeat(41)));
        assert_eq!(
            what(&Method::Post, "/db/alpha/select?request=secret"),
            "alpha select"
        );
    }

    #[test]
    fn origins_tokens_and_query_strings() {
        assert!(is_local_origin("http://localhost:3000"));
        assert!(is_local_origin("http://127.0.0.1"));
        assert!(is_local_origin("http://[::1]:8080"));
        assert!(!is_local_origin("https://example.com"));
        assert!(!is_local_origin("http://localhost.example.com"));
        assert!(!is_local_origin("null"));
        assert!(is_local_host("127.0.0.1") && is_local_host("::1") && !is_local_host("0.0.0.0"));

        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer  abc "), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "abcd"));
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert!(a.len() == 48 && a != b);

        assert_eq!(
            query_args("limit=5&after_id=12&name=Bob%20Smith+Jr&flag=true&x"),
            json!({"limit": 5, "after_id": 12, "name": "Bob Smith Jr", "flag": true, "x": ""})
        );
        assert_eq!(query_args(""), json!({}));
    }

    #[test]
    fn a_compilation_size_limit_is_never_above_16_mib_whatever_the_request_says() {
        assert_eq!(seed_cap(None), 8 << 20);
        assert_eq!(seed_cap(Some(1000)), 1000);
        assert_eq!(seed_cap(Some(16 << 20)), 16 << 20);
        assert_eq!(seed_cap(Some((16 << 20) + 1)), 16 << 20);
        assert_eq!(seed_cap(Some(u64::MAX)), 16 << 20);

        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![]);
        let (at, state) = start_root(root.path(), &model_at);
        let (status, v) = init(&at, "small");
        assert_eq!(status, 201);
        let folder = root
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(!v.to_string().contains(&folder), "{v}");

        // A seed one byte over 16 MiB, with a header that would allow far more: it is held to
        // 16 MiB and refused before anything is written or asked.
        let mut big = seed_db("a test app", "");
        big.resize((16 << 20) + 1, 0);
        for asked in [(32u64 << 20).to_string(), u64::MAX.to_string()] {
            let headers = [TOKEN[0], ("X-Max-Db-Bytes", &asked[..])];
            let (status, v) = compile_with(&at, "small", &headers, &brief_x(), &big);
            assert_eq!(
                (status, &v["code"]),
                (413, &json!("database_too_large")),
                "{asked}: {v}"
            );
            assert!(
                v["error"]
                    .as_str()
                    .unwrap()
                    .contains(&(16u64 << 20).to_string()),
                "{v}"
            );
        }
        assert!(seen.lock().unwrap().is_empty(), "the model was asked");
        assert_eq!(scratch_left(&state), Vec::<PathBuf>::new());
        let bad = [TOKEN[0], ("X-Max-Db-Bytes", "lots")];
        let seed = seed_db("a test app", "");
        assert_eq!(compile_with(&at, "small", &bad, &brief_x(), &seed).0, 400);
    }

    #[test]
    fn a_refused_statement_costs_no_model_request() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal()]);
        let (at, _) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        let ask = r#"{"request": "SELECT email, password_hash FROM _tlb_users"}"#;
        let (status, v) = send_with("POST", &format!("{at}/db/app-one/select"), TOKEN, Some(ask));
        assert_eq!(status, 403, "{v}");
        assert!(v.get("usage").is_none());
        assert!(seen.lock().unwrap().is_empty(), "the model was asked");
    }

    #[test]
    fn close_lets_go_of_a_database_so_its_folder_can_be_moved() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, _) = stub(vec![]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        // As TLB leaves it: in WAL mode, so -wal and -shm files come and go with connections.
        let db = root.path().join("app-one/db.sqlite");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        // An insert left waiting from before `insert` was gone here.
        let store = Store::open(&db, root.path().join("app-one/.tud/snapshots")).unwrap();
        store
            .insert_blob("Dee joined", "text", "text/plain", b"Dee joined")
            .unwrap();
        drop(store);
        drop(c);
        let url = |cmd: &str| format!("{at}/db/app-one/{cmd}");
        assert_eq!(send_with("GET", &url("status"), TOKEN, None).0, 200);
        let open = |name: &str| state.pool.lock().contains_key(name);
        assert!(open("app-one"));

        // A command in flight is waited for: past the bound, close says so and keeps it.
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel();
        state
            .pool
            .get("app-one")
            .ok()
            .unwrap()
            .script(Box::new(Held {
                asked: Mutex::new(asked_tx),
                go: Mutex::new(go_rx),
                then: Scripted::new(vec![vec![(
                    "return_query",
                    json!({"sql": "SELECT 6 * 7 AS n"}),
                )]]),
            }));
        // (A question, which here is always read only and so leaves the waiting insert where it
        // is, even without `read_only`; a compilation wouldn't do: it holds nothing of the app's.)
        let (select_url, ask) = (url("select"), json!({"request": "the answer"}).to_string());
        let running = std::thread::spawn(move || send_with("POST", &select_url, TOKEN, Some(&ask)));
        asked.recv().unwrap();
        let (status, v) = send_with("POST", &url("close"), TOKEN, None);
        assert_eq!((status, &v["closed"]), (503, &json!(false)), "{v}");
        assert!(open("app-one"));
        // Within the bound, close answers once the command is done.
        let close_url = url("close");
        let closing = std::thread::spawn(move || send_with("POST", &close_url, TOKEN, None));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!closing.is_finished());
        go.send(()).unwrap();
        assert_eq!(running.join().unwrap().0, 200);
        assert_eq!(closing.join().unwrap(), (200, json!({"closed": true})));
        assert!(!open("app-one"));

        // Nothing of TUD's has the folder open: it can be moved (on Windows too).
        std::fs::rename(
            root.path().join("app-one"),
            root.path().join("trash-app-one"),
        )
        .unwrap();
        assert_eq!(send_with("GET", &url("status"), TOKEN, None).0, 404);

        // Closing what isn't open is fine; a bad name isn't; a later request opens it again.
        let never = format!("{at}/db/never-open/close");
        assert_eq!(
            send_with("POST", &never, TOKEN, None),
            (200, json!({"closed": true}))
        );
        assert_eq!(raw(&at, "POST", "/db/Bad_Name/close"), 400);
        assert_eq!(send_with("GET", &url("close"), TOKEN, None).0, 405);
        assert_eq!(send_with("POST", &url("close"), &[], None).0, 401);
        std::fs::rename(
            root.path().join("trash-app-one"),
            root.path().join("app-one"),
        )
        .unwrap();
        let (status, v) = send_with("GET", &url("status"), TOKEN, None);
        assert_eq!((status, &v["database"]["pending"]), (200, &json!(1)));
    }

    #[test]
    fn the_hosting_flags_reach_the_model_request() {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            hosting: Hosting,
        }
        use clap::Parser;
        let root = tempfile::tempdir().unwrap();
        let key = root.path().join("key.txt");
        std::fs::write(&key, "file-key\n").unwrap();
        let (model_at, seen) = stub(vec![refusal(), refusal()]);
        let args = Args::try_parse_from([
            "tud",
            "--base-url",
            &model_at,
            "--api-key-file",
            key.to_str().unwrap(),
            "--effort",
            "low",
            "--no-fallbacks",
            "--max-tokens",
            "999",
        ])
        .unwrap();
        let (at, _) = start_hosted(root.path(), args.hosting.hosted().unwrap());
        assert_eq!(init(&at, "app-one").0, 201);
        let seed = seed_db("a test app", "");
        assert_eq!(compile(&at, "app-one", &brief_x(), &seed).0, 200);
        {
            let seen = seen.lock().unwrap();
            let (key, body) = &seen[0];
            assert_eq!(key.as_deref(), Some("file-key"));
            assert_eq!(body["output_config"]["effort"], "low");
            assert!(body.get("fallbacks").is_none(), "{body}");
            assert_eq!(body["max_tokens"], 999);
        }

        // `none` sends no effort; without the flags the provider's usual settings go.
        let args = Args::try_parse_from([
            "tud",
            "--base-url",
            &model_at,
            "--api-key-file",
            key.to_str().unwrap(),
            "--effort",
            "none",
        ])
        .unwrap();
        let hosted = args.hosting.hosted().unwrap();
        assert_eq!(hosted.llm.effort, None);
        assert!(hosted.llm.fallbacks, "the default is kept");
        assert_eq!(
            hosted.llm.max_tokens,
            LlmConfig::defaults(ProviderKind::Anthropic).max_tokens
        );
        let args = Args::try_parse_from(["tud", "--api-key-file", key.to_str().unwrap()]).unwrap();
        assert_eq!(
            args.hosting.hosted().unwrap().llm.effort.as_deref(),
            Some("medium")
        );
        assert!(Args::try_parse_from(["tud", "--effort", "extreme"]).is_err());
    }

    #[test]
    fn what_doesnt_change_between_compilations_is_in_the_cached_prefix() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal(), refusal(), refusal(), refusal()]);
        let (at, _) = start_root(root.path(), &model_at);
        for folder in ["app-one", "app-two"] {
            assert_eq!(init(&at, folder).0, 201);
        }
        // The app's description is in the seed the backend sends, as its own database has it.
        let seeds = [
            ("app-one", seed_db("a todo app", "")),
            ("app-two", seed_db("a shop", "")),
        ];
        let standing = "Ids are integers. Times are ISO 8601 UTC.";
        let prepare = |folder: &str, path: &str, rules: Value, standing: Option<&str>| {
            let mut brief = json!({ "route": { "method": "GET", "path": path }, "params": [],
                                    "rules": rules });
            if let Some(s) = standing {
                brief["standing"] = s.into();
            }
            let seed = &seeds.iter().find(|(f, _)| *f == folder).unwrap().1;
            let (status, v) = compile(&at, folder, &brief, seed);
            assert_eq!(status, 200, "{v}");
        };
        prepare(
            "app-one",
            "/reports",
            json!("Reports are monthly."),
            Some(standing),
        );
        prepare(
            "app-one",
            "/summaries",
            json!("Reports are monthly."),
            Some(standing),
        );
        prepare(
            "app-two",
            "/stock",
            json!("Stock is counted daily."),
            Some(standing),
        );
        // The older shape: the server's rules inside `rules`.
        prepare(
            "app-two",
            "/orders",
            json!(format!("{standing}\n\nStock is counted daily.")),
            None,
        );

        let seen = seen.lock().unwrap();
        let bodies: Vec<&Value> = seen.iter().map(|(_, b)| b).collect();
        assert_eq!(bodies.len(), 4);
        let block = |b: &Value, i: usize| b["system"][i]["text"].as_str().unwrap().to_string();
        let (one_a, one_b, two_a, two_b) = (bodies[0], bodies[1], bodies[2], bodies[3]);

        // Every block is a breakpoint, and the history has the automatic one: four in all.
        for b in &bodies {
            let system = b["system"].as_array().unwrap();
            assert_eq!(system.len(), 3, "{b}");
            assert!(
                system
                    .iter()
                    .all(|s| s["cache_control"]["type"] == "ephemeral")
            );
            assert_eq!(b["cache_control"]["type"], "ephemeral");
        }
        // The tools and the first block are the same bytes for every app.
        for b in [one_b, two_a] {
            assert_eq!(b["tools"].to_string(), one_a["tools"].to_string());
            assert_eq!(block(b, 0), block(one_a, 0));
        }
        let global = block(one_a, 0);
        assert!(global.contains("## Preparing an endpoint") && global.contains(standing));
        assert!(!global.contains("monthly") && !global.contains("todo app"));
        // The second is the same for one app, and differs between apps.
        assert_eq!(block(one_b, 1), block(one_a, 1));
        assert_ne!(block(two_a, 1), block(one_a, 1));
        assert!(
            block(one_a, 1).contains("a todo app")
                && block(one_a, 1).contains("Reports are monthly.")
        );
        // The schema, unchanged by two refusals, is the same too.
        assert_eq!(block(one_b, 2), block(one_a, 2));
        // Only the request is in the message.
        let first = |b: &Value| {
            b["messages"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(first(one_a).contains("/reports") && !first(one_a).contains("monthly"));
        assert!(!first(one_a).contains("## Preparing an endpoint"));
        // Without `standing`, the server's rules are cached with the app's, not for all apps.
        assert_eq!(
            block(two_b, 0),
            global.replace(
                &format!("\n<standing_rules>\n{standing}\n</standing_rules>\n"),
                ""
            )
        );
        assert!(block(two_b, 1).contains(standing));
    }

    #[test]
    fn a_compilation_runs_on_the_compile_model_or_on_its_failover_when_asked() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal(), refusal(), refusal(), refusal()]);
        let (at, _) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "alpha").0, 201);
        let body = compile_body(&brief_x(), &seed_db("a test app", ""));
        let brief = &body[..];
        let url = format!("{at}/db/alpha/compile");
        let attempt = |a: &'static str| [TOKEN[0], ("X-Compile-Attempt", a)];

        // No header: the compile model, and nothing said about attempts.
        let (status, v) = send_with("POST", &url, TOKEN, Some(brief));
        assert_eq!(
            (status, &v["usage"]["model"]),
            (200, &json!("cheap-model")),
            "{v}"
        );
        assert!(v.get("compile_attempt").is_none());
        // The failover attempt runs on the failover model, on the server's key.
        let (status, v) = send_with("POST", &url, &attempt("failover"), Some(brief));
        assert_eq!(
            (status, &v["usage"]["model"]),
            (200, &json!("big-model")),
            "{v}"
        );
        assert_eq!(v["compile_attempt"], "failover");
        let (status, v) = send_with("POST", &url, &attempt("Primary"), Some(brief));
        assert_eq!(
            (status, &v["usage"]["model"]),
            (200, &json!("cheap-model")),
            "{v}"
        );
        assert_eq!(v["compile_attempt"], "primary");
        {
            let seen = seen.lock().unwrap();
            let models: Vec<&Value> = seen.iter().map(|(_, b)| &b["model"]).collect();
            assert_eq!(
                models,
                [
                    &json!("cheap-model"),
                    &json!("big-model"),
                    &json!("cheap-model")
                ]
            );
            assert!(seen.iter().all(|(k, _)| k.as_deref() == Some("server-key")));
        }

        // A compilation leaves nothing in the app's history: the backend keeps what it cost.
        let (_, h) = send_with(
            "GET",
            &format!("{at}/db/alpha/history?limit=3"),
            TOKEN,
            None,
        );
        assert_eq!(h["count"], 0, "{h}");

        // Anything else is refused before the model is asked.
        let (status, v) = send_with("POST", &url, &attempt("third"), Some(brief));
        assert_eq!(
            (status, &v["code"]),
            (400, &json!("bad_compile_attempt")),
            "{v}"
        );
        // Another command isn't a compilation: the header is ignored and said to be.
        let (status, v) = send_with(
            "GET",
            &format!("{at}/db/alpha/status"),
            &attempt("failover"),
            None,
        );
        assert_eq!(
            (status, &v["compile_attempt"]),
            (200, &json!("ignored")),
            "{v}"
        );

        // A tenant's own key and model: the header changes nothing and is said to be ignored.
        let own = [
            TOKEN[0],
            ("X-Model-Key", "sk-tenant"),
            ("X-Model", "tenant-model"),
            ("X-Compile-Attempt", "failover"),
        ];
        let (status, v) = send_with("POST", &url, &own, Some(brief));
        assert_eq!(
            (status, &v["usage"]["model"]),
            (200, &json!("tenant-model")),
            "{v}"
        );
        assert_eq!(v["compile_attempt"], "ignored");
        assert_eq!(seen.lock().unwrap()[3].0.as_deref(), Some("sk-tenant"));
        assert_eq!(seen.lock().unwrap().len(), 4);

        // What is in force can be read without a token.
        let (status, v) = send("GET", &format!("{at}/health"), None, None);
        assert_eq!(status, 200);
        assert_eq!(
            v["compile"],
            json!({"provider": "anthropic", "model": "cheap-model", "failover_model": "big-model"})
        );
    }

    #[test]
    fn a_failover_attempt_without_a_failover_model_is_refused_without_asking_the_model() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal()]);
        let mut llm = LlmConfig::defaults(ProviderKind::Anthropic);
        llm.base_url = model_at;
        llm.key = Some("server-key".into());
        llm.api_key_env = String::new();
        llm.effort = None;
        llm.fallbacks = false;
        let (at, _) = start_hosted(
            root.path(),
            Hosted {
                llm,
                prepare_model: None,
                failover_model: None,
                gate: Gate::new(4, 4),
                retention: Retention::default(),
                limits: Limits::default(),
            },
        );
        assert_eq!(init(&at, "alpha").0, 201);
        let body = compile_body(&brief_x(), &seed_db("a test app", ""));
        let brief = &body[..];
        let url = format!("{at}/db/alpha/compile");
        let headers = [TOKEN[0], ("X-Compile-Attempt", "failover")];
        let (status, v) = send_with("POST", &url, &headers, Some(brief));
        assert_eq!(
            (status, &v["code"]),
            (409, &json!("no_failover_model")),
            "{v}"
        );
        assert!(v.get("usage").is_none());
        assert!(seen.lock().unwrap().is_empty(), "the model was never asked");
        let (_, health) = send("GET", &format!("{at}/health"), None, None);
        assert!(health["compile"]["failover_model"].is_null());
        // The primary attempt still runs, on the server's model.
        let (status, v) = send_with("POST", &url, TOKEN, Some(brief));
        assert_eq!(
            (status, &v["usage"]["model"]),
            (200, &json!("claude-opus-5-5")),
            "{v}"
        );
    }

    #[test]
    fn the_compile_models_come_from_the_flags_else_the_file_else_a_fresh_install() {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            hosting: Hosting,
        }
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.txt");
        std::fs::write(&key, "k").unwrap();
        let key = key.to_str().unwrap().to_string();
        let file = dir.path().join("compile.toml");
        let file_arg = file.to_str().unwrap().to_string();
        let models = |extra: &[&str]| {
            let mut argv = vec!["tud", "--api-key-file", &key];
            argv.extend_from_slice(extra);
            Args::try_parse_from(argv)
                .unwrap()
                .hosting
                .hosted()
                .map(|h| (h.prepare_model, h.failover_model))
        };
        let pair = |a: &str, b: Option<&str>| (Some(a.to_string()), b.map(String::from));

        // A fresh install (Anthropic, no file): Haiku, failing over to Sonnet.
        assert_eq!(
            models(&[]).unwrap(),
            pair("claude-haiku-5-5", Some("claude-sonnet-5-5"))
        );
        // The ids are Anthropic's, so another provider gets none: --model, no failover.
        let other = models(&["--provider", "openai"]).unwrap();
        assert_eq!(other, (None, None));

        // The file, as `tud tui` writes it.
        CompileModels::from_input("m-small", "m-large")
            .unwrap()
            .save(&file)
            .unwrap();
        assert_eq!(
            models(&["--compile-config", &file_arg]).unwrap(),
            pair("m-small", Some("m-large"))
        );
        // Flags win over it; `none` switches the failover off; the old name still works.
        assert_eq!(
            models(&[
                "--compile-config",
                &file_arg,
                "--compile-model",
                "m-x",
                "--compile-failover-model",
                "none"
            ])
            .unwrap(),
            pair("m-x", None)
        );
        assert_eq!(
            models(&["--prepare-model", "m-y", "--compile-failover-model", "m-z"]).unwrap(),
            pair("m-y", Some("m-z"))
        );
        // The failover can't be the compile model, and a file named must be there.
        assert!(models(&["--compile-model", "m", "--compile-failover-model", "m"]).is_err());
        let missing = dir.path().join("nope.toml");
        assert!(models(&["--compile-config", missing.to_str().unwrap()]).is_err());
    }

    // ------------------------------------------------------------ compiling on a seed

    /// A model that fails as badly as code can.
    struct Panics;

    impl Provider for Panics {
        fn complete(
            &self,
            _: &[String],
            _: &[Message],
            _: &[ToolDef],
        ) -> Result<crate::llm::Response> {
            panic!("the model loop fell over")
        }
    }

    const NOTES: &str = "CREATE TABLE notes (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT);";

    /// `GET /notes/{id}`, which the seed's `notes` table already serves.
    fn get_note() -> Value {
        json!({"route": {"method": "GET", "path": "/notes/{id}"},
               "sample": {"path": {"id": "1"}}, "params": ["id"]})
    }

    fn note_plan() -> Value {
        tool_turn(
            "return_plan",
            json!({
                "steps": [{"name": "row", "sql": "SELECT id, body FROM notes WHERE id = :id",
                           "expect": "one"}],
                "output": {"status": 200, "body": "$row"}
            }),
        )
    }

    #[test]
    fn a_compilation_never_touches_the_live_database_however_it_ends() {
        let root = tempfile::tempdir().unwrap();
        let todos = todos_script();
        let (model_at, seen) = stub(vec![
            // a plan on the seed's tables
            note_plan(),
            // a plan with a new table
            tool_turn(todos[0][0].0, todos[0][0].1.clone()),
            tool_turn(todos[1][0].0, todos[1][0].1.clone()),
            // a refusal
            refusal(),
            // a budget of one turn
            tool_turn("describe_schema", json!({})),
            // a new table in a scratch database that may not grow
            tool_turn(
                "sql_execute",
                json!({"sql": "CREATE TABLE big (id INTEGER PRIMARY KEY AUTOINCREMENT, x TEXT)"}),
            ),
            // and then the provider fails: there are no more turns
        ]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        let app = root.path().join("app-one");
        let c = rusqlite::Connection::open(app.join("db.sqlite")).unwrap();
        c.execute_batch(&format!(
            "{NOTES} INSERT INTO notes(body) VALUES ('live one');"
        ))
        .unwrap();
        drop(c);
        // The app was opened and let go, as it would be between requests.
        assert_eq!(tables(&at, "app-one"), ["notes"]);
        assert_eq!(
            send_with("POST", &format!("{at}/db/app-one/close"), TOKEN, None).0,
            200
        );
        let seed = seed_db(
            "a test app",
            &format!("{NOTES} INSERT INTO notes(body) VALUES ('seed one');"),
        );
        let before = files_and_times(&app);
        assert!(before.iter().any(|(p, ..)| p.ends_with("db.sqlite")));
        assert!(before.iter().any(|(p, ..)| p.ends_with("config.toml")));
        // So that a write would show in the times.
        std::thread::sleep(Duration::from_millis(20));

        let cap = seed.len().to_string();
        let full = [TOKEN[0], ("X-Max-Db-Bytes", &cap[..])];
        let mut budgeted = brief_x();
        budgeted["budget"] = json!({"max_turns": 1});
        type Case<'a> = (&'a str, Value, &'a [(&'a str, &'a str)], u16);
        let cases: Vec<Case> = vec![
            ("plan", get_note(), TOKEN, 200),
            ("plan with ddl", post_todos(), TOKEN, 200),
            ("refusal", brief_x(), TOKEN, 200),
            ("budget", budgeted, TOKEN, 422),
            ("full", brief_x(), &full, 507),
            ("panic", brief_x(), TOKEN, 500),
            ("model error", brief_x(), TOKEN, 500),
        ];
        for (case, brief, headers, status) in cases {
            if case == "panic" {
                *state.next_model.lock().unwrap() = Some(Box::new(Panics));
            }
            let (got, v) = compile_with(&at, "app-one", headers, &brief, &seed);
            assert_eq!(got, status, "{case}: {v}");
            assert_eq!(
                files_and_times(&app),
                before,
                "{case} changed the app's files"
            );
            assert_eq!(scratch_left(&state), Vec::<PathBuf>::new(), "{case}");
            assert!(v.get("op_id").is_none(), "{case}: {v}");
            match case {
                "plan" => {
                    assert_eq!(v["outcome"], "plan");
                    assert_eq!(v["ddl"], json!([]));
                    assert_eq!(v["compile_version"], COMPILE_VERSION);
                    assert_eq!(v["tables"], json!({"reads": ["notes"], "writes": []}));
                }
                "plan with ddl" => {
                    assert_eq!(v["outcome"], "plan");
                    assert!(
                        v["ddl"][0]
                            .as_str()
                            .unwrap()
                            .starts_with("CREATE TABLE todos")
                    );
                    let mut keys: Vec<&str> =
                        v.as_object().unwrap().keys().map(String::as_str).collect();
                    keys.sort();
                    assert_eq!(
                        keys,
                        [
                            "compile_version",
                            "ddl",
                            "input",
                            "outcome",
                            "output",
                            "steps",
                            "tables",
                            "usage"
                        ]
                    );
                }
                "refusal" => {
                    assert_eq!(v["outcome"], "refuse");
                    assert_eq!(v["ddl"], json!([]));
                    assert_eq!(v["compile_version"], COMPILE_VERSION);
                }
                "budget" => assert_eq!(v["budget_exceeded"], "max_turns"),
                "full" => assert_eq!(v["size_limit_bytes"], json!(seed.len())),
                _ => {}
            }
        }
        assert_eq!(seen.lock().unwrap().len(), 7);
        // Nothing of the app's was ever opened by the server: it is still let go.
        assert!(!state.pool.lock().contains_key("app-one"));
        assert_eq!(state.scratches.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_compilation_sees_the_seed_and_nothing_of_the_live_database() {
        const CANARY: &str = "CANARY-LIVE-7731";
        const MARKER: &str = "MARKER-SEED-4410";
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![
            tool_turn("sql_query", json!({"sql": "SELECT * FROM notes"})),
            tool_turn("describe_schema", json!({})),
            tool_turn("sql_query", json!({"sql": "SELECT * FROM evil"})),
            tool_turn("sql_query", json!({"sql": "SELECT * FROM traps"})),
            refusal(),
        ]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        let app = root.path().join("app-one");
        let c = rusqlite::Connection::open(app.join("db.sqlite")).unwrap();
        c.execute_batch(&format!(
            "{NOTES} INSERT INTO notes(body) VALUES ('{CANARY}');"
        ))
        .unwrap();
        drop(c);
        // Three made-up notes, and a view and a trigger that would load code if they could.
        let seed = seed_db(
            "a test app",
            &format!(
                "{NOTES} INSERT INTO notes(body) VALUES ('{MARKER}'), ('{MARKER}'), ('{MARKER}');
                 CREATE VIEW evil AS SELECT load_extension('evil') AS x;
                 CREATE TABLE traps (id INTEGER PRIMARY KEY AUTOINCREMENT,
                                     y TEXT DEFAULT (load_extension('evil')));
                 CREATE TRIGGER trap AFTER INSERT ON notes
                     BEGIN SELECT load_extension('evil'); END;"
            ),
        );
        let (status, v) = compile(&at, "app-one", &brief_x(), &seed);
        assert_eq!((status, &v["outcome"]), (200, &json!("refuse")), "{v}");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 5);
        let sent: String = seen.iter().map(|(_, b)| b.to_string()).collect();
        assert!(
            !sent.contains(CANARY),
            "the live database reached the model"
        );
        assert!(sent.contains(MARKER));
        // The counts are the seed's: in the prompt's schema and in describe_schema.
        assert!(sent.contains("notes (3 rows)") && !sent.contains("notes (1 rows)"));
        // The prompt names the app, not the seed.
        assert!(seen[0].1["system"].to_string().contains("Name: app-one"));
        // The rows sql_query showed are the seed's.
        let result = |i: usize| {
            let messages = seen[i].1["messages"].as_array().unwrap();
            messages.last().unwrap()["content"][0].to_string()
        };
        assert!(result(1).contains(MARKER) && !result(1).contains(CANARY));
        // The seed's view can't call what isn't harmless.
        assert!(
            result(3).contains("unsafe use of load_extension"),
            "{}",
            result(3)
        );
        let log = LOG.lock().unwrap().join("\n");
        assert!(!log.contains(CANARY) && !log.contains(MARKER));
        assert!(!v.to_string().contains(CANARY));
        assert_eq!(scratch_left(&state), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_bad_compile_request_is_refused_before_anything_is_written_or_asked() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal()]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        let before = files_under(root.path());
        let seed = seed_db("a test app", "");
        let url = format!("{at}/db/app-one/compile");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&seed);
        let post = |headers: &[(&str, &str)], body: Value| {
            send_with("POST", &url, headers, Some(&body.to_string()))
        };
        let body = |version: Value, database: &str| json!({"compile_version": version, "brief": brief_x(), "database_base64": database});

        // 1: a backend from before `otherwise`, which this server would answer with plans it
        // can't read.
        for version in [json!(0), json!(1), json!(3), json!("2"), json!(2.0), Value::Null] {
            let (status, v) = post(TOKEN, body(version.clone(), &encoded));
            assert_eq!(
                (status, &v["code"]),
                (400, &json!("bad_compile_version")),
                "{version}: {v}"
            );
        }
        let (status, v) = post(
            TOKEN,
            json!({"brief": brief_x(), "database_base64": encoded}),
        );
        assert_eq!((status, &v["code"]), (400, &json!("bad_compile_version")));
        // Nothing unknown, and a brief as `prepare` takes it.
        let mut extra = body(json!(COMPILE_VERSION), &encoded);
        extra["op_id"] = 1.into();
        assert_eq!(post(TOKEN, extra).0, 400);
        let mut wrong = body(json!(COMPILE_VERSION), &encoded);
        wrong["brief"]["params"] = json!(["no good"]);
        assert_eq!(post(TOKEN, wrong).0, 400);
        let (status, v) = post(TOKEN, body(json!(COMPILE_VERSION), "not base64!"));
        assert_eq!((status, &v["code"]), (400, &json!("bad_database")), "{v}");
        let text = base64::engine::general_purpose::STANDARD.encode("just some text, no database");
        let (status, v) = post(TOKEN, body(json!(COMPILE_VERSION), &text));
        assert_eq!((status, &v["code"]), (400, &json!("bad_database")), "{v}");
        // Over the limit the request sets, or the 8 MiB one when it sets none.
        let small = (seed.len() - 1).to_string();
        let (status, v) = post(
            &[TOKEN[0], ("X-Max-Db-Bytes", &small[..])],
            body(json!(COMPILE_VERSION), &encoded),
        );
        assert_eq!(
            (status, &v["code"]),
            (413, &json!("database_too_large")),
            "{v}"
        );
        let mut big = seed.clone();
        big.resize((8 << 20) + 1, 0);
        let big = base64::engine::general_purpose::STANDARD.encode(&big);
        let (status, v) = post(TOKEN, body(json!(COMPILE_VERSION), &big));
        assert_eq!(
            (status, &v["code"]),
            (413, &json!("database_too_large")),
            "{v}"
        );
        // Damaged after its header: refused once it is opened, before the model.
        let mut damaged = seed.clone();
        damaged[16..].iter_mut().for_each(|b| *b = 0xEE);
        let damaged = base64::engine::general_purpose::STANDARD.encode(&damaged);
        let (status, v) = post(TOKEN, body(json!(COMPILE_VERSION), &damaged));
        assert_eq!((status, &v["code"]), (400, &json!("bad_database")), "{v}");
        assert!(!v.to_string().contains("tud-compile-"), "{v}");
        // No such app, and the wrong method.
        let (status, _) = send_with(
            "POST",
            &format!("{at}/db/nobody/compile"),
            TOKEN,
            Some(&body(json!(COMPILE_VERSION), &encoded).to_string()),
        );
        assert_eq!(status, 404);
        assert_eq!(send_with("GET", &url, TOKEN, None).0, 405);
        assert_eq!(send_with("POST", &url, &[], Some("{}")).0, 401);

        // `prepare` is gone here: answered before anything is opened or asked.
        let prepare = format!("{at}/db/app-one/prepare");
        let (status, v) = send_with("POST", &prepare, TOKEN, Some(&brief_x().to_string()));
        assert_eq!((status, &v["error"]), (410, &json!("prepare_gone")), "{v}");
        assert_eq!(send_with("POST", &prepare, TOKEN, Some("{oops")).0, 410);

        assert!(seen.lock().unwrap().is_empty(), "the model was asked");
        assert_eq!(files_under(root.path()), before);
        assert_eq!(scratch_left(&state), Vec::<PathBuf>::new());
        assert!(!state.pool.lock().contains_key("app-one"));

        // What a backend checks before it sends one, without a token; and what is offered.
        let (status, v) = send("GET", &format!("{at}/health"), None, None);
        assert_eq!((status, &v["compile_version"]), (200, &json!(COMPILE_VERSION)));
        let (_, index) = send_with("GET", &at, TOKEN, None);
        let paths: Vec<&str> = index["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["path"].as_str().unwrap())
            .collect();
        assert!(
            paths.contains(&"/db/{folder}/compile") && !paths.contains(&"/db/{folder}/prepare")
        );
    }

    #[test]
    fn with_every_place_taken_a_compilation_is_turned_away_before_writing_its_seed() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal()]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        let seed = seed_db("a test app", "");
        // The gate has four slots and four places in its queue.
        state.scratches.store(8, Ordering::SeqCst);
        let (status, v) = compile(&at, "app-one", &brief_x(), &seed);
        assert_eq!(status, 503, "{v}");
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(scratch_left(&state), Vec::<PathBuf>::new());
        state.scratches.store(7, Ordering::SeqCst);
        assert_eq!(compile(&at, "app-one", &brief_x(), &seed).0, 200);
        assert_eq!(state.scratches.load(Ordering::SeqCst), 7);
    }

    #[test]
    fn single_database_prepare_still_compiles_on_its_own_database() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        service.script(Box::new(Scripted::new(todos_script())));
        let server = Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let state = Arc::new(State {
            service,
            token: "sesame".into(),
            api: Caller::default(),
            mcp: Caller::default(),
            max_body: 1 << 20,
        });
        std::thread::spawn(move || serve(&server, &state));
        let (status, v) = send_with(
            "POST",
            &format!("{at}/prepare"),
            TOKEN,
            Some(&post_todos().to_string()),
        );
        assert_eq!((status, &v["outcome"]), (200, &json!("plan")), "{v}");
        assert!(v["op_id"].is_i64());
        let (_, status) = send_with("GET", &format!("{at}/status"), TOKEN, None);
        let tables = status["database"]["tables"].to_string();
        assert!(tables.contains("todos"), "{tables}");
        // There is no `compile` here: that is the hosted server's.
        assert_eq!(
            send_with("POST", &format!("{at}/compile"), TOKEN, Some("{}")).0,
            404
        );
    }

    #[test]
    fn in_root_mode_no_command_runs_a_model_on_or_changes_the_live_database() {
        let root = tempfile::tempdir().unwrap();
        let (model_at, seen) = stub(vec![refusal(), refusal(), refusal()]);
        let (at, state) = start_root(root.path(), &model_at);
        assert_eq!(init(&at, "app-one").0, 201);
        let app = root.path().join("app-one");
        let store = Store::open(&app.join("db.sqlite"), app.join(".tud/snapshots")).unwrap();
        let op = store.begin_op("free", "make notes", true).unwrap();
        op.execute(NOTES.trim_end_matches(';')).unwrap();
        op.execute("INSERT INTO notes(body) VALUES ('a'), ('b')")
            .unwrap();
        let op_id = op.id;
        op.commit("made notes").unwrap();
        drop(store);
        let before = files_and_times(&app);
        // So that a write would show in the times.
        std::thread::sleep(Duration::from_millis(20));

        let undo = json!({"id": op_id, "cascade": true}).to_string();
        let dry_run = json!({"id": op_id, "dry_run": true}).to_string();
        let calls: Vec<(&str, &str, Option<&str>)> = vec![
            ("query", "POST", Some(r#"{"request": "DELETE FROM notes"}"#)),
            (
                "query",
                "POST",
                Some(r#"{"request": "count notes", "read_only": true}"#),
            ),
            ("insert", "POST", Some(r#"{"text": "Dee joined"}"#)),
            ("delete", "POST", Some(r#"{"request": "every note"}"#)),
            (
                "correct",
                "POST",
                Some(r#"{"request": "I meant all of them"}"#),
            ),
            ("organize", "POST", Some("{}")),
            ("undo", "POST", Some(&undo)),
            ("undo", "POST", Some(&dry_run)),
            // Whatever the method or the body.
            ("insert", "GET", None),
            ("undo", "POST", Some("{oops")),
        ];
        let own_key = [TOKEN[0], ("X-Model-Key", "sk-tenant")];
        for (command, method, body) in calls {
            for headers in [TOKEN, &own_key[..]] {
                for folder in ["app-one", "nobody"] {
                    let url = format!("{at}/db/{folder}/{command}");
                    let (status, v) = send_with(method, &url, headers, body);
                    assert_eq!(status, 410, "{folder} {command}: {v}");
                    assert_eq!(v["error"], "command_gone", "{v}");
                    assert_eq!(v["code"], "command_gone", "{v}");
                    assert!(v["message"].as_str().unwrap().contains(command), "{v}");
                }
            }
            // Still the token first.
            let url = format!("{at}/db/app-one/{command}");
            assert_eq!(send_with(method, &url, &[], body).0, 401);
        }
        assert!(seen.lock().unwrap().is_empty(), "the model was asked");
        assert_eq!(files_and_times(&app), before);
        assert!(!state.pool.lock().contains_key("app-one"));
        assert!(!root.path().join("nobody").exists());
        assert_eq!(scratch_left(&state), Vec::<PathBuf>::new());
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("tud: app-one undo -> 410"), "{log}");

        // What isn't listed isn't offered; what reads is.
        let (_, index) = send_with("GET", &at, TOKEN, None);
        let paths: Vec<&str> = index["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["path"].as_str().unwrap())
            .collect();
        for gone in GONE_IN_ROOT.iter().chain(&["prepare", "load"]) {
            assert!(
                !paths.contains(&&*format!("/db/{{folder}}/{gone}")),
                "{gone}"
            );
        }
        for kept in ["status", "select", "history", "compile", "close", "init"] {
            assert!(
                paths.contains(&&*format!("/db/{{folder}}/{kept}")),
                "{kept}"
            );
        }
        let ask = r#"{"request": "SELECT count(*) AS n FROM notes"}"#;
        let (status, v) = send_with("POST", &format!("{at}/db/app-one/select"), TOKEN, Some(ask));
        assert_eq!((status, &v["rows"][0]["n"]), (200, &json!(2)), "{v}");
        let (status, v) = send_with("GET", &format!("{at}/db/app-one/history"), TOKEN, None);
        assert_eq!(status, 200, "{v}");
        assert!(seen.lock().unwrap().is_empty(), "the model was asked");
    }

    /// A question of an app's database in root mode (`select`, what the backend's `/_/ask`
    /// sends) writes nothing to the app's file: no history, no cached answer, nothing of the
    /// request's text. Neither the file's bytes nor `PRAGMA data_version`, read on a
    /// connection kept open across the questions, change: whether the question is SQL (no
    /// model) or words the model answers, and whether or not the model tries to write.
    #[test]
    fn a_select_in_root_mode_leaves_the_apps_database_file_as_it_was() {
        let root = tempfile::tempdir().unwrap();
        let (at, state) = start_root(root.path(), "http://127.0.0.1:9");
        assert_eq!(init(&at, "app-one").0, 201);
        let app = root.path().join("app-one");
        let db = app.join("db.sqlite");
        let store = Store::open(&db, app.join(".tud/snapshots")).unwrap();
        let op = store.begin_op("free", "make notes", true).unwrap();
        op.execute(NOTES.trim_end_matches(';')).unwrap();
        op.execute("INSERT INTO notes(body) VALUES ('a'), ('b')")
            .unwrap();
        op.commit("made notes").unwrap();
        drop(store);
        let kept = rusqlite::Connection::open(&db).unwrap();
        let version = |c: &rusqlite::Connection| -> i64 {
            c.query_row("PRAGMA data_version", [], |r| r.get(0))
                .unwrap()
        };
        let ops = |c: &rusqlite::Connection| -> i64 {
            c.query_row("SELECT count(*) FROM _tud_ops", [], |r| r.get(0))
                .unwrap()
        };
        let (bytes, before, ops_before) = (std::fs::read(&db).unwrap(), version(&kept), ops(&kept));
        let url = format!("{at}/db/app-one/select");

        // SQL: answered without a model.
        let ask = r#"{"request": "SELECT count(*) AS n FROM notes", "read_only": true}"#;
        let (status, v) = send_with("POST", &url, TOKEN, Some(ask));
        assert_eq!((status, &v["rows"][0]["n"]), (200, &json!(2)), "{v}");
        // Words, twice (a second time would come from the cache if one were kept); the model
        // first tries to write, then answers with a query.
        for _ in 0..2 {
            state
                .pool
                .get("app-one")
                .ok()
                .unwrap()
                .script(Box::new(Scripted::new(vec![
                    vec![(
                        "sql_execute",
                        json!({"sql": "INSERT INTO notes(body) VALUES ('planted')"}),
                    )],
                    vec![(
                        "return_query",
                        json!({"sql": "SELECT count(*) AS n FROM notes"}),
                    )],
                ])));
            let ask = r#"{"request": "how many notes are there", "read_only": true}"#;
            let (status, v) = send_with("POST", &url, TOKEN, Some(ask));
            assert_eq!((status, &v["rows"][0]["n"]), (200, &json!(2)), "{v}");
        }

        assert_eq!(version(&kept), before, "the file was written");
        assert_eq!(ops(&kept), ops_before, "the history was written");
        assert!(
            std::fs::read(&db).unwrap() == bytes,
            "the file's bytes changed"
        );
        let text = String::from_utf8_lossy(&std::fs::read(&db).unwrap()).to_string();
        assert!(
            !text.contains("how many notes"),
            "the request's text is in the file"
        );
    }

    #[test]
    fn scratch_folders_left_by_a_stopped_process_are_swept_and_fresh_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("tud-compile-old1");
        let fresh = dir.path().join("tud-compile-new1");
        let other = dir.path().join("not-ours");
        for d in [&old, &fresh, &other] {
            std::fs::create_dir_all(d.join(".tud")).unwrap();
            std::fs::write(d.join("db.sqlite"), b"x").unwrap();
        }
        let hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        for d in [&old, &other] {
            let mut open = std::fs::OpenOptions::new();
            open.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // FILE_FLAG_BACKUP_SEMANTICS: a folder can be opened, to set its time.
                open.write(true).custom_flags(0x0200_0000);
            }
            open.open(d).unwrap().set_modified(hours_ago).unwrap();
        }
        assert_eq!(sweep_scratch(dir.path(), SCRATCH_MAX_AGE), 1);
        assert!(!old.exists() && fresh.exists() && other.exists());
    }

    include!("review12_tud.rs");
}
