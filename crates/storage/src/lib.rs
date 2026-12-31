use std::path::Path;

use rusqlite::{params, Connection};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRow {
    pub id: i64,
    pub chat_type: String,
    pub chat_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRow {
    pub id: i64,
    pub scope: String,
    pub target_id: String,
    pub kind: String,
    pub content: String,
    pub weight: f64,
    pub updated_at: i64,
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

    /// 使用 FTS5 全文索引检索历史聊天记录。
    pub fn search_messages(
        &self,
        chat_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, StorageError> {
        let limit = limit as i64;
        let rows = match chat_id {
            Some(cid) => {
                let mut stmt = self.conn.prepare(
                    "SELECT m.id, m.chat_type, m.chat_id, m.sender_id, m.sender_name, m.content, m.created_at
                     FROM messages_fts f
                     JOIN messages m ON m.id = f.rowid
                     WHERE messages_fts MATCH ?1 AND m.chat_id = ?2
                     ORDER BY m.created_at DESC
                     LIMIT ?3",
                )?;
                let mapped = stmt.query_map(params![query, cid, limit], map_message_row)?;
                mapped.collect::<Result<Vec<_>, _>>()?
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
                let mapped = stmt.query_map(params![query, limit], map_message_row)?;
                mapped.collect::<Result<Vec<_>, _>>()?
            }
        };
        Ok(rows)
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
    fn insert_and_fts_search_messages_are_idempotent() {
        let db = Database::open_in_memory().expect("open in-memory db");
        let msg = NewMessage {
            source_id: Some("msg-001"),
            chat_type: "group",
            chat_id: "group_2000000001",
            sender_id: "1000000001",
            sender_name: "Alice",
            content: "stardew valley farm harvest update",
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

        let recent = db
            .recent_messages("group_2000000001", 10)
            .expect("recent messages");
        assert_eq!(recent.len(), 1);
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
