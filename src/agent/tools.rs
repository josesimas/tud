//! Tool definitions offered to the model and their implementations.

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::types::Value;
use serde_json::{Value as Json, json};

use super::{Mode, Outcome, plan};
use crate::llm::ToolDef;
use crate::progress::Progress;
use crate::store::{Op, Store, value_to_json};

const QUERY_ROWS: usize = 50;
const READ_CHUNK: usize = 20_000;
const PREVIEW_CHARS: usize = 1_500;
/// How much of a blob is read to preview it.
const HEAD_BYTES: usize = 16 << 10;

pub enum Step {
    Continue(String),
    Done(Outcome),
}

const READ_ONLY: &[&str] = &[
    "describe_schema",
    "sql_query",
    "list_operations",
    "return_query",
    "reply",
];

pub fn definitions(mode: Mode) -> Vec<ToolDef> {
    all()
        .into_iter()
        .filter(|t| match mode {
            // No blobs, no undo and no notes: part of the request is untrusted, and nothing it
            // leads to should outlive a refusal or reach later commands.
            Mode::Prepare => matches!(
                t.name,
                "describe_schema"
                    | "sql_query"
                    | "sql_execute"
                    | "update_catalog"
                    | "return_plan"
                    | "refuse_plan"
            ),
            _ if matches!(t.name, "return_plan" | "refuse_plan") => false,
            Mode::Select => READ_ONLY.contains(&t.name),
            Mode::Optimise => matches!(
                t.name,
                "describe_schema" | "sql_query" | "propose_optimisations" | "reply"
            ),
            Mode::Organize => !matches!(t.name, "return_query" | "propose_optimisations"),
            _ => t.name != "propose_optimisations",
        })
        .collect()
}

