//! Tool definitions offered to the model and their implementations.

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::types::Value;
use serde_json::{Value as Json, json};

use super::{Mode, Outcome};
use crate::llm::ToolDef;
use crate::store::{Op, Store, value_to_json};

const QUERY_ROWS: usize = 50;
const READ_CHUNK: usize = 20_000;
const PREVIEW_CHARS: usize = 1_500;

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
            Mode::Select => READ_ONLY.contains(&t.name),
            Mode::Organize => t.name != "return_query",
            _ => true,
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
            name: "reply",
            description: "Finish by telling the person what happened, in one or two plain sentences.",
            schema: json!({"type": "object", "properties": {"message": {"type": "string"}}, "required": ["message"]}),
        },
    ]
}

pub fn call(op: &Op, mode: Mode, name: &str, input: &Json) -> Result<Step> {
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
            let r = op.execute(str_arg(input, "sql")?)?;
            format!(
                "ok, {} rows changed{}",
                r.rows_changed,
                if r.ddl { ", schema changed" } else { "" }
            )
        }
        "list_pending_blobs" => pending_text(store)?,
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
    if tables.is_empty() {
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
    Ok(out)
}

pub fn pending_text(store: &Store) -> Result<String> {
    let blobs = store.pending_blobs()?;
    if blobs.is_empty() {
        return Ok("(none)\n".into());
    }
    let mut out = String::new();
    for b in blobs {
        let (_, content) = store.blob(b.id)?;
        out.push_str(&format!(
            "#{} source={:?} type={} size={} bytes added={}\n",
            b.id, b.source, b.mime, b.size, b.created_at
        ));
        match std::str::from_utf8(&content) {
            Ok(text) => {
                let preview: String = text.chars().take(PREVIEW_CHARS).collect();
                out.push_str(&preview);
                if text.chars().count() > PREVIEW_CHARS {
                    out.push_str("\n[... more, use read_blob]");
                }
            }
            Err(_) => out.push_str("(binary content; it can't be organized, mark it failed)"),
        }
        out.push_str("\n\n");
    }
    Ok(out)
}

/// One record of a structured blob: field name -> value.
type Record = Vec<(String, Value)>;

fn bulk_load(op: &Op, input: &Json) -> Result<String> {
    let blob_id = int_arg(input, "blob_id")?;
    let table = str_arg(input, "table")?;
    let mapping = input["columns"]
        .as_array()
        .ok_or_else(|| anyhow!("`columns` must be an array"))?;
    if mapping.is_empty() {
        bail!("`columns` is empty");
    }
    let (info, content) = op.store().blob(blob_id)?;
    let records = parse_records(&info.mime, &info.source, &content)?;
    let columns: Vec<String> = mapping
        .iter()
        .map(|m| str_arg(m, "column").map(String::from))
        .collect::<Result<_>>()?;
    let fields: Vec<String> = records
        .first()
        .map(|r| r.iter().map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    for m in mapping {
        if let Some(src) = m["source"].as_str()
            && !records.is_empty()
            && !fields.iter().any(|f| f == src)
        {
            bail!("blob #{blob_id} has no field {src:?}; fields are {fields:?}");
        }
    }
    let rows: Vec<Vec<Value>> = records
        .iter()
        .map(|rec| {
            mapping
                .iter()
                .map(|m| match m["source"].as_str() {
                    Some(src) => rec
                        .iter()
                        .find(|(k, _)| k == src)
                        .map(|(_, v)| v.clone())
                        .unwrap_or(Value::Null),
                    None => json_to_value(&m["value"]),
                })
                .collect()
        })
        .collect();
    let n = op.bulk_insert(table, &columns, &rows)?;
    Ok(format!("loaded {n} rows into {table}"))
}

fn parse_records(mime: &str, source: &str, content: &[u8]) -> Result<Vec<Record>> {
    let lower = source.to_lowercase();
    let delimiter = if mime == "text/tab-separated-values" || lower.ends_with(".tsv") {
        Some(b'\t')
    } else if mime == "text/csv" || lower.ends_with(".csv") {
        Some(b',')
    } else {
        None
    };
    if let Some(delimiter) = delimiter {
        let mut rdr = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .flexible(true)
            .from_reader(content);
        let headers: Vec<String> = rdr
            .headers()?
            .iter()
            .map(|h| h.trim().to_string())
            .collect();
        let mut out = Vec::new();
        for rec in rdr.records() {
            let rec = rec.context("reading CSV")?;
            out.push(
                headers
                    .iter()
                    .enumerate()
                    .map(|(i, h)| {
                        // Text is fine: SQLite column affinity converts numeric strings.
                        let v = rec.get(i).map(str::trim).unwrap_or("");
                        (
                            h.clone(),
                            if v.is_empty() {
                                Value::Null
                            } else {
                                Value::Text(v.to_string())
                            },
                        )
                    })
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
}
