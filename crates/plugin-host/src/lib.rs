//! 隔离扩展宿主（Phase 4）：
//! - 独立子进程技能执行器（带 stdin/stdout 管道、超时熔断与 `kill_on_drop` 防僵尸进程）
//! - MCP stdio (JSON-RPC 2.0) 客户端（支持 `initialize` / `tools/list` / `tools/call`）

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub const ISOLATION_MODES: &[&str] = &["mcp-stdio", "mcp-sse", "subprocess"];

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("启动外部插件进程失败: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("插件执行超时（超过 {0} ms），已强制熔断")]
    Timeout(u64),
    #[error("MCP JSON-RPC 编解码错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("MCP 协议错误: {0}")]
    Protocol(String),
}

// ─────────────────────── 1. 独立子进程技能执行器 ───────────────────────

#[derive(Debug, Clone)]
pub struct SubprocessSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub stdin_payload: Option<String>,
    pub timeout_ms: u64,
}

impl SubprocessSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: BTreeMap::new(),
            stdin_payload: None,
            timeout_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubprocessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: u64,
}

/// 在隔离的子进程中执行外部技能，支持输入数据透传与超时自动熔断。
pub async fn run_subprocess_skill(spec: &SubprocessSpec) -> Result<SubprocessOutput, PluginError> {
    let start = Instant::now();
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdin(if spec.stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(dir) = &spec.cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn()?;
    if let Some(payload) = &spec.stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.shutdown().await?;
        }
    }

    let timeout_ms = spec.timeout_ms.max(50);
    let output = match tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        child.wait_with_output(),
    )
    .await
    {
        Ok(res) => res?,
        Err(_) => return Err(PluginError::Timeout(timeout_ms)),
    };

    Ok(SubprocessOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

// ─────────────────────── 2. MCP stdio (JSON-RPC 2.0) 客户端 ───────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema", default)]
    pub input_schema: Value,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    #[allow(dead_code)]
    id: Option<Value>,
    result: Option<Value>,
    error: Option<JsonRpcErrorObj>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcErrorObj {
    code: i64,
    message: String,
}

pub struct McpStdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: AtomicU64,
    timeout_ms: u64,
}

impl McpStdioClient {
    /// 启动一个 MCP stdio 服务进程并自动完成 `initialize` 握手。
    pub async fn spawn_and_initialize(
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<Self, PluginError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| PluginError::Protocol("无法获取 MCP 子进程 stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PluginError::Protocol("无法获取 MCP 子进程 stdout".into()))?;

        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: AtomicU64::new(1),
            timeout_ms: timeout_ms.max(100),
        };

        let _ = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "qq-agent-rs",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
            .await?;

        client
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(client)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), PluginError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;

        let mut resp_line = String::new();
        let read_fut = self.stdout.read_line(&mut resp_line);
        let bytes = tokio::time::timeout(Duration::from_millis(self.timeout_ms), read_fut)
            .await
            .map_err(|_| PluginError::Timeout(self.timeout_ms))??;
        if bytes == 0 {
            return Err(PluginError::Protocol("MCP 服务端已关闭连接".into()));
        }

        parse_jsonrpc_result(&resp_line)
    }

    /// 获取 MCP Server 暴露的工具列表。
    pub async fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, PluginError> {
        let result = self.request("tools/list", json!({})).await?;
        parse_tools_list(&result)
    }

    /// 调用指定 MCP 工具并返回原始结果对象。
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, PluginError> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
        )
        .await
    }

    /// 优雅终止 MCP 子进程。
    pub async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }
}

pub fn parse_jsonrpc_result(raw_line: &str) -> Result<Value, PluginError> {
    let parsed: JsonRpcResponse = serde_json::from_str(raw_line.trim())?;
    if let Some(err) = parsed.error {
        return Err(PluginError::Protocol(format!(
            "code {}: {}",
            err.code, err.message
        )));
    }
    parsed
        .result
        .ok_or_else(|| PluginError::Protocol("响应缺少 result 字段".into()))
}

pub fn parse_tools_list(result: &Value) -> Result<Vec<McpToolInfo>, PluginError> {
    let tools_val = result
        .get("tools")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let tools: Vec<McpToolInfo> = serde_json::from_value(tools_val)?;
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_two_isolated_subprocess_skills_cleanly() {
        // 技能 1：独立输出技能
        #[cfg(windows)]
        let spec1 = SubprocessSpec::new("cmd", vec!["/C".into(), "echo skill-one-ok".into()]);
        #[cfg(not(windows))]
        let spec1 = SubprocessSpec::new("sh", vec!["-c".into(), "echo skill-one-ok".into()]);

        let out1 = run_subprocess_skill(&spec1).await.expect("skill 1");
        assert_eq!(out1.exit_code, 0);
        assert_eq!(out1.stdout, "skill-one-ok");

        // 技能 2：通过 stdin 传递参数并独立处理的技能
        #[cfg(windows)]
        let mut spec2 = SubprocessSpec::new(
            "powershell",
            vec![
                "-NoProfile".into(),
                "-Command".into(),
                "$in = [Console]::In.ReadToEnd().Trim(); Write-Output \"echo:$in\"".into(),
            ],
        );
        #[cfg(not(windows))]
        let mut spec2 = SubprocessSpec::new(
            "sh",
            vec!["-c".into(), "read line; echo \"echo:$line\"".into()],
        );
        spec2.stdin_payload = Some("hello-plugin\n".into());

        let out2 = run_subprocess_skill(&spec2).await.expect("skill 2");
        assert_eq!(out2.exit_code, 0);
        assert_eq!(out2.stdout, "echo:hello-plugin");
    }

    #[tokio::test]
    async fn enforces_timeout_circuit_breaker() {
        #[cfg(windows)]
        let mut spec = SubprocessSpec::new(
            "powershell",
            vec!["-NoProfile".into(), "-Command".into(), "Start-Sleep -Seconds 5".into()],
        );
        #[cfg(not(windows))]
        let mut spec = SubprocessSpec::new("sh", vec!["-c".into(), "sleep 5".into()]);

        spec.timeout_ms = 150;
        let err = run_subprocess_skill(&spec)
            .await
            .expect_err("must time out");
        assert!(matches!(err, PluginError::Timeout(150)));
    }

    #[test]
    fn parses_mcp_jsonrpc_tools_list() {
        let raw = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"weather","description":"query weather","inputSchema":{"type":"object"}}]}}"#;
        let res = parse_jsonrpc_result(raw).unwrap();
        let tools = parse_tools_list(&res).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "weather");
        assert_eq!(tools[0].description, "query weather");
    }
}
