#![allow(clippy::doc_markdown)]

mod offline;
mod reports;

use anyhow::{Context, Result, bail};
use campus_sync::config::{
    AppConfig, BUILTIN_XYM_SCHOOLS, DEFAULT_CONFIG_FILE, DriverKind, SourceConfig,
};
use campus_sync::driver::driver_for;
use campus_sync::engine::{SyncEngine, SyncRunOptions};
use campus_sync::store::{SqliteStore, archive};
use clap::{Args, Parser, Subcommand};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(
    name = "campus-sync",
    version,
    about = "rclone 风格的多校校园动态同步与媒体本地化持久化工具"
)]
struct Cli {
    /// 配置文件路径（默认 ./sources.toml）
    #[arg(short, long, global = true, env = "CAMPUS_SYNC_CONFIG", default_value = DEFAULT_CONFIG_FILE)]
    config: PathBuf,

    /// 覆盖配置中的 SQLite 数据库路径
    #[arg(long, global = true, env = "OPEN_CAMPUS_DB_PATH")]
    db: Option<PathBuf>,

    /// 覆盖配置中的本地媒体 Blob 目录
    #[arg(long, global = true, env = "OPEN_CAMPUS_BLOB_DIR")]
    blob_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 初始化默认 sources.toml（默认仅启用北方工业大学，内置校园喵其余 14 所高校模板）
    Init {
        /// 若配置文件已存在则强制覆盖
        #[arg(long)]
        force: bool,
    },

    /// 管理同步源配置（类似 rclone config）
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// 查看上游支持的学校目录
    Schools {
        /// 数据源驱动：xym 或 dlxy
        #[arg(short, long, default_value = "xym")]
        driver: DriverKind,

        /// 实时请求上游接口获取最新学校列表（默认优先使用内置目录）
        #[arg(long)]
        live: bool,
    },

    /// 执行一次同步（拉取帖子、评论并本地化下载图片 Blob）
    Sync(SyncArgs),

    /// 修复库中所有校园源主帖及评论的标签和回复前缀
    RepairPostText,

    /// 后台常驻守护模式：按各源独立周期持续同步并本地持久化
    Daemon {
        /// 仅增量拉取新帖（按 sync_state.last_post_id 截止）
        #[arg(long)]
        incremental: bool,

        /// 跳过图片与头像本地下载
        #[arg(long)]
        no_media: bool,

        /// 忽略媒体失败负缓存，重新尝试此前失败的 URL
        #[arg(long)]
        retry_media_failures: bool,
    },

    /// 查看所有源的同步进度、落库数量与本地媒体统计
    Status {
        /// 显示最近 N 条同步运行记录
        #[arg(long, default_value_t = 5)]
        history: usize,

        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },

    /// 检查启用源的新鲜度与连续失败次数（超出阈值时返回非零状态）
    Health(reports::HealthArgs),

    /// 汇总指定时段内的校园热门动态
    Digest(reports::DigestArgs),

    /// 将持久化数据导出为 JSONL 归档文件
    Export {
        /// 仅导出指定 source_key（省略则导出全部源）
        #[arg(short, long)]
        source: Option<String>,

        /// 输出 JSONL 文件路径
        #[arg(short, long)]
        output: PathBuf,
    },

    /// 打包公开校园帖子及本地附件，或校验已有资料包
    Pack(offline::PackArgs),

    /// 在临时 SQLite 中重放采集夹具并输出各批次的变化
    Replay(offline::ReplayArgs),

    /// 清理超过指定天数的无本地互动外校旧帖
    Prune {
        /// 清理早于 N 天前的帖子
        #[arg(long, default_value_t = 14)]
        older_than_days: i64,

        /// 同时清理 pinned 默认源（默认仅清理外校可选源）
        #[arg(long)]
        include_pinned: bool,

        /// 仅预览待清理数量，不执行删除
        #[arg(long)]
        dry_run: bool,
    },

    /// 校验本地 blobs 目录与 SQLite 记录的 CID 完整性
    Verify {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },

