//! TUD - the universal database. A command line that stores whatever you give it and lets an
//! LLM agent decide how to organize it in SQLite.

mod agent;
mod cache;
mod cli;
mod config;
mod excel;
mod llm;
mod logins;
mod mcp;
mod optimise;
mod pdf;
mod prepare;
mod progress;
mod render;
mod repl;
mod server;
mod service;
mod store;
mod tui;
mod usage;

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use agent::{Agent, Mode, Outcome};
use config::{Config, LlmConfig, ProviderKind, Workspace};
use logins::Logins;
use render::Format;
use store::Store;

#[derive(Parser)]
#[command(
    name = "tud",
    version,
    about = "The universal database: give it data, ask for data."
)]
#[command(
    after_help = "Any other text is treated as a free-form request, e.g. tud 'who are my top customers?'"
)]
struct Cli {
    /// Start an interactive prompt where each line is a tud command (`help` lists them).
    #[arg(short, long)]
    interpreter: bool,
    /// Show every tool call the agent makes.
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Show the SQL that ran.
    #[arg(long, global = true)]
    explain: bool,
    /// Don't organize pending inserts before running the command.
    #[arg(long, global = true)]
    no_organize: bool,
    /// Write query results to a file instead of the terminal.
    #[arg(short, long, global = true)]
    output: Option<PathBuf>,
    /// Output format for query results.
    #[arg(long, global = true, value_enum)]
    format: Option<Format>,
    /// Query results as JSON (short for --format json).
    #[arg(long, global = true, conflicts_with_all = ["format", "xml"])]
    json: bool,
    /// Query results as XML (short for --format xml).
    #[arg(long, global = true, conflicts_with = "format")]
    xml: bool,
    /// Ask the model even if an earlier answer could be reused (the new answer replaces it).
    #[arg(long, global = true)]
    no_cache: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a database in the current directory. The description guides how data is organized.
    ///
    /// Without options it uses the default model login (see `tud tui` or `tud cli logins`).
    Init {
        description: Vec<String>,
        /// Use this model login for the new database.
        #[arg(long, conflicts_with_all = ["provider", "model", "base_url"])]
        login: Option<String>,
        /// Configure a model for this database alone instead of using a login.
        #[arg(long, value_enum)]
        provider: Option<ProviderKind>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Add data: text, or one or more files (CSV, TSV, JSON, text).
    Insert {
        #[arg(required = true)]
        input: Vec<String>,
    },
    /// Load every CSV, TSV or JSON file in a folder (or the files given) and organize them now.
    ///
    /// Files already loaded with the same content are skipped, so a folder can be loaded again
    /// after more files are dropped into it.
    Load {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Also load files in subfolders.
        #[arg(short, long)]
        recursive: bool,
        /// How many files the model organizes at a time.
        #[arg(long, default_value_t = 8)]
        batch: usize,
    },
    /// Ask for data. End with `, file.csv` (or use -o) to save the result.
    Select {
        #[arg(required = true)]
        request: Vec<String>,
    },
    /// Delete data.
    Delete {
        #[arg(required = true)]
        request: Vec<String>,
    },
    /// Fix the result of an earlier command.
    Correct {
        #[arg(required = true)]
        request: Vec<String>,
    },
    /// Organize pending inserts now.
    Organize,
    /// List recent operations.
    History {
        #[arg(default_value_t = 20)]
        limit: usize,
    },
    /// Undo an operation by id (see `tud history`).
    Undo {
        op_id: i64,
        /// Allow undoing a schema change, which also reverts every later operation.
        #[arg(long)]
        cascade: bool,
        /// Only say what undoing it would do and what would be lost.
        #[arg(long)]
        dry_run: bool,
    },
    /// Look for indexes (and new tables) that would speed up the queries this database gets.
    ///
    /// The queries come from the cache and the history. Each suggested index is tested against
    /// them and only those that help are offered; the change can be undone with `tud undo`.
    #[command(alias = "optimize")]
    Optimise {
        /// Create the indexes that help without asking.
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
        /// Only report; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// List or clear the answers and file layouts TUD reuses instead of asking the model again.
    Cache {
        #[command(subcommand)]
        action: Option<CacheCmd>,
    },
    /// Show or dump the agent's system prompt.
    Prompt {
        #[command(subcommand)]
        action: PromptCmd,
    },
    /// Show the configuration.
    Config,
    /// Management commands for scripts and agents (JSON output). See `tud cli --help`.
    #[command(disable_help_flag = true)]
    Cli {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// A full-screen interface for managing model logins, the model in use and history.
    Tui,
    /// Serve the database here over HTTP: a JSON API, and MCP at /mcp.
    ///
    /// Every request needs the token (`Authorization: Bearer <token>`). Without --token or
    /// TUD_TOKEN one is made up and shown when the server starts.
    Serve {
        /// The address to listen on. Anything but the default lets other machines connect.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = server::DEFAULT_PORT)]
        port: u16,
        /// The token clients must send.
        #[arg(long, env = "TUD_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// The folder `load` may read files from (default: the database's folder).
        #[arg(long, conflicts_with = "root")]
        files: Option<PathBuf>,
        /// The folder of the database to serve (default: the current one).
        #[arg(long, conflicts_with = "root")]
        dir: Option<PathBuf>,
        /// Serve every database under this folder, one per subfolder, at /db/<folder>/<command>,
        /// with the model given here rather than the databases' own settings.
        #[arg(long)]
        root: Option<PathBuf>,
        /// The largest request body accepted, in megabytes.
        #[arg(long, default_value_t = 256)]
        max_body_mb: usize,
        #[command(flatten)]
        hosting: Box<server::Hosting>,
    },
    /// Run as an MCP server on standard input and output, for agents to use the database here.
    Mcp {
        /// The folder of the database to serve (default: the current one).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    #[command(external_subcommand)]
    Free(Vec<String>),
}

#[derive(Subcommand)]
enum CacheCmd {
    /// Show every entry and whether it still holds (the default).
    List,
    /// Forget entries: the ids given, those matching --match, or all of them.
    #[command(alias = "expire")]
    Clear {
        ids: Vec<i64>,
        /// Only entries whose request contains this text (case-insensitive).
        #[arg(long = "match")]
        pattern: Option<String>,
    },
    /// Forget the entries that no longer hold (they would be asked again anyway).
    Prune,
}

#[derive(Subcommand)]
enum PromptCmd {
    /// Print the effective system prompt.
    Show,
    /// Write the built-in prompt to ./system.md so it can be edited; TUD uses that file if present.
    Dump {
        #[arg(long)]
        force: bool,
    },
}

impl Cli {
    /// The format asked for with --format, --json or --xml.
    fn format(&self) -> Option<Format> {
        match (self.json, self.xml) {
            (true, _) => Some(Format::Json),
            (_, true) => Some(Format::Xml),
            _ => self.format,
        }
    }

    /// The arguments for `tud cli`, which has a --json of its own: one given before its
    /// subcommand (`tud cli --json status`) is taken as ours, so it is handed back.
    fn cli_args(&self, args: &[String]) -> Vec<String> {
        let taken = [(self.json, "--json"), (self.xml, "--xml")];
        let mut out: Vec<String> = taken
            .iter()
            .filter(|(set, _)| *set)
            .map(|(_, flag)| flag.to_string())
            .collect();
        out.extend(args.iter().cloned());
        out
    }
}

fn main() {
    let cli = Cli::parse();
    let result = if cli.interpreter {
        // The other options given with -i apply to every line.
        let flags = std::env::args()
            .skip(1)
            .filter(|a| a != "-i" && a != "--interpreter")
            .collect();
        repl::main(flags)
    } else {
        run(cli, false)
    };
    if let Err(e) = result {
        eprintln!("tud: {e:#}");
        std::process::exit(1);
    }
}

/// Runs one command. `interactive` is set for lines typed at the `tud` prompt.
fn run(cli: Cli, interactive: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let Some(cmd) = cli.cmd.as_ref() else {
        use clap::CommandFactory;
        Cli::command().print_help()?;
        return Ok(());
    };
    match cmd {
        Cmd::Init {
            description,
            login,
            provider,
            model,
            base_url,
        } => {
            return init(
                &cwd,
                &description.join(" "),
                login.clone(),
                *provider,
                model.clone(),
                base_url.clone(),
            );
        }
        Cmd::Cli { args } => {
            let code = cli::main(&cli.cli_args(args));
            // At the prompt a failure is already reported (as JSON) and the session goes on.
            if !interactive {
                std::process::exit(code);
            }
            return Ok(());
        }
        Cmd::Tui => return tui::run(&cwd),
        Cmd::Serve {
            host,
            port,
            token,
            files,
            dir,
            root,
            max_body_mb,
            hosting,
        } => {
            let max_body = max_body_mb.saturating_mul(1 << 20);
            if let Some(root) = root {
                return server::run_root(root, hosting, host, *port, token.clone(), max_body);
            }
            let service = service::Service::at(dir.as_deref(), &cli)?;
            return server::run(service, host, *port, token.clone(), files.clone(), max_body);
        }
        Cmd::Mcp { dir } => {
            let service = service::Service::at(dir.as_deref(), &cli)?;
            return mcp::run_stdio(&service);
        }
        _ => {}
    }
    let ws = match (Workspace::discover(&cwd), cmd) {
        (Ok(ws), _) => ws,
        // Loading files into a folder without a database starts one there.
        (Err(_), Cmd::Load { paths, .. }) => {
            eprintln!(
                "tud: no database here or above; creating one in {}",
                cwd.display()
            );
            init(&cwd, &describe_paths(&cwd, paths), None, None, None, None)?;
            Workspace::discover(&cwd)?
        }
        (Err(e), _) => return Err(e),
    };
    let store = Store::open(&ws.db_path(), ws.snapshot_dir())?;
    let app = App {
        ws,
        store,
        cli: &cli,
        provider: Default::default(),
        messages: Default::default(),
        capture: None,
        max_rows: None,
        setup: Setup::default(),
    };
    let result = app.dispatch(cmd);
    // Also after a failure: what was said before it still counts.
    app.flush_messages()?;
    result
}

/// What a command gave back when its output was captured for a server rather than printed.
#[derive(Default)]
struct Reply {
    rows: Option<store::QueryResult>,
    messages: Vec<String>,
    /// The SQL that ran, when it was asked for.
    sql: Vec<String>,
    /// What the model cost, if it was asked anything.
    usage: Option<serde_json::Value>,
    /// Why the command was stopped, if its budget or the server's cap stopped it.
    stopped: Option<usage::Stop>,
    /// The size limit, if the command ran into it.
    full: Option<u64>,
}

/// What a server decides for one command, beyond the options of the command line.
#[derive(Default)]
struct Setup {
    /// The model to use instead of the one the database and the user's logins choose.
    llm: Option<LlmConfig>,
    /// Use the built-in prompt even if the database's folder has a `system.md`.
    builtin_prompt: bool,
    /// Change nothing, whatever is asked: pending inserts aren't organized either.
    read_only: bool,
    /// Keep requests and data out of standard error, which is a server's log.
    quiet: bool,
    /// How much history to keep, instead of TUD's usual amount.
    retention: Option<store::Retention>,
    /// The most bytes the database file may grow to during the command.
    max_db_bytes: Option<u64>,
    /// `users` is TLB's even before its view exists (a server for many databases).
    reserve_users: bool,
    /// The database file came from someone else (a compilation's seed): see
    /// `Store::open_untrusted`.
    untrusted: bool,
    /// Write nothing to the database file: no history, no cache (`Store::unrecorded`). A
    /// server for many databases asks the app's database questions this way.
    unrecorded: bool,
    /// How long one of the model's SQL statements may run (a server for many databases).
    statement_limit: Option<std::time::Duration>,
    /// The most bytes one value may have on the command's connection (`SQLITE_LIMIT_LENGTH`).
    value_bytes: Option<i32>,
    meter: usage::Meter,
}

/// Runs `work` against the database of `ws` for a server: nothing goes to standard output.
/// What was said before a failure is kept, so both come back.
fn capture(
    ws: Workspace,
    cli: &Cli,
    max_rows: Option<usize>,
    setup: Setup,
    work: impl FnOnce(&App) -> Result<()>,
) -> Result<(Reply, Result<()>)> {
    let store = match setup.untrusted {
        true => Store::open_untrusted(&ws.db_path(), ws.snapshot_dir())?,
        false => Store::open(&ws.db_path(), ws.snapshot_dir())?,
    };
    if let Some(retention) = setup.retention {
        store.set_retention(retention);
    }
    if setup.reserve_users {
        store.reserve_users();
    }
    if let Some(bytes) = setup.max_db_bytes {
        store.limit_size(bytes)?;
    }
    if setup.unrecorded {
        store.unrecorded()?;
    }
    // Each of the model's statements stops at its own limit or the command's deadline.
    store.bound_statements(setup.statement_limit, setup.meter.deadline());
    if let Some(bytes) = setup.value_bytes {
        store.limit_value_bytes(bytes)?;
    }
    let app = App {
        ws,
        store,
        cli,
        provider: Default::default(),
        messages: Default::default(),
        capture: Some(Default::default()),
        max_rows,
        setup,
    };
    let result = work(&app);
    let mut reply = app.capture.unwrap_or_default().into_inner();
    reply.usage = app.setup.meter.report();
    reply.stopped = app.setup.meter.stopped();
    reply.full = app.store.hit_size_limit().or_else(|| match &result {
        Err(e) if store::is_full(e) => app.setup.max_db_bytes,
        _ => None,
    });
    Ok((reply, result))
}

impl App<'_> {
    fn dispatch(&self, cmd: &Cmd) -> Result<()> {
        let app = self;
        match cmd {
            Cmd::Init { .. } | Cmd::Cli { .. } | Cmd::Tui | Cmd::Serve { .. } | Cmd::Mcp { .. } => {
                unreachable!()
            }
            Cmd::Insert { input } => app.insert(input),
            Cmd::Load {
                paths,
                recursive,
                batch,
            } => app.load(paths, *recursive, *batch),
            Cmd::Select { request } => app.command(Mode::Select, &request.join(" ")),
            Cmd::Delete { request } => app.command(Mode::Delete, &request.join(" ")),
            Cmd::Correct { request } => app.command(Mode::Correct, &request.join(" ")),
            Cmd::Free(words) => app.command(Mode::Free, &words.join(" ")),
            Cmd::Organize => {
                if !app.organize(true)? {
                    app.say("Nothing to organize");
                }
                Ok(())
            }
            Cmd::History { limit } => app.history(*limit),
            Cmd::Undo {
                op_id,
                dry_run: true,
                ..
            } => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&app.store.undo_preview(*op_id)?)?
                );
                Ok(())
            }
            Cmd::Undo { op_id, cascade, .. } => {
                app.say(capitalize(&app.store.undo(*op_id, *cascade)?));
                Ok(())
            }
            Cmd::Optimise { yes, dry_run } => app.optimise(*yes, *dry_run),
            Cmd::Cache { action } => app.cache_cmd(action.as_ref().unwrap_or(&CacheCmd::List)),
            Cmd::Prompt {
                action: PromptCmd::Show,
            } => {
                println!(
                    "{}",
                    agent::system_prompt(&app.store, &app.ws.system_override())?
                );
                Ok(())
            }
            Cmd::Prompt {
                action: PromptCmd::Dump { force },
            } => {
                let path = app.ws.system_override();
                if path.exists() && !force {
                    bail!(
                        "{} already exists (use --force to overwrite)",
                        path.display()
                    );
                }
                std::fs::write(&path, agent::BASE_PROMPT)?;
                app.say(format!(
                    "Wrote {}; TUD will use it instead of the built-in prompt",
                    path.display()
                ));
                Ok(())
            }
            Cmd::Config => {
                print!("{}", toml::to_string_pretty(&app.ws.config)?);
                let active = app.active()?;
                if let Some(login) = &active.login {
                    println!(
                        "
# login {login} ({}):",
                        active.source.key()
                    );
                    print!("{}", toml::to_string_pretty(&active.llm)?);
                }
                println!(
                    "# API key ({}): {}",
                    active.llm.api_key_env,
                    logins::key_source(&active.llm)
                );
                Ok(())
            }
        }
    }
}

