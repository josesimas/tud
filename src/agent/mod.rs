//! The agentic loop: sends the request plus tools to the model, runs the tool calls against
//! the current operation, and stops at `reply` or `return_query` (for `prepare`, at
//! `return_plan` or `refuse_plan`).

mod caller;
mod plan;
mod tools;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::llm::{Block, Message, Provider, Role, StopReason, Usage};
use crate::store::{Op, Store};
use crate::usage::Meter;

pub use caller::sort_name;
pub use plan::{PlanRules, Sample, check_plan, is_name};

/// Loads a structured blob into a table, as the `bulk_load` tool does.
pub fn bulk_load(op: &Op, input: &serde_json::Value) -> Result<String> {
    tools::bulk_load(op, input)
}

/// A tool call the agent made, for working out what its result depended on.
#[derive(Debug, Clone)]
pub struct Call {
    pub name: String,
    pub input: serde_json::Value,
    pub is_error: bool,
}

pub const BASE_PROMPT: &str = include_str!("../../prompts/system.md");
/// What `prepare` adds to it, sent with the request.
const PREPARE_PROMPT: &str = include_str!("../../prompts/prepare.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Organize,
    Select,
    Delete,
    Correct,
    Free,
    Optimise,
    /// Compile one HTTP endpoint into a plan: SQL with named parameters for another program to
    /// run. The request is the brief as `prepare.rs` lays it out.
    Prepare,
}

impl Mode {
    pub fn verb(self) -> &'static str {
        match self {
            Mode::Organize => "organize",
            Mode::Select => "select",
            Mode::Delete => "delete",
            Mode::Correct => "correct",
            Mode::Free => "free",
            Mode::Optimise => "optimise",
            Mode::Prepare => "prepare",
        }
    }

    fn instructions(self) -> &'static str {
        match self {
            Mode::Organize => {
                "Organize every pending blob listed above, mark each one organized or failed, then \
                 reply with a one-line summary of what was stored where."
            }
            Mode::Select => {
                "This command is read-only. Answer with return_query, or reply if the request \
                 can't be answered from this data."
            }
            Mode::Delete => "Delete what the request describes, then reply with what was deleted.",
            Mode::Correct => {
                "The person is correcting an earlier command. Check list_operations, fix it, and \
                 reply with what changed."
            }
            Mode::Free => {
                "No verb was given. Decide what the person wants: for questions about the data \
                 finish with return_query. If it asks to create, add, record or register \
                 something, write it to the database (creating the table and its links to other \
                 tables if none fits, as the system prompt describes) and reply with what was \
                 stored and its id; don't just show what it would look like. Otherwise make the \
                 change and reply."
            }
            Mode::Optimise => {
                "Suggest indexes that would make the queries listed in the request faster, using \
                 their plans and the row counts. You may run sql_query to see how selective a \
                 column is. Good candidates are columns compared with = in WHERE or JOIN ON on \
                 tables with many rows, then columns used for ranges, ORDER BY or GROUP BY; in a \
                 composite index put the equality columns first. Don't suggest an index on a \
                 table with fewer than about 1000 rows, one that repeats an existing index or its \
                 leading columns, a UNIQUE index, or one on a column most rows share. You may also \
                 suggest a new table (a lookup table, or a summary of a large one) when it would \
                 clearly help; those are shown to the person as ideas and never created \
                 automatically. Finish with propose_optimisations, or reply if nothing would help."
            }
            Mode::Prepare => PREPARE_PROMPT,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Reply(String),
    Query {
        sql: String,
        message: Option<String>,
    },
    /// What `propose_optimisations` was called with.
    Proposals(serde_json::Value),
    /// A checked plan from `return_plan`: `steps`, `input`, `output` and `tables`.
    Plan(serde_json::Value),
    /// What `refuse_plan` said: `reason`, `message` and perhaps `same_as`.
    Refusal(serde_json::Value),
}

