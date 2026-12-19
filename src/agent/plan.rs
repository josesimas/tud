//! Checking what `prepare` ends with: a plan (SQL steps with named parameters, to be run later
//! by someone else) or a refusal. Nothing here runs a step.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value as Json, json};

use crate::store::Store;

const EXPECT: &[&str] = &["one", "optional", "many", "none"];
const REASONS: &[&str] = &["ambiguous", "duplicate", "unsupported"];
const INPUT_PARTS: &[&str] = &["path", "query", "body"];
/// The status a step's `otherwise` may choose, and the most characters of its message: as the
/// backend (TLB's `contract::OTHERWISE_STATUSES`, `OTHERWISE_MESSAGE_MOST`), which decides.
const OTHERWISE_STATUS: u64 = 409;
const OTHERWISE_MESSAGE_MOST: usize = 120;

/// Whether `s` can be a parameter or step name: a letter or `_`, then letters, digits and `_`.
pub fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What the brief holds a plan to, beyond the schema.
#[derive(Debug, Clone, Default)]
pub struct PlanRules {
    /// The only names a step may bind.
    pub params: Vec<String>,
    /// The route's method, in capitals, and its path template (`/todos/{id}`).
    pub method: String,
    pub path: String,
    /// The column that says whose a row is, when the entity's rows belong to callers.
    pub owner_column: Option<String>,
    /// The text values of the request's sample (its query and body), which must not be
    /// written into the SQL.
    pub samples: Vec<String>,
    /// The sample's `sort` when it is a name (`sort_name`): let through only as a `WHEN` of
    /// `CASE :sort`, and checked separately.
    pub sorts: Vec<String>,
    /// What the brief's trusted parts say in words (its rules and the intent hint), lower-cased.
    pub said: String,
    /// The brief's `rules`: trusted, and the same for every call of one app.
    pub app_rules: Option<String>,
    /// The brief's `standing`: the server's rules for every app.
    pub standing: Option<String>,
    /// The required query parameters a GET plan was already sent back for.
    pub nudged: RefCell<BTreeSet<String>>,
    /// The request the route was made for, which the plan's `input` must take as the backend
    /// will check it. None: the brief came without one.
    pub sample: Option<Sample>,
}

/// The parts of the request a route was made for, as the brief gives them.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub path: Option<Json>,
    pub query: Option<Json>,
    pub body: Option<Json>,
}

impl PlanRules {
    /// The parameters of the path template, in order: `id` for `/todos/{id}`.
    fn path_params(&self) -> Vec<String> {
        self.path
            .split('/')
            .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
            .map(String::from)
            .collect()
    }
}

