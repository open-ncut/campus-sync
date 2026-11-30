use anyhow::{Result, bail};
use campus_sync::store::SqliteStore;
use clap::{Args, ValueEnum};

#[derive(Debug, Args)]
pub(crate) struct HealthArgs {
    #[arg(long, default_value_t = 15)]
    max_stale_minutes: i64,
    #[arg(long, default_value_t = 3)]
    max_consecutive_failures: usize,
    #[arg(long)]
    json: bool,
}

impl HealthArgs {
    pub(crate) fn run(&self, store: &SqliteStore) -> Result<()> {
        let report = store.health_report(self.max_stale_minutes, self.max_consecutive_failures)?;
        if self.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "{:<16} {:<9} {:>8} {:>8}  REASONS",
                "SOURCE", "STATUS", "AGE(s)", "FAILURES"
            );
            for source in report.sources {
                let status = if source.reasons.is_empty() {
                    "ok"
                } else {
                    "unhealthy"
                };
                let age = source
                    .age_seconds
                    .map_or_else(|| "-".to_owned(), |s| s.to_string());
                println!(
                    "{:<16} {status:<9} {age:>8} {:>8}  {}",
                    source.source_key,
                    source.consecutive_failures,
                    source.reasons.join(", ")
                );
            }
        }
        if !report.healthy {
            bail!("sync health thresholds exceeded");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Format {
    Markdown,
    Json,
}

#[derive(Debug, Args)]
pub(crate) struct DigestArgs {
    #[arg(long, default_value_t = 24)]
    hours: i64,
    #[arg(long, default_value_t = 10)]
    limit: usize,
    #[arg(long)]
    source: Option<String>,
    #[arg(long, value_enum, default_value_t = Format::Markdown)]
    format: Format,
}

impl DigestArgs {
    pub(crate) fn run(&self, store: &SqliteStore) -> Result<()> {
        let report = store.collect_digest_posts(self.hours, self.limit, self.source.as_deref())?;
        match self.format {
            Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
            Format::Markdown => {
                println!(
                    "# 每日校园简报\n\n近 {} 小时共 {} 条动态、{} 条评论。",
                    report.hours, report.total_posts, report.total_comments
                );
                for (i, post) in report.posts.iter().enumerate() {
                    println!(
                        "\n## {}. 热度 {} · {}\n",
                        i + 1,
                        post.score,
                        post.created_at
                    );
                    // Literal Markdown blocks keep post HTML and image syntax inert.
                    for line in post.text.lines().flat_map(|line| line.split('\r')) {
                        println!("    {line}");
                    }
                }
            }
        }
        Ok(())
    }
}