    /// 回填历史外链图片/头像：下载为本地 Blob，失败项直接丢弃，绝不保留外链
    BackfillMedia {
        /// 只统计，不下载、不写库
        #[arg(long)]
        dry_run: bool,

        /// 忽略媒体失败负缓存，重新尝试此前失败的 URL
        #[arg(long)]
        retry_media_failures: bool,

        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },

    /// 查看或清理媒体下载失败负缓存
    MediaFailures {
        /// 包含已过冷却期、等待重试的记录
        #[arg(long)]
        all: bool,

        /// 只显示/清理指定源
        #[arg(long)]
        source: Option<String>,

        /// 清空匹配的记录（下次同步会立即重新尝试）
        #[arg(long)]
        clear: bool,

        /// 最多显示多少条
        #[arg(long, default_value_t = 50)]
        limit: usize,

        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },

    /// 审计媒体引用：存在外链或缺失 Blob 时返回非 0
    Audit {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// 列出所有已配置的数据源
    List {
        /// 仅显示已启用的源
        #[arg(long)]
        enabled_only: bool,
    },
    /// 启用一个或多个数据源（并立即同步到 SQLite sync_sources）
    Enable {
        /// 要启用的 source_key 列表（例如 bupt-xym bjut-xym）
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// 停用一个或多个数据源
    Disable {
        /// 要停用的 source_key 列表
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// 新增自定义学校数据源（支持 dlxy 与 xym）
    Add(AddSourceArgs),
    /// 删除指定数据源
    Remove {
        /// 要删除的 source_key
        key: String,
    },
    /// 在线拉取上游学校列表，将未收录学校自动补入配置文件（默认 disabled）
    SyncSchools {
        /// 数据源驱动
        #[arg(short, long, default_value = "xym")]
        driver: DriverKind,
    },
    /// 打印当前完整配置
    Show,
}

#[derive(Debug, Args)]
struct AddSourceArgs {
    /// 唯一源键名（例如 ustb-dlxy）
    key: String,

    /// 驱动类型（dlxy 或 xym）
    #[arg(short, long)]
    driver: DriverKind,

    /// 上游 school_id
    #[arg(long)]
    school_id: u64,

    /// 学校名称
    #[arg(long)]
    school_name: String,

    /// Feed 展示名称（默认自动生成）
    #[arg(long)]
    display_name: Option<String>,

    /// Feed 描述
    #[arg(long)]
    description: Option<String>,

    /// ATProto Feed rkey（默认 <driver>-<school_id>）
    #[arg(long)]
    feed_rkey: Option<String>,

    /// 同步周期（秒）
    #[arg(long)]
    interval_secs: Option<u64>,

    /// 每次同步页数
    #[arg(long)]
    pages: Option<usize>,

    /// 是否纳入默认置顶主信息流（默认 false，作为可选 Feed）
    #[arg(long)]
    pinned: bool,

    /// 添加时设为禁用状态（默认启用）
    #[arg(long)]
    disabled: bool,

    /// 可选校徽图片 URL
    #[arg(long)]
    logo_url: Option<String>,

    /// 可选鉴权 token（仅 dlxy）
    #[arg(long)]
    token: Option<String>,
}

#[derive(Debug, Args)]
struct SyncArgs {
    /// 要同步的源名称（省略则同步全部已启用源）
    sources: Vec<String>,

    /// 同步全部已启用源
    #[arg(long)]
    all: bool,

    /// 覆盖每次拉取页数
    #[arg(long)]
    pages: Option<usize>,

    /// 增量拉取（按上次同步的最大 post_id 停止）
    #[arg(long)]
    incremental: bool,

    /// 不拉取评论
    #[arg(long)]
    no_comments: bool,

    /// 不本地下载图片与头像
    #[arg(long)]
    no_media: bool,

    /// 演习模式：只拉取与统计，不写入数据库或落盘媒体
    #[arg(long)]
    dry_run: bool,

    /// 最大并发同步源数量
    #[arg(long, default_value_t = 2)]
    concurrency: usize,

    /// 忽略媒体失败负缓存，重新尝试此前失败的 URL
    #[arg(long)]
    retry_media_failures: bool,

    /// 以 JSON 格式输出同步报告
    #[arg(long)]
    json: bool,
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "campus_sync=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let config_path = cli.config;
    let db_override = cli.db;
    let blob_override = cli.blob_dir;

    let report_storage = || {
        load_effective_config(
            &config_path,
            db_override.as_deref(),
            blob_override.as_deref(),
        )
        .map(|cfg| cfg.storage)
    };
    match cli.command {
        Commands::Health(args) => args.run(&SqliteStore::open(report_storage()?)?),
        Commands::Digest(args) => args.run(report_storage()?),
        Commands::Pack(args) => args.run(report_storage),
        Commands::Replay(args) => args.run(),
        Commands::Init { force } => cmd_init(&config_path, force),
        Commands::Config { action } => {
            cmd_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
                action,
            )
            .await
        }
        Commands::Schools { driver, live } => cmd_schools(driver, live).await,
        Commands::Sync(args) => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            cmd_sync(cfg, args).await
        }
        Commands::RepairPostText => {
            let store = SqliteStore::open(report_storage()?)?;
            let updated = store.repair_imported_post_text()?;
            println!("已修复 {updated} 条校园源主帖或评论");
            Ok(())
        }
        Commands::Daemon {
            incremental,
            no_media,
            retry_media_failures,
        } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let engine = SyncEngine::new(cfg)?;
            engine
                .run_daemon(SyncRunOptions {
                    incremental,
                    download_media: !no_media,
                    retry_media_failures,
                    ..SyncRunOptions::default()
                })
                .await
        }
        Commands::Status { history, json } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            cmd_status(&cfg, history, json)
        }
        Commands::Export { source, output } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let store = SqliteStore::open(cfg.storage)?;
            let count = archive::export_to_jsonl(&store, source.as_deref(), &output)?;
            println!("已导出 {count} 条主帖（含评论树）到 {}", output.display());
            Ok(())
        }
        Commands::Prune {
            older_than_days,
            include_pinned,
            dry_run,
        } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let store = SqliteStore::open(cfg.storage)?;
            let report = store.prune_old_posts(older_than_days, include_pinned, dry_run)?;
            if dry_run {
                println!(
                    "[dry-run] 发现 {} 条超过 {older_than_days} 天且无本地互动的可清理主帖",
                    report.candidate_roots
                );
            } else {
                println!(
                    "已清理 {} 条主帖（共删除 {} 条帖子/评论记录）",
                    report.candidate_roots, report.deleted_posts
                );
            }
            Ok(())
        }
        Commands::Verify { json } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let store = SqliteStore::open(cfg.storage)?;
            let report = store.verify_blobs()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Blob 校验完成：共检查 {} 个，有效 {} 个，缺失 {} 个，哈希不一致 {} 个",
                    report.total_checked,
                    report.valid,
                    report.missing_files.len(),
                    report.hash_mismatches.len()
                );
                for cid in &report.missing_files {
                    println!("  [MISSING]  {cid}");
                }
                for cid in &report.hash_mismatches {
                    println!("  [CORRUPT]  {cid}");
                }
            }
            if !report.missing_files.is_empty() || !report.hash_mismatches.is_empty() {
                bail!("blob integrity check failed");
            }
            Ok(())
        }
        Commands::BackfillMedia {
            dry_run,
            retry_media_failures,
            json,
        } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let engine = SyncEngine::new(cfg)?;
            let report = engine.backfill_media(dry_run, retry_media_failures).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if dry_run {
                println!(
                    "[dry-run] 发现 {} 个待本地化外链，其中 {} 个已命中缓存，{} 个需要下载",
                    report.urls_found,
                    report.urls_cached,
                    report.urls_found.saturating_sub(report.urls_cached)
                );
            } else {
                println!(
                    "媒体回填完成：外链 {}，缓存命中 {}，下载 {}，失败 {}，冷却跳过 {}；帖子更新 {}，丢弃图片 {}；用户更新 {}，丢弃头像 {}，丢弃横幅 {}",
                    report.urls_found,
                    report.urls_cached,
                    report.urls_downloaded,
                    report.urls_failed,
                    report.urls_cooldown,
                    report.posts_updated,
                    report.images_dropped,
                    report.users_updated,
                    report.avatars_dropped,
                    report.banners_dropped,
                );
                for url in &report.failures {
                    println!("  [FAILED]  {url}");
                }
            }
            if report.urls_failed > 0 {
                bail!(
                    "media backfill completed with {} failed downloads",
                    report.urls_failed
                );
            }
            if report.urls_cooldown > 0 {
                bail!(
                    "media backfill incomplete: {} URL(s) are cooling down; rerun with --retry-media-failures or clear `campus-sync media-failures --clear`",
                    report.urls_cooldown
                );
            }
            Ok(())
        }
        Commands::MediaFailures {
            all,
            source,
            clear,
            limit,
            json,
        } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let store = SqliteStore::open(cfg.storage)?;
            if clear {
                let removed = store.clear_media_failures(source.as_deref())?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "cleared": removed,
                            "source": source,
                        }))?
                    );
                } else {
                    println!("已清理 {removed} 条媒体失败记录");
                }
                return Ok(());
            }
            let rows = store.list_media_failures(all, source.as_deref(), limit)?;
            let summary = store.media_failure_summary()?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "summary": summary,
                        "failures": rows,
                    }))?
                );
                return Ok(());
            }
            println!(
                "媒体失败负缓存：活跃 {} / 总计 {}",
                summary.active, summary.total
            );
            if rows.is_empty() {
                println!("（没有匹配的记录）");
                return Ok(());
            }
            println!(
                "{:<13} {:<8} {:<6} {:<20} URL / ERROR",
                "SOURCE", "RETRY_AFTER", "TRIES", "LAST_TRY"
            );
            println!("{}", "-".repeat(110));
            for row in &rows {
                println!(
                    "{:<13} {:<8} {:<6} {:<20} {}",
                    row.source_key.as_deref().unwrap_or("-"),
                    row.retry_after.get(..19).unwrap_or(&row.retry_after),
                    row.attempts,
                    row.last_tried_at.get(..19).unwrap_or(&row.last_tried_at),
                    row.url
                );
                println!(
                    "  [{}] {}",
                    if row.permanent {
                        " PERMANENT "
                    } else {
                        " TRANSIENT "
                    },
                    row.error
                );
            }
            Ok(())
        }
        Commands::Audit { json } => {
            let cfg = load_effective_config(
                &config_path,
                db_override.as_deref(),
                blob_override.as_deref(),
            )?;
            let store = SqliteStore::open(cfg.storage)?;
            let report = store.audit_media()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "媒体审计：引用 {} 个，本地 {} 个，外链 {} 个，缺失 Blob {} 个",
                    report.total_refs,
                    report.local_refs,
                    report.external_refs.len(),
                    report.missing_blob_refs.len()
                );
                for item in &report.external_refs {
                    println!("  [EXTERNAL]  {item}");
                }
                for item in &report.missing_blob_refs {
                    println!("  [MISSING]  {item}");
                }
            }
            if !report.external_refs.is_empty() || !report.missing_blob_refs.is_empty() {
                bail!("media audit failed: external or missing media references remain");
            }
            Ok(())
        }
    }
}