fn init(
    cwd: &Path,
    description: &str,
    login: Option<String>,
    provider: Option<ProviderKind>,
    model: Option<String>,
    base_url: Option<String>,
) -> Result<()> {
    let logins = Logins::load()?;
    if let Some(l) = &login {
        logins.find(l)?;
    }
    let own = provider.is_some() || model.is_some() || base_url.is_some();
    // With no logins at all, fall back to Claude with a key from the environment.
    let llm = (own || (login.is_none() && logins.default.is_none())).then(|| {
        let mut llm = LlmConfig::defaults(provider.unwrap_or_default());
        if let Some(m) = model {
            llm.model = m;
        }
        if let Some(u) = base_url {
            llm.base_url = u;
        }
        llm
    });
    let name = config::generate_name(description);
    let ws = Workspace::create(
        cwd,
        Config {
            db: format!("{name}.sqlite"),
            login,
            llm,
            cache: Default::default(),
        },
    )?;
    let store = Store::open(&ws.db_path(), ws.snapshot_dir())?;
    store.init(&name, description)?;
    println!("Database {name} created");
    let active = logins::resolve(Some(&ws.config), &logins)?;
    if active.llm.provider.requires_key() && active.llm.api_key().is_none() {
        eprintln!(
            "note: set {} or add a login with `tud tui` before querying",
            active.llm.api_key_env
        );
    }
    Ok(())
}