/// The parameters of a GET's query string are filters, sorting and paging, which a caller may
/// leave out (`GET /todos` as well as `GET /todos?done=true`). The first plan that requires one
/// is sent back. The same requirement sent again stands, the model having said the route can't
/// answer without it, and so does one the brief's rules or intent ask for in words. Checked when
/// the model returns a plan, not again before the commit.
pub fn optional_filters(rules: &PlanRules, plan: &Json) -> Result<()> {
    if rules.method != "GET" {
        return Ok(());
    }
    let required: Vec<&str> = plan["input"]["query"]["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .filter(|n| !(rules.said.contains("required") && rules.said.contains(&n.to_lowercase())))
        .collect();
    if required.is_empty() || !rules.nudged.borrow_mut().insert(required.join(",")) {
        return Ok(());
    }
    let first = required[0];
    bail!(
        "`input.query.required` makes {} required, so a plain {} without them would be refused. \
         Query parameters of a GET are filters, sorting and paging, and a caller may leave them \
         out: take them out of `required` and write each filter so that it applies only when \
         given, such as (:{first} IS NULL OR column = :{first}). If this route truly can't answer \
         without them, send the same plan again",
        required.join(", "),
        rules.path
    )
}

/// The JSON Schema types.
const TYPES: &[&str] = &[
    "object", "array", "string", "integer", "number", "boolean", "null",
];

/// The keywords that assert something about a value that an input schema may use: the backend's
/// allowlist (TLB's `bound::ASSERTIONS`), which refuses to serve a schema with any other. The
/// same literal list in both repositories, pinned by a test on each side
/// (`the_input_schema_keywords_are_the_backends`): change both together.
pub const SCHEMA_ASSERTIONS: [&str; 21] = [
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "const",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
];

/// The keywords that only say something, anywhere (TLB's `bound::ANNOTATIONS`).
pub const SCHEMA_ANNOTATIONS: [&str; 5] = ["title", "description", "default", "examples", "$comment"];

/// The one draft the backend reads an input schema as; `$schema` may name it at the root only
/// (TLB's `bound::DRAFT`).
pub const SCHEMA_DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";

/// The backend's other limits on an input schema (TLB's `bound`): how deep it nests, the largest
/// `maxItems` beside `uniqueItems`, a pattern's length and compiled size, a property name's length.
const SCHEMA_DEPTH_MOST: usize = 16;
const UNIQUE_ITEMS_MOST: u64 = 32;
const PATTERN_BYTES_MOST: usize = 1024;
const REGEX_SIZE_MOST: usize = 256 << 10;
const REGEX_CACHE_MOST: usize = 256 << 10;
const NAME_LENGTH_MOST: usize = 64;
/// The most positions a pattern may have (TLB's `bound::POSITIONS_MOST`): its characters and
/// classes once counted repetitions are written out (`positions`).
const POSITIONS_MOST: u64 = 1024;
/// The longest an input schema may be, written as JSON (TLB's `bound::SCHEMA_BYTES_MOST`).
const SCHEMA_BYTES_MOST: usize = 64 << 10;

/// A pattern's positions, as the backend counts them (TLB's `bound::positions`, the same code):
/// its characters and classes with each counted repetition written out (`a{3}` is 3, `[ab]*` is 1,
/// `(ab|c){2,4}` is 12), read from jsonschema's translation of the pattern. None if it can't be
/// read.
fn positions(pattern: &str) -> Option<u64> {
    use regex_syntax::hir::{Hir, HirKind};
    fn count(h: &Hir) -> u64 {
        match h.kind() {
            HirKind::Empty => 0,
            HirKind::Literal(l) => l.0.len() as u64,
            HirKind::Class(_) | HirKind::Look(_) => 1,
            HirKind::Repetition(r) => {
                let copies = r.max.map_or(u64::from(r.min) + 1, u64::from).max(1);
                count(&r.sub).saturating_mul(copies)
            }
            HirKind::Capture(c) => count(&c.sub),
            HirKind::Concat(subs) | HirKind::Alternation(subs) => {
                subs.iter().map(count).fold(0, u64::saturating_add)
            }
        }
    }
    let translated = jsonschema_regex::to_rust_regex(pattern).ok()?;
    let hir = regex_syntax::ParserBuilder::new().nest_limit(250).build().parse(&translated).ok()?;
    Some(count(&hir))
}

/// Whether a pattern has a word boundary (`\b`, `\B`), which the backend's matcher can't run (a
/// lazy DFA can't read a Unicode one past ASCII): TLB's `bound` refuses it.
fn word_boundary(pattern: &str) -> bool {
    use regex_syntax::hir::{Hir, HirKind, Look};
    fn any(h: &Hir) -> bool {
        match h.kind() {
            HirKind::Look(l) => matches!(
                l,
                Look::WordAscii
                    | Look::WordAsciiNegate
                    | Look::WordUnicode
                    | Look::WordUnicodeNegate
                    | Look::WordStartAscii
                    | Look::WordEndAscii
                    | Look::WordStartUnicode
                    | Look::WordEndUnicode
                    | Look::WordStartHalfAscii
                    | Look::WordEndHalfAscii
                    | Look::WordStartHalfUnicode
                    | Look::WordEndHalfUnicode
            ),
            HirKind::Repetition(r) => any(&r.sub),
            HirKind::Capture(c) => any(&c.sub),
            HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().any(any),
            _ => false,
        }
    }
    jsonschema_regex::to_rust_regex(pattern)
        .ok()
        .and_then(|t| regex_syntax::ParserBuilder::new().nest_limit(250).build().parse(&t).ok())
        .is_some_and(|hir| any(&hir))
}

/// What to write instead of a keyword the backend doesn't take (TLB's `bound::instead`).
fn instead(keyword: &str) -> &'static str {
    match keyword {
        "$ref" | "$defs" | "definitions" | "$id" | "id" | "$anchor" | "$dynamicRef"
        | "$dynamicAnchor" | "$recursiveRef" | "$recursiveAnchor" | "$vocabulary" => {
            "write each schema in place, where it applies, with no references"
        }
        "anyOf" | "oneOf" => {
            "for a value that may be null, list the types (\"type\": [\"string\", \"null\"]); \
             for one of several values, use enum"
        }
        "allOf" => "write the keywords together in one schema",
        "not" => "say what is allowed instead, with enum, minimum, maximum or pattern",
        "nullable" => "list the types instead: \"type\": [\"string\", \"null\"]",
        "if" | "then" | "else" | "dependentRequired" | "dependentSchemas" | "dependencies" => {
            "say only each field's own shape here; a rule across fields belongs in the statements"
        }
        "patternProperties" | "propertyNames" | "unevaluatedProperties" => {
            "name each property under properties, with additionalProperties: false"
        }
        "prefixItems" | "contains" | "unevaluatedItems" | "additionalItems" => {
            "give items one schema, which every item of the list has"
        }
        "contentEncoding" | "contentMediaType" | "contentSchema" => {
            "say it with type: string and maxLength"
        }
        "$schema" => "leave $schema out: every input schema is read as draft 2020-12",
        _ => {
            "use only type, properties, required, additionalProperties, items, enum, const, \
             minimum, maximum, exclusiveMinimum, exclusiveMaximum, multipleOf, minLength, \
             maxLength, pattern, format, minItems, maxItems, uniqueItems, minProperties, \
             maxProperties, and title, description, default, examples, $comment"
        }
    }
}

