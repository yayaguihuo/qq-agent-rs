//! 只读导入原版 `data-v05` 数据目录。
//! 安全红线：仅读取源目录，绝不执行任何写入、删除或重命名操作。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use qq_agent_storage::{Database, NewKbChunk, NewMessage, NewSticker, StorageError};
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;

pub const MIGRATOR_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum MigratorError {
    #[error("IO 错误 ({path}): {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("JSON 解析错误 ({path}): {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("数据库错误: {0}")]
    Storage(#[from] StorageError),
    #[error("SQLite 执行错误: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub message_files: usize,
    pub messages_inserted: usize,
    pub messages_skipped: usize,
    pub memories_inserted: usize,
    pub memories_skipped: usize,
    pub char_profiles_upserted: usize,
    pub kb_files_updated: usize,
    pub kb_files_skipped: usize,
    pub kb_chunks_written: usize,
    pub stickers_upserted: usize,
}

/// 从原版 `data-v05` 目录只读迁移高价值数据到 SQLite。
///
/// 当前支持：
/// - `messages/*.json`（跳过 `*.bak.*`） -> `messages` + `messages_fts`
/// - `memory-plus/state.json` -> `memories`
/// - `char-book/book.json` -> `char_profiles`
/// - `knowledge-base/**/*.md`（按内容哈希增量更新） -> `kb_docs` + `kb_fts`
/// - `stickers.json` 与 `whale-memes/catalog.json` -> `stickers`
///
/// 默认跳过 `sessions/` 技术流水，且全程对源目录严格只读。
pub fn migrate_data_v05(db: &Database, data_dir: &Path) -> Result<MigrationReport, MigratorError> {
    let mut report = MigrationReport::default();

    let messages_dir = data_dir.join("messages");
    if messages_dir.is_dir() {
        migrate_messages(db, &messages_dir, &mut report)?;
    }

    let memory_plus_file = data_dir.join("memory-plus").join("state.json");
    if memory_plus_file.is_file() {
        migrate_memory_plus(db, &memory_plus_file, &mut report)?;
    }

    let char_book_file = data_dir.join("char-book").join("book.json");
    if char_book_file.is_file() {
        migrate_char_book(db, &char_book_file, &mut report)?;
    }

    let kb_dir = data_dir.join("knowledge-base");
    if kb_dir.is_dir() {
        migrate_knowledge_base(db, &kb_dir, &mut report)?;
    }

    migrate_stickers(db, data_dir, &mut report)?;

    Ok(report)
}

#[derive(Debug, Deserialize)]
struct LegacyMessageFile {
    #[serde(rename = "chatKey", default)]
    chat_key: String,
    #[serde(default)]
    messages: Vec<LegacyMessage>,
}

#[derive(Debug, Deserialize)]
struct LegacyMessage {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    mid: Option<Value>,
    #[serde(default)]
    ts: i64,
    #[serde(rename = "senderId", default)]
    sender_id: Value,
    #[serde(rename = "senderName", default)]
    sender_name: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    media: Vec<Value>,
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn parse_chat_key(chat_key: &str, fallback_stem: &str) -> (&'static str, String) {
    let raw = if !chat_key.is_empty() {
        chat_key
    } else {
        fallback_stem
    };
    if let Some(id) = raw.strip_prefix("group:").or_else(|| raw.strip_prefix("group_")) {
        ("group", format!("group_{id}"))
    } else if let Some(id) = raw
        .strip_prefix("private:")
        .or_else(|| raw.strip_prefix("private_"))
    {
        ("private", format!("private_{id}"))
    } else {
        ("group", raw.to_string())
    }
}

fn migrate_messages(
    db: &Database,
    messages_dir: &Path,
    report: &mut MigrationReport,
) -> Result<(), MigratorError> {
    let mut entries: Vec<_> = fs::read_dir(messages_dir)
        .map_err(|source| MigratorError::Io {
            path: messages_dir.display().to_string(),
            source,
        })?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|s| s.to_str()) == Some("json")
                && !p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.contains(".bak"))
        })
        .collect();
    entries.sort();

    db.connection().execute_batch("BEGIN TRANSACTION;")?;
    let res = (|| -> Result<(), MigratorError> {
        for path in entries {
            let text = fs::read_to_string(&path).map_err(|source| MigratorError::Io {
                path: path.display().to_string(),
                source,
            })?;
            let parsed: LegacyMessageFile =
                serde_json::from_str(&text).map_err(|source| MigratorError::Json {
                    path: path.display().to_string(),
                    source,
                })?;

            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown");
            let (chat_type, chat_id) = parse_chat_key(&parsed.chat_key, stem);
            report.message_files += 1;

            for (idx, msg) in parsed.messages.iter().enumerate() {
                let id_part = msg
                    .mid
                    .as_ref()
                    .map(value_to_string)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        msg.id
                            .as_ref()
                            .map(value_to_string)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| format!("idx-{idx}"));
                let source_id = format!("{chat_id}:{id_part}:{}", msg.ts);
                let sender_id = value_to_string(&msg.sender_id);
                let raw_segments_json = serde_json::to_string(&msg.media)
                    .unwrap_or_else(|_| "[]".to_string());

                let inserted = db.insert_message(&NewMessage {
                    source_id: Some(&source_id),
                    chat_type,
                    chat_id: &chat_id,
                    sender_id: &sender_id,
                    sender_name: &msg.sender_name,
                    content: &msg.text,
                    raw_segments_json: &raw_segments_json,
                    created_at: msg.ts,
                })?;
                if inserted {
                    report.messages_inserted += 1;
                } else {
                    report.messages_skipped += 1;
                }
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => {
            db.connection().execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = db.connection().execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

#[derive(Debug, Deserialize)]
struct LegacyMemoryPlusState {
    #[serde(default)]
    chats: BTreeMap<String, LegacyMemoryChat>,
}

#[derive(Debug, Deserialize)]
struct LegacyMemoryChat {
    #[serde(default)]
    members: BTreeMap<String, LegacyMemoryMember>,
}

#[derive(Debug, Deserialize)]
struct LegacyMemoryMember {
    #[serde(default)]
    short: Vec<LegacyMemoryItem>,
    #[serde(default)]
    long: Vec<LegacyMemoryItem>,
    #[serde(default)]
    labels: Vec<LegacyMemoryLabel>,
}

#[derive(Debug, Deserialize)]
struct LegacyMemoryItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    kind: String,
    #[serde(rename = "updatedAt", default)]
    updated_at: i64,
    #[serde(rename = "createdAt", default)]
    created_at: i64,
    #[serde(default)]
    hits: i64,
}

#[derive(Debug, Deserialize)]
struct LegacyMemoryLabel {
    #[serde(default)]
    tag: String,
    #[serde(rename = "createdAt", default)]
    created_at: i64,
    #[serde(default)]
    pinned: bool,
}

fn insert_memory(
    db: &Database,
    source_id: &str,
    scope: &str,
    target_id: &str,
    kind: &str,
    content: &str,
    weight: f64,
    updated_at: i64,
) -> Result<bool, MigratorError> {
    let changed = db.connection().execute(
        "INSERT OR IGNORE INTO memories (source_id, scope, target_id, kind, content, weight, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![source_id, scope, target_id, kind, content, weight, updated_at],
    )?;
    Ok(changed > 0)
}

fn migrate_memory_plus(
    db: &Database,
    state_file: &Path,
    report: &mut MigrationReport,
) -> Result<(), MigratorError> {
    let text = fs::read_to_string(state_file).map_err(|source| MigratorError::Io {
        path: state_file.display().to_string(),
        source,
    })?;
    let state: LegacyMemoryPlusState =
        serde_json::from_str(&text).map_err(|source| MigratorError::Json {
            path: state_file.display().to_string(),
            source,
        })?;

    db.connection().execute_batch("BEGIN TRANSACTION;")?;
    let res = (|| -> Result<(), MigratorError> {
        for (chat_key, chat) in state.chats {
            for (member_id, member) in chat.members {
                for (tier, items) in [("short", &member.short), ("long", &member.long)] {
                    for (idx, item) in items.iter().enumerate() {
                        if item.content.trim().is_empty() {
                            continue;
                        }
                        let item_id = if item.id.is_empty() {
                            format!("idx-{idx}")
                        } else {
                            item.id.clone()
                        };
                        let source_id = format!("memplus:{chat_key}:{member_id}:{tier}:{item_id}");
                        let kind = if item.kind.is_empty() {
                            tier.to_string()
                        } else {
                            format!("{tier}:{}", item.kind)
                        };
                        let updated_at = if item.updated_at > 0 {
                            item.updated_at
                        } else {
                            item.created_at
                        };
                        let weight = 1.0 + (item.hits.max(0) as f64) * 0.1;
                        if insert_memory(
                            db,
                            &source_id,
                            &chat_key,
                            &member_id,
                            &kind,
                            &item.content,
                            weight,
                            updated_at,
                        )? {
                            report.memories_inserted += 1;
                        } else {
                            report.memories_skipped += 1;
                        }
                    }
                }

                for label in &member.labels {
                    if label.tag.trim().is_empty() {
                        continue;
                    }
                    let source_id = format!("memplus:{chat_key}:{member_id}:label:{}", label.tag);
                    let weight = if label.pinned { 2.0 } else { 1.0 };
                    if insert_memory(
                        db,
                        &source_id,
                        &chat_key,
                        &member_id,
                        "label",
                        &label.tag,
                        weight,
                        label.created_at,
                    )? {
                        report.memories_inserted += 1;
                    } else {
                        report.memories_skipped += 1;
                    }
                }
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => {
            db.connection().execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = db.connection().execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

#[derive(Debug, Deserialize)]
struct LegacyCharBook {
    #[serde(default)]
    images: BTreeMap<String, LegacyCharBookEntry>,
}

#[derive(Debug, Deserialize)]
struct LegacyCharBookEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    work: String,
    #[serde(default)]
    at: i64,
    #[serde(rename = "lastHit", default)]
    last_hit: i64,
    #[serde(default)]
    hits: i64,
    #[serde(default)]
    dhash: String,
}

fn migrate_char_book(
    db: &Database,
    book_file: &Path,
    report: &mut MigrationReport,
) -> Result<(), MigratorError> {
    let text = fs::read_to_string(book_file).map_err(|source| MigratorError::Io {
        path: book_file.display().to_string(),
        source,
    })?;
    let book: LegacyCharBook =
        serde_json::from_str(&text).map_err(|source| MigratorError::Json {
            path: book_file.display().to_string(),
            source,
        })?;

    db.connection().execute_batch("BEGIN TRANSACTION;")?;
    let res = (|| -> Result<(), MigratorError> {
        for (hash, entry) in book.images {
            let entity_id = format!("charbook:{hash}");
            let profile_json = json!({
                "work": entry.work,
                "dhash": entry.dhash,
                "hits": entry.hits,
                "at": entry.at,
                "lastHit": entry.last_hit,
            })
            .to_string();
            let updated_at = if entry.last_hit > 0 {
                entry.last_hit
            } else {
                entry.at
            };
            db.upsert_char_profile(&entity_id, &entry.name, "[]", &profile_json, updated_at)?;
            report.char_profiles_upserted += 1;
        }
        Ok(())
    })();

    match res {
        Ok(()) => {
            db.connection().execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = db.connection().execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

// ─────────────────────── 知识库增量导入 (knowledge-base) ───────────────────────

fn fnv1a_hex(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn collect_markdown_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), MigratorError> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .map_err(|source| MigratorError::Io {
            path: root.display().to_string(),
            source,
        })?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    entries.sort();

    for path in entries {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_markdown_files(&path, out)?;
        } else if path.is_file()
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn chunk_markdown(text: &str, max_chars: usize) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    let mut chunks = Vec::new();
    let mut current = String::new();

    for para in normalized.split("\n\n") {
        let p = para.trim();
        if p.is_empty() {
            continue;
        }
        if !current.is_empty() && current.chars().count() + p.chars().count() + 2 > max_chars {
            chunks.push(std::mem::take(&mut current));
        }
        if p.chars().count() > max_chars {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            let chars: Vec<char> = p.chars().collect();
            for slice in chars.chunks(max_chars) {
                chunks.push(slice.iter().collect());
            }
        } else {
            if !current.is_empty() {
                current.push_str("\n\n");
            }
            current.push_str(p);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn file_mtime_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        })
}

fn migrate_knowledge_base(
    db: &Database,
    kb_dir: &Path,
    report: &mut MigrationReport,
) -> Result<(), MigratorError> {
    let mut files = Vec::new();
    collect_markdown_files(kb_dir, &mut files)?;

    db.connection().execute_batch("BEGIN TRANSACTION;")?;
    let res = (|| -> Result<(), MigratorError> {
        for path in files {
            let text = fs::read_to_string(&path).map_err(|source| MigratorError::Io {
                path: path.display().to_string(),
                source,
            })?;
            let rel = path.strip_prefix(kb_dir).unwrap_or(&path);
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let category = match rel.parent().and_then(|p| p.components().next()) {
                Some(first) => first.as_os_str().to_string_lossy().into_owned(),
                None => "general".to_string(),
            };
            let title = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| rel_str.clone());
            let hash = fnv1a_hex(text.as_bytes());

            if db.kb_file_hash(&rel_str)?.as_deref() == Some(hash.as_str()) {
                report.kb_files_skipped += 1;
                continue;
            }

            let updated_at = file_mtime_ms(&path);
            let parts = chunk_markdown(&text, 800);
            let chunks: Vec<NewKbChunk<'_>> = parts
                .iter()
                .enumerate()
                .map(|(idx, part)| NewKbChunk {
                    category: &category,
                    title: &title,
                    file_path: &rel_str,
                    chunk_index: idx as i64,
                    chunk_text: part,
                    content_hash: &hash,
                    updated_at,
                })
                .collect();

            let written = db.replace_kb_file_chunks(&rel_str, &chunks)?;
            report.kb_files_updated += 1;
            report.kb_chunks_written += written;
        }
        Ok(())
    })();

    match res {
        Ok(()) => {
            db.connection().execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = db.connection().execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

// ─────────────────────── 统一表情包导入 (stickers + whale-memes) ───────────────────────

#[derive(Debug, Deserialize)]
struct LegacyStickerItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    md5: String,
    #[serde(rename = "localFile", default)]
    local_file: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    desc: String,
    #[serde(rename = "localNote", default)]
    local_note: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    usage: String,
    #[serde(rename = "lastUsedAt", default)]
    last_used_at: i64,
}

#[derive(Debug, Deserialize)]
struct LegacyWhaleMemeCatalog {
    #[serde(default)]
    items: Vec<LegacyWhaleMemeItem>,
}

#[derive(Debug, Deserialize)]
struct LegacyWhaleMemeItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    character: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    preview: String,
    #[serde(default)]
    story: String,
}

fn migrate_stickers(
    db: &Database,
    data_dir: &Path,
    report: &mut MigrationReport,
) -> Result<(), MigratorError> {
    let stickers_file = data_dir.join("stickers.json");
    let whale_catalog_file = data_dir.join("whale-memes").join("catalog.json");

    if !stickers_file.is_file() && !whale_catalog_file.is_file() {
        return Ok(());
    }

    db.connection().execute_batch("BEGIN TRANSACTION;")?;
    let res = (|| -> Result<(), MigratorError> {
        if stickers_file.is_file() {
            let text = fs::read_to_string(&stickers_file).map_err(|source| MigratorError::Io {
                path: stickers_file.display().to_string(),
                source,
            })?;
            let items: Vec<LegacyStickerItem> =
                serde_json::from_str(&text).map_err(|source| MigratorError::Json {
                    path: stickers_file.display().to_string(),
                    source,
                })?;

            for (idx, item) in items.into_iter().enumerate() {
                let file_path = if !item.local_file.trim().is_empty() {
                    item.local_file.trim().to_string()
                } else {
                    item.url.trim().to_string()
                };
                if file_path.is_empty() {
                    continue;
                }
                let sha256 = if !item.md5.trim().is_empty() {
                    item.md5.trim().to_string()
                } else if !item.id.trim().is_empty() {
                    format!("sticker:{}", item.id.trim())
                } else {
                    format!("sticker:idx-{idx}")
                };

                let mut tag_parts = Vec::new();
                for s in [item.desc, item.local_note, item.usage] {
                    let t = s.trim();
                    if !t.is_empty() {
                        tag_parts.push(t.to_string());
                    }
                }
                for t in item.tags {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        tag_parts.push(trimmed.to_string());
                    }
                }
                let tags = tag_parts.join(" ");
                let last_used_at = if item.last_used_at > 0 {
                    Some(item.last_used_at)
                } else {
                    None
                };

                db.upsert_sticker(&NewSticker {
                    sha256: &sha256,
                    file_path: &file_path,
                    tags: &tags,
                    file_size: 0,
                    last_used_at,
                })?;
                report.stickers_upserted += 1;
            }
        }

        if whale_catalog_file.is_file() {
            let text =
                fs::read_to_string(&whale_catalog_file).map_err(|source| MigratorError::Io {
                    path: whale_catalog_file.display().to_string(),
                    source,
                })?;
            let catalog: LegacyWhaleMemeCatalog =
                serde_json::from_str(&text).map_err(|source| MigratorError::Json {
                    path: whale_catalog_file.display().to_string(),
                    source,
                })?;

            for (idx, item) in catalog.items.into_iter().enumerate() {
                let file_path = if !item.url.trim().is_empty() {
                    item.url.trim().to_string()
                } else {
                    item.preview.trim().to_string()
                };
                if file_path.is_empty() {
                    continue;
                }
                let id_part = if !item.id.trim().is_empty() {
                    item.id.trim().to_string()
                } else {
                    format!("idx-{idx}")
                };
                let sha256 = format!("whale-meme:{id_part}");
                let tags = [item.character, item.name, item.caption, item.story]
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");

                db.upsert_sticker(&NewSticker {
                    sha256: &sha256,
                    file_path: &file_path,
                    tags: &tags,
                    file_size: 0,
                    last_used_at: None,
                })?;
                report.stickers_upserted += 1;
            }
        }

        Ok(())
    })();

    match res {
        Ok(()) => {
            db.connection().execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = db.connection().execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_temp_fixture() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qq-agent-rs-migrator-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("messages")).unwrap();
        fs::create_dir_all(dir.join("memory-plus")).unwrap();
        fs::create_dir_all(dir.join("char-book")).unwrap();
        fs::create_dir_all(dir.join("knowledge-base/游戏攻略")).unwrap();
        fs::create_dir_all(dir.join("whale-memes")).unwrap();

        fs::write(
            dir.join("messages/group_2000000001.json"),
            r#"{
                "chatKey": "group:2000000001",
                "nextLocalId": 2,
                "messages": [
                    {
                        "id": 1,
                        "mid": 90001,
                        "ts": 1792927594000,
                        "senderId": "1000000001",
                        "senderName": "Alice",
                        "text": "hello stardew valley",
                        "media": []
                    }
                ]
            }"#,
        )
        .unwrap();

        // .bak 文件必须被忽略
        fs::write(
            dir.join("messages/group_2000000001.json.bak.123"),
            "invalid json",
        )
        .unwrap();

        fs::write(
            dir.join("memory-plus/state.json"),
            r#"{
                "v": 1,
                "chats": {
                    "group:2000000001": {
                        "members": {
                            "1000000001": {
                                "name": "Alice",
                                "short": [
                                    { "id": "s1", "content": "likes rust", "kind": "fact", "createdAt": 100, "updatedAt": 200, "hits": 2 }
                                ],
                                "long": [
                                    { "id": "l1", "content": "building qq-agent-rs", "kind": "project", "createdAt": 100, "updatedAt": 300, "hits": 1 }
                                ],
                                "labels": [
                                    { "tag": "developer", "createdAt": 150, "pinned": true }
                                ]
                            }
                        }
                    }
                }
            }"#,
        )
        .unwrap();

        fs::write(
            dir.join("char-book/book.json"),
            r#"{
                "images": {
                    "DEMO-HASH-1": {
                        "name": "Example Character",
                        "work": "Demo Work",
                        "at": 100,
                        "lastHit": 250,
                        "hits": 3,
                        "dhash": "0011223344556677"
                    }
                }
            }"#,
        )
        .unwrap();

        fs::write(
            dir.join("knowledge-base/.index.json"),
            r#"{"ignored": true}"#,
        )
        .unwrap();
        fs::write(
            dir.join("knowledge-base/星露谷-钓鱼.md"),
            "# 钓鱼攻略\n\n春天雨天在河边可以钓到鲶鱼。",
        )
        .unwrap();
        fs::write(
            dir.join("knowledge-base/游戏攻略/测试指南.md"),
            "这是一篇子分类文档，包含 Rust 测试关键词。",
        )
        .unwrap();

        fs::write(
            dir.join("stickers.json"),
            r#"[
                {
                    "id": "st-1",
                    "md5": "abc999",
                    "localFile": "stickers/st1.png",
                    "url": "",
                    "desc": "开心拍手",
                    "tags": ["庆祝", "开心"],
                    "lastUsedAt": 1700000
                }
            ]"#,
        )
        .unwrap();

        fs::write(
            dir.join("whale-memes/catalog.json"),
            r#"{
                "items": [
                    {
                        "id": "001",
                        "name": "思考中",
                        "caption": "让我算一下",
                        "character": "DeepSeek娘",
                        "url": "memes/001.webp"
                    }
                ]
            }"#,
        )
        .unwrap();

        dir
    }

    #[test]
    fn migrates_legacy_formats_and_is_idempotent() {
        let dir = create_temp_fixture();
        let db = Database::open_in_memory().unwrap();

        let first = migrate_data_v05(&db, &dir).unwrap();
        assert_eq!(first.message_files, 1);
        assert_eq!(first.messages_inserted, 1);
        assert_eq!(first.messages_skipped, 0);
        assert_eq!(first.memories_inserted, 3);
        assert_eq!(first.memories_skipped, 0);
        assert_eq!(first.char_profiles_upserted, 1);
        assert_eq!(first.kb_files_updated, 2);
        assert_eq!(first.kb_files_skipped, 0);
        assert_eq!(first.kb_chunks_written, 2);
        assert_eq!(first.stickers_upserted, 2);

        // FTS5 + 中文检索验证
        let hits = db
            .search_messages(Some("group_2000000001"), "stardew", 5)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].sender_name, "Alice");

        let kb_hits = db.search_kb(None, "鲶鱼", 5).unwrap();
        assert_eq!(kb_hits.len(), 1);
        assert_eq!(kb_hits[0].category, "general");

        let sticker_hits = db.search_stickers("DeepSeek娘", 5).unwrap();
        assert_eq!(sticker_hits.len(), 1);

        // 幂等重跑验证（知识库应按哈希跳过未变更文件）
        let second = migrate_data_v05(&db, &dir).unwrap();
        assert_eq!(second.messages_inserted, 0);
        assert_eq!(second.messages_skipped, 1);
        assert_eq!(second.memories_inserted, 0);
        assert_eq!(second.memories_skipped, 3);
        assert_eq!(second.kb_files_updated, 0);
        assert_eq!(second.kb_files_skipped, 2);
        assert_eq!(second.stickers_upserted, 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
