//! 原生核心功能模块：
//! - `context`: 上下文、记忆、角色簿、主人识别、知识库/翻旧账注入、字符预算保护与短气泡拆分
//! - `history`: FTS5 聊天记录“翻旧账”检索
//! - `kb`: 知识库 FTS5 检索与安全截断
//! - `stickers`: 统一表情包检索
//! - `ledger`: SQLite Token/费用账本与滚动清理（与记忆库严格隔离）
//! - `safety`: 群聊冷却防刷屏、静音名单、翻旧账触发词解析与 `[sticker:...]` 标签提取

pub mod context {
    use qq_agent_llm::ChatMessage;
    use qq_agent_storage::{Database, StorageError};

    use crate::{history, kb};

    pub struct ContextInput<'a> {
        pub chat_id: &'a str,
        pub memory_scope: &'a str,
        pub sender_id: &'a str,
        pub sender_name: &'a str,
        pub current_text: &'a str,
        pub system_prompt: &'a str,
        pub owner_qq: i64,
        pub recent_context_limit: usize,
        pub memory_limit: usize,
        pub kb_limit: usize,
        pub history_query: Option<&'a str>,
        pub enable_stickers: bool,
        pub max_context_chars: usize,
    }

    /// 拼装发往大模型的完整消息列表（人设 + 主人标识 + 角色簿 + 记忆 + 知识库 + 翻旧账 + 近期聊天记录 + 长度护栏）。
    pub fn assemble_prompt(
        db: &Database,
        input: &ContextInput<'_>,
    ) -> Result<Vec<ChatMessage>, StorageError> {
        let mut system_parts = vec![input.system_prompt.to_string()];

        if input.owner_qq != 0 && input.sender_id == input.owner_qq.to_string() {
            system_parts.push(format!(
                "身份提示：当前发言者「{}」是你的主人。",
                input.sender_name
            ));
        }

        if input.enable_stickers {
            system_parts.push(
                "表情包提示：如果回复适合配一张表情包，可以在回复末尾附加一个 `[sticker:简短情绪词]`（例如 `[sticker:开心]`），系统会自动匹配表情图发送；不适合时不要加。"
                    .to_string(),
            );
        }

        // 角色簿注入：优先按 entity_id 精确查找，再按昵称模糊查找
        let profile = match db.get_char_profile(input.sender_id)? {
            Some(p) => Some(p),
            None => db
                .search_char_profiles(input.sender_name, 1)?
                .into_iter()
                .next(),
        };
        if let Some(p) = profile {
            let work = serde_json::from_str::<serde_json::Value>(&p.profile_json)
                .ok()
                .and_then(|v| v.get("work").and_then(|w| w.as_str()).map(String::from))
                .unwrap_or_default();
            if !work.is_empty() {
                system_parts.push(format!("角色簿参考：{}（出处：{}）", p.display_name, work));
            } else if !p.display_name.is_empty() {
                system_parts.push(format!("角色簿参考：{}", p.display_name));
            }
        }

        // 成员记忆注入
        if input.memory_limit > 0 {
            let member_memories = db.list_memories_for_chat(
                input.memory_scope,
                Some(input.sender_id),
                input.memory_limit,
            )?;
            if !member_memories.is_empty() {
                let mut lines = vec![format!(
                    "以下是你对当前发言者「{}」的相关记忆：",
                    input.sender_name
                )];
                for mem in member_memories {
                    lines.push(format!("- [{}] {}", mem.kind, mem.content));
                }
                system_parts.push(lines.join("\n"));
            }
        }

        // 翻旧账：当用户显式要求查历史记录时，使用 FTS5 注入相关历史发言
        if let Some(hq) = input.history_query {
            let hits = history::search_history(db, Some(input.chat_id), hq, 5)?;
            if !hits.is_empty() {
                let mut lines = vec![format!("翻旧账检索「{hq}」命中的本群历史记录：")];
                for row in hits {
                    let snippet = kb::truncate_chars(&row.content.replace('\n', " "), 120);
                    lines.push(format!("- {}: {}", row.sender_name, snippet));
                }
                system_parts.push(lines.join("\n"));
            }
        }

        // 知识库检索注入（仅当当前发言长度 >= 2 字符时触发，避免单字噪声）
        if input.kb_limit > 0 && input.current_text.trim().chars().count() >= 2 {
            let kb_hits = kb::search_knowledge(db, None, input.current_text, input.kb_limit)?;
            if !kb_hits.is_empty() {
                let mut lines = vec!["参考知识库片段：".to_string()];
                for hit in kb_hits {
                    let snippet = kb::truncate_chars(&hit.chunk_text, 280);
                    lines.push(format!("- [{} / {}] {}", hit.category, hit.title, snippet));
                }
                system_parts.push(lines.join("\n"));
            }
        }

        let system_content = system_parts.join("\n\n");
        let mut used_chars = system_content.chars().count();
        let budget = input.max_context_chars.max(2000);

        let recent = db.recent_messages(input.chat_id, input.recent_context_limit)?;
        let mut recent_msgs = Vec::new();
        // 从最新消息倒序吃预算，确保最近对话永不被截断（context-guard）
        for row in recent.into_iter().rev() {
            if row.content.trim().is_empty() {
                continue;
            }
            let msg = if row.sender_id == "self" {
                ChatMessage {
                    role: "assistant".to_string(),
                    content: row.content,
                }
            } else {
                ChatMessage {
                    role: "user".to_string(),
                    content: format!("{}: {}", row.sender_name, row.content),
                }
            };
            let len = msg.content.chars().count();
            if !recent_msgs.is_empty() && used_chars + len > budget {
                break;
            }
            used_chars += len;
            recent_msgs.push(msg);
        }
        recent_msgs.reverse();

        let mut prompt = Vec::with_capacity(1 + recent_msgs.len());
        prompt.push(ChatMessage {
            role: "system".to_string(),
            content: system_content,
        });
        prompt.extend(recent_msgs);
        Ok(prompt)
    }

    /// 将多段落回复（按空行分隔）拆分为多条短气泡，避免 QQ 群内刷出大段文字。
    pub fn split_reply_bubbles(text: &str, max_bubbles: usize) -> Vec<String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if max_bubbles <= 1 {
            return vec![trimmed.to_string()];
        }

        let normalized = trimmed.replace("\r\n", "\n");
        let parts: Vec<String> = normalized
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();

        if parts.len() <= max_bubbles {
            return parts;
        }

        let mut out = parts[..max_bubbles - 1].to_vec();
        out.push(parts[max_bubbles - 1..].join("\n\n"));
        out
    }
}