/// Holds an input schema to the backend's allowlist (TLB's `bound`): only its keywords, nested
/// at most `SCHEMA_DEPTH_MOST` deep, property names below the part's own plain and every name at
/// most `NAME_LENGTH_MOST` long (the part's own names are checked as parameters, after), a
/// pattern at most `PATTERN_BYTES_MOST` long, `uniqueItems` only beside a small `maxItems`. The
/// shape of each keyword's value is jsonschema's to judge (`check_schema`). `at` is the path of
/// keywords and names to `schema` (empty at the part's own).
fn allowlisted(part: &str, schema: &Json, at: &str, depth: usize) -> Result<()> {
    let place = if at.is_empty() { "the schema itself".to_string() } else { at.to_string() };
    let join = |key: &str| if at.is_empty() { key.to_string() } else { format!("{at}.{key}") };
    let Json::Object(map) = schema else { return Ok(()) };
    if depth > SCHEMA_DEPTH_MOST {
        bail!("`input.{part}` nests schemas more than {SCHEMA_DEPTH_MOST} deep (at {place})");
    }
    for (key, value) in map {
        let k = key.as_str();
        match k {
            "$schema" if depth == 1 && value.as_str() == Some(SCHEMA_DRAFT) => {}
            _ if SCHEMA_ANNOTATIONS.contains(&k) => {}
            _ if !SCHEMA_ASSERTIONS.contains(&k) => bail!(
                "`input.{part}` uses {k} (at {place}), which the backend doesn't take: {}",
                instead(k)
            ),
            "properties" => {
                for (name, sub) in value.as_object().into_iter().flatten() {
                    let plain = depth == 1 || is_name(name);
                    if !plain || name.len() > NAME_LENGTH_MOST {
                        bail!(
                            "`input.{part}` has a property name (at {place}) that isn't a plain name: name it with letters, digits and _, not starting with a digit, at most {NAME_LENGTH_MOST} characters"
                        );
                    }
                    allowlisted(part, sub, &join(&format!("properties.{name}")), depth + 1)?;
                }
            }
            "additionalProperties" | "items" => allowlisted(part, value, &join(k), depth + 1)?,
            "uniqueItems" if value == &Json::Bool(true) => {
                let most = map.get("maxItems").and_then(Json::as_u64);
                if !most.is_some_and(|m| m <= UNIQUE_ITEMS_MOST) {
                    bail!(
                        "`input.{part}` has uniqueItems (at {place}) without a maxItems of at most {UNIQUE_ITEMS_MOST} beside it: give the list that maxItems, or leave uniqueItems out"
                    );
                }
            }
            "pattern" if value.as_str().is_some_and(|p| p.len() > PATTERN_BYTES_MOST) => bail!(
                "`input.{part}` has a pattern (at {place}) longer than {PATTERN_BYTES_MOST} bytes"
            ),
            // The backend's matcher refuses these too (TLB's `bound::classify`): said here first.
            "pattern" if value.as_str().is_some_and(word_boundary) => bail!(
                "`input.{part}` has a pattern (at {place}) with a word boundary (\\b or \\B), \
                 which the backend can't check at a bounded cost: write it with character classes \
                 instead, such as ^[A-Za-z0-9 ]+$, or say it with maxLength or enum"
            ),
            "pattern"
                if value
                    .as_str()
                    .and_then(positions)
                    .is_some_and(|n| n > POSITIONS_MOST) =>
            {
                bail!(
                    "`input.{part}` has a pattern (at {place}) too large once its counts are \
                     written out (more than {POSITIONS_MOST} characters and classes): use smaller \
                     counts ({{n}}), or say it with maxLength"
                )
            }
            _ => {}
        }
    }
    Ok(())
}