struct App<'c> {
    ws: Workspace,
    store: Store,
    cli: &'c Cli,
    /// Connected on first use, so commands the cache answers need no model or key.
    provider: std::cell::OnceCell<Box<dyn llm::Provider>>,
    /// Plain replies held back for `flush_messages` when the output is JSON or XML.
    messages: std::cell::RefCell<Vec<String>>,
    /// Set for a server: rows and replies are kept here and nothing is printed.
    capture: Option<std::cell::RefCell<Reply>>,
    /// The most rows a query gives back (servers only).
    max_rows: Option<usize>,
    /// What a server set for this command.
    setup: Setup,
}

impl App<'_> {
    /// Whether standard output is a JSON or XML document rather than text.
    fn structured(&self) -> bool {
        matches!(self.cli.format(), Some(Format::Json | Format::Xml))
    }

    /// A plain reply ("Inserted", an answer in words). As JSON or XML the replies of a command
    /// are collected and printed together as one `tud_message` list.
    fn say(&self, msg: impl Into<String>) {
        let msg = msg.into();
        if let Some(c) = &self.capture {
            c.borrow_mut().messages.push(msg);
        } else if self.structured() {
            self.messages.borrow_mut().push(msg);
        } else {
            println!("{msg}");
        }
    }

    /// Prints the collected replies as a `tud_message` document.
    fn flush_messages(&self) -> Result<()> {
        let messages = self.messages.take();
        if let (false, Some(format)) = (messages.is_empty(), self.cli.format()) {
            let mut out = std::io::stdout().lock();
            render::messages(&messages, format, &mut out)?;
            out.flush()?;
        }
        Ok(())
    }

    fn active(&self) -> Result<logins::Active> {
        logins::resolve(Some(&self.ws.config), &Logins::load()?)
    }

    /// The model settings: the server's if it gave them, else the database's and the logins'.
    fn llm(&self) -> Result<LlmConfig> {
        match &self.setup.llm {
            Some(llm) => Ok(llm.clone()),
            // A test never reaches a real model through the logins of whoever runs it.
            #[cfg(test)]
            None => bail!("no model in tests: script one, or give a server's"),
            #[cfg(not(test))]
            None => Ok(self.active()?.llm),
        }
    }

    fn provider(&self) -> Result<&dyn llm::Provider> {
        if let Some(p) = self.provider.get() {
            return Ok(p.as_ref());
        }
        let llm = self.llm()?;
        let p = llm::from_config(&llm)?;
        self.setup.meter.name(&llm);
        Ok(self.provider.get_or_init(|| p).as_ref())
    }

    fn agent(&self) -> Result<Agent<'_>> {
        // A test that put a scripted model here has no login to take the settings from.
        #[cfg(test)]
        if self.provider.get().is_some() {
            return Ok(Agent::new(self.provider()?, String::new(), 20, false)
                .system_blocks(self.system_blocks()?)
                .meter(&self.setup.meter)
                .quiet(self.setup.quiet));
        }
        Ok(Agent::new(
            self.provider()?,
            String::new(),
            self.llm()?.max_turns,
            self.cli.verbose,
        )
        .system_blocks(self.system_blocks()?)
        .meter(&self.setup.meter)
        .quiet(self.setup.quiet))
    }

    fn system(&self) -> Result<String> {
        Ok(self.system_blocks()?.join("\n\n"))
    }

    /// The system prompt in its blocks: the instructions, then this database.
    fn system_blocks(&self) -> Result<Vec<String>> {
        // A server for many databases keeps to its own prompt: the folder is the tenant's.
        let override_path = self.ws.system_override();
        let path = (!self.setup.builtin_prompt).then_some(override_path.as_path());
        agent::system_blocks(&self.store, path)
    }

    /// Cache entries are tied to the instructions the model had when it made them.
    fn prompt_hash(&self) -> Result<String> {
        Ok(cache::fingerprint(&self.system()?))
    }

    fn cache(&self) -> &cache::CacheConfig {
        &self.ws.config.cache
    }

    /// Whether to look in the cache (new answers are remembered either way, unless nothing
    /// is written: `Setup::unrecorded`).
    fn use_cache(&self) -> bool {
        self.cache().enabled && !self.cli.no_cache && !self.store.is_unrecorded()
    }

    fn insert(&self, input: &[String]) -> Result<()> {
        if let Some(dir) = input.iter().find(|a| Path::new(a).is_dir()) {
            bail!("{dir} is a folder; `tud load {dir}` loads and organizes every file in it");
        }
        let files: Vec<&String> = input.iter().filter(|a| Path::new(a).is_file()).collect();
        if !files.is_empty() && files.len() == input.len() {
            for f in files {
                for item in read_input(Path::new(f)).with_context(|| format!("reading {f}"))? {
                    self.store
                        .insert_blob(&item.source, &item.source, item.mime, &item.content)?;
                }
            }
        } else {
            let text = input.join(" ");
            self.store
                .insert_blob(&text, "command line", "text/plain", text.as_bytes())?;
        }
        self.say("Inserted");
        Ok(())
    }

    /// Stores the files under `paths`, then organizes them `batch` at a time.
    fn load(&self, paths: &[PathBuf], recursive: bool, batch: usize) -> Result<()> {
        let started = std::time::Instant::now();
        let files = collect_files(paths, recursive)?;
        if files.is_empty() {
            bail!("no CSV, TSV, JSON, spreadsheet or PDF files found");
        }
        eprintln!("tud: found {} file(s)", files.len());
        let mut ids = Vec::new();
        let mut known = 0;
        for f in &files {
            let source = f.display().to_string();
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            if size >= progress::LARGE {
                eprintln!("tud: reading {source} ({})...", progress::size(size));
            }
            // One unreadable file (a scan, a damaged workbook) doesn't stop the rest.
            let items = match read_input(f) {
                Ok(items) => items,
                Err(e) => {
                    eprintln!("tud: skipping {source}: {e:#}");
                    continue;
                }
            };
            if excel::is_spreadsheet(f) {
                eprintln!("tud: {source}: {} sheet(s) with data", items.len());
            }
            for item in items {
                if !LOADABLE.contains(&item.mime) && !pdf::is_pdf(Path::new(&item.source)) {
                    eprintln!("tud: skipping {}: it isn't CSV, TSV or JSON", item.source);
                    continue;
                }
                match self.store.find_blob(&item.source, &item.content)? {
                    Some((_, status)) if status == "organized" => known += 1,
                    // Stored before but not organized (or it failed): try it again.
                    Some((id, _)) => {
                        self.store.set_blob_status(id, "pending", None)?;
                        ids.push(id);
                    }
                    None => ids.push(self.store.insert_blob(
                        &item.source,
                        &item.source,
                        item.mime,
                        &item.content,
                    )?),
                }
            }
        }
        if known > 0 {
            eprintln!("tud: {known} file(s) or sheet(s) were already loaded; skipping them");
        }
        if ids.is_empty() {
            self.say(format!(
                "Nothing new to load ({})",
                progress::duration(started.elapsed())
            ));
            return Ok(());
        }

        let batches: Vec<&[i64]> = ids.chunks(batch.max(1)).collect();
        let mut errors = Vec::new();
        for (i, chunk) in batches.iter().enumerate() {
            let what = if batches.len() > 1 {
                format!(" (batch {} of {})", i + 1, batches.len())
            } else {
                String::new()
            };
            eprintln!("tud: organizing {} file(s){what}...", chunk.len());
            match self.organize_run(Some(chunk.to_vec())) {
                Ok(msg) => self.say(msg),
                Err(e) => {
                    eprintln!("tud: {e:#}");
                    errors.push(e);
                }
            }
        }

        let pending: Vec<i64> = self.store.pending_blobs()?.iter().map(|b| b.id).collect();
        let left = ids.iter().filter(|id| pending.contains(id)).count();
        let failed = self
            .store
            .failed_blobs()?
            .into_iter()
            .filter(|b| ids.contains(&b.id))
            .collect::<Vec<_>>();
        for b in &failed {
            eprintln!(
                "tud: {} couldn't be organized: {}",
                b.source,
                b.note.as_deref().unwrap_or("no reason given")
            );
        }
        let done = ids.len() - left - failed.len();
        self.say(format!(
            "Organized {done} of {} new file(s) in {}",
            ids.len(),
            progress::duration(started.elapsed())
        ));
        if left > 0 {
            eprintln!(
                "tud: {left} file(s) are still pending; `tud organize` tries again, `tud -v organize` shows each step"
            );
        }
        if !errors.is_empty() || left > 0 || !failed.is_empty() {
            bail!("some files weren't organized");
        }
        Ok(())
    }

    /// Runs an organize pass if blobs are pending. Returns whether there was anything to do.
    fn organize(&self, report: bool) -> Result<bool> {
        let pending = self.store.pending_blobs()?;
        if pending.is_empty() {
            return Ok(false);
        }
        eprintln!("tud: organizing {} pending insert(s)...", pending.len());
        let msg = self.organize_run(None)?;
        if report || self.cli.verbose {
            self.say(msg);
        }
        let left = self.store.pending_blobs()?.len();
        if left > 0 {
            eprintln!("tud: {left} insert(s) are still pending");
        }
        Ok(true)
    }

    /// Organizes the pending blobs, or just `only` of them: first those whose header matches a
    /// layout loaded before (no model needed), then the rest with the model.
    fn organize_run(&self, only: Option<Vec<i64>>) -> Result<String> {
        let prompt_hash = self.prompt_hash()?;
        let reused = if self.use_cache() {
            cache::replay_layouts(&self.store, self.cache(), only.as_deref(), &prompt_hash)?
        } else {
            Vec::new()
        };
        let reused_msg = format!("Loaded {} file(s) with remembered layouts", reused.len());
        let rest: Vec<i64> = self
            .store
            .pending_blobs()?
            .iter()
            .map(|b| b.id)
            .filter(|id| only.as_ref().is_none_or(|ids| ids.contains(id)))
            .collect();
        if rest.is_empty() {
            return Ok(reused_msg);
        }
        let mut agent = self.agent()?;
        if only.is_some() {
            agent = agent.only(rest.clone());
        }
        let op = self.store.begin_op("organize", "", true)?;
        match agent.run(&op, Mode::Organize, "", false) {
            Ok(outcome) => {
                let msg = match outcome {
                    Outcome::Reply(m) => m,
                    Outcome::Query { message, .. } => message.unwrap_or_else(|| "organized".into()),
                    Outcome::Proposals(_) | Outcome::Plan(_) | Outcome::Refusal(_) => {
                        "organized".into()
                    }
                };
                self.explain(&op.statements(), None);
                let op_id = op.id;
                op.commit(&msg)?;
                self.usage(&agent);
                if self.cache().enabled {
                    cache::remember_layouts(
                        &self.store,
                        self.cache(),
                        &agent.trace(),
                        &rest,
                        &prompt_hash,
                        op_id,
                    )?;
                }
                Ok(if reused.is_empty() {
                    msg
                } else {
                    format!("{reused_msg}. {msg}")
                })
            }
            Err(e) => {
                op.rollback(&format!("{e:#}"))?;
                Err(e.context(
                    "organizing pending inserts failed; they are still stored and pending",
                ))
            }
        }
    }

    fn command(&self, mode: Mode, text: &str) -> Result<()> {
        let (request, file) = match mode {
            // A server gives the rows back; it doesn't write files where it runs.
            Mode::Select | Mode::Free if self.capture.is_none() => split_output(text),
            _ => (text.trim().to_string(), None),
        };
        let output = self.cli.output.clone().or(file);
        let is_sql = looks_like_sql(&request);
        // Organizing changes data, so a read-only command leaves pending inserts alone.
        let organize = !self.cli.no_organize && !self.setup.read_only;

        // SQL the guard refuses is refused now; the model would only be refused the same way.
        if is_sql && let Some(refused) = self.store.refusal(&request) {
            return Err(refused);
        }

        // A valid read-only query needs no model at all.
        if is_sql
            && matches!(mode, Mode::Select | Mode::Free)
            && (!organize || self.store.pending_blobs()?.is_empty())
            && let Ok(result) = self.store.query(&request, self.max_rows)
        {
            // Recorded like any query, so `tud optimise` knows the database gets it.
            let op = self.store.begin_op(mode.verb(), &request, false)?;
            op.commit(&format!("returned {} rows: {request}", result.rows.len()))?;
            self.explain(&[], Some(&request));
            return self.show(&result, output.as_deref(), None);
        }

        if organize {
            self.organize(false)?;
        }
        let answers = matches!(mode, Mode::Select | Mode::Free);
        let prompt_hash = self.prompt_hash()?;
        if answers
            && self.use_cache()
            && let Some((id, outcome)) =
                cache::find_answer(&self.store, self.cache(), mode, &request, &prompt_hash)?
            && self.answer_from_cache(mode, &request, id, outcome, output.as_deref())?
        {
            return Ok(());
        }

        let agent = self.agent()?;
        let op = self.store.begin_op(
            mode.verb(),
            &request,
            mode != Mode::Select && !self.setup.read_only,
        )?;
        if mode == Mode::Correct {
            // Whatever is being corrected shouldn't be served again.
            for r in cache::forget_last_answer(&self.store, op.id)? {
                if !self.setup.quiet {
                    eprintln!("tud: forgot the saved answer to {r:?}");
                }
            }
        }
        self.store.start_reads();
        let run = agent.run(&op, mode, &request, is_sql);
        let explored = self.store.take_reads();
        let outcome = match run {
            Ok(o) => o,
            Err(e) => {
                op.rollback(&format!("{e:#}"))?;
                return Err(e);
            }
        };
        // Only answers that changed nothing can be given again without the model.
        let reusable =
            answers && !op.changed() && self.cache().enabled && !self.store.is_unrecorded();
        let op_id = op.id;
        match &outcome {
            Outcome::Reply(msg) => {
                self.explain(&op.statements(), None);
                op.commit(msg)?;
                self.usage(&agent);
                self.say(msg);
            }
            Outcome::Query { sql, message } => {
                let result = self.store.query(sql, self.max_rows)?;
                self.explain(&op.statements(), Some(sql));
                op.commit(&format!("returned {} rows: {sql}", result.rows.len()))?;
                self.usage(&agent);
                self.show(&result, output.as_deref(), message.as_deref())?;
            }
            // Only `tud optimise` offers the tool that ends this way.
            Outcome::Proposals(_) => {
                bail!("the model sent optimisation ideas instead of an answer")
            }
            // And only `prepare` these.
            Outcome::Plan(_) | Outcome::Refusal(_) => {
                bail!("the model sent a plan instead of an answer")
            }
        }
        if reusable {
            cache::remember_answer(
                &self.store,
                self.cache(),
                mode,
                &request,
                &prompt_hash,
                &outcome,
                &agent.trace(),
                explored,
                op_id,
            )?;
        }
        Ok(())
    }

    /// Compiles an endpoint into a plan (see `prepare.rs`). Pending inserts are left alone:
    /// organizing them is an operation of its own, which undoing this one wouldn't revert. A
    /// plan is never saved in the cache; whoever asked keeps it.
    fn prepare(&self, brief: &prepare::Brief) -> Result<serde_json::Value> {
        let agent = self.agent()?.rules(brief.rules());
        let done = prepare::run(&self.store, &agent, brief)?;
        self.explain(&done.statements, None);
        self.usage(&agent);
        Ok(done.body)
    }

    /// Gives a remembered answer, recorded as an operation like any other. Returns false (and
    /// forgets the entry) if it no longer runs.
    fn answer_from_cache(
        &self,
        mode: Mode,
        request: &str,
        id: i64,
        outcome: Outcome,
        output: Option<&Path>,
    ) -> Result<bool> {
        let op = self.store.begin_op(mode.verb(), request, false)?;
        let op_id = op.id;
        match outcome {
            Outcome::Proposals(_) | Outcome::Plan(_) | Outcome::Refusal(_) => return Ok(false),
            Outcome::Reply(msg) => {
                op.commit(&format!("(saved answer #{id}) {msg}"))?;
                self.store.cache_used(id, op_id)?;
                eprintln!("tud: answered from the cache (--no-cache asks the model)");
                self.say(msg);
            }
            Outcome::Query { sql, message } => {
                let result = match self.store.query(&sql, self.max_rows) {
                    Ok(r) => r,
                    Err(e) => {
                        op.rollback(&format!("saved answer #{id} failed: {e:#}"))?;
                        self.store.cache_delete(&[id])?;
                        if !self.setup.quiet {
                            eprintln!(
                                "tud: the saved answer no longer runs ({e:#}); asking the model"
                            );
                        }
                        return Ok(false);
                    }
                };
                self.explain(&[], Some(&sql));
                op.commit(&format!(
                    "returned {} rows (saved answer #{id}): {sql}",
                    result.rows.len()
                ))?;
                self.store.cache_used(id, op_id)?;
                eprintln!("tud: answered from the cache (--no-cache asks the model)");
                self.show(&result, output, message.as_deref())?;
            }
        }
        Ok(true)
    }

    fn optimise(&self, yes: bool, dry_run: bool) -> Result<()> {
        eprintln!("tud: collecting the queries this database gets, from the cache and history...");
        let queries = optimise::workload(&self.store)?;
        let slow: Vec<(usize, &optimise::Query)> = queries
            .iter()
            .enumerate()
            .filter(|(_, q)| !optimise::slow_steps(&q.plan).is_empty())
            .collect();
        eprintln!(
            "tud: {} distinct quer{}; {} read a whole table or sort",
            queries.len(),
            if queries.len() == 1 { "y" } else { "ies" },
            slow.len()
        );
        for (i, q) in &slow {
            eprintln!(
                "tud:   #{} (run {}x, {:.1} ms) {}: {}",
                i + 1,
                q.uses,
                q.time.as_secs_f64() * 1000.0,
                truncate(&q.sql, 60),
                optimise::slow_steps(&q.plan).join("; ")
            );
        }

        eprintln!("tud: asking the model for ideas...");
        let agent = self.agent()?;
        let op = self.store.begin_op("optimise", "suggest indexes", false)?;
        let request = optimise::request(&self.store, &queries)?;
        let outcome = match agent.run(&op, Mode::Optimise, &request, false) {
            Ok(o) => o,
            Err(e) => {
                op.rollback(&format!("{e:#}"))?;
                return Err(e);
            }
        };
        let ideas = match outcome {
            Outcome::Proposals(p) => p,
            Outcome::Reply(m)
            | Outcome::Query {
                message: Some(m), ..
            } => {
                op.commit(&m)?;
                println!("{m}");
                return Ok(());
            }
            Outcome::Query { .. } | Outcome::Plan(_) | Outcome::Refusal(_) => {
                op.commit("no suggestions")?;
                println!("No suggestions");
                return Ok(());
            }
        };
        let pairs = |key: &str| -> Vec<(String, String)> {
            ideas[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| {
                    Some((
                        i["sql"].as_str()?.to_string(),
                        i["reason"].as_str().unwrap_or_default().to_string(),
                    ))
                })
                .collect()
        };
        let (indexes, tables) = (pairs("indexes"), pairs("tables"));
        op.commit(&format!(
            "{} index and {} table suggestion(s)",
            indexes.len(),
            tables.len()
        ))?;
        self.usage(&agent);
        if let Some(summary) = ideas["summary"].as_str() {
            println!("{summary}\n");
        }

        if indexes.is_empty() {
            println!("No indexes suggested");
        } else {
            let size = std::fs::metadata(self.ws.db_path()).map_or(0, |m| m.len());
            if size >= progress::LARGE {
                eprintln!(
                    "tud: snapshotting the database ({}) so the change can be undone...",
                    progress::size(size)
                );
            }
            let op = self.store.begin_op(
                "optimise",
                &format!("{} suggested index(es)", indexes.len()),
                true,
            )?;
            eprintln!(
                "tud: testing {} index(es) against the queries...",
                indexes.len()
            );
            let tested = optimise::test(&op, &queries, &indexes)?;
            println!("Indexes");
            for t in &tested {
                let mark = if t.rejected.is_none() { "✓" } else { "✗" };
                println!("  {mark} {}", t.sql);
                if !t.reason.is_empty() {
                    println!("      {}", t.reason);
                }
                for (n, before, after, plan_before, plan_after) in &t.effects {
                    let plans = if plan_before == plan_after {
                        "plan unchanged".to_string()
                    } else {
                        format!("{plan_before} → {plan_after}")
                    };
                    println!(
                        "      #{n}: {:.1} ms → {:.1} ms; {plans}",
                        before.as_secs_f64() * 1000.0,
                        after.as_secs_f64() * 1000.0
                    );
                }
                if let Some(why) = &t.rejected {
                    println!("      not kept: {why}");
                }
            }
            let kept: Vec<&optimise::Tested> =
                tested.iter().filter(|t| t.rejected.is_none()).collect();
            if kept.is_empty() {
                op.rollback("no suggested index helped")?;
                println!("\nNone of them helped, so nothing changed");
            } else if dry_run {
                op.rollback("dry run")?;
                println!("\n--dry-run: nothing changed");
            } else if yes || confirm(&format!("Create {} index(es)?", kept.len()))? {
                for t in &kept {
                    op.execute(&t.sql)?;
                }
                // Fresh statistics help SQLite's planner use them well.
                op.execute("ANALYZE")?;
                let id = op.id;
                let names: Vec<&str> = kept.iter().map(|t| t.name.as_str()).collect();
                op.commit(&format!("created {}", names.join(", ")))?;
                println!("\nCreated {} (undo with `tud undo {id}`)", names.join(", "));
            } else {
                op.rollback("not confirmed")?;
                println!("\nNothing changed (--yes creates them without asking)");
            }
        }

        if !tables.is_empty() {
            println!(
                "\nIdeas for new tables (not created: a derived table goes stale as the data changes)"
            );
            for (sql, reason) in &tables {
                println!("  {sql}");
                if !reason.is_empty() {
                    println!("      {reason}");
                }
            }
        }
        Ok(())
    }

    fn cache_cmd(&self, action: &CacheCmd) -> Result<()> {
        let prompt_hash = self.prompt_hash()?;
        let plural = |n: usize| if n == 1 { "entry" } else { "entries" };
        match action {
            CacheCmd::List => {
                let entries = cache::entries(&self.store, self.cache(), &prompt_hash)?;
                if entries.is_empty() {
                    println!("(nothing cached yet)");
                    return Ok(());
                }
                let mut t = comfy_table::Table::new();
                t.load_style(comfy_table::presets::UTF8_FULL_CONDENSED)
                    .set_content_arrangement(comfy_table::ContentArrangement::Dynamic)
                    .set_header([
                        "id",
                        "kind",
                        "request",
                        "depends on",
                        "uses",
                        "last used",
                        "state",
                    ]);
                for (r, why) in &entries {
                    let depends = if r.data.is_some() {
                        format!("{} (and their rows)", r.tables.join(", "))
                    } else {
                        r.tables.join(", ")
                    };
                    t.add_row([
                        r.id.to_string(),
                        format!("{} {}", r.mode, r.kind),
                        truncate(&r.request, 50),
                        truncate(&depends, 40),
                        r.hits.to_string(),
                        r.last_used_at.clone().unwrap_or_else(|| "never".into()),
                        why.as_ref().map_or("ok".into(), |w| format!("stale: {w}")),
                    ]);
                }
                println!("{t}");
                if !self.cache().enabled {
                    println!("The cache is off for this database ([cache] enabled = false).");
                }
            }
            CacheCmd::Clear { ids, pattern } => {
                let n = cache::clear(&self.store, ids, pattern.as_deref())?;
                self.say(format!("Forgot {n} cache {}", plural(n)));
            }
            CacheCmd::Prune => {
                let n = cache::prune(&self.store, self.cache(), &prompt_hash)?;
                self.say(format!("Forgot {n} stale cache {}", plural(n)));
            }
        }
        Ok(())
    }

    fn show(
        &self,
        result: &store::QueryResult,
        output: Option<&Path>,
        message: Option<&str>,
    ) -> Result<()> {
        if let Some(c) = &self.capture {
            let mut c = c.borrow_mut();
            c.messages.extend(message.map(String::from));
            c.rows = Some(result.clone());
            return Ok(());
        }
        if let Some(m) = message {
            eprintln!("{m}");
        }
        match output {
            Some(path) => {
                let format = self.cli.format().unwrap_or_else(|| Format::for_path(path));
                // Rendered first, so a failure doesn't leave half a file behind.
                let mut buf = Vec::new();
                render::render(result, format, &mut buf)?;
                std::fs::write(path, buf).with_context(|| format!("writing {}", path.display()))?;
                self.say(format!(
                    "Saved {} rows to {}",
                    result.rows.len(),
                    path.display()
                ));
            }
            None => {
                if self.cli.format() == Some(Format::Xlsx) {
                    bail!(
                        "an Excel workbook can't go to the terminal; end the request with \
                         `, results.xlsx` or use -o results.xlsx"
                    );
                }
                // The rows are the document; anything said on the way goes beside it.
                for m in self.messages.take() {
                    eprintln!("{m}");
                }
                let mut out = std::io::stdout().lock();
                render::render(result, self.cli.format().unwrap_or(Format::Table), &mut out)?;
                out.flush()?;
            }
        }
        Ok(())
    }

    fn explain(&self, statements: &[String], query: Option<&str>) {
        if !self.cli.explain {
            return;
        }
        if let Some(c) = &self.capture {
            let mut c = c.borrow_mut();
            c.sql.extend(statements.iter().cloned());
            c.sql.extend(query.map(String::from));
            return;
        }
        for s in statements {
            eprintln!("-- ran:\n{s}");
        }
        if let Some(q) = query {
            eprintln!("-- query:\n{q}");
        }
    }

    fn usage(&self, agent: &Agent) {
        if self.cli.verbose {
            let u = agent.usage();
            eprintln!(
                "tud: {} input tokens, {} output tokens",
                u.input_tokens, u.output_tokens
            );
        }
    }

    fn history(&self, limit: usize) -> Result<()> {
        let ops = self.store.list_ops(limit)?;
        if ops.is_empty() {
            println!("(no operations yet)");
            return Ok(());
        }
        let mut t = comfy_table::Table::new();
        t.load_style(comfy_table::presets::UTF8_FULL_CONDENSED)
            .set_content_arrangement(comfy_table::ContentArrangement::Dynamic)
            .set_header([
                "id", "when", "verb", "status", "request", "result", "tokens",
            ]);
        for o in ops {
            let mut status = if o.had_ddl {
                format!("{} (schema)", o.status)
            } else {
                o.status.clone()
            };
            if o.status == "committed" && !o.undoable {
                status.push_str(", can't undo");
            }
            t.add_row([
                o.id.to_string(),
                o.ts,
                o.verb,
                status,
                truncate(&o.input, 60),
                truncate(o.summary.as_deref().unwrap_or(""), 80),
                o.usage.as_deref().map(tokens).unwrap_or_default(),
            ]);
        }
        println!("{t}");
        Ok(())
    }
}

