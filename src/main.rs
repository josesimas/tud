//! TUD - the universal database. A command line that stores whatever you give it and lets an
//! LLM agent decide how to organize it in SQLite.

mod agent;
mod cli;
mod config;
mod llm;
mod logins;
mod progress;
mod render;
mod store;
mod tui;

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
    #[command(external_subcommand)]
    Free(Vec<String>),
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

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("tud: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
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
        Cmd::Cli { args } => std::process::exit(cli::main(args)),
        Cmd::Tui => return tui::run(&cwd),
        _ => {}
    }
    let ws = Workspace::discover(&cwd)?;
    let store = Store::open(&ws.db_path(), ws.snapshot_dir())?;
    let app = App {
        ws,
        store,
        cli: &cli,
    };
    match cmd {
        Cmd::Init { .. } | Cmd::Cli { .. } | Cmd::Tui => unreachable!(),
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
            let provider = app.provider()?;
            if !app.organize(provider.as_ref(), true)? {
                println!("Nothing to organize");
            }
            Ok(())
        }
        Cmd::History { limit } => app.history(*limit),
        Cmd::Undo { op_id, cascade } => {
            println!("{}", capitalize(&app.store.undo(*op_id, *cascade)?));
            Ok(())
        }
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
            println!(
                "Wrote {}; TUD will use it instead of the built-in prompt",
                path.display()
            );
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
}

