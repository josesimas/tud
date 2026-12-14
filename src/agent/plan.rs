//! Checking what `prepare` ends with: a plan (SQL steps with named parameters, to be run later
//! by someone else) or a refusal. Nothing here runs a step.

use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value as Json, json};

use crate::store::Store;

const EXPECT: &[&str] = &["one", "optional", "many", "none"];
const REASONS: &[&str] = &["ambiguous", "duplicate", "unsupported"];
const INPUT_PARTS: &[&str] = &["path", "query", "body"];

/// Whether `s` can be a parameter or step name: a letter or `_`, then letters, digits and `_`.
pub fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Checks a plan against the schema as it is now and gives it back in the shape `prepare`
/// returns: `steps`, `input`, `output`, and `tables` as SQLite reports them. `params` are the
/// only names a step may bind. A checked plan can be checked again.
pub fn check_plan(store: &Store, plan: &Json, params: &[String]) -> Result<Json> {
    let steps = plan["steps"]
        .as_array()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("`steps` must be an array with at least one step"))?;
    let allowed = || match params {
        [] => "none are available".to_string(),
        _ => format!(
            "available: {}",
            params
                .iter()
                .map(|p| format!(":{p}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let mut names: Vec<&str> = Vec::new();
    let (mut reads, mut writes) = (BTreeSet::new(), BTreeSet::new());
    let mut checked = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let name = step["name"]
            .as_str()
            .filter(|n| is_name(n))
            .ok_or_else(|| {
                anyhow!(
                    "step {}: `name` must be a word of letters, digits and _",
                    i + 1
                )
            })?;
        if names.contains(&name) {
            bail!("two steps are named {name}");
        }
        names.push(name);
        let sql = step["sql"]
            .as_str()
            .map(|s| s.trim().trim_end_matches(';').trim_end())
            .ok_or_else(|| anyhow!("step {name}: `sql` is missing"))?;
        let expect = step["expect"]
            .as_str()
            .filter(|e| EXPECT.contains(e))
            .ok_or_else(|| {
                anyhow!("step {name}: `expect` must be one of one, optional, many, none")
            })?;
        let info = store
            .check_step(sql)
            .with_context(|| format!("step {name}"))?;
        for p in &info.params {
            match p.strip_prefix(':') {
                Some(n) if params.iter().any(|a| a == n) => {}
                Some(_) => bail!(
                    "step {name} binds {p}, which this endpoint doesn't have ({})",
                    allowed()
                ),
                None => bail!(
                    "step {name} uses the parameter {p}; only named parameters written :name \
                     are allowed ({})",
                    allowed()
                ),
            }
        }
        if expect != "none" && info.columns == 0 {
            bail!(
                "step {name} expects `{expect}` but its statement returns no rows; add RETURNING, \
                 or set `expect` to none"
            );
        }
        reads.extend(info.reads);
        writes.extend(info.writes);
        checked.push(json!({ "name": name, "sql": sql, "expect": expect }));
    }

    let mut input = Map::new();
    match &plan["input"] {
        Json::Null => {}
        Json::Object(parts) => {
            for (part, schema) in parts {
                if !INPUT_PARTS.contains(&part.as_str()) {
                    bail!("`input` has path, query and body only, not {part}");
                }
                if schema.is_null() {
                    continue;
                }
                if !schema.is_object() {
                    bail!("`input.{part}` must be a JSON Schema object");
                }
                // Who is calling comes from the server, never from the request.
                if let Some(p) = schema["properties"]
                    .as_object()
                    .and_then(|props| props.keys().find(|k| k.starts_with("auth_")))
                {
                    bail!("`input.{part}` declares {p}; auth_ values never come from the client");
                }
                input.insert(part.clone(), schema.clone());
            }
        }
        _ => bail!("`input` must be an object"),
    }

    let status = plan["output"]["status"]
        .as_u64()
        .filter(|s| (100..600).contains(s))
        .ok_or_else(|| anyhow!("`output.status` must be an HTTP status code"))?;
    let body = plan["output"].get("body").cloned().unwrap_or(Json::Null);
    check_references(&body, &names)?;

    // A table that is written is listed once, under writes.
    let reads: Vec<&String> = reads.difference(&writes).collect();
    Ok(json!({
        "steps": checked,
        "input": input,
        "output": { "status": status, "body": body },
        "tables": { "reads": reads, "writes": writes },
    }))
}

/// In the output body a string starting with `$` stands for a step's result (`$row`,
/// `$row.id`): each must name a step.
fn check_references(body: &Json, steps: &[&str]) -> Result<()> {
    match body {
        Json::String(s) => {
            if let Some(rest) = s.strip_prefix('$') {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                if !steps.contains(&&rest[..end]) {
                    bail!(
                        "`output.body` refers to {s}, but the steps are {}",
                        steps.join(", ")
                    );
                }
            }
        }
        Json::Array(items) => {
            for item in items {
                check_references(item, steps)?;
            }
        }
        Json::Object(fields) => {
            for value in fields.values() {
                check_references(value, steps)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Checks a refusal and gives it back as `reason`, `message` and, if given, `same_as`.
pub fn check_refusal(store: &Store, input: &Json) -> Result<Json> {
    let reason = input["reason"]
        .as_str()
        .filter(|r| REASONS.contains(r))
        .ok_or_else(|| anyhow!("`reason` must be one of ambiguous, duplicate, unsupported"))?;
    let message = input["message"]
        .as_str()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| anyhow!("`message` must say why, in a sentence"))?;
    let mut out = json!({ "reason": reason, "message": message });
    if let Some(table) = input["same_as"].as_str().filter(|t| !t.is_empty()) {
        let users =
            table.eq_ignore_ascii_case(crate::store::USERS_VIEW) && store.has_users_view()?;
        if !users && !store.user_tables()?.iter().any(|t| t == table) {
            bail!("`same_as` must name an existing table, and there is none named {table}");
        }
        out["same_as"] = table.into();
    }
    Ok(out)
}
