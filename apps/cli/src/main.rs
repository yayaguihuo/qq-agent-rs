use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use qq_agent_storage::Database;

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
    /// 打印当前构建与架构状态
    Status,
}

fn main() -> Result<()> {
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
        Commands::Status => {
            println!("qq-agent-rs v{} (Phase 0 脚手架就绪)", env!("CARGO_PKG_VERSION"));
        }
    }

    Ok(())
}
