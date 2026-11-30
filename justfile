# campus-sync 开发与运维命令

set shell := ["bash", "-euo", "pipefail", "-c"]

bin := "cargo run --quiet --"
dlxy_local := "../dlxy-reader"
xym_local := "../xym-reader"

[private]
default:
    @just --list --unsorted

# 用 Podman 打包采集器
[group('开发')]
[positional-arguments]
podman-build tag="local":
    podman build --layers --tag "localhost/campus-sync:$1" .

# 初始化默认 sources.toml（默认仅启用北方工业大学）
[group('常用')]
init *args:
    {{bin}} init {{args}}

# 查看所有学校源与启用状态
[group('常用')]
schools *args:
    {{bin}} config list {{args}}

# 启用一个或多个学校源（如 just enable bupt-xym bjut-xym）
[group('常用')]
enable +keys:
    {{bin}} config enable {{keys}}

# 停用一个或多个学校源
[group('常用')]
disable +keys:
    {{bin}} config disable {{keys}}

# 同步动态与本地媒体（默认全部已启用源，如 just sync --pages 1 / --retry-media-failures）
[group('常用')]
sync *args:
    {{bin}} sync {{args}}

# 离线修复所有已同步主帖和评论的标签及回复前缀
[group('常用')]
[positional-arguments]
repair-post-text *args:
    {{bin}} repair-post-text "$@"

# 启动后台持续守护同步
[group('常用')]
daemon *args:
    {{bin}} daemon {{args}}

# 查看同步进度、本地媒体统计与近期记录（默认最近 5 次，可加 --json）
[group('常用')]
status *args:
    {{bin}} status {{args}}

# 校验本地媒体 Blob 完整性
[group('常用')]
verify *args:
    {{bin}} verify {{args}}

# 回填历史外链图片/头像为本地 Blob（可加 --dry-run）
[group('常用')]
backfill *args:
    {{bin}} backfill-media {{args}}

# 审计媒体引用（存在外链或缺失 Blob 时退出码非 0）
[group('常用')]
audit *args:
    {{bin}} audit {{args}}

# 查看/清理媒体下载失败负缓存（可加 --all / --source ncut-dlxy / --clear）
[group('常用')]
media-failures *args:
    {{bin}} media-failures {{args}}

# 导出帖子与评论为 JSONL 归档
[group('常用')]
export output="backup.jsonl" *args:
    {{bin}} export --output "{{output}}" {{args}}

# 格式检查、Clippy 与锁文件校验（与 CI 一致）
[group('开发')]
check: _check-git-lock
    cargo fmt --all -- --check
    cargo clippy --all-targets -- -D warnings

# 运行单元测试与文档测试
[group('开发')]
test:
    cargo test --all-targets
    cargo test --doc

# 一键执行全部本地 CI 门禁（check + test）
[group('开发')]
ci: check test

# 格式化代码
[group('开发')]
fmt:
    cargo fmt --all

# 使用同级目录 ../dlxy-reader 与 ../xym-reader 本地源码联调检查（不污染 Cargo.lock）
[group('联调')]
check-local:
    @just _cargo-local clippy --all-targets -- -D warnings

# 使用同级目录 ../dlxy-reader 与 ../xym-reader 本地源码联调测试（不污染 Cargo.lock）
[group('联调')]
test-local:
    @just _cargo-local test --all-targets

# 拉取上游最新 dlxy-reader / xym-reader 提交并更新 Cargo.lock
[group('联调')]
update-readers:
    cargo update -p dlxy-reader -p xym-reader

# 开发构建
[group('构建')]
build:
    cargo build --all-targets

# Release 构建
[group('构建')]
release:
    cargo build --release --all-targets

# 清理构建产物
[group('构建')]
clean:
    cargo clean

[private]
_check-git-lock:
    @for pkg in dlxy-reader xym-reader; do \
        if ! grep -A 3 "name = \"$pkg\"" Cargo.lock | grep -q 'source = "git+https://github.com/open-ncut/'; then \
            echo "error: Cargo.lock 中 $pkg 缺少远端 git source（请勿提交本地 path patch 锁文件）" >&2; \
            exit 1; \
        fi; \
    done

[private]
_cargo-local +args:
    @for dir in "{{dlxy_local}}" "{{xym_local}}"; do \
        if [ ! -f "$dir/Cargo.toml" ]; then \
            echo "error: 未找到本地仓库 $dir/Cargo.toml" >&2; \
            exit 1; \
        fi; \
    done; \
    dlxy_abs="$(cd "{{dlxy_local}}" && pwd)"; \
    xym_abs="$(cd "{{xym_local}}" && pwd)"; \
    lock_bak="$(mktemp)"; \
    cp Cargo.lock "$lock_bak"; \
    trap 'cp "$lock_bak" Cargo.lock && rm -f "$lock_bak"' EXIT INT TERM; \
    cargo \
        --config "patch.\"https://github.com/open-ncut/dlxy-reader.git\".dlxy-reader.path=\"$dlxy_abs\"" \
        --config "patch.\"https://github.com/open-ncut/xym-reader.git\".xym-reader.path=\"$xym_abs\"" \
        {{args}}
