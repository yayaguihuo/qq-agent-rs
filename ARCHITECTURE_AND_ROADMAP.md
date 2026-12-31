# qq-agent-rs 架构设计与分阶段开发路线图

本文档用于指导 `qq-agent-rs`（基于 Rust + Tauri v2 + SQLite 的 QQ Agent 兼容重写版）的建仓、模块边界划分、数据无损迁移与分阶段交付。

## 1. 架构总览

系统拆分为**核心引擎层（纯 Rust，可无头运行）**、**存储与迁移层（SQLite WAL + FTS5）**、**桌面展现层（Tauri v2）**以及**隔离扩展层（MCP / 子进程）**四部分，确保界面与核心逻辑解耦、外部插件故障不传染主进程。

```mermaid
flowchart TB
    subgraph UI["桌面端 / 控制台 (Tauri v2 + WebView2)"]
        Panel["状态监控 / 配置 / 记忆编辑 / 会话查看"]
    end

    subgraph Core["Rust 核心引擎 (tokio 异步运行时)"]
        Bus["事件总线 & 调度器"]
        Context["上下文拼装 & 提示词引擎"]
        OneBot["OneBot v11 WS 适配层"]
        LLM["多方言 LLM 流式客户端"]
        Modules["原生内置模块 (记忆 / 翻旧账 / 知识库 / 表情 / 账本)"]
    end

    subgraph Data["存储与无损迁移层"]
        SQLite["SQLite (WAL 模式 + FTS5 全文索引)"]
        Migrator["data-v05 只读导入器"]
    end

    subgraph Plugins["隔离扩展层"]
        MCP["MCP Client (stdio / SSE)"]
        Subproc["独立子进程技能 (Python / Node)"]
    end

    Panel <-->|"Tauri IPC"| Bus
    OneBot <-->|"WS 收发"| Bus
    Bus --> Context
    Context <--> Modules
    Context <--> LLM
    Modules <--> SQLite
    Bus <--> SQLite
    Migrator -->|"只读导入"| SQLite
    Bus <-->|"超时/崩溃隔离"| MCP
    Bus <-->|"超时/崩溃隔离"| Subproc
```

## 2. Cargo Workspace 模块划分

将业务拆成职责单一的 Crate，方便先跑通无头 CLI（`apps/cli`），再无缝接入桌面端（`apps/desktop`）：

| Crate / App | 核心职责 | 关键依赖建议 |
| :--- | :--- | :--- |
| `crates/storage` | SQLite 连接池、WAL 配置、Schema 版本迁移、FTS5 检索、会话自动裁剪 | `rusqlite`（bundled + fts5）或 `sqlx` |
| `crates/migrator` | 只读扫描原版 `data-v05` 并幂等写入 SQLite，绝不修改原目录 | `serde`, `serde_json`, `walkdir` |
| `crates/onebot` | OneBot v11 正向/反向 WebSocket 连接、断线重连、CQ 码与消息段解析 | `tokio-tungstenite`, `serde` |
| `crates/llm` | OpenAI / Anthropic / Gemini API 流式请求、Tool Calling、重试与超时控制 | `reqwest`, `eventsource-stream` |
| `crates/modules` | 原生高频能力：记忆注入、翻旧账、知识库检索、表情包索引、费用账本 | `crates/storage` |
| `crates/core` | 群/私聊会话队列、并发限流、防刷屏冷却、统一配置加载与热更新 | `tokio`, `tracing` |
| `crates/plugin-host` | MCP 工具发现与调用、外部脚本子进程生命周期管理、单次调用超时熔断 | `tokio::process` |
| `apps/cli` | 轻量命令行入口：支持 `migrate`、`serve`、`bench` 子命令 | `clap` |
| `apps/desktop` | Tauri v2 桌面壳：系统托盘、IPC 接口、原生通知与控制台前端 | `tauri` v2 |

## 3. SQLite 存储设计（彻底解决卡顿与内存膨胀）

### 3.1 统一数据库配置

