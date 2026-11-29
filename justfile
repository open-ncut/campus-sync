# campus-sync task runner

set shell := ["bash", "-euo", "pipefail", "-c"]

bin := "cargo run --quiet --"

[private]
default:
    @just --list --unsorted

# 初始化默认 sources.toml（默认仅启用北方工业大学）
[group('常用')]
init *args:
    {{bin}} init {{args}}

# 查看所有学校源与启用状态
[group('常用')]
schools:
    {{bin}} config list

# 启用一个或多个学校源（如 just enable bupt-xym bjut-xym）
[group('常用')]
enable +keys:
    {{bin}} config enable {{keys}}

# 停用一个或多个学校源
[group('常用')]
disable +keys:
    {{bin}} config disable {{keys}}

# 同步动态与本地媒体（默认全部已启用源，如 just sync --pages 1）
[group('常用')]
sync *args:
    {{bin}} sync {{args}}

# 启动后台持续守护同步
[group('常用')]
daemon *args:
    {{bin}} daemon {{args}}

# 查看同步进度、本地媒体统计与近期记录
[group('常用')]
status:
    {{bin}} status --history 5

# 校验本地媒体 Blob 完整性
[group('常用')]
verify:
    {{bin}} verify

# 回填历史外链图片/头像为本地 Blob（可加 --dry-run）
[group('常用')]
backfill *args:
    {{bin}} backfill-media {{args}}

# 审计媒体引用（存在外链或缺失 Blob 时退出码非 0）
[group('常用')]
audit *args:
    {{bin}} audit {{args}}

# 导出帖子与评论为 JSONL 归档
[group('常用')]
export output="backup.jsonl" *args:
    {{bin}} export --output "{{output}}" {{args}}

# 运行单元测试
[group('开发')]
test:
    cargo test

# 格式检查与 Clippy 静态检查
[group('开发')]
check:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

# 格式化代码
[group('开发')]
fmt:
    cargo fmt

# 开发构建
[group('开发')]
build:
    cargo build --all-targets

# Release 构建
[group('开发')]
release:
    cargo build --release --all-targets

# 清理构建产物
[group('开发')]
clean:
    cargo clean
