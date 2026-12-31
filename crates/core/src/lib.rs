//! 核心对话引擎：串联 OneBot 收发、SQLite 记忆/上下文读取与大模型回复。

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use qq_agent_llm::{ChatMessage, LlmClient, LlmConfig, LlmError};
use qq_agent_onebot::{run_forward_ws, ChatType, IncomingMessage, OutgoingMessage};
use qq_agent_storage::{Database, NewMessage, StorageError};
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{info, warn};

pub const ENGINE_NAME: &str = "qq-agent-rs";

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("读取配置文件失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("解析 TOML 配置失败: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("数据库错误: {0}")]
    Storage(#[from] StorageError),
    #[error("大模型初始化或调用错误: {0}")]
    Llm(#[from] LlmError),
}

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub storage: StorageConfig,
    pub onebot: OneBotConfig,
    pub llm: LlmSectionConfig,
    pub bot: BotConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    pub db_path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OneBotConfig {
    pub ws_url: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub self_qq: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmSectionConfig {
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    pub model: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BotConfig {
    #[serde(default)]
    pub allow_groups: Vec<i64>,
    #[serde(default)]
    pub reply_all_group_messages: bool,
    #[serde(default = "default_recent_context_limit")]
    pub recent_context_limit: usize,
    #[serde(default = "default_memory_limit")]
    pub memory_limit: usize,
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
}

fn default_timeout_secs() -> u64 {
    60
}

fn default_recent_context_limit() -> usize {
    30
}

fn default_memory_limit() -> usize {
    20
}

fn default_system_prompt() -> String {
    "你是一个自然、友善、简洁的 QQ 聊天助手。".to_string()
}

impl AppConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let text = fs::read_to_string(path)?;
        let cfg: AppConfig = toml::from_str(&text)?;
        Ok(cfg)
    }
}

fn should_reply(cfg: &BotConfig, msg: &IncomingMessage) -> bool {
    match msg.chat_type {
        ChatType::Private => true,
        ChatType::Group => {
            if !cfg.allow_groups.is_empty() && !cfg.allow_groups.contains(&msg.target_id) {
                return false;
            }
            cfg.reply_all_group_messages || msg.at_me
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn build_prompt_messages(
    db: &Database,
    cfg: &BotConfig,
    msg: &IncomingMessage,
) -> Result<Vec<ChatMessage>, StorageError> {
    let mut system_parts = vec![cfg.system_prompt.clone()];

    // 注入该会话下与当前发言者最相关的记忆与标签
    let target_str = msg.user_id.to_string();
    let member_memories = db.list_memories_for_chat(
        &msg.memory_scope,
        Some(&target_str),
        cfg.memory_limit,
    )?;
    if !member_memories.is_empty() {
        let mut lines = vec![format!(
            "以下是你对当前发言者「{}」的相关记忆：",
            msg.sender_name
        )];
        for mem in member_memories {
            lines.push(format!("- [{}] {}", mem.kind, mem.content));
        }
        system_parts.push(lines.join("\n"));
    }

    let mut prompt = vec![ChatMessage {
        role: "system".to_string(),
        content: system_parts.join("\n\n"),
    }];

    // 按时间正序拼装最近 N 条聊天上下文
    let recent = db.recent_messages(&msg.chat_id, cfg.recent_context_limit)?;
    for row in recent {
        if row.content.trim().is_empty() {
            continue;
        }
        if row.sender_id == "self" {
            prompt.push(ChatMessage {
                role: "assistant".to_string(),
                content: row.content,
            });
        } else {
            prompt.push(ChatMessage {
                role: "user".to_string(),
                content: format!("{}: {}", row.sender_name, row.content),
            });
        }
    }

    Ok(prompt)
}

/// 启动主引擎：连上 OneBot v11，在 QQ 群和私聊中实时收发并保存记录到 SQLite。
pub async fn run_engine(cfg: AppConfig) -> Result<(), CoreError> {
    let db = Arc::new(Mutex::new(Database::open(&cfg.storage.db_path)?));
    let llm = Arc::new(LlmClient::new(LlmConfig {
        base_url: cfg.llm.base_url.clone(),
        api_key: cfg.llm.api_key.clone(),
        model: cfg.llm.model.clone(),
        timeout_secs: cfg.llm.timeout_secs,
    })?);

    let (incoming_tx, mut incoming_rx) = mpsc::channel::<IncomingMessage>(256);
    let (outgoing_tx, outgoing_rx) = mpsc::channel::<OutgoingMessage>(256);

    let ws_url = cfg.onebot.ws_url.clone();
    let access_token = cfg.onebot.access_token.clone();
    let self_qq = cfg.onebot.self_qq;

    tokio::spawn(async move {
        run_forward_ws(ws_url, access_token, self_qq, incoming_tx, outgoing_rx).await;
    });

    info!(
        "qq-agent-rs 引擎已启动 (db={}, model={})，按 Ctrl+C 退出",
        cfg.storage.db_path, cfg.llm.model
    );

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("收到退出信号，正在停止引擎...");
                break;
            }
            maybe_msg = incoming_rx.recv() => {
                let Some(msg) = maybe_msg else {
                    break;
                };

                // 1. 收到消息先落盘到 SQLite（WAL 模式，不卡顿）
                {
                    let guard = db.lock().expect("db mutex poisoned");
                    let source_id = format!("{}:{}:{}", msg.chat_id, msg.message_id, msg.timestamp_ms);
                    let sender_id = msg.user_id.to_string();
                    if let Err(err) = guard.insert_message(&NewMessage {
                        source_id: Some(&source_id),
                        chat_type: msg.chat_type.as_str(),
                        chat_id: &msg.chat_id,
                        sender_id: &sender_id,
                        sender_name: &msg.sender_name,
                        content: &msg.text,
                        raw_segments_json: "[]",
                        created_at: msg.timestamp_ms,
                    }) {
                        warn!("保存收到的 QQ 消息失败: {err}");
                    }
                }

                if !should_reply(&cfg.bot, &msg) {
                    continue;
                }

                info!("[{}] {}: {}", msg.chat_id, msg.sender_name, msg.text);

                // 2. 异步调用大模型，避免阻塞其他群消息接收
                let db_clone = Arc::clone(&db);
                let llm_clone = Arc::clone(&llm);
                let bot_cfg = cfg.bot.clone();
                let out_tx = outgoing_tx.clone();

                tokio::spawn(async move {
                    let prompt = {
                        let guard = db_clone.lock().expect("db mutex poisoned");
                        match build_prompt_messages(&guard, &bot_cfg, &msg) {
                            Ok(p) => p,
                            Err(err) => {
                                warn!("读取记忆或上下文失败: {err}");
                                return;
                            }
                        }
                    };

                    match llm_clone.chat_completion(&prompt).await {
                        Ok(reply) => {
                            info!(
                                "[{}] 回复 ({}t/{}t): {}",
                                msg.chat_id,
                                reply.usage.prompt_tokens,
                                reply.usage.completion_tokens,
                                reply.content
                            );
                            let _ = out_tx
                                .send(OutgoingMessage {
                                    chat_type: msg.chat_type.clone(),
                                    target_id: msg.target_id,
                                    text: reply.content.clone(),
                                })
                                .await;

                            let ts = now_ms();
                            let source_id = format!("{}:self:{ts}", msg.chat_id);
                            let guard = db_clone.lock().expect("db mutex poisoned");
                            let _ = guard.insert_message(&NewMessage {
                                source_id: Some(&source_id),
                                chat_type: msg.chat_type.as_str(),
                                chat_id: &msg.chat_id,
                                sender_id: "self",
                                sender_name: "我",
                                content: &reply.content,
                                raw_segments_json: "[]",
                                created_at: ts,
                            });
                        }
                        Err(err) => {
                            warn!("[{}] 调用大模型失败: {err}", msg.chat_id);
                        }
                    }
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_config_cleanly() {
        let example = include_str!("../../../config.example.toml");
        let cfg: AppConfig = toml::from_str(example).expect("parse example config");
        assert_eq!(cfg.storage.db_path, "data/qq-agent-rs.db");
        assert!(!cfg.bot.reply_all_group_messages);
    }

    #[test]
    fn group_reply_trigger_respects_allowlist_and_at_me() {
        let cfg = BotConfig {
            allow_groups: vec![2000000001],
            reply_all_group_messages: false,
            recent_context_limit: 30,
            memory_limit: 20,
            system_prompt: String::new(),
        };
        let mut msg = IncomingMessage {
            chat_type: ChatType::Group,
            target_id: 2000000001,
            chat_id: "group_2000000001".into(),
            memory_scope: "group:2000000001".into(),
            user_id: 1000000001,
            sender_name: "Alice".into(),
            message_id: 1,
            text: "hi".into(),
            at_me: false,
            timestamp_ms: 1000,
        };
        assert!(!should_reply(&cfg, &msg));
        msg.at_me = true;
        assert!(should_reply(&cfg, &msg));
        msg.target_id = 2000000999;
        assert!(!should_reply(&cfg, &msg));
    }
}
