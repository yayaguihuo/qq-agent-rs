#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use qq_agent_core::{run_engine_with_shutdown, AppConfig, EngineLogBuffer};
use qq_agent_migrator::migrate_data_v05;
use qq_agent_modules::{history, kb, ledger, stickers};
use qq_agent_storage::{
    CharProfileRow, Database, KbDocRow, LedgerSummary, MemoryRow, MessageRow, ModelUsageRow,
    SessionRow, StickerRow, TableStats,
};
use serde::Serialize;
use tauri::State;
use tokio::sync::oneshot;
use tracing_subscriber::EnvFilter;

struct AppState {
    project_root: PathBuf,
    engine_shutdown: Mutex<Option<oneshot::Sender<()>>>,
    engine_logs: EngineLogBuffer,
}

impl AppState {
    fn new() -> Self {
        let project_root = resolve_project_root();
        Self {
            project_root,
            engine_shutdown: Mutex::new(None),
            engine_logs: Arc::new(Mutex::new(VecDeque::with_capacity(200))),
        }
    }

    fn config_path(&self) -> PathBuf {
        self.project_root.join("config.local.toml")
    }

    fn example_config_path(&self) -> PathBuf {
        self.project_root.join("config.example.toml")
    }

    fn resolve_db_path(&self) -> PathBuf {
        if let Ok(cfg) = AppConfig::load(self.config_path()) {
            let p = PathBuf::from(&cfg.storage.db_path);
            return if p.is_absolute() {
                p
            } else {
                self.project_root.join(p)
            };
        }
        self.project_root.join("data").join("qq-agent-rs.db")
    }

    fn open_db(&self) -> Result<Database, String> {
        let db_path = self.resolve_db_path();
        Database::open(&db_path).map_err(|e| e.to_string())
    }
}

fn resolve_project_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut cur = Some(cwd.as_path());
    while let Some(dir) = cur {
        if dir.join("config.example.toml").is_file() || dir.join("config.local.toml").is_file() {
            return dir.to_path_buf();
        }
        cur = dir.parent();
    }
    cwd
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Serialize)]
struct DashboardDto {
    engine_running: bool,
    config_exists: bool,
    config_path: String,
    db_path: String,
    db_size_bytes: u64,
    model: String,
    ws_url: String,
    stats: TableStats,
    ledger_7d: LedgerSummary,
    ledger_all: LedgerSummary,
    by_model: Vec<ModelUsageRow>,
    logs: Vec<String>,
}

#[derive(Serialize)]
struct SearchResultDto<T> {
    elapsed_ms: f64,
    items: Vec<T>,
}

#[derive(Serialize)]
struct ConfigTextDto {
    path: String,
    exists: bool,
    content: String,
}

#[derive(Serialize)]
struct MigrationResultDto {
    elapsed_secs: f64,
    message_files: usize,
    messages_inserted: usize,
    messages_skipped: usize,
    memories_inserted: usize,
    memories_skipped: usize,
    char_profiles_upserted: usize,
    kb_files_updated: usize,
    kb_files_skipped: usize,
    kb_chunks_written: usize,
    stickers_upserted: usize,
}

#[tauri::command]
fn get_dashboard(state: State<'_, AppState>) -> Result<DashboardDto, String> {
    let engine_running = state
        .engine_shutdown
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false);
    let cfg_path = state.config_path();
    let config_exists = cfg_path.is_file();
    let (model, ws_url) = AppConfig::load(&cfg_path)
        .map(|c| (c.llm.model, c.onebot.ws_url))
        .unwrap_or_else(|_| ("未配置".to_string(), "未配置".to_string()));

    let db_path = state.resolve_db_path();
    let db_size_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    let db = Database::open(&db_path).map_err(|e| e.to_string())?;
    let stats = db.table_stats().map_err(|e| e.to_string())?;
    let since_7d = now_ms().saturating_sub(7 * 86_400_000);
    let ledger_7d = ledger::get_summary(&db, Some(since_7d)).map_err(|e| e.to_string())?;
    let ledger_all = ledger::get_summary(&db, None).map_err(|e| e.to_string())?;
    let by_model = ledger::get_by_model(&db, None).map_err(|e| e.to_string())?;
    let logs = state
        .engine_logs
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();

    Ok(DashboardDto {
        engine_running,
        config_exists,
        config_path: cfg_path.display().to_string(),
        db_path: db_path.display().to_string(),
        db_size_bytes,
        model,
        ws_url,
        stats,
        ledger_7d,
        ledger_all,
        by_model,
        logs,
    })
}

