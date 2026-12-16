use crate::config::ProviderConfig;
use crate::llm::{LlmRequest, LlmResponse, Message, StopReason, ToolCall, Usage};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

pub struct OpenAiProvider {
    client: Client,
    base_url: String,
    api_key: Option<String>,
}

impl OpenAiProvider {
    pub fn new(cfg: &ProviderConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.max(10)))
            .build()
            .context("building HTTP client for OpenAI-compatible provider")?;
        Ok(Self {
            client,
            base_url: cfg.effective_base_url(),
            api_key: cfg.resolve_api_key(),
        })
    }

    pub async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let mut messages = Vec::new();
        if !req.system.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": req.system,
            }));
        }

        for msg in &req.messages {
            match msg {
                Message::User(text) => {
                    messages.push(json!({
                        "role": "user",
                        "content": text,
                    }));
                }
                Message::Assistant { text, tool_calls } => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("role".to_string(), json!("assistant"));
                    if let Some(t) = text {
                        obj.insert("content".to_string(), json!(t));
                    } else {
                        obj.insert("content".to_string(), Value::Null);
                    }
                    if !tool_calls.is_empty() {
                        let calls: Vec<Value> = tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments.to_string(),
                                    }
                                })
                            })
                            .collect();
                        obj.insert("tool_calls".to_string(), Value::Array(calls));
                    }
                    messages.push(Value::Object(obj));
                }
                Message::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_call_id,
                        "content": content,
                    }));
                }
            }
        }

        let mut payload = json!({
            "model": req.model,
            "messages": messages,
            "max_tokens": req.max_tokens,
        });
        if let Some(temp) = req.temperature {
            payload["temperature"] = json!(temp);
        }
        if !req.tools.is_empty() {
            payload["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect(),
            );
            payload["tool_choice"] = json!("auto");
        }

        let endpoint = format!("{}/chat/completions", self.base_url);
        let mut builder = self.client.post(&endpoint).json(&payload);
        if let Some(ref key) = self.api_key {
            builder = builder.bearer_auth(key);
        }

        let resp = builder
            .send()
            .await
            .with_context(|| format!("sending request to {endpoint}"))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("OpenAI-compatible API error ({status}): {body}");
        }

        let parsed: OpenAiResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing OpenAI-compatible response JSON: {body}"))?;
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("OpenAI-compatible response contained no choices"))?;

        let mut tool_calls = Vec::new();
        for (idx, tc) in choice.message.tool_calls.unwrap_or_default().into_iter().enumerate() {
            let args = match tc.function.arguments {
                Value::String(s) => serde_json::from_str(&s).unwrap_or_else(|_| json!({ "_raw": s })),
                other => other,
            };
            tool_calls.push(ToolCall {
                id: tc.id.unwrap_or_else(|| format!("call_{idx}")),
                name: tc.function.name,
                arguments: args,
            });
        }

        let stop_reason = if !tool_calls.is_empty() {
            StopReason::ToolUse
        } else {
            match choice.finish_reason.as_deref() {
                Some("stop") | None => StopReason::EndTurn,
                Some("length") => StopReason::MaxTokens,
                Some("tool_calls") => StopReason::ToolUse,
                Some(other) => StopReason::Other(other.to_string()),
            }
        };

        let text = choice
            .message
            .content
            .filter(|s| !s.trim().is_empty());

        let usage = parsed
            .usage
            .map(|u| Usage {
                input_tokens: u.prompt_tokens.unwrap_or(0),
                output_tokens: u.completion_tokens.unwrap_or(0),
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
struct OpenAiResponse {
    model: Option<String>,
    choices: Vec<OpenAiChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    finish_reason: Option<String>,
    message: OpenAiMessage,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    content: Option<String>,
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCall {
    id: Option<String>,
    function: OpenAiFunction,
}

#[derive(Debug, Deserialize)]
struct OpenAiFunction {
    name: String,
    arguments: Value,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}
