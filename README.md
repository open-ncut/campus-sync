# campus-sync

rclone 风格的多校校园动态同步与媒体本地化持久化工具（Rust）。

支持通过声明式 `sources.toml` 管理多平台（哆啦校圈 `dlxy`、校园喵 `xym`）与多高校动态源，将帖子、评论与附件图片/头像内容寻址（CIDv1）持久化写入 `open-campus` 共享 SQLite WAL 数据库与本地 `blobs/` 目录，并自动向 `open-campus` 注册可选 ATProto Feed。

## 快速上手

```bash
# 1. 初始化 sources.toml（默认仅启用北方工业大学，内置校园喵其余 14 所高校模板）
cargo run -- init

# 2. 查看内置学校与配置状态
cargo run -- config list
cargo run -- schools --driver xym

# 3. 按需一键启用其他高校（自动同步到共享 SQLite，open-campus 无需重启即可在 Feeds 页搜到）
cargo run -- config enable bupt-xym bjut-xym

# 4. 手动执行一次同步（含图片与头像本地下载落盘）
cargo run -- sync --all

# 5. 或后台常驻守护运行（按各源独立周期 + 驱动级限速持续同步）
cargo run -- daemon
```

## 常用子命令

| 命令 | 说明 |
| :--- | :--- |
| `campus-sync init [--force]` | 生成默认 `sources.toml` |
| `campus-sync config list / show` | 查看已配置源或完整 TOML |
| `campus-sync config enable / disable <keys...>` | 一键启停指定学校源 |
| `campus-sync config add <key> --driver <dlxy\|xym> --school-id <id> --school-name <名>` | 新增自定义学校源 |
| `campus-sync config sync-schools [--driver xym]` | 在线拉取上游学校列表并补入新学校（默认停用） |
| `campus-sync schools [--driver xym] [--live]` | 查看内置或线上学校目录 |
| `campus-sync sync [keys...] [--all] [--pages N] [--incremental] [--no-media] [--dry-run]` | 执行一次同步 |
| `campus-sync daemon [--incremental] [--no-media]` | 常驻后台守护同步（Ctrl+C 优雅退出） |
| `campus-sync status [--history N] [--json]` | 查看同步游标、帖数、本地媒体统计与运行历史 |
| `campus-sync export [--source <key>] -o backup.jsonl` | 导出帖子与评论树为 JSONL 归档 |
| `campus-sync prune [--older-than-days 14] [--dry-run]` | 清理无本地互动的旧外校帖 |
| `campus-sync verify [--json]` | 校验本地 `blobs/` 文件与 CID 哈希完整性 |

## 与 open-campus 配合使用

- 默认 `sources.toml` 指向 `../open-campus/server/data/open-campus.db` 与 `../open-campus/server/data/blobs`（可通过 `--db` / `--blob-dir` 或环境变量 `OPEN_CAMPUS_DB_PATH` / `OPEN_CAMPUS_BLOB_DIR` 覆盖）。
- 若完全交由 `campus-sync daemon` 负责同步，可在启动 `open-campus` 后端时关闭内置同步：
  ```bash
  OPEN_CAMPUS_DLXY_ENABLED=false OPEN_CAMPUS_XYM_ENABLED=false just server
  ```
- 默认首页（`all` / `campus-wall` / `xym`）仅包含本地原创与 `pinned = true` 的默认源（北方工业大学）；其他已启用学校会作为可选 Feed（如 `xym-15`）出现在前端「Feeds」发现页，支持按校名搜索与一键 Pin。

## 开发命令

`just test` 测试、`just check` 格式与 Clippy 检查、`just build` / `just release` 构建。
