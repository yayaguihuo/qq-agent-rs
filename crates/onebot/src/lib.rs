//! OneBot v11 WebSocket 协议适配层（兼容 NapCat / Lagrange / LLOneBot / SnowLuma）。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

pub const PROTOCOL_VERSION: &str = "OneBot v11";

#[derive(Debug, Error)]
pub enum OneBotError {
    #[error("无效的 WebSocket 地址: {0}")]
    InvalidRequest(String),
    #[error("WebSocket 连接失败: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatType {
    Group,
    Private,
}

impl ChatType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChatType::Group => "group",
            ChatType::Private => "private",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMessage {
    pub chat_type: ChatType,
    pub target_id: i64,
    pub chat_id: String,
    pub memory_scope: String,
    pub user_id: i64,
    pub sender_name: String,
    pub message_id: i64,
    pub text: String,
    pub image_urls: Vec<String>,
    pub reply_to_id: Option<i64>,
    pub at_me: bool,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone)]
pub struct OutgoingMessage {
    pub chat_type: ChatType,
    pub target_id: i64,
    pub text: String,
    pub image_file: Option<String>,
    pub reply_to_id: Option<i64>,
}

impl OutgoingMessage {
    pub fn text(chat_type: ChatType, target_id: i64, text: impl Into<String>) -> Self {
        Self {
            chat_type,
            target_id,
            text: text.into(),
            image_file: None,
            reply_to_id: None,
        }
    }

    pub fn image(chat_type: ChatType, target_id: i64, file: impl Into<String>) -> Self {
        Self {
            chat_type,
            target_id,
            text: String::new(),
            image_file: Some(file.into()),
            reply_to_id: None,
        }
    }
}

/// 解析 OneBot v11 收到的 JSON 事件；非聊天消息或机器人自身消息返回 `None`。
pub fn parse_incoming_event(raw: &str, configured_self_qq: i64) -> Option<IncomingMessage> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.get("post_type")?.as_str()? != "message" {
        return None;
    }

    let self_id = v
        .get("self_id")
        .and_then(|x| x.as_i64())
        .unwrap_or(configured_self_qq);
    let user_id = v.get("user_id")?.as_i64()?;
    if self_id > 0 && user_id == self_id {
        return None;
    }

    let msg_type = v.get("message_type")?.as_str()?;
    let (chat_type, target_id, chat_id, memory_scope) = match msg_type {
        "group" => {
            let gid = v.get("group_id")?.as_i64()?;
            (
                ChatType::Group,
                gid,
                format!("group_{gid}"),
                format!("group:{gid}"),
            )
        }
        "private" => (
            ChatType::Private,
            user_id,
            format!("private_{user_id}"),
            format!("private:{user_id}"),
        ),
        _ => return None,
    };

    let sender = v.get("sender");
    let sender_name = sender
        .and_then(|s| s.get("card").and_then(|x| x.as_str()))
        .filter(|s| !s.trim().is_empty())
        .or_else(|| sender.and_then(|s| s.get("nickname").and_then(|x| x.as_str())))
        .unwrap_or("群友")
        .to_string();

    let message_id = v.get("message_id").and_then(|x| x.as_i64()).unwrap_or(0);
    let time_sec = v.get("time").and_then(|x| x.as_i64()).unwrap_or(0);
    let timestamp_ms = if time_sec > 1_000_000_000_000 {
        time_sec
    } else {
        time_sec * 1000
    };

    let (text, image_urls, reply_to_id, at_me) = extract_segments(&v, self_id);
    if text.trim().is_empty() && image_urls.is_empty() && !at_me {
        return None;
    }

    Some(IncomingMessage {
        chat_type,
        target_id,
        chat_id,
        memory_scope,
        user_id,
        sender_name,
        message_id,
        text: text.trim().to_string(),
        image_urls,
        reply_to_id,
        at_me,
        timestamp_ms,
    })
}

