-- qq-agent-rs SQLite 初始建表脚本（WAL + FTS5）
-- 设计原则：聊天记录(messages)、记忆(memories) 与 AI 调用流水(sessions) 严格解耦。

-- 1. 完整群/私聊消息历史（替代原版 data-v05/messages/*.json）
CREATE TABLE IF NOT EXISTS messages (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    source_id         TEXT UNIQUE,
    chat_type         TEXT NOT NULL CHECK (chat_type IN ('group', 'private')),
    chat_id           TEXT NOT NULL,
    sender_id         TEXT NOT NULL,
    sender_name       TEXT NOT NULL DEFAULT '',
    content           TEXT NOT NULL DEFAULT '',
    raw_segments_json TEXT NOT NULL DEFAULT '[]',
    created_at        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_chat_time
    ON messages (chat_id, created_at DESC);

-- 全文检索表（使用 unicode61 分词器，后续可在 Rust 侧补充中文 bi-gram 优化）
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    content,
    sender_name,
    content='messages',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS trg_messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts (rowid, content, sender_name)
    VALUES (new.id, new.content, new.sender_name);
END;

CREATE TRIGGER IF NOT EXISTS trg_messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, content, sender_name)
    VALUES ('delete', old.id, old.content, old.sender_name);
END;

CREATE TRIGGER IF NOT EXISTS trg_messages_au AFTER UPDATE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, content, sender_name)
    VALUES ('delete', old.id, old.content, old.sender_name);
    INSERT INTO messages_fts (rowid, content, sender_name)
    VALUES (new.id, new.content, new.sender_name);
END;

-- 2. 核心记忆表（兼容 memory-plus / long-memory / relations）
CREATE TABLE IF NOT EXISTS memories (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    source_id   TEXT UNIQUE,
    scope       TEXT NOT NULL,
    target_id   TEXT NOT NULL DEFAULT '',
    kind        TEXT NOT NULL,
    content     TEXT NOT NULL,
    weight      REAL NOT NULL DEFAULT 1.0,
    updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_memories_scope_target_kind
    ON memories (scope, target_id, kind);

-- 3. 角色簿与成员别名（兼容 char-book / member-aliases）
CREATE TABLE IF NOT EXISTS char_profiles (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    entity_id     TEXT NOT NULL UNIQUE,
    display_name  TEXT NOT NULL,
    aliases_json  TEXT NOT NULL DEFAULT '[]',
    profile_json  TEXT NOT NULL DEFAULT '{}',
    updated_at    INTEGER NOT NULL
);

-- 4. 知识库文档分段（兼容 knowledge-base，按 content_hash 增量更新）
CREATE TABLE IF NOT EXISTS kb_docs (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    category     TEXT NOT NULL DEFAULT '',
    title        TEXT NOT NULL,
    file_path    TEXT NOT NULL,
    chunk_index  INTEGER NOT NULL DEFAULT 0,
    chunk_text   TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    updated_at   INTEGER NOT NULL,
    UNIQUE (file_path, chunk_index)
);

CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
    title,
    chunk_text,
    content='kb_docs',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS trg_kb_docs_ai AFTER INSERT ON kb_docs BEGIN
    INSERT INTO kb_fts (rowid, title, chunk_text)
    VALUES (new.id, new.title, new.chunk_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_kb_docs_ad AFTER DELETE ON kb_docs BEGIN
    INSERT INTO kb_fts (kb_fts, rowid, title, chunk_text)
    VALUES ('delete', old.id, old.title, old.chunk_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_kb_docs_au AFTER UPDATE ON kb_docs BEGIN
    INSERT INTO kb_fts (kb_fts, rowid, title, chunk_text)
    VALUES ('delete', old.id, old.title, old.chunk_text);
    INSERT INTO kb_fts (rowid, title, chunk_text)
    VALUES (new.id, new.title, new.chunk_text);
END;

-- 5. AI 单次调用技术流水（可安全按天数/条数自动清理，不影响记忆与聊天记录）
CREATE TABLE IF NOT EXISTS sessions (
    id                TEXT PRIMARY KEY,
    chat_id           TEXT NOT NULL,
    status            TEXT NOT NULL,
    model             TEXT NOT NULL DEFAULT '',
    prompt_tokens     INTEGER NOT NULL DEFAULT 0,
    completion_tokens INTEGER NOT NULL DEFAULT 0,
    cost              REAL NOT NULL DEFAULT 0.0,
    started_at        INTEGER NOT NULL,
    ended_at          INTEGER,
    trace_json        TEXT NOT NULL DEFAULT '{}'
);

CREATE INDEX IF NOT EXISTS idx_sessions_started_at
    ON sessions (started_at DESC);

-- 6. 统一表情包索引（合并 reply-meme / whale-memes / stickers）
CREATE TABLE IF NOT EXISTS stickers (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    sha256       TEXT NOT NULL UNIQUE,
    file_path    TEXT NOT NULL,
    tags         TEXT NOT NULL DEFAULT '',
    file_size    INTEGER NOT NULL DEFAULT 0,
    last_used_at INTEGER
);
