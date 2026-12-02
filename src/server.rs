//! `tud serve`: the database over HTTP. Each command is a path (`POST /select`) that takes a
//! JSON object and answers with one; MCP is at `/mcp`. Every request needs the token.
//!
//! There is no TLS here: beyond this machine, put it behind a proxy that has it.

use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::config::Workspace;
use crate::mcp;
use crate::service::{Caller, Failure, Service, TOOLS, tool};

pub const DEFAULT_PORT: u16 = 7883;

/// Requests are answered by this many threads. Commands still run one at a time; the rest are
/// there so `status`, `history` and a wrong token don't wait behind a slow one.
const WORKERS: usize = 4;

/// The largest request body read (files arrive in them).
const MAX_BODY: usize = 256 << 20;

struct State {
    service: Service,
    token: String,
    /// The API gives every row unless asked otherwise; an agent is given fewer.
    api: Caller,
    mcp: Caller,
}

/// What goes back: a status, a JSON body if there is one, and an extra header for some refusals.
struct Answer {
    status: u16,
    body: Option<Value>,
    header: Option<(&'static str, &'static str)>,
}

impl Answer {
    fn json(status: u16, body: Value) -> Answer {
        Answer {
            status,
            body: Some(body),
            header: None,
        }
    }

    fn error(status: u16, message: impl Into<String>) -> Answer {
        Answer::json(status, json!({ "error": message.into() }))
    }

    fn with(mut self, name: &'static str, value: &'static str) -> Answer {
        self.header = Some((name, value));
        self
    }
}

impl From<Failure> for Answer {
    fn from(f: Failure) -> Answer {
        Answer::json(f.status, f.body)
    }
}

/// Serves until the process is stopped.
pub fn run(
    service: Service,
    host: &str,
    port: u16,
    token: Option<String>,
    files: Option<PathBuf>,
) -> Result<()> {
    let ws = Workspace::discover(service.dir())?;
    let name = service.database()?;
    let files = files.unwrap_or_else(|| ws.root.clone());
    let files = crate::service::canonical(&files)
        .with_context(|| format!("no folder named {}", files.display()))?;
    let given = token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let made_up = given.is_none();
    let token = match given {
        Some(t) => t,
        None => new_token()?,
    };
    let server =
        Server::http((host, port)).map_err(|e| anyhow!("can't listen on {host}:{port}: {e}"))?;
    let at = server
        .server_addr()
        .to_ip()
        .map_or_else(|| format!("{host}:{port}"), |a| a.to_string());

    eprintln!("tud: serving database {name} at http://{at} (MCP at http://{at}/mcp)");
    eprintln!("tud: `load` reads files from {}", files.display());
    if made_up {
        eprintln!("tud: token for this run (--token or TUD_TOKEN sets your own): {token}");
    }
    eprintln!("tud: try  curl -H \"Authorization: Bearer $TUD_TOKEN\" http://{at}/status");
    if !is_local_host(host) {
        eprintln!(
            "tud: warning: {host} can be reached from other machines and this is plain HTTP; \
             anyone with the token can read, change and delete the data and spend on the model"
        );
    }

    let state = Arc::new(State {
        service,
        token,
        api: Caller {
            files: Some(files.clone()),
            default_limit: None,
        },
        mcp: Caller {
            files: Some(files),
            default_limit: Some(mcp::ROW_LIMIT),
        },
    });
    let server = Arc::new(server);
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (server, state) = (server.clone(), state.clone());
            std::thread::spawn(move || serve(&server, &state))
        })
        .collect();
    for w in workers {
        if w.join().is_err() {
            bail!("the server stopped unexpectedly");
        }
    }
    Ok(())
}

/// Answers requests as they come, for as long as the server is listening.
fn serve(server: &Server, state: &State) {
    loop {
        let mut request = match server.recv() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tud: the server stopped listening: {e}");
                return;
            }
        };
        let started = Instant::now();
        let line = format!("{} {}", request.method(), path_of(request.url()));
        // A panic in one request mustn't take the server down with it.
        let answer = catch_unwind(AssertUnwindSafe(|| state.answer(&mut request)))
            .unwrap_or_else(|_| Answer::error(500, "tud failed unexpectedly"));
        eprintln!(
            "tud: {line} -> {} ({})",
            answer.status,
            crate::progress::duration(started.elapsed())
        );
        let mut response = match &answer.body {
            Some(body) => Response::from_string(format!("{body:#}\n")).with_header(
                Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap(),
            ),
            None => Response::from_string(""),
        }
        .with_status_code(answer.status);
        if let Some((name, value)) = answer.header {
            response.add_header(Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap());
        }
        // The client may have gone; nothing to do about that.
        let _ = request.respond(response);
    }
}