pub struct Agent<'a> {
    provider: &'a dyn Provider,
    /// The system prompt in blocks: the instructions, then the database.
    system: Vec<String>,
    max_turns: u32,
    verbose: bool,
    usage: Cell<Usage>,
    /// Organize only these blobs, not every pending one.
    only: Option<Vec<i64>>,
    /// The names a plan's SQL may bind (`prepare`).
    rules: PlanRules,
    trace: RefCell<Vec<Call>>,
    /// The command's meter, which also holds it to its budget.
    meter: Option<&'a Meter>,
    /// Say nothing about the steps, which show the data (a server's log is no place for it).
    quiet: bool,
}

impl<'a> Agent<'a> {
    pub fn new(provider: &'a dyn Provider, system: String, max_turns: u32, verbose: bool) -> Self {
        Agent {
            provider,
            system: vec![system],
            max_turns,
            verbose,
            usage: Cell::new(Usage::default()),
            only: None,
            rules: PlanRules::default(),
            trace: RefCell::new(Vec::new()),
            meter: None,
            quiet: false,
        }
    }

    /// Says nothing on standard error about what it does.
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// Reports every request to `meter`, which may stop the run when its budget is spent.
    pub fn meter(mut self, meter: &'a Meter) -> Self {
        self.meter = Some(meter);
        self
    }

    /// The tool calls of the last run.
    pub fn trace(&self) -> Vec<Call> {
        self.trace.borrow().clone()
    }

    /// Limits an organize pass to these blobs.
    pub fn only(mut self, blobs: Vec<i64>) -> Self {
        self.only = Some(blobs);
        self
    }

    /// The system prompt in its blocks (`system_blocks`), so each can be cached apart.
    pub fn system_blocks(mut self, blocks: Vec<String>) -> Self {
        self.system = blocks;
        self
    }

    /// What the brief holds a plan to: the names it may bind and more (`prepare`).
    pub fn rules(mut self, rules: PlanRules) -> Self {
        self.rules = rules;
        self
    }

    pub fn usage(&self) -> Usage {
        self.usage.get()
    }

