use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use clap::{Parser, Subcommand};
use qq_agent_core::{run_engine, AppConfig};
use qq_agent_migrator::migrate_data_v05;
use qq_agent_storage::Database;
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
    /// 打印当前构建与架构状态
    Status,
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
        }
        Commands::Serve { config } => {
            let cfg = AppConfig::load(&config)?;
            run_engine(cfg).await?;
        }
        Commands::Status => {
            println!("qq-agent-rs v{} (Phase 1 聊天闭环已就绪)", env!("CARGO_PKG_VERSION"));
        }
    }

    Ok(())
}