fn load_effective_config(
    config_path: &Path,
    db_override: Option<&Path>,
    blob_override: Option<&Path>,
) -> Result<AppConfig> {
    let mut cfg = if config_path.exists() {
        AppConfig::load(config_path)?
    } else {
        AppConfig::default()
    };
    if let Some(db) = db_override {
        cfg.storage.db_path = db.to_path_buf();
    }
    if let Some(blob_dir) = blob_override {
        cfg.storage.blob_dir = blob_dir.to_path_buf();
    }
    Ok(cfg)
}

fn cmd_init(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "config file {} already exists; pass --force to overwrite",
            path.display()
        );
    }
    let cfg = AppConfig::default();
    cfg.save_atomic(path)?;
    println!("已初始化配置：{}", path.display());
    println!(
        "  默认启用：ncut-dlxy (北方工业大学·哆啦校圈 id=12), ncut-xym (北方工业大学·校园喵 id=3)"
    );
    println!(
        "  其余 14 所校园喵高校已内置为可选模板，运行 `campus-sync config list` 查看，`campus-sync config enable <key>` 一键启用。"
    );
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn cmd_config(
    path: &Path,
    db_override: Option<&Path>,
    blob_override: Option<&Path>,
    action: ConfigAction,
) -> Result<()> {
    match action {
        ConfigAction::List { enabled_only } => {
            let cfg = if path.exists() {
                AppConfig::load_raw(path)?
            } else {
                AppConfig::default()
            };
            println!(
                "{:<14} {:<6} {:>4} {:<8} {:<7} {:<14} SCHOOL",
                "KEY", "DRIVER", "ID", "ENABLED", "PINNED", "FEED_RKEY"
            );
            println!("{}", "-".repeat(78));
            for (key, src) in &cfg.sources {
                if enabled_only && !src.enabled {
                    continue;
                }
                println!(
                    "{:<14} {:<6} {:>4} {:<8} {:<7} {:<14} {}",
                    key,
                    src.driver.as_str(),
                    src.school_id,
                    if src.enabled { "yes" } else { "no" },
                    if src.pinned { "yes" } else { "no" },
                    src.feed_rkey,
                    src.school_name
                );
            }
            Ok(())
        }
        ConfigAction::Enable { keys } => {
            let mut cfg = load_or_create_raw(path)?;
            for key in &keys {
                let Some(src) = cfg.sources.get_mut(key) else {
                    bail!(
                        "unknown source '{key}'; run `campus-sync config list` to check available keys"
                    );
                };
                src.enabled = true;
                println!(
                    "已启用：{key} ({} · {} id={})",
                    src.school_name,
                    src.driver.label_zh(),
                    src.school_id
                );
            }
            cfg.save_atomic(path)?;
            sync_registry_to_db(path, db_override, blob_override)?;
            Ok(())
        }
        ConfigAction::Disable { keys } => {
            let mut cfg = load_or_create_raw(path)?;
            for key in &keys {
                let Some(src) = cfg.sources.get_mut(key) else {
                    bail!("unknown source '{key}'");
                };
                src.enabled = false;
                println!("已停用：{key} ({})", src.school_name);
            }
            cfg.save_atomic(path)?;
            sync_registry_to_db(path, db_override, blob_override)?;
            Ok(())
        }
        ConfigAction::Add(args) => {
            let mut cfg = load_or_create_raw(path)?;
            if cfg.sources.contains_key(&args.key) {
                bail!("source '{}' already exists", args.key);
            }
            let feed_rkey = args
                .feed_rkey
                .unwrap_or_else(|| format!("{}-{}", args.driver.as_str(), args.school_id));
            let display_name = args
                .display_name
                .unwrap_or_else(|| format!("{} · {}", args.driver.label_zh(), args.school_name));
            let description = args.description.unwrap_or_else(|| {
                format!(
                    "来自{}「{}」的实时同步内容",
                    args.driver.label_zh(),
                    args.school_name
                )
            });
            cfg.sources.insert(
                args.key.clone(),
                SourceConfig {
                    driver: args.driver,
                    school_id: args.school_id,
                    school_name: args.school_name.clone(),
                    display_name,
                    description,
                    feed_rkey,
                    enabled: !args.disabled,
                    pinned: args.pinned,
                    interval_secs: args.interval_secs,
                    pages: args.pages,
                    with_comments: None,
                    all_comment_pages: None,
                    logo_url: args.logo_url,
                    token: args.token,
                },
            );
            cfg.save_atomic(path)?;
            sync_registry_to_db(path, db_override, blob_override)?;
            println!(
                "已添加源：{} ({} school_id={}, {})",
                args.key, args.driver, args.school_id, args.school_name
            );
            Ok(())
        }
        ConfigAction::Remove { key } => {
            let mut cfg = load_or_create_raw(path)?;
            if cfg.sources.remove(&key).is_none() {
                bail!("unknown source '{key}'");
            }
            cfg.save_atomic(path)?;
            sync_registry_to_db(path, db_override, blob_override)?;
            println!("已删除源：{key}");
            Ok(())
        }
        ConfigAction::SyncSchools { driver } => {
            let mut cfg = load_or_create_raw(path)?;
            let drv = driver_for(driver);
            let schools = tokio::task::spawn_blocking(move || drv.list_schools())
                .await
                .context("list_schools task panicked")??;
            let mut added = 0usize;
            for school in schools {
                let already = cfg
                    .sources
                    .values()
                    .any(|s| s.driver == driver && s.school_id == school.id);
                if already {
                    continue;
                }
                let key = format!("{}-{}", driver.as_str(), school.id);
                cfg.sources.insert(
                    key.clone(),
                    SourceConfig {
                        driver,
                        school_id: school.id,
                        school_name: school.name.clone(),
                        display_name: format!("{} · {}", driver.label_zh(), school.name),
                        description: format!(
                            "来自{}「{}」的实时同步内容",
                            driver.label_zh(),
                            school.name
                        ),
                        feed_rkey: key,
                        enabled: false,
                        pinned: false,
                        interval_secs: Some(600),
                        pages: Some(2),
                        with_comments: Some(true),
                        all_comment_pages: Some(true),
                        logo_url: school.logo_url,
                        token: None,
                    },
                );
                added += 1;
            }
            cfg.save_atomic(path)?;
            println!(
                "上游共返回学校列表，新增 {added} 所可选学校到 {}",
                path.display()
            );
            Ok(())
        }
        ConfigAction::Show => {
            let cfg = if path.exists() {
                AppConfig::load_raw(path)?
            } else {
                AppConfig::default()
            };
            println!("{}", toml::to_string_pretty(&cfg)?);
            Ok(())
        }
    }
}

