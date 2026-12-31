use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;
use thiserror::Error;

pub const SCHEMA_SQL: &str = include_str!("schema.sql");

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite 错误: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("创建数据目录失败: {0}")]
    Io(#[from] std::io::Error),
}

pub struct Database {
    conn: Connection,
}

#[derive(Debug, Clone)]
pub struct NewMessage<'a> {
    pub source_id: Option<&'a str>,
    pub chat_type: &'a str,
    pub chat_id: &'a str,
    pub sender_id: &'a str,
    pub sender_name: &'a str,
    pub content: &'a str,
    pub raw_segments_json: &'a str,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageRow {
    pub id: i64,
    pub chat_type: String,
    pub chat_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryRow {
    pub id: i64,
    pub scope: String,
    pub target_id: String,
    pub kind: String,
    pub content: String,
    pub weight: f64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CharProfileRow {
    pub id: i64,
    pub entity_id: String,
    pub display_name: String,
    pub aliases_json: String,
    pub profile_json: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewKbChunk<'a> {
    pub category: &'a str,
    pub title: &'a str,
    pub file_path: &'a str,
    pub chunk_index: i64,
    pub chunk_text: &'a str,
    pub content_hash: &'a str,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KbDocRow {
    pub id: i64,
    pub category: String,
    pub title: String,
    pub file_path: String,
    pub chunk_index: i64,
    pub chunk_text: String,
    pub content_hash: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewSticker<'a> {
    pub sha256: &'a str,
    pub file_path: &'a str,
    pub tags: &'a str,
    pub file_size: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StickerRow {
    pub id: i64,
    pub sha256: String,
    pub file_path: String,
    pub tags: String,
    pub file_size: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewSession<'a> {
    pub id: &'a str,
    pub chat_id: &'a str,
    pub status: &'a str,
    pub model: &'a str,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cost: f64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub trace_json: &'a str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionRow {
    pub id: String,
    pub chat_id: String,
    pub status: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cost: f64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub trace_json: String,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LedgerSummary {
    pub total_calls: i64,
    pub ok_calls: i64,
    pub error_calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_cost: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_cost: f64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct TableStats {
    pub messages: i64,
    pub memories: i64,
    pub char_profiles: i64,
    pub kb_docs: i64,
    pub stickers: i64,
    pub sessions: i64,
}

/// 将用户输入的自由文本转为安全的 FTS5 MATCH 查询（避免标点触发语法错误）。
fn build_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

impl Database {
    /// 打开或创建磁盘 SQLite 数据库，启用 WAL 模式与外键约束并初始化表结构。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self { conn })
    }

    /// 创建内存数据库（用于单元测试）。
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self { conn })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn journal_mode(&self) -> Result<String, StorageError> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
        Ok(mode)
    }

    /// 统计核心 6 张表的当前行数。
    pub fn table_stats(&self) -> Result<TableStats, StorageError> {
        Ok(TableStats {
            messages: self.count_table("messages")?,
            memories: self.count_table("memories")?,
            char_profiles: self.count_table("char_profiles")?,
            kb_docs: self.count_table("kb_docs")?,
            stickers: self.count_table("stickers")?,
            sessions: self.count_table("sessions")?,
        })
    }

    fn count_table(&self, table: &str) -> Result<i64, StorageError> {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let count: i64 = self.conn.query_row(&sql, [], |row| row.get(0))?;
        Ok(count)
    }

    /// 幂等插入聊天消息（若 `source_id` 已存在则忽略）。
    pub fn insert_message(&self, msg: &NewMessage<'_>) -> Result<bool, StorageError> {
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO messages (
                source_id, chat_type, chat_id, sender_id, sender_name, content, raw_segments_json, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                msg.source_id,
                msg.chat_type,
                msg.chat_id,
                msg.sender_id,
                msg.sender_name,
                msg.content,
                msg.raw_segments_json,
                msg.created_at,
            ],
        )?;
        Ok(changed > 0)
    }

    /// 按时间正序返回指定会话最近的 N 条消息（用于拼装大模型上下文）。
    pub fn recent_messages(
        &self,
        chat_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, chat_type, chat_id, sender_id, sender_name, content, created_at
             FROM messages
             WHERE chat_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![chat_id, limit as i64], map_message_row)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// 查询指定会话/成员权重最高的记忆与标签（用于注入提示词）。
    pub fn list_memories_for_chat(
        &self,
        scope: &str,
        target_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRow>, StorageError> {
        let rows = match target_id {
            Some(tid) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, scope, target_id, kind, content, weight, updated_at
                     FROM memories
                     WHERE scope = ?1 AND target_id = ?2
                     ORDER BY weight DESC, updated_at DESC
                     LIMIT ?3",
                )?;
                let collected = stmt
                    .query_map(params![scope, tid, limit as i64], map_memory_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, scope, target_id, kind, content, weight, updated_at
                     FROM memories
                     WHERE scope = ?1
                     ORDER BY weight DESC, updated_at DESC
                     LIMIT ?2",
                )?;
                let collected = stmt
                    .query_map(params![scope, limit as i64], map_memory_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
        };
        Ok(rows)
    }

    /// 使用 FTS5 全文索引检索历史聊天记录；若中文子串未命中分词，自动回退 LIKE 检索。
    pub fn search_messages(
        &self,
        chat_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, StorageError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = limit as i64;

        if let Some(fts_query) = build_fts_query(trimmed) {
            let fts_hits = match chat_id {
                Some(cid) => {
                    let mut stmt = self.conn.prepare(
                        "SELECT m.id, m.chat_type, m.chat_id, m.sender_id, m.sender_name, m.content, m.created_at
                         FROM messages_fts f
                         JOIN messages m ON m.id = f.rowid
                         WHERE messages_fts MATCH ?1 AND m.chat_id = ?2
                         ORDER BY m.created_at DESC
                         LIMIT ?3",
                    )?;
                    let collected = stmt
                        .query_map(params![fts_query, cid, limit_i64], map_message_row)?
                        .collect::<Result<Vec<_>, _>>()?;
                    collected
                }
                None => {
                    let mut stmt = self.conn.prepare(
                        "SELECT m.id, m.chat_type, m.chat_id, m.sender_id, m.sender_name, m.content, m.created_at
                         FROM messages_fts f
                         JOIN messages m ON m.id = f.rowid
                         WHERE messages_fts MATCH ?1
                         ORDER BY m.created_at DESC
                         LIMIT ?2",
                    )?;
                    let collected = stmt
                        .query_map(params![fts_query, limit_i64], map_message_row)?
                        .collect::<Result<Vec<_>, _>>()?;
                    collected
                }
            };
            if !fts_hits.is_empty() {
                return Ok(fts_hits);
            }
        }

        // 中文长句在 unicode61 分词下可能未切分，自动回退子串 LIKE 匹配
        let like_pattern = format!("%{trimmed}%");
        let rows = match chat_id {
            Some(cid) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, chat_type, chat_id, sender_id, sender_name, content, created_at
                     FROM messages
                     WHERE chat_id = ?1 AND (content LIKE ?2 OR sender_name LIKE ?2)
                     ORDER BY created_at DESC
                     LIMIT ?3",
                )?;
                let collected = stmt
                    .query_map(params![cid, like_pattern, limit_i64], map_message_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, chat_type, chat_id, sender_id, sender_name, content, created_at
                     FROM messages
                     WHERE content LIKE ?1 OR sender_name LIKE ?1
                     ORDER BY created_at DESC
                     LIMIT ?2",
                )?;
                let collected = stmt
                    .query_map(params![like_pattern, limit_i64], map_message_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
        };
        Ok(rows)
    }

    // ─────────────────────── 角色簿 (char_profiles) ───────────────────────

    pub fn upsert_char_profile(
        &self,
        entity_id: &str,
        display_name: &str,
        aliases_json: &str,
        profile_json: &str,
        updated_at: i64,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO char_profiles (entity_id, display_name, aliases_json, profile_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(entity_id) DO UPDATE SET
               display_name = excluded.display_name,
               aliases_json = excluded.aliases_json,
               profile_json = excluded.profile_json,
               updated_at   = excluded.updated_at",
            params![entity_id, display_name, aliases_json, profile_json, updated_at],
        )?;
        Ok(())
    }

    pub fn get_char_profile(&self, entity_id: &str) -> Result<Option<CharProfileRow>, StorageError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, entity_id, display_name, aliases_json, profile_json, updated_at
                 FROM char_profiles
                 WHERE entity_id = ?1",
                params![entity_id],
                map_char_profile_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn search_char_profiles(
        &self,
        keyword: &str,
        limit: usize,
    ) -> Result<Vec<CharProfileRow>, StorageError> {
        let trimmed = keyword.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let pattern = format!("%{trimmed}%");
        let mut stmt = self.conn.prepare(
            "SELECT id, entity_id, display_name, aliases_json, profile_json, updated_at
             FROM char_profiles
             WHERE display_name LIKE ?1 OR aliases_json LIKE ?1 OR profile_json LIKE ?1
             ORDER BY updated_at DESC
             LIMIT ?2",
        )?;
        let collected = stmt
            .query_map(params![pattern, limit as i64], map_char_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(collected)
    }

    // ─────────────────────── 知识库 (kb_docs + kb_fts) ───────────────────────

    pub fn kb_file_hash(&self, file_path: &str) -> Result<Option<String>, StorageError> {
        let hash = self
            .conn
            .query_row(
                "SELECT content_hash FROM kb_docs WHERE file_path = ?1 LIMIT 1",
                params![file_path],
                |row| row.get(0),
            )
            .optional()?;
        Ok(hash)
    }

    /// 原子替换单个知识库文档的全部分段（触发器自动同步 kb_fts）。
    pub fn replace_kb_file_chunks(
        &self,
        file_path: &str,
        chunks: &[NewKbChunk<'_>],
    ) -> Result<usize, StorageError> {
        self.conn
            .execute("DELETE FROM kb_docs WHERE file_path = ?1", params![file_path])?;
        let mut stmt = self.conn.prepare(
            "INSERT INTO kb_docs (category, title, file_path, chunk_index, chunk_text, content_hash, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for chunk in chunks {
            stmt.execute(params![
                chunk.category,
                chunk.title,
                chunk.file_path,
                chunk.chunk_index,
                chunk.chunk_text,
                chunk.content_hash,
                chunk.updated_at,
            ])?;
        }
        Ok(chunks.len())
    }

    /// 使用 FTS5 检索知识库分段，未命中时自动回退中文 LIKE 子串检索。
    pub fn search_kb(
        &self,
        category: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<KbDocRow>, StorageError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = limit as i64;

        if let Some(fts_query) = build_fts_query(trimmed) {
            let fts_hits = match category {
                Some(cat) => {
                    let mut stmt = self.conn.prepare(
                        "SELECT d.id, d.category, d.title, d.file_path, d.chunk_index, d.chunk_text, d.content_hash, d.updated_at
                         FROM kb_fts f
                         JOIN kb_docs d ON d.id = f.rowid
                         WHERE kb_fts MATCH ?1 AND d.category = ?2
                         ORDER BY bm25(kb_fts) ASC
                         LIMIT ?3",
                    )?;
                    let collected = stmt
                        .query_map(params![fts_query, cat, limit_i64], map_kb_doc_row)?
                        .collect::<Result<Vec<_>, _>>()?;
                    collected
                }
                None => {
                    let mut stmt = self.conn.prepare(
                        "SELECT d.id, d.category, d.title, d.file_path, d.chunk_index, d.chunk_text, d.content_hash, d.updated_at
                         FROM kb_fts f
                         JOIN kb_docs d ON d.id = f.rowid
                         WHERE kb_fts MATCH ?1
                         ORDER BY bm25(kb_fts) ASC
                         LIMIT ?2",
                    )?;
                    let collected = stmt
                        .query_map(params![fts_query, limit_i64], map_kb_doc_row)?
                        .collect::<Result<Vec<_>, _>>()?;
                    collected
                }
            };
            if !fts_hits.is_empty() {
                return Ok(fts_hits);
            }
        }

        let like_pattern = format!("%{trimmed}%");
        let rows = match category {
            Some(cat) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, category, title, file_path, chunk_index, chunk_text, content_hash, updated_at
                     FROM kb_docs
                     WHERE category = ?1 AND (title LIKE ?2 OR chunk_text LIKE ?2)
                     ORDER BY updated_at DESC, chunk_index ASC
                     LIMIT ?3",
                )?;
                let collected = stmt
                    .query_map(params![cat, like_pattern, limit_i64], map_kb_doc_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, category, title, file_path, chunk_index, chunk_text, content_hash, updated_at
                     FROM kb_docs
                     WHERE title LIKE ?1 OR chunk_text LIKE ?1
                     ORDER BY updated_at DESC, chunk_index ASC
                     LIMIT ?2",
                )?;
                let collected = stmt
                    .query_map(params![like_pattern, limit_i64], map_kb_doc_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
        };
        Ok(rows)
    }

    // ─────────────────────── 统一表情包 (stickers) ───────────────────────

    pub fn upsert_sticker(&self, sticker: &NewSticker<'_>) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO stickers (sha256, file_path, tags, file_size, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(sha256) DO UPDATE SET
               file_path    = excluded.file_path,
               tags         = excluded.tags,
               file_size    = excluded.file_size,
               last_used_at = COALESCE(excluded.last_used_at, stickers.last_used_at)",
            params![
                sticker.sha256,
                sticker.file_path,
                sticker.tags,
                sticker.file_size,
                sticker.last_used_at,
            ],
        )?;
        Ok(())
    }

    pub fn search_stickers(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<StickerRow>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let terms: Vec<&str> = query
            .split_whitespace()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();

        if terms.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT id, sha256, file_path, tags, file_size, last_used_at
                 FROM stickers
                 ORDER BY COALESCE(last_used_at, 0) DESC, id DESC
                 LIMIT ?1",
            )?;
            let collected = stmt
                .query_map(params![limit as i64], map_sticker_row)?
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(collected);
        }

        let mut sql = String::from(
            "SELECT id, sha256, file_path, tags, file_size, last_used_at FROM stickers WHERE ",
        );
        let mut values: Vec<SqlValue> = Vec::with_capacity(terms.len() + 1);
        for (idx, term) in terms.iter().enumerate() {
            if idx > 0 {
                sql.push_str(" AND ");
            }
            let p = idx + 1;
            sql.push_str(&format!("(tags LIKE ?{p} OR file_path LIKE ?{p})"));
            values.push(SqlValue::Text(format!("%{term}%")));
        }
        let limit_param = terms.len() + 1;
        sql.push_str(&format!(
            " ORDER BY COALESCE(last_used_at, 0) DESC, id DESC LIMIT ?{limit_param}"
        ));
        values.push(SqlValue::Integer(limit as i64));

        let mut stmt = self.conn.prepare(&sql)?;
        let collected = stmt
            .query_map(params_from_iter(values), map_sticker_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(collected)
    }

    pub fn touch_sticker_used(&self, id: i64, ts_ms: i64) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE stickers SET last_used_at = ?1 WHERE id = ?2",
            params![ts_ms, id],
        )?;
        Ok(())
    }

    // ─────────────────────── AI 调用流水 & 账本 (sessions) ───────────────────────

    pub fn insert_session(&self, rec: &NewSession<'_>) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sessions (
                id, chat_id, status, model, prompt_tokens, completion_tokens, cost, started_at, ended_at, trace_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                rec.id,
                rec.chat_id,
                rec.status,
                rec.model,
                rec.prompt_tokens,
                rec.completion_tokens,
                rec.cost,
                rec.started_at,
                rec.ended_at,
                rec.trace_json,
            ],
        )?;
        Ok(())
    }

    /// 滚动清理过期的 AI 调用技术流水（严格只清理 `sessions` 表，绝不影响 `messages` 与 `memories`）。
    pub fn prune_sessions(
        &self,
        now_ms: i64,
        retain_days: u64,
        max_rows: usize,
    ) -> Result<usize, StorageError> {
        let mut deleted = 0usize;
        if retain_days > 0 {
            let cutoff = now_ms.saturating_sub((retain_days as i64).saturating_mul(86_400_000));
            deleted += self
                .conn
                .execute("DELETE FROM sessions WHERE started_at < ?1", params![cutoff])?;
        }
        if max_rows > 0 {
            deleted += self.conn.execute(
                "DELETE FROM sessions
                 WHERE id NOT IN (
                     SELECT id FROM sessions ORDER BY started_at DESC, rowid DESC LIMIT ?1
                 )",
                params![max_rows as i64],
            )?;
        }
        Ok(deleted)
    }

    pub fn ledger_summary(&self, since_ms: Option<i64>) -> Result<LedgerSummary, StorageError> {
        let row = match since_ms {
            Some(ts) => self.conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN status = 'ok' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status != 'ok' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(prompt_tokens), 0),
                    COALESCE(SUM(completion_tokens), 0),
                    COALESCE(SUM(cost), 0.0)
                 FROM sessions
                 WHERE started_at >= ?1",
                params![ts],
                map_ledger_summary,
            )?,
            None => self.conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN status = 'ok' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status != 'ok' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(prompt_tokens), 0),
                    COALESCE(SUM(completion_tokens), 0),
                    COALESCE(SUM(cost), 0.0)
                 FROM sessions",
                [],
                map_ledger_summary,
            )?,
        };
        Ok(row)
    }

    pub fn ledger_by_model(
        &self,
        since_ms: Option<i64>,
    ) -> Result<Vec<ModelUsageRow>, StorageError> {
        let rows = match since_ms {
            Some(ts) => {
                let mut stmt = self.conn.prepare(
                    "SELECT
                        model,
                        COUNT(*),
                        COALESCE(SUM(prompt_tokens), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        COALESCE(SUM(cost), 0.0)
                     FROM sessions
                     WHERE started_at >= ?1
                     GROUP BY model
                     ORDER BY SUM(cost) DESC, COUNT(*) DESC",
                )?;
                let collected = stmt
                    .query_map(params![ts], map_model_usage_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT
                        model,
                        COUNT(*),
                        COALESCE(SUM(prompt_tokens), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        COALESCE(SUM(cost), 0.0)
                     FROM sessions
                     GROUP BY model
                     ORDER BY SUM(cost) DESC, COUNT(*) DESC",
                )?;
                let collected = stmt
                    .query_map([], map_model_usage_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            }
        };
        Ok(rows)
    }

    // ─────────────────────── 桌面端分页浏览与管理 ───────────────────────

    pub fn list_memories_paged(
        &self,
        keyword: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<MemoryRow>, StorageError> {
        let trimmed = keyword.trim();
        let rows = if trimmed.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT id, scope, target_id, kind, content, weight, updated_at
                 FROM memories
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let collected = stmt
                .query_map(params![limit as i64, offset as i64], map_memory_row)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        } else {
            let pat = format!("%{trimmed}%");
            let mut stmt = self.conn.prepare(
                "SELECT id, scope, target_id, kind, content, weight, updated_at
                 FROM memories
                 WHERE content LIKE ?1 OR target_id LIKE ?1 OR kind LIKE ?1 OR scope LIKE ?1
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?2 OFFSET ?3",
            )?;
            let collected = stmt
                .query_map(params![pat, limit as i64, offset as i64], map_memory_row)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        };
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_memory(
        &self,
        source_id: Option<&str>,
        scope: &str,
        target_id: &str,
        kind: &str,
        content: &str,
        weight: f64,
        updated_at: i64,
    ) -> Result<bool, StorageError> {
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO memories (source_id, scope, target_id, kind, content, weight, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![source_id, scope, target_id, kind, content, weight, updated_at],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_memory(&self, id: i64) -> Result<bool, StorageError> {
        let changed = self
            .conn
            .execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn list_char_profiles_paged(
        &self,
        keyword: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<CharProfileRow>, StorageError> {
        let trimmed = keyword.trim();
        let rows = if trimmed.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT id, entity_id, display_name, aliases_json, profile_json, updated_at
                 FROM char_profiles
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let collected = stmt
                .query_map(params![limit as i64, offset as i64], map_char_profile_row)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        } else {
            let pat = format!("%{trimmed}%");
            let mut stmt = self.conn.prepare(
                "SELECT id, entity_id, display_name, aliases_json, profile_json, updated_at
                 FROM char_profiles
                 WHERE display_name LIKE ?1 OR aliases_json LIKE ?1 OR profile_json LIKE ?1
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?2 OFFSET ?3",
            )?;
            let collected = stmt
                .query_map(params![pat, limit as i64, offset as i64], map_char_profile_row)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        };
        Ok(rows)
    }

    /// 分页读取 AI 调用流水，绝不全量加载进内存。
    pub fn list_sessions_paged(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionRow>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, chat_id, status, model, prompt_tokens, completion_tokens, cost, started_at, ended_at, trace_json
             FROM sessions
             ORDER BY started_at DESC, rowid DESC
             LIMIT ?1 OFFSET ?2",
        )?;
        let collected = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    status: row.get(2)?,
                    model: row.get(3)?,
                    prompt_tokens: row.get(4)?,
                    completion_tokens: row.get(5)?,
                    cost: row.get(6)?,
                    started_at: row.get(7)?,
                    ended_at: row.get(8)?,
                    trace_json: row.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(collected)
    }
}

fn map_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: row.get(0)?,
        chat_type: row.get(1)?,
        chat_id: row.get(2)?,
        sender_id: row.get(3)?,
        sender_name: row.get(4)?,
        content: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn map_memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    Ok(MemoryRow {
        id: row.get(0)?,
        scope: row.get(1)?,
        target_id: row.get(2)?,
        kind: row.get(3)?,
        content: row.get(4)?,
        weight: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn map_char_profile_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CharProfileRow> {
    Ok(CharProfileRow {
        id: row.get(0)?,
        entity_id: row.get(1)?,
        display_name: row.get(2)?,
        aliases_json: row.get(3)?,
        profile_json: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn map_kb_doc_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KbDocRow> {
    Ok(KbDocRow {
        id: row.get(0)?,
        category: row.get(1)?,
        title: row.get(2)?,
        file_path: row.get(3)?,
        chunk_index: row.get(4)?,
        chunk_text: row.get(5)?,
        content_hash: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn map_sticker_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StickerRow> {
    Ok(StickerRow {
        id: row.get(0)?,
        sha256: row.get(1)?,
        file_path: row.get(2)?,
        tags: row.get(3)?,
        file_size: row.get(4)?,
        last_used_at: row.get(5)?,
    })
}

fn map_ledger_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<LedgerSummary> {
    Ok(LedgerSummary {
        total_calls: row.get(0)?,
        ok_calls: row.get(1)?,
        error_calls: row.get(2)?,
        prompt_tokens: row.get(3)?,
        completion_tokens: row.get(4)?,
        total_cost: row.get(5)?,
    })
}

fn map_model_usage_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelUsageRow> {
    Ok(ModelUsageRow {
        model: row.get(0)?,
        calls: row.get(1)?,
        prompt_tokens: row.get(2)?,
        completion_tokens: row.get(3)?,
        total_cost: row.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_initializes_all_core_tables() {
        let db = Database::open_in_memory().expect("open in-memory db");
        let count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table'
                   AND name IN ('messages', 'messages_fts', 'memories', 'char_profiles', 'kb_docs', 'kb_fts', 'sessions', 'stickers')",
                [],
                |row| row.get(0),
            )
            .expect("query tables");
        assert_eq!(count, 8);
    }

    #[test]
    fn insert_and_fts_search_messages_including_cjk_fallback() {
        let db = Database::open_in_memory().expect("open in-memory db");
        let msg = NewMessage {
            source_id: Some("msg-001"),
            chat_type: "group",
            chat_id: "group_2000000001",
            sender_id: "1000000001",
            sender_name: "Alice",
            content: "stardew valley 今天去星露谷钓鱼了",
            raw_segments_json: "[]",
            created_at: 1_700_000_000,
        };

        assert!(db.insert_message(&msg).expect("first insert"));
        assert!(!db.insert_message(&msg).expect("duplicate insert ignored"));

        let hits = db
            .search_messages(Some("group_2000000001"), "stardew", 10)
            .expect("fts search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].sender_name, "Alice");

        // 中文子串回退检索验证（含标点也不会触发 FTS 语法错误）
        let cjk_hits = db
            .search_messages(Some("group_2000000001"), "星露谷钓鱼", 10)
            .expect("cjk search");
        assert_eq!(cjk_hits.len(), 1);

        let recent = db
            .recent_messages("group_2000000001", 10)
            .expect("recent messages");
        assert_eq!(recent.len(), 1);
    }

    #[test]
    fn kb_replace_and_search_work_for_fts_and_cjk() {
        let db = Database::open_in_memory().unwrap();
        let chunks = vec![
            NewKbChunk {
                category: "general",
                title: "星露谷-钓鱼",
                file_path: "星露谷-钓鱼.md",
                chunk_index: 0,
                chunk_text: "春天雨天在河边可以钓到鲶鱼，适合前期赚钱。",
                content_hash: "abc123",
                updated_at: 1000,
            },
            NewKbChunk {
                category: "general",
                title: "星露谷-钓鱼",
                file_path: "星露谷-钓鱼.md",
                chunk_index: 1,
                chunk_text: "iridium rod supports bait and tackle.",
                content_hash: "abc123",
                updated_at: 1000,
            },
        ];
        assert_eq!(
            db.replace_kb_file_chunks("星露谷-钓鱼.md", &chunks).unwrap(),
            2
        );
        assert_eq!(
            db.kb_file_hash("星露谷-钓鱼.md").unwrap().as_deref(),
            Some("abc123")
        );

        let en = db.search_kb(None, "iridium tackle", 5).unwrap();
        assert_eq!(en.len(), 1);

        let zh = db.search_kb(Some("general"), "鲶鱼", 5).unwrap();
        assert_eq!(zh.len(), 1);
    }

    #[test]
    fn stickers_upsert_and_multi_keyword_search() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_sticker(&NewSticker {
            sha256: "whale-meme:001",
            file_path: "memes/001.webp",
            tags: "DeepSeek娘 摸鱼 开心",
            file_size: 0,
            last_used_at: None,
        })
        .unwrap();
        db.upsert_sticker(&NewSticker {
            sha256: "whale-meme:002",
            file_path: "memes/002.webp",
            tags: "DeepSeek娘 生气",
            file_size: 0,
            last_used_at: None,
        })
        .unwrap();

        let hits = db.search_stickers("DeepSeek娘 摸鱼", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].sha256, "whale-meme:001");
    }

    #[test]
    fn sessions_ledger_and_pruning_do_not_touch_messages() {
        let db = Database::open_in_memory().unwrap();
        db.insert_message(&NewMessage {
            source_id: Some("keep-msg"),
            chat_type: "group",
            chat_id: "group_1",
            sender_id: "100",
            sender_name: "Bob",
            content: "important memory",
            raw_segments_json: "[]",
            created_at: 1000,
        })
        .unwrap();

        let day_ms: i64 = 86_400_000;
        let now = 30 * day_ms;
        for i in 0..5 {
            db.insert_session(&NewSession {
                id: &format!("s-{i}"),
                chat_id: "group_1",
                status: "ok",
                model: "deepseek-flash",
                prompt_tokens: 1000,
                completion_tokens: 100,
                cost: 0.001,
                started_at: now - (i as i64) * 5 * day_ms,
                ended_at: Some(now - (i as i64) * 5 * day_ms + 500),
                trace_json: "{}",
            })
            .unwrap();
        }

        // 保留 14 天内且最多 2 条 -> 删掉旧的 3 条
        let pruned = db.prune_sessions(now, 14, 2).unwrap();
        assert_eq!(pruned, 3);

        let summary = db.ledger_summary(None).unwrap();
        assert_eq!(summary.total_calls, 2);
        assert_eq!(summary.prompt_tokens, 2000);

        // messages 完好无损
        let stats = db.table_stats().unwrap();
        assert_eq!(stats.messages, 1);
        assert_eq!(stats.sessions, 2);
    }

    #[test]
    fn disk_database_enables_wal_mode() {
        let path = std::env::temp_dir().join(format!(
            "qq-agent-rs-wal-test-{}.db",
            std::process::id()
        ));
        let db = Database::open(&path).expect("open disk db");
        let mode = db.journal_mode().expect("read journal_mode");
        assert_eq!(mode.to_lowercase(), "wal");
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
}