/// A description for a database started by `load`: the names of what was loaded
/// (`sales dumps`, or the current folder's name for `.`), which also names the database.
fn describe_paths(cwd: &Path, paths: &[PathBuf]) -> String {
    let names: Vec<String> = paths
        .iter()
        .filter_map(|p| {
            let full = cwd.join(p);
            let full = full.canonicalize().unwrap_or(full);
            let name = if full.is_dir() {
                full.file_name()
            } else {
                full.file_stem()
            };
            name.map(|n| n.to_string_lossy().replace(['_', '-', '.'], " "))
        })
        .collect();
    names.join(", ")
}

/// Asks a yes/no question on the terminal; without one, the answer is no.
fn confirm(question: &str) -> Result<bool> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

/// Splits a trailing `, file.csv` off a request, as in `tud select 'all employees', staff.csv`.
fn split_output(text: &str) -> (String, Option<PathBuf>) {
    const EXTS: &[&str] = &[".csv", ".tsv", ".json", ".xml", ".txt", ".xlsx"];
    if let Some(idx) = text.rfind(',') {
        let tail = text[idx + 1..].trim();
        if !tail.is_empty()
            && !tail.contains(char::is_whitespace)
            && EXTS.iter().any(|e| tail.to_lowercase().ends_with(e))
        {
            return (text[..idx].trim().to_string(), Some(PathBuf::from(tail)));
        }
    }
    (text.trim().to_string(), None)
}