* 开启 `PRAGMA journal_mode = WAL;`：读写并发不互斥，写消息不再卡住界面查询。
* 开启 `PRAGMA synchronous = NORMAL;` 与独立异步写队列：兼顾落盘安全与高吞吐。
* 保留策略可配：技术调用流水表（`sessions`）默认按天数或条数自动滚动归档/清理，**独立于聊天记录表（`messages`）与记忆表（`memories`）**，避免清理流水误伤记忆。

### 3.2 核心数据表规划

| 表名 | 对应原版文件 | 用途与关键字段 | 索引 / 检索策略 |
| :--- | :--- | :--- | :--- |
| `messages` | `data-v05/messages/*.json` | 完整群/私聊历史（`id`, `chat_type`, `chat_id`, `sender_id`, `sender_name`, `content`, `raw_segments_json`, `created_at`） | `(chat_id, created_at DESC)` 复合索引 + 关联 `messages_fts`（FTS5 全文索引） |
| `memories` | `memory-plus/state.json`、`long-memory/` | 长期记忆、短期记忆、群友印象（`id`, `scope`, `target_id`, `kind`, `content`, `weight`, `updated_at`） | `(scope, target_id, kind)` 索引 |
| `char_profiles` | `char-book/book.json`、`member-aliases.json` | 角色设定、别名映射与关系记录（`id`, `entity_id`, `display_name`, `aliases_json`, `profile_json`, `updated_at`） | `entity_id` 唯一索引 |
| `kb_docs` | `knowledge-base/**/*.md` | 知识库文档分段（`id`, `category`, `title`, `file_path`, `chunk_text`, `content_hash`, `updated_at`） | 增量 hash 校验（启动不再全量重建）+ `kb_fts`（FTS5） |
| `sessions` | `data-v05/sessions/*.json` | AI 单次调用技术流水与工具调用明细（`id`, `chat_id`, `status`, `model`, `prompt_tokens`, `completion_tokens`, `cost`, `started_at`, `ended_at`, `trace_json`） | `(started_at DESC)` 索引；界面分页按需读取，**绝不全量加载进内存** |
| `stickers` | `whale-memes/catalog.json`、`stickers.json` | 表情包统一元数据与标签索引（`id`, `file_path`, `tags`, `sha256`, `file_size`, `last_used_at`） | `sha256` 去重索引，消除双重扫描 |

## 4. 原版 `data-v05` 无损迁移规范

迁移器（`crates/migrator`）必须严格遵守三条安全红线：

1. **严格只读原目录**：仅读取 `data-v05/`，绝不对原版文件夹执行写、删、改名操作；用户可随时切回原版。
2. **支持幂等重跑**：每条记录按源 ID 或内容哈希去重（`INSERT OR IGNORE` / `UPSERT`），重复执行导入不会产生重复记忆或重复消息。
3. **默认不导入历史技术流水**：`sessions/` 默认跳过（或仅可选导入最近 14 天摘要），只重点导入高价值数据：
   * `messages/*.json` → `messages` + `messages_fts`
   * `memory-plus/state.json`、`long-memory/`、`relations/` → `memories`
   * `char-book/book.json`、`member-aliases.json` → `char_profiles`
   * `knowledge-base/` → `kb_docs` + `kb_fts`
   * `whale-memes/catalog.json`、`stickers.json` → `stickers`

## 5. 扩展隔离策略（如何处理原版 60 个插件/技能）

不照搬“同进程加载 0.4 兼容层”的历史包袱，而是按调用频次和资源特性分层迁移：

1. **第一梯队 — Rust 原生内置（高频、强依赖内存与存储）**：
   * 记忆与人设：`memory-plus`、`long-memory`、`memory-lookup`、`char-book`、`relations`、`member-alias-memory`、`anchor-facts`
   * 检索与知识：`history-search`（FTS5）、`knowledge-base`
   * 统计与安全：`token-ledger`、`group-cost-report`、`reply-safety`、`mute-list`、`context-guard`
   * 媒体轻量化：统一表情包检索（合并 `reply-meme` 与 `whale-memes`）、图片体积压缩（`image-slimmer`）
