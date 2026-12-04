//! Reusing the model's work when nothing it depended on has changed.
//!
//! Two kinds of entries:
//! - **answers**: the final SQL (or reply) for a `select` (or a free-form question). The SQL is
//!   run again on every hit, so results are always current; the entry only needs the schema of
//!   the tables it reads to be unchanged. If the model looked at rows to work out its answer,
//!   the entry also needs those tables' rows unchanged.
//! - **layouts**: how a CSV/TSV with a given header was loaded (target tables and column
//!   mappings), reused for new files with exactly the same header.
//!
//! An entry expires when the tables it depends on change shape, when data it depends on changes,
//! when the instructions (system prompt, saved notes, description) change, when it gets older
//! than `max_age_days`, when `correct` follows it, or by hand with `tud cache clear`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::agent::{self, Call, Mode, Outcome};
use crate::store::{CacheRow, Op, Store};

pub const ANSWER: &str = "answer";
pub const LAYOUT: &str = "layout";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub enabled: bool,
    /// Entries older than this are asked again (0: no limit).
    pub max_age_days: u32,
    /// The least recently used entries beyond this are dropped.
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        CacheConfig {
            enabled: true,
            max_age_days: 30,
            max_entries: 1000,
        }
    }
}

impl CacheConfig {
    pub fn is_default(&self) -> bool {
        *self == CacheConfig::default()
    }
}