fn looks_like_sql(text: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "select", "with", "insert", "update", "delete", "create", "drop", "alter", "replace",
    ];
    let mut words = text.split_whitespace();
    let first = words.next().unwrap_or("").to_lowercase();
    KEYWORDS.contains(&first.as_str()) && words.next().is_some()
}

/// The types `tud load` organizes; bulk_load reads all of them.
const LOADABLE: &[&str] = &[
    "text/csv",
    "text/tab-separated-values",
    "application/json",
    "application/x-ndjson",
];

/// Extensions `tud load` picks up from a folder (`.txt` only if it turns out delimited).
const LOAD_EXTS: &[&str] = &[
    "csv", "tsv", "tab", "txt", "json", "jsonl", "ndjson", "xlsx", "xlsm", "xls", "xlsb", "ods",
    "pdf",
];

/// Something to store as a blob: a file, or one sheet of a spreadsheet as CSV.
struct Input {
    source: String,
    mime: &'static str,
    content: Vec<u8>,
}

/// The blobs a file becomes: itself, each sheet with data (`book.xlsx#Sheet1`) as CSV, or a
/// PDF's text.
fn read_input(path: &Path) -> Result<Vec<Input>> {
    let source = path.display().to_string();
    if pdf::is_pdf(path) {
        let size = path.metadata().map_or(0, |m| m.len());
        if size >= progress::LARGE {
            eprintln!(
                "tud: reading the text of {source} ({})...",
                progress::size(size)
            );
        }
        return Ok(vec![Input {
            source,
            mime: "text/plain",
            content: pdf::text(path)?.into_bytes(),
        }]);
    }
    if excel::is_spreadsheet(path) {
        let sheets = excel::sheets(path)?;
        if sheets.is_empty() {
            eprintln!("tud: {source} has no data in any sheet");
        }
        return Ok(sheets
            .into_iter()
            .map(|(sheet, csv)| Input {
                source: format!("{source}#{sheet}"),
                mime: "text/csv",
                content: csv,
            })
            .collect());
    }
    let content = std::fs::read(path).with_context(|| format!("reading {source}"))?;
    Ok(vec![Input {
        source,
        mime: mime_for(path, &content),
        content,
    }])
}

