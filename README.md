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
| `campus-sync digest [--events] [--event-rules events.toml] [--format markdown\|json]` | 生成热门动态简报或跨平台事件时间线 |
| `campus-sync export [--source <key>] -o backup.jsonl` | 导出帖子与评论树为 JSONL 归档 |
| `campus-sync pack -o campus.tar [--source <key>] [--base previous.tar]` | 打包校园帖子、评论与本地图片 |
| `campus-sync pack verify campus.tar [--base previous.tar]` | 校验完整或增量资料包 |
| `campus-sync replay fixture.jsonl` | 离线重放采集批次，输出入库变化 |
| `campus-sync prune [--older-than-days 14] [--dry-run]` | 清理无本地互动的旧外校帖 |
| `campus-sync verify [--json]` | 校验本地 `blobs/` 文件与 CID 哈希完整性 |
| `campus-sync backfill-media [--dry-run] [--json]` | 回填历史外链图片/头像为本地 Blob，失败项直接丢弃 |
| `campus-sync audit [--json]` | 审计媒体引用，存在外链或缺失 Blob 时返回非 0 |

## 校园事件简报

`campus-sync digest --events --hours 24` 从现有 SQLite 只读生成 Markdown。北方工业大学在两平台上的学校编号归到同一所学校，其余学校按平台和学校编号匹配。同校帖子在正文归一化后相同且本地附件集合一致时合并出处。纯文本至少需有 12 个字符才参与自动合并。共用图片或正文相同但附件不同的帖子会列为待确认关联。

把已确认属于同一事项的原帖 URI 填入 `events.toml`，同一事件可逐步追加新进展。

```toml
[[events]]
id = "north-gate"
title = "北门临时管制"
posts = [
  "at://did:plc:example/app.bsky.feed.post/dlxy123",
  "at://did:plc:example/app.bsky.feed.post/xym456",
]
```

```bash
campus-sync digest --events --event-rules events.toml --limit 10 --format json
```

简报按最近进展排列。同一进展以所选来源在本地留存的最早匹配帖子为准，只有转载落在时间窗口内时，该进展不会触发简报。已确认事件有新进展时，同时呈现规则中列出的历史。每条进展保留窗口内和规则中列出的出处，若库中还有更早的匹配原帖，也会补入该原帖。`--source` 同时限制原帖查找、历史和关联建议。

账号迁移后，规则中的旧 URI 会跟随服务器记录的重定向。指向同一帖子的多个 URI 可以列在同一事件中，分属不同事件时会报错。

## 离线资料包

从本地 SQLite 和 Blob 打包公开同步帖及其同步评论。通过 `--source` 限定同步源，可重复使用 `--post <URI>` 选取主帖，或用 `--event <ID> --event-rules events.toml` 选取已确认事件。输出路径须为新文件。

```bash
campus-sync pack --event north-gate --event-rules events.toml -o north-gate.tar
campus-sync pack verify north-gate.tar
campus-sync pack --event north-gate --event-rules events.toml --base north-gate.tar -o north-gate-update.tar
campus-sync pack verify north-gate-update.tar --base north-gate.tar
```

解包后打开 `posts.md` 阅读帖子和评论。`manifest.json` 记录内容摘要及附件 CID 和大小。完整包按 CID 去重保存附件，增量包复用上一版清单中的附件。将各版按顺序解到同一目录即可浏览最新内容。如果连续发出增量包，可逐版带上各自的上一版 TAR 做完整性校验。

## 离线重放

```bash
cargo run -- replay tests/fixtures/replay-north-gate.ndjson
```

JSONL 首行声明 `version`、固定时钟 `now` 和 `sources`，后续每行用 `source` 和 `posts` 指定一个采集批次。批次中的帖子和评论使用同步器的 `UnifiedPost`、`UnifiedComment` 字段。首行和各批次可用 `media` 将图片 URL 映射到 `cid` 以及可选的 `width`、`height`，后续批次沿用已有映射。

重放使用内存 SQLite。报告按外部记录 ID 列出每批次新增或变化的帖子和评论，保留评论的父帖、根帖、作者及附件信息。样例展示先到的回复、后到的父评论和补录图片。

## 封闭媒体策略

`campus-sync` 是唯一允许访问外部图床/平台的组件。所有图片、头像与校徽都会先下载为内容寻址的本地 Blob，再写入数据库；数据库中的媒体引用只保留 `cid` 或本地 `/blobs/<cid>`。

- 下载失败的图片会被直接丢弃，绝不再写入 `/proxy/image` 或原始外链。
- `--no-media` 只复用已有 `media_cache`，不会生成外链兜底。
- 从旧版本升级时，先执行 `campus-sync backfill-media --dry-run` 查看缺口，再执行 `campus-sync backfill-media` 完成本地化；最后用 `campus-sync audit` 确认没有外链或缺失 Blob。
- 迁移认领评论也由 `campus-sync` 在同步时记录到 `claim_verifications`，open-campus 只读本地结果，不再直连上游平台。

## 与 open-campus 配合使用

- 升级后首次正式同步或启动 `daemon` 时，采集器会修复库中校园源主帖和评论的标签，并删除评论开头的「回复 @…」前缀。运行 `just repair-post-text` 可离线修复存量记录。
- 默认 `sources.toml` 指向 `../open-campus/server/data/open-campus.db` 与 `../open-campus/server/data/blobs`（可通过 `--db` / `--blob-dir` 或环境变量 `OPEN_CAMPUS_DB_PATH` / `OPEN_CAMPUS_BLOB_DIR` 覆盖）。
- open-campus 后端不再包含内置同步逻辑，媒体与外部内容全部由 `campus-sync` 注入；可直接运行 `just server`。
- 默认首页（`all` / `campus-wall` / `xym`）仅包含本地原创与 `pinned = true` 的默认源（北方工业大学）；其他已启用学校会作为可选 Feed（如 `xym-15`）出现在前端「Feeds」发现页，支持按校名搜索与一键 Pin。

## 开发命令

`just test` 测试、`just check` 格式与 Clippy 检查、`just build` / `just release` 构建。

## Podman 镜像

`just podman-build` 生成 `localhost/campus-sync:local`。运行 `podman run --rm localhost/campus-sync:local --help` 查看 CLI。镜像默认运行 `daemon`，从 `/etc/open-campus/sources.toml` 读取配置，将 SQLite 和 Blob 写入 `/var/lib/open-campus`。

[Podman 流水线](.github/workflows/container.yml)在 PR 验证镜像，推送 `main`、`staging` 或 `v*` Git tag 时向 `ghcr.io/open-ncut/campus-sync` 发布。默认构建 `linux/amd64`，手动触发可选择同时构建 `linux/arm64`。与 API 共享数据卷的启动方式见 [Open Campus Podman 部署](https://github.com/open-ncut/open-campus/tree/main/deploy/podman)。
