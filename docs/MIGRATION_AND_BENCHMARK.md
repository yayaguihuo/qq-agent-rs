# 原版 `data-v05` 无损迁移与性能基准指南

本文档面向已经使用原版 Electron QQ Agent 的用户，介绍如何零风险迁移既有记忆、聊天记录、角色簿、知识库与表情包到 `qq-agent-rs`，并复现 SQLite (WAL + FTS5) 的检索性能基准。

## 1. 迁移安全承诺

`crates/migrator` 严格遵循三条红线：

1. **原目录只读**：绝不对原版 `data-v05` 目录执行写入、修改、删除或重命名，任何时候都可以切回原版。
2. **完全幂等**：重复执行 `migrate` 会自动跳过已导入的消息（按 `source_id`）、记忆（按 `source_id`）和未改动的知识库文档（按 FNV-1a 内容哈希），不会产生重复记录。
3. **记忆与流水解耦**：默认跳过原版 `sessions/` 里的数千个庞大调用 JSON 文件，只导入高价值数据：
   - `messages/*.json`（自动跳过 `*.bak.*`） → `messages` + `messages_fts`
   - `memory-plus/state.json` → `memories`
   - `char-book/book.json` → `char_profiles`
   - `knowledge-base/**/*.md` → `kb_docs` + `kb_fts`
   - `stickers.json` 与 `whale-memes/catalog.json` → `stickers`

## 2. 执行只读迁移

### 方式 A：命令行迁移

```powershell
cargo run --release -p qq-agent-cli -- migrate --from "你的\QQ Agent\data-v05"
```

迁移完成后，可查看 6 张核心表统计并测试检索：

```powershell
.\target\release\qq-agent-cli.exe status
.\target\release\qq-agent-cli.exe search "关键词"
.\target\release\qq-agent-cli.exe kb-search "关键词"
.\target\release\qq-agent-cli.exe stickers "关键词"
```

### 方式 B：桌面端一键迁移

运行 `cargo run --release -p qq-agent-desktop`，在左侧进入 **「无损数据迁移」**，填入原版 `data-v05` 路径后点击 **「开始只读迁移」**，导入在后台线程执行，界面全程不卡顿。

## 3. 连接 OneBot v11 协议端

1. 复制 `config.example.toml` 为 `config.local.toml`（该文件已被 `.gitignore` 忽略，切勿提交到 Git）。
2. 在 `[onebot]` 中填入本地 OneBot v11 WebSocket 服务地址（如 `ws://127.0.0.1:3001`）、对应 `access_token`（若启用鉴权）和机器人 QQ 号 `self_qq`。
3. 在 `[llm]` 中填入 OpenAI 兼容接口地址、API Key 和模型名。
4. 在 `[bot]` 中建议先在 `allow_groups` 里只填一个测试群，确认回复正常后再按需放开。

> 提示：若使用 SnowLuma 等可独立启动的 OneBot v11 协议端，建议连接其固定端口的 `ws-default`（例如 `3001`），避免随旧版 Electron 主程序重启而变更随机端口。

## 4. 可复现性能基准测试

无需任何个人数据，`qq-agent-cli` 内置了脱敏合成数据集基准测试命令（默认生成 10,000 条消息，测试后自动删除临时库）：

```powershell
.\target\release\qq-agent-cli.exe bench --count 10000
```

在普通消费级 Windows 桌面设备上，典型实测表现为：
- **冷启动**：`< 1 秒`（CLI 与 Tauri v2 均不扫描全盘会话 JSON）
- **10,000 条消息批量事务写入 + FTS5 建索引**：数百毫秒级
- **万级历史消息检索**：毫秒级响应
- **空载常驻内存**：显著低于 Electron + Node.js 架构，且长期运行不会因 `sessions` 累积而持续涨内存（内置 14 天 / 500 条滚动清理，严格隔离 `messages` 与 `memories`）
