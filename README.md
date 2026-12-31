# qq-agent-rs

> 基于 **Rust + Tauri v2 + SQLite** 重构的高性能、低内存 QQ AI 助手桌面客户端（面向 [Kondius/QQ-agent](https://github.com/K0nd1us/QQ-agent) 与 [LancelotBruce/qq-agent-dfy](https://github.com/LancelotBruce/qq-agent-dfy) 的社区兼容重写项目，**非官方版本**）。

## 为什么做这个项目

长期重度使用 Electron + 散装 JSON 存储架构的 QQ Agent 后，很容易遇到几个典型瓶颈：

* **会话文件无界膨胀**：历史会话长期累积到近万个 JSON 文件（数 GB）时，启动全盘扫描会直接拉高 V8 堆内存，极端情况下甚至触发 4 GB 上限静默退出。
* **同步落盘卡死主线程**：数十 MB 的会话索引缓存与活跃群聊消息文件若采用主线程同步写入，高频聊天时界面会出现明显假死。
* **后台插件与主进程耦合**：大量定时轮询或外部抓取扩展运行在同一主线程内，单个插件报错或网络阻塞就会拖慢整体响应。

**`qq-agent-rs` 的目标**是用 Rust 重写底层引擎，在**100% 兼容并无损继承原版记忆与聊天记录**的前提下，彻底解决高内存占用与日常卡顿问题，同时为遇到类似痛点的社区用户提供一份可参考的开源实现。

## 核心设计目标

* **极致轻量与流畅**：使用 Tauri v2（系统原生 WebView2）取代 Electron，消除数百 MB 浏览器运行时开销；基于 `tokio` 异步驱动网络与磁盘 I/O。
* **SQLite + FTS5 存储引擎**：以单库 SQLite（WAL 模式）替代数万个散装会话 JSON 与超大单群 JSON，实现启动零全盘扫描、异步无阻塞落盘与毫秒级历史消息全文检索。
* **老用户记忆零损失迁移**：内置只读 `data-v05` 迁移工具，原版数据目录原封不动，一键导入长期记忆（`memory-plus`）、人物簿（`char-book`）、知识库（`knowledge-base`）与完整群/私聊记录（`messages`）。
* **核心原生化 + 插件进程隔离**：记忆、翻旧账、知识库、费用统计、表情包索引等高频能力由 Rust 原生内置；低频与外部脚本类扩展通过 MCP 协议或独立子进程接入，单个插件异常绝不拖垮主程序。

## 架构对比（原版 Electron 0.5.x vs `qq-agent-rs`）

| 维度 | 原版 Electron + JSON 架构 | `qq-agent-rs`（Rust + Tauri v2） |
| :--- | :--- | :--- |
| **桌面运行时** | Electron（内置 Chromium + Node.js） | Tauri v2（Rust 后端 + 系统 WebView2） |
| **消息与会话存储** | 散装 `sessions/*.json` + 巨型单群 JSON | SQLite（WAL 模式）+ FTS5 全文索引 |
| **I/O 与并发模型** | Node 主线程（早期版本含同步落盘） | `tokio` 多线程异步调度，主界面零阻塞 |
| **记忆与翻旧账** | 全量加载或遍历大文件 | 结构化表 + FTS5 毫秒级检索，兼容原版导入 |
| **扩展隔离** | 同进程加载 + 0.4 兼容垫片 | 高频模块原生内置 + MCP / 独立子进程扩展 |
| **协议兼容** | OneBot v11 + 多方言 LLM | 保持兼容 OneBot v11（NapCat / Lagrange / LLOneBot）与主流 LLM API |

## 项目状态与路线图

项目当前处于 **Phase 0（架构设计与建仓规划）**，完整技术设计见 [ARCHITECTURE_AND_ROADMAP.md](./ARCHITECTURE_AND_ROADMAP.md)。

* **Phase 1 — Rust 核心引擎与无损数据迁移（CLI 可运行）**：搭建 Cargo Workspace、SQLite WAL/FTS5 Schema、`data-v05` 只读导入器、OneBot v11 WebSocket 收发与多方言 LLM 流式对话。
* **Phase 2 — 核心能力原生化**：原生实现记忆管理（兼容 `memory-plus` / `char-book`）、毫秒级翻旧账（FTS5）、本地知识库检索、表情包索引与 Token 账本。
* **Phase 3 — Tauri v2 桌面端**：提供系统托盘、实时内存与日志面板、配置管理、记忆与角色簿可视化编辑、会话调试视图。
* **Phase 4 — 插件生态与社区发布**：接入 MCP Server 与外部 Python/Node 技能子进程桥接，配置 GitHub Actions 自动构建 Windows 安装包，并发布同场景性能对比基准。

## 仓库计划结构

```text
qq-agent-rs/
├── crates/
│   ├── core/          # 对话调度、人设与上下文拼装、事件总线
│   ├── storage/       # SQLite (WAL + FTS5) 数据层与自动迁移
│   ├── migrator/      # data-v05 只读导入器（记忆 / 角色簿 / 知识库 / 聊天记录）
│   ├── onebot/        # OneBot v11 WebSocket 客户端与消息段编解码
│   ├── llm/           # OpenAI / Anthropic / Gemini 多方言流式客户端
│   ├── modules/       # 原生内置模块（记忆、翻旧账、知识库、表情包、账本）
│   └── plugin-host/   # MCP 客户端与外部子进程插件隔离宿主
├── apps/
│   ├── cli/           # 无头命令行启动器（Phase 1–2 调试与服务器部署）
│   └── desktop/       # Tauri v2 桌面端（Rust 胶水层 + 前端控制台）
├── docs/              # 架构设计、迁移指南与性能基准
├── LICENSE
└── NOTICE
```

## 本地构建准备

* Rust 工具链（`rustup` / `cargo`，建议最新 Stable）
* Windows 平台需预装 WebView2 Runtime（Windows 10/11 通常已自带）
* OneBot v11 协议端（如 NapCat、Lagrange 或 LLOneBot）

## 维护者与致谢

本项目由 [yayaguihuo](https://github.com/yayaguihuo) 维护，采用 **MIT License** 开源，仅供个人学习与技术交流使用。

* 架构灵感、协议约定与数据兼容目标源自 **Kondius** 的 [QQ-agent](https://github.com/K0nd1us/QQ-agent)（MIT License）以及 **LancelotBruce** 维护的 [qq-agent-dfy](https://github.com/LancelotBruce/qq-agent-dfy)（MIT License）。
* 本项目为独立重写的社区实验性实现，**并非官方版本**，未获得原作者背书或担保。
* 仓库不包含任何个人账号、API Key、Cookie、聊天记录、记忆库或第三方协议端二进制文件；使用本软件产生的账号风控或数据风险由使用者自行承担。