/// A stable 64-bit FNV-1a hash, as hex. Not for security; only to notice changes.
pub fn fingerprint(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Requests that differ only in spacing or a trailing full stop or question mark are the same.
pub fn normalize(request: &str) -> String {
    request
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', '?', '!'])
        .trim_end()
        .to_string()
}

/// Why an entry no longer holds, or `None` if it does.
pub fn stale(store: &Store, row: &CacheRow, prompt_hash: &str) -> Result<Option<String>> {
    if row.old {
        return Ok(Some("it is older than the age limit".into()));
    }
    if row.prompt_hash != prompt_hash {
        return Ok(Some(
            "the instructions, description or saved notes changed".into(),
        ));
    }
    if fingerprint(&store.schema_of(&row.tables)?) != row.schema_hash {
        return Ok(Some(format!("the layout of {} changed", list(&row.tables))));
    }
    if let Some(versions) = &row.data {
        let tables: Vec<String> = versions.keys().cloned().collect();
        let now = store.table_versions(&tables)?;
        let changed: Vec<String> = tables
            .into_iter()
            .filter(|t| now.get(t) != versions.get(t))
            .collect();
        if !changed.is_empty() {
            return Ok(Some(format!("the data in {} changed", list(&changed))));
        }
    }
    Ok(None)
}

fn list(tables: &[String]) -> String {
    if tables.is_empty() {
        "the database".into()
    } else {
        tables.join(", ")
    }
}

/// Every entry, with why it no longer holds (`None`: it does).
pub fn entries(
    store: &Store,
    cfg: &CacheConfig,
    prompt_hash: &str,
) -> Result<Vec<(CacheRow, Option<String>)>> {
    store
        .cache_rows("1", &[], cfg.max_age_days)?
        .into_iter()
        .map(|r| {
            let why = stale(store, &r, prompt_hash)?;
            Ok((r, why))
        })
        .collect()
}

/// Forgets the entries with these ids (all if none are given) whose request contains
/// `pattern` (case-insensitive). Returns how many were forgotten.
pub fn clear(store: &Store, ids: &[i64], pattern: Option<&str>) -> Result<usize> {
    let rows = store.cache_rows("1", &[], 0)?;
    if let Some(missing) = ids.iter().find(|id| !rows.iter().any(|r| r.id == **id)) {
        anyhow::bail!("no cache entry #{missing}");
    }
    let needle = pattern.map(str::to_lowercase);
    let chosen: Vec<i64> = rows
        .iter()
        .filter(|r| ids.is_empty() || ids.contains(&r.id))
        .filter(|r| {
            needle
                .as_ref()
                .is_none_or(|n| r.request.to_lowercase().contains(n))
        })
        .map(|r| r.id)
        .collect();
    store.cache_delete(&chosen)
}

/// Forgets the entries that no longer hold.
pub fn prune(store: &Store, cfg: &CacheConfig, prompt_hash: &str) -> Result<usize> {
    let stale: Vec<i64> = entries(store, cfg, prompt_hash)?
        .into_iter()
        .filter(|(_, why)| why.is_some())
        .map(|(r, _)| r.id)
        .collect();
    store.cache_delete(&stale)
}

/// A still-valid answer to `request`. A stale one is dropped, saying why.
pub fn find_answer(
    store: &Store,
    cfg: &CacheConfig,
    mode: Mode,
    request: &str,
    prompt_hash: &str,
) -> Result<Option<(i64, Outcome)>> {
    let key = normalize(request);
    let Some(row) = store
        .cache_rows(
            "kind = ?1 AND mode = ?2 AND key = ?3",
            &[&ANSWER, &mode.verb(), &key],
            cfg.max_age_days,
        )?
        .pop()
    else {
        return Ok(None);
    };
    if let Some(why) = stale(store, &row, prompt_hash)? {
        eprintln!("tud: asking the model again because {why}");
        store.cache_delete(&[row.id])?;
        return Ok(None);
    }
    let r: Json = serde_json::from_str(&row.result)?;
    let outcome = match r["type"].as_str() {
        Some("query") => Outcome::Query {
            sql: r["sql"].as_str().unwrap_or_default().to_string(),
            message: r["message"].as_str().map(String::from),
        },
        _ => Outcome::Reply(r["message"].as_str().unwrap_or_default().to_string()),
    };
    Ok(Some((row.id, outcome)))
}

/// Whether the model looked at rows (not just the schema) while working out its answer.
fn looked_at_data(trace: &[Call]) -> bool {
    trace
        .iter()
        .any(|c| !c.is_error && matches!(c.name.as_str(), "sql_query" | "read_blob"))
}

/// Remembers the answer to `request` if it can be reused. `explored` are the tables the
/// model's own queries read.
#[allow(clippy::too_many_arguments)]
pub fn remember_answer(
    store: &Store,
    cfg: &CacheConfig,
    mode: Mode,
    request: &str,
    prompt_hash: &str,
    outcome: &Outcome,
    trace: &[Call],
    explored: BTreeSet<String>,
    op_id: i64,
) -> Result<()> {
    let data_too = looked_at_data(trace);
    let (tables, result) = match outcome {
        Outcome::Query { sql, message } => {
            let mut tables = store.tables_read_by(sql)?;
            if data_too {
                tables.extend(explored.iter().cloned());
            }
            (
                tables,
                json!({"type": "query", "sql": sql, "message": message}),
            )
        }
        // A free-form request that ended in a reply may have been a change it couldn't make;
        // asking again is the safe choice.
        Outcome::Reply(_) if mode != Mode::Select => return Ok(()),
        // A plan belongs to whoever asked for it and is never an answer to give again.
        Outcome::Proposals(_) | Outcome::Plan(_) | Outcome::Refusal(_) => return Ok(()),
        Outcome::Reply(message) => {
            let tables = if explored.is_empty() {
                store.user_tables()?.into_iter().collect()
            } else {
                explored.clone()
            };
            (tables, json!({"type": "reply", "message": message}))
        }
    };
    let tables: Vec<String> = tables.into_iter().collect();
    let data = if data_too {
        let looked: Vec<String> = if explored.is_empty() {
            tables.clone()
        } else {
            explored.into_iter().collect()
        };
        Some(store.table_versions(&looked)?)
    } else {
        None
    };
    store.cache_put(
        &CacheRow {
            id: 0,
            kind: ANSWER.into(),
            mode: mode.verb().into(),
            key: normalize(request),
            request: request.into(),
            prompt_hash: prompt_hash.into(),
            schema_hash: fingerprint(&store.schema_of(&tables)?),
            tables,
            data,
            result: result.to_string(),
            op_id: Some(op_id),
            last_op: Some(op_id),
            created_at: String::new(),
            last_used_at: None,
            hits: 0,
            old: false,
        },
        cfg.max_entries,
    )?;
    Ok(())
}

/// Forgets answers given by the last `select` or free-form command before operation `before`,
/// which a `correct` is presumably about. Returns the requests forgotten.
pub fn forget_last_answer(store: &Store, before: i64) -> Result<Vec<String>> {
    let rows = store.cache_rows(
        "kind = 'answer' AND last_op = (SELECT max(id) FROM _tud_ops
            WHERE id < ?1 AND verb IN ('select', 'free'))",
        &[&before],
        0,
    )?;
    store.cache_delete(&rows.iter().map(|r| r.id).collect::<Vec<_>>())?;
    Ok(rows.into_iter().map(|r| r.request).collect())
}