fn mime_for(path: &Path, content: &[u8]) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());
    match ext.as_deref() {
        Some("csv") => "text/csv",
        Some("tsv") | Some("tab") => "text/tab-separated-values",
        Some("json") => "application/json",
        Some("jsonl") | Some("ndjson") => "application/x-ndjson",
        Some("md") => "text/markdown",
        Some("txt") if sniff_delimiter(content) == Some(b'\t') => "text/tab-separated-values",
        Some("txt") if sniff_delimiter(content) == Some(b',') => "text/csv",
        _ if std::str::from_utf8(content).is_ok() => "text/plain",
        _ => "application/octet-stream",
    }
}

/// Tab or comma, if the first lines all split into the same number (>1) of fields by it.
fn sniff_delimiter(content: &[u8]) -> Option<u8> {
    let head = &content[..content.len().min(64 << 10)];
    let lines: Vec<&[u8]> = head
        .split(|&c| c == b'\n')
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
        .take(10)
        .collect();
    // The last line of the head may be cut short.
    let lines = if lines.len() > 2 {
        &lines[..lines.len() - 1]
    } else {
        &lines[..]
    };
    b"\t,".iter().copied().find(|&d| {
        let count = |l: &[u8]| l.iter().filter(|&&c| c == d).count();
        let first = lines.first().map_or(0, |l| count(l));
        first > 0 && lines.iter().all(|l| count(l) == first)
    })
}