#[tauri::command]
fn start_engine(state: State<'_, AppState>) -> Result<String, String> {
    let mut guard = state
        .engine_shutdown
        .lock()
        .map_err(|_| "引擎状态锁异常".to_string())?;
    if guard.is_some() {
        return Ok("引擎已在运行中".to_string());
    }

    let cfg_path = state.config_path();
    let mut cfg = AppConfig::load(&cfg_path)
        .map_err(|e| format!("加载 {} 失败: {e}", cfg_path.display()))?;
    // 确保相对 db_path 解析到项目根目录
    let db_p = Path::new(&cfg.storage.db_path);
    if !db_p.is_absolute() {
        cfg.storage.db_path = state.project_root.join(db_p).display().to_string();
    }

    let (tx, rx) = oneshot::channel();
    *guard = Some(tx);

    let logs = Arc::clone(&state.engine_logs);
    tauri::async_runtime::spawn(async move {
        if let Err(err) = run_engine_with_shutdown(cfg, rx, Some(logs.clone())).await {
            if let Ok(mut buf) = logs.lock() {
                buf.push_back(format!("引擎异常退出: {err}"));
            }
        }
    });

    Ok("引擎已启动".to_string())
}

#[tauri::command]
fn stop_engine(state: State<'_, AppState>) -> Result<String, String> {
    let mut guard = state
        .engine_shutdown
        .lock()
        .map_err(|_| "引擎状态锁异常".to_string())?;
    if let Some(tx) = guard.take() {
        let _ = tx.send(());
        Ok("已发送停止信号".to_string())
    } else {
        Ok("引擎当前未运行".to_string())
    }
}

#[tauri::command]
fn get_logs(state: State<'_, AppState>) -> Vec<String> {
    state
        .engine_logs
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default()
}

#[tauri::command]
fn search_messages_cmd(
    state: State<'_, AppState>,
    query: String,
    chat_id: Option<String>,
    limit: Option<usize>,
) -> Result<SearchResultDto<MessageRow>, String> {
    let db = state.open_db()?;
    let start = Instant::now();
    let chat_filter = chat_id.filter(|s| !s.trim().is_empty());
    let items = history::search_history(&db, chat_filter.as_deref(), &query, limit.unwrap_or(20))
        .map_err(|e| e.to_string())?;
    Ok(SearchResultDto {
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        items,
    })
}

#[tauri::command]
fn search_kb_cmd(
    state: State<'_, AppState>,
    query: String,
    category: Option<String>,
    limit: Option<usize>,
) -> Result<SearchResultDto<KbDocRow>, String> {
    let db = state.open_db()?;
    let start = Instant::now();
    let cat_filter = category.filter(|s| !s.trim().is_empty());
    let items = kb::search_knowledge(&db, cat_filter.as_deref(), &query, limit.unwrap_or(10))
        .map_err(|e| e.to_string())?;
    Ok(SearchResultDto {
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        items,
    })
}

#[tauri::command]
fn search_stickers_cmd(
    state: State<'_, AppState>,
    query: String,
    limit: Option<usize>,
) -> Result<SearchResultDto<StickerRow>, String> {
    let db = state.open_db()?;
    let start = Instant::now();
    let items =
        stickers::search_stickers(&db, &query, limit.unwrap_or(20)).map_err(|e| e.to_string())?;
    Ok(SearchResultDto {
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        items,
    })
}

