# campus-sync

[![CI](https://github.com/open-ncut/campus-sync/actions/workflows/ci.yml/badge.svg)](https://github.com/open-ncut/campus-sync/actions/workflows/ci.yml)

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
| `campus-sync backfill-media [--dry-run] [--json]` | 回填历史外链图片/头像为本地 Blob，失败项直接丢弃 |
| `campus-sync audit [--json]` | 审计媒体引用，存在外链或缺失 Blob 时返回非 0 |

## 封闭媒体策略

`campus-sync` 是唯一允许访问外部图床/平台的组件。所有图片、头像与校徽都会先下载为内容寻址的本地 Blob，再写入数据库；数据库中的媒体引用只保留 `cid` 或本地 `/blobs/<cid>`。

- 下载失败的图片会被直接丢弃，绝不再写入 `/proxy/image` 或原始外链。
- `--no-media` 只复用已有 `media_cache`，不会生成外链兜底。
- 从旧版本升级时，先执行 `campus-sync backfill-media --dry-run` 查看缺口，再执行 `campus-sync backfill-media` 完成本地化；最后用 `campus-sync audit` 确认没有外链或缺失 Blob。
- 迁移认领评论也由 `campus-sync` 在同步时记录到 `claim_verifications`，open-campus 只读本地结果，不再直连上游平台。

## 与 open-campus 配合使用

- 默认 `sources.toml` 指向 `../open-campus/server/data/open-campus.db` 与 `../open-campus/server/data/blobs`（可通过 `--db` / `--blob-dir` 或环境变量 `OPEN_CAMPUS_DB_PATH` / `OPEN_CAMPUS_BLOB_DIR` 覆盖）。
- open-campus 后端不再包含内置同步逻辑，媒体与外部内容全部由 `campus-sync` 注入；可直接运行 `just server`。
- 默认首页（`all` / `campus-wall` / `xym`）仅包含本地原创与 `pinned = true` 的默认源（北方工业大学）；其他已启用学校会作为可选 Feed（如 `xym-15`）出现在前端「Feeds」发现页，支持按校名搜索与一键 Pin。

## 开发命令

`just test` 测试、`just check` 格式与 Clippy 检查、`just build` / `just release` 构建。