fn load_or_create_raw(path: &Path) -> Result<AppConfig> {
    if path.exists() {
        AppConfig::load_raw(path)
    } else {
        Ok(AppConfig::default())
    }
}

fn sync_registry_to_db(
    config_path: &Path,
    db_override: Option<&Path>,
    blob_override: Option<&Path>,
) -> Result<()> {
    let mut resolved = AppConfig::load(config_path)?;
    if let Some(db) = db_override {
        resolved.storage.db_path = db.to_path_buf();
    }
    if let Some(blob) = blob_override {
        resolved.storage.blob_dir = blob.to_path_buf();
    }
    if resolved.storage.db_path.exists() {
        let store = SqliteStore::open(resolved.storage.clone())?;
        store.register_sources(&resolved, &HashMap::new())?;
    }
    Ok(())
}

async fn cmd_schools(driver: DriverKind, live: bool) -> Result<()> {
    if !live && driver == DriverKind::Xym {
        println!(
            "{:<12} {:>4}  SCHOOL (内置目录，可加 --live 查线上)",
            "KEY", "ID"
        );
        println!("{}", "-".repeat(52));
        for s in BUILTIN_XYM_SCHOOLS {
            println!("{:<12} {:>4}  {}", s.key, s.school_id, s.name);
        }
        return Ok(());
    }
    let drv = driver_for(driver);
    let schools = tokio::task::spawn_blocking(move || drv.list_schools())
        .await
        .context("list_schools task panicked")??;
    println!("{:<8} {:>4}  SCHOOL", "DRIVER", "ID");
    println!("{}", "-".repeat(48));
    for s in schools {
        println!("{:<8} {:>4}  {}", s.driver.as_str(), s.id, s.name);
    }
    Ok(())
}