impl State {
    fn answer(&self, request: &mut Request) -> Answer {
        // A web page somewhere else has no business here, token or not.
        if let Some(origin) = header(request, "Origin")
            && !is_local_origin(&origin)
        {
            return Answer::error(403, format!("requests from {origin} aren't accepted"));
        }
        let sent = header(request, "Authorization");
        let sent = sent.as_deref().and_then(bearer);
        if !sent.is_some_and(|t| same(t, &self.token)) {
            return Answer::error(
                401,
                "send the server's token as `Authorization: Bearer <token>`",
            )
            .with("WWW-Authenticate", "Bearer");
        }

        let url = request.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let name = path.trim_matches('/');
        let get = *request.method() == Method::Get;
        let post = *request.method() == Method::Post;
        if name.is_empty() {
            return match get {
                true => self.index(),
                false => Answer::error(405, "use GET").with("Allow", "GET"),
            };
        }
        if name == "mcp" {
            // Answers are plain JSON, never a stream, so there is nothing to GET.
            if !post {
                return Answer::error(405, "MCP messages are sent with POST").with("Allow", "POST");
            }
            let message = match body(request) {
                Ok(b) => b,
                Err(a) => return a,
            };
            return match mcp::handle_text(&self.service, &self.mcp, &message) {
                Some(reply) => Answer::json(200, reply),
                None => Answer {
                    status: 202,
                    body: None,
                    header: None,
                },
            };
        }
        let Some(tool) = tool(name) else {
            return Answer::error(404, format!("no command at /{name}; GET / lists them"));
        };
        let args = if get && tool.read_only {
            query_args(query)
        } else if post {
            match body(request) {
                Ok(b) if b.trim().is_empty() => json!({}),
                Ok(b) => match serde_json::from_str(&b) {
                    Ok(v) => v,
                    Err(e) => return Answer::error(400, format!("the body isn't JSON: {e}")),
                },
                Err(a) => return a,
            }
        } else if tool.read_only {
            return Answer::error(405, "use GET or POST").with("Allow", "GET, POST");
        } else {
            return Answer::error(405, "use POST").with("Allow", "POST");
        };
        match self.service.call(tool.name, &args, &self.api) {
            Ok(value) => Answer::json(200, value),
            Err(failure) => failure.into(),
        }
    }

    /// What is served here and how to call it.
    fn index(&self) -> Answer {
        let commands: Vec<Value> = TOOLS
            .iter()
            .map(|t| {
                json!({
                    "path": format!("/{}", t.name),
                    "methods": if t.read_only { json!(["GET", "POST"]) } else { json!(["POST"]) },
                    "description": t.description,
                    "arguments": (t.schema)(),
                })
            })
            .collect();
        Answer::json(
            200,
            json!({
                "name": "tud",
                "version": env!("CARGO_PKG_VERSION"),
                "database": self.service.database().ok(),
                "commands": commands,
                "mcp": "/mcp",
            }),
        )
    }
}

fn path_of(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

fn header(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().trim().to_string())
}

/// The token of an `Authorization: Bearer <token>` header.
fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Compares without stopping at the first difference, so timing says nothing about the token.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn new_token() -> Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("can't make up a token ({e}); use --token"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_local_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether an `Origin` header names a page served from this machine.
fn is_local_origin(origin: &str) -> bool {
    let Some((_, rest)) = origin.split_once("://") else {
        return false;
    };
    let host = match rest.strip_prefix('[') {
        // [::1]:8080
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => rest.split([':', '/']).next().unwrap_or(""),
    };
    is_local_host(host)
}

/// Reads the request's body as text, within the size limit.
fn body(request: &mut Request) -> Result<String, Answer> {
    let too_big = || {
        Answer::error(
            413,
            format!("the body is larger than {} MB", MAX_BODY >> 20),
        )
    };
    if request.body_length().is_some_and(|n| n > MAX_BODY) {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Answer::error(400, format!("the body couldn't be read: {e}")))?;
    if bytes.len() > MAX_BODY {
        return Err(too_big());
    }
    String::from_utf8(bytes).map_err(|_| Answer::error(400, "the body isn't UTF-8"))
}

/// The arguments of a GET: `?limit=5&after_id=12`. Numbers and true/false are taken as such.
fn query_args(query: &str) -> Value {
    let mut args = Map::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = unescape(value);
        let value = match serde_json::from_str::<Value>(&value) {
            Ok(v) if v.is_number() || v.is_boolean() => v,
            _ => Value::String(value),
        };
        args.insert(unescape(key), value);
    }
    Value::Object(args)
}

