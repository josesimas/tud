//! `tud cli`: management commands for scripts and agents.
//!
//! Output is JSON when stdout is not a terminal (or with `--json`), text otherwise. Failures
//! are `{"error": "..."}` on stderr, and the exit code says what went wrong: 1 failed, 2 bad
//! usage, 3 no such item. Keys are read from stdin with `--api-key -` and never printed.

use std::io::{IsTerminal, Read};
use std::path::Path;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use crate::config::{LlmConfig, ProviderKind, Workspace};
use crate::llm;
use crate::logins::{self, Login, LoginChange, Logins};
use crate::store::Store;
use crate::{agent, cache};

#[derive(Parser, Debug)]
#[command(
    name = "tud cli",
    about = "Manage TUD from scripts and agents. JSON when piped; errors are JSON on stderr.",
    after_help = "Exit codes: 0 ok, 1 failed, 2 bad usage, 3 no such item."
)]
pub struct Args {
    /// Print JSON even on a terminal.
    #[arg(long, global = true, conflicts_with = "text")]
    json: bool,
    /// Print text even when piped.
    #[arg(long, global = true)]
    text: bool,
    #[command(subcommand)]
    thing: Thing,
}

#[derive(Subcommand, Debug)]
enum Thing {
    /// The database here, the model it uses and the logins.
    /// json: {"database": {...} | null, "model": {...} | null, "model_error"?, "logins", "default"}
    Status,
    /// Model logins: a named provider, key and model.
    Logins {
        #[command(subcommand)]
        action: LoginsCmd,
    },
    /// Show the model in use, or set it on the login (or config) that provides it.
    /// json: {"login", "source", "provider", "model", "base_url", "api_key"}
    Model { model: Option<String> },
    /// The providers a login can use.
    /// json: {"providers": [{"provider", "name", "base_url", "model", "api_key_env", "needs_key"}]}
    Providers,
    /// Recent operations, newest first.
    /// json: {"count", "operations": [{"id", "ts", "verb", "input", "summary", "status", ...}]}
    History {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Only operations with a larger id.
        #[arg(long)]
        after_id: Option<i64>,
    },
    /// Undo an operation. json: {"undone", "message"}
    Undo {
        op_id: i64,
        /// Allow undoing a schema change, which also reverts every later operation.
        #[arg(long)]
        cascade: bool,
    },
    /// The answers and file layouts reused instead of asking the model again.
    Cache {
        #[command(subcommand)]
        action: CacheCmd,
    },
}

#[derive(Subcommand, Debug)]
enum CacheCmd {
    /// json: {"enabled", "max_age_days", "entries": [{"id", "kind", "mode", "request",
    /// "tables", "depends_on_rows", "hits", "created_at", "last_used_at", "stale": null|"why"}]}
    List,
    /// Forget the ids given, those matching --match, or all. json: {"forgotten"}
    #[command(alias = "expire")]
    Clear {
        ids: Vec<i64>,
        #[arg(long = "match")]
        pattern: Option<String>,
    },
    /// Forget the entries that no longer hold. json: {"forgotten"}
    Prune,
}

#[derive(Subcommand, Debug)]
enum LoginsCmd {
    /// json: {"count", "default", "path", "logins": [{"name", "provider", "model", "base_url",
    /// "api_key": "stored"|"environment"|"none", "api_key_env", "default", "in_use"}]}
    List,
    /// Add a login. The first one becomes the default. json: {"added", "default"}
    Add {
        name: String,
        #[arg(long, value_enum)]
        provider: ProviderKind,
        /// Empty: the provider's usual model.
        #[arg(long)]
        model: Option<String>,
        /// Empty: the provider's usual endpoint.
        #[arg(long)]
        base_url: Option<String>,
        /// The key, or `-` to read it from stdin (keeps it out of the process list).
        #[arg(long)]
        api_key: Option<String>,
        /// Read the key from this environment variable instead of storing it.
        #[arg(long)]
        api_key_env: Option<String>,
        /// Also make it the default login.
        #[arg(long)]
        default: bool,
    },
    /// Change a login; options left out keep their value. json: {"edited", "api_key_changed"}
    Edit {
        name: String,
        #[arg(long)]
        rename: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        /// The key, `-` to read it from stdin, or an empty string to stop storing one.
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
    },
    /// Remove a login. json: {"removed", "default"}
    Remove { name: String },
    /// Use a login for the database here, or for every database without its own with --global.
    /// json: {"login", "scope": "database"|"global"}
    Use {
        #[arg(required_unless_present = "clear")]
        name: Option<String>,
        #[arg(long)]
        global: bool,
        /// Stop this database choosing a login of its own.
        #[arg(long, conflicts_with = "global")]
        clear: bool,
    },
    /// The models a login's provider offers (asks the provider). json: {"login", "models": [...]}
    Models { name: Option<String> },
}

