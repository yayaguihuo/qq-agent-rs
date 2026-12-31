use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::{Parser, Subcommand};
use qq_agent_core::{run_engine, AppConfig};
use qq_agent_migrator::migrate_data_v05;
use qq_agent_modules::{history, kb, ledger, stickers};
use qq_agent_plugin_host::{run_subprocess_skill, SubprocessSpec};
use qq_agent_storage::{Database, NewMessage};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "qq-agent-cli", version, about = "qq-agent-rs 命令行入口")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 初始化 SQLite 数据库（启用 WAL 模式与 FTS5 全文索引）
    InitDb {
        /// 数据库文件路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        path: PathBuf,
    },
    /// 只读迁移原版 data-v05 数据到 SQLite（绝不修改源目录）
    Migrate {
        /// 原版 data-v05 目录路径
        #[arg(long)]
        from: PathBuf,
        /// 目标 SQLite 数据库路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        db: PathBuf,
    },
    /// 启动 QQ 聊天引擎（连接 OneBot v11 在 QQ 群/私聊中实时回复）
    Serve {
        /// 本地配置文件路径（请从 config.example.toml 复制并改名为 config.local.toml）
        #[arg(long, default_value = "config.local.toml")]
        config: PathBuf,
    },
    /// FTS5 全文检索历史聊天记录（翻旧账）
    Search {
        /// 搜索关键词
        query: String,
        /// 限定会话 ID（例如 group_123456）
        #[arg(long)]
        chat: Option<String>,
        /// 返回条数上限
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// SQLite 数据库路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        db: PathBuf,
    },
    /// FTS5 全文检索知识库文档
    KbSearch {
        /// 搜索关键词
        query: String,
        /// 限定分类（如 原神 / 鸣潮 / general）
        #[arg(long)]
        category: Option<String>,
        /// 返回条数上限
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// SQLite 数据库路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        db: PathBuf,
    },
    /// 按标签检索统一表情包库
    Stickers {
        /// 搜索关键词（留空显示最近使用的表情）
        #[arg(default_value = "")]
        query: String,
        /// 返回条数上限
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// SQLite 数据库路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        db: PathBuf,
    },
    /// 查看 AI 调用 Token 与费用账本统计
    Cost {
        /// 统计最近 N 天（0 表示统计全部留存记录）
        #[arg(long, default_value_t = 7)]
        days: u64,
        /// SQLite 数据库路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        db: PathBuf,
    },
    /// 在隔离的子进程中运行外部技能（带超时熔断）
    PluginRun {
        /// 要执行的程序名或路径
        program: String,
        /// 传递给程序的参数
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
        /// 可选标准输入内容
        #[arg(long)]
        stdin: Option<String>,
        /// 超时毫秒数
        #[arg(long, default_value_t = 10_000)]
        timeout_ms: u64,
    },
    /// 生成脱敏模拟数据集并运行 FTS5 检索性能基准测试
    Bench {
        /// 生成的模拟消息条数
        #[arg(long, default_value_t = 10_000)]
        count: usize,
    },
    /// 打印当前构建、架构状态与数据库统计
    Status {
        /// SQLite 数据库路径
        #[arg(long, default_value = "data/qq-agent-rs.db")]
        db: PathBuf,
    },
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();

    match cli.command {
        Commands::InitDb { path } => {
            let db = Database::open(&path)?;
            let mode = db.journal_mode()?;
            println!(
                "数据库已初始化: {} (journal_mode={})",
                path.display(),
                mode
            );
        }
        Commands::Migrate { from, db: db_path } => {
            let start = Instant::now();
            let db = Database::open(&db_path)?;
            let report = migrate_data_v05(&db, &from)?;
            let elapsed = start.elapsed();
            println!(
                "只读迁移完成 ({:.2}s) -> {}",
                elapsed.as_secs_f64(),
                db_path.display()
            );
            println!(
                "  聊天文件: {} 个 | 消息新增: {} 条 (跳过重复: {})",
                report.message_files, report.messages_inserted, report.messages_skipped
            );
            println!(
                "  记忆新增: {} 条 (跳过重复: {})",
                report.memories_inserted, report.memories_skipped
            );
            println!("  角色簿条目 (upsert): {} 条", report.char_profiles_upserted);
            println!(
                "  知识库更新: {} 篇 ({} 分段) | 未变更跳过: {} 篇",
                report.kb_files_updated, report.kb_chunks_written, report.kb_files_skipped
            );
            println!("  统一表情包 (upsert): {} 个", report.stickers_upserted);
        }
        Commands::Serve { config } => {
            let cfg = AppConfig::load(&config)?;
            run_engine(cfg).await?;
        }
        Commands::Search {
            query,
            chat,
            limit,
            db: db_path,
        } => {
            let db = Database::open(&db_path)?;
            let start = Instant::now();
            let hits = history::search_history(&db, chat.as_deref(), &query, limit)?;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "历史记录检索「{}」命中 {} 条 ({:.2} ms)：",
                query,
                hits.len(),
                elapsed_ms
            );
            for row in hits {
                let preview = kb::truncate_chars(&row.content.replace('\n', " "), 100);
                println!("  [{}] {}: {}", row.chat_id, row.sender_name, preview);
            }
        }
        Commands::KbSearch {
            query,
            category,
            limit,
            db: db_path,
        } => {
            let db = Database::open(&db_path)?;
            let start = Instant::now();
            let hits = kb::search_knowledge(&db, category.as_deref(), &query, limit)?;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "知识库检索「{}」命中 {} 段 ({:.2} ms)：",
                query,
                hits.len(),
                elapsed_ms
            );
            for row in hits {
                let preview = kb::truncate_chars(&row.chunk_text.replace('\n', " "), 120);
                println!(
                    "  [{} / {} #{}] {}",
                    row.category, row.title, row.chunk_index, preview
                );
            }
        }
        Commands::Stickers {
            query,
            limit,
            db: db_path,
        } => {
            let db = Database::open(&db_path)?;
            let start = Instant::now();
            let hits = stickers::search_stickers(&db, &query, limit)?;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "表情包检索「{}」命中 {} 个 ({:.2} ms)：",
                query,
                hits.len(),
                elapsed_ms
            );
            for row in hits {
                let tags = kb::truncate_chars(&row.tags, 80);
                println!("  #{} [{}] {}", row.id, tags, row.file_path);
            }
        }
        Commands::Cost { days, db: db_path } => {
            let db = Database::open(&db_path)?;
            let since_ms = if days > 0 {
                Some(now_ms().saturating_sub((days as i64).saturating_mul(86_400_000)))
            } else {
                None
            };
            let summary = ledger::get_summary(&db, since_ms)?;
            let by_model = ledger::get_by_model(&db, since_ms)?;
            let scope = if days > 0 {
                format!("最近 {days} 天")
            } else {
                "全部留存".to_string()
            };
            println!("Token 与费用账本（{scope}）：");
            println!(
                "  总调用: {} 次 (成功 {} / 失败 {})",
                summary.total_calls, summary.ok_calls, summary.error_calls
            );
            println!(
                "  输入 Token: {} | 输出 Token: {} | 估算费用: ${:.6}",
                summary.prompt_tokens, summary.completion_tokens, summary.total_cost
            );
            if !by_model.is_empty() {
                println!("  按模型明细：");
                for m in by_model {
                    println!(
                        "    - {}: {} 次 | {}t / {}t | ${:.6}",
                        m.model, m.calls, m.prompt_tokens, m.completion_tokens, m.total_cost
                    );
                }
            }
        }
        Commands::PluginRun {
            program,
            args,
            stdin,
            timeout_ms,
        } => {
            let mut spec = SubprocessSpec::new(program, args);
            spec.stdin_payload = stdin;
            spec.timeout_ms = timeout_ms;
            let out = run_subprocess_skill(&spec).await?;
            println!(
                "插件执行完成 (exit={}, {} ms):",
                out.exit_code, out.elapsed_ms
            );
            if !out.stdout.is_empty() {
                println!("--- stdout ---\n{}", out.stdout);
            }
            if !out.stderr.is_empty() {
                println!("--- stderr ---\n{}", out.stderr);
            }
        }
        Commands::Bench { count } => {
            let temp_db = std::env::temp_dir().join(format!(
                "qq-agent-rs-bench-{}.db",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&temp_db);
            let db = Database::open(&temp_db)?;
            let t_insert = Instant::now();
            db.connection().execute_batch("BEGIN TRANSACTION;")?;
            for i in 0..count {
                let content = if i % 50 == 0 {
                    format!("stardew valley 星露谷农场第 {i} 天钓鱼收获记录")
                } else {
                    format!("群聊日常消息样本 #{i} rust sqlite wal fts5 benchmark")
                };
                let sid = format!("bench:{i}");
                db.insert_message(&NewMessage {
                    source_id: Some(&sid),
                    chat_type: "group",
                    chat_id: "group_demo",
                    sender_id: "100001",
                    sender_name: "DemoUser",
                    content: &content,
                    raw_segments_json: "[]",
                    created_at: 1_700_000_000_000 + (i as i64) * 1000,
                })?;
            }
            db.connection().execute_batch("COMMIT;")?;
            let insert_ms = t_insert.elapsed().as_secs_f64() * 1000.0;

            let t_fts = Instant::now();
            let en_hits = history::search_history(&db, Some("group_demo"), "stardew", 20)?;
            let fts_ms = t_fts.elapsed().as_secs_f64() * 1000.0;

            let t_cjk = Instant::now();
            let zh_hits = history::search_history(&db, Some("group_demo"), "星露谷", 20)?;
            let cjk_ms = t_cjk.elapsed().as_secs_f64() * 1000.0;

            drop(db);
            let _ = std::fs::remove_file(&temp_db);
            let _ = std::fs::remove_file(temp_db.with_extension("db-wal"));
            let _ = std::fs::remove_file(temp_db.with_extension("db-shm"));

            println!("脱敏基准测试完成（共 {count} 条模拟消息）：");
            println!("  批量事务写入 + FTS5 建索引: {:.2} ms", insert_ms);
            println!("  FTS5 英文关键词检索 (命中 {} 条): {:.2} ms", en_hits.len(), fts_ms);
            println!("  中文子串检索 (命中 {} 条): {:.2} ms", zh_hits.len(), cjk_ms);
        }
        Commands::Status { db: db_path } => {
            println!(
                "qq-agent-rs v{} (Phase 0–4 核心引擎、Tauri v2 桌面端与插件隔离已就绪)",
                env!("CARGO_PKG_VERSION")
            );
            if db_path.is_file() {
                let db = Database::open(&db_path)?;
                let stats = db.table_stats()?;
                println!("数据库统计 ({}):", db_path.display());
                println!(
                    "  消息: {} | 记忆: {} | 角色簿: {} | 知识库分段: {} | 表情包: {} | 调用流水: {}",
                    stats.messages,
                    stats.memories,
                    stats.char_profiles,
                    stats.kb_docs,
                    stats.stickers,
                    stats.sessions
                );
            }
        }
    }

    Ok(())
}