fn all() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "describe_schema",
            description: "List the user tables with their columns, row counts and catalog descriptions.",
            schema: json!({"type": "object", "properties": {}}),
        },
        ToolDef {
            name: "sql_query",
            description: "Run one read-only SQL statement and see up to max_rows rows (default 50).",
            schema: json!({"type": "object", "properties": {
                "sql": {"type": "string"},
                "max_rows": {"type": "integer"}
            }, "required": ["sql"]}),
        },
        ToolDef {
            name: "sql_execute",
            description: "Run one or more SQL statements that change data or schema. They run atomically: \
                if any statement fails, none of them take effect. Returns the number of rows changed.",
            schema: json!({"type": "object", "properties": {"sql": {"type": "string"}}, "required": ["sql"]}),
        },
        ToolDef {
            name: "list_pending_blobs",
            description: "List blobs waiting to be organized, with a preview of each.",
            schema: json!({"type": "object", "properties": {}}),
        },
        ToolDef {
            name: "read_blob",
            description: "Read a blob's text from a character offset (default 0), up to 20000 characters.",
            schema: json!({"type": "object", "properties": {
                "id": {"type": "integer"},
                "offset": {"type": "integer"},
                "length": {"type": "integer"}
            }, "required": ["id"]}),
        },
        ToolDef {
            name: "bulk_load",
            description: "Load every record of a CSV, TSV, JSON-array or JSON-lines blob into an existing table. \
                Each mapping entry fills `column` from the record field `source` (a CSV header or JSON key) \
                or with the constant `value`. Unmapped fields are ignored. Returns the row count.",
            schema: json!({"type": "object", "properties": {
                "blob_id": {"type": "integer"},
                "table": {"type": "string"},
                "columns": {"type": "array", "items": {"type": "object", "properties": {
                    "column": {"type": "string"},
                    "source": {"type": "string"},
                    "value": {}
                }, "required": ["column"]}}
            }, "required": ["blob_id", "table", "columns"]}),
        },
        ToolDef {
            name: "mark_blob",
            description: "Mark a blob as organized, or failed with a note explaining why.",
            schema: json!({"type": "object", "properties": {
                "id": {"type": "integer"},
                "status": {"type": "string", "enum": ["organized", "failed"]},
                "note": {"type": "string"}
            }, "required": ["id", "status"]}),
        },
        ToolDef {
            name: "update_catalog",
            description: "Describe what a table holds, optionally what its columns mean and which blobs fed it.",
            schema: json!({"type": "object", "properties": {
                "table": {"type": "string"},
                "description": {"type": "string"},
                "columns": {"type": "object", "additionalProperties": {"type": "string"}},
                "blob_ids": {"type": "array", "items": {"type": "integer"}}
            }, "required": ["table", "description"]}),
        },
        ToolDef {
            name: "save_note",
            description: "Remember a convention for future commands on this database.",
            schema: json!({"type": "object", "properties": {"note": {"type": "string"}}, "required": ["note"]}),
        },
        ToolDef {
            name: "list_operations",
            description: "Show recent commands, newest first: id, verb, request, summary, status and the SQL they ran.",
            schema: json!({"type": "object", "properties": {"limit": {"type": "integer"}}}),
        },
        ToolDef {
            name: "undo_operation",
            description: "Revert an earlier operation's changes. Data changes are reverted precisely and later \
                operations are kept. An operation that changed the schema is reverted by restoring a snapshot, \
                which also reverts later operations and requires cascade=true.",
            schema: json!({"type": "object", "properties": {
                "op_id": {"type": "integer"},
                "cascade": {"type": "boolean"}
            }, "required": ["op_id"]}),
        },
        ToolDef {
            name: "return_query",
            description: "Finish by answering with one read-only SQL statement. TUD runs it and shows the rows. \
                `message` is an optional one-line note shown with the result.",
            schema: json!({"type": "object", "properties": {
                "sql": {"type": "string"},
                "message": {"type": "string"}
            }, "required": ["sql"]}),
        },
        ToolDef {
            name: "propose_optimisations",
            description: "Finish an optimise command with your suggestions. Each index is one \
                CREATE INDEX statement on a user table; TUD tests each against the queries and \
                keeps only those that help. Tables are ideas shown to the person, never created \
                automatically.",
            schema: json!({"type": "object", "properties": {
                "indexes": {"type": "array", "items": {"type": "object", "properties": {
                    "sql": {"type": "string"},
                    "reason": {"type": "string"}
                }, "required": ["sql", "reason"]}},
                "tables": {"type": "array", "items": {"type": "object", "properties": {
                    "sql": {"type": "string"},
                    "reason": {"type": "string"}
                }, "required": ["sql", "reason"]}},
                "summary": {"type": "string"}
            }, "required": ["indexes"]}),
        },
        ToolDef {
            name: "return_plan",
            description: "Finish a prepare command with the plan for the endpoint. TUD checks it \
                without running it: every step must be one statement that prepares against the \
                schema and binds only the named parameters given. If it is rejected, fix it and \
                call this again.",
            schema: json!({"type": "object", "properties": {
                "steps": {"type": "array", "minItems": 1, "items": {"type": "object", "properties": {
                    "name": {"type": "string", "description": "A short word, e.g. row; the output refers to it as $row."},
                    "sql": {"type": "string", "description": "One statement with :named parameters."},
                    "expect": {"type": "string", "enum": ["one", "optional", "many", "none"]},
                    "columns": {"type": "object", "description": "How to present columns SQLite has no type for, e.g. {\"done\": \"boolean\", \"tags\": \"json\"}.",
                        "additionalProperties": {"type": "string", "enum": ["boolean", "json"]}},
                    "otherwise": {"type": "object", "description": "Only on a step with expect: one that tests a condition on the rows, after a step with expect: one and no otherwise that finds the row: what the call answers when this step finds no row, instead of 404. Nothing the call wrote is kept.",
                        "properties": {
                            "status": {"type": "integer", "enum": [409]},
                            "message": {"type": "string", "maxLength": 120, "description": "One plain sentence, the same for every call: no :name, $, braces or values in it."}
                        }, "required": ["status", "message"], "additionalProperties": false}
                }, "required": ["name", "sql", "expect"]}},
                "input": {"type": "object", "description": "A JSON Schema for each part of the request that is used.", "properties": {
                    "path": {"type": "object"},
                    "query": {"type": "object"},
                    "body": {"type": "object"}
                }},
                "output": {"type": "object", "properties": {
                    "status": {"type": "integer"},
                    "body": {"description": "The response body; the string $name stands for the result of step name."}
                }, "required": ["status", "body"]}
            }, "required": ["steps", "output"]}),
        },
        ToolDef {
            name: "refuse_plan",
            description: "Finish a prepare command without a plan. Any schema change it made is undone.",
            schema: json!({"type": "object", "properties": {
                "reason": {"type": "string", "enum": ["ambiguous", "duplicate", "unsupported"]},
                "message": {"type": "string", "description": "Why, and what would settle it, in a sentence or two."},
                "same_as": {"type": "string", "description": "The existing table that already holds what was asked for."}
            }, "required": ["reason", "message"]}),
        },
        ToolDef {
            name: "reply",
            description: "Finish by telling the person what happened, in one or two plain sentences.",
            schema: json!({"type": "object", "properties": {"message": {"type": "string"}}, "required": ["message"]}),
        },
    ]
}