pub mod safety {
    use std::collections::{HashMap, HashSet};

    /// 按会话记录冷却时间，防止高频消息引发刷屏或费用飙升。
    #[derive(Debug, Default)]
    pub struct CooldownTracker {
        last_reply_ms: HashMap<String, i64>,
    }

    impl CooldownTracker {
        pub fn allow_and_touch(&mut self, chat_id: &str, now_ms: i64, cooldown_secs: u64) -> bool {
            if cooldown_secs == 0 {
                return true;
            }
            let min_gap = (cooldown_secs as i64).saturating_mul(1000);
            if let Some(&prev) = self.last_reply_ms.get(chat_id) {
                if now_ms.saturating_sub(prev) < min_gap {
                    return false;
                }
            }
            self.last_reply_ms.insert(chat_id.to_string(), now_ms);
            true
        }
    }

    /// 静态配置 + 运行时 `/mute`、`/unmute` 静音名单。
    #[derive(Debug, Default)]
    pub struct MuteRegistry {
        static_groups: HashSet<i64>,
        static_users: HashSet<i64>,
        runtime_muted_chats: HashSet<String>,
    }

    impl MuteRegistry {
        pub fn new(mute_groups: &[i64], mute_users: &[i64]) -> Self {
            Self {
                static_groups: mute_groups.iter().copied().collect(),
                static_users: mute_users.iter().copied().collect(),
                runtime_muted_chats: HashSet::new(),
            }
        }

        pub fn is_muted(&self, chat_id: &str, target_id: i64, user_id: i64) -> bool {
            self.static_groups.contains(&target_id)
                || self.static_users.contains(&user_id)
                || self.runtime_muted_chats.contains(chat_id)
        }

        pub fn mute_chat(&mut self, chat_id: &str) {
            self.runtime_muted_chats.insert(chat_id.to_string());
        }

        pub fn unmute_chat(&mut self, chat_id: &str) {
            self.runtime_muted_chats.remove(chat_id);
        }
    }

    /// 从大模型输出中提取 `[sticker:关键词]` 或 `[表情:关键词]`，并返回清理后的正文。
    pub fn extract_sticker_directive(reply: &str) -> (String, Option<String>) {
        for prefix in ["[sticker:", "[表情:"] {
            if let Some(start) = reply.find(prefix) {
                let after = &reply[start + prefix.len()..];
                if let Some(end_rel) = after.find(']') {
                    let kw = after[..end_rel].trim().to_string();
                    let mut cleaned = String::with_capacity(reply.len());
                    cleaned.push_str(&reply[..start]);
                    cleaned.push_str(&after[end_rel + 1..]);
                    let cleaned = cleaned.trim().to_string();
                    return (cleaned, if kw.is_empty() { None } else { Some(kw) });
                }
            }
        }
        (reply.trim().to_string(), None)
    }

