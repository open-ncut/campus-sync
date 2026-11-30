use anyhow::{Context, Result, bail};
use campus_sync::config::{DriverKind, StorageConfig};
use campus_sync::store::SqliteStore;
use campus_sync::store::sqlite::{EventRules, MatchEvidence, TimelineReport};
use clap::{Args, ValueEnum};
use std::path::PathBuf;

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
    /// 按校园事件展示进展和转载出处
    #[arg(long)]
    events: bool,
    /// 已确认事件的 TOML 文件
    #[arg(long, requires = "events")]
    event_rules: Option<PathBuf>,
}

impl DigestArgs {
    pub(crate) fn run(&self, storage: StorageConfig) -> Result<()> {
        if self.events {
            let rules = if let Some(path) = &self.event_rules {
                let read = std::fs::read_to_string(path)
                    .with_context(|| format!("无法读取事件规则 {}", path.display()))?;
                toml::from_str(&read)
                    .with_context(|| format!("无法解析事件规则 {}", path.display()))?
            } else {
                EventRules::default()
            };
            let store = SqliteStore::open_read_only(storage)?;
            let report = store.collect_event_timeline(
                self.hours,
                self.limit,
                self.source.as_deref(),
                &rules,
            )?;
            match self.format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
                Format::Markdown => print_timeline(&report, &store.storage().public_url),
            }
            return Ok(());
        }

        let store = SqliteStore::open(storage)?;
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
                    print_lines(&post.text, "    ");
                }
            }
        }
        Ok(())
    }
}

fn print_timeline(report: &TimelineReport, public_url: &str) {
    println!(
        "# 校园事件简报\n\n近 {} 小时 · {} 项",
        report.hours,
        report.events.len()
    );
    for event in &report.events {
        let title: String = event
            .title
            .replace(['\r', '\n'], " ")
            .chars()
            .flat_map(|ch| [ch.is_ascii_punctuation().then_some('\\'), Some(ch)])
            .flatten()
            .collect();
        println!("\n## {title}\n\n`{}`", event.id);
        for update in &event.updates {
            println!();
            print_fenced(&update.text, "");
            println!();
            for source in &update.sources {
                let platform = source
                    .platform
                    .parse::<DriverKind>()
                    .map_or("站内", DriverKind::label_zh);
                if let Some(url) = source_url(public_url, &source.uri) {
                    println!("- {} · [{}原帖](<{}>)", source.created_at, platform, url);
                } else {
                    println!("- {} · {platform}\n", source.created_at);
                    print_fenced(&source.uri, "  ");
                }
            }
        }
    }
    if !report.suggestions.is_empty() {
        println!("\n## 待确认关联\n");
        for suggestion in &report.suggestions {
            let evidence = match &suggestion.evidence {
                MatchEvidence::SharedImage { cid } => format!("共用附件 `{cid}`"),
                MatchEvidence::SharedText { .. } => "正文相同".to_owned(),
            };
            println!("- {evidence} · `{}`", suggestion.event_ids.join("`, `"));
        }
    }
}

fn source_url(base: &str, uri: &str) -> Option<reqwest::Url> {
    let (actor, rkey) = uri
        .strip_prefix("at://")?
        .split_once("/app.bsky.feed.post/")?;
    let mut url = reqwest::Url::parse(base).ok()?;
    if !matches!(url.scheme(), "http" | "https") || actor.is_empty() || rkey.is_empty() {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(["profile", actor, "post", rkey]);
    Some(url)
}

fn print_fenced(text: &str, indent: &str) {
    if text.trim().is_empty() {
        return;
    }
    let longest = text.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    println!("{indent}{fence}");
    print_lines(text, indent);
    println!("{indent}{fence}");
}

fn print_lines(text: &str, indent: &str) {
    for line in text.lines().flat_map(|line| line.split('\r')) {
        println!("{indent}{line}");
    }
}