/// Checks a plan against the schema as it is now and against the brief, and gives it back in
/// the shape `prepare` returns: `steps`, `input`, `output`, and `tables` as SQLite reports them.
/// `created` are the tables the compilation made. These are the checks of the backend's that
/// need no rows and no policy beyond the brief, so a plan that would fail them there is sent
/// back to the model now. A checked plan can be checked again.
pub fn check_plan(
    store: &Store,
    plan: &Json,
    rules: &PlanRules,
    created: &[String],
) -> Result<Json> {
    let params = &rules.params;
    let steps = plan["steps"]
        .as_array()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("`steps` must be an array with at least one step"))?;
    let allowed = || match params.as_slice() {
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
    let path_params = rules.path_params();
    let mut names: Vec<&str> = Vec::new();
    let (mut reads, mut writes) = (BTreeSet::new(), BTreeSet::new());
    let mut checked = Vec::new();
    // What the output may refer to: each step's expectation and columns.
    let mut given: Vec<(&str, &str, Vec<String>)> = Vec::new();
    let mut binds_caller = false;
    // The request's names each step binds, so `input` can be held to them.
    let mut bound: Vec<(&str, String)> = Vec::new();
    // Whether a step with expect: one and no otherwise came before: one with otherwise needs it.
    let mut finds_the_row = false;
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
        binds_caller |= info.params.iter().any(|p| p == ":auth_user");
        for p in info.params.iter().filter_map(|p| p.strip_prefix(':')) {
            if !p.starts_with("auth_") {
                bound.push((name, p.to_string()));
            }
        }
        if expect != "none" && info.columns == 0 {
            bail!(
                "step {name} expects `{expect}` but its statement returns no rows; add RETURNING, \
                 or set `expect` to none"
            );
        }
        if rules.method == "GET" && !info.read_only {
            bail!(
                "step {name} changes data, and a GET plan may only read: write a SELECT, or \
                 refuse the route if it can't be served by reading"
            );
        }
        if let Err(at) = super::caller::caller_uses_sql(sql) {
            bail!(
                "step {name} uses the caller in an expression of its own ({at}); a plan may only \
                 compare the caller with a column (owner_id = :auth_user), test it against a \
                 subquery (:auth_user IN (SELECT ...)) or store it as a value (VALUES, SET col = \
                 :auth_user, a selected column). Never compare it with a literal, test it for \
                 NULL, or put it in CAST, typeof, coalesce, arithmetic, LIKE or CASE: who may do \
                 more is the backend's policy to say"
            );
        }
        if super::caller::addresses_one_row(sql, &path_params)
            && !(super::caller::returns_rows(sql) && expect == "one")
        {
            bail!(
                "step {name} changes or removes one row named by its id: end it with RETURNING \
                 (at least id) and set expect: one, so that a row that isn't there, or isn't the \
                 caller's, is answered 404"
            );
        }
        for value in rules.samples.iter().filter(|v| v.chars().count() >= 3) {
            let literal = format!("'{}'", value.replace('\'', "''"));
            if sql.contains(&literal) {
                bail!(
                    "step {name} has the request's value {literal} written into its SQL: bind \
                     it as a parameter (:name) instead, since every later caller would get it"
                );
            }
        }
        for value in rules.sorts.iter().filter(|v| v.chars().count() >= 3) {
            if super::caller::literal_outside_sort_case(sql, value) {
                bail!(
                    "step {name} has the request's value '{value}' written into its SQL other \
                     than as a WHEN of CASE :sort: order with CASE :sort WHEN '{value}' THEN \
                     <column> END, and write the value nowhere else"
                );
            }
        }
        let mut out = json!({ "name": name, "sql": sql, "expect": expect });
        match &step["columns"] {
            Json::Null => {}
            Json::Object(columns) => {
                for (column, as_type) in columns {
                    if !info.names.contains(column) {
                        bail!(
                            "step {name}: `columns` names {column}, which its statement doesn't \
                             return (it returns {})",
                            info.names.join(", ")
                        );
                    }
                    if !matches!(as_type.as_str(), Some("boolean") | Some("json")) {
                        bail!("step {name}: `columns.{column}` is boolean or json");
                    }
                }
                out["columns"] = step["columns"].clone();
            }
            _ => bail!("step {name}: `columns` is an object such as {{\"done\": \"boolean\"}}"),
        }
        match &step["otherwise"] {
            Json::Null => finds_the_row |= expect == "one",
            Json::Object(o) => {
                if expect != "one" {
                    bail!(
                        "step {name}: only a step with expect: one may have `otherwise` (it is \
                         answered when the step finds no row)"
                    );
                }
                if !finds_the_row {
                    bail!(
                        "step {name} has `otherwise` and no step before it finds the row: put a \
                         step with expect: one and no otherwise first (SELECT id FROM <table> \
                         WHERE id = :id AND <the caller's condition>), so that a row that isn't \
                         there or isn't the caller's is answered 404"
                    );
                }
                if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "status" | "message")) {
                    bail!("step {name}: `otherwise` has status and message only, not {k}");
                }
                if o.get("status").and_then(Json::as_u64) != Some(OTHERWISE_STATUS) {
                    bail!("step {name}: `otherwise.status` is 409; a step can't choose another");
                }
                let message = o.get("message").and_then(Json::as_str).unwrap_or_default();
                otherwise_message(message)
                    .map_err(|why| anyhow!("step {name}: `otherwise.message` {why}"))?;
                out["otherwise"] = json!({ "status": OTHERWISE_STATUS, "message": message });
            }
            _ => bail!(
                "step {name}: `otherwise` is an object such as {{\"status\": 409, \"message\": \
                 \"The client still has entries.\"}}"
            ),
        }
        reads.extend(info.reads);
        writes.extend(info.writes);
        given.push((name, expect, info.names));
        checked.push(out);
    }

    let mut input = Map::new();
    // Each parameter comes from one place: the path's are the route template's.
    let mut sources: BTreeSet<String> = path_params.iter().cloned().collect();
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
                check_schema(part, schema)?;
                let properties: Vec<&String> = schema["properties"]
                    .as_object()
                    .map(|p| p.keys().collect())
                    .unwrap_or_default();
                // Who is calling comes from the server, never from the request.
                if let Some(p) = properties.iter().find(|k| k.starts_with("auth_")) {
                    bail!("`input.{part}` declares {p}; auth_ values never come from the client");
                }
                if part == "path" {
                    let declared: BTreeSet<&str> = properties.iter().map(|p| p.as_str()).collect();
                    let template: BTreeSet<&str> = path_params.iter().map(String::as_str).collect();
                    if declared != template {
                        bail!(
                            "`input.path` must describe exactly the parameters of {} ({}), and it \
                             describes {}",
                            rules.path,
                            names_or_none(template.iter().copied()),
                            names_or_none(declared.iter().copied())
                        );
                    }
                } else {
                    for p in properties {
                        if !is_name(p) {
                            bail!(
                                "`input.{part}.{p}` can't be bound: name it with letters, digits \
                                 and _, not starting with a digit"
                            );
                        }
                        if !sources.insert(p.clone()) {
                            bail!(
                                "the parameter {p} comes from two places (`input.{part}` and \
                                 another part or the path); give it one"
                            );
                        }
                    }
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
    check_references(&body, &given)?;

    // A name a step binds comes from the path or from a declared input; nothing else gives it.
    if let Some((step, p)) = bound.iter().find(|(_, p)| !sources.contains(p)) {
        let part = match rules.method.as_str() {
            "GET" | "DELETE" | "HEAD" => "query",
            _ => "body",
        };
        bail!(
            "step {step} binds :{p}, but `input` doesn't declare {p}, so nothing would provide \
             it: add {p} to the properties of `input.{part}` (or of the part of the request it \
             comes from), such as \"input\": {{\"{part}\": {{\"type\": \"object\", \
             \"properties\": {{\"{p}\": {{\"type\": \"string\"}}}}}}}}"
        );
    }

    if let Some(sample) = &rules.sample {
        takes_the_sample(sample, &input)?;
    }

    if let Some(owner) = &rules.owner_column {
        for table in created {
            if !store.has_column(table, owner)? {
                bail!(
                    "table {table}, made by this compilation, has no {owner} column. Every table \
                     that holds the entity's rows or rows that belong to them (lines, items, \
                     children) says whose each row is: add it with ALTER TABLE {table} ADD COLUMN \
                     {owner} INTEGER, stamp it with :auth_user in every INSERT and filter on \
                     {owner} = :auth_user in every statement that reads or changes {table}"
                );
            }
        }
        let touched = reads.iter().chain(&writes);
        let mut owned = Vec::new();
        for table in touched {
            if store.has_column(table, owner)? {
                owned.push(table.clone());
            }
        }
        if let (Some(table), false) = (owned.first(), binds_caller) {
            bail!(
                "the rows of {table} belong to callers (column {owner}), and no step binds \
                 :auth_user: filter every read and change of them on {owner} = :auth_user, and \
                 stamp {owner} with :auth_user on insert"
            );
        }
    }

    // A table that is written is listed once, under writes.
    let reads: Vec<&String> = reads.difference(&writes).collect();
    Ok(json!({
        "steps": checked,
        "input": input,
        "output": { "status": status, "body": body },
        "tables": { "reads": reads, "writes": writes },
    }))
}

