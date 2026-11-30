use anyhow::{Context, Result};
use campus_sync::config::StorageConfig;
use campus_sync::pack::{PackSelection, create_pack, verify_pack};
use campus_sync::store::SqliteStore;
use campus_sync::store::sqlite::{EventRules, replay};
use clap::{Args, Subcommand};
use serde::Serialize;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::PathBuf;

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub(crate) struct PackArgs {
    #[command(subcommand)]
    action: Option<PackAction>,

    /// 输出 TAR 路径
    #[arg(short, long, required = true)]
    output: Option<PathBuf>,

    /// 仅纳入指定同步源的主帖
    #[arg(short, long)]
    source: Option<String>,

    /// 仅纳入指定主帖 URI，可重复使用
    #[arg(long, value_name = "URI")]
    post: Vec<String>,

    /// 纳入事件规则中指定事件的主帖
    #[arg(long, requires = "event_rules", conflicts_with = "post")]
    event: Option<String>,

    /// 含已确认事件的 TOML 文件
    #[arg(long, requires = "event")]
    event_rules: Option<PathBuf>,

    /// 上一版 TAR，省略时生成完整包
    #[arg(long)]
    base: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum PackAction {
    /// 校验资料包的清单与文件摘要
    Verify {
        /// 待校验的 TAR 路径
        archive: PathBuf,

        /// 增量包所声明的上一版 TAR
        #[arg(long)]
        base: Option<PathBuf>,
    },
}

impl PackArgs {
    pub(crate) fn run(self, load_storage: impl FnOnce() -> Result<StorageConfig>) -> Result<()> {
        let summary = match self.action {
            Some(PackAction::Verify { archive, base }) => verify_pack(&archive, base.as_deref())?,
            None => {
                let output = self.output.context("pack requires --output")?;
                let posts = if let Some((event, path)) = self.event.zip(self.event_rules) {
                    let contents = fs::read_to_string(&path)
                        .with_context(|| format!("failed reading {}", path.display()))?;
                    let rules: EventRules = toml::from_str(&contents)
                        .with_context(|| format!("invalid event rules in {}", path.display()))?;
                    rules.into_post_uris(&event)?
                } else {
                    self.post
                };
                let store = SqliteStore::open_read_only(load_storage()?)?;
                create_pack(
                    &store,
                    &output,
                    PackSelection {
                        source: self.source.as_deref(),
                        posts: &posts,
                    },
                    self.base.as_deref(),
                )?
            }
        };
        write_json(&summary)
    }
}

#[derive(Debug, Args)]
pub(crate) struct ReplayArgs {
    /// 版本化 JSONL 采集夹具
    fixture: PathBuf,
}

impl ReplayArgs {
    pub(crate) fn run(self) -> Result<()> {
        let file = File::open(&self.fixture)
            .with_context(|| format!("failed opening {}", self.fixture.display()))?;
        let report = replay::run(BufReader::new(file))
            .with_context(|| format!("failed replaying {}", self.fixture.display()))?;
        write_json(&report)
    }
}

fn write_json(value: &impl Serialize) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}
