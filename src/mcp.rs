//! MCP (the Model Context Protocol): the commands as tools an agent can call, over standard
//! input and output (`tud mcp`) or HTTP (`/mcp` on `tud serve`).
//!
//! Messages are JSON-RPC 2.0. Only tools are offered; over standard input and output there is
//! one message per line, and nothing else is ever written to standard output.

use std::io::{BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};

use anyhow::Result;
use serde_json::{Value, json};

use crate::service::{Caller, Service, TOOLS, tool};

/// The protocol versions understood, newest first. Tools work the same in all of them.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// An agent reads every row it is given, so a query gives it this many unless it asks for more.
pub const ROW_LIMIT: usize = 200;

const INSTRUCTIONS: &str = "\
TUD is a database you talk to in plain words: you give it data and ask for data without knowing \
how it is stored. An LLM agent inside TUD decides the tables. Start with `status` to see what is \
there. Use `select` to read (plain words or SQL), `insert` or `load` to add data, and `query` \
for anything else, including changes. Rows come back as `columns` and `rows`; anything said in \
words is in `tud_message`. Every change is an operation in `history` that `undo` can revert. \
Requests in words go through a model, so they can take a while; SQL that only reads does not.";

/// Serves MCP on standard input and output until the input ends.
pub fn run_stdio(service: &Service) -> Result<()> {
    match service.database() {
        Ok(name) => eprintln!("tud: MCP server for database {name}; waiting for a client"),
        // An agent can still be told so, which is more use than not starting.
        Err(e) => eprintln!("tud: MCP server started, but {e:#}"),
    }
    let caller = Caller {
        files: None,
        default_limit: Some(ROW_LIMIT),
        own_model: None,
        max_db_bytes: None,
        failover: false,
    };
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = handle_text(service, &caller, &line) {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Answers one message as it arrived; a notification gets no answer.
pub fn handle_text(service: &Service, caller: &Caller, text: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(text) {
        Ok(message) => handle(service, caller, &message),
        Err(e) => Some(error(Value::Null, -32700, format!("Parse error: {e}"))),
    }
}

/// Answers one message, or each message of a batch.
pub fn handle(service: &Service, caller: &Caller, message: &Value) -> Option<Value> {
    if let Some(batch) = message.as_array() {
        if batch.is_empty() {
            return Some(error(Value::Null, -32600, "Invalid Request: empty batch"));
        }
        let replies: Vec<Value> = batch
            .iter()
            .filter_map(|m| handle(service, caller, m))
            .collect();
        return (!replies.is_empty()).then_some(Value::Array(replies));
    }
    let id = message.get("id").cloned();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // An answer to something we never asked is ignored; anything else isn't a message.
        if message.get("result").is_some() || message.get("error").is_some() {
            return None;
        }
        return Some(error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: no method",
        ));
    };
    // Notifications (no id) are never answered.
    let id = id?;
    let params = message.get("params").unwrap_or(&Value::Null);
    let result = match method {
        "initialize" => Ok(initialize(service, params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": TOOLS.iter().map(describe).collect::<Vec<_>>() })),
        "tools/call" => call(service, caller, params),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error(id, code, message),
    })
}

fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

fn initialize(service: &Service, params: &Value) -> Value {
    // The client's version if we know it; otherwise ours, and the client decides.
    let version = params["protocolVersion"]
        .as_str()
        .and_then(|v| VERSIONS.iter().find(|known| **known == v))
        .unwrap_or(&VERSIONS[0]);
    let database = match service.database() {
        Ok(name) => format!(" The database here is {name}."),
        Err(e) => format!(" There is a problem to tell the user about: {e:#}."),
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "tud",
            "title": "TUD - The Universal Database",
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": format!("{INSTRUCTIONS}{database}")
    })
}

fn describe(t: &crate::service::Tool) -> Value {
    json!({
        "name": t.name,
        "description": t.description,
        "inputSchema": (t.schema)(),
        "annotations": {
            "readOnlyHint": t.read_only,
            "destructiveHint": t.destructive,
            // Everything happens in the one database.
            "openWorldHint": false
        }
    })
}