    pub fn run(&self, op: &Op, mode: Mode, request: &str, is_sql: bool) -> Result<Outcome> {
        let store = op.store();
        let defs = tools::definitions(mode);
        let only = self.only.as_deref();
        self.trace.borrow_mut().clear();
        let system = self.system_for(mode, store)?;
        let mut messages = vec![Message::user_text(first_message(
            store, mode, request, is_sql, only,
        )?)];
        // What this run costs, kept with its operation.
        let (mut spent, mut turns, mut took) = (Usage::default(), 0u32, Duration::ZERO);
        for _ in 0..self.max_turns {
            if let Some(m) = self.meter {
                m.before_turn()?;
            }
            let started = Instant::now();
            // The request to the model times out at the command's deadline.
            crate::llm::set_deadline(self.meter.and_then(|m| m.deadline()));
            let resp = self.provider.complete(&system, &messages, &defs);
            if let Some(m) = self.meter {
                m.after_turn(resp.as_ref().ok().map(|r| r.usage), started.elapsed());
            }
            turns += 1;
            took += started.elapsed();
            if let Ok(r) = &resp {
                spent += r.usage;
            }
            op.set_usage(self.usage_json(spent, turns, took));
            if resp.is_err()
                && let Some(m) = self.meter
            {
                m.past_deadline()?;
            }
            let resp = resp?;
            let mut u = self.usage.get();
            u += resp.usage;
            self.usage.set(u);
            let calls: Vec<(String, String, serde_json::Value)> = resp
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();
            let text: String = resp
                .content
                .iter()
                .filter_map(|b| {
                    if let Block::Text(t) = b {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            messages.push(Message {
                role: Role::Assistant,
                content: resp.content,
            });
            if calls.is_empty() {
                if resp.stop == StopReason::MaxTokens {
                    bail!(
                        "the model's response was cut off (raise max_tokens in .tud/config.toml)"
                    );
                }
                if text.trim().is_empty() {
                    bail!("the model stopped without answering");
                }
                return Ok(Outcome::Reply(text.trim().to_string()));
            }
            let mut results = Vec::new();
            let mut outcome = None;
            for (id, name, input) in calls {
                if self.verbose {
                    eprintln!("tud> {name} {}", abbreviate(&input.to_string(), 400));
                }
                let called = tools::call(op, mode, &name, &input, only, &self.rules);
                let (content, is_error) = match called {
                    Ok(tools::Step::Continue(s)) => (s, false),
                    Ok(tools::Step::Done(o)) => {
                        outcome.get_or_insert(o);
                        ("done".to_string(), false)
                    }
                    Err(e) => (format!("{e:#}"), true),
                };
                // The model can't work around a full database; stop rather than let it try.
                if let Some(limit) = store.hit_size_limit() {
                    bail!("the database reached its size limit of {limit} bytes");
                }
                self.trace.borrow_mut().push(Call {
                    name: name.clone(),
                    input: input.clone(),
                    is_error,
                });
                if self.verbose {
                    let tag = if is_error { "error" } else { "ok" };
                    eprintln!("tud< {tag}: {}", abbreviate(&content, 400));
                } else if mode == Mode::Organize
                    && !self.quiet
                    && let Some(note) = step_note(&name, &input, &content, is_error)
                {
                    // Organizing can take a while; say what is happening.
                    eprintln!("tud:   {note}");
                }
                results.push(Block::ToolResult {
                    id,
                    content,
                    is_error,
                });
            }
            messages.push(Message {
                role: Role::User,
                content: results,
            });
            if let Some(o) = outcome {
                return Ok(o);
            }
        }
        bail!(
            "gave up after {} turns without finishing; nothing was changed",
            self.max_turns
        )
    }

    /// The system prompt for a run, in blocks from the most widely shared to the least, so that
    /// a provider's cache keeps what doesn't change. For `prepare`: the instructions with the
    /// prepare prompt and the server's standing rules (the same for every app), then the
    /// database with the app's rules (the same for one app), then the schema (the same until
    /// it changes). Worked out once, so the blocks stay the same across the run's turns.
    fn system_for(&self, mode: Mode, store: &Store) -> Result<Vec<String>> {
        let mut blocks = self.system.clone();
        if mode != Mode::Prepare {
            return Ok(blocks);
        }
        if blocks.is_empty() {
            blocks.push(String::new());
        }
        blocks[0].push_str(&format!("\n\n## Preparing an endpoint\n\n{PREPARE_PROMPT}"));
        if let Some(standing) = self
            .rules
            .standing
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            blocks[0].push_str(&format!(
                "\n<standing_rules>\n{}\n</standing_rules>\n",
                standing.trim()
            ));
        }
        if blocks.len() < 2 {
            blocks.push(String::new());
        }
        if let Some(rules) = self
            .rules
            .app_rules
            .as_deref()
            .filter(|r| !r.trim().is_empty())
        {
            blocks[1].push_str(&format!("\n<rules>\n{}\n</rules>\n", rules.trim()));
        }
        blocks.truncate(2);
        blocks.push(format!(
            "<schema>\n{}</schema>\n",
            tools::schema_text(store)?
        ));
        Ok(blocks)
    }

    /// A run's cost as `history` shows it, in the shape of an answer's `usage`.
    fn usage_json(&self, u: Usage, turns: u32, took: Duration) -> serde_json::Value {
        let (provider, model) = self.meter.map(|m| m.names()).unwrap_or_default();
        let name = |s: String| (!s.is_empty()).then_some(s);
        serde_json::json!({
            "provider": name(provider),
            "model": name(model),
            "input_tokens": u.input_tokens,
            "cached_input_tokens": u.cached_input_tokens,
            "cache_write_input_tokens": u.cache_write_input_tokens,
            "output_tokens": u.output_tokens,
            "turns": turns,
            "ms": took.as_millis() as u64,
        })
    }
}

/// The base prompt (or `./system.md`), plus the database description and learned notes.
pub fn system_prompt(store: &Store, override_path: &Path) -> Result<String> {
    Ok(system_blocks(store, Some(override_path))?.join("\n\n"))
}

/// The system prompt in two blocks: the instructions (the built-in prompt, or the override
/// file if there is one), which are the same for every database, and this database.
pub fn system_blocks(store: &Store, override_path: Option<&Path>) -> Result<Vec<String>> {
    let base = override_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| BASE_PROMPT.to_string());
    Ok(vec![base, database_text(store)?])
}

fn database_text(store: &Store) -> Result<String> {
    let mut out = String::from("## This database\n\n");
    out.push_str(&format!(
        "Name: {}\n",
        store.meta("name")?.unwrap_or_default()
    ));
    let desc = store.meta("description")?.unwrap_or_default();
    if !desc.is_empty() {
        out.push_str(&format!("Description from its owner: {desc}\n"));
    }
    let notes = store.notes()?;
    if !notes.is_empty() {
        out.push_str("\n## Conventions you saved earlier\n\n");
        for n in notes {
            out.push_str(&format!("- {n}\n"));
        }
    }
    Ok(out)
}

/// A one-line account of an organize step, for the person waiting on it.
fn step_note(
    name: &str,
    input: &serde_json::Value,
    result: &str,
    is_error: bool,
) -> Option<String> {
    if is_error {
        // The model sees the error and usually fixes it; only the outcome matters here.
        return None;
    }
    match name {
        "sql_execute" => {
            let sql = input["sql"].as_str()?.trim();
            Some(abbreviate(sql.lines().next().unwrap_or(sql), 90))
        }
        "bulk_load" => Some(result.to_string()),
        "mark_blob" => {
            let id = input["id"].as_i64()?;
            Some(match (input["status"].as_str()?, input["note"].as_str()) {
                ("failed", Some(note)) => format!("blob #{id} failed: {note}"),
                (status, _) => format!("blob #{id} {status}"),
            })
        }
        _ => None,
    }
}

fn first_message(
    store: &Store,
    mode: Mode,
    request: &str,
    is_sql: bool,
    only: Option<&[i64]>,
) -> Result<String> {
    let mut m = format!("<command>{}</command>\n", mode.verb());
    if mode == Mode::Prepare {
        // Already laid out in tags of its own. The instructions and the schema are in the
        // system prompt, where they are cached.
        m.push_str(request);
        m.push_str(
            "\nCompile this endpoint as the system prompt's section on preparing an endpoint \
             says. The tables are in its <schema>.\n",
        );
        return Ok(m);
    } else if !request.is_empty() {
        let kind = if is_sql { " kind=\"sql\"" } else { "" };
        m.push_str(&format!("<request{kind}>{request}</request>\n"));
    }
    m.push_str(&format!(
        "\n<schema>\n{}</schema>\n",
        tools::schema_text(store)?
    ));
    if mode == Mode::Organize {
        m.push_str(&format!(
            "\n<pending_blobs>\n{}</pending_blobs>\n",
            tools::pending_text(store, only)?
        ));
    }
    m.push('\n');
    m.push_str(mode.instructions());
    Ok(m)
}

fn abbreviate(s: &str, max: usize) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::Scripted;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.sqlite"), dir.path().join("snap")).unwrap();
        s.init("t", "CRM").unwrap();
        (dir, s)
    }

    fn run(s: &Store, p: &Scripted, mode: Mode, req: &str) -> Outcome {
        let agent = Agent::new(p, "sys".into(), 10, false);
        let op = s.begin_op(mode.verb(), req, mode != Mode::Select).unwrap();
        let out = agent.run(&op, mode, req, false).unwrap();
        op.commit("ok").unwrap();
        out
    }

    #[test]
    fn organize_csv_then_select_delete_correct() {
        let (_d, s) = store();
        s.insert_blob(
            "employees.csv",
            "employees.csv",
            "text/csv",
            b"name,surname\nBob,Smith\nMary,Gaugin\nGeorge,Finch\nGary,Smith\n",
        )
        .unwrap();

        let p = Scripted::new(vec![
            vec![(
                "sql_execute",
                json!({"sql": "CREATE TABLE employees (id INTEGER PRIMARY KEY AUTOINCREMENT, first_name TEXT, last_name TEXT)"}),
            )],
            vec![
                (
                    "bulk_load",
                    json!({"blob_id": 1, "table": "employees", "columns": [
                    {"column": "first_name", "source": "name"}, {"column": "last_name", "source": "surname"}]}),
                ),
                (
                    "update_catalog",
                    json!({"table": "employees", "description": "staff", "blob_ids": [1]}),
                ),
                ("mark_blob", json!({"id": 1, "status": "organized"})),
            ],
            vec![("reply", json!({"message": "Stored 4 employees"}))],
        ]);
        assert_eq!(
            run(&s, &p, Mode::Organize, ""),
            Outcome::Reply("Stored 4 employees".into())
        );
        assert!(s.pending_blobs().unwrap().is_empty());

        // select is read-only: writes are refused, the query is validated before it's accepted
        let p = Scripted::new(vec![
            vec![("sql_execute", json!({"sql": "DELETE FROM employees"}))],
            vec![("return_query", json!({"sql": "SELECT nope FROM employees"}))],
            vec![(
                "return_query",
                json!({"sql": "SELECT id, first_name FROM employees ORDER BY id"}),
            )],
        ]);
        let out = run(&s, &p, Mode::Select, "all employees");
        assert!(matches!(out, Outcome::Query { .. }));
        let seen = p.seen.borrow();
        let first_results = &seen[1].last().unwrap().content;
        assert!(matches!(
            &first_results[0],
            Block::ToolResult { is_error: true, .. }
        ));
        drop(seen);

        let p = Scripted::new(vec![
            vec![(
                "sql_execute",
                json!({"sql": "DELETE FROM employees WHERE last_name = 'Smith'"}),
            )],
            vec![(
                "reply",
                json!({"message": "Deleted employees Bob Smith and Gary Smith"}),
            )],
        ]);
        run(&s, &p, Mode::Delete, "employee with Smith surname");
        assert_eq!(
            s.query("SELECT * FROM employees", None).unwrap().rows.len(),
            2
        );

        let p = Scripted::new(vec![
            vec![("list_operations", json!({}))],
            vec![("undo_operation", json!({"op_id": 4}))],
            vec![(
                "sql_execute",
                json!({"sql": "DELETE FROM employees WHERE first_name = 'Bob'"}),
            )],
            vec![(
                "reply",
                json!({"message": "Corrected, Gary Smith was undeleted"}),
            )],
        ]);
        run(&s, &p, Mode::Correct, "I meant to delete only Bob Smith");
        let r = s
            .query("SELECT first_name FROM employees ORDER BY id", None)
            .unwrap();
        let names: Vec<_> = r.rows.iter().map(|r| format!("{:?}", r[0])).collect();
        assert_eq!(
            names,
            ["Text(\"Mary\")", "Text(\"George\")", "Text(\"Gary\")"]
        );
    }

    #[test]
    fn plan_tools_are_offered_to_prepare_alone() {
        let names = |mode| -> Vec<&str> {
            tools::definitions(mode)
                .into_iter()
                .map(|t| t.name)
                .collect()
        };
        let prepare = names(Mode::Prepare);
        assert!(prepare.contains(&"return_plan") && prepare.contains(&"refuse_plan"));
        assert!(prepare.contains(&"sql_execute") && prepare.contains(&"describe_schema"));
        for absent in [
            "return_query",
            "reply",
            "undo_operation",
            "bulk_load",
            "save_note",
        ] {
            assert!(!prepare.contains(&absent), "{absent}");
        }
        for mode in [
            Mode::Organize,
            Mode::Select,
            Mode::Delete,
            Mode::Correct,
            Mode::Free,
            Mode::Optimise,
        ] {
            let offered = names(mode);
            assert!(!offered.contains(&"return_plan") && !offered.contains(&"refuse_plan"));
        }
    }

    #[test]
    fn plain_text_answer_is_a_reply_and_budget_is_enforced() {
        let (_d, s) = store();
        let p = Scripted::new(vec![vec![("describe_schema", json!({}))]; 3]);
        let agent = Agent::new(&p, "sys".into(), 2, false);
        let op = s.begin_op("free", "x", true).unwrap();
        assert!(agent.run(&op, Mode::Free, "x", false).is_err());
    }
}
