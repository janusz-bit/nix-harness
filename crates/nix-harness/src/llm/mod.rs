pub mod anthropic;
pub mod gemini;
pub mod openai;

use crate::config::{ProviderConfig, ProviderKind};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    User(String),
    Assistant {
        text: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    ToolResult {
        tool_call_id: String,
        name: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    pub raw_model: Option<String>,
}

pub enum ProviderClient {
    OpenAi(openai::OpenAiProvider),
    Anthropic(anthropic::AnthropicProvider),
    Gemini(gemini::GeminiProvider),
}

impl ProviderClient {
    pub fn from_config(cfg: &ProviderConfig) -> Result<Self> {
        match cfg.kind {
            ProviderKind::OpenAi => Ok(Self::OpenAi(openai::OpenAiProvider::new(cfg)?)),
            ProviderKind::Anthropic => Ok(Self::Anthropic(anthropic::AnthropicProvider::new(cfg)?)),
            ProviderKind::Gemini => Ok(Self::Gemini(gemini::GeminiProvider::new(cfg)?)),
        }
    }

    pub fn provider_name(&self) -> &'static str {
        match self {
            Self::OpenAi(_) => "openai",
            Self::Anthropic(_) => "anthropic",
            Self::Gemini(_) => "gemini",
        }
    }

    pub async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        match self {
            Self::OpenAi(p) => p.complete(req).await,
            Self::Anthropic(p) => p.complete(req).await,
            Self::Gemini(p) => p.complete(req).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http_server(
        response_body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdrs = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdrs.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    let expected = content_len.unwrap_or(0);
                    if buf.len() >= he + expected {
                        break;
                    }
                }
            }
            let raw_req = String::from_utf8_lossy(&buf).into_owned();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            raw_req
        });
        (format!("http://{addr}"), handle)
    }

    fn sample_request(model: &str) -> LlmRequest {
        LlmRequest {
            model: model.to_string(),
            system: "You are a Nix agent.".to_string(),
            messages: vec![Message::User("Run uname -a".to_string())],
            tools: vec![ToolDef {
                name: "exec".to_string(),
                description: "Execute command in sandbox".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" }
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }),
            }],
            max_tokens: 512,
            temperature: Some(0.0),
        }
    }

    #[tokio::test]
    async fn openai_provider_parses_tool_calls() {
        let body = json!({
            "id": "chatcmpl-1",
            "model": "mimo-v2.6:latest",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "exec",
                            "arguments": "{\"command\":\"uname -a\"}"
                        }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 50, "completion_tokens": 18 }
        })
        .to_string();

        let (base_url, srv) = spawn_mock_http_server(body).await;
        let cfg = ProviderConfig {
            kind: ProviderKind::OpenAi,
            model: "mimo-v2.6:latest".to_string(),
            base_url: Some(format!("{base_url}/v1")),
            api_key_env: None,
            max_tokens: 512,
            temperature: Some(0.0),
            timeout_secs: 10,
        };
        let client = ProviderClient::from_config(&cfg).unwrap();
        let resp = client.complete(&sample_request("mimo-v2.6:latest")).await.unwrap();
        let raw_req = srv.await.unwrap();

        assert!(raw_req.starts_with("POST /v1/chat/completions"));
        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "exec");
        assert_eq!(resp.tool_calls[0].arguments["command"], "uname -a");
        assert_eq!(resp.usage.input_tokens, 50);
        assert_eq!(resp.usage.output_tokens, 18);
    }

    #[tokio::test]
    async fn anthropic_provider_parses_tool_use_and_headers() {
        let body = json!({
            "id": "msg_1",
            "model": "claude-sonnet-4-20250514",
            "stop_reason": "tool_use",
            "content": [
                { "type": "text", "text": "Checking kernel." },
                { "type": "tool_use", "id": "toolu_123", "name": "exec", "input": { "command": "uname -a" } }
            ],
            "usage": { "input_tokens": 77, "output_tokens": 23 }
        })
        .to_string();

        let (base_url, srv) = spawn_mock_http_server(body).await;
        std::env::set_var("TEST_ANTHROPIC_KEY_NH", "test-ant-key");
        let cfg = ProviderConfig {
            kind: ProviderKind::Anthropic,
            model: "claude-sonnet-4-20250514".to_string(),
            base_url: Some(base_url),
            api_key_env: Some("TEST_ANTHROPIC_KEY_NH".to_string()),
            max_tokens: 512,
            temperature: Some(0.0),
            timeout_secs: 10,
        };
        let client = ProviderClient::from_config(&cfg).unwrap();
        let resp = client.complete(&sample_request("claude-sonnet-4-20250514")).await.unwrap();
        let raw_req = srv.await.unwrap();

        assert!(raw_req.starts_with("POST /v1/messages"));
        assert!(raw_req.to_ascii_lowercase().contains("x-api-key: test-ant-key"));
        assert!(raw_req.to_ascii_lowercase().contains("anthropic-version: 2023-06-01"));
        assert_eq!(resp.text.as_deref(), Some("Checking kernel."));
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "toolu_123");
        assert_eq!(resp.tool_calls[0].arguments["command"], "uname -a");
    }

    #[tokio::test]
    async fn gemini_provider_parses_function_call_and_sanitizes_schema() {
        let body = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": {
                    "role": "model",
                    "parts": [
                        { "functionCall": { "name": "exec", "args": { "command": "uname -a" } } }
                    ]
                }
            }],
            "usageMetadata": { "promptTokenCount": 44, "candidatesTokenCount": 12 }
        })
        .to_string();

        let (base_url, srv) = spawn_mock_http_server(body).await;
        std::env::set_var("TEST_GEMINI_KEY_NH", "test-gem-key");
        let cfg = ProviderConfig {
            kind: ProviderKind::Gemini,
            model: "gemini-2.5-flash".to_string(),
            base_url: Some(base_url),
            api_key_env: Some("TEST_GEMINI_KEY_NH".to_string()),
            max_tokens: 512,
            temperature: Some(0.0),
            timeout_secs: 10,
        };
        let client = ProviderClient::from_config(&cfg).unwrap();
        let resp = client.complete(&sample_request("gemini-2.5-flash")).await.unwrap();
        let raw_req = srv.await.unwrap();

        assert!(raw_req.starts_with("POST /v1beta/models/gemini-2.5-flash:generateContent"));
        assert!(raw_req.to_ascii_lowercase().contains("x-goog-api-key: test-gem-key"));
        // Verify unsupported JSON Schema fields were stripped for Gemini
        assert!(!raw_req.contains("additionalProperties"));
        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "exec");
        assert_eq!(resp.tool_calls[0].arguments["command"], "uname -a");
        assert_eq!(resp.usage.input_tokens, 44);
        assert_eq!(resp.usage.output_tokens, 12);
    }
}