    /// 识别群聊中的“翻旧账”查询指令，返回待检索的关键词。
    pub fn extract_history_query(text: &str) -> Option<String> {
        let trimmed = text.trim();
        for prefix in ["/查 ", "翻旧账 ", "查记录 ", "查一下以前 "] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let kw = rest.trim();
                if !kw.is_empty() {
                    return Some(kw.to_string());
                }
            }
        }
        None
    }
}

pub mod history {
    use qq_agent_storage::{Database, MessageRow, StorageError};

    pub fn search_history(
        db: &Database,
        chat_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, StorageError> {
        db.search_messages(chat_id, query, limit)
    }
}

pub mod kb {
    use qq_agent_storage::{Database, KbDocRow, StorageError};

    pub fn search_knowledge(
        db: &Database,
        category: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<KbDocRow>, StorageError> {
        db.search_kb(category, query, limit)
    }

    /// UTF-8 安全的按字符数截断（不会在中文字符中间切开导致 panic）。
    pub fn truncate_chars(s: &str, max_chars: usize) -> String {
        let mut iter = s.chars();
        let taken: String = iter.by_ref().take(max_chars).collect();
        if iter.next().is_some() {
            format!("{taken}...")
        } else {
            taken
        }
    }
}

pub mod stickers {
    use qq_agent_storage::{Database, StickerRow, StorageError};

    pub fn search_stickers(
        db: &Database,
        query: &str,
        limit: usize,
    ) -> Result<Vec<StickerRow>, StorageError> {
        db.search_stickers(query, limit)
    }
}

pub mod ledger {
    use qq_agent_storage::{
        Database, LedgerSummary, ModelUsageRow, NewSession, StorageError,
    };
    use serde::Deserialize;

    #[derive(Debug, Default, Clone, Deserialize)]
    pub struct ModelPricing {
        /// 每百万输入 token 价格（USD 或自定义币种，默认按内置模型表估算）
        #[serde(default)]
        pub prompt_per_1m: f64,
        /// 每百万输出 token 价格
        #[serde(default)]
        pub completion_per_1m: f64,
    }

    /// 根据模型名与自定义价格估算单次调用成本。
    pub fn estimate_cost(
        model: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        custom: Option<&ModelPricing>,
    ) -> f64 {
        let (in_rate, out_rate) = match custom {
            Some(p) if p.prompt_per_1m > 0.0 || p.completion_per_1m > 0.0 => {
                (p.prompt_per_1m, p.completion_per_1m)
            }
            _ => default_model_rates(model),
        };
        (prompt_tokens as f64 / 1_000_000.0) * in_rate
            + (completion_tokens as f64 / 1_000_000.0) * out_rate
    }