/// What a command runs against. Tests fill it in by hand.
pub struct Ctx {
    pub ws: Option<Workspace>,
    pub logins: Logins,
    pub stdin: Box<dyn FnMut() -> Result<String>>,
}

impl Ctx {
    fn ws(&self) -> Result<&Workspace> {
        match &self.ws {
            Some(ws) => Ok(ws),
            None => bail!("no TUD database found here or in any parent directory"),
        }
    }

    fn store(&self) -> Result<Store> {
        let ws = self.ws()?;
        Store::open(&ws.db_path(), ws.snapshot_dir())
    }

    fn secret(&mut self, value: Option<String>) -> Result<Option<String>> {
        match value.as_deref() {
            Some("-") => Ok(Some((self.stdin)()?.trim().to_string())),
            _ => Ok(value),
        }
    }
}

/// Runs `tud cli <args>` and returns the exit code.
pub fn main(args: &[String]) -> i32 {
    let argv = std::iter::once("tud cli".to_string()).chain(args.iter().cloned());
    let args = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) if !e.use_stderr() => {
            // --help and --version
            print!("{e}");
            return 0;
        }
        Err(e) => {
            // clap's message up to its usage line, on one line.
            let msg = e.render().to_string();
            let msg = msg
                .lines()
                .take_while(|l| !l.starts_with("Usage:"))
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let msg = msg.strip_prefix("error: ").unwrap_or(&msg);
            eprintln!(
                "{}",
                json!({ "error": format!("{msg} (see tud cli --help)") })
            );
            return 2;
        }
    };
    let json_out = args.json || (!args.text && !std::io::stdout().is_terminal());
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut ctx = match context(&cwd) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    match exec(&args, &mut ctx) {
        Ok((value, text)) => {
            if json_out {
                println!("{}", serde_json::to_string_pretty(&value).unwrap());
            } else {
                println!("{text}");
            }
            0
        }
        Err(e) => fail(&e),
    }
}

fn context(cwd: &Path) -> Result<Ctx> {
    Ok(Ctx {
        ws: Workspace::discover(cwd).ok(),
        logins: Logins::load()?,
        stdin: Box::new(|| {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok(s)
        }),
    })
}

fn fail(e: &anyhow::Error) -> i32 {
    let msg = format!("{e:#}");
    eprintln!("{}", json!({ "error": msg }));
    if msg.starts_with("no ") { 3 } else { 1 }
}

/// Runs a command, returning its JSON and text forms.
pub fn exec(args: &Args, ctx: &mut Ctx) -> Result<(Value, String)> {
    match &args.thing {
        Thing::Status => status(ctx),
        Thing::Providers => Ok(providers()),
        Thing::Model { model } => model_cmd(ctx, model.as_deref()),
        Thing::History { limit, after_id } => history(ctx, *limit, *after_id),
        Thing::Undo { op_id, cascade } => {
            let msg = ctx.store()?.undo(*op_id, *cascade)?;
            Ok((json!({"undone": op_id, "message": msg}), msg))
        }
        Thing::Logins { action } => logins_cmd(ctx, action),
        Thing::Cache { action } => cache_cmd(ctx, action),
    }
}