/// The files to load: those given, plus the loadable ones in the folders given, in name order.
fn collect_files(paths: &[PathBuf], recursive: bool) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                // Skip hidden files and folders, like .tud itself.
                !p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.'))
            })
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                if recursive {
                    walk(&p, recursive, out)?;
                }
            } else if p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| LOAD_EXTS.contains(&e.to_lowercase().as_str()))
            {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, recursive, &mut out)?;
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            bail!("no file or folder named {}", p.display());
        }
    }
    Ok(out)
}

/// What an operation's model use cost, for the history table: `1200 in (+5000 cached), 40 out`.
fn tokens(usage: &str) -> String {
    let u: serde_json::Value = serde_json::from_str(usage).unwrap_or_default();
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    format!(
        "{} in (+{} cached), {} out",
        n("input_tokens"),
        n("cached_input_tokens"),
        n("output_tokens")
    )
}

fn truncate(s: &str, max: usize) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max - 1).collect::<String>() + "…"
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_file_suffix() {
        assert_eq!(
            split_output("all employees with surname Smith, smiths.csv"),
            (
                "all employees with surname Smith".into(),
                Some(PathBuf::from("smiths.csv"))
            )
        );
        assert_eq!(split_output("Smith, Bob and Mary").1, None);
        assert_eq!(split_output("all employees").0, "all employees");
    }

    #[test]
    fn format_flags() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["tud"], args].concat());
        let format = |args: &[&str]| parse(args).ok().unwrap().format();
        assert_eq!(format(&["--json", "select", "x"]), Some(Format::Json));
        assert_eq!(format(&["select", "x", "--xml"]), Some(Format::Xml));
        assert_eq!(
            format(&["--format", "xml", "select", "x"]),
            Some(Format::Xml)
        );
        assert_eq!(format(&["select", "x"]), None);
        assert!(parse(&["--json", "--xml", "select", "x"]).is_err());
        assert!(parse(&["--json", "--format", "csv", "select", "x"]).is_err());
        // `tud cli` has a --json of its own, which must still reach it.
        for args in [["cli", "--json", "status"], ["cli", "status", "--json"]] {
            let cli = parse(&args).ok().unwrap();
            let Some(Cmd::Cli { args: passed }) = &cli.cmd else {
                panic!("not the cli command")
            };
            let passed = cli.cli_args(passed);
            assert_eq!(
                passed.iter().filter(|a| *a == "--json").count(),
                1,
                "{args:?}"
            );
            assert!(passed.iter().any(|a| a == "status"), "{args:?}");
        }
    }

    #[test]
    fn a_database_started_by_load_is_named_after_what_was_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("q4_reports");
        std::fs::create_dir_all(d.join("sales_dumps")).unwrap();
        std::fs::write(d.join("staff-list.xlsx"), "").unwrap();
        let paths = [
            PathBuf::from("sales_dumps"),
            PathBuf::from("staff-list.xlsx"),
        ];
        assert_eq!(describe_paths(&d, &paths), "sales dumps, staff list");
        assert_eq!(describe_paths(&d, &[PathBuf::from(".")]), "q4 reports");
    }

    #[test]
    fn delimited_txt_files_are_recognised() {
        let p = Path::new("x.txt");
        assert_eq!(
            mime_for(p, b"a\tb\n1\t2\n3\t4\n"),
            "text/tab-separated-values"
        );
        assert_eq!(mime_for(p, b"a,b\n1,2\n"), "text/csv");
        assert_eq!(
            mime_for(p, b"Dear Bob, hello.\nSee you soon\n"),
            "text/plain"
        );
        assert_eq!(
            mime_for(Path::new("x.tab"), b"a\tb\n"),
            "text/tab-separated-values"
        );
    }

    #[test]
    fn folders_are_walked_in_order_skipping_hidden_and_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for f in [
            "b.csv",
            "a.tsv",
            "photo.png",
            ".hidden.csv",
            "sub/c.csv",
            ".tud/x.csv",
        ] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "x\n").unwrap();
        }
        let names = |files: Vec<PathBuf>| -> Vec<String> {
            files
                .iter()
                .map(|f| {
                    f.strip_prefix(d)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect()
        };
        assert_eq!(
            names(collect_files(&[d.to_path_buf()], false).unwrap()),
            ["a.tsv", "b.csv"]
        );
        assert_eq!(
            names(collect_files(&[d.to_path_buf()], true).unwrap()),
            ["a.tsv", "b.csv", "sub/c.csv"]
        );
        assert!(collect_files(&[d.join("missing")], false).is_err());
    }

    #[test]
    fn sql_detection() {
        assert!(looks_like_sql("SELECT * FROM employees"));
        assert!(looks_like_sql("delete from x where id=1"));
        assert!(!looks_like_sql("all employees"));
        assert!(!looks_like_sql("select"));
    }

    #[test]
    fn the_history_table_shows_tokens() {
        let u = r#"{"input_tokens": 1200, "cached_input_tokens": 5000, "output_tokens": 40}"#;
        assert_eq!(tokens(u), "1200 in (+5000 cached), 40 out");
    }
}