/// Letters of U+00C0 to U+024F that look like ASCII punctuation or a digit (TLB's R14-8): the
/// clicks ǀ ǁ ǂ ǃ (`|`, `||`, `‡`, `!`), the glottal stops Ɂ ɂ (`?`), and the tone letters, ezh
/// and the like that read as digits. The same list as TLB's `verify::LOOKS_LIKE_ASCII`.
pub(crate) const LOOKS_LIKE_ASCII: [char; 23] = [
    '\u{0184}', '\u{0185}', '\u{0196}', '\u{01A7}', '\u{01A8}', '\u{01B7}', '\u{01B8}', '\u{01B9}', '\u{01BA}', '\u{01BB}', '\u{01BC}', '\u{01BD}',
    '\u{01BE}', '\u{01C0}', '\u{01C1}', '\u{01C2}', '\u{01C3}', '\u{01EE}', '\u{01EF}', '\u{0222}', '\u{0223}', '\u{0241}', '\u{0242}',
];

/// Whether a step's `otherwise.message` is fixed text the backend takes: one line of at most
/// `OTHERWISE_MESSAGE_MOST` characters, letters, digits, spaces and plain punctuation, with no
/// value put in it. Err says why not, without quoting it.
fn otherwise_message(message: &str) -> Result<(), String> {
    if message.trim().is_empty() {
        return Err("is missing: one sentence saying why the call can't be done".into());
    }
    if message.chars().count() > OTHERWISE_MESSAGE_MOST {
        return Err(format!("is longer than {OTHERWISE_MESSAGE_MOST} characters"));
    }
    const PUNCTUATION: &str = " .,;:!?'()-%";
    // Beyond ASCII only Latin letters with their accents (U+00C0 to U+024F): no script that
    // runs right to left, no invisible filler, no combining mark, no look-alike of another
    // script (R13-1). Tightening later would refuse contracts that exist; loosening won't.
    let latin = |c: char| ('\u{00C0}'..='\u{024F}').contains(&c) && c.is_alphabetic() && !LOOKS_LIKE_ASCII.contains(&c);
    let plain = |c: char| {
        c.is_ascii_alphanumeric() || PUNCTUATION.contains(c) || latin(c)
    };
    if let Some(c) = message.chars().find(|c| !plain(*c)) {
        return Err(match c {
            '\n' | '\r' => "has more than one line".into(),
            '$' | '{' | '}' => "puts a value in ($ or braces): it is the same text for every call".into(),
            _ => "has a character other than Latin letters, digits, spaces and plain punctuation (. , ; : ! ? ' ( ) - %)".into(),
        });
    }
    if message.trim() != message {
        return Err("starts or ends with a space".into());
    }
    let chars: Vec<char> = message.chars().collect();
    if chars.windows(2).any(|w| w[0] == ':' && (w[1].is_ascii_alphabetic() || w[1] == '_')) {
        return Err("names a parameter (:name): it is the same text for every call".into());
    }
    Ok(())
}