/// Runs a tool. A command that fails is still an answer (`isError`), so the agent can read why;
/// only a call that makes no sense is a protocol error.
fn call(service: &Service, caller: &Caller, params: &Value) -> Result<Value, (i64, String)> {
    let Some(name) = params["name"].as_str() else {
        return Err((-32602, "Invalid params: no tool name".into()));
    };
    if tool(name).is_none() {
        return Err((-32602, format!("Unknown tool: {name}")));
    }
    let args = params.get("arguments").unwrap_or(&Value::Null);
    // A panic in one command mustn't end the session.
    let outcome = catch_unwind(AssertUnwindSafe(|| service.call(name, args, caller)));
    Ok(match outcome {
        Ok(Ok(value)) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "structuredContent": value,
            "isError": false
        }),
        Ok(Err(failure)) => json!({
            "content": [{ "type": "text", "text": failure.body.to_string() }],
            "isError": true
        }),
        Err(_) => json!({
            "content": [{ "type": "text", "text": "{\"error\":\"tud failed unexpectedly\"}" }],
            "isError": true
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::service;

    fn ask(s: &Service, message: Value) -> Option<Value> {
        let caller = Caller {
            files: None,
            default_limit: Some(2),
            own_model: None,
            max_db_bytes: None,
            failover: false,
        };
        handle_text(s, &caller, &message.to_string())
    }

    #[test]
    fn a_session_from_hello_to_a_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let hello = ask(
            &s,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }}),
        )
        .unwrap();
        assert_eq!(hello["id"], 1);
        assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(hello["result"]["serverInfo"]["name"], "tud");
        assert!(hello["result"]["capabilities"]["tools"].is_object());
        let said = hello["result"]["instructions"].as_str().unwrap();
        assert!(said.ends_with("The database here is T."), "{said}");

        // A version from the future gets our newest; notifications get nothing.
        let later = json!({"jsonrpc": "2.0", "id": 2, "method": "initialize",
            "params": {"protocolVersion": "2099-01-01"}});
        assert_eq!(
            ask(&s, later).unwrap()["result"]["protocolVersion"],
            VERSIONS[0]
        );
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(ask(&s, ready).is_none());

        let list = ask(
            &s,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object", "{t}");
            assert!(t["description"].as_str().unwrap().len() > 20, "{t}");
        }
        let select = tools.iter().find(|t| t["name"] == "select").unwrap();
        assert_eq!(select["annotations"]["readOnlyHint"], true);
        assert_eq!(select["inputSchema"]["required"], json!(["request"]));

        let rows = ask(
            &s,
            json!({"jsonrpc": "2.0", "id": "a", "method": "tools/call", "params": {
                "name": "select", "arguments": {"request": "select name from people order by id"}
            }}),
        )
        .unwrap();
        let result = &rows["result"];
        assert_eq!(
            (&rows["id"], &result["isError"]),
            (&json!("a"), &json!(false))
        );
        // The caller's row limit applies, and the text is the same JSON.
        assert_eq!(result["structuredContent"]["rows"][1]["name"], "Ben");
        assert_eq!(result["structuredContent"]["truncated"], true);
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(&text, &result["structuredContent"]);
    }

    #[test]
    fn failures_and_nonsense() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let call = |name: &str, args: Value| {
            ask(
                &s,
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": name, "arguments": args}}),
            )
            .unwrap()
        };
        // A command that fails is an answer the agent can read.
        let failed = call("undo", json!({"id": 99}));
        assert_eq!(failed["result"]["isError"], true);
        let text = failed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("no operation #99"), "{text}");
        assert_eq!(call("select", json!({}))["result"]["isError"], true);
        // A tool that doesn't exist, or a method, is a protocol error.
        assert_eq!(call("drop_everything", json!({}))["error"]["code"], -32602);
        let other = json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list"});
        assert_eq!(ask(&s, other).unwrap()["error"]["code"], -32601);
        assert_eq!(
            ask(&s, json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).unwrap()["result"],
            json!({})
        );

        let caller = Caller::default();
        let garbage = handle_text(&s, &caller, "{not json").unwrap();
        assert_eq!(
            (&garbage["error"]["code"], &garbage["id"]),
            (&json!(-32700), &Value::Null)
        );
        assert_eq!(
            ask(&s, json!({"jsonrpc": "2.0", "id": 4})).unwrap()["error"]["code"],
            -32600
        );
        assert!(ask(&s, json!({"jsonrpc": "2.0", "id": 4, "result": {}})).is_none());

        let batch = ask(
            &s,
            json!([
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "method": "notifications/initialized"}
            ]),
        )
        .unwrap();
        assert_eq!(batch.as_array().unwrap().len(), 1);
    }
}