fn cache_cmd(ctx: &Ctx, action: &CacheCmd) -> Result<(Value, String)> {
    let ws = ctx.ws()?;
    let store = ctx.store()?;
    let cfg = &ws.config.cache;
    let prompt_hash = cache::fingerprint(&agent::system_prompt(&store, &ws.system_override())?);
    let n = match action {
        CacheCmd::List => {
            let entries = cache::entries(&store, cfg, &prompt_hash)?;
            let text = entries
                .iter()
                .map(|(r, why)| {
                    format!(
                        "#{} {} {}: {} [{} use(s); {}]",
                        r.id,
                        r.mode,
                        r.kind,
                        r.request,
                        r.hits,
                        why.as_deref().unwrap_or("ok")
                    )
                })
                .collect::<Vec<_>>()
                .join(
                    "
",
                );
            let list: Vec<Value> = entries
                .iter()
                .map(|(r, why)| {
                    json!({
                        "id": r.id, "kind": r.kind, "mode": r.mode, "request": r.request,
                        "tables": r.tables, "depends_on_rows": r.data.is_some(), "hits": r.hits,
                        "created_at": r.created_at, "last_used_at": r.last_used_at,
                        "made_by_op": r.op_id, "last_op": r.last_op, "stale": why,
                    })
                })
                .collect();
            return Ok((
                json!({"enabled": cfg.enabled, "max_age_days": cfg.max_age_days, "entries": list}),
                if text.is_empty() {
                    "nothing cached yet".into()
                } else {
                    text
                },
            ));
        }
        CacheCmd::Clear { ids, pattern } => cache::clear(&store, ids, pattern.as_deref())?,
        CacheCmd::Prune => cache::prune(&store, cfg, &prompt_hash)?,
    };
    Ok((json!({"forgotten": n}), format!("forgot {n} cache entries")))
}

fn active_json(active: &logins::Active) -> Value {
    json!({
        "login": active.login,
        "source": active.source.key(),
        "provider": active.llm.provider.key(),
        "model": active.llm.model,
        "base_url": active.llm.base_url,
        "api_key": logins::key_source(&active.llm),
    })
}

pub fn status(ctx: &Ctx) -> Result<(Value, String)> {
    let mut text = Vec::new();
    let database = match &ctx.ws {
        Some(ws) => {
            let store = ctx.store()?;
            let tables: Vec<Value> = store
                .describe()?
                .into_iter()
                .map(|t| json!({"name": t.name, "rows": t.rows}))
                .collect();
            let pending = store.pending_blobs()?.len();
            let name = store.meta("name")?;
            text.push(format!(
                "database {} ({}), {} table(s), {pending} pending insert(s)",
                name.as_deref().unwrap_or("?"),
                ws.db_path().display(),
                tables.len()
            ));
            json!({
                "name": name,
                "description": store.meta("description")?,
                "root": ws.root,
                "file": ws.db_path(),
                "tables": tables,
                "pending": pending,
            })
        }
        None => {
            text.push("no database here".into());
            Value::Null
        }
    };
    let mut out = json!({
        "database": database,
        "logins": ctx.logins.logins.len(),
        "default": ctx.logins.default,
    });
    match logins::resolve(ctx.ws.as_ref().map(|w| &w.config), &ctx.logins) {
        Ok(a) => {
            text.push(describe_active(&a));
            out["model"] = active_json(&a);
        }
        Err(e) => {
            text.push(format!("model: {e:#}"));
            out["model"] = Value::Null;
            out["model_error"] = format!("{e:#}").into();
        }
    }
    text.push(format!(
        "{} login(s), default {}",
        ctx.logins.logins.len(),
        ctx.logins.default.as_deref().unwrap_or("none")
    ));
    Ok((out, text.join("\n")))
}

fn describe_active(a: &logins::Active) -> String {
    let from = match (&a.login, a.source) {
        (Some(l), logins::Source::Database) => format!("login {l}, chosen for this database"),
        (Some(l), _) => format!("login {l}, the default"),
        (None, _) => "this database's config".into(),
    };
    format!(
        "model {} via {} ({from}); key {}",
        a.llm.model,
        a.llm.provider.key(),
        logins::key_source(&a.llm)
    )
}