/// Undoes URL escaping: `%20` and `+` are spaces.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
            (b'+', ..) => out.push(b' '),
            (b, ..) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::service;

    /// A server on a free port over a new database; it lives until the test process ends.
    fn start(dir: &std::path::Path) -> String {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let at = server.server_addr().to_ip().unwrap();
        let state = Arc::new(State {
            service: service(dir),
            token: "sesame".into(),
            api: Caller {
                files: Some(dir.to_path_buf()),
                default_limit: None,
            },
            mcp: Caller {
                files: Some(dir.to_path_buf()),
                default_limit: Some(2),
            },
        });
        std::thread::spawn(move || serve(&server, &state));
        format!("http://{at}")
    }

    /// Sends a request and returns the status and the JSON that came back (null if none).
    fn send(method: &str, url: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let auth = token.map(|t| format!("Bearer {t}"));
        let mut response = match (method, body) {
            ("GET", _) => {
                let mut r = agent.get(url);
                if let Some(a) = &auth {
                    r = r.header("Authorization", a);
                }
                r.call()
            }
            (_, body) => {
                let mut r = agent.post(url);
                if let Some(a) = &auth {
                    r = r.header("Authorization", a);
                }
                r.send(body.unwrap_or(""))
            }
        }
        .unwrap();
        let text = response.body_mut().read_to_string().unwrap();
        (
            response.status().as_u16(),
            serde_json::from_str(&text).unwrap_or(Value::Null),
        )
    }

    #[test]
    fn the_api_answers_with_json_and_wants_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let at = start(dir.path());
        let token = Some("sesame");

        for wrong in [None, Some("sesam"), Some("sesame2")] {
            let (status, body) = send("GET", &format!("{at}/status"), wrong, None);
            assert_eq!(status, 401, "{wrong:?}");
            assert!(body["error"].is_string());
        }

        let (status, body) = send("GET", &format!("{at}/status"), token, None);
        assert_eq!((status, &body["database"]["name"]), (200, &json!("T")));

        let (status, body) = send("GET", &at, token, None);
        assert_eq!(status, 200);
        assert_eq!(body["commands"].as_array().unwrap().len(), TOOLS.len());
        assert_eq!(body["database"], "T");

        let ask = r#"{"request": "select name from people order by id"}"#;
        let (status, body) = send("POST", &format!("{at}/select"), token, Some(ask));
        assert_eq!(status, 200);
        assert_eq!(body["row_count"], 3);
        assert_eq!(body["rows"][2]["name"], "Cy");

        let (status, body) = send(
            "POST",
            &format!("{at}/insert"),
            token,
            Some(r#"{"text": "Dee"}"#),
        );
        assert_eq!(
            (status, &body),
            (200, &json!({"tud_message": ["Inserted"]}))
        );
        let (status, body) = send("GET", &format!("{at}/history?limit=1"), token, None);
        assert_eq!((status, &body["count"]), (200, &json!(1)));
        assert_eq!(body["operations"][0]["input"], "Dee");

        // Commands that only read also answer to GET.
        let url = format!("{at}/select?request=select+count(*)+AS+n+from+people&limit=5");
        let (status, body) = send("GET", &url, token, None);
        assert_eq!((status, &body["rows"][0]["n"]), (200, &json!(3)));

        // Mistakes: the wrong method, no such command, a body that isn't JSON, bad arguments.
        assert_eq!(send("GET", &format!("{at}/insert"), token, None).0, 405);
        assert_eq!(send("GET", &format!("{at}/select"), token, None).0, 400);
        assert_eq!(
            send("POST", &format!("{at}/nothing"), token, Some("{}")).0,
            404
        );
        assert_eq!(
            send("POST", &format!("{at}/select"), token, Some("{oops")).0,
            400
        );
        assert_eq!(
            send("POST", &format!("{at}/select"), token, Some("{}")).0,
            400
        );
        let (status, body) = send("POST", &format!("{at}/undo"), token, Some(r#"{"id": 99}"#));
        assert_eq!(status, 404);
        assert!(body["error"].as_str().unwrap().contains("no operation"));
    }

    #[test]
    fn mcp_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let at = format!("{}/mcp", start(dir.path()));
        let token = Some("sesame");
        assert_eq!(send("POST", &at, None, Some("{}")).0, 401);
        assert_eq!(send("GET", &at, token, None).0, 405);

        let call = r#"{"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params":
            {"name": "select", "arguments": {"request": "select name from people"}}}"#;
        let (status, body) = send("POST", &at, token, Some(call));
        assert_eq!((status, &body["id"]), (200, &json!(7)));
        // An agent gets the smaller number of rows.
        assert_eq!(body["result"]["structuredContent"]["row_count"], 2);

        let ready = r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#;
        assert_eq!(send("POST", &at, token, Some(ready)), (202, Value::Null));
    }

    #[test]
    fn origins_tokens_and_query_strings() {
        assert!(is_local_origin("http://localhost:3000"));
        assert!(is_local_origin("http://127.0.0.1"));
        assert!(is_local_origin("http://[::1]:8080"));
        assert!(!is_local_origin("https://example.com"));
        assert!(!is_local_origin("http://localhost.example.com"));
        assert!(!is_local_origin("null"));
        assert!(is_local_host("127.0.0.1") && is_local_host("::1") && !is_local_host("0.0.0.0"));

        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer  abc "), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "abcd"));
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert!(a.len() == 48 && a != b);

        assert_eq!(
            query_args("limit=5&after_id=12&name=Bob%20Smith+Jr&flag=true&x"),
            json!({"limit": 5, "after_id": 12, "name": "Bob Smith Jr", "flag": true, "x": ""})
        );
        assert_eq!(query_args(""), json!({}));
    }
}
