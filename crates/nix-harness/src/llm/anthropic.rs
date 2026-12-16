use crate::config::ProviderConfig;
use crate::llm::{LlmRequest, LlmResponse, Message, StopReason, ToolCall, Usage};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct AnthropicProvider {
    client: Client,
    base_url: String,
    api_key: String,
}

impl AnthropicProvider {
    pub fn new(cfg: &ProviderConfig) -> Result<Self> {
        let api_key = cfg.resolve_api_key().ok_or_else(|| {
            anyhow!(
                "Anthropic API key missing. Set {} (or configure provider.api_key_env).",
                cfg.api_key_env.as_deref().unwrap_or("ANTHROPIC_API_KEY")
            )
        })?;
        let client = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.max(10)))
            .build()
            .context("building HTTP client for Anthropic provider")?;
        Ok(Self {
            client,
            base_url: cfg.effective_base_url(),
            api_key,
        })
    }

    pub async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let mut wire_messages: Vec<Value> = Vec::new();
        let mut pending_tool_results: Vec<Value> = Vec::new();

        let flush_tool_results = |wire: &mut Vec<Value>, pending: &mut Vec<Value>| {
            if !pending.is_empty() {
                wire.push(json!({
                    "role": "user",
                    "content": std::mem::take(pending),
                }));
            }
        };

        for msg in &req.messages {
            match msg {
                Message::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } => {
                    pending_tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": content,
                        "is_error": is_error,
                    }));
                }
                Message::User(text) => {
                    flush_tool_results(&mut wire_messages, &mut pending_tool_results);
                    wire_messages.push(json!({
                        "role": "user",
                        "content": text,
                    }));
                }
                Message::Assistant { text, tool_calls } => {
                    flush_tool_results(&mut wire_messages, &mut pending_tool_results);
                    let mut blocks = Vec::new();
                    if let Some(t) = text {
                        if !t.is_empty() {
                            blocks.push(json!({
                                "type": "text",
                                "text": t,
                            }));
                        }
                    }
                    for tc in tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": tc.arguments,
                        }));
                    }
                    wire_messages.push(json!({
                        "role": "assistant",
                        "content": blocks,
                    }));
                }
            }
        }
        flush_tool_results(&mut wire_messages, &mut pending_tool_results);

        let mut payload = json!({
            "model": req.model,
            "max_tokens": req.max_tokens,
            "messages": wire_messages,
        });
        if !req.system.is_empty() {
            payload["system"] = json!(req.system);
        }
        if let Some(temp) = req.temperature {
            payload["temperature"] = json!(temp);
        }
        if !req.tools.is_empty() {
            payload["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.parameters,
                        })
                    })
                    .collect(),
            );
        }

        let endpoint = format!("{}/v1/messages", self.base_url);
        let resp = self
            .client
            .post(&endpoint)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("sending request to {endpoint}"))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Anthropic Messages API error ({status}): {body}");
        }

        let parsed: AnthropicResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing Anthropic response JSON: {body}"))?;

        let mut texts = Vec::new();
        let mut tool_calls = Vec::new();
        for block in parsed.content {
            match block.kind.as_str() {
                "text" => {
                    if let Some(t) = block.text {
                        if !t.is_empty() {
                            texts.push(t);
                        }
                    }
                }
                "tool_use" => {
                    tool_calls.push(ToolCall {
                        id: block.id.unwrap_or_default(),
                        name: block.name.unwrap_or_default(),
                        arguments: block.input.unwrap_or_else(|| json!({})),
                    });
                }
                _ => {}
            }
        }

        let stop_reason = if !tool_calls.is_empty() {
            StopReason::ToolUse
        } else {
            match parsed.stop_reason.as_deref() {
                Some("end_turn") | Some("stop_sequence") | None => StopReason::EndTurn,
                Some("tool_use") => StopReason::ToolUse,
                Some("max_tokens") => StopReason::MaxTokens,
                Some(other) => StopReason::Other(other.to_string()),
            }
        };

        let text = if texts.is_empty() {
            None
        } else {
            Some(texts.join("\n"))
        };

        let usage = parsed
            .usage
            .map(|u| Usage {
                input_tokens: u.input_tokens.unwrap_or(0),
                output_tokens: u.output_tokens.unwrap_or(0),
            })
            .unwrap_or_default();

        Ok(LlmResponse {
            text,
            tool_calls,
            usage,
            stop_reason,
            raw_model: parsed.model,
        })
    }
}

#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    model: Option<String>,
    stop_reason: Option<String>,
    content: Vec<AnthropicBlock>,
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
struct AnthropicBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
    id: Option<String>,
    name: Option<String>,
    input: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}
