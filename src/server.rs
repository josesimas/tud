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

use crate::config::{CONFIG_FILE, CompileModels, LlmConfig, ProviderKind, TUD_DIR, Workspace};
use crate::mcp;
use crate::service::{Caller, Failure, Hosted, OwnModel, Service, TOOLS, Tool, canonical, tool};
use crate::store::Retention;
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
            503 => answer.with("Retry-After", RETRY_AFTER),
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
            gate: Gate::new(self.model_slots, self.model_queue),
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
                && (command == "init" || command == "close" || tool(command).is_some()) =>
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
    /// Sent with the request's own model key, or to a command that isn't `prepare`.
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
    if own_key || command != "prepare" {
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
        let Some(tool) = tool(command) else {
            return Answer::error(
                404,
                format!("no command at /db/{folder}/{command}; GET / lists them"),
            );
        };
        if tool.name == "load" {
            return Answer::error(
                403,
                "`load` reads files on the server and is off here; send the file to `insert`",
            );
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
        let max_db_bytes = match header(request, "X-Max-Db-Bytes").map(|v| v.parse::<u64>()) {
            None => None,
            Some(Ok(n)) if n > 0 => Some(n),
            Some(_) => {
                return Answer::error(400, "X-Max-Db-Bytes is a number of bytes, more than 0");
            }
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

    /// Whether the process is up and how busy it is. Needs no token and names no database.
    fn health(&self) -> Answer {
        Answer::json(
            200,
            json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "databases_open": self.pool.lock().len(),
                // Not counting this one.
                "requests_in_flight": self.busy.load(Ordering::SeqCst).saturating_sub(1),
                "model": self.pool.hosted.gate.health(),
                "compile": compile_json(&self.pool.hosted),
            }),
        )
    }

    fn index(&self) -> Answer {
        let mut commands: Vec<Value> = TOOLS
            .iter()
            .filter(|t| t.name != "load")
            .map(|t| describe(t, "/db/{folder}"))
            .collect();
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
            max_body: 1 << 20,
            busy: AtomicUsize::new(0),
            close_wait: Duration::from_millis(300),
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
        state.pool.get("alpha").ok().unwrap().script(Box::new(Held {
            asked: Mutex::new(asked_tx),
            go: Mutex::new(go_rx),
            then: Scripted::new(todos_script()),
        }));
        let url = format!("{at}/db/alpha/prepare");
        let brief = post_todos().to_string();
        let alpha = std::thread::spawn(move || send_with("POST", &url, TOKEN, Some(&brief)));
        asked.recv().unwrap();

        // While alpha holds its lock and the model, beta answers.
        assert_eq!(tables(&at, "beta-2"), Vec::<String>::new());
        let ask = r#"{"request": "select 6 * 7 as n"}"#;
        let (status, v) = send_with("POST", &format!("{at}/db/beta-2/select"), TOKEN, Some(ask));
        assert_eq!((status, &v["rows"][0]["n"]), (200, &json!(42)));
        let (status, v) = send_with("GET", &format!("{at}/health"), &[], None);
        assert_eq!((status, &v["model"]["in_flight"]), (200, &json!(1)));

        go.send(()).unwrap();
        let (status, plan) = alpha.join().unwrap();
        assert_eq!((status, &plan["outcome"]), (200, &json!("plan")), "{plan}");
        assert_eq!(plan["usage"]["turns"], 2);

        // What alpha made is alpha's alone.
        assert_eq!(tables(&at, "alpha"), ["todos"]);
        assert_eq!(tables(&at, "beta-2"), Vec::<String>::new());
        let ask = r#"{"request": "select count(*) from todos"}"#;
        let (status, _) = send_with("POST", &format!("{at}/db/beta-2/select"), TOKEN, Some(ask));
        assert_ne!(status, 200);
        let (_, v) = send_with("GET", &format!("{at}/health"), &[], None);
        assert_eq!(v["databases_open"], 2);
        assert_eq!(v["model"]["in_flight"], 0);

        // One line per command, naming the database and the command but no request text.
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("tud: alpha prepare -> 200 plan"), "{log}");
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

        let brief = r#"{"route": {"method": "GET", "path": "/x"}, "params": []}"#;
        let (status, v) = send_with(
            "POST",
            &format!("{at}/db/alpha/prepare"),
            TOKEN,
            Some(brief),
        );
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
        let brief = r#"{"route": {"method": "GET", "path": "/x"}, "params": []}"#;
        let url = format!("{at}/db/alpha/prepare");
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
    fn a_database_size_limit_sent_with_a_request_is_kept_to() {
        let root = tempfile::tempdir().unwrap();
        let (at, _) = start_root(root.path(), "http://127.0.0.1:9");
        let (status, v) = init(&at, "small");
        assert_eq!(status, 201);
        let folder = root
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(!v.to_string().contains(&folder), "{v}");

        let size = std::fs::metadata(root.path().join("small/db.sqlite"))
            .unwrap()
            .len();
        let limit = (size + 8192).to_string();
        let headers = [TOKEN[0], ("X-Max-Db-Bytes", &limit[..])];
        let url = format!("{at}/db/small/insert");
        let big = json!({"text": "x".repeat(200_000)}).to_string();
        let (status, v) = send_with("POST", &url, &headers, Some(&big));
        assert_eq!(status, 507, "{v}");
        assert_eq!(v["size_limit_bytes"].as_str().map(String::from), None);
        assert_eq!(v["size_limit_bytes"], json!(size + 8192));
        assert!(v["error"].as_str().unwrap().contains("size limit"));
        // Small enough, it goes in; without the header there is no limit.
        let small = json!({"text": "hello"}).to_string();
        assert_eq!(send_with("POST", &url, &headers, Some(&small)).0, 200);
        assert_eq!(send_with("POST", &url, TOKEN, Some(&big)).0, 200);
        let bad = [TOKEN[0], ("X-Max-Db-Bytes", "lots")];
        assert_eq!(send_with("POST", &url, &bad, Some(&small)).0, 400);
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
        drop(c);
        let url = |cmd: &str| format!("{at}/db/app-one/{cmd}");
        let text = r#"{"text": "Dee joined"}"#;
        assert_eq!(send_with("POST", &url("insert"), TOKEN, Some(text)).0, 200);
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
                then: Scripted::new(todos_script()),
            }));
        let (prepare_url, brief) = (url("prepare"), post_todos().to_string());
        let running =
            std::thread::spawn(move || send_with("POST", &prepare_url, TOKEN, Some(&brief)));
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
        let brief = r#"{"route": {"method": "GET", "path": "/x"}, "params": []}"#;
        assert_eq!(
            send_with(
                "POST",
                &format!("{at}/db/app-one/prepare"),
                TOKEN,
                Some(brief)
            )
            .0,
            200
        );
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
        for (folder, description) in [("app-one", "a todo app"), ("app-two", "a shop")] {
            let body = json!({ "description": description }).to_string();
            let url = format!("{at}/db/{folder}/init");
            assert_eq!(send_with("POST", &url, TOKEN, Some(&body)).0, 201);
        }
        let standing = "Ids are integers. Times are ISO 8601 UTC.";
        let prepare = |folder: &str, path: &str, rules: Value, standing: Option<&str>| {
            let mut brief = json!({ "route": { "method": "GET", "path": path }, "params": [],
                                    "rules": rules });
            if let Some(s) = standing {
                brief["standing"] = s.into();
            }
            let url = format!("{at}/db/{folder}/prepare");
            let (status, v) = send_with("POST", &url, TOKEN, Some(&brief.to_string()));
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
        let brief = r#"{"route": {"method": "GET", "path": "/x"}, "params": []}"#;
        let url = format!("{at}/db/alpha/prepare");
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

        // The history prices each one by the model that ran.
        let (_, h) = send_with(
            "GET",
            &format!("{at}/db/alpha/history?limit=3"),
            TOKEN,
            None,
        );
        let models: Vec<&Value> = h["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| &op["usage"]["model"])
            .collect();
        assert_eq!(
            models,
            [
                &json!("cheap-model"),
                &json!("big-model"),
                &json!("cheap-model")
            ]
        );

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
            },
        );
        assert_eq!(init(&at, "alpha").0, 201);
        let brief = r#"{"route": {"method": "GET", "path": "/x"}, "params": []}"#;
        let url = format!("{at}/db/alpha/prepare");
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
}