fn names_or_none<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.collect();
    match names.is_empty() {
        true => "none".into(),
        false => names.join(", "),
    }
}

/// The plan's `input` takes the request the route was made for, checked as the backend checks
/// every request (TLB's `executor::inputs`): path and query values are text, read as the type
/// their property declares when they parse as it; a missing body is `{}`; each part is then
/// validated against its schema. A query or body sent to a plan that declares no schema for it
/// fails; the path, being the route itself, doesn't.
fn takes_the_sample(sample: &Sample, input: &Map<String, Json>) -> Result<()> {
    let texts = |part: &Option<Json>| -> BTreeMap<String, String> {
        part.as_ref()
            .and_then(Json::as_object)
            .into_iter()
            .flatten()
            .map(|(name, value)| {
                let text = match value {
                    Json::String(s) => s.clone(),
                    Json::Null => String::new(),
                    other => other.to_string(),
                };
                (name.clone(), text)
            })
            .collect()
    };
    let path = coerce(texts(&sample.path), input.get("path"));
    let query = coerce(texts(&sample.query), input.get("query"));
    let body = match &sample.body {
        None | Some(Json::Null) => json!({}),
        Some(body) => body.clone(),
    };
    for (part, sent) in [("path", &path), ("query", &query), ("body", &body)] {
        let Some(schema) = input.get(part) else {
            if part != "path" && sent.as_object().is_none_or(|o| !o.is_empty()) {
                bail!(
                    "the request this route was made for sends a {part} ({sent}), and the plan \
                     declares no `input.{part}`: declare what it takes there, so that request is \
                     accepted"
                );
            }
            continue;
        };
        let validator = jsonschema::validator_for(schema)
            .map_err(|e| anyhow!("`input.{part}` isn't a valid JSON Schema: {e}"))?;
        if let Some(e) = validator.iter_errors(sent).next() {
            let at = e.instance_path().to_string();
            let schema_path = e.schema_path().to_string();
            let keyword = schema_path.rsplit('/').next().unwrap_or_default();
            bail!(
                "the request this route was made for doesn't fit `input.{part}`: its value {} \
                 at {} fails `{keyword}` ({e}). Make `input.{part}` accept the request this \
                 route was made for (the backend checks every call against it, this one first): \
                 add the value to the enum, widen the type, or leave the parameter out of \
                 `required`",
                e.instance(),
                if at.is_empty() {
                    format!("`input.{part}`")
                } else {
                    format!("{part}{at}")
                },
            );
        }
    }
    Ok(())
}

/// Text from the path or the query, read as the type its property declares when it parses as
/// one (`true` and `1` are true), as the backend reads it; otherwise left as text.
fn coerce(values: BTreeMap<String, String>, schema: Option<&Json>) -> Json {
    let properties = schema.and_then(|s| s["properties"].as_object());
    let map: Map<String, Json> = values
        .into_iter()
        .map(|(name, text)| {
            let types: Vec<&str> = match properties.and_then(|p| p.get(&name)).map(|p| &p["type"]) {
                Some(Json::String(t)) => vec![t.as_str()],
                Some(Json::Array(ts)) => ts.iter().filter_map(Json::as_str).collect(),
                _ => Vec::new(),
            };
            let value = types
                .iter()
                .find_map(|t| match *t {
                    "integer" => text.parse::<i64>().ok().map(Json::from),
                    "number" => text
                        .parse::<f64>()
                        .ok()
                        .and_then(|f| serde_json::Number::from_f64(f).map(Json::Number)),
                    "boolean" => match text.as_str() {
                        "true" | "1" => Some(Json::Bool(true)),
                        "false" | "0" => Some(Json::Bool(false)),
                        _ => None,
                    },
                    "null" if text.is_empty() => Some(Json::Null),
                    _ => None,
                })
                .unwrap_or(Json::String(text));
            (name, value)
        })
        .collect();
    Json::Object(map)
}