/// Runs tool `name`. `only` limits an organize pass to those blobs; `params` are the names a
/// plan may bind.
pub fn call(
    op: &Op,
    mode: Mode,
    name: &str,
    input: &Json,
    only: Option<&[i64]>,
    rules: &plan::PlanRules,
) -> Result<Step> {
    if !definitions(mode).iter().any(|t| t.name == name) {
        bail!("tool {name} is not available for this command");
    }
    let store = op.store();
    let out = match name {
        "describe_schema" => schema_text(store)?,
        "sql_query" => {
            let max = input["max_rows"]
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or(QUERY_ROWS);
            let r = op
                .query(str_arg(input, "sql")?, Some(max))
                .map_err(read_only_hint)?;
            query_json(&r).to_string()
        }
        "sql_execute" => {
            let sql = str_arg(input, "sql")?;
            let r = match mode {
                Mode::Prepare => op.execute_schema(sql)?,
                _ => op.execute(sql)?,
            };
            format!(
                "ok, {} rows changed{}",
                r.rows_changed,
                if r.ddl { ", schema changed" } else { "" }
            )
        }
        "list_pending_blobs" => pending_text(store, only)?,
        "read_blob" => {
            let (_, content) = store.blob(int_arg(input, "id")?)?;
            let text = String::from_utf8_lossy(&content);
            let offset = input["offset"].as_u64().unwrap_or(0) as usize;
            let len =
                (input["length"].as_u64().unwrap_or(READ_CHUNK as u64) as usize).min(READ_CHUNK);
            let total = text.chars().count();
            let chunk: String = text.chars().skip(offset).take(len).collect();
            let end = (offset + len).min(total);
            format!("[characters {offset}..{end} of {total}]\n{chunk}")
        }
        "bulk_load" => bulk_load(op, input)?,
        "mark_blob" => {
            store.set_blob_status(
                int_arg(input, "id")?,
                str_arg(input, "status")?,
                input["note"].as_str(),
            )?;
            "ok".into()
        }
        "update_catalog" => {
            let table = str_arg(input, "table")?;
            if !store.user_tables()?.iter().any(|t| t == table) {
                bail!("no table named {table}");
            }
            let columns = input
                .get("columns")
                .filter(|v| !v.is_null())
                .map(|v| v.to_string());
            let blobs = input
                .get("blob_ids")
                .filter(|v| !v.is_null())
                .map(|v| v.to_string());
            store.upsert_catalog(
                table,
                str_arg(input, "description")?,
                columns.as_deref(),
                blobs.as_deref(),
            )?;
            "ok".into()
        }
        "save_note" => {
            store.add_note(str_arg(input, "note")?)?;
            "ok".into()
        }
        "list_operations" => {
            let limit = input["limit"].as_u64().unwrap_or(10) as usize;
            let ops: Vec<Json> = store
                .list_ops(limit + 1)?
                .into_iter()
                .filter(|o| o.id != op.id)
                .take(limit)
                .map(|o| {
                    json!({
                        "id": o.id, "ts": o.ts, "verb": o.verb, "request": o.input,
                        "summary": o.summary, "status": o.status, "rows_changed": o.rows_changed,
                        "schema_changed": o.had_ddl, "sql": o.statements,
                    })
                })
                .collect();
            Json::Array(ops).to_string()
        }
        "undo_operation" => op.undo(
            int_arg(input, "op_id")?,
            input["cascade"].as_bool().unwrap_or(false),
        )?,
        "return_query" => {
            let sql = str_arg(input, "sql")?
                .trim()
                .trim_end_matches(';')
                .to_string();
            // Validate now so the model can fix a broken query instead of the user seeing an error.
            op.query(&sql, Some(0)).map_err(read_only_hint)?;
            let message = input["message"]
                .as_str()
                .filter(|m| !m.is_empty())
                .map(String::from);
            return Ok(Step::Done(Outcome::Query { sql, message }));
        }
        "return_plan" => {
            let checked = plan::check_plan(store, input, rules, &op.created_tables()?)?;
            plan::optional_filters(rules, input)?;
            return Ok(Step::Done(Outcome::Plan(checked)));
        }
        "refuse_plan" => {
            return Ok(Step::Done(Outcome::Refusal(plan::check_refusal(
                store, input,
            )?)));
        }
        "propose_optimisations" => {
            if !input["indexes"].is_array() {
                bail!("`indexes` must be an array (it may be empty)");
            }
            return Ok(Step::Done(Outcome::Proposals(input.clone())));
        }
        "reply" => {
            return Ok(Step::Done(Outcome::Reply(
                str_arg(input, "message")?.to_string(),
            )));
        }
        _ => bail!("unknown tool {name}"),
    };
    Ok(Step::Continue(out))
}