async fn cmd_sync(cfg: AppConfig, args: SyncArgs) -> Result<()> {
    let targets = cfg.select_sources(&args.sources, args.all)?;
    if targets.is_empty() {
        println!("没有需要同步的启用源。请先运行 `campus-sync config enable <key>`。");
        return Ok(());
    }
    let engine = SyncEngine::new(cfg)?;
    let opts = SyncRunOptions {
        pages_override: args.pages,
        incremental: args.incremental,
        with_comments_override: args.no_comments.then_some(false),
        download_media: !args.no_media,
        dry_run: args.dry_run,
        concurrency: args.concurrency.max(1),
        retry_media_failures: args.retry_media_failures,
    };
    let reports = engine.sync_many(targets, &opts).await?;

    let has_err = reports.iter().any(|r| r.error.is_some());
    if args.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
        if has_err {
            bail!("one or more sources failed to sync");
        }
        return Ok(());
    }

    for r in &reports {
        if let Some(err) = &r.error {
            println!(
                "[FAIL] {:<12} ({})  error: {}",
                r.source_key, r.school_name, err
            );
        } else {
            let tag = if r.dry_run { "DRY " } else { "OK  " };
            println!(
                "[{tag}] {:<12} ({})  posts={}/{} comments={} media=+{} (cached={}, fail={}, cooldown={}, {}) {}ms",
                r.source_key,
                r.school_name,
                r.posts_upserted,
                r.posts_fetched,
                r.comments_upserted,
                r.media_downloaded,
                r.media_cached,
                r.media_failed,
                r.media_cooldown_skipped,
                format_bytes(r.bytes_downloaded),
                r.elapsed_ms,
            );
            for warning in &r.warnings {
                println!("       [WARN] {}: {warning}", r.source_key);
            }
        }
    }
    if has_err {
        bail!("one or more sources failed to sync");
    }
    Ok(())
}

