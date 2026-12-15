//! Provider-neutral chat types and the backends that speak them.

mod anthropic;
#[cfg(test)]
pub mod mock;
mod openai;

use std::cell::Cell;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::Value;

use crate::config::{LlmConfig, ProviderKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// A provider-specific block (e.g. Anthropic `thinking`) that must be sent back unchanged.
    Opaque(Value),
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            content: vec![Block::Text(text.into())],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input read at the full price (with Anthropic, also what was written to the cache).
    pub input_tokens: u64,
    /// Input read from the provider's prompt cache, priced lower; not part of `input_tokens`.
    pub cached_input_tokens: u64,
    /// The part of `input_tokens` written to the provider's prompt cache, priced higher.
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Usage) {
        self.input_tokens += o.input_tokens;
        self.cached_input_tokens += o.cached_input_tokens;
        self.cache_write_input_tokens += o.cache_write_input_tokens;
        self.output_tokens += o.output_tokens;
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub content: Vec<Block>,
    pub stop: StopReason,
    pub usage: Usage,
}

pub trait Provider {
    /// `system` is the system prompt in blocks, each the same for more requests than the one
    /// after it (all apps, one app, one schema), so a provider can cache them one by one.
    fn complete(
        &self,
        system: &[String],
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<Response>;
}

pub fn from_config(cfg: &LlmConfig) -> Result<Box<dyn Provider>> {
    let key = cfg.api_key();
    if key.is_none() && cfg.provider.requires_key() {
        bail!(
            "no API key: set {} or add it to ~/.tud/credentials.toml",
            cfg.api_key_env
        );
    }
    Ok(match cfg.provider {
        ProviderKind::Anthropic => Box::new(anthropic::Anthropic::new(
            cfg.clone(),
            key.unwrap_or_default(),
        )),
        ProviderKind::Openai | ProviderKind::Opencode | ProviderKind::Openrouter => {
            Box::new(openai::OpenAi::new(cfg.clone(), key))
        }
    })
}

/// The model ids the provider offers, as its `/models` listing returns them.
pub fn list_models(cfg: &LlmConfig) -> Result<Vec<String>> {
    let base = cfg.base_url.trim_end_matches('/');
    let key = cfg.api_key();
    if key.is_none() && cfg.provider.requires_key() {
        bail!(
            "no API key: store one with the login or set {}",
            cfg.api_key_env
        );
    }
    let agent = http_agent();
    let req = match cfg.provider {
        ProviderKind::Anthropic => agent
            .get(format!("{base}/v1/models?limit=1000"))
            .header("x-api-key", key.unwrap_or_default())
            .header("anthropic-version", anthropic::API_VERSION),
        _ => {
            let req = agent.get(format!("{base}/models"));
            match key {
                Some(k) => req.header("authorization", format!("Bearer {k}")),
                None => req,
            }
        }
    };
    let mut resp = req.call()?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(64 << 20)
        .read_to_string()?;
    if !(200..300).contains(&status) {
        bail!("listing models failed with HTTP {status}: {text}");
    }
    let v: Value = serde_json::from_str(&text)?;
    Ok(v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect())
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .into()
}

thread_local! {
    /// When the command this thread runs must have ended: no request to the model outlives it.
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Sets the deadline the requests to the model on this thread are held to (None: only the
/// client's own timeout).
pub fn set_deadline(at: Option<Instant>) {
    DEADLINE.with(|d| d.set(at));
}

/// What is left of this thread's deadline. Err: none.
fn time_left() -> Result<Option<Duration>> {
    match DEADLINE.with(Cell::get) {
        None => Ok(None),
        Some(at) => match at.saturating_duration_since(Instant::now()) {
            Duration::ZERO => bail!("the command's deadline passed before the model answered"),
            left => Ok(Some(left)),
        },
    }
}

/// Sleeps `wait`, or fails if the deadline comes first.
fn pause(wait: Duration) -> Result<()> {
    if time_left()?.is_some_and(|left| left <= wait) {
        bail!("the command's deadline passes before the model can be asked again");
    }
    std::thread::sleep(wait);
    Ok(())
}

/// POSTs JSON, retrying rate limits, overloads and server errors with backoff. Held to this
/// thread's deadline (`set_deadline`): the request times out when it passes, and no retry is
/// made past it.
fn post_json(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, String)],
    body: &Value,
) -> Result<Value> {
    let mut delay = Duration::from_secs(2);
    for attempt in 0.. {
        let mut req = agent.post(url).header("content-type", "application/json");
        if let Some(left) = time_left()? {
            req = req.config().timeout_global(Some(left)).build();
        }
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        let mut resp = match req.send_json(body) {
            Ok(r) => r,
            Err(e) if attempt < 3 => {
                eprintln!("tud: request failed ({e}), retrying");
                pause(delay)?;
                delay *= 2;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = resp
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_string()?;
        if (200..300).contains(&status) {
            return Ok(serde_json::from_str(&text)?);
        }
        let retryable = status == 408 || status == 429 || status >= 500;
        if retryable && attempt < 3 {
            let wait = retry_after.unwrap_or(delay);
            // Every database a server holds shares the provider's limits; say when they bite.
            eprintln!(
                "tud: the model provider answered HTTP {status}; waiting {}s",
                wait.as_secs()
            );
            pause(wait)?;
            delay *= 2;
            continue;
        }
        bail!("LLM request failed with HTTP {status}: {text}");
    }
    unreachable!()
}