fn read_only_hint(e: anyhow::Error) -> anyhow::Error {
    if e.to_string().contains("read-only") {
        anyhow!("{e}: only SELECT (or WITH ... SELECT) is allowed here")
    } else {
        e
    }
}

fn str_arg<'a>(input: &'a Json, key: &str) -> Result<&'a str> {
    input[key]
        .as_str()
        .ok_or_else(|| anyhow!("missing string argument `{key}`"))
}

fn int_arg(input: &Json, key: &str) -> Result<i64> {
    input[key]
        .as_i64()
        .or_else(|| input[key].as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| anyhow!("missing integer argument `{key}`"))
}

fn query_json(r: &crate::store::QueryResult) -> Json {
    json!({
        "columns": r.columns,
        "rows": r.rows.iter().map(|row| row.iter().map(value_to_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
        "truncated": r.truncated,
    })
}

pub fn schema_text(store: &Store) -> Result<String> {
    let tables = store.describe()?;
    if tables.is_empty() && !store.has_users_view()? {
        return Ok("(no tables yet)\n".into());
    }
    let mut out = String::new();
    for t in tables {
        out.push_str(&format!("{} ({} rows)", t.name, t.rows));
        if let Some(d) = &t.description {
            out.push_str(&format!(" - {d}"));
        }
        out.push('\n');
        let cols: Vec<String> = t
            .columns
            .iter()
            .map(|c| {
                let mut s = format!("{} {}", c.name, c.decl_type);
                if c.pk {
                    s.push_str(" PK");
                }
                if c.not_null && !c.pk {
                    s.push_str(" NOT NULL");
                }
                s
            })
            .collect();
        out.push_str(&format!("  {}\n", cols.join(", ")));
    }
    if let Some(v) = store.users_view()? {
        let cols: Vec<&str> = v.columns.iter().map(|c| c.name.as_str()).collect();
        out.push_str(&format!(
            "{} (view, {} rows) - the app's users, kept by the backend: read-only; join it, \
             never write to it or make a table of that name\n  {}\n",
            v.name,
            v.rows,
            cols.join(", ")
        ));
    }
    Ok(out)
}

/// The pending blobs (or those of them in `only`), each with a preview of its start.
pub fn pending_text(store: &Store, only: Option<&[i64]>) -> Result<String> {
    let blobs: Vec<_> = store
        .pending_blobs()?
        .into_iter()
        .filter(|b| only.is_none_or(|ids| ids.contains(&b.id)))
        .collect();
    if blobs.is_empty() {
        return Ok("(none)\n".into());
    }
    let mut out = String::new();
    for b in blobs {
        let (_, head) = store.blob_head(b.id, HEAD_BYTES)?;
        out.push_str(&format!(
            "#{} source={:?} type={} size={} bytes{} added={}\n",
            b.id,
            b.source,
            b.mime,
            b.size,
            approx_rows(&b.mime, &head, b.size),
            b.created_at
        ));
        // NUL bytes mean binary. Other bad bytes are usually a Latin-1 export (or a character
        // cut at the end of the head), which bulk_load reads fine.
        if head.contains(&0) {
            out.push_str("(binary content; it can't be organized, mark it failed)");
        } else {
            let text = String::from_utf8_lossy(&head);
            let preview: String = text.chars().take(PREVIEW_CHARS).collect();
            out.push_str(&preview);
            if preview.len() < b.size {
                out.push_str("\n[... more; bulk_load reads all of it]");
            }
        }
        out.push_str("\n\n");
    }
    Ok(out)
}

/// For a big delimited file, a rough row count from the line lengths in its head.
fn approx_rows(mime: &str, head: &[u8], size: usize) -> String {
    if !matches!(mime, "text/csv" | "text/tab-separated-values") || head.len() >= size {
        return String::new();
    }
    let lines = head.iter().filter(|&&c| c == b'\n').count();
    if lines < 2 {
        return String::new();
    }
    format!(" (about {} rows)", size / (head.len() / lines))
}

/// One record of a structured blob: field name -> value.
type Record = Vec<(String, Value)>;

/// Where a loaded column's values come from.
enum Src {
    Field(String),
    Const(Value),
}

pub fn bulk_load(op: &Op, input: &Json) -> Result<String> {
    let blob_id = int_arg(input, "blob_id")?;
    let table = str_arg(input, "table")?;
    let mapping = input["columns"]
        .as_array()
        .ok_or_else(|| anyhow!("`columns` must be an array"))?;
    if mapping.is_empty() {
        bail!("`columns` is empty");
    }
    let columns: Vec<String> = mapping
        .iter()
        .map(|m| str_arg(m, "column").map(String::from))
        .collect::<Result<_>>()?;
    let srcs: Vec<Src> = mapping
        .iter()
        .map(|m| match m["source"].as_str() {
            Some(f) => Src::Field(f.to_string()),
            None => Src::Const(json_to_value(&m["value"])),
        })
        .collect();
    let (info, content) = op.store().blob(blob_id)?;
    let mut progress = Progress::new(
        format!("loading {} into {table}", info.source),
        content.len() as u64,
    );
    let n = match delimiter(&info.mime, &info.source) {
        // Delimited files stream straight into the table, however big they are.
        Some(d) => {
            let mut rdr = csv_reader(d, &content);
            let headers = csv_headers(&mut rdr)?;
            let idx: Vec<Option<usize>> = srcs
                .iter()
                .map(|s| match s {
                    Src::Field(f) => match headers.iter().position(|h| h == f) {
                        Some(i) => Ok(Some(i)),
                        None => bail!("blob #{blob_id} has no field {f:?}; fields are {headers:?}"),
                    },
                    Src::Const(_) => Ok(None),
                })
                .collect::<Result<_>>()?;
            let at = std::cell::Cell::new(0u64);
            let rows = rdr.into_byte_records().map(|rec| {
                let rec = rec.context("reading CSV")?;
                if let Some(p) = rec.position() {
                    at.set(p.byte());
                }
                Ok(idx
                    .iter()
                    .zip(&srcs)
                    .map(|(i, s)| match (i, s) {
                        (Some(i), _) => field_value(rec.get(*i)),
                        (None, Src::Const(v)) => v.clone(),
                        (None, Src::Field(_)) => unreachable!(),
                    })
                    .collect())
            });
            op.bulk_insert_rows(table, &columns, rows, |n| progress.tick(n, at.get()))?
        }
        None => {
            let records = parse_records(&info.mime, &info.source, &content)?;
            let fields: Vec<&String> = records
                .first()
                .map(|r| r.iter().map(|(k, _)| k).collect())
                .unwrap_or_default();
            for s in &srcs {
                if let Src::Field(f) = s
                    && !records.is_empty()
                    && !fields.contains(&f)
                {
                    bail!("blob #{blob_id} has no field {f:?}; fields are {fields:?}");
                }
            }
            let rows = records.iter().map(|rec| {
                Ok(srcs
                    .iter()
                    .map(|s| match s {
                        Src::Field(f) => rec
                            .iter()
                            .find(|(k, _)| k == f)
                            .map(|(_, v)| v.clone())
                            .unwrap_or(Value::Null),
                        Src::Const(v) => v.clone(),
                    })
                    .collect())
            });
            op.bulk_insert_rows(table, &columns, rows, |n| progress.tick(n, 0))?
        }
    };
    progress.done();
    Ok(format!("loaded {n} rows into {table}"))
}

fn delimiter(mime: &str, source: &str) -> Option<u8> {
    let lower = source.to_lowercase();
    if mime == "text/tab-separated-values" || lower.ends_with(".tsv") {
        Some(b'\t')
    } else if mime == "text/csv" || lower.ends_with(".csv") {
        Some(b',')
    } else {
        None
    }
}

fn csv_reader(delimiter: u8, content: &[u8]) -> csv::Reader<&[u8]> {
    csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .from_reader(content)
}

fn csv_headers(rdr: &mut csv::Reader<&[u8]>) -> Result<Vec<String>> {
    Ok(rdr
        .byte_headers()?
        .iter()
        .map(|h| {
            String::from_utf8_lossy(h)
                .trim_start_matches('\u{feff}')
                .trim()
                .to_string()
        })
        .collect())
}

/// A CSV field as a value. Text is fine: SQLite column affinity converts numeric strings.
/// Bytes that aren't UTF-8 (old exports are often Latin-1) are replaced rather than refused.
fn field_value(field: Option<&[u8]>) -> Value {
    let v = String::from_utf8_lossy(field.unwrap_or_default());
    let v = v.trim();
    if v.is_empty() {
        Value::Null
    } else {
        Value::Text(v.to_string())
    }
}

fn parse_records(mime: &str, source: &str, content: &[u8]) -> Result<Vec<Record>> {
    if let Some(d) = delimiter(mime, source) {
        let mut rdr = csv_reader(d, content);
        let headers = csv_headers(&mut rdr)?;
        let mut out = Vec::new();
        for rec in rdr.byte_records() {
            let rec = rec.context("reading CSV")?;
            out.push(
                headers
                    .iter()
                    .enumerate()
                    .map(|(i, h)| (h.clone(), field_value(rec.get(i))))
                    .collect(),
            );
        }
        return Ok(out);
    }
    let text = std::str::from_utf8(content).context("blob is not UTF-8 text")?;
    let items: Vec<Json> = match serde_json::from_str::<Json>(text) {
        Ok(Json::Array(a)) => a,
        Ok(Json::Object(o)) => match o.values().find(|v| v.is_array()) {
            Some(Json::Array(a)) if o.len() == 1 => a.clone(),
            _ => vec![Json::Object(o)],
        },
        Ok(_) => bail!("JSON blob is not an array of objects"),
        Err(_) => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| anyhow!("bulk_load supports CSV, TSV, JSON arrays and JSON lines; use read_blob and sql_execute for other blobs"))?,
    };
    items
        .into_iter()
        .map(|item| match item {
            Json::Object(o) => Ok(o.into_iter().map(|(k, v)| (k, json_to_value(&v))).collect()),
            other => bail!("expected JSON objects, found {other}"),
        })
        .collect()
}

fn json_to_value(v: &Json) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Integer(*b as i64),
        Json::Number(n) => n
            .as_i64()
            .map(Value::Integer)
            .or_else(|| n.as_f64().map(Value::Real))
            .unwrap_or(Value::Null),
        Json::String(s) => Value::Text(s.clone()),
        other => Value::Text(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csv_json_and_jsonl() {
        let csv = parse_records("text/csv", "x.csv", b"a,b\n1,\n2,y\n").unwrap();
        assert_eq!(csv.len(), 2);
        assert_eq!(csv[0][1], ("b".into(), Value::Null));
        let js = parse_records(
            "application/json",
            "x.json",
            br#"{"items":[{"a":1,"b":true}]}"#,
        )
        .unwrap();
        assert_eq!(js[0][0], ("a".into(), Value::Integer(1)));
        let jl = parse_records(
            "application/x-ndjson",
            "x.jsonl",
            b"{\"a\":1}\n{\"a\":2.5}\n",
        )
        .unwrap();
        assert_eq!(jl[1][0].1, Value::Real(2.5));
        assert!(parse_records("text/plain", "x.txt", b"hello there").is_err());
    }

    #[test]
    fn bulk_load_streams_a_big_tsv_with_odd_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.sqlite"), dir.path().join("snap")).unwrap();
        // A BOM, then 50k rows; one name in Latin-1 (0xE9 is é there).
        let mut tsv = b"\xef\xbb\xbfcity\tpeople\n".to_vec();
        tsv.extend_from_slice(b"Jos\xe9\t1\n");
        for i in 1..50_000 {
            tsv.extend_from_slice(format!("town{i}\t{i}\n").as_bytes());
        }
        let small = s
            .insert_blob("a.csv", "a.csv", "text/csv", b"x\n1\n")
            .unwrap();
        let big = s
            .insert_blob("big.tsv", "big.tsv", "text/tab-separated-values", &tsv)
            .unwrap();

        // Previews read only the head, can be limited to some blobs, and estimate rows.
        let text = pending_text(&s, Some(&[big])).unwrap();
        assert!(
            !text.contains("a.csv") && text.contains("big.tsv"),
            "{text}"
        );
        assert!(
            text.contains("about ") && text.contains("[... more"),
            "{text}"
        );

        let op = s.begin_op("organize", "", true).unwrap();
        op.execute(
            "CREATE TABLE towns (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, people INTEGER, src TEXT)",
        )
        .unwrap();
        let input = json!({"blob_id": big, "table": "towns", "columns": [
            {"column": "name", "source": "city"},
            {"column": "people", "source": "people"},
            {"column": "src", "value": "census"}]});
        assert_eq!(
            bulk_load(&op, &input).unwrap(),
            "loaded 50000 rows into towns"
        );
        let bad = json!({"blob_id": big, "table": "towns", "columns": [{"column": "name", "source": "nope"}]});
        assert!(
            bulk_load(&op, &bad)
                .unwrap_err()
                .to_string()
                .contains("city")
        );
        op.commit("ok").unwrap();

        let r = s
            .query("SELECT name, people, src, (SELECT sum(people) FROM towns) FROM towns ORDER BY id LIMIT 1", None)
            .unwrap();
        assert_eq!(r.rows[0][0], Value::Text("Jos\u{fffd}".into()));
        assert_eq!(r.rows[0][1], Value::Integer(1), "affinity made it a number");
        assert_eq!(r.rows[0][2], Value::Text("census".into()));
        assert_eq!(r.rows[0][3], Value::Integer((1..50_000).sum::<i64>() + 1));
        let _ = small;
    }
}