fn providers() -> (Value, String) {
    let list: Vec<Value> = ProviderKind::ALL
        .iter()
        .map(|p| {
            let d = LlmConfig::defaults(*p);
            json!({
                "provider": p.key(),
                "name": p.label(),
                "base_url": d.base_url,
                "model": d.model,
                "api_key_env": d.api_key_env,
                "needs_key": p.requires_key(),
            })
        })
        .collect();
    let text = ProviderKind::ALL
        .iter()
        .map(|p| format!("{:<11} {}", p.key(), p.label()))
        .collect::<Vec<_>>()
        .join("\n");
    (json!({ "providers": list }), text)
}

fn model_cmd(ctx: &mut Ctx, model: Option<&str>) -> Result<(Value, String)> {
    let active = logins::resolve(ctx.ws.as_ref().map(|w| &w.config), &ctx.logins)?;
    let Some(model) = model else {
        return Ok((active_json(&active), describe_active(&active)));
    };
    match &active.login {
        Some(name) => {
            ctx.logins.edit(
                name,
                LoginChange {
                    model: Some(model.to_string()),
                    ..LoginChange::default()
                },
            )?;
            ctx.logins.save()?;
        }
        None => {
            let ws = ctx.ws.as_mut().expect("a config source implies a database");
            ws.config.llm.as_mut().unwrap().model = model.to_string();
            ws.save()?;
        }
    }
    let active = logins::resolve(ctx.ws.as_ref().map(|w| &w.config), &ctx.logins)?;
    Ok((active_json(&active), describe_active(&active)))
}

