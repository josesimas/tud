//! A scripted provider for deterministic agent tests.

use std::cell::RefCell;
use std::collections::VecDeque;

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::{Block, Message, Provider, Response, StopReason, ToolDef, Usage};

/// Replays one canned turn per request. Each turn is a list of `(tool name, input)` calls.
pub struct Scripted {
    turns: RefCell<VecDeque<Vec<(String, Value)>>>,
    /// Every request's messages, for assertions on what the agent sent back.
    pub seen: RefCell<Vec<Vec<Message>>>,
    /// Every request's system prompt, in its blocks.
    pub systems: RefCell<Vec<Vec<String>>>,
}

impl Scripted {
    pub fn new(turns: Vec<Vec<(&str, Value)>>) -> Self {
        Scripted {
            turns: RefCell::new(
                turns
                    .into_iter()
                    .map(|t| t.into_iter().map(|(n, v)| (n.to_string(), v)).collect())
                    .collect(),
            ),
            seen: RefCell::new(Vec::new()),
            systems: RefCell::new(Vec::new()),
        }
    }
}

impl Provider for Scripted {
    fn complete(
        &self,
        system: &[String],
        messages: &[Message],
        _tools: &[ToolDef],
    ) -> Result<Response> {
        self.systems.borrow_mut().push(system.to_vec());
        self.seen.borrow_mut().push(messages.to_vec());
        let turn = self
            .turns
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| anyhow!("script exhausted"))?;
        let n = self.seen.borrow().len();
        let content = turn
            .into_iter()
            .enumerate()
            .map(|(i, (name, input))| Block::ToolUse {
                id: format!("t{n}_{i}"),
                name,
                input,
            })
            .collect();
        Ok(Response {
            content,
            stop: StopReason::ToolUse,
            // The same for every turn, so tests can count.
            usage: Usage {
                input_tokens: 100,
                cached_input_tokens: 50,
                cache_write_input_tokens: 0,
                output_tokens: 10,
            },
        })
    }
}