/// A part of `input` is a JSON Schema of an object: `type: object`, its parameters under
/// `properties`, each a schema, and `required` naming some of them.
fn check_schema(part: &str, schema: &Json) -> Result<()> {
    let example = "{\"type\": \"object\", \"properties\": {\"id\": {\"type\": \"integer\"}}, \
                   \"required\": [\"id\"]}";
    if !schema.is_object() || schema["type"] != "object" {
        bail!(
            "`input.{part}` must be a JSON Schema with \"type\": \"object\" and its parameters \
             under \"properties\", such as {example}"
        );
    }
    let properties = match &schema["properties"] {
        Json::Null => Map::new(),
        Json::Object(p) => p.clone(),
        _ => bail!("`input.{part}.properties` must be an object of schemas, such as {example}"),
    };
    for (name, property) in &properties {
        if !property.is_object() {
            bail!(
                "`input.{part}.properties.{name}` must be a schema, such as {{\"type\": \"string\"}}"
            );
        }
        let known = |t: &Json| t.as_str().is_some_and(|t| TYPES.contains(&t));
        let ok = match &property["type"] {
            Json::Null => true,
            Json::Array(types) => types.iter().all(known),
            t => known(t),
        };
        if !ok {
            bail!(
                "`input.{part}.properties.{name}.type` must be one of {} (or a list of them)",
                TYPES.join(", ")
            );
        }
    }
    match &schema["required"] {
        Json::Null => {}
        Json::Array(names) => {
            for n in names {
                match n.as_str() {
                    Some(n) if properties.contains_key(n) => {}
                    _ => bail!(
                        "`input.{part}.required` may only name parameters under its properties, \
                         not {n}"
                    ),
                }
            }
        }
        _ => bail!("`input.{part}.required` must be a list of parameter names"),
    }
    if !matches!(
        schema["additionalProperties"],
        Json::Null | Json::Bool(_) | Json::Object(_)
    ) {
        bail!("`input.{part}.additionalProperties` must be true, false or a schema");
    }
    // The backend serves only what its allowlist takes (TLB's `bound`): its keywords said here
    // first, so the plan can be fixed in this compilation.
    if serde_json::to_string(schema).map_or(true, |t| t.len() > SCHEMA_BYTES_MOST) {
        bail!(
            "`input.{part}` is too large a schema (more than {} KiB written as JSON, \
             descriptions and examples included): say less in it",
            SCHEMA_BYTES_MOST >> 10
        );
    }
    allowlisted(part, schema, "", 1)?;
    // What the backend makes of it, with the same crate and draft: the shape of each keyword.
    let draft = || jsonschema::options().with_draft(jsonschema::Draft::Draft202012);
    jsonschema::validator_for(schema)
        .map_err(|e| anyhow!("`input.{part}` isn't a valid JSON Schema: {e}"))?;
    // The backend refuses a new endpoint whose input has a pattern its linear-time engine can't
    // run within its limits (TLB's `verify::input_schemas`): said here first. The same crate,
    // engine and limits as the backend's check.
    let linear = jsonschema::PatternOptions::regex()
        .size_limit(REGEX_SIZE_MOST)
        .dfa_size_limit(REGEX_CACHE_MOST);
    if draft().with_pattern_options(linear).build(schema).is_err() {
        let fancy = jsonschema::PatternOptions::fancy_regex()
            .size_limit(REGEX_SIZE_MOST)
            .dfa_size_limit(REGEX_CACHE_MOST);
        if draft().with_pattern_options(fancy).build(schema).is_err() {
            bail!(
                "`input.{part}` has a pattern too large for the backend to check at a bounded \
                 cost: write a shorter pattern, with fewer and smaller counts ({{n}}), or say it \
                 with maxLength, enum or format"
            );
        }
        bail!(
            "`input.{part}` has a pattern that needs a backtracking engine (a backreference such \
             as \\1, or a look-around such as (?=...) or (?<!...)), which the backend refuses: \
             write the pattern with anchored character classes and counts instead, such as \
             ^[A-Z]{{2}}-[0-9]{{4}}$, or say it with maxLength, enum or format"
        );
    }
    Ok(())
}

