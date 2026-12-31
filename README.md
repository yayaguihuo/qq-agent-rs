# qq-agent-rs

> 基于 **Rust + Tauri v2 + SQLite** 重构的高性能、低内存 QQ AI 助手桌面客户端（面向 [Kondius/QQ-agent](https://github.com/K0nd1us/QQ-agent) 与 [LancelotBruce/qq-agent-dfy](https://github.com/LancelotBruce/qq-agent-dfy) 的社区兼容重写项目，**非官方版本**）。

## 为什么做这个项目

长期重度使用 Electron + 散装 JSON 存储架构的 QQ Agent 后，很容易遇到几个典型瓶颈：

* **会话文件无界膨胀**：历史会话长期累积到近万个 JSON 文件（数 GB）时，启动全盘扫描会直接拉高 V8 堆内存，极端情况下甚至触发 4 GB 上限静默退出。
* **同步落盘卡死主线程**：数十 MB 的会话索引缓存与活跃群聊消息文件若采用主线程同步写入，高频聊天时界面会出现明显假死。
* **后台插件与主进程耦合**：大量定时轮询或外部抓取扩展运行在同一主线程内，单个插件报错或网络阻塞就会拖慢整体响应。

**`qq-agent-rs` 的目标**是用 Rust 重写底层引擎，在**100% 兼容并无损继承原版记忆与聊天记录**的前提下，彻底解决高内存占用与日常卡顿问题，同时为遇到类似痛点的社区用户提供一份可参考的开源实现。

## 核心特性（v0.1.0 全阶段就绪）

* **极致轻量与流畅**：使用 Tauri v2（系统原生 WebView2，**零 Node/Vite 构建依赖**）取代 Electron；基于 `tokio` 异步驱动网络与磁盘 I/O。
* **SQLite WAL + FTS5 存储引擎**：单库 SQLite 替代数万个散装 JSON，支持并发读写无阻塞、FTS5 + 中文子串回退毫秒级检索，以及独立于记忆库的 `sessions` 滚动清理。
* **老用户记忆零损失迁移**：内置只读 `data-v05` 迁移器，原版目录原封不动，幂等导入聊天记录、长期/短期记忆、角色簿、知识库（按内容哈希增量同步）与统一表情包索引。
* **原生高频模块 + 插件进程隔离**：上下文/记忆/知识库自动注入、短气泡拆分、Token 费用账本均由 Rust 原生实现；外部脚本与 MCP Server 通过 `crates/plugin-host` 独立子进程 + 超时熔断隔离运行。

## 快速开始

### 1. 准备配置

```powershell
copy config.example.toml config.local.toml
```

编辑 `config.local.toml`（已被 `.gitignore` 忽略），填入 OneBot v11 WebSocket 地址、LLM API 与 `allow_groups` 测试群。

### 2. 只读迁移原版数据（可选）

```powershell
cargo run --release -p qq-agent-cli -- migrate --from "你的\QQ Agent\data-v05"
```

### 3. 启动桌面控制台或无头 CLI

```powershell
# 方式 A：启动 Tauri v2 桌面控制台（总览/启停引擎/FTS5检索/记忆管理/分页流水/配置/迁移）
cargo run --release -p qq-agent-desktop

# 方式 B：启动无头命令行引擎（适合后台/服务器常驻）
cargo run --release -p qq-agent-cli -- serve --config config.local.toml
```

### 4. 常用命令行工具

```powershell
# 查看 6 张核心表统计
qq-agent-cli status

# 翻旧账 / 查知识库 / 搜表情包 / 查 Token 费用账本
qq-agent-cli search "关键词"
qq-agent-cli kb-search "关键词"
qq-agent-cli stickers "关键词"
qq-agent-cli cost --days 7

# 脱敏万级数据性能基准测试
qq-agent-cli bench --count 10000

# 隔离运行外部子进程技能（带超时熔断）
qq-agent-cli plugin-run --timeout-ms 5000 cmd /C "echo hello"
```

详细迁移步骤与基准测试说明见 [docs/MIGRATION_AND_BENCHMARK.md](./docs/MIGRATION_AND_BENCHMARK.md)，完整架构设计见 [ARCHITECTURE_AND_ROADMAP.md](./ARCHITECTURE_AND_ROADMAP.md)。

## 仓库结构

```text
qq-agent-rs/
├── crates/
│   ├── core/          # 对话调度、人设与上下文拼装、短气泡发送、引擎启停与日志缓冲
│   ├── storage/       # SQLite (WAL + FTS5) 数据层、分页查询与会话滚动清理
│   ├── migrator/      # data-v05 只读幂等导入器（消息 / 记忆 / 角色簿 / 知识库 / 表情包）
│   ├── onebot/        # OneBot v11 WebSocket 客户端与消息段编解码
│   ├── llm/           # OpenAI 兼容 LLM 客户端
│   ├── modules/       # 原生高频模块（上下文、翻旧账、知识库、表情包、Token 账本）
│   └── plugin-host/   # 独立子进程技能执行器（超时熔断）与 MCP stdio JSON-RPC 2.0 客户端
├── apps/
│   ├── cli/           # 无头命令行入口（serve / migrate / search / kb-search / stickers / cost / bench / plugin-run）
│   └── desktop/       # Tauri v2 桌面端（Rust IPC 后端 + 零打包 WebView2 控制台）
├── .github/workflows/ # CI 自动化测试与 Windows Release 自动构建
├── docs/              # 迁移指南与性能基准文档
├── LICENSE
└── NOTICE
```

## 维护者与致谢

本项目由 [yayaguihuo](https://github.com/yayaguihuo) 维护，采用 **MIT License** 开源，仅供个人学习与技术交流使用。

* 架构灵感、协议约定与数据兼容目标源自 **Kondius** 的 [QQ-agent](https://github.com/K0nd1us/QQ-agent)（MIT License）以及 **LancelotBruce** 维护的 [qq-agent-dfy](https://github.com/LancelotBruce/qq-agent-dfy)（MIT License）。
* 本项目为独立重写的社区实验性实现，**并非官方版本**，未获得原作者背书或担保。
* 仓库不包含任何个人账号、API Key、Cookie、聊天记录、记忆库或第三方协议端二进制文件；使用本软件产生的账号风控或数据风险由使用者自行承担。
