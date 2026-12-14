//! Claude Messages API over raw HTTP.

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::{Block, Message, Provider, Response, Role, StopReason, ToolDef, Usage};
use crate::config::LlmConfig;

pub(super) const API_VERSION: &str = "2023-06-01";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

pub struct Anthropic {
    cfg: LlmConfig,
    key: String,
    agent: ureq::Agent,
}

impl Anthropic {
    pub fn new(cfg: LlmConfig, key: String) -> Self {
        Anthropic {
            cfg,
            key,
            agent: super::http_agent(),
        }
    }

    fn body(&self, system: &[String], messages: &[Message], tools: &[ToolDef]) -> Value {
        // A breakpoint after each block of the system prompt, so the tools and the blocks before
        // a change are read from the cache: the first block is the same for every app, the
        // next for one app, the next until the schema changes. At most three, since the
        // automatic breakpoint on the growing history (top-level) takes the fourth of four.
        let system: Vec<Value> = system
            .iter()
            .filter(|b| !b.trim().is_empty())
            .enumerate()
            .map(|(i, text)| match i < 3 {
                true => {
                    json!({"type": "text", "text": text, "cache_control": {"type": "ephemeral"}})
                }
                false => json!({"type": "text", "text": text}),
            })
            .collect();
        let mut body = json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "cache_control": {"type": "ephemeral"},
            "system": system,
            "messages": messages.iter().map(message_json).collect::<Vec<_>>(),
            "tools": tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.schema,
            })).collect::<Vec<_>>(),
        });
        if let Some(effort) = &self.cfg.effort {
            body["output_config"] = json!({"effort": effort});
        }
        if self.cfg.fallbacks {
            body["fallbacks"] = json!("default");
        }
        body
    }
}

impl Provider for Anthropic {
    fn complete(
        &self,
        system: &[String],
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<Response> {
        let url = format!("{}/v1/messages", self.cfg.base_url.trim_end_matches('/'));
        let mut headers = vec![
            ("x-api-key", self.key.clone()),
            ("anthropic-version", API_VERSION.to_string()),
        ];
        if self.cfg.fallbacks {
            headers.push(("anthropic-beta", FALLBACK_BETA.to_string()));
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

fn message_json(m: &Message) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content: Vec<Value> = m
        .content
        .iter()
        .map(|b| match b {
            Block::Text(t) => json!({"type": "text", "text": t}),
            Block::ToolUse { id, name, input } => {
                json!({"type": "tool_use", "id": id, "name": name, "input": input})
            }
            Block::ToolResult {
                id,
                content,
                is_error,
            } => json!({
                "type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error,
            }),
            Block::Opaque(v) => v.clone(),
        })
        .collect();
    json!({"role": role, "content": content})
}

fn parse_response(v: &Value) -> Result<Response> {
    let stop = match v["stop_reason"].as_str() {
        Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("refusal") => StopReason::Refusal,
        _ => StopReason::Other,
    };
    if stop == StopReason::Refusal {
        let category = v["stop_details"]["category"]
            .as_str()
            .unwrap_or("unspecified");
        bail!("the model declined this request (refusal category: {category})");
    }
    let Some(blocks) = v["content"].as_array() else {
        bail!("unexpected response: {v}");
    };
    let content = blocks
        .iter()
        .map(|b| match b["type"].as_str() {
            Some("text") => Block::Text(b["text"].as_str().unwrap_or_default().to_string()),
            Some("tool_use") => Block::ToolUse {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                name: b["name"].as_str().unwrap_or_default().to_string(),
                input: b["input"].clone(),
            },
            _ => Block::Opaque(b.clone()),
        })
        .collect();
    // Reads from the cache are priced apart; writes to it count as input.
    let usage = Usage {
        input_tokens: v["usage"]["input_tokens"].as_u64().unwrap_or(0)
            + v["usage"]["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or(0),
        cached_input_tokens: v["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0),
        cache_write_input_tokens: v["usage"]["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or(0),
        output_tokens: v["usage"]["output_tokens"].as_u64().unwrap_or(0),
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
    use crate::config::{LlmConfig, ProviderKind};

    #[test]
    fn request_shape() {
        let a = Anthropic::new(LlmConfig::defaults(ProviderKind::Anthropic), "k".into());
        let tools = [ToolDef {
            name: "reply",
            description: "d",
            schema: json!({"type": "object"}),
        }];
        let msgs = [
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Opaque(json!({"type": "thinking", "thinking": "", "signature": "s"})),
                    Block::ToolUse {
                        id: "t1".into(),
                        name: "reply".into(),
                        input: json!({}),
                    },
                ],
            },
        ];
        let b = a.body(&["sys".into(), "db".into(), String::new()], &msgs, &tools);
        assert_eq!(
            b["system"].as_array().unwrap().len(),
            2,
            "an empty block is left out"
        );
        assert_eq!(b["system"][1]["text"], "db");
        assert_eq!(b["system"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["cache_control"]["type"], "ephemeral");
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["fallbacks"], "default");
        assert_eq!(b["output_config"]["effort"], "medium");
        assert_eq!(b["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(
            b["messages"][1]["content"][0]["signature"], "s",
            "thinking kept verbatim"
        );
        assert!(b.get("tool_choice").is_none());
    }

    #[test]
    fn parses_tool_use_and_refusal() {
        let r = parse_response(&json!({
            "stop_reason": "tool_use",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "x"},
                {"type": "tool_use", "id": "t", "name": "reply", "input": {"message": "ok"}}
            ],
            "usage": {"input_tokens": 3, "output_tokens": 4}
        }))
        .unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert!(matches!(r.content[0], Block::Opaque(_)));
        assert!(matches!(&r.content[1], Block::ToolUse { name, .. } if name == "reply"));
        let r = parse_response(&json!({
            "stop_reason": "end_turn", "content": [],
            "usage": {"input_tokens": 3, "cache_creation_input_tokens": 5,
                      "cache_read_input_tokens": 700, "output_tokens": 4}
        }))
        .unwrap();
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 8,
                cached_input_tokens: 700,
                cache_write_input_tokens: 5,
                output_tokens: 4
            }
        );
        let e = parse_response(&json!({"stop_reason": "refusal", "content": [],
            "stop_details": {"category": "cyber"}}));
        assert!(e.unwrap_err().to_string().contains("cyber"));
    }
}
