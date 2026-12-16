use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Default maximum captured bytes per output stream (stdout / stderr).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Default per-command execution timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// Wire request envelope sent from host to guest over virtio-serial / socket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostMessage {
    pub id: u64,
    pub op: HostOp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostOp {
    Ping,
    Exec(ExecRequest),
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecRequest {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Additional `/nix/store/.../bin` directories prepended to PATH inside the guest.
    #[serde(default)]
    pub path_prepend: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_max_output_bytes() -> usize {
    DEFAULT_MAX_OUTPUT_BYTES
}

/// Wire response envelope sent from guest back to host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuestMessage {
    pub id: u64,
    pub response: GuestResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GuestResponse {
    Ready(GuestInfo),
    Pong(GuestInfo),
    ExecResult(ExecResult),
    ShuttingDown,
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuestInfo {
    pub kernel_release: String,
    pub hostname: String,
    pub uid: u32,
    pub workspace: String,
    pub nix_store_ro: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Encode any protocol message into a single NDJSON line terminated by `\n`.
pub fn encode_line<T: Serialize>(msg: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    Ok(line)
}

/// Decode a single NDJSON line into a protocol message.
pub fn decode_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_exec_request_and_response() {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let req = HostMessage {
            id: 42,
            op: HostOp::Exec(ExecRequest {
                command: "echo hello".to_string(),
                cwd: Some("/workspace".to_string()),
                env,
                path_prepend: vec!["/nix/store/abc-jq/bin".to_string()],
                timeout_ms: 5_000,
                max_output_bytes: 1024,
            }),
        };

        let encoded = encode_line(&req).unwrap();
        assert!(encoded.ends_with('\n'));
        let decoded: HostMessage = decode_line(&encoded).unwrap();
        assert_eq!(req, decoded);

        let resp = GuestMessage {
            id: 42,
            response: GuestResponse::ExecResult(ExecResult {
                exit_code: 0,
                stdout: "hello\n".to_string(),
                stderr: String::new(),
                duration_ms: 12,
                timed_out: false,
                truncated: false,
            }),
        };
        let encoded_resp = encode_line(&resp).unwrap();
        let decoded_resp: GuestMessage = decode_line(&encoded_resp).unwrap();
        assert_eq!(resp, decoded_resp);
    }
}