/// In the output body a string starting with `$` stands for a step's result (`$row`) or one
/// column of a single-row step (`$row.id`): each must name a step, and a column it returns.
fn check_references(body: &Json, steps: &[(&str, &str, Vec<String>)]) -> Result<()> {
    match body {
        Json::String(s) => {
            let Some(rest) = s.strip_prefix('$').filter(|r| !r.starts_with('$')) else {
                return Ok(());
            };
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            let Some((_, expect, columns)) = steps.iter().find(|(n, _, _)| *n == name) else {
                bail!(
                    "`output.body` refers to {s}, but the steps are {}",
                    steps
                        .iter()
                        .map(|(n, _, _)| *n)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            };
            if let Some(column) = rest[end..].strip_prefix('.') {
                if !matches!(*expect, "one" | "optional") {
                    bail!(
                        "`output.body` refers to {s}, which needs step {name} to give a single \
                         row (expect one or optional); use ${name} for all its rows"
                    );
                }
                if !columns.iter().any(|c| c == column) {
                    bail!(
                        "`output.body` refers to {s}, and step {name} returns no column {column} \
                         (it returns {})",
                        names_or_none(columns.iter().map(String::as_str))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The keywords an input schema may use are the backend's (TLB's `bound::ASSERTIONS`,
    /// `bound::ANNOTATIONS`, `bound::DRAFT`, pinned there by `bound::tests`): the same literal
    /// lists, pinned here too. Change both repositories together.
    #[test]
    fn the_input_schema_keywords_are_the_backends() {
        assert_eq!(
            SCHEMA_ASSERTIONS,
            [
                "type", "properties", "required", "additionalProperties", "items", "enum", "const",
                "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf",
                "minLength", "maxLength", "pattern", "format", "minItems", "maxItems",
                "uniqueItems", "minProperties", "maxProperties",
            ]
        );
        assert_eq!(SCHEMA_ANNOTATIONS, ["title", "description", "default", "examples", "$comment"]);
        assert_eq!(SCHEMA_DRAFT, "https://json-schema.org/draft/2020-12/schema");
    }

    /// What the backend's allowlist takes and refuses, as `check_schema` says it.
    #[test]
    fn check_schema_holds_to_the_backends_allowlist() {
        let ok = json!({ "type": "object", "additionalProperties": false, "required": ["title"], "properties": {
            "title": { "type": "string", "minLength": 1, "description": "x" },
            "due_on": { "type": ["string", "null"], "format": "date", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$" },
            "status": { "type": "string", "enum": ["open", "done"], "default": "open" },
            "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 10, "uniqueItems": true }
        } });
        check_schema("body", &ok).unwrap();
        // A pattern of 1,024 positions is taken.
        let edge = json!({ "type": "object", "properties": {
            "b": { "type": "string", "pattern": "^[ab]{1022}$" }
        } });
        check_schema("body", &edge).unwrap();
        assert_eq!(positions("^a{3}$"), Some(5));
        assert_eq!(positions("^(ab|c){2,4}$"), Some(14));
        for (bad, said) in [
            (json!({ "type": "object", "properties": { "n": { "$id": "https://x/n" } } }), "uses $id (at properties.n)"),
            (json!({ "type": "object", "properties": { "n": { "nullable": true } } }), "uses nullable"),
            (json!({ "type": "object", "patternProperties": { "a": true } }), "uses patternProperties"),
            (json!({ "type": "object", "$schema": "http://json-schema.org/draft-07/schema#" }), "uses $schema"),
            (json!({ "type": "object", "properties": { "o": { "type": "object", "properties": { "a b": { "type": "string" } } } } }), "isn't a plain name"),
            (json!({ "type": "object", "properties": { "n": { "type": "array", "uniqueItems": true, "maxItems": 33 } } }), "maxItems of at most 32"),
            // Round thirty-three (review 16, R16-5): what TLB's matcher refuses, said here first.
            (json!({ "type": "object", "properties": { "n": { "type": "string", "pattern": "\\bfoo\\b" } } }), "word boundary"),
            (json!({ "type": "object", "properties": { "n": { "type": "string", "pattern": "^\\Bx" } } }), "word boundary"),
            (json!({ "type": "object", "properties": { "n": { "type": "string", "pattern": "^[ab]{2000}$" } } }), "more than 1024 characters and classes"),
            (json!({ "type": "object", "properties": { "n": { "type": "string", "pattern": "^(a[ab]{100}c){11}$" } } }), "more than 1024 characters and classes"),
            (json!({ "type": "object", "properties": { "n": { "type": "string", "description": "x".repeat(70_000) } } }), "too large a schema"),
            (json!({ "type": "object", "properties": { "n": { "type": "string", "$comment": 1 } } }), "isn't a valid JSON Schema"),
            (json!({ "type": "object", "properties": { "n": { "type": "string", "title": {} } } }), "isn't a valid JSON Schema"),
        ] {
            let e = check_schema("body", &bad).unwrap_err().to_string();
            assert!(e.contains(said), "{bad}: {e}");
        }
    }
}
