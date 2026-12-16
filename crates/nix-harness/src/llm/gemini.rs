use crate::config::ProviderConfig;
use crate::llm::{LlmRequest, LlmResponse, Message, StopReason, ToolCall, Usage};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

pub struct GeminiProvider {
    client: Client,
    base_url: String,
    api_key: String,
}

impl GeminiProvider {
    pub fn new(cfg: &ProviderConfig) -> Result<Self> {
        let api_key = cfg.resolve_api_key().ok_or_else(|| {
            anyhow!(
                "Gemini API key missing. Set {} (or configure provider.api_key_env).",
                cfg.api_key_env.as_deref().unwrap_or("GEMINI_API_KEY")
            )
        })?;
        let client = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.max(10)))
            .build()
            .context("building HTTP client for Gemini provider")?;
        Ok(Self {
            client,
            base_url: cfg.effective_base_url(),
            api_key,
        })
    }

    pub async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let mut contents: Vec<Value> = Vec::new();
        let mut pending_fn_responses: Vec<Value> = Vec::new();

        let flush_fn_responses = |contents: &mut Vec<Value>, pending: &mut Vec<Value>| {
            if !pending.is_empty() {
                contents.push(json!({
                    "role": "user",
                    "parts": std::mem::take(pending),
                }));
            }
        };

        for msg in &req.messages {
            match msg {
                Message::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    pending_fn_responses.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": {
                                "output": content,
                                "is_error": is_error,
                            }
                        }
                    }));
                }
                Message::User(text) => {
                    flush_fn_responses(&mut contents, &mut pending_fn_responses);
                    contents.push(json!({
                        "role": "user",
                        "parts": [{ "text": text }],
                    }));
                }
                Message::Assistant { text, tool_calls } => {
                    flush_fn_responses(&mut contents, &mut pending_fn_responses);
                    let mut parts = Vec::new();
                    if let Some(t) = text {
                        if !t.is_empty() {
                            parts.push(json!({ "text": t }));
                        }
                    }
                    for tc in tool_calls {
                        parts.push(json!({
                            "functionCall": {
                                "name": tc.name,
                                "args": tc.arguments,
                            }
                        }));
                    }
                    contents.push(json!({
                        "role": "model",
                        "parts": parts,
                    }));
                }
            }
        }
        flush_fn_responses(&mut contents, &mut pending_fn_responses);

        let mut gen_cfg = json!({
            "maxOutputTokens": req.max_tokens,
        });
        if let Some(temp) = req.temperature {
            gen_cfg["temperature"] = json!(temp);
        }

        let mut payload = json!({
            "contents": contents,
            "generationConfig": gen_cfg,
        });
        if !req.system.is_empty() {
            payload["systemInstruction"] = json!({
                "parts": [{ "text": req.system }],
            });
        }
        if !req.tools.is_empty() {
            let decls: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": sanitize_schema_for_gemini(&t.parameters),
                    })
                })
                .collect();
            payload["tools"] = json!([{ "functionDeclarations": decls }]);
        }

        let endpoint = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base_url, req.model
        );
        let resp = self
            .client
            .post(&endpoint)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("sending request to {endpoint}"))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Gemini API error ({status}): {body}");
        }

        let parsed: GeminiResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing Gemini response JSON: {body}"))?;
        let candidate = parsed
            .candidates
            .unwrap_or_default()
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Gemini response contained no candidates"))?;

        let mut texts = Vec::new();
        let mut tool_calls = Vec::new();
        for (idx, part) in candidate
            .content
            .map(|c| c.parts)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            if let Some(t) = part.text {
                if !t.is_empty() {
                    texts.push(t);
                }
            }
            if let Some(fc) = part.function_call {
                tool_calls.push(ToolCall {
                    id: format!("gemini_call_{idx}_{}", fc.name),
                    name: fc.name,
                    arguments: fc.args.unwrap_or_else(|| json!({})),
                });
            }
        }

        let stop_reason = if !tool_calls.is_empty() {
            StopReason::ToolUse
        } else {
            match candidate.finish_reason.as_deref() {
                Some("STOP") | None => StopReason::EndTurn,
                Some("MAX_TOKENS") => StopReason::MaxTokens,
                Some(other) => StopReason::Other(other.to_string()),
            }
        };

        let text = if texts.is_empty() {
            None
        } else {
            Some(texts.join("\n"))
        };

        let usage = parsed
            .usage_metadata
            .map(|u| Usage {
                input_tokens: u.prompt_token_count.unwrap_or(0),
                output_tokens: u.candidates_token_count.unwrap_or(0),
            })
            .unwrap_or_default();

        Ok(LlmResponse {
            text,
            tool_calls,
            usage,
            stop_reason,
            raw_model: Some(req.model.clone()),
        })
    }
}

/// Gemini's OpenAPI schema subset rejects `$schema` and `additionalProperties`.
fn sanitize_schema_for_gemini(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if k == "$schema" || k == "additionalProperties" {
                    continue;
                }
                out.insert(k.clone(), sanitize_schema_for_gemini(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_schema_for_gemini).collect()),
        other => other.clone(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    usage_metadata: Option<GeminiUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    finish_reason: Option<String>,
    content: Option<GeminiContent>,
}

#[derive(Debug, Deserialize)]
struct GeminiContent {
    #[serde(default)]
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    text: Option<String>,
    function_call: Option<GeminiFunctionCall>,
}

#[derive(Debug, Deserialize)]
struct GeminiFunctionCall {
    name: String,
    args: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsage {
    prompt_token_count: Option<u64>,
    candidates_token_count: Option<u64>,
}