2. **第二梯队 — MCP / 独立子进程按需调用（低频、依赖外部生态）**：
   * Python/多媒体重型技能（如 `sing`、`video-watch`、`tts-say`）保留原脚本，包装成独立 MCP Server 或按需拉起的子进程，设置超时熔断与内存隔离。
3. **第三梯队 — 可选定时任务（默认关闭、独立异步队列）**：
   * 网页抓取与外部轮询（如 `hot-trend-tracker`、`bili-browse`、`qzone-diary`、`stardew-pulse`）统一由可控调度器管理，失败自动退避，不再每分钟刷屏报错。

## 6. 分阶段开发路线图与验收标准

### Phase 0：仓库初始化与工程基线（第 1 周）

* **交付物**：GitHub 仓库建立（含 `README.md`、`ARCHITECTURE_AND_ROADMAP.md`、`LICENSE`、`NOTICE`、`.gitignore`）、Rust Workspace 脚手架、GitHub Actions 基础 `cargo check` / `cargo test` 流水线。
* **验收标准**：`cargo build --workspace` 零警告通过；脱敏示例配置文件 `config.example.toml` / `config.example.json` 就绪。

### Phase 1：Rust 核心引擎与无损迁移（第 2–4 周）

* **交付物**：`crates/storage`、`crates/migrator`、`crates/onebot`、`crates/llm`、`apps/cli`。
* **验收标准**：
  * 执行 `qq-agent-cli migrate --from <data-v05>` 在数秒内完成 `messages`、`memory-plus`、`char-book`、`knowledge-base` 无损导入，原目录零改动。
  * CLI 接入 OneBot v11 后可在测试群/私聊完成正常对话与流式调用。
  * **性能目标**：冷启动 `< 1 秒`，空载常驻内存 `< 50 MB`。

### Phase 2：核心高价值模块原生化（第 5–7 周）

* **交付物**：`crates/modules` 原生记忆注入、FTS5 翻旧账、增量知识库、统一表情包索引、SQLite 费用账本。
* **验收标准**：
  * 万级群聊记录关键词检索响应 `< 20 ms`。
  * 连续运行 24 小时无内存持续爬坡，无主线程阻塞卡顿。

### Phase 3：Tauri v2 桌面客户端（第 8–10 周）

* **交付物**：`apps/desktop` 桌面应用（系统托盘、实时内存/日志监控、配置面板、记忆/角色簿编辑器、分页会话调试器）。
* **验收标准**：
  * Windows 桌面安装包体积 `< 20 MB`，开启界面常驻内存明显低于原版 Electron（目标 `< 150 MB`）。
  * 界面操作与高频群聊并发时零假死。

### Phase 4：插件生态与社区开源发布（第 11–12 周）

* **交付物**：`crates/plugin-host`（MCP 协议 + 外部子进程桥接）、GitHub Releases 自动构建（`.msi` / `.exe`）、完整迁移指南与性能实测对比报告。
* **验收标准**：至少跑通 2 个外部脚本技能的隔离调用；发布 `v0.1.0` 社区预览版。

## 7. 开源与合规检查清单

每次提交代码和发布版本前，按以下清单自检：

* **隐私脱敏**：严禁提交真实 QQ 号、群号、API Key、Cookie、本地绝对路径、聊天记录或记忆库文件（在 `.gitignore` 中默认忽略 `data/`、`*.db`、`*.sqlite`、`config.local.*`）。
* **上游归属**：保留 MIT `LICENSE` 与 `NOTICE`，明确注明基于 Kondius 的 QQ Agent 与 LancelotBruce 的 `qq-agent-dfy` 进行兼容重写，不以官方名义分发。
* **可复现基准**：开源发布时附上脱敏测试数据集的生成脚本，让社区用户能自行复现“原版 vs Rust 版”的启动速度与内存对比结果。