#[tauri::command]
fn list_memories_cmd(
    state: State<'_, AppState>,
    keyword: String,
    limit: usize,
    offset: usize,
) -> Result<Vec<MemoryRow>, String> {
    let db = state.open_db()?;
    db.list_memories_paged(&keyword, limit.clamp(1, 100), offset)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn add_memory_cmd(
    state: State<'_, AppState>,
    scope: String,
    target_id: String,
    kind: String,
    content: String,
    weight: f64,
) -> Result<bool, String> {
    if content.trim().is_empty() {
        return Err("记忆内容不能为空".to_string());
    }
    let db = state.open_db()?;
    let ts = now_ms();
    let source_id = format!("manual:{scope}:{target_id}:{ts}");
    db.insert_memory(
        Some(&source_id),
        scope.trim(),
        target_id.trim(),
        kind.trim(),
        content.trim(),
        weight,
        ts,
    )
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_memory_cmd(state: State<'_, AppState>, id: i64) -> Result<bool, String> {
    let db = state.open_db()?;
    db.delete_memory(id).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_char_profiles_cmd(
    state: State<'_, AppState>,
    keyword: String,
    limit: usize,
    offset: usize,
) -> Result<Vec<CharProfileRow>, String> {
    let db = state.open_db()?;
    db.list_char_profiles_paged(&keyword, limit.clamp(1, 100), offset)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn list_sessions_cmd(
    state: State<'_, AppState>,
    limit: usize,
    offset: usize,
) -> Result<Vec<SessionRow>, String> {
    let db = state.open_db()?;
    db.list_sessions_paged(limit.clamp(1, 100), offset)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn prune_sessions_cmd(
    state: State<'_, AppState>,
    retain_days: u64,
    max_rows: usize,
) -> Result<usize, String> {
    let db = state.open_db()?;
    ledger::prune_old_sessions(&db, now_ms(), retain_days, max_rows).map_err(|e| e.to_string())
}

#[tauri::command]
fn load_config_text(state: State<'_, AppState>) -> Result<ConfigTextDto, String> {
    let cfg_path = state.config_path();
    if cfg_path.is_file() {
        let content = fs::read_to_string(&cfg_path).map_err(|e| e.to_string())?;
        Ok(ConfigTextDto {
            path: cfg_path.display().to_string(),
            exists: true,
            content,
        })
    } else {
        let example_path = state.example_config_path();
        let content = fs::read_to_string(&example_path).unwrap_or_default();
        Ok(ConfigTextDto {
            path: cfg_path.display().to_string(),
            exists: false,
            content,
        })
    }
}

#[tauri::command]
fn save_config_text(state: State<'_, AppState>, content: String) -> Result<String, String> {
    // 保存前先校验 TOML 语法与结构，防止误写导致引擎无法启动
    let _: AppConfig =
        toml::from_str(&content).map_err(|e| format!("TOML 配置校验失败，未保存: {e}"))?;
    let cfg_path = state.config_path();
    fs::write(&cfg_path, content).map_err(|e| format!("写入配置失败: {e}"))?;
    Ok(format!("配置已保存至 {}", cfg_path.display()))
}

#[tauri::command]
async fn run_migration_cmd(
    state: State<'_, AppState>,
    from_dir: String,
) -> Result<MigrationResultDto, String> {
    let src = PathBuf::from(from_dir.trim());
    if !src.is_dir() {
        return Err(format!("源目录不存在: {}", src.display()));
    }
    let db_path = state.resolve_db_path();
    tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        let db = Database::open(&db_path).map_err(|e| e.to_string())?;
        let report = migrate_data_v05(&db, &src).map_err(|e| e.to_string())?;
        Ok(MigrationResultDto {
            elapsed_secs: start.elapsed().as_secs_f64(),
            message_files: report.message_files,
            messages_inserted: report.messages_inserted,
            messages_skipped: report.messages_skipped,
            memories_inserted: report.memories_inserted,
            memories_skipped: report.memories_skipped,
            char_profiles_upserted: report.char_profiles_upserted,
            kb_files_updated: report.kb_files_updated,
            kb_files_skipped: report.kb_files_skipped,
            kb_chunks_written: report.kb_chunks_written,
            stickers_upserted: report.stickers_upserted,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    tauri::Builder::default()
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            get_dashboard,
            start_engine,
            stop_engine,
            get_logs,
            search_messages_cmd,
            search_kb_cmd,
            search_stickers_cmd,
            list_memories_cmd,
            add_memory_cmd,
            delete_memory_cmd,
            list_char_profiles_cmd,
            list_sessions_cmd,
            prune_sessions_cmd,
            load_config_text,
            save_config_text,
            run_migration_cmd,
        ])
        .run(tauri::generate_context!())
        .expect("启动 qq-agent-rs 桌面端失败");
}