fn cmd_status(cfg: &AppConfig, history: usize, json: bool) -> Result<()> {
    let store = SqliteStore::open(cfg.storage.clone())?;
    let rows = store.list_status(cfg)?;
    let media = store.media_summary()?;
    let media_failures = store.media_failure_summary()?;
    let runs = if history > 0 {
        store.recent_runs(history)?
    } else {
        vec![]
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "db_path": cfg.storage.db_path,
                "blob_dir": cfg.storage.blob_dir,
                "media": media,
                "media_failures": media_failures,
                "sources": rows,
                "recent_runs": runs,
            }))?
        );
        return Ok(());
    }

    println!("DB:    {}", cfg.storage.db_path.display());
    println!(
        "Blobs: {} ({} files, {} URLs cached, {})",
        cfg.storage.blob_dir.display(),
        media.total_blobs,
        media.cached_urls,
        format_bytes(media.total_bytes.max(0) as u64)
    );
    println!(
        "Media: {} active failure(s) / {} tracked URL(s)",
        media_failures.active, media_failures.total
    );
    println!();
    println!(
        "{:<13} {:<5} {:>3} {:<4} {:>6} {:>5} {:<20} SCHOOL / ERROR",
        "SOURCE", "DRV", "ID", "ON", "POSTS", "MFAIL", "LAST_SYNCED"
    );
    println!("{}", "-".repeat(92));
    for r in &rows {
        let synced = r
            .last_synced_at
            .as_deref()
            .map_or("-", |s| s.get(..19).unwrap_or(s));
        let tail = match &r.last_error {
            Some(e) => format!("{} [ERR: {e}]", r.school_name),
            None => r.school_name.clone(),
        };
        println!(
            "{:<13} {:<5} {:>3} {:<4} {:>6} {:>5} {:<20} {}",
            r.source_key,
            r.driver,
            r.school_id,
            if r.enabled { "yes" } else { "no" },
            r.posts_synced,
            r.media_failures,
            synced,
            tail
        );
    }

    if !runs.is_empty() {
        println!("\n最近 {} 次运行记录：", runs.len());
        for run in &runs {
            println!(
                "  #{} [{}] {:<12} posts={}/{} comments={} media=+{}(cached={}, fail={}, cooldown={}, {}) warns={} {}",
                run.id,
                run.status,
                run.source_key,
                run.posts_upserted,
                run.posts_fetched,
                run.comments_upserted,
                run.media_downloaded,
                run.media_cached,
                run.media_failed,
                run.media_cooldown,
                format_bytes(run.bytes_downloaded.max(0) as u64),
                run.warnings.len(),
                run.finished_at.get(..19).unwrap_or(&run.finished_at),
            );
            for warning in &run.warnings {
                println!("       [WARN] {warning}");
            }
        }
    }
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
