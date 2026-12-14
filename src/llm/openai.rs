//! OpenAI-compatible chat completions (Ollama, llama.cpp server, vLLM, OpenAI, ...).

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::{Block, Message, Provider, Response, Role, StopReason, ToolDef, Usage};
use crate::config::{LlmConfig, ProviderKind};

pub struct OpenAi {
    cfg: LlmConfig,
    key: Option<String>,
    agent: ureq::Agent,
}

impl OpenAi {
    pub fn new(cfg: LlmConfig, key: Option<String>) -> Self {
        OpenAi {
            cfg,
            key,
            agent: super::http_agent(),
        }
    }

    fn body(&self, system: &[String], messages: &[Message], tools: &[ToolDef]) -> Value {
        // One system message: these providers cache a repeated prefix by themselves.
        let mut msgs = vec![json!({"role": "system", "content": system.join("\n\n")})];
        for m in messages {
            msgs.extend(message_json(m));
        }
        json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "messages": msgs,
            "tools": tools.iter().map(|t| json!({
                "type": "function",
                "function": {"name": t.name, "description": t.description, "parameters": t.schema},
            })).collect::<Vec<_>>(),
        })
    }
}

impl Provider for OpenAi {
    fn complete(
        &self,
        system: &[String],
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<Response> {
        let url = format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        );
        let mut headers: Vec<(&str, String)> = self
            .key
            .iter()
            .map(|k| ("authorization", format!("Bearer {k}")))
            .collect();
        if self.cfg.provider == ProviderKind::Openrouter {
            // Optional app attribution shown on openrouter.ai.
            headers.push(("http-referer", "https://github.com/josesimas/tud".into()));
            headers.push(("x-openrouter-title", "TUD".into()));
        }
        let resp = super::post_json(
            &self.agent,
            &url,
            &headers,
            &self.body(system, messages, tools),
        )?;
        parse_response(&resp)
    }
}

/// One provider-neutral message can become several chat messages (one per tool result).
fn message_json(m: &Message) -> Vec<Value> {
    match m.role {
        Role::User => {
            let mut out = Vec::new();
            let mut text = String::new();
            for b in &m.content {
                match b {
                    Block::Text(t) => text.push_str(t),
                    Block::ToolResult {
                        id,
                        content,
                        is_error,
                    } => {
                        let content = if *is_error {
                            format!("ERROR: {content}")
                        } else {
                            content.clone()
                        };
                        out.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
                    }
                    _ => {}
                }
            }
            if !text.is_empty() {
                out.push(json!({"role": "user", "content": text}));
            }
            out
        }
        Role::Assistant => {
            let text: String = m
                .content
                .iter()
                .filter_map(|b| {
                    if let Block::Text(t) = b {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            let calls: Vec<Value> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => Some(json!({
                        "id": id, "type": "function",
                        "function": {"name": name, "arguments": input.to_string()},
                    })),
                    _ => None,
                })
                .collect();
            let mut msg = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { text.into() }});
            if !calls.is_empty() {
                msg["tool_calls"] = calls.into();
            }
            vec![msg]
        }
    }
}

fn parse_response(v: &Value) -> Result<Response> {
    let choice = &v["choices"][0];
    if choice.is_null() {
        bail!("unexpected response: {v}");
    }
    let msg = &choice["message"];
    let mut content = Vec::new();
    if let Some(t) = msg["content"].as_str()
        && !t.trim().is_empty()
    {
        content.push(Block::Text(t.to_string()));
    }
    for (i, call) in msg["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let args = call["function"]["arguments"].as_str().unwrap_or("{}");
        let input = serde_json::from_str(args).unwrap_or_else(|_| json!({ "_unparsed": args }));
        content.push(Block::ToolUse {
            id: call["id"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| format!("call_{i}")),
            name: call["function"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            input,
        });
    }
    let has_tools = content.iter().any(|b| matches!(b, Block::ToolUse { .. }));
    let stop = match choice["finish_reason"].as_str() {
        _ if has_tools => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal,
        Some("stop") => StopReason::EndTurn,
        _ => StopReason::Other,
    };
    // `prompt_tokens` includes what came from the cache.
    let cached = v["usage"]["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);
    let usage = Usage {
        input_tokens: v["usage"]["prompt_tokens"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(cached),
        cached_input_tokens: cached,
        cache_write_input_tokens: 0,
        output_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
    };
    Ok(Response {
        content,
        stop,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_results_become_tool_messages() {
        let m = Message {
            role: Role::User,
            content: vec![
                Block::ToolResult {
                    id: "a".into(),
                    content: "1".into(),
                    is_error: false,
                },
                Block::ToolResult {
                    id: "b".into(),
                    content: "x".into(),
                    is_error: true,
                },
            ],
        };
        let out = message_json(&m);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["role"], "tool");
        assert_eq!(out[1]["content"], "ERROR: x");
    }

    #[test]
    fn parses_tool_calls() {
        let r = parse_response(
            &json!({"choices": [{"finish_reason": "tool_calls", "message": {
                "content": null,
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "reply", "arguments": "{\"message\":\"hi\"}"}}]
            }}]}),
        )
        .unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(
            r.content[0],
            Block::ToolUse {
                id: "c1".into(),
                name: "reply".into(),
                input: json!({"message": "hi"})
            }
        );
    }
}