/// The layout key of a delimited blob: its type and header fields.
pub fn layout_key(store: &Store, blob_id: i64) -> Result<Option<String>> {
    let (info, head) = store.blob_head(blob_id, 64 << 10)?;
    let delimiter = match info.mime.as_str() {
        "text/csv" => b',',
        "text/tab-separated-values" => b'\t',
        _ => return Ok(None),
    };
    // A header that doesn't end inside the head can't be compared.
    if !head.contains(&b'\n') {
        return Ok(None);
    }
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .from_reader(&head[..]);
    let Some(Ok(header)) = rdr.byte_records().next() else {
        return Ok(None);
    };
    let fields: Vec<String> = header
        .iter()
        .map(|f| {
            String::from_utf8_lossy(f)
                .trim_start_matches('\u{feff}')
                .trim()
                .to_string()
        })
        .collect();
    Ok(Some(format!("{}\n{}", info.mime, fields.join("\t"))))
}

/// After the model organized blobs `ids`, remembers how each delimited one was loaded so files
/// with the same header can be loaded the same way. Only plain loads count: if the model also
/// changed rows with SQL, or filled a column with a constant (often taken from the file's
/// name), the next file may need something different.
pub fn remember_layouts(
    store: &Store,
    cfg: &CacheConfig,
    trace: &[Call],
    ids: &[i64],
    prompt_hash: &str,
    op_id: i64,
) -> Result<usize> {
    let only_creates = trace
        .iter()
        .filter(|c| c.name == "sql_execute" && !c.is_error)
        .all(|c| {
            c.input["sql"]
                .as_str()
                .unwrap_or_default()
                .split(';')
                .map(|s| s.trim().to_uppercase())
                .filter(|s| !s.is_empty())
                .all(|s| {
                    s.starts_with("CREATE TABLE")
                        || s.starts_with("CREATE INDEX")
                        || s.starts_with("CREATE UNIQUE INDEX")
                })
        });
    if !only_creates {
        return Ok(0);
    }
    let mut n = 0;
    for id in store.organized_blobs(ids)? {
        let loads: Vec<&Json> = trace
            .iter()
            .filter(|c| {
                c.name == "bulk_load" && !c.is_error && c.input["blob_id"].as_i64() == Some(id)
            })
            .map(|c| &c.input)
            .collect();
        let constant = loads.iter().any(|l| {
            l["columns"]
                .as_array()
                .is_some_and(|cols| cols.iter().any(|c| c.get("source").is_none()))
        });
        if loads.is_empty() || constant {
            continue;
        }
        let Some(key) = layout_key(store, id)? else {
            continue;
        };
        let steps: Vec<Json> = loads
            .iter()
            .map(|l| json!({"table": l["table"], "columns": l["columns"]}))
            .collect();
        let tables: BTreeSet<String> = loads
            .iter()
            .filter_map(|l| l["table"].as_str().map(String::from))
            .collect();
        let tables: Vec<String> = tables.into_iter().collect();
        let source = store.blob_head(id, 0)?.0.source;
        store.cache_put(
            &CacheRow {
                id: 0,
                kind: LAYOUT.into(),
                mode: Mode::Organize.verb().into(),
                key,
                request: format!("files shaped like {source}"),
                prompt_hash: prompt_hash.into(),
                schema_hash: fingerprint(&store.schema_of(&tables)?),
                tables,
                data: None,
                result: Json::Array(steps).to_string(),
                op_id: Some(op_id),
                last_op: Some(op_id),
                created_at: String::new(),
                last_used_at: None,
                hits: 0,
                old: false,
            },
            cfg.max_entries,
        )?;
        n += 1;
    }
    Ok(n)
}