fn extract_segments(v: &Value, self_id: i64) -> (String, Vec<String>, Option<i64>, bool) {
    let mut at_me = false;
    let mut image_urls = Vec::new();
    let mut reply_to_id = None;
    let self_str = self_id.to_string();

    if let Some(arr) = v.get("message").and_then(|m| m.as_array()) {
        let mut parts = Vec::new();
        for seg in arr {
            let seg_type = seg.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let data = seg.get("data");
            match seg_type {
                "text" => {
                    if let Some(t) = data.and_then(|d| d.get("text")).and_then(|x| x.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                "at" => {
                    if let Some(qq) = data.and_then(|d| d.get("qq")) {
                        let qq_str = match qq {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => String::new(),
                        };
                        if self_id > 0 && qq_str == self_str {
                            at_me = true;
                        }
                    }
                }
                "image" => {
                    let url = data
                        .and_then(|d| d.get("url").or_else(|| d.get("file")))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim();
                    if !url.is_empty() {
                        image_urls.push(url.to_string());
                    }
                    parts.push("[图片]".to_string());
                }
                "reply" => {
                    if let Some(id_val) = data.and_then(|d| d.get("id")) {
                        reply_to_id = match id_val {
                            Value::Number(n) => n.as_i64(),
                            Value::String(s) => s.parse::<i64>().ok(),
                            _ => None,
                        };
                    }
                }
                _ => {}
            }
        }
        return (parts.join(""), image_urls, reply_to_id, at_me);
    }

    let raw = v
        .get("raw_message")
        .or_else(|| v.get("message"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if self_id > 0 && raw.contains(&format!("[CQ:at,qq={self_str}")) {
        at_me = true;
    }
    (raw.to_string(), image_urls, reply_to_id, at_me)
}

/// 构造 OneBot v11 发送群消息/私聊消息的 JSON 请求（支持纯文本、图片/表情包与引用回复）。
pub fn build_send_action(msg: &OutgoingMessage) -> String {
    let message_payload: Value = if msg.image_file.is_some() || msg.reply_to_id.is_some() {
        let mut segs = Vec::new();
        if let Some(rid) = msg.reply_to_id {
            segs.push(json!({ "type": "reply", "data": { "id": rid.to_string() } }));
        }
        if !msg.text.trim().is_empty() {
            segs.push(json!({ "type": "text", "data": { "text": msg.text } }));
        }
        if let Some(file) = &msg.image_file {
            segs.push(json!({ "type": "image", "data": { "file": file } }));
        }
        Value::Array(segs)
    } else {
        Value::String(msg.text.clone())
    };

    match msg.chat_type {
        ChatType::Group => json!({
            "action": "send_group_msg",
            "params": {
                "group_id": msg.target_id,
                "message": message_payload,
            }
        })
        .to_string(),
        ChatType::Private => json!({
            "action": "send_private_msg",
            "params": {
                "user_id": msg.target_id,
                "message": message_payload,
            }
        })
        .to_string(),
    }
}

/// 持久运行正向 WebSocket 客户端，断线后自动重连。
pub async fn run_forward_ws(
    ws_url: String,
    access_token: String,
    self_qq: i64,
    incoming_tx: mpsc::Sender<IncomingMessage>,
    mut outgoing_rx: mpsc::Receiver<OutgoingMessage>,
) {
    let mut backoff_secs = 2u64;

    loop {
        let mut req = match ws_url.clone().into_client_request() {
            Ok(r) => r,
            Err(err) => {
                warn!("OneBot WS 地址无效 ({ws_url}): {err}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        if !access_token.trim().is_empty() {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", access_token.trim())) {
                req.headers_mut().insert("Authorization", val);
            }
        }

        info!("正在连接 OneBot v11 WebSocket: {ws_url}");
        match tokio_tungstenite::connect_async(req).await {
            Ok((ws_stream, _)) => {
                info!("已连接 OneBot v11 协议端");
                backoff_secs = 2;
                let (mut writer, mut reader) = ws_stream.split();

                loop {
                    tokio::select! {
                        maybe_msg = reader.next() => {
                            match maybe_msg {
                                Some(Ok(WsMessage::Text(text))) => {
                                    if let Some(parsed) = parse_incoming_event(&text, self_qq) {
                                        if incoming_tx.send(parsed).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                Some(Ok(WsMessage::Ping(payload))) => {
                                    let _ = writer.send(WsMessage::Pong(payload)).await;
                                }
                                Some(Ok(WsMessage::Close(_))) | None => {
                                    warn!("OneBot WebSocket 连接已关闭，准备重连...");
                                    break;
                                }
                                Some(Err(err)) => {
                                    warn!("OneBot WebSocket 读取错误: {err}，准备重连...");
                                    break;
                                }
                                _ => {}
                            }
                        }
                        maybe_out = outgoing_rx.recv() => {
                            match maybe_out {
                                Some(out) => {
                                    let payload = build_send_action(&out);
                                    if let Err(err) = writer.send(WsMessage::Text(payload)).await {
                                        warn!("发送 QQ 消息失败: {err}");
                                        break;
                                    }
                                }
                                None => return,
                            }
                        }
                    }
                }
            }
            Err(err) => {
                warn!("连接 OneBot 失败: {err}，{backoff_secs} 秒后重试...");
            }
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_group_segment_message_with_at_me_and_image() {
        let raw = r#"{
            "post_type": "message",
            "message_type": "group",
            "self_id": 1000000000,
            "group_id": 2000000001,
            "user_id": 1000000002,
            "message_id": 42,
            "time": 1700000000,
            "sender": { "card": "测试群友", "nickname": "nick" },
            "message": [
                { "type": "reply", "data": { "id": "41" } },
                { "type": "at", "data": { "qq": "1000000000" } },
                { "type": "text", "data": { "text": " 看看这张图 " } },
                { "type": "image", "data": { "file": "demo.png" } }
            ]
        }"#;
        let msg = parse_incoming_event(raw, 1000000000).expect("should parse");
        assert_eq!(msg.chat_type, ChatType::Group);
        assert_eq!(msg.chat_id, "group_2000000001");
        assert_eq!(msg.memory_scope, "group:2000000001");
        assert_eq!(msg.sender_name, "测试群友");
        assert_eq!(msg.text, "看看这张图 [图片]");
        assert_eq!(msg.image_urls, vec!["demo.png"]);
        assert_eq!(msg.reply_to_id, Some(41));
        assert!(msg.at_me);
    }

    #[test]
    fn ignores_self_messages() {
        let raw = r#"{
            "post_type": "message",
            "message_type": "private",
            "self_id": 1000000000,
            "user_id": 1000000000,
            "raw_message": "self echo"
        }"#;
        assert!(parse_incoming_event(raw, 1000000000).is_none());
    }

    #[test]
    fn builds_valid_send_group_text_and_image_actions() {
        let text_payload = build_send_action(&OutgoingMessage::text(
            ChatType::Group,
            2000000001,
            "收到！",
        ));
        let parsed: Value = serde_json::from_str(&text_payload).unwrap();
        assert_eq!(parsed["action"], "send_group_msg");
        assert_eq!(parsed["params"]["group_id"], 2000000001);
        assert_eq!(parsed["params"]["message"], "收到！");

        let img_payload = build_send_action(&OutgoingMessage::image(
            ChatType::Group,
            2000000001,
            "memes/001.webp",
        ));
        let parsed_img: Value = serde_json::from_str(&img_payload).unwrap();
        assert_eq!(parsed_img["params"]["message"][0]["type"], "image");
        assert_eq!(
            parsed_img["params"]["message"][0]["data"]["file"],
            "memes/001.webp"
        );
    }
}
