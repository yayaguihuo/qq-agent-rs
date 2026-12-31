//! 隔离扩展宿主（Phase 4 实现：MCP Client 与外部子进程技能桥接）。

pub const ISOLATION_MODES: &[&str] = &["mcp-stdio", "mcp-sse", "subprocess"];