pub fn history(ctx: &Ctx, limit: usize, after_id: Option<i64>) -> Result<(Value, String)> {
    let ops: Vec<_> = ctx
        .store()?
        .list_ops(limit)?
        .into_iter()
        .filter(|o| after_id.is_none_or(|a| o.id > a))
        .collect();
    let text = ops
        .iter()
        .map(|o| {
            format!(
                "#{} {} {} [{}] {}",
                o.id,
                o.ts,
                o.verb,
                o.status,
                o.summary.as_deref().unwrap_or(&o.input)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let list: Vec<Value> = ops
        .iter()
        .map(|o| {
            json!({
                "id": o.id, "ts": o.ts, "verb": o.verb, "input": o.input,
                "summary": o.summary, "status": o.status,
                "schema_change": o.had_ddl, "rows_changed": o.rows_changed,
            })
        })
        .collect();
    Ok((json!({"count": list.len(), "operations": list}), text))
}

fn login_json(l: &Login, logins: &Logins, in_use: Option<&str>) -> Value {
    let llm = l.llm();
    json!({
        "name": l.name,
        "provider": l.provider.key(),
        "model": llm.model,
        "base_url": llm.base_url,
        "api_key": l.key_source(),
        "api_key_env": llm.api_key_env,
        "default": logins.is_default(&l.name),
        "in_use": in_use == Some(l.name.as_str()),
    })
}

fn logins_cmd(ctx: &mut Ctx, action: &LoginsCmd) -> Result<(Value, String)> {
    let in_use = logins::resolve(ctx.ws.as_ref().map(|w| &w.config), &ctx.logins)
        .ok()
        .and_then(|a| a.login);
    match action {
        LoginsCmd::List => {
            let l = &ctx.logins;
            let list: Vec<Value> = l
                .logins
                .iter()
                .map(|x| login_json(x, l, in_use.as_deref()))
                .collect();
            let text = if l.logins.is_empty() {
                "no logins (add one with tud cli logins add)".to_string()
            } else {
                l.logins
                    .iter()
                    .map(|x| {
                        let mark = match (l.is_default(&x.name), in_use.as_deref() == Some(&x.name))
                        {
                            (_, true) => "*",
                            (true, _) => "d",
                            _ => " ",
                        };
                        format!(
                            "{mark} {:<14} {:<11} {:<28} key {}",
                            x.name,
                            x.provider.key(),
                            x.llm().model,
                            x.key_source()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({"count": list.len(), "default": l.default, "path": l.path(), "key_store": l.key_store(), "logins": list}),
                text,
            ))
        }
        LoginsCmd::Add {
            name,
            provider,
            model,
            base_url,
            api_key,
            api_key_env,
            default,
        } => {
            let api_key = ctx.secret(api_key.clone())?.unwrap_or_default();
            ctx.logins.add(Login {
                name: name.clone(),
                provider: *provider,
                model: model.clone().unwrap_or_default(),
                base_url: base_url.clone().unwrap_or_default(),
                api_key,
                api_key_env: api_key_env.clone().unwrap_or_default(),
                in_keychain: false,
            })?;
            if *default {
                ctx.logins.set_default(name)?;
            }
            ctx.logins.save()?;
            let is_default = ctx.logins.is_default(name);
            let mut text = format!("added login {name}");
            if is_default {
                text.push_str(" (the default)");
            }
            Ok((json!({"added": name, "default": is_default}), text))
        }
        LoginsCmd::Edit {
            name,
            rename,
            model,
            base_url,
            api_key,
            api_key_env,
        } => {
            let api_key = ctx.secret(api_key.clone())?;
            let changed = api_key.is_some();
            ctx.logins.edit(
                name,
                LoginChange {
                    rename: rename.clone(),
                    model: model.clone(),
                    base_url: base_url.clone(),
                    api_key,
                    api_key_env: api_key_env.clone(),
                },
            )?;
            ctx.logins.save()?;
            let now = rename.as_deref().unwrap_or(name);
            if let Some(ws) = ctx.ws.as_mut()
                && ws.config.login.as_deref() == Some(name.as_str())
                && now != name
            {
                ws.config.login = Some(now.to_string());
                ws.save()?;
            }
            Ok((
                json!({"edited": now, "api_key_changed": changed}),
                format!("edited login {now}"),
            ))
        }
        LoginsCmd::Remove { name } => {
            ctx.logins.remove(name)?;
            ctx.logins.save()?;
            // A database that chose it falls back to the default.
            if let Some(ws) = ctx.ws.as_mut()
                && ws.config.login.as_deref() == Some(name.as_str())
            {
                ws.config.login = None;
                ws.save()?;
            }
            Ok((
                json!({"removed": name, "default": ctx.logins.default}),
                format!("removed login {name}"),
            ))
        }
        LoginsCmd::Use {
            name,
            global,
            clear,
        } => {
            if *clear {
                let ws = ctx.ws.as_mut().ok_or_else(no_database)?;
                ws.config.login = None;
                ws.save()?;
                return Ok((
                    json!({"login": null, "scope": "database"}),
                    "this database no longer picks a login of its own".into(),
                ));
            }
            let name = name.as_deref().unwrap();
            if *global {
                ctx.logins.set_default(name)?;
                ctx.logins.save()?;
                return Ok((
                    json!({"login": name, "scope": "global"}),
                    format!("{name} is now the default login"),
                ));
            }
            ctx.logins.find(name)?;
            let ws = ctx.ws.as_mut().ok_or_else(no_database)?;
            ws.config.login = Some(name.to_string());
            ws.save()?;
            Ok((
                json!({"login": name, "scope": "database"}),
                format!("this database now uses {name}"),
            ))
        }
        LoginsCmd::Models { name } => {
            let (login, llm) = match name {
                Some(n) => (Some(n.clone()), ctx.logins.llm(ctx.logins.find(n)?)),
                None => {
                    let a = logins::resolve(ctx.ws.as_ref().map(|w| &w.config), &ctx.logins)?;
                    (a.login, a.llm)
                }
            };
            let models = llm::list_models(&llm)?;
            Ok((json!({"login": login, "models": models}), models.join("\n")))
        }
    }
}

fn no_database() -> anyhow::Error {
    anyhow::anyhow!(
        "no TUD database found here or in any parent directory (use --global for the default)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(dir: &Path, with_db: bool) -> Ctx {
        let ws = with_db.then(|| {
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
            Store::open(&ws.db_path(), ws.snapshot_dir())
                .unwrap()
                .init("T", "test")
                .unwrap();
            ws
        });
        Ctx {
            ws,
            logins: Logins::load_from(&dir.join("home/logins.toml")).unwrap(),
            stdin: Box::new(|| Ok("sk-from-stdin\n".into())),
        }
    }

    fn run(ctx: &mut Ctx, args: &[&str]) -> Result<Value> {
        let argv = std::iter::once("tud cli").chain(args.iter().copied());
        exec(&Args::try_parse_from(argv)?, ctx).map(|(v, _)| v)
    }

    #[test]
    fn add_use_and_remove_logins_without_printing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), true);
        let v = run(&mut c, &["status"]).unwrap();
        assert!(v["model"].is_null() && v["model_error"].is_string());

        let v = run(
            &mut c,
            &[
                "logins",
                "add",
                "work",
                "--provider",
                "openrouter",
                "--api-key",
                "-",
            ],
        )
        .unwrap();
        assert_eq!(v, json!({"added": "work", "default": true}));
        run(
            &mut c,
            &[
                "logins",
                "add",
                "home",
                "--provider",
                "anthropic",
                "--model",
                "claude-sonnet-5-5",
            ],
        )
        .unwrap();

        let list = run(&mut c, &["logins", "list"]).unwrap();
        assert!(!list.to_string().contains("sk-from-stdin"));
        assert_eq!(list["logins"][0]["api_key"], "stored");
        assert_eq!(list["logins"][0]["in_use"], true);

        run(&mut c, &["logins", "use", "home"]).unwrap();
        let v = run(&mut c, &["model"]).unwrap();
        assert_eq!(
            (v["login"].as_str(), v["source"].as_str()),
            (Some("home"), Some("database"))
        );
        assert_eq!(v["model"], "claude-sonnet-5-5");
        // The choice is saved in the database's config.
        let ws = Workspace::load(dir.path()).unwrap();
        assert_eq!(ws.config.login.as_deref(), Some("home"));

        let v = run(&mut c, &["model", "claude-haiku-5-5"]).unwrap();
        assert_eq!(v["model"], "claude-haiku-5-5");
        assert_eq!(
            Logins::load_from(c.logins.path())
                .unwrap()
                .find("home")
                .unwrap()
                .model,
            "claude-haiku-5-5"
        );

        run(&mut c, &["logins", "use", "--clear"]).unwrap();
        assert_eq!(run(&mut c, &["model"]).unwrap()["login"], "work");
        run(&mut c, &["logins", "use", "home", "--global"]).unwrap();
        assert_eq!(run(&mut c, &["model"]).unwrap()["source"], "default");

        let v = run(&mut c, &["logins", "remove", "home"]).unwrap();
        assert_eq!(v["default"], "work");
        let e = run(&mut c, &["logins", "remove", "home"]).unwrap_err();
        assert!(e.to_string().starts_with("no "), "{e}");
    }

    #[test]
    fn history_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), true);
        c.store()
            .unwrap()
            .insert_blob("x", "command line", "text/plain", b"x")
            .unwrap();
        let v = run(&mut c, &["history"]).unwrap();
        assert_eq!(v["count"], 1);
        let id = v["operations"][0]["id"].as_i64().unwrap();
        assert_eq!(
            run(&mut c, &["history", "--after-id", &id.to_string()]).unwrap()["count"],
            0
        );
        assert_eq!(
            run(&mut c, &["undo", &id.to_string()]).unwrap()["undone"],
            id
        );
    }

    #[test]
    fn without_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), false);
        assert!(run(&mut c, &["status"]).unwrap()["database"].is_null());
        run(&mut c, &["logins", "add", "a", "--provider", "openai"]).unwrap();
        assert!(run(&mut c, &["logins", "use", "a"]).is_err());
        assert_eq!(
            run(&mut c, &["providers"]).unwrap()["providers"][3]["provider"],
            "openrouter"
        );
    }
}