/// Loads the pending blobs (or those in `only`) whose header matches a remembered layout,
/// without the model, in one operation. Returns the blobs it organized; if any load fails,
/// nothing is kept and the model gets them all.
pub fn replay_layouts(
    store: &Store,
    cfg: &CacheConfig,
    only: Option<&[i64]>,
    prompt_hash: &str,
) -> Result<Vec<i64>> {
    let mut plan: Vec<(i64, CacheRow)> = Vec::new();
    let mut checked: BTreeMap<String, bool> = BTreeMap::new();
    for b in store.pending_blobs()? {
        if only.is_some_and(|ids| !ids.contains(&b.id)) {
            continue;
        }
        let Some(key) = layout_key(store, b.id)? else {
            continue;
        };
        let Some(row) = store
            .cache_rows(
                "kind = ?1 AND mode = 'organize' AND key = ?2",
                &[&LAYOUT, &key],
                cfg.max_age_days,
            )?
            .pop()
        else {
            continue;
        };
        let ok = match checked.get(&key) {
            Some(ok) => *ok,
            None => {
                let ok = match stale(store, &row, prompt_hash)? {
                    Some(why) => {
                        eprintln!("tud: not reusing the layout of {}: {why}", row.request);
                        store.cache_delete(&[row.id])?;
                        false
                    }
                    None => true,
                };
                checked.insert(key, ok);
                ok
            }
        };
        if ok {
            plan.push((b.id, row));
        }
    }
    if plan.is_empty() {
        return Ok(Vec::new());
    }
    eprintln!(
        "tud: loading {} file(s) the same way as earlier files with the same columns...",
        plan.len()
    );
    let op = store.begin_op("organize", "files with a known layout", true)?;
    match load_all(&op, &plan) {
        Ok(()) => {
            let id = op.id;
            op.commit(&format!(
                "loaded {} file(s) with remembered layouts",
                plan.len()
            ))?;
            for (_, row) in &plan {
                store.cache_used(row.id, id)?;
            }
            Ok(plan.into_iter().map(|(b, _)| b).collect())
        }
        Err(e) => {
            eprintln!("tud: couldn't reuse the remembered layouts ({e:#}); asking the model");
            op.rollback(&format!("{e:#}"))?;
            Ok(Vec::new())
        }
    }
}

