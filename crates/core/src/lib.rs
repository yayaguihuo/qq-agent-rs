//! 核心对话引擎：串联 OneBot 收发、SQLite 记忆/知识库/角色簿上下文组装、大模型回复与 Token 账本。

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qq_agent_llm::{LlmClient, LlmConfig, LlmError};
use qq_agent_modules::context::{assemble_prompt, split_reply_bubbles, ContextInput};
use qq_agent_modules::ledger::{prune_old_sessions, record_session, ModelPricing};
use qq_agent_onebot::{run_forward_ws, ChatType, IncomingMessage, OutgoingMessage};
use qq_agent_storage::{Database, NewMessage, StorageError};
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

pub type EngineLogBuffer = Arc<Mutex<VecDeque<String>>>;

fn push_log(logs: &Option<EngineLogBuffer>, line: String) {
    if let Some(buf) = logs {
        if let Ok(mut guard) = buf.lock() {
            if guard.len() >= 200 {
                guard.pop_front();
            }
            guard.push_back(line);
        }
    }
}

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
    #[serde(default)]
    pub pricing: ModelPricing,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    pub db_path: String,
    #[serde(default = "default_retain_session_days")]
    pub retain_session_days: u64,
    #[serde(default = "default_max_session_rows")]
    pub max_session_rows: usize,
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
    pub owner_qq: i64,
    #[serde(default)]
    pub reply_all_group_messages: bool,
    #[serde(default)]
    pub trigger_keywords: Vec<String>,
    #[serde(default = "default_recent_context_limit")]
    pub recent_context_limit: usize,
    #[serde(default = "default_memory_limit")]
    pub memory_limit: usize,
    #[serde(default = "default_kb_context_limit")]
    pub kb_context_limit: usize,
    #[serde(default = "default_max_reply_bubbles")]
    pub max_reply_bubbles: usize,
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
}

fn default_retain_session_days() -> u64 {
    14
}