    fn default_model_rates(model: &str) -> (f64, f64) {
        let lower = model.to_lowercase();
        if lower.contains("deepseek-reasoner") || lower.contains("r1") {
            (0.55, 2.19)
        } else if lower.contains("deepseek") {
            (0.27, 1.10)
        } else if lower.contains("gpt-4o-mini") {
            (0.15, 0.60)
        } else if lower.contains("gpt-4o") {
            (2.50, 10.00)
        } else if lower.contains("claude") {
            (3.00, 15.00)
        } else {
            (0.20, 0.80)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_session(
        db: &Database,
        id: &str,
        chat_id: &str,
        status: &str,
        model: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        started_at: i64,
        ended_at: Option<i64>,
        pricing: Option<&ModelPricing>,
        trace_json: &str,
    ) -> Result<f64, StorageError> {
        let cost = estimate_cost(model, prompt_tokens, completion_tokens, pricing);
        db.insert_session(&NewSession {
            id,
            chat_id,
            status,
            model,
            prompt_tokens: prompt_tokens as i64,
            completion_tokens: completion_tokens as i64,
            cost,
            started_at,
            ended_at,
            trace_json,
        })?;
        Ok(cost)
    }

    pub fn prune_old_sessions(
        db: &Database,
        now_ms: i64,
        retain_days: u64,
        max_rows: usize,
    ) -> Result<usize, StorageError> {
        db.prune_sessions(now_ms, retain_days, max_rows)
    }

    pub fn get_summary(db: &Database, since_ms: Option<i64>) -> Result<LedgerSummary, StorageError> {
        db.ledger_summary(since_ms)
    }

    pub fn get_by_model(
        db: &Database,
        since_ms: Option<i64>,
    ) -> Result<Vec<ModelUsageRow>, StorageError> {
        db.ledger_by_model(since_ms)
    }
}

#[cfg(test)]
mod tests {
    use qq_agent_storage::{Database, NewKbChunk, NewMessage};

    use super::*;

    #[test]
    fn split_reply_bubbles_respects_max_bubbles() {
        let text = "第一句\n\n第二句\n\n第三句\n\n第四句";
        let bubbles = context::split_reply_bubbles(text, 3);
        assert_eq!(bubbles.len(), 3);
        assert_eq!(bubbles[0], "第一句");
        assert_eq!(bubbles[1], "第二句");
        assert_eq!(bubbles[2], "第三句\n\n第四句");
    }

    #[test]
    fn assemble_prompt_injects_owner_kb_history_and_recent_messages() {
        let db = Database::open_in_memory().unwrap();
        db.replace_kb_file_chunks(
            "星露谷-钓鱼.md",
            &[NewKbChunk {
                category: "general",
                title: "星露谷-钓鱼",
                file_path: "星露谷-钓鱼.md",
                chunk_index: 0,
                chunk_text: "雨天河边钓鲶鱼收益很高",
                content_hash: "h1",
                updated_at: 100,
            }],
        )
        .unwrap();
        db.insert_message(&NewMessage {
            source_id: Some("m1"),
            chat_type: "group",
            chat_id: "group_1",
            sender_id: "42",
            sender_name: "Boss",
            content: "鲶鱼怎么钓",
            raw_segments_json: "[]",
            created_at: 1000,
        })
        .unwrap();

        let prompt = context::assemble_prompt(
            &db,
            &context::ContextInput {
                chat_id: "group_1",
                memory_scope: "group:1",
                sender_id: "42",
                sender_name: "Boss",
                current_text: "鲶鱼",
                system_prompt: "你是小鲸鱼",
                owner_qq: 42,
                recent_context_limit: 10,
                memory_limit: 5,
                kb_limit: 2,
                history_query: Some("鲶鱼"),
                enable_stickers: true,
                max_context_chars: 12000,
            },
        )
        .unwrap();

        assert_eq!(prompt.len(), 2);
        assert!(prompt[0].content.contains("是你的主人"));
        assert!(prompt[0].content.contains("星露谷-钓鱼"));
        assert!(prompt[0].content.contains("翻旧账检索"));
        assert!(prompt[0].content.contains("[sticker:"));
        assert_eq!(prompt[1].content, "Boss: 鲶鱼怎么钓");
    }

    #[test]
    fn safety_cooldown_mute_and_sticker_directive() {
        let mut cd = safety::CooldownTracker::default();
        assert!(cd.allow_and_touch("group_1", 10_000, 3));
        assert!(!cd.allow_and_touch("group_1", 12_000, 3));
        assert!(cd.allow_and_touch("group_1", 13_500, 3));

        let mut mute = safety::MuteRegistry::new(&[999], &[888]);
        assert!(mute.is_muted("group_999", 999, 1));
        assert!(mute.is_muted("group_1", 1, 888));
        assert!(!mute.is_muted("group_1", 1, 2));
        mute.mute_chat("group_1");
        assert!(mute.is_muted("group_1", 1, 2));
        mute.unmute_chat("group_1");
        assert!(!mute.is_muted("group_1", 1, 2));

        let (clean, kw) = safety::extract_sticker_directive("收到啦！ [sticker:开心]");
        assert_eq!(clean, "收到啦！");
        assert_eq!(kw.as_deref(), Some("开心"));

        assert_eq!(
            safety::extract_history_query("/查 星露谷").as_deref(),
            Some("星露谷")
        );
    }

    #[test]
    fn ledger_estimates_and_records_cost() {
        let db = Database::open_in_memory().unwrap();
        let cost = ledger::record_session(
            &db,
            "sess-1",
            "group_1",
            "ok",
            "deepseek-flash",
            1_000_000,
            1_000_000,
            10_000,
            Some(11_000),
            None,
            "{}",
        )
        .unwrap();
        assert!((cost - 1.37).abs() < 1e-6);

        let summary = ledger::get_summary(&db, None).unwrap();
        assert_eq!(summary.total_calls, 1);
        assert_eq!(summary.ok_calls, 1);
        assert!((summary.total_cost - 1.37).abs() < 1e-6);
    }
}
