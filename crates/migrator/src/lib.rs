//! 只读导入原版 `data-v05` 数据目录（Phase 1 实现）。
//! 安全红线：仅读取源目录，绝不执行任何写入、删除或重命名操作。

pub const MIGRATOR_VERSION: &str = env!("CARGO_PKG_VERSION");