fn load_all(op: &Op, plan: &[(i64, CacheRow)]) -> Result<()> {
    for (blob, row) in plan {
        let steps: Vec<Json> = serde_json::from_str(&row.result)?;
        for step in steps {
            let mut input = step.clone();
            input["blob_id"] = json!(blob);
            let note = agent::bulk_load(op, &input)?;
            eprintln!("tud:   {note}");
        }
        op.store().set_blob_status(*blob, "organized", None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_fingerprints() {
        assert_eq!(normalize("  all   employees? "), "all employees");
        assert_eq!(normalize("Smith, Bob."), "Smith, Bob");
        assert_eq!(fingerprint("a"), fingerprint("a"));
        assert_ne!(fingerprint("a"), fingerprint("b"));
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.sqlite"), dir.path().join("snap")).unwrap();
        let op = s.begin_op("organize", "", true).unwrap();
        op.execute(
            "CREATE TABLE employees (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT);
             CREATE TABLE orders (id INTEGER PRIMARY KEY AUTOINCREMENT, item TEXT);
             INSERT INTO employees(name) VALUES ('Bob'), ('Mary');",
        )
        .unwrap();
        op.commit("setup").unwrap();
        (dir, s)
    }

    fn change(s: &Store, sql: &str) -> i64 {
        let op = s.begin_op("free", sql, true).unwrap();
        op.execute(sql).unwrap();
        let id = op.id;
        op.commit("ok").unwrap();
        id
    }

    fn call(name: &str, input: Json) -> Call {
        Call {
            name: name.into(),
            input,
            is_error: false,
        }
    }

    fn remember(s: &Store, request: &str, trace: &[Call], explored: &[&str]) {
        let sql = "SELECT name FROM employees ORDER BY id".to_string();
        remember_answer(
            s,
            &CacheConfig::default(),
            Mode::Select,
            request,
            "p1",
            &Outcome::Query { sql, message: None },
            trace,
            explored.iter().map(|t| t.to_string()).collect(),
            1,
        )
        .unwrap();
    }

    fn find(s: &Store, request: &str, prompt: &str) -> bool {
        find_answer(s, &CacheConfig::default(), Mode::Select, request, prompt)
            .unwrap()
            .is_some()
    }

    #[test]
    fn a_schema_only_answer_survives_new_rows_but_not_a_new_layout() {
        let (_d, s) = store();
        remember(
            &s,
            "all employees",
            &[call("return_query", json!({}))],
            &["employees"],
        );
        assert!(
            find(&s, "all  employees?", "p1"),
            "spacing and ? don't matter"
        );
        assert!(
            !find(&s, "all employees", "p2"),
            "new instructions expire it"
        );

        remember(
            &s,
            "all employees",
            &[call("return_query", json!({}))],
            &["employees"],
        );
        change(&s, "INSERT INTO employees(name) VALUES ('Gary')");
        assert!(
            find(&s, "all employees", "p1"),
            "the SQL is rerun, so new rows are fine"
        );
        change(&s, "ALTER TABLE employees ADD COLUMN email TEXT");
        assert!(!find(&s, "all employees", "p1"));
        assert!(
            s.cache_rows("1", &[], 0).unwrap().is_empty(),
            "a stale entry is dropped"
        );
    }

    #[test]
    fn an_answer_worked_out_from_rows_expires_when_those_rows_change() {
        let (_d, s) = store();
        let looked = [call("sql_query", json!({"sql": "SELECT * FROM employees"}))];
        remember(&s, "the newest employee", &looked, &["employees"]);
        change(&s, "INSERT INTO orders(item) VALUES ('pen')");
        assert!(
            find(&s, "the newest employee", "p1"),
            "other tables don't matter"
        );
        let op = change(
            &s,
            "UPDATE employees SET name = 'Robert' WHERE name = 'Bob'",
        );
        assert!(!find(&s, "the newest employee", "p1"));

        // Undoing a change is a change too.
        remember(&s, "the newest employee", &looked, &["employees"]);
        s.undo(op, false).unwrap();
        assert!(!find(&s, "the newest employee", "p1"));
    }

    #[test]
    fn correct_forgets_the_answer_it_follows() {
        let (_d, s) = store();
        let op = s.begin_op("select", "all employees", false).unwrap();
        let id = op.id;
        op.commit("ok").unwrap();
        remember_answer(
            &s,
            &CacheConfig::default(),
            Mode::Select,
            "all employees",
            "p1",
            &Outcome::Reply("Bob and Mary".into()),
            &[],
            BTreeSet::new(),
            id,
        )
        .unwrap();
        assert_eq!(forget_last_answer(&s, id + 1).unwrap(), ["all employees"]);
        assert!(!find(&s, "all employees", "p1"));
    }

    #[test]
    fn files_with_a_known_header_load_without_the_model() {
        let (_d, s) = store();
        let cfg = CacheConfig::default();
        let first = s
            .insert_blob("a.csv", "jan.csv", "text/csv", b"name\nAnn\nBen\n")
            .unwrap();
        let op = s.begin_op("organize", "", true).unwrap();
        let load = json!({"blob_id": first, "table": "employees",
            "columns": [{"column": "name", "source": "name"}]});
        agent::bulk_load(&op, &load).unwrap();
        s.set_blob_status(first, "organized", None).unwrap();
        op.commit("ok").unwrap();
        let trace = [
            call(
                "sql_execute",
                json!({"sql": "CREATE TABLE IF NOT EXISTS x (id INTEGER PRIMARY KEY)"}),
            ),
            call("bulk_load", load),
        ];
        assert_eq!(
            remember_layouts(&s, &cfg, &trace, &[first], "p1", 9).unwrap(),
            1
        );

        // Rows changed by hand, or a constant column, make a load not worth repeating.
        let update = [call(
            "sql_execute",
            json!({"sql": "UPDATE employees SET name = upper(name)"}),
        )];
        assert_eq!(
            remember_layouts(&s, &cfg, &update, &[first], "p1", 9).unwrap(),
            0
        );

        let second = s
            .insert_blob("b.csv", "feb.csv", "text/csv", b"name\nCid\n")
            .unwrap();
        let other = s
            .insert_blob("c.csv", "other.csv", "text/csv", b"title\nX\n")
            .unwrap();
        assert_eq!(replay_layouts(&s, &cfg, None, "p1").unwrap(), [second]);
        let pending: Vec<i64> = s.pending_blobs().unwrap().iter().map(|b| b.id).collect();
        assert_eq!(pending, [other]);
        let names = s.query("SELECT count(*) FROM employees", None).unwrap();
        assert_eq!(names.rows[0][0], rusqlite::types::Value::Integer(5));

        // Once the table changes shape, the layout no longer applies.
        change(&s, "ALTER TABLE employees ADD COLUMN email TEXT");
        s.insert_blob("d.csv", "mar.csv", "text/csv", b"name\nDee\n")
            .unwrap();
        assert!(replay_layouts(&s, &cfg, None, "p1").unwrap().is_empty());
    }
}