fn default_max_session_rows() -> usize {
    500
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

fn default_kb_context_limit() -> usize {
    2
}

fn default_max_reply_bubbles() -> usize {
    3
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

fn matches_trigger_keyword(cfg: &BotConfig, text: &str) -> bool {
    if cfg.trigger_keywords.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    cfg.trigger_keywords
        .iter()
        .any(|kw| !kw.trim().is_empty() && lower.contains(&kw.trim().to_lowercase()))
}

fn should_reply(cfg: &BotConfig, msg: &IncomingMessage) -> bool {
    match msg.chat_type {
        ChatType::Private => true,
        ChatType::Group => {
            if !cfg.allow_groups.is_empty() && !cfg.allow_groups.contains(&msg.target_id) {
                return false;
            }
            cfg.reply_all_group_messages || msg.at_me || matches_trigger_keyword(cfg, &msg.text)
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 启动主引擎（CLI 入口，监听 Ctrl+C 优雅退出）。
pub async fn run_engine(cfg: AppConfig) -> Result<(), CoreError> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(());
    });
    run_engine_with_shutdown(cfg, rx, None).await
}

/// 启动主引擎（支持外部停止信号与内存日志环缓冲，供桌面控制台与无头服务共用）。
pub async fn run_engine_with_shutdown(
    cfg: AppConfig,
    mut shutdown_rx: oneshot::Receiver<()>,
    logs: Option<EngineLogBuffer>,
) -> Result<(), CoreError> {
    let db = Arc::new(Mutex::new(Database::open(&cfg.storage.db_path)?));

    // 启动时滚动清理过期 AI 调用技术流水（严格不影响 messages 与 memories）
    {
        let guard = db.lock().expect("db mutex poisoned");
        match prune_old_sessions(
            &guard,
            now_ms(),
            cfg.storage.retain_session_days,
            cfg.storage.max_session_rows,
        ) {
            Ok(pruned) if pruned > 0 => {
                let line = format!("已自动清理过期 AI 调用流水 {pruned} 条（聊天记录与记忆完好）");
                info!("{line}");
                push_log(&logs, line);
            }
            Err(err) => warn!("清理过期调用流水失败: {err}"),
            _ => {}
        }
    }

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

    let ws_handle = tokio::spawn(async move {
        run_forward_ws(ws_url, access_token, self_qq, incoming_tx, outgoing_rx).await;
    });

    let start_line = format!(
        "qq-agent-rs 引擎已启动 (db={}, model={})",
        cfg.storage.db_path, cfg.llm.model
    );
    info!("{start_line}");
    push_log(&logs, start_line);

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                info!("收到退出信号，正在停止引擎...");
                push_log(&logs, "收到停止信号，引擎已停止".to_string());
                ws_handle.abort();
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
                    let line = format!(
                        "[{}] 忽略 (at_me={}) {}: {}",
                        msg.chat_id, msg.at_me, msg.sender_name, msg.text
                    );
                    info!("{line}");
                    push_log(&logs, line);
                    continue;
                }

                let trig_line = format!(
                    "[{}] 触发回复 (at_me={}) {}: {}",
                    msg.chat_id, msg.at_me, msg.sender_name, msg.text
                );
                info!("{trig_line}");
                push_log(&logs, trig_line);

                // 2. 异步调用大模型，避免阻塞其他群消息接收
                let db_clone = Arc::clone(&db);
                let llm_clone = Arc::clone(&llm);
                let bot_cfg = cfg.bot.clone();
                let storage_cfg = cfg.storage.clone();
                let pricing_cfg = cfg.pricing.clone();
                let model_name = cfg.llm.model.clone();
                let out_tx = outgoing_tx.clone();
                let logs_clone = logs.clone();

                tokio::spawn(async move {
                    let started_at = now_ms();
                    let sender_id_str = msg.user_id.to_string();
                    let prompt = {
                        let guard = db_clone.lock().expect("db mutex poisoned");
                        match assemble_prompt(
                            &guard,
                            &ContextInput {
                                chat_id: &msg.chat_id,
                                memory_scope: &msg.memory_scope,
                                sender_id: &sender_id_str,
                                sender_name: &msg.sender_name,
                                current_text: &msg.text,
                                system_prompt: &bot_cfg.system_prompt,
                                owner_qq: bot_cfg.owner_qq,
                                recent_context_limit: bot_cfg.recent_context_limit,
                                memory_limit: bot_cfg.memory_limit,
                                kb_limit: bot_cfg.kb_context_limit,
                            },
                        ) {
                            Ok(p) => p,
                            Err(err) => {
                                warn!("读取记忆、知识库或上下文失败: {err}");
                                return;
                            }
                        }
                    };

                    let session_id = format!("sess:{}:{}:{}", msg.chat_id, msg.message_id, started_at);

                    match llm_clone.chat_completion(&prompt).await {
                        Ok(reply) => {
                            let ended_at = now_ms();
                            let bubbles = split_reply_bubbles(&reply.content, bot_cfg.max_reply_bubbles);
                            let reply_line = format!(
                                "[{}] 回复 ({}t/{}t, {}气泡): {}",
                                msg.chat_id,
                                reply.usage.prompt_tokens,
                                reply.usage.completion_tokens,
                                bubbles.len(),
                                reply.content
                            );
                            info!("{reply_line}");
                            push_log(&logs_clone, reply_line);

                            for (idx, bubble) in bubbles.iter().enumerate() {
                                if idx > 0 {
                                    tokio::time::sleep(Duration::from_millis(350)).await;
                                }
                                let _ = out_tx
                                    .send(OutgoingMessage {
                                        chat_type: msg.chat_type.clone(),
                                        target_id: msg.target_id,
                                        text: bubble.clone(),
                                    })
                                    .await;
                            }

                            let source_id = format!("{}:self:{ended_at}", msg.chat_id);
                            let guard = db_clone.lock().expect("db mutex poisoned");
                            let _ = guard.insert_message(&NewMessage {
                                source_id: Some(&source_id),
                                chat_type: msg.chat_type.as_str(),
                                chat_id: &msg.chat_id,
                                sender_id: "self",
                                sender_name: "我",
                                content: &reply.content,
                                raw_segments_json: "[]",
                                created_at: ended_at,
                            });
                            let _ = record_session(
                                &guard,
                                &session_id,
                                &msg.chat_id,
                                "ok",
                                &model_name,
                                reply.usage.prompt_tokens.max(0) as u64,
                                reply.usage.completion_tokens.max(0) as u64,
                                started_at,
                                Some(ended_at),
                                Some(&pricing_cfg),
                                "{}",
                            );
                            let _ = prune_old_sessions(
                                &guard,
                                ended_at,
                                storage_cfg.retain_session_days,
                                storage_cfg.max_session_rows,
                            );
                        }
                        Err(err) => {
                            let ended_at = now_ms();
                            warn!("[{}] 调用大模型失败: {err}", msg.chat_id);
                            let guard = db_clone.lock().expect("db mutex poisoned");
                            let trace = format!("{{\"error\":\"{}\"}}", err.to_string().replace('"', "'"));
                            let _ = record_session(
                                &guard,
                                &session_id,
                                &msg.chat_id,
                                "error",
                                &model_name,
                                0,
                                0,
                                started_at,
                                Some(ended_at),
                                Some(&pricing_cfg),
                                &trace,
                            );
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
        assert_eq!(cfg.storage.retain_session_days, 14);
        assert_eq!(cfg.storage.max_session_rows, 500);
        assert!(!cfg.bot.reply_all_group_messages);
        assert_eq!(cfg.bot.kb_context_limit, 2);
        assert_eq!(cfg.bot.max_reply_bubbles, 3);
    }

    #[test]
    fn group_reply_trigger_respects_allowlist_and_at_me() {
        let cfg = BotConfig {
            allow_groups: vec![2000000001],
            owner_qq: 0,
            reply_all_group_messages: false,
            trigger_keywords: vec!["小鲸鱼".into(), "DeepSeek".into()],
            recent_context_limit: 30,
            memory_limit: 20,
            kb_context_limit: 2,
            max_reply_bubbles: 3,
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
        msg.text = "在吗 deepseek".into();
        assert!(should_reply(&cfg, &msg));
        msg.text = "hi".into();
        msg.at_me = true;
        assert!(should_reply(&cfg, &msg));
        msg.target_id = 2000000999;
        assert!(!should_reply(&cfg, &msg));
    }
}