impl App<'_> {
    fn active(&self) -> Result<logins::Active> {
        logins::resolve(Some(&self.ws.config), &Logins::load()?)
    }

    fn provider(&self) -> Result<Box<dyn llm::Provider>> {
        llm::from_config(&self.active()?.llm)
    }

    fn agent<'p>(&self, provider: &'p dyn llm::Provider) -> Result<Agent<'p>> {
        let system = agent::system_prompt(&self.store, &self.ws.system_override())?;
        Ok(Agent::new(
            provider,
            system,
            self.active()?.llm.max_turns,
            self.cli.verbose,
        ))
    }

    fn insert(&self, input: &[String]) -> Result<()> {
        if let Some(dir) = input.iter().find(|a| Path::new(a).is_dir()) {
            bail!("{dir} is a folder; `tud load {dir}` loads and organizes every file in it");
        }
        let files: Vec<&String> = input.iter().filter(|a| Path::new(a).is_file()).collect();
        if !files.is_empty() && files.len() == input.len() {
            for f in files {
                let content = std::fs::read(f).with_context(|| format!("reading {f}"))?;
                self.store
                    .insert_blob(f, f, mime_for(Path::new(f), &content), &content)?;
            }
        } else {
            let text = input.join(" ");
            self.store
                .insert_blob(&text, "command line", "text/plain", text.as_bytes())?;
        }
        println!("Inserted");
        Ok(())
    }

    /// Stores the files under `paths`, then organizes them `batch` at a time.
    fn load(&self, paths: &[PathBuf], recursive: bool, batch: usize) -> Result<()> {
        let files = collect_files(paths, recursive)?;
        if files.is_empty() {
            bail!("no CSV, TSV or JSON files found");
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
            let content = std::fs::read(f).with_context(|| format!("reading {source}"))?;
            let mime = mime_for(f, &content);
            if !LOADABLE.contains(&mime) {
                eprintln!("tud: skipping {source}: it isn't CSV, TSV or JSON");
                continue;
            }
            match self.store.find_blob(&source, &content)? {
                Some((_, status)) if status == "organized" => known += 1,
                // Stored before but not organized (or it failed): try it again.
                Some((id, _)) => {
                    self.store.set_blob_status(id, "pending", None)?;
                    ids.push(id);
                }
                None => ids.push(self.store.insert_blob(&source, &source, mime, &content)?),
            }
        }
        if known > 0 {
            eprintln!("tud: {known} file(s) were already loaded; skipping them");
        }
        if ids.is_empty() {
            println!("Nothing new to load");
            return Ok(());
        }

        let provider = self.provider()?;
        let batches: Vec<&[i64]> = ids.chunks(batch.max(1)).collect();
        let mut errors = Vec::new();
        for (i, chunk) in batches.iter().enumerate() {
            let what = if batches.len() > 1 {
                format!(" (batch {} of {})", i + 1, batches.len())
            } else {
                String::new()
            };
            eprintln!("tud: organizing {} file(s){what}...", chunk.len());
            match self.organize_run(provider.as_ref(), Some(chunk.to_vec())) {
                Ok(msg) => println!("{msg}"),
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
        println!("Organized {done} of {} new file(s)", ids.len());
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
    fn organize(&self, provider: &dyn llm::Provider, report: bool) -> Result<bool> {
        let pending = self.store.pending_blobs()?;
        if pending.is_empty() {
            return Ok(false);
        }
        eprintln!("tud: organizing {} pending insert(s)...", pending.len());
        let msg = self.organize_run(provider, None)?;
        if report || self.cli.verbose {
            println!("{msg}");
        }
        let left = self.store.pending_blobs()?.len();
        if left > 0 {
            eprintln!("tud: {left} insert(s) are still pending");
        }
        Ok(true)
    }

    /// One organize operation over the pending blobs, or just `only` of them.
    fn organize_run(&self, provider: &dyn llm::Provider, only: Option<Vec<i64>>) -> Result<String> {
        let mut agent = self.agent(provider)?;
        if let Some(ids) = only {
            agent = agent.only(ids);
        }
        let op = self.store.begin_op("organize", "", true)?;
        match agent.run(&op, Mode::Organize, "", false) {
            Ok(outcome) => {
                let msg = match outcome {
                    Outcome::Reply(m) => m,
                    Outcome::Query { message, .. } => message.unwrap_or_else(|| "organized".into()),
                };
                self.explain(&op.statements(), None);
                op.commit(&msg)?;
                self.usage(&agent);
                Ok(msg)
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
            Mode::Select | Mode::Free => split_output(text),
            _ => (text.to_string(), None),
        };
        let output = self.cli.output.clone().or(file);
        let is_sql = looks_like_sql(&request);

        // A valid read-only query needs no model at all.
        if is_sql
            && matches!(mode, Mode::Select | Mode::Free)
            && (self.cli.no_organize || self.store.pending_blobs()?.is_empty())
            && let Ok(result) = self.store.query(&request, None)
        {
            self.explain(&[], Some(&request));
            return self.show(&result, output.as_deref(), None);
        }

        let provider = self.provider()?;
        if !self.cli.no_organize {
            self.organize(provider.as_ref(), false)?;
        }
        let agent = self.agent(provider.as_ref())?;
        let op = self
            .store
            .begin_op(mode.verb(), &request, mode != Mode::Select)?;
        let outcome = match agent.run(&op, mode, &request, is_sql) {
            Ok(o) => o,
            Err(e) => {
                op.rollback(&format!("{e:#}"))?;
                return Err(e);
            }
        };
        match outcome {
            Outcome::Reply(msg) => {
                self.explain(&op.statements(), None);
                op.commit(&msg)?;
                self.usage(&agent);
                println!("{msg}");
            }
            Outcome::Query { sql, message } => {
                let result = self.store.query(&sql, None)?;
                self.explain(&op.statements(), Some(&sql));
                op.commit(&format!("returned {} rows: {sql}", result.rows.len()))?;
                self.usage(&agent);
                self.show(&result, output.as_deref(), message.as_deref())?;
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
        if let Some(m) = message {
            eprintln!("{m}");
        }
        match output {
            Some(path) => {
                let format = self.cli.format.unwrap_or_else(|| Format::for_path(path));
                let mut f = std::fs::File::create(path)
                    .with_context(|| format!("creating {}", path.display()))?;
                render::render(result, format, &mut f)?;
                println!("Saved {} rows to {}", result.rows.len(), path.display());
            }
            None => {
                let mut out = std::io::stdout().lock();
                render::render(result, self.cli.format.unwrap_or(Format::Table), &mut out)?;
                out.flush()?;
            }
        }
        Ok(())
    }

    fn explain(&self, statements: &[String], query: Option<&str>) {
        if !self.cli.explain {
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
            .set_header(["id", "when", "verb", "status", "request", "result"]);
        for o in ops {
            let status = if o.had_ddl {
                format!("{} (schema)", o.status)
            } else {
                o.status
            };
            t.add_row([
                o.id.to_string(),
                o.ts,
                o.verb,
                status,
                truncate(&o.input, 60),
                truncate(o.summary.as_deref().unwrap_or(""), 80),
            ]);
        }
        println!("{t}");
        Ok(())
    }
}

/// Splits a trailing `, file.csv` off a request, as in `tud select 'all employees', staff.csv`.
fn split_output(text: &str) -> (String, Option<PathBuf>) {
    const EXTS: &[&str] = &[".csv", ".tsv", ".json", ".txt"];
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
const LOAD_EXTS: &[&str] = &["csv", "tsv", "tab", "txt", "json", "jsonl", "ndjson"];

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
            "notes.pdf",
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
}
